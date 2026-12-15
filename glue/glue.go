package main

import (
	"bytes"
	"encoding/json"
	"fmt"
	"io"
	"log"
	"net/http"
	"os"
	"slices"
	"strconv"
	"strings"
	"sync"
	"time"
)

const (
	poolHeader     = "X-Claude-Codex-Account-Pool"
	policyHeader   = "X-Claude-Codex-Fallback"
	servedBy       = "X-Claude-Codex-Served-By"
	sessionModel   = "X-Claude-Codex-Session-Model"
	maxRequestBody = 64 << 20
)

type poolAccount struct {
	Alias         string   `json:"alias"`
	Authorization string   `json:"authorization"`
	APIKey        *string  `json:"api_key"`
	BudgetUSD     *float64 `json:"budget_usd"`
}

// glue serves natively switched-on backends and hands every other request to the Rust router unchanged.
type glue struct {
	rust   http.Handler
	cpa    string            // CLIProxyAPI's loopback origin; "" when it is not running
	codex  func(string) bool // whether CLIProxyAPI serves this codex id
	native map[string]bool
	client *http.Client
	cool   cooldowns
	routes routes
	auth   *codexAuth
}

func (g *glue) ServeHTTP(w http.ResponseWriter, r *http.Request) {
	count := r.URL.Path == "/v1/messages/count_tokens"
	if r.Method != http.MethodPost || (r.URL.Path != "/v1/messages" && !count) {
		g.rust.ServeHTTP(w, r)
		return
	}
	body, err := io.ReadAll(http.MaxBytesReader(w, r.Body, maxRequestBody))
	if err != nil {
		writeError(w, http.StatusRequestEntityTooLarge, "request_too_large", "Request body exceeded the size limit", nil)
		return
	}
	p := g.plan(r.Header, body, count)
	if p == nil {
		var req struct{ Model string }
		_ = json.Unmarshal(body, &req)
		log.Printf("%s model=%s -> rust", r.URL.Path, req.Model)
		// Thinking signed by CLIProxyAPI means nothing to the Rust backends; Anthropic would 400 on it.
		if clean, changed := sanitize(body, isGlueSigned); changed {
			body = clean
		}
		r.Body, r.ContentLength = io.NopCloser(bytes.NewReader(body)), int64(len(body))
		r.Header.Del("Content-Length")
		g.rust.ServeHTTP(w, r)
		return
	}
	g.run(w, r, body, p)
}

type plan struct {
	requested, provider string
	steps               []step
	pool                []poolAccount
	policy              policy
	fallback            bool
	route               string
}

func (g *glue) backend(s step, provider string) string {
	switch {
	case s.account >= 0:
		return "anthropic"
	case s.original:
		return provider
	}
	return backendOf(s.model)
}

func (g *glue) serves(backend, model string) bool {
	return g.native[backend] && (backend != "codex" || g.codex(model))
}

// plan returns nil when the Rust router must serve the request: a backend not switched on, or a
// feature the glue leaves to Rust (Console keys and budgets, refusal reruns, thread deltas,
// documents, session model overrides, hosted-tool history for keyed vendors).
func (g *glue) plan(h http.Header, body []byte, count bool) *plan {
	if len(g.native) == 0 || h.Get(sessionModel) != "" {
		return nil
	}
	var req struct {
		Model  string `json:"model"`
		Thread struct {
			Type string `json:"type"`
		} `json:"thread"`
		Messages []struct {
			Content json.RawMessage `json:"content"`
		} `json:"messages"`
	}
	if json.Unmarshal(body, &req) != nil || req.Model == "" || req.Thread.Type == "continue" {
		return nil
	}
	hosted := false
	for _, m := range req.Messages {
		var blocks []struct {
			Type    string          `json:"type"`
			Content json.RawMessage `json:"content"`
		}
		_ = json.Unmarshal(m.Content, &blocks)
		for _, b := range blocks {
			if b.Type == "document" || bytes.Contains(b.Content, []byte(`"document"`)) || strings.Contains(b.Type, "x_search") {
				return nil
			}
			hosted = hosted || !slices.Contains([]string{"text", "image", "tool_use", "tool_result", "thinking", "redacted_thinking"}, b.Type)
		}
	}
	model := routeModel(req.Model)
	p := &plan{requested: model, provider: backendOf(model), steps: []step{{original: true, account: -1, model: model}}}
	if !g.serves(p.provider, model) {
		return nil
	}
	if raw := h.Get(poolHeader); raw != "" && json.Unmarshal([]byte(raw), &p.pool) == nil {
		p.policy = parsePolicy(h.Get(policyHeader))
		probe, ok := buildChain(p.provider, model, 1, p.policy)
		steps, ok2 := buildChain(p.provider, model, len(p.pool), p.policy)
		if !ok || !ok2 {
			return nil
		}
		if slices.ContainsFunc(probe, func(s step) bool { return !s.original }) {
			p.steps, p.fallback = steps, true
		}
		for _, a := range p.pool {
			if a.APIKey != nil || a.BudgetUSD != nil {
				return nil
			}
		}
	}
	for _, s := range p.steps {
		b := g.backend(s, p.provider)
		if !g.serves(b, s.model) || (b == "anthropic" && len(p.policy.OnRefusal) > 0 && !count) || (hosted && isKeyed(b)) {
			return nil
		}
	}
	if count && p.fallback {
		p.steps = slices.DeleteFunc(p.steps, func(s step) bool { return s.account < 0 || s.model != p.requested })
		if len(p.steps) == 0 {
			p.steps, p.fallback = []step{{original: true, account: -1, model: model}}, false
		}
	}
	if p.fallback && !count {
		if id := identity(h); id != "" {
			p.route = id + "\x00" + model
			p.steps = g.routes.reorder(p.route, p.steps, p.pool, model)
		}
	}
	return p
}

