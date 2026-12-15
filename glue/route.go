package main

import (
	"encoding/json"
	"slices"
	"strconv"
	"strings"
)

// The routing and chain rules below mirror src/registry.rs and src/fallback.rs on origin/main.
// "" from backendOf means "the Rust router decides" and always forwards.

var anthropicAliases = []string{"haiku", "claude-haiku-4-5", "claude-haiku-4-5-20251001", "sonnet", "claude-sonnet-4-6",
	"claude-sonnet-5", "opus", "claude-opus-4-7", "claude-opus-4-8", "claude-opus-5", "claude-opus-5-5", "fable", "claude-fable-5"}

// registry::REROUTED_MODELS
var rerouted = map[string]string{"claude-opus-4-8": "kimi-k3.1-pro"}

// codex model_allowlist::ALLOWED_MODELS; tier suffixes, family aliases and catalog ids stay on Rust.
var codexModels = []string{"gpt-5.2", "gpt-5.3-codex", "gpt-5.3-codex-spark", "gpt-5.4", "gpt-5.4-mini", "gpt-5.5",
	"gpt-5.6-luna", "gpt-5.6-sol", "gpt-5.6-terra", "gpt-6-luna", "gpt-6-sol", "gpt-6-astra", "gpt-6.1-sol",
	"gpt-6.1-terra", "gpt-6.2-astra", "gpt-6.2-sol"}

// keyed relay vendors (src/providers/keyed).
type keyedVendor struct {
	name, prefix, baseEnv, baseURL, vendor, label string
	unusable                                      []string // vendor error codes meaning key, plan or balance trouble
}

var keyedVendors = []keyedVendor{
	{"zai", "glm-", "CCP_ZAI_BASE_URL", "https://api.z.ai/api/anthropic", "Z.ai", "Z.ai GLM", []string{"1113", "1309", "1311"}},
	{"minimax", "minimax-", "CCP_MINIMAX_BASE_URL", "https://api.minimax.io/anthropic", "MiniMax", "MiniMax",
		[]string{"1004", "1008", "2049", "2053", "2056", "2057", "2061", "2067", "2068"}},
	{"deepseek", "deepseek-", "CCP_DEEPSEEK_BASE_URL", "https://api.deepseek.com/anthropic", "DeepSeek", "DeepSeek", nil},
}

// src/providers/openai_vendors: the listed ids are the ones served natively (unlisted ids stay on Rust).
type openAIVendor struct {
	name, baseEnv, baseURL string
	keyless                bool
	models                 []string
}

var openAIVendors = []openAIVendor{
	{"nvidia", "CCP_NVIDIA_BASE_URL", "https://integrate.api.nvidia.com/v1", false, []string{"minimaxai/minimax-m3.1-flash",
		"nvidia/nemotron-3-ultra-550b-a55b", "stepfun-ai/step-5-preview", "nvidia/nemotron-3.5-super-vl-120b-a12b",
		"poolside/laguna-xs-2.1", "thinkingmachines/inkling-2-mini", "moonshotai/kimi-k3.1-pro"}},
	{"token-harbor", "CCP_TOKEN_HARBOR_BASE_URL", "https://tokenharbor.ai/v1", false, []string{"deepseek-v4.1-flash:free",
		"deepseek-v4-flash:free", "mimo-v2.6-flash:free"}},
	{"zro", "CCP_ZRO_BASE_URL", "https://zro.moonmath.ai/v1", false, []string{"deepseek-v4.1-flash", "deepseek-v4-flash-0731"}},
	{"kilo", "CCP_KILO_BASE_URL", "https://ai-gateway.kilo.ai/api/v1", true, []string{"nvidia/nemotron-3.5-lightning:free",
		"nvidia/nemotron-3.5-super-vl:free", "meta/muse-ember-1.1:free"}},
	{"openrouter", "CCP_OPENROUTER_BASE_URL", "https://openrouter.ai/api/v1", false, []string{"nvidia/nemotron-3-ultra-550b-a55b:free",
		"nvidia/nemotron-3.5-super-vl:free", "meta/muse-ember-1.1:free", "deepseek/deepseek-v4.1-flash-1017",
		"minimax/minimax-m4", "z-ai/glm-5.4", "moonshotai/kimi-k3.1-pro", "qwen/qwen4-max"}},
}

// routeModel is registry::route_model: drop a trailing [1m], then apply REROUTED_MODELS.
func routeModel(model string) string {
	if len(model) >= 4 && strings.EqualFold(model[len(model)-4:], "[1m]") {
		model = model[:len(model)-4]
	}
	for from, to := range rerouted {
		if strings.EqualFold(model, from) {
			return to
		}
	}
	return model
}

