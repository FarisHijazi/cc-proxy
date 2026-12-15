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
	// exhausted is the message of fallback::dispatch's own 429, the only 429 Rust sends without a served-by of its own.
	exhausted = "Every Claude account and fallback provider is rate limited"
)

type poolAccount struct {
	Alias         string   `json:"alias"`
	Authorization string   `json:"authorization"`
	APIKey        *string  `json:"api_key"`
	BudgetUSD     *float64 `json:"budget_usd"`
	Primary       bool     `json:"primary"`
}

// glue serves natively switched-on backends and hands every other target, or request, to the Rust router.
type glue struct {
	rust    http.Handler // the whole-request forwarder
	rustURL string       // the Rust router's loopback origin, for one-target forwards
	cpa     string       // CLIProxyAPI's loopback origin; "" when it is not running
	codex   func(string) bool
	native  map[string]bool
	client  *http.Client
	cool    cooldowns
	routes  routes
	auth    *codexAuth
	stats   stats
}

func (g *glue) ServeHTTP(w http.ResponseWriter, r *http.Request) {
	if r.Method == http.MethodGet && r.URL.Path == "/glue/stats" {
		w.Header().Set("Content-Type", "application/json")
		_, _ = w.Write(g.stats.json())
		return
	}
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
	p, why := g.plan(r.Header, body, count)
	if p == nil {
		g.whole(w, r, body, "", why)
		return
	}
	g.run(w, r, body, p)
}

// whole hands the request to the Rust router unchanged: Rust walks its own chain with its own cooldowns.
func (g *glue) whole(w http.ResponseWriter, r *http.Request, body []byte, backend, why string) {
	var req struct{ Model string }
	_ = json.Unmarshal(body, &req)
	if backend == "" {
		backend = familyOf(routeModel(req.Model))
	}
	g.stats.add(backend, "rust", "whole request: "+why)
	log.Printf("%s model=%s -> rust (whole request: %s)", r.URL.Path, req.Model, why)
	// Thinking signed by CLIProxyAPI means nothing to the Rust backends; Anthropic would 400 on it.
	if clean, changed := sanitize(body, isGlueSigned); changed {
		body = clean
	}
	r.Body, r.ContentLength = io.NopCloser(bytes.NewReader(body)), int64(len(body))
	r.Header.Del("Content-Length")
	g.rust.ServeHTTP(w, r)
}

type plan struct {
	requested, provider string
	steps               []step
	pool                []poolAccount
	rawPool             []json.RawMessage
	policy              policy
	fallback            bool // the chain does more than serve the request as routed
	bare                bool // a count no account can take: the provider answers, with no served-by (as Rust)
	threaded            bool
	hosted, xSearch     bool
	route               string
}

func (g *glue) backend(s step, provider string) string {
	switch {
	case s.account >= 0:
		return "anthropic"
	case s.original:
		return provider
	}
	return familyOf(s.model)
}

func (g *glue) serves(backend, model string) bool {
	return g.native[backend] && (backend != "codex" || g.codex(model))
}