func identity(h http.Header) string {
	session, agent, parent := h.Get("X-Claude-Code-Session-Id"), h.Get("X-Claude-Code-Agent-Id"), h.Get("X-Claude-Code-Parent-Agent-Id")
	if session == "" || (agent == "" && parent != "") {
		return ""
	}
	return session + "\x00" + agent
}

func isKeyed(backend string) bool {
	return slices.ContainsFunc(keyedVendors, func(v keyedVendor) bool { return v.name == backend })
}

func owner(s step, p *plan, backend string) string {
	if s.account >= 0 {
		return p.pool[s.account].Alias
	}
	return backend
}

// run walks the plan the way fallback::dispatch does: 429, a Claude account's 401 or 404, and 5xx when
// enabled move on and cool the target; a 400/402/404 walks on while a later target remains.
func (g *glue) run(w http.ResponseWriter, r *http.Request, body []byte, p *plan) {
	count := r.URL.Path == "/v1/messages/count_tokens"
	if !p.fallback {
		resp := g.attempt(r, body, p, p.steps[0])
		if p.provider != "anthropic" {
			resp.Header.Set(servedBy, p.provider+"/"+p.requested)
		}
		log.Printf("%s model=%s -> %s %d", r.URL.Path, p.requested, p.provider, resp.StatusCode)
		copyResponse(w, resp)
		return
	}
	var rejection *http.Response
	skipped := false
	for i, s := range p.steps {
		backend := g.backend(s, p.provider)
		who := owner(s, p, backend)
		if (count && g.cool.cooling(who, "*")) || (!count && g.cool.cooling(who, s.model)) {
			skipped = true
			continue
		}
		resp := g.attempt(r, body, p, s)
		status, on := resp.StatusCode, p.policy.On
		quota := status == 429 && on.RateLimit
		rejected := s.account >= 0 && status == 401 && on.Auth
		serverError := status >= 500 && on.ServerError
		unavailable := s.account >= 0 && status == 404 && on.ModelUnavailable
		if !quota && !rejected && !serverError && !unavailable {
			if weak(status) && (status != 404 || on.ModelUnavailable) && i < len(p.steps)-1 {
				log.Printf("fallback target cannot serve the request: %s/%s %d", who, s.model, status)
				rejection = keepFirst(rejection, resp)
				continue
			}
			served := who + "/" + s.model
			if i > 0 && status < 300 {
				log.Printf("quota fallback: requested %s served by %s", p.requested, served)
			}
			resp.Header.Set(servedBy, served)
			log.Printf("%s model=%s -> %s %d", r.URL.Path, p.requested, served, status)
			complete := copyResponse(w, resp)
			if complete && status < 300 && p.route != "" {
				g.routes.complete(p.route, servedKey(s, p.pool))
			}
			discard(rejection)
			return
		}
		if !count && !serverError && !unavailable {
			until := g.cool.reject(who, s.model, resp.Header)
			log.Printf("cooling down %s/%s after %d until %s", who, s.model, status, until.Format(time.RFC3339))
		}
		rejection = keepStronger(rejection, resp)
	}
	if rejection != nil && !(rejection.StatusCode == 404 && skipped) {
		copyResponse(w, rejection)
		return
	}
	discard(rejection)
	log.Printf("%s model=%s -> every target cooling or refused", r.URL.Path, p.requested)
	writeError(w, 429, "rate_limit_error", "Every Claude account and fallback provider is rate limited", nil)
}

func weak(status int) bool { return status == 404 || status == 400 || status == 402 }

func keepFirst(prior, resp *http.Response) *http.Response {
	if prior != nil {
		discard(resp)
		return prior
	}
	return buffered(resp)
}

