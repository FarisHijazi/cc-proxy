package main

// Everything that touches CLIProxyAPI lives here. Three things are not part of its documented SDK
// contract; selfCheck fails startup loudly when an upgrade breaks one of them:
//  1. a codex Auth registered at runtime takes its bearer from Metadata["access_token"] and
//     Metadata["account_id"], and its upstream from Attributes["base_url"];
//  2. WithExecutorWrapper is called with the identifier "codex" for the Codex executor;
//  3. that auth gets the Codex model list from the embedded catalog under client id "codex-cli".

import (
	"context"
	"encoding/base64"
	"encoding/json"
	"errors"
	"fmt"
	"net"
	"net/http"
	"net/url"
	"os"
	"path/filepath"
	"regexp"
	"strings"
	"sync"
	"sync/atomic"
	"syscall"
	"time"

	"github.com/router-for-me/CLIProxyAPI/v8/sdk/api"
	"github.com/router-for-me/CLIProxyAPI/v8/sdk/cliproxy"
	sdkAuth "github.com/router-for-me/CLIProxyAPI/v8/sdk/cliproxy/auth"
	cpx "github.com/router-for-me/CLIProxyAPI/v8/sdk/cliproxy/executor"
	"github.com/router-for-me/CLIProxyAPI/v8/sdk/config"
	"github.com/router-for-me/CLIProxyAPI/v8/sdk/logging"
	"github.com/sirupsen/logrus"
)

const codexClientID = "codex-cli"

var codexWrapped atomic.Bool

// startCPA runs CLIProxyAPI unmodified on a loopback port for the Codex and OpenAI-vendor backends and
// returns its origin. Keys stay in memory; the on-disk config holds none.
func startCPA(ctx context.Context, dir string, native map[string]bool, auth *codexAuth) (string, error) {
	port, err := freePort()
	if err != nil {
		return "", err
	}
	missing := filepath.Join(dir, "no-catalog.json") // a local catalog path that never exists: embedded catalogs, no fetch
	yaml := fmt.Sprintf(`host: 127.0.0.1
port: %d
auth-dir: %q
request-retry: 0
usage-statistics-enabled: false
logging-to-file: false
remote-management: {allow-remote: false, secret-key: "", disable-control-panel: true, disable-auto-update-panel: true}
models: {catalog: %q, codex-catalog: %q, devin-catalog: %q}
`, port, filepath.Join(dir, "auths"), missing, missing, missing)
	path := filepath.Join(dir, "config.yaml")
	if err := os.WriteFile(path, []byte(yaml), 0o600); err != nil {
		return "", err
	}
	cfg, err := config.LoadConfig(path)
	if err != nil {
		return "", err
	}
	for _, v := range openAIVendors {
		if !native[v.name] {
			continue
		}
		entry := config.OpenAICompatibility{Name: v.name, BaseURL: env(v.baseEnv, v.baseURL),
			Headers: map[string]string{"User-Agent": "cc-proxy-glue"}} // Cloudflare in front of Zro refuses a request without one
		key := "" // a keyless row (kilo) sends none
		if keys := readKeys(v.name); len(keys) > 0 {
			key = keys[0]
		}
		entry.APIKeyEntries = []config.OpenAICompatibilityAPIKey{{APIKey: key}}
		for _, id := range v.models {
			entry.Models = append(entry.Models, config.OpenAICompatibilityModel{Name: id, Alias: v.name + "/" + id})
		}
		cfg.OpenAICompatibility = append(cfg.OpenAICompatibility, entry)
	}
	logrus.AddHook(redactKeys{})
	core := sdkAuth.NewManager(nil, nil, nil)
	ready := make(chan error, 1)
	svc, err := cliproxy.NewBuilder().
		WithConfig(cfg).
		WithConfigPath(path).
		WithCoreAuthManager(core).
		WithExecutorWrapper(func(provider string, ex sdkAuth.ProviderExecutor) sdkAuth.ProviderExecutor {
			if provider != "codex" {
				return nil
			}
			codexWrapped.Store(true)
			return codexExecutor{ex, auth}
		}).
		// The glue owns cooldowns and fallback: CLIProxyAPI must never cool an auth or quota a model itself.
		WithResultPolicy(sdkAuth.ResultPolicyFunc(func(_ context.Context, r sdkAuth.Result) sdkAuth.Result {
			r.Success, r.Error, r.RetryAfter = true, nil, nil
			return r
		})).
		// No request logger at all: the default one writes whole conversations to error logs.
		WithServerOptions(api.WithRequestLoggerFactory(func(*config.Config, string) logging.RequestLogger { return nil })).
		// Registered here, before the file watcher starts and reconciles the auth list.
		WithHooks(cliproxy.Hooks{OnAfterStart: func(*cliproxy.Service) {
			var err error
			if native["codex"] {
				err = registerCodex(ctx, core, auth)
			}
			ready <- err
		}}).
		Build()
	if err != nil {
		return "", err
	}
	go func() {
		if err := svc.Run(ctx); err != nil && !errors.Is(err, context.Canceled) {
			fmt.Fprintln(os.Stderr, "glue: CLIProxyAPI stopped:", err)
			_ = syscall.Kill(os.Getpid(), syscall.SIGTERM) // a clean stop, which also stops the Rust router

		}
	}()
	select {
	case err := <-ready:
		if err != nil {
			return "", err
		}
	case <-time.After(30 * time.Second):
		return "", errors.New("CLIProxyAPI did not start within 30 s")
	}
	return fmt.Sprintf("http://127.0.0.1:%d", port), selfCheck(native["codex"])
}