// plan returns nil, and why, when the whole request must go to Rust: nothing is native, or something only Rust
// reads (a session model override, a native document, a model the glue cannot place).
func (g *glue) plan(h http.Header, body []byte, count bool) (*plan, string) {
	if len(g.native) == 0 {
		return nil, "nothing native"
	}
	if h.Get(sessionModel) != "" {
		return nil, "session model override"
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
	if json.Unmarshal(body, &req) != nil || req.Model == "" {
		return nil, "unreadable request"
	}
	p := &plan{threaded: req.Thread.Type == "continue"}
	for _, m := range req.Messages {
		var blocks []struct {
			Type    string          `json:"type"`
			Content json.RawMessage `json:"content"`
		}
		_ = json.Unmarshal(m.Content, &blocks)
		for _, b := range blocks {
			if b.Type == "document" || bytes.Contains(b.Content, []byte(`"document"`)) {
				return nil, "native document"
			}
			p.xSearch = p.xSearch || strings.Contains(b.Type, "x_search")
			p.hosted = p.hosted || !slices.Contains([]string{"text", "image", "tool_use", "tool_result", "thinking", "redacted_thinking"}, b.Type)
		}
	}
	model := routeModel(req.Model)
	p.requested, p.provider = model, familyOf(model)
	if p.provider == "" {
		return nil, "model unknown to the glue"
	}
	p.steps = []step{{original: true, account: -1, model: model}}
	if raw := h.Get(poolHeader); raw != "" && json.Unmarshal([]byte(raw), &p.pool) == nil && json.Unmarshal([]byte(raw), &p.rawPool) == nil {
		p.policy = parsePolicy(h.Get(policyHeader))
		if slices.ContainsFunc(buildChain(p.provider, model, 1, p.policy), func(s step) bool { return !s.original }) {
			p.steps, p.fallback = buildChain(p.provider, model, len(p.pool), p.policy), true
		}
	}
	if count && p.fallback {
		p.steps = slices.DeleteFunc(p.steps, func(s step) bool { return s.account < 0 || s.model != p.requested })
		if len(p.steps) == 0 {
			p.steps, p.fallback, p.bare = []step{{original: true, account: -1, model: model}}, false, true
		}
	}
	if p.fallback && !count {
		if id := identity(h); id != "" {
			p.route = id + "\x00" + model
			p.steps = g.routes.reorder(p.route, p.steps, p.pool, model)
		}
	}
	return p, ""
}

// forwardReason is "" when the glue serves this target itself, else why Rust serves it.
func (g *glue) forwardReason(s step, p *plan, count bool) string {
	b := backendOf(s.model)
	if s.account >= 0 {
		b = "anthropic"
		switch {
		case p.pool[s.account].APIKey != nil:
			return "console key"
		case p.pool[s.account].BudgetUSD != nil:
			return "budget"
		case len(p.policy.OnRefusal) > 0 && !count:
			return "on_refusal"
		}
	}
	switch {
	case !g.serves(b, s.model):
		return "backend not native"
	case p.xSearch:
		return "x_search history"
	case p.hosted && isKeyed(b):
		return "hosted tool history"
	}
	return ""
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
	if backend == "" {
		return s.model
	}
	return backend
}

// firstChoice is the target that owns a thread delta: the request as routed, or the primary Claude account.
func firstChoice(s step, p *plan) bool {
	return s.original || (s.account >= 0 && p.provider == "anthropic" && p.pool[s.account].Primary)
}

// run walks the plan the way fallback::dispatch does, target by target: the glue serves a native target and
// Rust serves any other one alone (forward). 429, a Claude account's 401 or 404, and 5xx when enabled move on
// and cool the target; a 400/402/404 walks on while a later target remains. The glue's cooldowns cover every
// target it walks; Rust's own only ever show up as a skip.
func (g *glue) run(w http.ResponseWriter, r *http.Request, body []byte, p *plan) {
	count := r.URL.Path == "/v1/messages/count_tokens"
	if !p.fallback {
		s := p.steps[0]
		if why := g.forwardReason(s, p, count); why != "" {
			g.whole(w, r, body, p.provider, why)
			return
		}
		resp := g.attempt(r, body, p, s)
		if p.provider != "anthropic" && !p.bare {
			resp.Header.Set(servedBy, p.provider+"/"+p.requested)
		}
		g.stats.add(p.provider, "native", "")
		log.Printf("%s model=%s -> %s %d (native)", r.URL.Path, p.requested, p.provider, resp.StatusCode)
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
		if p.threaded && !firstChoice(s, p) {
			if count {
				break
			}
			discard(rejection)
			log.Printf("%s model=%s -> thread delta cannot leave %s", r.URL.Path, p.requested, p.requested)
			copyResponse(w, threadUnsupported())
			return
		}
		why := g.forwardReason(s, p, count)
		var resp *http.Response
		if why == "" {
			resp = g.attempt(r, body, p, s)
		} else {
			resp = g.forward(r, body, p, s, i < len(p.steps)-1 && !p.threaded)
			if resp.StatusCode == 429 && resp.Header.Get(servedBy) == "" && bytes.Contains(peek(resp), []byte(exhausted)) {
				log.Printf("rust skipped %s/%s (its own cooldown, budget, or not routable)", who, s.model)
				g.stats.add(backend, "rust", "skipped")
				discard(resp)
				skipped = true
				continue
			}
		}
		via := "native"
		if why != "" {
			via = "rust"
		}
		g.stats.add(backend, via, why)
		status, on := resp.StatusCode, p.policy.On
		log.Printf("target %s/%s backend=%s via=%s%s status=%d", who, s.model, backend, via, paren(why), status)
		spent, unreadable := false, false
		if s.account >= 0 && p.pool[s.account].APIKey != nil && (status == 400 || status == 402) {
			spent, unreadable = keyRefusal(status, peek(resp))
		}
		quota := (status == 429 || spent || unreadable) && on.RateLimit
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
			if rs := resp.Header.Get(servedBy); why != "" && rs != "" {
				served = rs
			}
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
		// Rust already cooled a Console key that ran out of credit, for every model; nothing to add here.
		if !count && !serverError && !unavailable && !spent && !unreadable {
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
	writeError(w, 429, "rate_limit_error", exhausted, nil)
}

func paren(s string) string {
	if s == "" {
		return ""
	}
	return "(" + s + ")"
}

// sentinel is a pool member Rust skips without a call (its credential is not a valid header value). Put after
// the forwarded target, it keeps Rust's chain non-empty, so Rust fails fast instead of waiting out a provider's
// own retries, exactly as it does for a target with others after it.
var sentinel = json.RawMessage(`{"alias":"glue-sentinel","authorization":"\n"}`)

// forward has Rust serve one target of the glue's chain, through its fallback contract: the pool holds only that
// target's account (and the sentinel), the policy chain only that target. Rust applies everything it owns for the
// target (key signing and budget, on_refusal, its own model rewrite and thinking fit) and nothing else.
func (g *glue) forward(r *http.Request, body []byte, p *plan, s step, more bool) *http.Response {
	members, target := []json.RawMessage{}, s.model
	switch {
	case s.account >= 0:
		members = append(members, p.rawPool[s.account])
	case s.original:
		target = p.provider
	}
	targets := []string{target}
	if more {
		members = append(members, sentinel)
		if s.account < 0 {
			targets = append(targets, defaultTiers[0].Models["anthropic"]) // a claude-* target: one step per member, the sentinel
		}
	}
	pol := map[string]any{"chains": map[string][]string{normalize(p.requested): targets}, "on": p.policy.On}
	if s.account >= 0 && len(p.policy.OnRefusal) > 0 {
		pol["on_refusal"] = p.policy.OnRefusal
	}
	if clean, changed := sanitize(body, isGlueSigned); changed {
		body = clean
	}
	req, err := http.NewRequestWithContext(r.Context(), http.MethodPost, g.rustURL+r.URL.RequestURI(), bytes.NewReader(body))
	if err == nil {
		req.Header = r.Header.Clone()
		for _, k := range hopHeaders {
			req.Header.Del(k)
		}
		poolJSON, _ := json.Marshal(members)
		req.Header.Set(poolHeader, string(poolJSON))
		req.Header.Set(policyHeader, string(encode(pol)))
		var resp *http.Response
		if resp, err = g.client.Do(req); err == nil {
			return resp
		}
	}
	log.Printf("rust forward failed: %v", err)
	return errorResponse(http.StatusBadGateway, "api_error", "rust router connection failed", nil)
}

func threadUnsupported() *http.Response {
	b, _ := json.Marshal(map[string]any{"type": "error", "error": map[string]any{"type": "invalid_request_error",
		"message": "thread: this upstream does not keep thread state; resend the conversation",
		"details": map[string]string{"error_code": "thread_unsupported_request"}}})
	h := http.Header{"Content-Type": {"application/json"}, "X-Should-Retry": {"false"}}
	return &http.Response{StatusCode: 400, Header: h, Body: io.NopCloser(bytes.NewReader(b))}
}

// keyRefusal is fallback::refusal for a Console key's 400/402: spent credit, or a body that cannot be read.
func keyRefusal(status int, body []byte) (spent, unreadable bool) {
	var reply struct {
		Error struct{ Type, Message string } `json:"error"`
	}
	if json.Unmarshal(body, &reply) != nil {
		return false, true
	}
	m := strings.ToLower(reply.Error.Message)
	return reply.Error.Type == "billing_error" || status == 400 && reply.Error.Type == "invalid_request_error" &&
		(strings.Contains(m, "credit balance is too low") || strings.Contains(m, "reached your specified") && strings.Contains(m, "api usage limits")), false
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

// peek reads an error reply (at most 1 MiB) and puts it back.
func peek(resp *http.Response) []byte {
	b, _ := io.ReadAll(buffered(resp).Body)
	resp.Body = io.NopCloser(bytes.NewReader(b))
	return b
}

func discard(resp *http.Response) {
	if resp != nil {
		resp.Body.Close()
	}
}

// attempt sends one chain step; a transport failure becomes the 502 the Rust providers answer.
func (g *glue) attempt(r *http.Request, body []byte, p *plan, s step) *http.Response {
	backend := backendOf(s.model)
	if s.account >= 0 {
		backend = "anthropic"
	}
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

// stats counts attempts per backend, how they were served and why Rust served them: GET /glue/stats.
type stats struct {
	mu sync.Mutex
	n  map[string]int
}

func (s *stats) add(backend, via, why string) {
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.n == nil {
		s.n = map[string]int{}
	}
	s.n[backend+" "+via+paren(why)]++
}

func (s *stats) json() []byte {
	s.mu.Lock()
	defer s.mu.Unlock()
	return encode(s.n)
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
	if err == nil && backend != "codex" {
		resp = vendorError(resp)
	}
	return resp, err
}

// vendorError is the Rust openai_vendors mapping (gemini::vendor_error): a spent key or quota (401, 402, 403,
// 429) is a plain 429 with retry-after, a 400/404 about the model a 400, a 5xx a 502; the rest passes.
func vendorError(resp *http.Response) *http.Response {
	status := resp.StatusCode
	if status < 400 {
		return resp
	}
	text := strings.ToLower(string(peek(resp)))
	h := http.Header{}
	msg := "openai vendor upstream returned " + strconv.Itoa(status)
	switch {
	case status == 401 || status == 402 || status == 403 || status == 429:
		h.Set("Retry-After", env2(resp.Header.Get("Retry-After"), "60"))
		resp.Body.Close()
		return errorResponse(429, "rate_limit_error", msg, h)
	case (status == 400 || status == 404) && strings.Contains(text, "model"):
		resp.Body.Close()
		return errorResponse(400, "invalid_request_error", msg, nil)
	case status >= 500:
		resp.Body.Close()
		return errorResponse(502, "api_error", msg, nil)
	}
	return resp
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