// keepStronger: lack of model access or credit must not hide a quota/auth failure (Claude Code retries a 429, not a 400).
func keepStronger(prior, resp *http.Response) *http.Response {
	if prior == nil || (weak(prior.StatusCode) && !weak(resp.StatusCode)) {
		discard(prior)
		return buffered(resp)
	}
	discard(resp)
	return prior
}

func buffered(resp *http.Response) *http.Response {
	b, _ := io.ReadAll(io.LimitReader(resp.Body, 1<<20))
	resp.Body.Close()
	resp.Body = io.NopCloser(bytes.NewReader(b))
	return resp
}

func discard(resp *http.Response) {
	if resp != nil {
		resp.Body.Close()
	}
}

// attempt sends one chain step; a transport failure becomes the 502 the Rust providers answer.
func (g *glue) attempt(r *http.Request, body []byte, p *plan, s step) *http.Response {
	backend := g.backend(s, p.provider)
	cross := backend != p.provider
	var resp *http.Response
	var err error
	switch {
	case backend == "anthropic":
		auth := ""
		if s.account >= 0 {
			auth = p.pool[s.account].Authorization
		}
		resp, err = g.anthropic(r, body, s.model, s.model != p.requested, p.provider != "anthropic", auth)
	case isKeyed(backend):
		resp, err = g.keyed(r, body, backend, s.model, cross)
	default:
		resp, err = g.viaCPA(r, body, backend, s.model, cross)
	}
	if err != nil {
		log.Printf("%s upstream connection failed: %v", backend, err)
		return errorResponse(http.StatusBadGateway, "api_error", backend+" upstream connection failed", nil)
	}
	return resp
}

func env(name, fallback string) string {
	if v := os.Getenv(name); v != "" {
		return v
	}
	return fallback
}

func (g *glue) anthropic(r *http.Request, body []byte, model string, rewrite, cross bool, auth string) (*http.Response, error) {
	out := body
	if rewrite {
		out = withModel(body, model, cross)
	}
	if clean, changed := sanitize(out, isForeignThinking); changed {
		out = clean
	}
	req, err := http.NewRequestWithContext(r.Context(), http.MethodPost,
		strings.TrimRight(env("CCP_ANTHROPIC_BASE_URL", "https://api.anthropic.com"), "/")+r.URL.RequestURI(), bytes.NewReader(out))
	if err != nil {
		return nil, err
	}
	req.Header = relayHeaders(r.Header)
	if auth != "" {
		req.Header.Set("Authorization", auth)
	}
	return g.client.Do(req)
}

func (g *glue) viaCPA(r *http.Request, body []byte, backend, model string, cross bool) (*http.Response, error) {
	out := withModel(body, model, cross)
	send := func() (*http.Response, error) {
		req, err := http.NewRequestWithContext(r.Context(), http.MethodPost, g.cpa+r.URL.RequestURI(), bytes.NewReader(out))
		if err != nil {
			return nil, err
		}
		for _, k := range []string{"Content-Type", "Accept", "Anthropic-Version", "Anthropic-Beta"} {
			if v := r.Header.Get(k); v != "" {
				req.Header.Set(k, v)
			}
		}
		req.Header.Set("User-Agent", "")
		return g.client.Do(req)
	}
	resp, err := send()
	// The Codex executor answered 401 on the token from auth.json: refresh once and retry, as the Rust codex does.
	if err == nil && resp.StatusCode == 401 && backend == "codex" && g.auth.forceRefresh(r.Context()) == nil {
		resp.Body.Close()
		resp, err = send()
	}
	return resp, err
}

var hopHeaders = []string{"Connection", "Keep-Alive", "Proxy-Authenticate", "Proxy-Authorization", "Te", "Trailer",
	"Transfer-Encoding", "Upgrade", "Proxy-Connection", "Content-Length"}

// relayHeaders is the passthrough's request header filter: hop-by-hop, framing and the router's own headers go.
func relayHeaders(in http.Header) http.Header {
	out := in.Clone()
	for _, f := range in.Values("Connection") {
		for _, name := range strings.Split(f, ",") {
			out.Del(strings.TrimSpace(name))
		}
	}
	for _, k := range append(hopHeaders, "X-Claude-Codex-Key", poolHeader, policyHeader, sessionModel) {
		out.Del(k)
	}
	if out.Get("User-Agent") == "" {
		out.Set("User-Agent", "")
	}
	if out.Get("Accept") == "" {
		out.Set("Accept", "*/*") // what reqwest sends on the Rust router's behalf
	}
	return out
}

