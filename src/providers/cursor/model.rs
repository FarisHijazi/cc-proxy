/// Cursor model catalog resolves incoming model names to Cursor wire IDs.
pub const CURSOR_LEGACY_MODELS: &[&str] = &[
    "cursor",
    "cursor-agent",
    "cursor-composer",
    "cursor-composer-fast",
    "cursor-plan",
    "cursor-ask",
    "composer-2.5",
    "composer-2.5-fast",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CursorAgentMode {
    Agent,
    Plan,
    Ask,
}

impl CursorAgentMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            CursorAgentMode::Agent => "AGENT_MODE_AGENT",
            CursorAgentMode::Plan => "AGENT_MODE_PLAN",
            CursorAgentMode::Ask => "AGENT_MODE_ASK",
        }
    }
}

fn resolve_wire_model(raw: &str) -> (String, bool) {
    raw.strip_suffix("-fast")
        .map(|model| (model.to_string(), true))
        .unwrap_or_else(|| (raw.to_string(), false))
}

pub fn resolve_cursor_model(model: &str) -> Result<CursorModelResolution, String> {
    let model = model.trim();
    if crate::providers::cursor_cli::models::is_cursor_cli_model(model) {
        use crate::providers::cursor_cli::models::{AgentMode, parse_model};
        let parsed = parse_model(model);
        let prefix = match parsed.mode {
            AgentMode::Ask | AgentMode::Plan => {
                return Err(format!(
                    "{model} is retired: the Cursor API cannot guarantee the old read-only permissions. Select cursor:<id> explicitly only if client-side tool permissions are acceptable; otherwise use a read-only backend."
                ));
            }
            AgentMode::Agent if crate::config::cursor_cli_allow_write() => "cursor-agent",
            AgentMode::Agent => {
                return Err(format!(
                    "{model} needs CCP_CURSOR_CLI_ALLOW_WRITE=1; pick cursor:{} instead, which runs its tools through Claude Code",
                    parsed.model
                ));
            }
        };
        let id = if parsed.model == "auto" {
            "default"
        } else {
            &parsed.model
        };
        return resolve_cursor_model(&format!("{prefix}:{id}"));
    }
    for (prefix, mode) in [
        ("cursor-agent:", CursorAgentMode::Agent),
        ("cursor-plan:", CursorAgentMode::Plan),
        ("cursor-ask:", CursorAgentMode::Ask),
        ("cursor:", CursorAgentMode::Agent),
    ] {
        if let Some(raw) = model.strip_prefix(prefix) {
            let (model_id, fast) = resolve_wire_model(raw);
            return Ok(CursorModelResolution {
                model_id,
                mode,
                fast,
                parameters: None,
            });
        }
    }

    let (model_id, mode, fast) = match model {
        "cursor" | "cursor-agent" => ("default", CursorAgentMode::Agent, false),
        "cursor-plan" => ("default", CursorAgentMode::Plan, false),
        "cursor-ask" => ("default", CursorAgentMode::Ask, false),
        "cursor-composer" | "composer-2.5" => ("composer-2.5", CursorAgentMode::Agent, false),
        "cursor-composer-fast" | "composer-2.5-fast" => {
            ("composer-2.5", CursorAgentMode::Agent, true)
        }
        _ => {
            return Err(format!(
                "unknown cursor model: {model}. Supported: cursor:<id>, cursor-plan:<id>, cursor-ask:<id>, cursor-agent"
            ));
        }
    };
    Ok(CursorModelResolution {
        model_id: model_id.to_string(),
        mode,
        fast,
        parameters: None,
    })
}

#[derive(Debug, Clone)]
pub struct CursorModelResolution {
    pub model_id: String,
    pub mode: CursorAgentMode,
    pub fast: bool,
    /// The catalog variant's parameters; `None` when the id is not in the catalog.
    pub parameters: Option<Vec<(String, String)>>,
}

