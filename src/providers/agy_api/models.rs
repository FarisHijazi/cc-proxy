//! Model ids for the `agy-api` backend and the model list Antigravity offers.
//!
//! ```text
//! agy-api                -> the backend's defaultAgentModelId
//! agy-api:<model>        -> <model> upstream verbatim, listed or not
//! ```
//!
//! The prefix is required: Antigravity serves ids such as `claude-sonnet-5-5-low`,
//! which unprefixed would route to the Anthropic passthrough.

use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::Value;

use super::client::AgyApiClient;
use super::session::AgySessionManager;

pub const BARE: &str = "agy-api";
pub const PREFIX: &str = "agy-api:";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Requested {
    /// The backend's own default model.
    Default,
    Model(String),
}

/// Reserved prefixes that must NOT be claimed as bare agy-api models: they
/// belong to other backends, and an exact-match alias would shadow the real
/// provider.
const RESERVED_PREFIXES: &[&str] = &[
    "claude-",
    "gpt-",
    "cursor",
    "agy:",
    "agy-agent:",
    "grok-",
    "kimi-",
    "glm-",
    "minimax-",
    "MiniMax-",
    "deepseek-",
];

fn is_reserved(model: &str) -> bool {
    RESERVED_PREFIXES.iter().any(|p| model.starts_with(p))
}

/// `None` when the id does not belong to this backend.
pub fn parse_model(raw: &str) -> Option<Requested> {
    let raw = raw.trim();
    if raw == BARE {
        return Some(Requested::Default);
    }
    if let Some(model) = raw.strip_prefix(PREFIX) {
        let model = model.trim();
        return Some(if model.is_empty() {
            Requested::Default
        } else {
            Requested::Model(model.to_string())
        });
    }
    // A bare catalog model (e.g. `gemini-4-hydrogen-high`) routes here too,
    // so the user sees clean names in the model picker instead of `agy-api:*`.
    // A name without an effort suffix (e.g. `gemini-4-neon`) matches the
    // highest-effort variant in the catalog, since the stock model picker
    // compacts families that way.
    if !is_reserved(raw)
        && let Ok(cat) = catalog()
    {
        if cat.models.iter().any(|m| m == raw) || cat.default.as_deref() == Some(raw) {
            return Some(Requested::Model(raw.to_string()));
        }
        // Try with effort suffixes: the stock picker strips them.
        for suffix in ["-high", "-medium", "-low"] {
            let with_effort = format!("{raw}{suffix}");
            if cat.models.contains(&with_effort) {
                return Some(Requested::Model(with_effort));
            }
        }
    }
    None
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Catalog {
    pub models: Vec<String>,
    pub default: Option<String>,
}

/// `fetchAvailableModels`: the agent model ids in display order, and the default.
pub fn parse_catalog(doc: &Value) -> Catalog {
    let mut models: Vec<String> = Vec::new();
    let ids = doc
        .get("agentModelSorts")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|sort| sort.get("groups")?.as_array())
        .flatten()
        .filter_map(|group| group.get("modelIds")?.as_array())
        .flatten()
        .filter_map(Value::as_str);
    for id in ids {
        if !id.is_empty() && !models.iter().any(|known| known == id) {
            models.push(id.to_string());
        }
    }
    let default = doc
        .get("defaultAgentModelId")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_string);
    Catalog { models, default }
}

const EFFORT_SUFFIXES: &[&str] = &["-high", "-xhigh", "-medium", "-low"];

/// Strip a trailing effort suffix, returning the base and the suffix.
fn strip_effort(model: &str) -> Option<(&str, &str)> {
    EFFORT_SUFFIXES
        .iter()
        .find_map(|suffix| model.strip_suffix(suffix).map(|base| (base, *suffix)))
}

/// Every listable id: bare `agy-api` is listed by the registry already.
/// Non-reserved catalog models are also listed unprefixed so the user sees
/// clean names (e.g. `gemini-4-hydrogen`) in the model picker. Base names
/// without effort suffixes are added too (the stock picker compacts them).
pub fn listed_ids(catalog: &Catalog) -> Vec<String> {
    let mut ids: Vec<String> = Vec::new();
    let mut bases_seen: Vec<String> = Vec::new();
    for model in &catalog.models {
        ids.push(format!("{PREFIX}{model}"));
        if !is_reserved(model) {
            ids.push(model.clone());
            // Also list the base name without effort suffix.
            if let Some((base, _)) = strip_effort(model)
                && !is_reserved(base)
                && !bases_seen.contains(&base.to_string())
            {
                bases_seen.push(base.to_string());
                ids.push(base.to_string());
            }
        }
    }
    if let Some(default) = &catalog.default {
        let prefixed = format!("{PREFIX}{default}");
        if !ids.contains(&prefixed) {
            ids.push(prefixed);
        }
        if !is_reserved(default) && !ids.contains(default) {
            ids.push(default.clone());
        }
    }
    ids
}

/// A discovery result is only valid for the session file and endpoint it came from.
type Source = (PathBuf, String);

struct Discovery {
    source: Source,
    result: Result<Catalog, String>,
    expires_at: Instant,
}

static DISCOVERY: Mutex<Option<Discovery>> = Mutex::new(None);
static REFRESH: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
const SUCCESS_TTL: Duration = Duration::from_secs(600);
const FAILURE_TTL: Duration = Duration::from_secs(30);