// redactKeys drops the masked API key CLIProxyAPI puts in its upstream-failure warnings (auth=api_key=sk-...).
type redactKeys struct{}

var maskedKey = regexp.MustCompile(`api_key=\S+`)

func (redactKeys) Levels() []logrus.Level { return logrus.AllLevels }

func (redactKeys) Fire(e *logrus.Entry) error {
	e.Message = maskedKey.ReplaceAllString(e.Message, "api_key=<redacted>")
	for k, v := range e.Data {
		if s, ok := v.(string); ok {
			e.Data[k] = maskedKey.ReplaceAllString(s, "api_key=<redacted>")
		}
	}
	return nil
}

func registerCodex(ctx context.Context, core *sdkAuth.Manager, auth *codexAuth) error {
	_, account, err := auth.token(ctx, "")
	if err != nil {
		return err
	}
	attrs := map[string]string{"runtime_only": "true"}
	// CCP_CODEX_BASE_URL names the Rust router's full endpoint; CLIProxyAPI appends /responses itself.
	if base := os.Getenv("CCP_CODEX_BASE_URL"); base != "" {
		attrs["base_url"] = strings.TrimSuffix(strings.TrimRight(base, "/"), "/responses")
	}
	_, err = core.Register(ctx, &sdkAuth.Auth{ID: codexClientID, Provider: "codex", Status: sdkAuth.StatusActive, Attributes: attrs,
		Metadata: map[string]any{"type": "codex", "access_token": "set-per-request", "account_id": account}})
	return err
}

// selfCheck turns a silently broken internal of a newer CLIProxyAPI into a startup failure.
func selfCheck(codex bool) error {
	if !codex {
		return nil
	}
	deadline := time.Now().Add(10 * time.Second)
	for len(cliproxy.GlobalModelRegistry().GetModelsForClient(codexClientID)) == 0 && time.Now().Before(deadline) {
		time.Sleep(50 * time.Millisecond)
	}
	switch {
	case !codexWrapped.Load():
		return errors.New("self-check: CLIProxyAPI never offered its codex executor to WithExecutorWrapper")
	case len(cliproxy.GlobalModelRegistry().GetModelsForClient(codexClientID)) == 0:
		return errors.New("self-check: CLIProxyAPI registered no Codex models for the runtime codex auth")
	}
	return nil
}

func codexServes(model string) bool {
	return cliproxy.GlobalModelRegistry().ClientSupportsModel(codexClientID, model)
}

// codexExecutor is CLIProxyAPI's own Codex executor with the Codex CLI's current token put on each call.
type codexExecutor struct {
	sdkAuth.ProviderExecutor
	auth *codexAuth
}

func (e codexExecutor) signed(ctx context.Context, a *sdkAuth.Auth) (*sdkAuth.Auth, error) {
	access, account, err := e.auth.token(ctx, "")
	if err != nil {
		return nil, err
	}
	c := a.Clone()
	c.Metadata["access_token"], c.Metadata["account_id"] = access, account
	return c, nil
}

func (e codexExecutor) Execute(ctx context.Context, a *sdkAuth.Auth, r cpx.Request, o cpx.Options) (cpx.Response, error) {
	c, err := e.signed(ctx, a)
	if err != nil {
		return cpx.Response{}, err
	}
	return e.ProviderExecutor.Execute(ctx, c, r, o)
}

func (e codexExecutor) ExecuteStream(ctx context.Context, a *sdkAuth.Auth, r cpx.Request, o cpx.Options) (*cpx.StreamResult, error) {
	c, err := e.signed(ctx, a)
	if err != nil {
		return nil, err
	}
	return e.ProviderExecutor.ExecuteStream(ctx, c, r, o)
}

// Refresh is a no-op: the token belongs to the Codex CLI's file, which codexAuth refreshes and writes back.
func (codexExecutor) Refresh(_ context.Context, a *sdkAuth.Auth) (*sdkAuth.Auth, error) {
	return a, nil
}

// codexAuth reads ~/.codex/auth.json on every call and, like the Rust codex provider, refreshes a token
// within 5 minutes of expiry and writes the rotated tokens back so the Codex CLI keeps working.
// With CCP_CODEX_EXTERNAL_REFRESH set it never refreshes: the account proxy owns the file.
type codexAuth struct {
	path, tokenURL string
	external       bool
	client         *http.Client
	mu             sync.Mutex
}

