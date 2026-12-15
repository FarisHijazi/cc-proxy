package main

import (
	"bufio"
	"bytes"
	"encoding/json"
	"io"
	"net/http"
	"os"
	"path/filepath"
	"runtime"
	"slices"
	"strconv"
	"strings"
)

func decode(b []byte) (map[string]any, bool) {
	d := json.NewDecoder(bytes.NewReader(b))
	d.UseNumber()
	var m map[string]any
	return m, d.Decode(&m) == nil && m != nil
}

// encode matches serde_json's output: sorted keys, no HTML escaping, no trailing newline.
func encode(v any) []byte {
	var buf bytes.Buffer
	e := json.NewEncoder(&buf)
	e.SetEscapeHTML(false)
	_ = e.Encode(v)
	return bytes.TrimSuffix(buf.Bytes(), []byte("\n"))
}

// withModel is fallback::with_model: the request under another model id, its thinking fitted when it crosses backends.
func withModel(body []byte, model string, cross bool) []byte {
	m, ok := decode(body)
	if !ok {
		return body
	}
	m["model"] = model
	if cross {
		fitThinking(m, model)
	}
	return encode(m)
}

// fitThinking is fallback::fit_thinking for the Claude tier models, which take adaptive thinking only.
func fitThinking(req map[string]any, destination string) {
	if !slices.ContainsFunc(defaultTiers, func(t tier) bool { return t.Models["anthropic"] == destination }) {
		return
	}
	thinking, _ := req["thinking"].(map[string]any)
	switch thinking["type"] {
	case "disabled":
		cfg, ok := req["output_config"].(map[string]any)
		if !ok {
			cfg = map[string]any{}
			req["output_config"] = cfg
		}
		if _, has := cfg["effort"]; !has {
			cfg["effort"] = "low"
		}
	case "enabled":
	default:
		return
	}
	req["thinking"] = map[string]any{"type": "adaptive"}
}

// isForeignThinking: a thinking block Anthropic did not sign. The Rust passthrough's rule (no signature or a ccp:
// marker) plus what CLIProxyAPI signs: Codex's encrypted reasoning (gAAAA...) and its commentary marker.
func isForeignThinking(sig string, signed bool) bool {
	return !signed || sig == "" || strings.HasPrefix(sig, "ccp:") || isGlueSigned(sig, signed)
}

func isGlueSigned(sig string, signed bool) bool {
	return signed && (strings.HasPrefix(sig, "gAAAA") || strings.HasPrefix(sig, "cpa:"))
}

// sanitize drops assistant thinking blocks the predicate rejects, turning CLIProxyAPI's Codex commentary
// (public text it relays as thinking) back into text, and drops assistant turns left empty. Unchanged bodies
// are returned as is so the cache-keyed bytes stay identical.
func sanitize(body []byte, foreign func(sig string, signed bool) bool) ([]byte, bool) {
	if !bytes.Contains(body, []byte(`"thinking"`)) {
		return body, false
	}
	m, ok := decode(body)
	msgs, _ := m["messages"].([]any)
	if !ok || msgs == nil {
		return body, false
	}
	changed := false
	kept := msgs[:0:0]
	for _, raw := range msgs {
		msg, _ := raw.(map[string]any)
		content, isList := msg["content"].([]any)
		if msg["role"] != "assistant" || !isList {
			kept = append(kept, raw)
			continue
		}
		blocks := content[:0:0]
		for _, b := range content {
			block, _ := b.(map[string]any)
			sig, signed := block["signature"].(string)
			switch {
			case block["type"] != "thinking" || !foreign(sig, signed):
				blocks = append(blocks, b)
				continue
			case sig == "cpa:commentary:v1" && block["thinking"] != "":
				blocks = append(blocks, map[string]any{"type": "text", "text": block["thinking"]})
			}
			changed = true
		}
		if len(blocks) == 0 && len(content) > 0 {
			continue
		}
		msg["content"] = blocks
		kept = append(kept, msg)
	}
	if !changed {
		return body, false
	}
	m["messages"] = kept
	return encode(m), true
}

