package main

import (
	"fmt"
	"os"
	"strings"
	"testing"
)

func show(steps []step) string {
	out := ""
	for _, s := range steps {
		switch {
		case s.original:
			out += "orig:" + s.model + " "
		case s.account >= 0:
			out += fmt.Sprintf("a%d:%s ", s.account, s.model)
		default:
			out += "sub:" + s.model + " "
		}
	}
	return out
}

func TestBackendOf(t *testing.T) {
	for model, want := range map[string]string{
		"claude-sonnet-4-6": "anthropic", "opus": "anthropic", "gpt-5.5": "codex", "gpt-6.1-sol-fast": "",
		"glm-5.1": "zai", "GLM-5.1": "", "MiniMax-M4": "minimax", "deepseek-v4-pro": "deepseek",
		"openrouter/qwen/qwen4-max": "openrouter", "openrouter/unlisted/model": "", "kimi-k3.1-pro": "",
		"composer-2.5": "", "cursor:claude-opus-5": "", "agy-api": "", "grok-4.5": "",
	} {
		if got := backendOf(model); got != want {
			t.Errorf("backendOf(%q) = %q, want %q", model, got, want)
		}
	}
	if routeModel("claude-opus-4-8") != "kimi-k3.1-pro" || routeModel("claude-opus-5-5[1m]") != "claude-opus-5-5" {
		t.Error("routeModel must strip [1m] and apply REROUTED_MODELS")
	}
}

func TestChains(t *testing.T) {
	cases := []struct{ provider, model, policy, want string }{
		// defaults: Claude accounts then the Codex tier cell; Codex then the Claude tier on each account
		{"anthropic", "claude-sonnet-4-6", ``, "a0:claude-sonnet-4-6 a1:claude-sonnet-4-6 sub:gpt-6-luna "},
		{"codex", "gpt-6.1-sol", ``, "orig:gpt-6.1-sol a0:claude-opus-5-5 a1:claude-opus-5-5 "},
		{"zai", "glm-5.1", ``, "orig:glm-5.1 a0:claude-sonnet-5-5 a1:claude-sonnet-5-5 sub:gpt-6-luna "},
		{"openrouter", "openrouter/qwen/qwen4-max", ``, "orig:openrouter/qwen/qwen4-max "},
		// Fable stays Fable: a model chain beats the family and adds nothing implicit
		{"anthropic", "claude-fable-5", `{"chains":{"claude-fable*":["accounts"]}}`, "a0:claude-fable-5 a1:claude-fable-5 "},
		// a Chinese-vendor chain is honoured exactly: no American target appears that it did not name
		{"zai", "glm-5.1", `{"chains":{"glm-*":["zai","deepseek-v4-pro"]}}`, "orig:glm-5.1 sub:deepseek-v4-pro "},
		{"anthropic", "claude-sonnet-4-6", `{"chains":{"claude":["accounts:1","codex","accounts"]}}`,
			"a0:claude-sonnet-4-6 sub:gpt-6-luna a1:claude-sonnet-4-6 "},
		{"codex", "gpt-5.5", `{"chains":{"*":["accounts","codex"]}}`, "orig:gpt-5.5 "},
		{"anthropic", "claude-sonnet-4-6", `{"chains":{"claude":["accounts","zai"]}}`, "a0:claude-sonnet-4-6 a1:claude-sonnet-4-6 "},
		{"anthropic", "claude-sonnet-4-6", `{"tiers":[{"name":"x","match":["sonnet"],"models":{"anthropic":"claude-x","codex":"gpt-5.5"}}]}`,
			"a0:claude-sonnet-4-6 a1:claude-sonnet-4-6 sub:gpt-5.5 "},
	}
	for _, c := range cases {
		if got := show(buildChain(c.provider, c.model, 2, parsePolicy(c.policy))); got != c.want {
			t.Errorf("%s %s %s:\n got %q\nwant %q", c.provider, c.model, c.policy, got, c.want)
		}
	}
	// A target only the Rust router understands is still a step of the glue's walk.
	if got := show(buildChain("anthropic", "claude-sonnet-4-6", 1, parsePolicy(`{"chains":{"claude":["accounts","cursor:claude-opus-5"]}}`))); got != "a0:claude-sonnet-4-6 sub:cursor:claude-opus-5 " {
		t.Errorf("cursor target: %q", got)
	}
	if p := parsePolicy(`not json`); !p.On.RateLimit || !p.On.Auth || p.On.ServerError || !p.On.ModelUnavailable {
		t.Errorf("unreadable policy must keep the default triggers: %+v", p.On)
	}
	if p := parsePolicy(`{"on":{"server_error":true}}`); !p.On.RateLimit || !p.On.ServerError {
		t.Errorf("partial triggers keep the other defaults: %+v", p.On)
	}
}

