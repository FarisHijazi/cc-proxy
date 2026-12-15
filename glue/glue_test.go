package main

import (
	"encoding/json"
	"io"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"testing"
)

// recorder is a mock upstream: it records each request and answers with the handler's reply.
type recorder struct {
	mu    sync.Mutex
	seen  []*http.Request
	reply func(w http.ResponseWriter, r *http.Request, body []byte)
	*httptest.Server
}

func newRecorder(t *testing.T, reply func(w http.ResponseWriter, r *http.Request, body []byte)) *recorder {
	rec := &recorder{reply: reply}
	rec.Server = httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		body, _ := io.ReadAll(r.Body)
		r.Body = io.NopCloser(strings.NewReader(string(body)))
		rec.mu.Lock()
		rec.seen = append(rec.seen, r)
		rec.mu.Unlock()
		rec.reply(w, r, body)
	}))
	t.Cleanup(rec.Close)
	return rec
}

func (rec *recorder) bodies() []string {
	rec.mu.Lock()
	defer rec.mu.Unlock()
	var out []string
	for _, r := range rec.seen {
		b, _ := io.ReadAll(r.Body)
		r.Body = io.NopCloser(strings.NewReader(string(b)))
		out = append(out, string(b))
	}
	return out
}

// The default Claude chain ends on Codex, which these tests do not run natively.
const accountsOnly = `{"chains":{"claude":["accounts"]}}`

const sse = "event: message_start\ndata: {\"type\":\"message_start\"}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"

func okSSE(w http.ResponseWriter, _ *http.Request, _ []byte) {
	w.Header().Set("Content-Type", "text/event-stream")
	_, _ = io.WriteString(w, sse)
}

func newGlue(t *testing.T, rust http.Handler, native ...string) *httptest.Server {
	g := &glue{rust: rust, client: http.DefaultClient, native: map[string]bool{}, codex: func(string) bool { return false }}
	for _, n := range native {
		g.native[n] = true
	}
	s := httptest.NewServer(g)
	t.Cleanup(s.Close)
	return s
}

func post(t *testing.T, url, body string, headers map[string]string) *http.Response {
	req, _ := http.NewRequest(http.MethodPost, url+"/v1/messages?beta=true", strings.NewReader(body))
	for k, v := range headers {
		req.Header.Set(k, v)
	}
	resp, err := http.DefaultClient.Do(req)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { resp.Body.Close() })
	return resp
}

func pool(accounts ...string) string {
	var p []map[string]any
	for i, a := range accounts {
		p = append(p, map[string]any{"alias": a, "authorization": "Bearer tok-" + a, "primary": i == 0})
	}
	b, _ := json.Marshal(p)
	return string(b)
}

func TestPassthroughIsByteExactAndSigned(t *testing.T) {
	up := newRecorder(t, okSSE)
	t.Setenv("CCP_ANTHROPIC_BASE_URL", up.URL)
	g := newGlue(t, http.NotFoundHandler(), "anthropic")
	// odd spacing and key order must reach Anthropic untouched (prompt-cache prefix)
	body := `{"model":"claude-sonnet-4-6",  "stream":true,"messages":[{"role":"user","content":"hi é"}],"max_tokens":5}`
	resp := post(t, g.URL, body, map[string]string{"Authorization": "Bearer client", poolHeader: pool("a1"), policyHeader: accountsOnly, "Anthropic-Beta": "x"})
	out, _ := io.ReadAll(resp.Body)
	if string(out) != sse || resp.Header.Get(servedBy) != "a1/claude-sonnet-4-6" {
		t.Fatalf("reply %q served-by %q", out, resp.Header.Get(servedBy))
	}
	r := up.seen[0]
	if got := up.bodies()[0]; got != body || r.URL.RequestURI() != "/v1/messages?beta=true" {
		t.Fatalf("upstream got %s %q", r.URL, got)
	}
	if r.Header.Get("Authorization") != "Bearer tok-a1" || r.Header.Get(poolHeader) != "" || r.Header.Get("Anthropic-Beta") != "x" {
		t.Fatalf("upstream headers %v", r.Header)
	}
}

func TestForeignThinkingIsDroppedBeforeAnthropic(t *testing.T) {
	up := newRecorder(t, okSSE)
	t.Setenv("CCP_ANTHROPIC_BASE_URL", up.URL)
	g := newGlue(t, http.NotFoundHandler(), "anthropic")
	body := `{"model":"claude-sonnet-4-6","messages":[{"role":"user","content":"a"},` +
		`{"role":"assistant","content":[{"type":"thinking","thinking":"codex","signature":"gAAAAbc"}]},` +
		`{"role":"assistant","content":[{"type":"thinking","thinking":"public","signature":"cpa:commentary:v1"},{"type":"thinking","thinking":"z","signature":"ccp:zai:v1:s"},{"type":"thinking","thinking":"real","signature":"EqQB"},{"type":"text","text":"x"}]},` +
		`{"role":"user","content":"b"}]}`
	post(t, g.URL, body, nil)
	want := `{"messages":[{"content":"a","role":"user"},{"content":[{"text":"public","type":"text"},{"signature":"EqQB","thinking":"real","type":"thinking"},{"text":"x","type":"text"}],"role":"assistant"},{"content":"b","role":"user"}],"model":"claude-sonnet-4-6"}`
	if got := up.bodies()[0]; got != want {
		t.Fatalf("sanitized body\n got %s\nwant %s", got, want)
	}
}