// copyResponse streams resp to the client, flushing each read; true when the whole body arrived.
func copyResponse(w http.ResponseWriter, resp *http.Response) bool {
	defer resp.Body.Close()
	for k, v := range resp.Header {
		if !slices.Contains(hopHeaders, http.CanonicalHeaderKey(k)) {
			w.Header()[k] = v
		}
	}
	w.WriteHeader(resp.StatusCode)
	rc := http.NewResponseController(w)
	buf := make([]byte, 32<<10)
	for {
		n, err := resp.Body.Read(buf)
		if n > 0 {
			if _, werr := w.Write(buf[:n]); werr != nil {
				return false
			}
			_ = rc.Flush()
		}
		if err == io.EOF {
			return true
		}
		if err != nil {
			return false
		}
	}
}

func errorBody(kind, message string) []byte {
	b, _ := json.Marshal(map[string]any{"type": "error", "error": map[string]string{"type": kind, "message": message}})
	return b
}

func errorResponse(status int, kind, message string, h http.Header) *http.Response {
	if h == nil {
		h = http.Header{}
	}
	h.Set("Content-Type", "application/json")
	return &http.Response{StatusCode: status, Header: h, Body: io.NopCloser(bytes.NewReader(errorBody(kind, message)))}
}

func writeError(w http.ResponseWriter, status int, kind, message string, h http.Header) {
	copyResponse(w, errorResponse(status, kind, message, h))
}

// cooldowns: expiry per (account or backend, model); "*" covers every model. In memory only, like Rust.
type cooldowns struct {
	mu    sync.Mutex
	until map[[2]string]time.Time
}

func (c *cooldowns) cooling(who, model string) bool {
	c.mu.Lock()
	defer c.mu.Unlock()
	now := time.Now()
	for _, m := range []string{model, "*"} {
		if t, ok := c.until[[2]string{who, m}]; ok {
			if t.After(now) {
				return true
			}
			delete(c.until, [2]string{who, m})
		}
	}
	return false
}

// reject is fallback::cooldown_until: Anthropic's rejected-window reset (capped at 5 minutes), else retry-after, else 60 s.
func (c *cooldowns) reject(who, model string, h http.Header) time.Time {
	now := time.Now()
	num := func(name string) (int64, bool) {
		v, err := strconv.ParseUint(strings.TrimSpace(h.Get(name)), 10, 64)
		return int64(v), err == nil
	}
	rejected := h.Get("Anthropic-Ratelimit-Unified-Status") == "rejected"
	until := now.Add(60 * time.Second)
	if reset, ok := num("Anthropic-Ratelimit-Unified-Reset"); ok && rejected {
		until = time.Unix(reset, 0)
	} else if s, ok := num("Retry-After"); ok {
		until = now.Add(time.Duration(s) * time.Second)
	}
	if rejected && until.After(now.Add(5*time.Minute)) {
		until = now.Add(5 * time.Minute)
	}
	c.mu.Lock()
	defer c.mu.Unlock()
	if c.until == nil {
		c.until = map[[2]string]time.Time{}
	}
	c.until[[2]string{who, model}] = until
	return until
}

// routes remember which target finished a conversation's turn, keyed by conversation and requested model,
// so a recovered earlier target never switches the conversation back mid-task.
type routes struct {
	mu   sync.Mutex
	last map[string]routeEntry
}

type routeEntry struct {
	served string
	seen   time.Time
}

func servedKey(s step, pool []poolAccount) string {
	switch {
	case s.account >= 0:
		return "account\x00" + pool[s.account].Alias + "\x00" + s.model
	case s.original:
		return "original"
	}
	return "substitute\x00" + s.model
}

func (rt *routes) reorder(key string, steps []step, pool []poolAccount, requested string) []step {
	rt.mu.Lock()
	e, ok := rt.last[key]
	rt.mu.Unlock()
	if !ok || time.Since(e.seen) > 24*time.Hour {
		return steps
	}
	i := slices.IndexFunc(steps, func(s step) bool { return servedKey(s, pool) == e.served })
	if i < 0 {
		return steps
	}
	pinned := steps[i]
	steps = slices.Delete(slices.Clone(steps), i, i+1)
	front := 0
	if pinned.model != requested {
		front = slices.IndexFunc(steps, func(s step) bool { return s.model != requested })
		if front < 0 {
			front = len(steps)
		}
	}
	return slices.Insert(steps, front, pinned)
}

func (rt *routes) complete(key, served string) {
	rt.mu.Lock()
	defer rt.mu.Unlock()
	if rt.last == nil || len(rt.last) >= 10_000 {
		rt.last = map[string]routeEntry{} // shortcut: forget all routes at the cap; an LRU if that ever matters
	}
	rt.last[key] = routeEntry{served, time.Now()}
}

func init() {
	log.SetFlags(log.LstdFlags | log.Lmicroseconds)
	log.SetPrefix(fmt.Sprintf("glue[%d] ", os.Getpid()))
}