func configDir() string {
	if d := os.Getenv("CCP_CONFIG_DIR"); d != "" {
		return d
	}
	home, _ := os.UserHomeDir()
	if x := os.Getenv("XDG_CONFIG_HOME"); x != "" && runtime.GOOS != "darwin" {
		return filepath.Join(x, "claude-code-proxy")
	}
	return filepath.Join(home, ".config", "claude-code-proxy")
}

func readKeys(vendor string) []string {
	b, _ := os.ReadFile(filepath.Join(configDir(), vendor, "api_key"))
	var keys []string
	for _, line := range strings.Split(string(b), "\n") {
		if k := strings.TrimSpace(line); k != "" {
			keys = append(keys, k)
		}
	}
	return keys
}

// keyed is src/providers/keyed: the vendor's Messages API with its own key, only the client's own tools,
// and its thinking signatures wrapped as ccp:<vendor>:v1: on the way out and unwrapped on the way back.
func (g *glue) keyed(r *http.Request, body []byte, name, model string, cross bool) (*http.Response, error) {
	v := keyedVendors[slices.IndexFunc(keyedVendors, func(v keyedVendor) bool { return v.name == name })]
	keys := readKeys(name)
	if len(keys) == 0 {
		return errorResponse(429, "rate_limit_error", "no "+v.vendor+" API key is configured", http.Header{"Retry-After": {"300"}}), nil
	}
	m, ok := decode(body)
	if !ok {
		return errorResponse(400, "invalid_request_error", "request body is not a JSON object", nil), nil
	}
	m["model"] = model
	if cross {
		fitThinking(m, model)
	}
	prepareKeyed(m, "ccp:"+name+":v1:")
	out := encode(m)
	var resp *http.Response
	for i, key := range keys {
		req, err := http.NewRequestWithContext(r.Context(), http.MethodPost, strings.TrimRight(env(v.baseEnv, v.baseURL), "/")+r.URL.Path, bytes.NewReader(out))
		if err != nil {
			return nil, err
		}
		req.Header.Set("X-Api-Key", key)
		req.Header.Set("Anthropic-Version", env2(r.Header.Get("Anthropic-Version"), "2023-06-01"))
		if b := r.Header.Get("Anthropic-Beta"); b != "" {
			req.Header.Set("Anthropic-Beta", b)
		}
		req.Header.Set("Content-Type", "application/json")
		req.Header.Set("Accept", "*/*")
		req.Header.Set("User-Agent", "")
		if resp, err = g.client.Do(req); err != nil {
			return nil, err
		}
		if resp.StatusCode < 300 {
			break
		}
		failed := keyedError(v, resp)
		if failed.StatusCode != 429 || i == len(keys)-1 {
			return failed, nil
		}
	}
	marker := "ccp:" + name + ":v1:"
	if strings.HasPrefix(resp.Header.Get("Content-Type"), "text/event-stream") {
		pr, pw := io.Pipe()
		go markStream(resp.Body, pw, marker)
		resp.Body = pr
	} else {
		b, err := io.ReadAll(resp.Body)
		resp.Body.Close()
		if err != nil {
			return errorResponse(502, "api_error", v.vendor+" upstream response was interrupted", nil), nil
		}
		if doc, ok := decode(b); ok {
			markSignatures(doc, marker)
			b = encode(doc)
		}
		resp.Body = io.NopCloser(bytes.NewReader(b))
	}
	resp.Header = http.Header{"Content-Type": {env2(resp.Header.Get("Content-Type"), "application/json")}}
	return resp, nil
}

func env2(v, fallback string) string {
	if v == "" {
		return fallback
	}
	return v
}

func prepareKeyed(m map[string]any, marker string) {
	if m["max_tokens"] == nil {
		delete(m, "max_tokens")
	}
	if _, ok := m["stream"]; !ok {
		m["stream"] = false // the Rust relay re-serializes MessagesRequest, whose stream defaults to false
	}
	if tools, ok := m["tools"].([]any); ok {
		tools = slices.DeleteFunc(tools, func(t any) bool {
			kind, has := t.(map[string]any)["type"]
			return has && kind != "custom"
		})
		if len(tools) == 0 {
			delete(m, "tools")
		} else {
			m["tools"] = tools
		}
	}
	msgs, _ := m["messages"].([]any)
	for _, raw := range msgs {
		content, _ := raw.(map[string]any)["content"].([]any)
		for _, b := range content {
			if block, ok := b.(map[string]any); ok {
				if sig, ok := block["signature"].(string); ok {
					block["signature"] = strings.TrimPrefix(sig, marker)
				}
			}
		}
	}
}