/// One entry of `AiService/AvailableModels`: the CLI's id (`legacySlug`, such as
/// `gemini-4-carbon-high`) is a model `name` plus parameter values.
#[derive(Debug, Clone, PartialEq)]
pub struct CursorVariant {
    pub slug: String,
    pub name: String,
    pub parameters: Vec<(String, String)>,
    pub max_mode: bool,
    pub default: bool,
}

pub fn parse_catalog(doc: &serde_json::Value) -> Vec<CursorVariant> {
    let text = |value: &serde_json::Value, key: &str| {
        value
            .get(key)
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_string()
    };
    let flag = |value: &serde_json::Value, key: &str| {
        value
            .get(key)
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false)
    };
    let list = |value: &serde_json::Value, key: &str| {
        value
            .get(key)
            .and_then(serde_json::Value::as_array)
            .cloned()
            .unwrap_or_default()
    };
    let mut out = Vec::new();
    for model in list(doc, "models") {
        for variant in list(&model, "variants") {
            out.push(CursorVariant {
                slug: text(&variant, "legacySlug"),
                name: text(&model, "name"),
                parameters: list(&variant, "parameterValues")
                    .iter()
                    .map(|p| (text(p, "id"), text(p, "value")))
                    .collect(),
                max_mode: flag(&variant, "isMaxMode"),
                default: flag(&variant, "isDefaultNonMaxConfig"),
            });
        }
    }
    out
}

/// A CLI id picks its non-Max variant, as `cursor-agent --model` does; a bare
/// model name picks the model's default variant.
pub fn find_variant<'a>(catalog: &'a [CursorVariant], id: &str) -> Option<&'a CursorVariant> {
    let id = if id == "auto" { "default" } else { id };
    let by_slug = || catalog.iter().filter(move |v| v.slug == id);
    by_slug()
        .find(|v| !v.max_mode)
        .or_else(|| by_slug().next())
        .or_else(|| catalog.iter().find(|v| v.name == id && v.default))
        .or_else(|| catalog.iter().find(|v| v.name == id))
}

pub fn apply_catalog(
    mut resolved: CursorModelResolution,
    catalog: &[CursorVariant],
) -> CursorModelResolution {
    let requested = if resolved.fast {
        format!("{}-fast", resolved.model_id)
    } else {
        resolved.model_id.clone()
    };
    if let Some(variant) = find_variant(catalog, &requested) {
        resolved.model_id = variant.name.clone();
        resolved.parameters = Some(variant.parameters.clone());
    }
    resolved
}

pub fn listed_ids(catalog: &[CursorVariant]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for variant in catalog {
        let id = format!("cursor:{}", variant.slug);
        if !variant.slug.is_empty() && variant.slug != "default" && !out.contains(&id) {
            out.push(id);
        }
    }
    out
}

type Cached = (
    String,
    std::time::Instant,
    Result<Vec<CursorVariant>, String>,
);
static CATALOG: std::sync::Mutex<Option<Cached>> = std::sync::Mutex::new(None);

/// The cached catalog for the configured endpoint, or empty. Never touches the network.
pub fn catalog() -> Vec<CursorVariant> {
    let base = crate::config::cursor_base_url();
    let guard = CATALOG.lock().unwrap_or_else(|e| e.into_inner());
    match guard.as_ref() {
        Some((source, _, Ok(catalog))) if *source == base => catalog.clone(),
        _ => Vec::new(),
    }
}

/// Fetches `AvailableModels` unless a fresh answer for this endpoint is cached.
pub async fn prepare_catalog(token: &str) {
    let base = crate::config::cursor_base_url();
    let now = std::time::Instant::now();
    if CATALOG
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .is_some_and(|(source, expires, _)| *source == base && now < *expires)
    {
        return;
    }
    let result = fetch_catalog(&base, token).await;
    let ttl = match &result {
        Ok(_) => 600,
        Err(why) => {
            tracing::warn!("cursor model discovery failed: {why}");
            30
        }
    };
    *CATALOG.lock().unwrap_or_else(|e| e.into_inner()) =
        Some((base, now + std::time::Duration::from_secs(ttl), result));
}