func newCodexAuth(client *http.Client) *codexAuth {
	path := os.Getenv("CCP_CODEX_AUTH_FILE")
	if path == "" {
		home, _ := os.UserHomeDir()
		path = filepath.Join(env("CODEX_HOME", filepath.Join(home, ".codex")), "auth.json")
	}
	return &codexAuth{path: path, tokenURL: "https://auth.openai.com/oauth/token", client: client,
		external: os.Getenv("CCP_CODEX_EXTERNAL_REFRESH") != ""}
}

func (c *codexAuth) forceRefresh(ctx context.Context) error {
	doc, err := c.read()
	if err != nil {
		return err
	}
	_, _, err = c.token(ctx, field(doc, "access_token"))
	return err
}

func (c *codexAuth) read() (map[string]any, error) {
	b, err := os.ReadFile(c.path)
	if err != nil {
		return nil, fmt.Errorf("no Codex credentials at %s: log in with the Codex CLI", c.path)
	}
	doc, ok := decode(b)
	if !ok || field(doc, "access_token") == "" {
		return nil, fmt.Errorf("%s holds no Codex access token", c.path)
	}
	return doc, nil
}

func field(doc map[string]any, name string) string {
	tokens, _ := doc["tokens"].(map[string]any)
	s, _ := tokens[name].(string)
	return s
}

// token returns the access token and account id; rejected names a token upstream refused, to force a refresh.
func (c *codexAuth) token(ctx context.Context, rejected string) (string, string, error) {
	c.mu.Lock()
	defer c.mu.Unlock()
	doc, err := c.read()
	if err != nil {
		return "", "", err
	}
	access, refresh := field(doc, "access_token"), field(doc, "refresh_token")
	account := field(doc, "account_id")
	if account == "" {
		auth, _ := claim(field(doc, "id_token"))["https://api.openai.com/auth"].(map[string]any)
		account, _ = auth["chatgpt_account_id"].(string)
	}
	exp := time.Now().Add(time.Hour)
	if e, ok := claim(access)["exp"].(float64); ok {
		exp = time.Unix(int64(e), 0)
	}
	switch {
	case rejected == "" && time.Until(exp) > 5*time.Minute, rejected != "" && rejected != access:
		return access, account, nil
	case c.external && (rejected != "" || !exp.After(time.Now())):
		return "", "", fmt.Errorf("the Codex token in %s is expired or rejected and CCP_CODEX_EXTERNAL_REFRESH forbids refreshing it", c.path)
	case c.external:
		return access, account, nil
	case refresh == "":
		return "", "", errors.New("no Codex refresh token stored; run codex login")
	}
	form := url.Values{"client_id": {"app_EMoamEEZ73f0CkXaXp7hrann"}, "grant_type": {"refresh_token"}, "refresh_token": {refresh}}
	req, err := http.NewRequestWithContext(ctx, http.MethodPost, c.tokenURL, strings.NewReader(form.Encode()))
	if err != nil {
		return "", "", err
	}
	req.Header.Set("Content-Type", "application/x-www-form-urlencoded")
	resp, err := c.client.Do(req)
	if err != nil {
		return "", "", fmt.Errorf("codex refresh network error: %w", err)
	}
	defer resp.Body.Close()
	var t struct {
		AccessToken  string `json:"access_token"`
		RefreshToken string `json:"refresh_token"`
	}
	if resp.StatusCode != 200 || json.NewDecoder(resp.Body).Decode(&t) != nil || t.AccessToken == "" || t.RefreshToken == "" {
		return "", "", fmt.Errorf("codex token refresh failed: %d", resp.StatusCode)
	}
	tokens := doc["tokens"].(map[string]any)
	tokens["access_token"], tokens["refresh_token"] = t.AccessToken, t.RefreshToken
	if account != "" {
		tokens["account_id"] = account
	}
	doc["last_refresh"] = time.Now().UTC().Format(time.RFC3339Nano)
	return t.AccessToken, account, writeAtomic(c.path, doc)
}

func claim(jwt string) map[string]any {
	parts := strings.Split(jwt, ".")
	if len(parts) != 3 {
		return nil
	}
	b, err := base64.RawURLEncoding.DecodeString(strings.TrimRight(parts[1], "="))
	if err != nil {
		return nil
	}
	var m map[string]any
	_ = json.Unmarshal(b, &m)
	return m
}

func writeAtomic(path string, doc map[string]any) error {
	b, err := json.MarshalIndent(doc, "", "  ")
	if err != nil {
		return err
	}
	tmp, err := os.CreateTemp(filepath.Dir(path), ".auth.json.*")
	if err != nil {
		return err
	}
	defer os.Remove(tmp.Name())
	if _, err := tmp.Write(b); err != nil {
		tmp.Close()
		return err
	}
	if err := tmp.Close(); err != nil {
		return err
	}
	return os.Rename(tmp.Name(), path)
}

func freePort() (int, error) {
	l, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		return 0, err
	}
	defer l.Close()
	return l.Addr().(*net.TCPAddr).Port, nil
}
