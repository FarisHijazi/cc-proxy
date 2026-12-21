// Command glue is a drop-in for `claude-codex serve`. It serves the backends named in CCP_GLUE_NATIVE
// itself, Codex and the OpenAI vendors through an unmodified CLIProxyAPI, and forwards every other
// request, byte for byte, to the Rust router it starts and supervises on a loopback port.
package main

import (
	"context"
	"errors"
	"flag"
	"fmt"
	"log"
	"maps"
	"net"
	"net/http"
	"net/http/httputil"
	"net/url"
	"os"
	"os/exec"
	"os/signal"
	"path/filepath"
	"slices"
	"strconv"
	"strings"
	"syscall"
	"time"
)

func main() {
	if len(os.Args) < 2 || os.Args[1] != "serve" {
		fmt.Fprintln(os.Stderr, "usage: glue serve [--port N] [--no-monitor] [--rust-bin PATH]")
		os.Exit(2)
	}
	fs := flag.NewFlagSet("serve", flag.ExitOnError)
	port := fs.Int("port", 0, "listen port (default $PORT, else 18765)")
	fs.Bool("no-monitor", false, "accepted for compatibility; the glue has no monitor")
	rustBin := fs.String("rust-bin", env("CCP_GLUE_RUST_BIN", "claude-codex-fork"), "the Rust router that serves every forwarded request")
	_ = fs.Parse(os.Args[2:])
	if *port == 0 {
		*port, _ = strconv.Atoi(env("PORT", "18765"))
	}
	ctx, stop := signal.NotifyContext(context.Background(), os.Interrupt, syscall.SIGTERM)
	defer stop()
	if err := serve(ctx, *port, *rustBin); err != nil && !errors.Is(err, http.ErrServerClosed) {
		log.Print(err)
		os.Exit(1)
	}
}

func serve(ctx context.Context, port int, rustBin string) error {
	transport := http.DefaultTransport.(*http.Transport).Clone()
	transport.DisableCompression = true // relay bytes as sent; never decode a body on the way through
	client := &http.Client{Transport: transport, CheckRedirect: func(*http.Request, []*http.Request) error { return http.ErrUseLastResponse }}
	ctx, cancel := context.WithCancel(ctx)
	rust, rustURL, done, err := superviseRust(ctx, rustBin, transport)
	defer func() { cancel(); <-done }() // never leave the Rust router behind, whatever ends the glue
	if err != nil {
		return err
	}
	g := &glue{rust: rust, rustURL: rustURL, client: client, native: nativeBackends(), auth: newCodexAuth(client), codex: func(string) bool { return false }}
	if needsCPA(g.native) {
		dir, err := os.MkdirTemp(env("CCP_GLUE_STATE_DIR", os.TempDir()), "ccp-glue-")
		if err != nil {
			return err
		}
		defer os.RemoveAll(dir)
		if g.cpa, err = startCPA(ctx, dir, g.native, g.auth); err != nil {
			return fmt.Errorf("CLIProxyAPI: %w", err)
		}
		g.codex = codexServes
	}
	log.Printf("serving natively: %v; forwarding everything else to %s", slices.Sorted(maps.Keys(g.native)), rustBin)
	srv := &http.Server{Addr: net.JoinHostPort(env("CCP_BIND_ADDRESS", "127.0.0.1"), strconv.Itoa(port)), Handler: g}
	go func() { <-ctx.Done(); _ = srv.Close() }()
	return srv.ListenAndServe()
}