func TestFamilyOf(t *testing.T) {
	for model, want := range map[string]string{
		"claude-opus-5-5": "anthropic", "sol": "codex", "gpt-6.1-sol-fast": "codex", "kimi-k3.1-pro": "kimi", "k3": "kimi",
		"cursor:grok-4.7-high": "cursor", "cursor-cli-agent:x": "cursor", "agy-api": "agy-api", "agy-api:gemini-3-flash": "agy-api",
		"agy": "agy", "grok-4.7": "grok", "gemini-3-pro": "gemini", "MiniMax-M4": "minimax", "glm-5.4": "zai",
		"openrouter/unlisted/model": "openrouter", "GLM-5.1": "", "mystery": "",
	} {
		if got := familyOf(model); got != want {
			t.Errorf("familyOf(%q) = %q, want %q", model, got, want)
		}
	}
}

// livePolicy is the owner's fallback section as the dashboard wrote it on 15 Dec 2026 (chains, triggers, tiers).
func livePolicy(t *testing.T) policy {
	b, err := os.ReadFile("testdata/live_policy.json")
	if err != nil {
		t.Fatal(err)
	}
	return parsePolicy(string(b))
}

func TestLiveChains(t *testing.T) {
	live := livePolicy(t)
	american := []string{"claude-", "gpt-", "cursor", "gemini", "grok", "agy", "nvidia/", "kilo/", "openrouter/"}
	for _, c := range []struct{ provider, model, want string }{
		// an OpenRouter model has no chain of its own: it inherits "*", Cursor and agy included
		{"openrouter", "openrouter/meta/muse-ember-1.1:free",
			"orig:openrouter/meta/muse-ember-1.1:free sub:cursor:grok-4.7-high sub:MiniMax-M4 sub:agy-api sub:agy "},
		// Fable never leaves Fable: its accounts, then Cursor's Fable, nothing else
		{"anthropic", "claude-fable-5-1", "a0:claude-fable-5-1 a1:claude-fable-5-1 sub:cursor:claude-fable-5-1-thinking-xhigh "},
		{"anthropic", "claude-opus-5-5", "a0:claude-opus-5-5 a1:claude-opus-5-5 sub:cursor:claude-opus-5-thinking-xhigh sub:gpt-6-astra " +
			"sub:cursor:grok-4.7-high sub:kimi-k3.1-pro sub:glm-5.4 sub:deepseek-v4-pro sub:MiniMax-M4 sub:nvidia/moonshotai/kimi-k3.1-pro " +
			"sub:token-harbor/deepseek-v4.1-flash:free sub:zro/deepseek-v4.1-flash sub:kilo/nvidia/nemotron-3.5-super-vl:free " +
			"sub:openrouter/nvidia/nemotron-3-ultra-550b-a55b:free "},
		// Chinese-vendor chains reach only Chinese vendors
		{"zai", "glm-5.4", "orig:glm-5.4 sub:kimi-k3.1-pro sub:MiniMax-M4 sub:deepseek-v4-pro "},
		{"kimi", "kimi-k3.1-pro", "orig:kimi-k3.1-pro sub:glm-5.4 sub:MiniMax-M4 sub:deepseek-v4-pro "},
		{"minimax", "MiniMax-M4", "orig:MiniMax-M4 sub:glm-5.4 sub:kimi-k3.1-pro sub:deepseek-v4-pro "},
		{"deepseek", "deepseek-v4-pro", "orig:deepseek-v4-pro sub:glm-5.4 sub:kimi-k3.1-pro sub:MiniMax-M4 "},
	} {
		steps := buildChain(c.provider, c.model, 2, live)
		if got := show(steps); got != c.want {
			t.Errorf("%s:\n got %q\nwant %q", c.model, got, c.want)
		}
		for _, s := range steps {
			switch {
			case strings.HasPrefix(c.model, "claude-fable") && !strings.Contains(s.model, "fable"):
				t.Errorf("%s left Fable for %s", c.model, s.model)
			case c.provider != "anthropic" && c.provider != "openrouter":
				for _, a := range american {
					if strings.HasPrefix(s.model, a) {
						t.Errorf("%s reached American model %s", c.model, s.model)
					}
				}
			}
		}
	}
}