async fn fetch_catalog(base: &str, token: &str) -> Result<Vec<CursorVariant>, String> {
    let response = reqwest::Client::new()
        .post(format!(
            "{}/aiserver.v1.AiService/AvailableModels",
            base.trim_end_matches('/')
        ))
        .bearer_auth(token)
        .header("connect-protocol-version", "1")
        .header("x-cursor-client-type", "cli")
        .json(&serde_json::json!({ "useModelParameters": true }))
        // The catalog is about 570 KB and takes longer than 10 s on a slow link.
        .timeout(std::time::Duration::from_secs(60))
        .send()
        .await
        .map_err(|e| e.to_string())?;
    if !response.status().is_success() {
        return Err(format!("HTTP {}", response.status()));
    }
    let doc: serde_json::Value = response.json().await.map_err(|e| e.to_string())?;
    Ok(parse_catalog(&doc))
}

/// Every CLI id as `cursor:<id>`, for `/v1/models`; reads the cache [`prepare_catalog`] fills.
pub fn discovered_model_ids() -> Vec<String> {
    listed_ids(&catalog())
}

pub fn cursor_supported_models() -> Vec<String> {
    let mut out: Vec<String> = CURSOR_LEGACY_MODELS
        .iter()
        .map(|model| (*model).to_string())
        .collect();
    out.sort_unstable();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saved_read_only_picks_fail_closed_before_catalog_warmup() {
        for id in [
            "cursor-cli",
            "cursor-cli-ask",
            "cursor-cli-plan",
            "cursor-cli:auto",
            "cursor-cli-ask:gpt-5.5",
            "cursor-cli-plan:composer-2.5",
        ] {
            let error = resolve_cursor_model(id).unwrap_err();
            assert!(
                error.contains("cannot guarantee the old read-only permissions"),
                "{error}"
            );
        }
    }

    #[test]
    fn every_catalog_variant_is_listed_even_when_variants_share_a_model_name() {
        let variant = |slug: &str, max_mode| CursorVariant {
            slug: slug.into(),
            name: "gpt-5.5".into(),
            parameters: Vec::new(),
            max_mode,
            default: false,
        };
        let catalog = [
            variant("default", false),
            variant("gpt-5.5-low", false),
            variant("gpt-5.5-high", false),
            variant("gpt-5.5-high-fast", false),
            variant("gpt-5.5-high", true),
            variant("gpt-5.5-max", true),
        ];
        assert_eq!(
            listed_ids(&catalog),
            [
                "cursor:gpt-5.5-low",
                "cursor:gpt-5.5-high",
                "cursor:gpt-5.5-high-fast",
                "cursor:gpt-5.5-max"
            ]
        );
    }

    #[test]
    fn a_saved_cursor_cli_agent_pick_still_needs_the_write_opt_in() {
        let resolved = resolve_cursor_model("cursor-cli-agent:gpt-5.5");
        if crate::config::cursor_cli_allow_write() {
            assert_eq!(resolved.unwrap().mode, CursorAgentMode::Agent);
        } else {
            let error = resolved.unwrap_err();
            assert!(error.contains("CCP_CURSOR_CLI_ALLOW_WRITE=1"), "{error}");
            assert!(error.contains("cursor:gpt-5.5"), "{error}");
        }
    }

    #[test]
    fn resolve_legacy_cursor() {
        let resolution = resolve_cursor_model("cursor").unwrap();
        assert_eq!(resolution.model_id, "default");
        assert_eq!(resolution.mode, CursorAgentMode::Agent);
    }

    #[test]
    fn resolve_legacy_cursor_agent() {
        let resolution = resolve_cursor_model("cursor-agent").unwrap();
        assert_eq!(resolution.model_id, "default");
        assert_eq!(resolution.mode, CursorAgentMode::Agent);
    }

    #[test]
    fn resolve_legacy_cursor_plan() {
        let resolution = resolve_cursor_model("cursor-plan").unwrap();
        assert_eq!(resolution.model_id, "default");
        assert_eq!(resolution.mode, CursorAgentMode::Plan);
    }

    #[test]
    fn resolve_legacy_cursor_ask() {
        let resolution = resolve_cursor_model("cursor-ask").unwrap();
        assert_eq!(resolution.model_id, "default");
        assert_eq!(resolution.mode, CursorAgentMode::Ask);
    }

    #[test]
    fn resolve_prefixed_cursor() {
        let resolution = resolve_cursor_model("cursor:gpt-5.5").unwrap();
        assert_eq!(resolution.model_id, "gpt-5.5");
        assert_eq!(resolution.mode, CursorAgentMode::Agent);
    }

    #[test]
    fn resolve_prefixed_cursor_plan() {
        let resolution = resolve_cursor_model("cursor-plan:gpt-5.5").unwrap();
        assert_eq!(resolution.model_id, "gpt-5.5");
        assert_eq!(resolution.mode, CursorAgentMode::Plan);
    }

    #[test]
    fn resolve_prefixed_cursor_ask() {
        let resolution = resolve_cursor_model("cursor-ask:gpt-5.5").unwrap();
        assert_eq!(resolution.model_id, "gpt-5.5");
        assert_eq!(resolution.mode, CursorAgentMode::Ask);
    }

    #[test]
    fn resolve_prefixed_cursor_agent() {
        let resolution = resolve_cursor_model("cursor-agent:gpt-5.5").unwrap();
        assert_eq!(resolution.model_id, "gpt-5.5");
        assert_eq!(resolution.mode, CursorAgentMode::Agent);
    }

    #[test]
    fn resolve_unknown_model_errors() {
        assert!(resolve_cursor_model("unknown-model").is_err());
    }

    #[test]
    fn resolve_composer_models() {
        let regular = resolve_cursor_model("composer-2.5").unwrap();
        assert_eq!(regular.mode, CursorAgentMode::Agent);
        assert_eq!(regular.model_id, "composer-2.5");
        assert!(!regular.fast);

        let fast = resolve_cursor_model("composer-2.5-fast").unwrap();
        assert_eq!(fast.mode, CursorAgentMode::Agent);
        assert_eq!(fast.model_id, "composer-2.5");
        assert!(fast.fast);
    }

    #[test]
    fn supported_models_includes_all_legacy() {
        let models = cursor_supported_models();
        for model in CURSOR_LEGACY_MODELS {
            assert!(models.contains(&model.to_string()), "missing {model}");
        }
    }

    #[test]
    fn catalog_maps_cli_ids_and_bare_names_to_variants() {
        let catalog = parse_catalog(&serde_json::json!({"models": [
            {"name": "default", "variants": [{"legacySlug": "default", "isDefaultNonMaxConfig": true}]},
            {"name": "composer-2.5", "variants": [
                {"legacySlug": "composer-2.5", "parameterValues": [{"id": "fast", "value": "false"}]},
                {"legacySlug": "composer-2.5-fast", "isDefaultNonMaxConfig": true,
                 "parameterValues": [{"id": "fast", "value": "true"}]}
            ]}
        ]}));
        let wire = |model: &str| {
            let resolved = apply_catalog(resolve_cursor_model(model).unwrap(), &catalog);
            (resolved.model_id, resolved.parameters)
        };
        let fast = |value: &str| Some(vec![("fast".to_string(), value.to_string())]);
        assert_eq!(
            wire("cursor:composer-2.5"),
            ("composer-2.5".into(), fast("false"))
        );
        assert_eq!(
            wire("composer-2.5-fast"),
            ("composer-2.5".into(), fast("true"))
        );
        assert_eq!(wire("cursor:auto"), ("default".into(), Some(vec![])));
        assert_eq!(wire("cursor"), ("default".into(), Some(vec![])));
        assert_eq!(wire("cursor:gpt-9"), ("gpt-9".into(), None));
        assert_eq!(
            listed_ids(&catalog),
            ["cursor:composer-2.5", "cursor:composer-2.5-fast"]
        );
    }
}