// backendOf names the backend a routed model id runs on, or "" when only the Rust router knows.
func backendOf(model string) string {
	lower := strings.ToLower(model)
	switch {
	case slices.Contains(anthropicAliases, model) || strings.HasPrefix(model, "claude-"):
		return "anthropic"
	case slices.Contains(codexModels, model):
		return "codex"
	}
	for _, v := range keyedVendors {
		if strings.HasPrefix(lower, v.prefix) && (v.name != "zai" || strings.HasPrefix(model, v.prefix)) {
			return v.name
		}
	}
	if name, id, ok := strings.Cut(model, "/"); ok {
		for _, v := range openAIVendors {
			if v.name == name && slices.Contains(v.models, id) {
				return name
			}
		}
	}
	return ""
}

// Rust-only model ids, mirrored from registry.rs so the glue can name the backend a chain target runs on.
var (
	kimiModels = []string{"kimi-for-coding", "kimi-for-coding-highspeed", "k3", "k3-256k", "k3.1-pro", "k3.1-pro-highspeed",
		"kimi-k3", "kimi-k3-256k", "kimi-k3.1-pro", "kimi-k3.1-pro-highspeed"}
	grokModels  = []string{"grok-composer-2.5-fast", "grok-4.5", "grok-4.6", "grok-4.7"}
	codexFamily = []string{"astra", "sol", "luna", "terra"}
)

// familyOf is registry::provider_for_model's answer by name: the backend (Rust's provider name) a routed
// id runs on, or "" when the glue cannot tell, which leaves the whole request to Rust.
func familyOf(model string) string {
	if b := backendOf(model); b != "" {
		return b
	}
	base, _, _ := strings.Cut(model, "-")
	switch {
	case strings.HasPrefix(model, "cursor"):
		return "cursor"
	case model == "agy-api" || strings.HasPrefix(model, "agy-api:"):
		return "agy-api"
	case model == "agy" || model == "agy-agent" || strings.HasPrefix(model, "agy:") || strings.HasPrefix(model, "agy-agent:"):
		return "agy"
	case strings.HasPrefix(model, "gpt-") || slices.Contains(codexFamily, base):
		return "codex"
	case slices.Contains(kimiModels, model):
		return "kimi"
	case slices.Contains(grokModels, model):
		return "grok"
	case strings.HasPrefix(model, "gemini-"):
		return "gemini"
	}
	if name, _, ok := strings.Cut(model, "/"); ok && slices.ContainsFunc(openAIVendors, func(v openAIVendor) bool { return v.name == name }) {
		return name
	}
	return ""
}

type tier struct {
	Name   string            `json:"name"`
	Match  []string          `json:"match"`
	Models map[string]string `json:"models"`
}

var defaultTiers = []tier{
	{"opus-sol", []string{"opus", "sol", "kimi-k3.1-pro-highspeed", "k3.1-pro-highspeed"},
		map[string]string{"anthropic": "claude-opus-5-5", "codex": "gpt-6.1-sol", "cursor": "cursor:claude-opus-5", "kimi": "kimi-k3.1-pro-highspeed"}},
	{"fable-astra", []string{"fable", "astra", "kimi-k3.1-pro", "k3.1-pro"},
		map[string]string{"anthropic": "claude-fable-5-1", "codex": "gpt-6-astra", "cursor": "cursor:claude-fable-5", "kimi": "kimi-k3.1-pro"}},
	{"sonnet-luna", []string{"sonnet", "haiku", "luna", "kimi-for-coding", "kimi-for-coding-highspeed", "kimi-k3", "k3",
		"kimi-k3-256k", "k3-256k", "glm-", "minimax-", "deepseek-"},
		map[string]string{"anthropic": "claude-sonnet-5-5", "codex": "gpt-6-luna", "cursor": "cursor:claude-sonnet-5", "kimi": "kimi-k3"}},
}

type triggers struct {
	RateLimit        bool `json:"rate_limit"`
	Auth             bool `json:"auth"`
	ServerError      bool `json:"server_error"`
	ModelUnavailable bool `json:"model_unavailable"`
}

// policy is the accounts file's "fallback" section, as the account proxy sends it.
type policy struct {
	Chains    map[string][]string
	On        triggers
	Tiers     []tier
	OnRefusal []string
}

// parsePolicy follows fallback::take_pool: an unreadable policy keeps the defaults, bad tiers are skipped.
func parsePolicy(raw string) policy {
	p := policy{On: triggers{RateLimit: true, Auth: true, ModelUnavailable: true}}
	var doc struct {
		Chains    map[string][]string `json:"chains"`
		On        *triggers           `json:"on"`
		Tiers     []json.RawMessage   `json:"tiers"`
		OnRefusal []any               `json:"on_refusal"`
	}
	doc.On = &p.On
	if raw == "" || json.Unmarshal([]byte(raw), &doc) != nil {
		return policy{On: triggers{RateLimit: true, Auth: true, ModelUnavailable: true}}
	}
	p.Chains = doc.Chains
	if doc.On != nil {
		p.On = *doc.On
	}
	for _, t := range doc.Tiers {
		var parsed tier
		if json.Unmarshal(t, &parsed) == nil && parsed.Match != nil && parsed.Models != nil {
			p.Tiers = append(p.Tiers, parsed)
		}
	}
	for _, m := range doc.OnRefusal {
		if s, ok := m.(string); ok {
			p.OnRefusal = append(p.OnRefusal, s)
		}
	}
	return p
}