// nativeBackends reads CCP_GLUE_NATIVE (comma-separated backend names, default none). A backend is left on
// Rust whenever a Rust setting the glue does not implement would change how it answers.
func nativeBackends() map[string]bool {
	known := []string{"anthropic", "codex"}
	for _, v := range keyedVendors {
		known = append(known, v.name)
	}
	for _, v := range openAIVendors {
		known = append(known, v.name)
	}
	set := map[string]bool{}
	for _, name := range strings.Split(os.Getenv("CCP_GLUE_NATIVE"), ",") {
		name = strings.TrimSpace(name)
		if name != "" && !slices.Contains(known, name) {
			log.Printf("CCP_GLUE_NATIVE: unknown backend %q ignored (known: %s)", name, strings.Join(known, ","))
		} else if name != "" {
			set[name] = true
		}
	}
	cfg, _ := decodeFile(filepath.Join(configDir(), "config.json"))
	for _, k := range []string{"CCP_AUTH_TOKEN", "CCP_AUTH_TOKEN_FILE", "CCP_AUTO_REVIEW_MODEL", "CCP_ALIAS_PROVIDER", "auth", "autoReviewModel", "aliasProvider"} {
		if os.Getenv(k) != "" || cfg[k] != nil {
			log.Printf("%s is set: every request goes to the Rust router", k)
			return nil
		}
	}
	if os.Getenv("CCP_ANTHROPIC_PROXY") != "" {
		delete(set, "anthropic")
	}
	for _, kv := range os.Environ() {
		name, _, _ := strings.Cut(kv, "=")
		if strings.HasPrefix(name, "CCP_CODEX_") && !slices.Contains([]string{"CCP_CODEX_BASE_URL", "CCP_CODEX_AUTH_FILE",
			"CCP_CODEX_EXTERNAL_REFRESH", "CCP_CODEX_RESPONSES_API", "CCP_CODEX_TRANSPORT"}, name) || cfg["codex"] != nil {
			delete(set, "codex")
		}
	}
	for _, v := range openAIVendors {
		if set[v.name] && !v.keyless && len(readKeys(v.name)) == 0 {
			delete(set, v.name)
		}
	}
	return set
}

func needsCPA(native map[string]bool) bool {
	for name := range native {
		if name == "codex" || slices.ContainsFunc(openAIVendors, func(v openAIVendor) bool { return v.name == name }) {
			return true
		}
	}
	return false
}

func decodeFile(path string) (map[string]any, bool) {
	b, err := os.ReadFile(path)
	if err != nil {
		return nil, false
	}
	return decode(b)
}

// superviseRust starts `<bin> serve --no-monitor --port <loopback>` with the glue's own environment,
// restarts it if it exits, and stops it when ctx ends. done closes once it has exited for good.
func superviseRust(ctx context.Context, bin string, transport http.RoundTripper) (http.Handler, string, <-chan struct{}, error) {
	done := make(chan struct{})
	port, err := freePort()
	if err != nil {
		close(done)
		return nil, "", done, err
	}
	go func() {
		defer close(done)
		for ctx.Err() == nil {
			cmd := exec.CommandContext(ctx, bin, "serve", "--no-monitor", "--port", strconv.Itoa(port))
			cmd.Env = append(os.Environ(), "CCP_BIND_ADDRESS=127.0.0.1")
			cmd.Stdout, cmd.Stderr = os.Stderr, os.Stderr
			cmd.Cancel = func() error { return cmd.Process.Signal(syscall.SIGTERM) }
			cmd.WaitDelay = 10 * time.Second
			err := cmd.Run()
			if ctx.Err() == nil {
				log.Printf("Rust router exited (%v); restarting in 1 s", err)
				select {
				case <-ctx.Done():
				case <-time.After(time.Second):
				}
			}
		}
	}()
	addr := net.JoinHostPort("127.0.0.1", strconv.Itoa(port))
	for deadline := time.Now().Add(60 * time.Second); ; {
		if c, err := net.DialTimeout("tcp", addr, time.Second); err == nil {
			c.Close()
			break
		}
		if time.Now().After(deadline) || ctx.Err() != nil {
			return nil, "", done, fmt.Errorf("the Rust router %s did not listen on %s", bin, addr)
		}
		time.Sleep(100 * time.Millisecond)
	}
	target := &url.URL{Scheme: "http", Host: addr}
	return &httputil.ReverseProxy{
		Rewrite:       func(r *httputil.ProxyRequest) { r.SetURL(target); r.Out.Host = r.In.Host },
		Transport:     transport,
		FlushInterval: -1,
	}, target.String(), done, nil
}