func TestChainCoolsAndFallsThrough(t *testing.T) {
	up := newRecorder(t, func(w http.ResponseWriter, r *http.Request, _ []byte) {
		if r.Header.Get("Authorization") == "Bearer tok-a1" {
			w.Header().Set("Retry-After", "120")
			w.WriteHeader(429)
			_, _ = io.WriteString(w, `{"type":"error","error":{"type":"rate_limit_error","message":"limit"}}`)
			return
		}
		okSSE(w, r, nil)
	})
	t.Setenv("CCP_ANTHROPIC_BASE_URL", up.URL)
	g := newGlue(t, http.NotFoundHandler(), "anthropic")
	h := map[string]string{poolHeader: pool("a1", "a2"), policyHeader: accountsOnly}
	body := `{"model":"claude-sonnet-4-6","messages":[]}`
	for range 2 {
		if resp := post(t, g.URL, body, h); resp.StatusCode != 200 || resp.Header.Get(servedBy) != "a2/claude-sonnet-4-6" {
			t.Fatalf("status %d served-by %q", resp.StatusCode, resp.Header.Get(servedBy))
		}
	}
	if len(up.seen) != 3 { // a1 once, then cooling for 120 s, so the second request goes straight to a2
		t.Fatalf("upstream saw %d requests, want 3", len(up.seen))
	}
	// with every target cooling the client gets Rust's 429
	resp := post(t, g.URL, body, map[string]string{poolHeader: pool("a1"), policyHeader: accountsOnly})
	if out, _ := io.ReadAll(resp.Body); resp.StatusCode != 429 || !strings.Contains(string(out), "Every Claude account") {
		t.Fatalf("all cooling: %d %s", resp.StatusCode, out)
	}
}

func TestForwardToRustIsUnchanged(t *testing.T) {
	rust := newRecorder(t, okSSE)
	g := newGlue(t, rust.Config.Handler, "anthropic")
	// kimi is not native; a Claude chain naming a Cursor model is not plannable; a Console key stays on Rust
	cases := []struct{ body, pool, policy string }{
		{`{"model":"kimi-k3.1-pro","messages":[]}`, pool("a1"), ""},
		{`{"model":"claude-sonnet-4-6","messages":[]}`, pool("a1"), `{"chains":{"claude":["accounts","cursor:claude-opus-5"]}}`},
		{`{"model":"claude-sonnet-4-6","messages":[]}`, `[{"alias":"k","api_key":"sk"}]`, ""},
		{`{"model":"claude-sonnet-4-6","messages":[]}`, pool("a1"), `{"on_refusal":["gpt-5.5"]}`},
	}
	for i, c := range cases {
		post(t, g.URL, c.body, map[string]string{poolHeader: c.pool, policyHeader: c.policy, "Authorization": "Bearer x"})
		r := rust.seen[i]
		if got := rust.bodies()[i]; got != c.body || r.Header.Get(poolHeader) != c.pool || r.Header.Get("Authorization") != "Bearer x" {
			t.Fatalf("case %d: Rust got %q headers %v", i, got, r.Header)
		}
	}
	// a glue-signed thinking block never reaches the Rust backends
	post(t, g.URL, `{"model":"kimi-k3","messages":[{"role":"assistant","content":[{"type":"thinking","thinking":"t","signature":"gAAAAx"},{"type":"text","text":"y"}]}]}`, nil)
	if got := rust.bodies()[len(cases)]; strings.Contains(got, "gAAAA") {
		t.Fatalf("forwarded body kept a CLIProxyAPI signature: %s", got)
	}
}

func TestKeyedVendorMarksSignatures(t *testing.T) {
	up := newRecorder(t, func(w http.ResponseWriter, _ *http.Request, _ []byte) {
		w.Header().Set("Content-Type", "text/event-stream")
		_, _ = io.WriteString(w, "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"signature_delta\",\"signature\":\"glm\"}}\n\n")
	})
	dir := t.TempDir()
	t.Setenv("CCP_CONFIG_DIR", dir)
	t.Setenv("CCP_ZAI_BASE_URL", up.URL)
	_ = os.MkdirAll(filepath.Join(dir, "zai"), 0o700)
	_ = os.WriteFile(filepath.Join(dir, "zai", "api_key"), []byte("k1\n"), 0o600)
	g := newGlue(t, http.NotFoundHandler(), "zai")
	resp := post(t, g.URL, `{"model":"glm-5.1","max_tokens":null,"tools":[{"name":"Read"},{"type":"advisor_20260301","name":"advisor"}],`+
		`"messages":[{"role":"assistant","content":[{"type":"thinking","thinking":"t","signature":"ccp:zai:v1:own"}]}]}`, map[string]string{"Authorization": "Bearer secret"})
	out, _ := io.ReadAll(resp.Body)
	if !strings.Contains(string(out), `"signature":"ccp:zai:v1:glm"`) || resp.Header.Get(servedBy) != "zai/glm-5.1" {
		t.Fatalf("reply %s served-by %q", out, resp.Header.Get(servedBy))
	}
	r := up.seen[0]
	want := `{"messages":[{"content":[{"signature":"own","thinking":"t","type":"thinking"}],"role":"assistant"}],"model":"glm-5.1","stream":false,"tools":[{"name":"Read"}]}`
	if got := up.bodies()[0]; got != want || r.Header.Get("X-Api-Key") != "k1" || r.Header.Get("Authorization") != "" || r.URL.Path != "/v1/messages" {
		t.Fatalf("upstream %s %q headers %v", r.URL, got, r.Header)
	}
}
