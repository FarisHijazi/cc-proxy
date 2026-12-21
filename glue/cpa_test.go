package main

import (
	"context"
	"encoding/base64"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/sirupsen/logrus"
)

func jwt(claims map[string]any) string {
	enc := func(v any) string { b, _ := json.Marshal(v); return base64.RawURLEncoding.EncodeToString(b) }
	return enc(map[string]string{"alg": "none"}) + "." + enc(claims) + ".sig"
}

func writeCodexAuth(t *testing.T, exp time.Time) string {
	path := filepath.Join(t.TempDir(), "auth.json")
	claims := map[string]any{"exp": exp.Unix(), "https://api.openai.com/auth": map[string]any{"chatgpt_account_id": "acct_1", "chatgpt_plan_type": "pro"}}
	doc := map[string]any{"OPENAI_API_KEY": nil, "tokens": map[string]any{"access_token": jwt(claims), "id_token": jwt(claims), "refresh_token": "r1"}}
	b, _ := json.Marshal(doc)
	if err := os.WriteFile(path, b, 0o600); err != nil {
		t.Fatal(err)
	}
	return path
}

func codexReply(w http.ResponseWriter, _ *http.Request, _ []byte) {
	w.Header().Set("Content-Type", "text/event-stream")
	done := `{"id":"resp_1","object":"response","model":"gpt-5.5","status":"completed","output":[{"type":"message","id":"m","role":"assistant","status":"completed","content":[{"type":"output_text","text":"codex-pong","annotations":[]}]}],"usage":{"input_tokens":7,"output_tokens":2,"total_tokens":9}}`
	for i, e := range []string{
		`{"type":"response.created","response":{"id":"resp_1","object":"response","model":"gpt-5.5","status":"in_progress","output":[]}}`,
		`{"type":"response.output_item.added","output_index":0,"item":{"type":"message","id":"m","role":"assistant","status":"in_progress","content":[]}}`,
		`{"type":"response.output_text.delta","item_id":"m","output_index":0,"content_index":0,"delta":"codex-pong"}`,
		`{"type":"response.output_item.done","output_index":0,"item":{"type":"message","id":"m","role":"assistant","status":"completed","content":[{"type":"output_text","text":"codex-pong","annotations":[]}]}}`,
		`{"type":"response.completed","response":` + done + `}`,
	} {
		var ev map[string]any
		_ = json.Unmarshal([]byte(e), &ev)
		ev["sequence_number"] = i
		b, _ := json.Marshal(ev)
		fmt.Fprintf(w, "event: %s\ndata: %s\n\n", ev["type"], b)
	}
}

