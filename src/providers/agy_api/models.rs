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

/// `None` when the id does not belong to this backend.
pub fn parse_model(raw: &str) -> Option<Requested> {
    let raw = raw.trim();
    if raw == BARE {
        return Some(Requested::Default);
    }
    let model = raw.strip_prefix(PREFIX)?.trim();
    Some(if model.is_empty() {
        Requested::Default
    } else {
        Requested::Model(model.to_string())
    })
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

/// Every listable id: bare `agy-api` is listed by the registry already.
pub fn listed_ids(catalog: &Catalog) -> Vec<String> {
    let mut ids: Vec<String> = catalog
        .models
        .iter()
        .map(|model| format!("{PREFIX}{model}"))
        .collect();
    if let Some(default) = &catalog.default {
        let id = format!("{PREFIX}{default}");
        if !ids.contains(&id) {
            ids.push(id);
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

/// Every discovered id as `agy-api:<model>`, for `/v1/models`. An unlisted
/// backend fetches nothing. Inside a runtime this only reads the cache that
/// [`prepare`] filled; outside one it fetches.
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
        assert_eq!(
            listed_ids(&Catalog {
                models: vec!["a".into()],
                default: Some("b".into())
            }),
            ["agy-api:a", "agy-api:b"]
        );
    }
}
