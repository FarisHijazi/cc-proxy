//! OpenAI-compatible vendors served by one table. Each row is a name, a base
//! URL and the model ids worth using. A row is listed when its key file
//! `<config dir>/<name>/api_key` is not empty, or at once when the row is
//! keyless; asking for its id by name still routes. Listed means named by the
//! provider's own catalogue and checked once with a tools request, not
//! guaranteed: free tiers change.
//!
//! The table keeps the providers with the most requests and tokens per minute
//! for strong models (owner's rule, 2026-12-12); a thin one is not worth a row.
//! Zro and Token Harbor also document an Anthropic Messages endpoint, but their
//! pages show `Authorization: Bearer`, not the `x-api-key` the keyed relay
//! sends, so they go through chat completions.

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
        "z-ai/glm-5.3-flash",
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
/// A daily allowance on the DeepSeek and GLM flash models.
pub static ZRO: Vendor = vendor(
    "zro",
    "Zro",
    "https://zro.moonmath.ai/v1",
    "CCP_ZRO_BASE_URL",
    &[
        "deepseek-v4.1-flash",
        "deepseek-v4-flash-0731",
        "glm-5.3-flash",
    ],
);
/// 20 requests a minute, 200 a day.
pub static REQUESTY: Vendor = vendor(
    "requesty",
    "Requesty",
    "https://router.requesty.ai/v1",
    "CCP_REQUESTY_BASE_URL",
    &[
        "nvidia/nemotron-3.5-lightning-30b-a3b",
        "nvidia/nemotron-3-ultra-550b-a55b",
        "google/gemma-4-31b-it",
    ],
);
/// 10 requests a minute, 50 a day; the free models unlock once a GitHub account is linked.
pub static ORCAROUTER: Vendor = vendor(
    "orcarouter",
    "OrcaRouter",
    "https://api.orcarouter.ai/v1",
    "CCP_ORCAROUTER_BASE_URL",
    &[
        "z-ai/glm-5.3-flash-free",
        "deepseek/deepseek-v4.1-flash-free",
    ],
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
/// 2 requests a minute per model per address without an account.
pub static OVH: Vendor = keyless_vendor(
    "ovh",
    "OVH AI Endpoints",
    "https://oai.endpoints.kepler.ai.cloud.ovh.net/v1",
    "CCP_OVH_BASE_URL",
    &[
        "DeepSeek-V4.1-Flash-1017",
        "gpt-oss-120b",
        "Qwen3.8-27B",
        "Qwen3.5-397B-A17B",
    ],
);
/// 8k tokens a minute on most chat models: too small for a coding prompt.
pub static GROQ: Vendor = vendor(
    "groq",
    "Groq",
    "https://api.groq.com/openai/v1",
    "CCP_GROQ_BASE_URL",
    &["openai/gpt-oss-120b", "qwen/qwen3.8-27b"],
);

pub static VENDORS: &[&Vendor] = &[
    &NVIDIA,
    &TOKEN_HARBOR,
    &ZRO,
    &REQUESTY,
    &ORCAROUTER,
    &KILO,
    &OVH,
    &GROQ,
];

/// The vendor a `<name>/<model>` id names, if `name` is a table row.
pub fn vendor_for_model(model: &str) -> Option<&'static Vendor> {
    let (name, _) = model.split_once('/')?;
    VENDORS.iter().copied().find(|vendor| vendor.name == name)
}