fn source() -> Source {
    (
        crate::config::agy_api_token_file(),
        crate::config::agy_api_base_url(),
    )
}

fn cached(source: &Source, now: Instant) -> Option<Result<Catalog, String>> {
    let guard = DISCOVERY.lock().unwrap_or_else(|e| e.into_inner());
    guard
        .as_ref()
        .filter(|entry| entry.source == *source && now < entry.expires_at)
        .map(|entry| entry.result.clone())
}

/// Fetches the model list unless a fresh answer is cached. The network work
/// happens here, never on the synchronous listing path.
pub async fn prepare() {
    let source = source();
    if cached(&source, Instant::now()).is_some() {
        return;
    }
    let _refresh = REFRESH.lock().await;
    if cached(&source, Instant::now()).is_some() {
        return;
    }
    let result = fetch().await;
    if let Err(why) = &result {
        tracing::warn!("agy-api model discovery failed: {why}");
    }
    let ttl = if result.is_ok() {
        SUCCESS_TTL
    } else {
        FAILURE_TTL
    };
    *DISCOVERY.lock().unwrap_or_else(|e| e.into_inner()) = Some(Discovery {
        source,
        result,
        expires_at: Instant::now() + ttl,
    });
}

async fn fetch() -> Result<Catalog, String> {
    let session = AgySessionManager::from_config().map_err(|error| error.to_string())?;
    let client = AgyApiClient::new(
        crate::config::agy_api_base_url(),
        crate::config::agy_api_user_agent(),
    )
    .map_err(|error| error.message)?;
    let doc = super::authorized(&session, |token| {
        let client = &client;
        async move { client.fetch_available_models(&token).await }
    })
    .await
    .map_err(|error| error.message)?;
    Ok(parse_catalog(&doc))
}

/// The cached discovery, or why there is none. Never touches the network.
pub fn catalog() -> Result<Catalog, String> {
    cached(&source(), Instant::now())
        .unwrap_or_else(|| Err("the Antigravity model list has not been fetched yet".into()))
}

/// The default model after a [`prepare`], or why it is unknown.
pub async fn default_model() -> Result<String, String> {
    prepare().await;
    catalog()?
        .default
        .ok_or_else(|| "Antigravity named no default model".to_string())
}

/// Every discovered id (`agy-api:<model>` plus bare names for non-reserved
/// models), for `/v1/models`. An unlisted backend fetches nothing. Inside a
/// runtime this only reads the cache that [`prepare`] filled; outside one it
/// fetches.
pub fn discovered_model_ids() -> Vec<String> {
    if !crate::config::agy_api_listed() {
        return Vec::new();
    }
    if tokio::runtime::Handle::try_current().is_err()
        && let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
    {
        runtime.block_on(prepare());
    }
    catalog().map(|c| listed_ids(&c)).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn ids_parse_into_default_or_verbatim_model() {
        assert_eq!(parse_model("agy-api"), Some(Requested::Default));
        assert_eq!(parse_model("agy-api:"), Some(Requested::Default));
        assert_eq!(
            parse_model("agy-api:claude-sonnet-5-5-low"),
            Some(Requested::Model("claude-sonnet-5-5-low".into()))
        );
        for foreign in ["agy", "agy:gemini-3-flash", "agy-agent:x", "gemini-3-flash"] {
            assert_eq!(parse_model(foreign), None, "{foreign}");
        }
    }

    #[test]
    fn catalog_dedupes_agent_models_in_order_and_lists_the_default() {
        let doc = json!({
            "defaultAgentModelId": "gemini-4-neon-high",
            "agentModelSorts": [
                {"displayName": "Recommended", "groups": [
                    {"modelIds": ["gemini-4-neon-high", "claude-sonnet-5-5-low"]},
                    {"modelIds": ["gemini-3.5-flash-lite", "gemini-4-neon-high"]}
                ]},
                {"displayName": "All", "groups": [{"modelIds": ["claude-sonnet-5-5-low"]}]}
            ],
            "webSearchModelIds": ["not-an-agent-model"]
        });
        let catalog = parse_catalog(&doc);
        assert_eq!(
            catalog.models,
            [
                "gemini-4-neon-high",
                "claude-sonnet-5-5-low",
                "gemini-3.5-flash-lite"
            ]
        );
        assert_eq!(catalog.default.as_deref(), Some("gemini-4-neon-high"));
        // Non-reserved models get prefixed, bare, and base-without-effort ids.
        assert_eq!(
            listed_ids(&Catalog {
                models: vec!["a".into()],
                default: Some("b".into())
            }),
            ["agy-api:a", "a", "agy-api:b", "b"]
        );
        // Reserved-prefix models get only the prefixed id; effort suffixes
        // also produce a base name.
        assert_eq!(
            listed_ids(&Catalog {
                models: vec![
                    "claude-sonnet-5-5-high".into(),
                    "gemini-4-neon-high".into(),
                    "gemini-4-neon-low".into()
                ],
                default: None
            }),
            [
                "agy-api:claude-sonnet-5-5-high",
                "agy-api:gemini-4-neon-high",
                "gemini-4-neon-high",
                "gemini-4-neon",
                "agy-api:gemini-4-neon-low",
                "gemini-4-neon-low",
            ]
        );
    }
}
