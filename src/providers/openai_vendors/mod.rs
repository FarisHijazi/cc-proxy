//! OpenAI-compatible vendors served by one table. Each row is a name, a base
//! URL and the model ids worth using. A row is listed when its key file
//! `<config dir>/<name>/api_key` is not empty, or at once when the row is
//! keyless; asking for its id by name still routes. Every listed model passed a
//! real Claude Code task (read, edit, run) through this router on 2026-12-12;
//! free tiers change, so a row can still run out later.
//!
//! The table keeps the providers with the most requests and tokens per minute
//! for strong models (owner's rule, 2026-12-12); a thin one is not worth a row.
//! Zro and Token Harbor also document an Anthropic Messages endpoint, but their
//! pages show `Authorization: Bearer`, not the `x-api-key` the keyed relay
//! sends, so they go through chat completions.

mod provider;

pub use provider::VendorProvider;

/// One OpenAI chat-completions vendor.
pub struct Vendor {
    pub name: &'static str,
    pub label: &'static str,
    pub default_base_url: &'static str,
    /// `CCP_<NAME>_BASE_URL`.
    pub base_url_env: &'static str,
    /// Upstream model ids, sent unchanged. Listed as `<name>/<id>`.
    pub models: &'static [&'static str],
    /// Serves its free models without a key; a key file, when present, is still sent.
    pub keyless: bool,
}

impl Vendor {
    pub fn key_path(&self) -> std::path::PathBuf {
        crate::paths::vendor_api_key_file(&crate::paths::DirResolverEnv::default(), self.name)
    }

    /// The first key in the file; a vendor uses one key.
    pub fn api_key(&self) -> Option<String> {
        std::fs::read_to_string(self.key_path())
            .ok()?
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .map(str::to_string)
    }

    /// Ready to list: keyless, or a key file with a key in it.
    pub fn configured(&self) -> bool {
        self.keyless || self.api_key().is_some()
    }
}

const fn vendor(
    name: &'static str,
    label: &'static str,
    default_base_url: &'static str,
    base_url_env: &'static str,
    models: &'static [&'static str],
) -> Vendor {
    Vendor {
        name,
        label,
        default_base_url,
        base_url_env,
        models,
        keyless: false,
    }
}

const fn keyless_vendor(
    name: &'static str,
    label: &'static str,
    default_base_url: &'static str,
    base_url_env: &'static str,
    models: &'static [&'static str],
) -> Vendor {
    Vendor {
        name,
        label,
        default_base_url,
        base_url_env,
        models,
        keyless: true,
    }
}

/// About 40 requests a minute. One weekly pool per account.
pub static NVIDIA: Vendor = vendor(
    "nvidia",
    "NVIDIA NIM",
    "https://integrate.api.nvidia.com/v1",
    "CCP_NVIDIA_BASE_URL",
    &[
        "minimaxai/minimax-m3.1-flash",
        "nvidia/nemotron-3-ultra-550b-a55b",
        "stepfun-ai/step-5-preview",
        "nvidia/nemotron-3.5-super-vl-120b-a12b",
        "poolside/laguna-xs-2.1",
        "thinkingmachines/inkling-2-mini",
        "moonshotai/kimi-k3.1-pro",
    ],
);
/// 60 requests a minute, 1,800 an hour; the allowance resets weekly.
pub static TOKEN_HARBOR: Vendor = vendor(
    "token-harbor",
    "Token Harbor",
    "https://tokenharbor.ai/v1",
    "CCP_TOKEN_HARBOR_BASE_URL",
    &[
        "deepseek-v4.1-flash:free",
        "deepseek-v4-flash:free",
        "mimo-v2.6-flash:free",
    ],
);
/// A daily allowance on the DeepSeek flash models.
pub static ZRO: Vendor = vendor(
    "zro",
    "Zro",
    "https://zro.moonmath.ai/v1",
    "CCP_ZRO_BASE_URL",
    &["deepseek-v4.1-flash", "deepseek-v4-flash-0731"],
);
/// 200 requests an hour per address without an account.
pub static KILO: Vendor = keyless_vendor(
    "kilo",
    "Kilo",
    "https://ai-gateway.kilo.ai/api/v1",
    "CCP_KILO_BASE_URL",
    &[
        "nvidia/nemotron-3.5-lightning:free",
        "nvidia/nemotron-3.5-super-vl:free",
        "meta/muse-ember-1.1:free",
    ],
);

/// Paid ids spend account credits; `:free` ids cost nothing, 1,000 requests a day
/// once credits were bought. Its Anthropic Messages endpoint also works, but one more chat
/// completions row is the smaller change.
pub static OPENROUTER: Vendor = vendor(
    "openrouter",
    "OpenRouter",
    "https://openrouter.ai/api/v1",
    "CCP_OPENROUTER_BASE_URL",
    &[
        "nvidia/nemotron-3-ultra-550b-a55b:free",
        "nvidia/nemotron-3.5-super-vl:free",
        "meta/muse-ember-1.1:free",
        "deepseek/deepseek-v4.1-flash-1017",
        "minimax/minimax-m4",
        "z-ai/glm-5.4",
        "moonshotai/kimi-k3.1-pro",
        "qwen/qwen4-max",
    ],
);

pub static VENDORS: &[&Vendor] = &[&NVIDIA, &TOKEN_HARBOR, &ZRO, &KILO, &OPENROUTER];

/// The vendor a `<name>/<model>` id names, if `name` is a table row.
pub fn vendor_for_model(model: &str) -> Option<&'static Vendor> {
    let (name, _) = model.split_once('/')?;
    VENDORS.iter().copied().find(|vendor| vendor.name == name)
}
