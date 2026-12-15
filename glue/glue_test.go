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
	rs := httptest.NewServer(rust)
	t.Cleanup(rs.Close)
	g := &glue{rust: rust, rustURL: rs.URL, client: http.DefaultClient, native: map[string]bool{}, codex: func(string) bool { return false }}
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

func TestWholeForwardToRustIsUnchanged(t *testing.T) {
	rust := newRecorder(t, okSSE)
	g := newGlue(t, rust.Config.Handler, "anthropic")
	// kimi alone (no pool), a native document, a session model override and a model the glue cannot place stay whole on Rust
	cases := []struct{ body, pool, extra string }{
		{`{"model":"kimi-k3.1-pro","messages":[]}`, "", ""},
		{`{"model":"claude-sonnet-4-6","messages":[{"role":"user","content":[{"type":"document","source":{}}]}]}`, pool("a1"), ""},
		{`{"model":"claude-sonnet-4-6","messages":[]}`, pool("a1"), "gpt-5.5"},
		{`{"model":"mystery-model","messages":[]}`, pool("a1"), ""},
	}
	for i, c := range cases {
		post(t, g.URL, c.body, map[string]string{poolHeader: c.pool, sessionModel: c.extra, "Authorization": "Bearer x"})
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

// fakeRust answers a one-target forward the way fallback::dispatch does: answer(target, alias) gives the status,
// 0 meaning Rust skipped the target (its synthetic 429, no served-by); a 2xx carries Rust's served-by.
func fakeRust(t *testing.T, answer func(target, alias string) int) *recorder {
	return newRecorder(t, func(w http.ResponseWriter, r *http.Request, body []byte) {
		var pol struct{ Chains map[string][]string }
		var members []poolAccount
		_ = json.Unmarshal([]byte(r.Header.Get(policyHeader)), &pol)
		_ = json.Unmarshal([]byte(r.Header.Get(poolHeader)), &members)
		var target string
		for _, c := range pol.Chains {
			target = c[0]
		}
		alias := ""
		if len(members) > 0 && members[0].Alias != "glue-sentinel" {
			alias = members[0].Alias
		}
		status := answer(target, alias)
		if status == 0 {
			writeError(w, 429, "rate_limit_error", exhausted, nil)
			return
		}
		if status < 300 {
			who := target
			if alias != "" {
				who = alias
			}
			w.Header().Set(servedBy, who+"/"+target)
			okSSE(w, r, body)
			return
		}
		w.Header().Set("Retry-After", "120")
		w.WriteHeader(status)
		_, _ = io.WriteString(w, `{"type":"error","error":{"type":"rate_limit_error","message":"upstream"}}`)
	})
}

func anthropicUp(t *testing.T, failing ...string) *recorder {
	up := newRecorder(t, func(w http.ResponseWriter, r *http.Request, _ []byte) {
		for _, a := range failing {
			if r.Header.Get("Authorization") == "Bearer tok-"+a {
				w.Header().Set("Retry-After", "120")
				w.WriteHeader(429)
				_, _ = io.WriteString(w, `{"type":"error","error":{"type":"rate_limit_error","message":"limit"}}`)
				return
			}
		}
		okSSE(w, r, nil)
	})
	t.Setenv("CCP_ANTHROPIC_BASE_URL", up.URL)
	return up
}

func TestForwardedTargetFailsThenNativeServes(t *testing.T) {
	up := anthropicUp(t)
	rust := fakeRust(t, func(string, string) int { return 429 })
	g := newGlue(t, rust.Config.Handler, "anthropic")
	h := map[string]string{poolHeader: pool("a1"), policyHeader: `{"chains":{"kimi":["kimi","accounts"]}}`}
	body := `{"model":"kimi-k3.1-pro","messages":[]}`
	for range 2 {
		if resp := post(t, g.URL, body, h); resp.StatusCode != 200 || resp.Header.Get(servedBy) != "a1/claude-fable-5-1" {
			t.Fatalf("status %d served-by %q", resp.StatusCode, resp.Header.Get(servedBy))
		}
	}
	// Rust saw Kimi once, alone, with the sentinel after it; the glue then cooled Kimi and never asked again
	if len(rust.seen) != 1 || len(up.seen) != 2 {
		t.Fatalf("rust saw %d, anthropic %d", len(rust.seen), len(up.seen))
	}
	r := rust.seen[0]
	if r.Header.Get(policyHeader) != `{"chains":{"kimi-k3.1-pro":["kimi","claude-opus-5-5"]},"on":{"rate_limit":true,"auth":true,"server_error":false,"model_unavailable":true}}` ||
		r.Header.Get(poolHeader) != `[{"alias":"glue-sentinel","authorization":"\n"}]` || rust.bodies()[0] != body {
		t.Fatalf("forward headers %v body %s", r.Header, rust.bodies()[0])
	}
}

func TestNativeTargetFailsThenForwardedServes(t *testing.T) {
	anthropicUp(t, "a1")
	rust := fakeRust(t, func(string, string) int { return 200 })
	g := newGlue(t, rust.Config.Handler, "anthropic")
	h := map[string]string{poolHeader: pool("a1"), policyHeader: `{"chains":{"claude":["accounts","kimi-k3"]}}`}
	resp := post(t, g.URL, `{"model":"claude-sonnet-4-6","messages":[]}`, h)
	if resp.StatusCode != 200 || resp.Header.Get(servedBy) != "kimi-k3/kimi-k3" {
		t.Fatalf("status %d served-by %q", resp.StatusCode, resp.Header.Get(servedBy))
	}
	// the last target goes alone: no sentinel, so Rust may wait out its provider's own retries as it would
	if got := rust.seen[0].Header.Get(poolHeader); got != `[]` {
		t.Fatalf("pool %s", got)
	}
}

func TestRustCooldownIsASkip(t *testing.T) {
	anthropicUp(t)
	rust := fakeRust(t, func(string, string) int { return 0 })
	g := newGlue(t, rust.Config.Handler, "anthropic")
	h := map[string]string{poolHeader: pool("a1"), policyHeader: `{"chains":{"kimi":["kimi","accounts"]}}`}
	for range 2 {
		if resp := post(t, g.URL, `{"model":"kimi-k3.1-pro","messages":[]}`, h); resp.StatusCode != 200 || resp.Header.Get(servedBy) != "a1/claude-fable-5-1" {
			t.Fatalf("status %d served-by %q", resp.StatusCode, resp.Header.Get(servedBy))
		}
	}
	// Rust's own cooldown is never copied into the glue's: Kimi is asked again, and Rust decides again
	if len(rust.seen) != 2 {
		t.Fatalf("rust saw %d", len(rust.seen))
	}
}

func TestExhaustedChainParity(t *testing.T) {
	anthropicUp(t, "a1", "a2")
	// every target refuses: the first quota answer wins over a later lack of model access, as in Rust
	rust := fakeRust(t, func(string, string) int { return 400 })
	g := newGlue(t, rust.Config.Handler, "anthropic")
	h := map[string]string{poolHeader: pool("a1", "a2"), policyHeader: `{"chains":{"claude":["kimi-k3","accounts","glm-5.4"]}}`}
	resp := post(t, g.URL, `{"model":"claude-sonnet-4-6","messages":[]}`, h)
	out, _ := io.ReadAll(resp.Body)
	// a weak answer from the last target is served, as Rust serves it
	if resp.StatusCode != 400 || resp.Header.Get(servedBy) != "zai/glm-5.4" {
		t.Fatalf("last weak: %d %q %s", resp.StatusCode, resp.Header.Get(servedBy), out)
	}
	// now every target is cooling or skipped: Rust's own exhaustion error
	rust2 := fakeRust(t, func(string, string) int { return 0 })
	g2 := newGlue(t, rust2.Config.Handler, "anthropic")
	resp = post(t, g2.URL, `{"model":"claude-sonnet-4-6","messages":[]}`, map[string]string{poolHeader: pool("a1"), policyHeader: `{"chains":{"claude":["accounts","kimi-k3"]}}`})
	out, _ = io.ReadAll(resp.Body)
	if resp.StatusCode != 429 || resp.Header.Get("Retry-After") != "120" {
		t.Fatalf("quota first: %d %v %s", resp.StatusCode, resp.Header, out)
	}
}

func TestThreadDeltaStaysWithItsAccount(t *testing.T) {
	anthropicUp(t, "a1")
	rust := fakeRust(t, func(string, string) int { return 200 })
	g := newGlue(t, rust.Config.Handler, "anthropic")
	h := map[string]string{poolHeader: pool("a1", "a2"), policyHeader: accountsOnly}
	resp := post(t, g.URL, `{"model":"claude-sonnet-4-6","thread":{"type":"continue"},"messages":[]}`, h)
	out, _ := io.ReadAll(resp.Body)
	if resp.StatusCode != 400 || !strings.Contains(string(out), "thread_unsupported_request") || len(rust.seen) != 0 {
		t.Fatalf("thread: %d %s", resp.StatusCode, out)
	}
}

func TestConsoleKeyAndRefusalGoToRustPerTarget(t *testing.T) {
	anthropicUp(t)
	rust := fakeRust(t, func(_, alias string) int {
		if alias == "k" {
			return 429
		}
		return 200
	})
	g := newGlue(t, rust.Config.Handler, "anthropic")
	keyed := `[{"alias":"k","api_key":"sk","primary":true},{"alias":"a1","authorization":"Bearer tok-a1"}]`
	resp := post(t, g.URL, `{"model":"claude-sonnet-4-6","messages":[]}`, map[string]string{poolHeader: keyed, policyHeader: accountsOnly})
	if resp.StatusCode != 200 || resp.Header.Get(servedBy) != "a1/claude-sonnet-4-6" {
		t.Fatalf("status %d served-by %q", resp.StatusCode, resp.Header.Get(servedBy))
	}
	if got := rust.seen[0].Header.Get(poolHeader); got != `[{"alias":"k","api_key":"sk","primary":true},{"alias":"glue-sentinel","authorization":"\n"}]` {
		t.Fatalf("key forward pool %s", got)
	}
	// on_refusal: each account goes to Rust alone, with the refusal models
	post(t, g.URL, `{"model":"claude-sonnet-4-6","messages":[]}`, map[string]string{poolHeader: pool("a1"), policyHeader: `{"chains":{"claude":["accounts"]},"on_refusal":["glm-5.4"]}`})
	if got := rust.seen[1].Header.Get(policyHeader); !strings.Contains(got, `"on_refusal":["glm-5.4"]`) || !strings.Contains(got, `["claude-sonnet-4-6"]`) {
		t.Fatalf("refusal forward policy %s", got)
	}
	stats, _ := http.Get(g.URL + "/glue/stats")
	b, _ := io.ReadAll(stats.Body)
	if !strings.Contains(string(b), `"anthropic rust(console key)":1`) || !strings.Contains(string(b), `"anthropic rust(on_refusal)":1`) {
		t.Fatalf("stats %s", b)
	}
}

func TestVendorErrorMatchesRust(t *testing.T) {
	for _, c := range []struct {
		status          int
		body, retry     string
		want            int
		wantRetry, kind string
	}{
		{402, `{"error":{"message":"Insufficient credits"}}`, "", 429, "60", "rate_limit_error"},
		{429, `{}`, "7", 429, "7", "rate_limit_error"},
		{404, `{"error":{"message":"No endpoints found for model x"}}`, "", 400, "", "invalid_request_error"},
		{503, `{}`, "", 502, "", "api_error"},
	} {
		h := http.Header{}
		if c.retry != "" {
			h.Set("Retry-After", c.retry)
		}
		got := vendorError(&http.Response{StatusCode: c.status, Header: h, Body: io.NopCloser(strings.NewReader(c.body))})
		b, _ := io.ReadAll(got.Body)
		if got.StatusCode != c.want || got.Header.Get("Retry-After") != c.wantRetry || !strings.Contains(string(b), c.kind) {
			t.Errorf("%d -> %d %q %s", c.status, got.StatusCode, got.Header.Get("Retry-After"), b)
		}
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
