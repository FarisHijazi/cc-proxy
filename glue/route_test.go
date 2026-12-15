package main

import (
	"fmt"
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
		steps, ok := buildChain(c.provider, c.model, 2, parsePolicy(c.policy))
		if got := show(steps); !ok || got != c.want {
			t.Errorf("%s %s %s:\n got %q ok=%v\nwant %q", c.provider, c.model, c.policy, got, ok, c.want)
		}
	}
	// A target only the Rust router understands sends the whole request there.
	if _, ok := buildChain("anthropic", "claude-sonnet-4-6", 1, parsePolicy(`{"chains":{"claude":["accounts","cursor:claude-opus-5"]}}`)); ok {
		t.Error("a cursor target must not be planned natively")
	}
	if p := parsePolicy(`not json`); !p.On.RateLimit || !p.On.Auth || p.On.ServerError || !p.On.ModelUnavailable {
		t.Errorf("unreadable policy must keep the default triggers: %+v", p.On)
	}
	if p := parsePolicy(`{"on":{"server_error":true}}`); !p.On.RateLimit || !p.On.ServerError {
		t.Errorf("partial triggers keep the other defaults: %+v", p.On)
	}
}