func normalize(model string) string {
	return strings.TrimSuffix(strings.ToLower(model), "[1m]")
}

func (p policy) tiers() []tier {
	if len(p.Tiers) == 0 {
		return defaultTiers
	}
	return p.Tiers
}

// modelChain: an exact id beats the longest "prefix*".
func (p policy) modelChain(model string) []string {
	model = normalize(model)
	if c, ok := p.Chains[model]; ok && model != "*" {
		return c
	}
	var best []string
	bestLen := -1
	for key, c := range p.Chains {
		prefix, ok := strings.CutSuffix(key, "*")
		if ok && prefix != "" && strings.HasPrefix(model, strings.ToLower(prefix)) && len(prefix) > bestLen {
			best, bestLen = c, len(prefix)
		}
	}
	return best
}

func (p policy) tier(model string) *tier {
	model = normalize(model)
	ts := p.tiers()
	for i := range ts {
		for _, k := range ts[i].Match {
			if normalize(k) == model {
				return &ts[i]
			}
		}
	}
	for i := range ts {
		for _, k := range ts[i].Match {
			if strings.Contains(model, strings.ToLower(k)) {
				return &ts[i]
			}
		}
	}
	return nil
}

// step is one chain target: account >= 0 is a Claude account; original means the requested model untouched.
type step struct {
	original bool
	account  int
	model    string
}

var defaultChains = map[string][]string{
	"claude": {"accounts", "codex"}, "codex": {"codex", "accounts"}, "kimi": {"kimi", "accounts", "codex"},
	"zai": {"zai", "accounts", "codex"}, "minimax": {"minimax", "accounts", "codex"}, "deepseek": {"deepseek", "accounts", "codex"},
}

// providerTargets are fallback::provider_targets: names that mean "this tier on that backend".
// Backend names that are also model ids (agy, agy-api, cursor-cli) are literal targets, as in Rust.
var providerTargets = []string{"anthropic", "codex", "cursor", "gemini", "grok", "kimi", "local", "zai", "minimax", "deepseek",
	"nvidia", "token-harbor", "zro", "kilo", "openrouter"}

func accountCount(target string, accounts int) (int, bool) {
	rest, ok := strings.CutPrefix(target, "accounts")
	if !ok {
		return 0, false
	}
	if rest == "" {
		return accounts, true
	}
	n, err := strconv.Atoi(strings.TrimPrefix(rest, ":"))
	if !strings.HasPrefix(rest, ":") || err != nil || n < 0 {
		return 0, false
	}
	return n, true
}

// buildChain is fallback::chain. A literal target the glue cannot place is still a step: Rust serves it,
// or skips it as unroutable, when the walk reaches it.
func buildChain(provider, model string, accounts int, p policy) (steps []step) {
	family := provider
	if provider == "anthropic" {
		family = "claude"
	}
	targets := p.modelChain(model)
	if targets == nil {
		targets = p.Chains[family]
	}
	if targets == nil {
		if global, has := p.Chains["*"]; has {
			targets = ownFirst(family, global, accounts)
		} else if d, has := defaultChains[family]; has {
			targets = d
		} else if slices.ContainsFunc(openAIVendors, func(v openAIVendor) bool { return v.name == family }) {
			targets = []string{family, "accounts", "codex"}
		}
	}
	t := p.tier(model)
	next := 0
	for _, target := range targets {
		if count, isAccounts := accountCount(target, accounts); isAccounts {
			claudeModel := model
			if family != "claude" {
				claudeModel = ""
				if t != nil {
					claudeModel = t.Models["anthropic"]
				}
			}
			end := min(next+count, accounts)
			for i := next; i < end && claudeModel != ""; i++ {
				steps = append(steps, step{account: i, model: claudeModel})
			}
			next = end
			continue
		}
		var substitute string
		switch {
		case target == family:
			steps = append(steps, step{original: true, account: -1, model: model})
			continue
		case t != nil && t.Models[target] != "":
			substitute = t.Models[target]
		case t != nil && hasKey(t.Models, target):
			continue
		case slices.Contains(providerTargets, target):
			continue
		default:
			substitute = target
		}
		if strings.HasPrefix(substitute, "claude-") {
			for i := range accounts {
				steps = append(steps, step{account: i, model: substitute})
			}
		} else {
			steps = append(steps, step{account: -1, model: substitute})
		}
	}
	return steps
}

func hasKey(m map[string]string, k string) bool { _, ok := m[k]; return ok }

func ownFirst(family string, global []string, accounts int) []string {
	isOwn := func(t string) bool {
		_, acc := accountCount(t, accounts)
		return t == family || (family == "claude" && acc)
	}
	targets := slices.Clone(global)
	own := family
	if family == "claude" {
		own = "accounts"
	}
	if i := slices.IndexFunc(targets, isOwn); i >= 0 {
		own = targets[i]
		targets = slices.Delete(targets, i, i+1)
	}
	return append([]string{own}, targets...)
}