// keyedError is keyed::upstream_error: a bad key, a spent plan or balance and a rate limit all become a 429 the chain walks past.
func keyedError(v keyedVendor, resp *http.Response) *http.Response {
	defer resp.Body.Close()
	text, _ := io.ReadAll(io.LimitReader(resp.Body, 1<<20))
	var reply struct {
		Error struct {
			Code    any    `json:"code"`
			Message string `json:"message"`
		} `json:"error"`
	}
	_ = json.Unmarshal(text, &reply)
	code := ""
	switch c := reply.Error.Code.(type) {
	case string:
		code = c
	case float64:
		code = strconv.FormatFloat(c, 'f', -1, 64)
	default:
		msg := strings.TrimSpace(reply.Error.Message)
		if open := strings.LastIndex(msg, "("); strings.HasSuffix(msg, ")") && open >= 0 {
			if d := msg[open+1 : len(msg)-1]; d != "" && strings.Trim(d, "0123456789") == "" {
				code = d
			}
		}
	}
	unusable := (resp.StatusCode >= 401 && resp.StatusCode <= 403) || (code != "" && slices.Contains(v.unusable, code))
	if !unusable && resp.StatusCode != 429 {
		if resp.StatusCode >= 500 {
			return errorResponse(502, "api_error", v.vendor+" upstream error", nil)
		}
		return &http.Response{StatusCode: resp.StatusCode, Header: http.Header{"Content-Type": {"application/json"}}, Body: io.NopCloser(bytes.NewReader(text))}
	}
	if unusable {
		return errorResponse(429, "rate_limit_error", v.label+" is unavailable for this key (credential, plan or balance)", http.Header{"Retry-After": {"300"}})
	}
	return errorResponse(429, "rate_limit_error", v.label+" is rate limited", http.Header{"Retry-After": {env2(resp.Header.Get("Retry-After"), "5")}})
}

// markStream rewrites the first non-empty signature of each thinking block in an SSE stream (keyed::LineMarker).
func markStream(src io.ReadCloser, dst *io.PipeWriter, marker string) {
	defer src.Close()
	signed := map[string]bool{}
	in := bufio.NewReaderSize(src, 64<<10)
	for {
		line, err := in.ReadBytes('\n')
		if data, ok := bytes.CutPrefix(line, []byte("data:")); ok && bytes.Contains(data, []byte(`"signature"`)) && bytes.HasSuffix(line, []byte("\n")) {
			ending := "\n"
			if bytes.HasSuffix(line, []byte("\r\n")) {
				ending = "\r\n"
			}
			if ev, ok := decode(data); ok {
				var block map[string]any
				switch ev["type"] {
				case "content_block_start":
					block, _ = ev["content_block"].(map[string]any)
				case "content_block_delta":
					block, _ = ev["delta"].(map[string]any)
				}
				index, _ := ev["index"].(json.Number)
				if sig, _ := block["signature"].(string); sig != "" && index != "" && (block["type"] == "thinking" || block["type"] == "signature_delta") && !signed[string(index)] {
					signed[string(index)] = true
					block["signature"] = marker + sig
					line = append(append([]byte("data: "), encode(ev)...), ending...)
				}
			}
		}
		if len(line) > 0 {
			if _, werr := dst.Write(line); werr != nil {
				return
			}
		}
		if err != nil {
			if err == io.EOF {
				err = nil
			}
			dst.CloseWithError(err)
			return
		}
	}
}

func markSignatures(v any, marker string) {
	switch t := v.(type) {
	case map[string]any:
		signed := t["type"] == "thinking" || t["type"] == "signature_delta"
		for k, child := range t {
			if s, ok := child.(string); ok && signed && k == "signature" && s != "" {
				t[k] = marker + s
			} else {
				markSignatures(child, marker)
			}
		}
	case []any:
		for _, item := range t {
			markSignatures(item, marker)
		}
	}
}