// TestCLIProxyAPI covers the three undocumented internals end to end (selfCheck plus a real request):
// the Codex token comes from the Codex CLI's file, CLIProxyAPI translates, and OpenRouter takes its key from memory.
func TestCLIProxyAPI(t *testing.T) {
	codex := newRecorder(t, codexReply)
	vendor := newRecorder(t, func(w http.ResponseWriter, _ *http.Request, _ []byte) {
		w.Header().Set("Content-Type", "application/json")
		_, _ = io.WriteString(w, `{"id":"c1","object":"chat.completion","model":"qwen/qwen4-max","choices":[{"index":0,"message":{"role":"assistant","content":"vendor-pong"},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5}}`)
	})
	cfg := t.TempDir()
	_ = os.MkdirAll(filepath.Join(cfg, "openrouter"), 0o700)
	_ = os.WriteFile(filepath.Join(cfg, "openrouter", "api_key"), []byte("or-key\n"), 0o600)
	t.Setenv("CCP_CONFIG_DIR", cfg)
	t.Setenv("CCP_CODEX_BASE_URL", codex.URL+"/codex/responses")
	t.Setenv("CCP_OPENROUTER_BASE_URL", vendor.URL+"/v1")
	auth := &codexAuth{path: writeCodexAuth(t, time.Now().Add(time.Hour)), client: http.DefaultClient}
	native := map[string]bool{"codex": true, "openrouter": true}
	ctx, cancel := context.WithCancel(context.Background())
	t.Cleanup(cancel)
	origin, err := startCPA(ctx, t.TempDir(), native, auth)
	if err != nil {
		t.Fatal(err) // includes the self-check
	}
	g := &glue{rust: http.NotFoundHandler(), client: http.DefaultClient, native: native, cpa: origin, codex: codexServes, auth: auth}
	s := newGlueServer(t, g)

	resp := post(t, s, `{"model":"gpt-5.6-luna","max_tokens":64,"stream":true,"messages":[{"role":"user","content":"hi"}]}`,
		map[string]string{"Content-Type": "application/json", "Anthropic-Version": "2023-06-01", "Authorization": "Bearer claude-login"})
	out, _ := io.ReadAll(resp.Body)
	if resp.StatusCode != 200 || !strings.Contains(string(out), "codex-pong") || resp.Header.Get(servedBy) != "codex/gpt-5.6-luna" {
		t.Fatalf("codex: %d %q %s", resp.StatusCode, resp.Header.Get(servedBy), out)
	}
	doc, _ := auth.read()
	if got := codex.seen[0].Header.Get("Authorization"); got != "Bearer "+field(doc, "access_token") || codex.seen[0].URL.Path != "/codex/responses" {
		t.Fatalf("codex upstream got %s with Authorization %q", codex.seen[0].URL.Path, got)
	}
	resp = post(t, s, `{"model":"openrouter/qwen/qwen4-max","max_tokens":64,"messages":[{"role":"user","content":"hi"}]}`,
		map[string]string{"Content-Type": "application/json", "Anthropic-Version": "2023-06-01"})
	out, _ = io.ReadAll(resp.Body)
	if resp.StatusCode != 200 || !strings.Contains(string(out), "vendor-pong") || vendor.seen[0].Header.Get("Authorization") != "Bearer or-key" {
		t.Fatalf("openrouter: %d %s, upstream Authorization %q", resp.StatusCode, out, vendor.seen[0].Header.Get("Authorization"))
	}
	if !strings.Contains(vendor.bodies()[0], `"model":"qwen/qwen4-max"`) {
		t.Fatalf("openrouter upstream body %s", vendor.bodies()[0])
	}
}

func TestCodexRefreshWritesBack(t *testing.T) {
	token := newRecorder(t, func(w http.ResponseWriter, _ *http.Request, _ []byte) {
		_, _ = io.WriteString(w, `{"access_token":"new-access","refresh_token":"r2","expires_in":3600}`)
	})
	auth := &codexAuth{path: writeCodexAuth(t, time.Now().Add(time.Minute)), tokenURL: token.URL, client: http.DefaultClient}
	access, account, err := auth.token(context.Background(), "")
	if err != nil || access != "new-access" || account != "acct_1" {
		t.Fatalf("token %q %q %v", access, account, err)
	}
	doc, _ := auth.read()
	if field(doc, "refresh_token") != "r2" || field(doc, "id_token") == "" || doc["last_refresh"] == nil || !strings.Contains(token.bodies()[0], "refresh_token=r1") {
		t.Fatalf("written back %v", doc)
	}
	auth.external = true // the account proxy owns the file: an expired token is an error, never a refresh
	_ = writeAtomic(auth.path, map[string]any{"tokens": map[string]any{"access_token": jwt(map[string]any{"exp": 1}), "refresh_token": "r"}})
	if _, _, err := auth.token(context.Background(), ""); err == nil || len(token.seen) != 1 {
		t.Fatalf("external refresh: err %v, %d refresh calls", err, len(token.seen))
	}
}

func newGlueServer(t *testing.T, g *glue) string {
	s := newGlue(t, g.rust)
	s.Config.Handler = g
	return s.URL
}

func TestMaskedKeysNeverReachTheLog(t *testing.T) {
	var buf strings.Builder
	l := logrus.New()
	l.SetOutput(&buf)
	l.AddHook(redactKeys{})
	l.WithField("auth", "api_key=sk-o...abcd").Warnf("402 | upstream execution failed: provider=openrouter auth=api_key=sk-o...abcd err=x")
	if strings.Contains(buf.String(), "sk-o") || !strings.Contains(buf.String(), "api_key=<redacted>") {
		t.Fatalf("log line: %s", buf.String())
	}
}
