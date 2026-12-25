use serde::Deserialize;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use crate::paths;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AliasProvider {
    Anthropic,
    Codex,
    Kimi,
}

impl AliasProvider {
    pub fn as_str(&self) -> &str {
        match self {
            AliasProvider::Anthropic => "anthropic",
            AliasProvider::Codex => "codex",
            AliasProvider::Kimi => "kimi",
        }
    }
}

#[derive(Debug, Clone)]
pub struct LoadedConfig {
    pub bind_address: String,
    pub port: u16,
    pub alias_provider: AliasProvider,
    pub log_verbose: bool,
    pub log_stderr: bool,
    pub config_dir: PathBuf,
}

#[derive(Deserialize)]
struct FileConfig {
    #[serde(rename = "bindAddress")]
    pub bind_address: Option<String>,
    pub port: Option<u16>,
    #[serde(rename = "aliasProvider")]
    pub alias_provider: Option<String>,
    #[serde(rename = "autoReviewModel")]
    pub auto_review_model: Option<String>,
    #[serde(rename = "autoReviewEffort")]
    pub auto_review_effort: Option<serde_json::Value>,
    pub log: Option<FileLog>,
    pub kimi: Option<KimiConfig>,
    pub codex: Option<CodexConfig>,
    pub cursor: Option<CursorConfig>,
    #[serde(rename = "cursorCli")]
    pub cursor_cli: Option<CursorCliConfig>,
    pub agy: Option<AgyConfig>,
    #[serde(rename = "agyApi")]
    pub agy_api: Option<AgyApiConfig>,
    pub gemini: Option<GeminiConfig>,
    pub local: Option<LocalConfig>,
    pub grok: Option<GrokConfig>,
    pub auth: Option<AuthConfig>,
}

#[derive(Deserialize, Clone)]
struct CodexConfig {
    #[serde(rename = "baseUrl")]
    pub base_url: Option<String>,
    #[serde(rename = "originator")]
    pub originator: Option<String>,
    #[serde(rename = "userAgent")]
    pub user_agent: Option<String>,
    #[serde(rename = "previousResponseId")]
    pub previous_response_id: Option<bool>,
    #[serde(rename = "requestCompression")]
    pub request_compression: Option<bool>,
    #[serde(rename = "serverCompaction")]
    pub server_compaction: Option<bool>,
    #[serde(rename = "responsesApi")]
    pub responses_api: Option<bool>,
    #[serde(rename = "fullLane")]
    pub full_lane: Option<bool>,
    #[serde(rename = "imagesApi")]
    pub images_api: Option<bool>,
    #[serde(rename = "imagesBaseUrl")]
    pub images_base_url: Option<String>,
    #[serde(rename = "transcriptionsApi")]
    pub transcriptions_api: Option<bool>,
    #[serde(rename = "serviceTier")]
    pub service_tier: Option<String>,
    #[serde(rename = "reasoningSummary")]
    pub reasoning_summary: Option<String>,
    #[serde(rename = "effort")]
    pub effort: Option<String>,
    #[serde(rename = "model")]
    pub model: Option<String>,
    pub transport: Option<String>,
    #[serde(rename = "headerTimeoutMs")]
    pub header_timeout_ms: Option<u64>,
}

#[derive(Deserialize, Clone)]
struct CursorConfig {
    #[serde(rename = "baseUrl")]
    pub base_url: Option<String>,
    #[serde(rename = "clientVersion")]
    pub client_version: Option<String>,
    #[serde(rename = "agentBundle")]
    pub agent_bundle: Option<String>,
}

#[derive(Deserialize, Clone)]
struct AuthConfig {
    /// Inbound proxy token. Absent or blank leaves the proxy unauthenticated.
    pub token: Option<String>,
    /// Path to a file holding the token, so it need not sit in config.json.
    #[serde(rename = "tokenFile")]
    pub token_file: Option<String>,
}

#[derive(Deserialize, Clone)]
struct GeminiConfig {
    #[serde(rename = "baseUrl")]
    pub base_url: Option<String>,
    #[serde(rename = "apiKey")]
    pub api_key: Option<String>,
}

/// Optional local OpenAI-compatible backend. Disabled unless baseUrl is set.
#[derive(Deserialize, Clone, Default)]
#[serde(rename_all = "camelCase")]
pub struct LocalConfig {
    pub base_url: Option<String>,
    pub api_key: Option<String>,
    pub model: Option<String>,
    pub upstream_model: Option<String>,
    pub timeout_secs: Option<u64>,
    pub context_tokens: Option<u64>,
}

pub fn local_config() -> LocalConfig {
    let mut config = read_file_config(&paths::config_dir())
        .and_then(|file| file.local)
        .unwrap_or_default();
    for (name, target) in [
        ("CCP_LOCAL_BASE_URL", &mut config.base_url),
        ("CCP_LOCAL_API_KEY", &mut config.api_key),
        ("CCP_LOCAL_MODEL", &mut config.model),
        ("CCP_LOCAL_UPSTREAM_MODEL", &mut config.upstream_model),
    ] {
        if let Ok(value) = std::env::var(name) {
            *target = non_blank(value);
        }
    }
    if let Ok(value) = std::env::var("CCP_LOCAL_TIMEOUT_SECS") {
        config.timeout_secs = value.parse().ok();
    }
    config
}

/// Advertised local context must match the inference server's configured budget.
/// Invalid overrides disable the local backend instead of advertising a default.
pub fn local_context_window() -> anyhow::Result<u64> {
    let raw = match std::env::var("CCP_LOCAL_CONTEXT_WINDOW") {
        Ok(value) => Some(value),
        Err(std::env::VarError::NotPresent) => None,
        Err(error) => return Err(anyhow::anyhow!("invalid CCP_LOCAL_CONTEXT_WINDOW: {error}")),
    };
    parse_local_context_window(raw.as_deref(), local_config().context_tokens)
}

fn parse_local_context_window(raw: Option<&str>, configured: Option<u64>) -> anyhow::Result<u64> {
    let value = match raw {
        Some(value) => value
            .parse::<u64>()
            .map_err(|_| anyhow::anyhow!("CCP_LOCAL_CONTEXT_WINDOW must be a positive integer"))?,
        None => configured.unwrap_or(200_000),
    };
    anyhow::ensure!(
        (1..=u32::MAX as u64).contains(&value),
        "local context window must be between 1 and {} tokens",
        u32::MAX
    );
    Ok(value)
}

#[cfg(test)]
mod local_context_tests {
    use super::parse_local_context_window;

    #[test]
    fn context_default_file_and_environment_precedence() {
        assert_eq!(parse_local_context_window(None, None).unwrap(), 200_000);
        assert_eq!(
            parse_local_context_window(None, Some(65_536)).unwrap(),
            65_536
        );
        assert_eq!(
            parse_local_context_window(Some("32768"), Some(200_000)).unwrap(),
            32_768
        );
    }

    #[test]
    fn invalid_context_never_falls_back_to_a_false_budget() {
        for raw in ["", "0", "-1", "not-a-number", "32768.0", "4294967296"] {
            assert!(parse_local_context_window(Some(raw), Some(200_000)).is_err());
        }
        assert!(parse_local_context_window(None, Some(0)).is_err());
    }
}

#[derive(Deserialize, Clone)]
struct CursorCliConfig {
    /// Path to the cursor-agent binary.
    pub binary: Option<String>,
    /// Allow the `cursor-cli-agent:` prefix to run with write access.
    #[serde(rename = "allowWrite")]
    pub allow_write: Option<bool>,
    /// Seconds before a cursor-agent run is killed.
    #[serde(rename = "timeoutSecs")]
    pub timeout_secs: Option<u64>,
    /// Working directory for cursor-agent runs. Defaults to the proxy's cwd.
    pub workspace: Option<String>,
    #[serde(rename = "defaultModel")]
    pub default_model: Option<String>,
}

/// The Antigravity `agy` CLI backend. Same shape as `cursorCli`.
#[derive(Deserialize, Clone)]
struct AgyConfig {
    pub binary: Option<String>,
    #[serde(rename = "allowWrite")]
    pub allow_write: Option<bool>,
    #[serde(rename = "timeoutSecs")]
    pub timeout_secs: Option<u64>,
    pub workspace: Option<String>,
}

/// Direct HTTPS to Antigravity's model endpoint on the `agy` CLI's stored session.
#[derive(Deserialize, Clone)]
struct AgyApiConfig {
    pub enabled: Option<bool>,
    #[serde(rename = "tokenFile")]
    pub token_file: Option<String>,
    #[serde(rename = "baseUrl")]
    pub base_url: Option<String>,
    #[serde(rename = "tokenUrl")]
    pub token_url: Option<String>,
    #[serde(rename = "clientId")]
    pub client_id: Option<String>,
    #[serde(rename = "clientSecret")]
    pub client_secret: Option<String>,
    #[serde(rename = "userAgent")]
    pub user_agent: Option<String>,
    pub list: Option<bool>,
    #[serde(rename = "systemAsUser")]
    pub system_as_user: Option<bool>,
}

#[derive(Deserialize, Clone)]
struct KimiConfig {
    #[serde(rename = "userAgent")]
    pub user_agent: Option<String>,
    #[serde(rename = "oauthHost")]
    pub oauth_host: Option<String>,
    #[serde(rename = "baseUrl")]
    pub base_url: Option<String>,
}

#[derive(Deserialize, Clone)]
struct GrokConfig {
    #[serde(rename = "baseUrl")]
    pub base_url: Option<String>,
    #[serde(rename = "clientVersion")]
    pub client_version: Option<String>,
}

#[derive(Deserialize)]
struct FileLog {
    pub verbose: Option<bool>,
    pub stderr: Option<bool>,
}

fn parse_alias(raw: &str) -> Option<AliasProvider> {
    match raw {
        "anthropic" => Some(AliasProvider::Anthropic),
        "codex" => Some(AliasProvider::Codex),
        "kimi" => Some(AliasProvider::Kimi),
        _ => None,
    }
}

fn read_file_config(config_dir: &Path) -> Option<FileConfig> {
    let path = config_dir.join("config.json");
    let raw = fs::read_to_string(path).ok()?;
    serde_json::from_str(&raw).ok()
}

pub fn load_config() -> LoadedConfig {
    let env = paths::DirResolverEnv::default();
    let config_dir = paths::resolve_config_dir(&env);
    load_config_from_env(&env.env, config_dir)
}

pub fn load_config_for_env(env: &HashMap<String, String>) -> LoadedConfig {
    let home = env
        .get("HOME")
        .or_else(|| env.get("USERPROFILE"))
        .cloned()
        .unwrap_or_else(|| "/".to_string());
    let resolver_env = paths::DirResolverEnv {
        platform: std::env::consts::OS.to_string(),
        env: env.clone(),
        home,
    };
    let config_dir = paths::resolve_config_dir(&resolver_env);
    load_config_from_env(env, config_dir)
}

fn load_config_from_env(env: &HashMap<String, String>, config_dir: PathBuf) -> LoadedConfig {
    let file = read_file_config(&config_dir);

    let mut out = LoadedConfig {
        bind_address: "127.0.0.1".to_string(),
        port: 18765,
        alias_provider: AliasProvider::Anthropic,
        log_verbose: false,
        log_stderr: false,
        config_dir: config_dir.clone(),
    };

    if let Some(raw) = env.get("CCP_BIND_ADDRESS") {
        out.bind_address = raw.clone();
    } else if let Some(bind_address) = file.as_ref().and_then(|f| f.bind_address.clone()) {
        out.bind_address = bind_address;
    }

    if let Some(raw) = env.get("CCP_ALIAS_PROVIDER") {
        if let Some(alias) = parse_alias(raw) {
            out.alias_provider = alias;
        }
    } else if let Some(alias_provider) = file
        .as_ref()
        .and_then(|f| f.alias_provider.as_deref())
        .and_then(parse_alias)
    {
        out.alias_provider = alias_provider;
    }

    if let Some(raw) = env.get("PORT") {
        if let Ok(port) = raw.parse::<u16>() {
            out.port = port;
        }
    } else if let Some(port) = file.as_ref().and_then(|f| f.port) {
        out.port = port;
    }

    if env.contains_key("CCP_LOG_VERBOSE") {
        out.log_verbose = true;
    } else if let Some(value) = file
        .as_ref()
        .and_then(|f| f.log.as_ref().and_then(|v| v.verbose))
    {
        out.log_verbose = value;
    }

    if env.contains_key("CCP_LOG_STDERR") {
        out.log_stderr = true;
    } else if let Some(value) = file
        .as_ref()
        .and_then(|f| f.log.as_ref().and_then(|v| v.stderr))
    {
        out.log_stderr = value;
    }

    out
}

pub fn config_path() -> PathBuf {
    paths::config_dir().join("config.json")
}

pub fn port() -> u16 {
    load_config().port
}

pub fn bind_address() -> String {
    load_config().bind_address
}

pub fn alias_provider() -> AliasProvider {
    load_config().alias_provider
}

pub fn log_verbose() -> bool {
    load_config().log_verbose
}

pub fn log_stderr() -> bool {
    load_config().log_stderr
}

pub fn config_override_summary_lines(cfg: &LoadedConfig) -> Vec<String> {
    let file = read_file_config(&cfg.config_dir);
    let env: HashMap<_, _> = std::env::vars().collect();
    let mut out = Vec::new();
    if env.contains_key("CCP_BIND_ADDRESS") {
        out.push("bindAddress (env)".to_string());
    }
    if env.contains_key("PORT") {
        out.push("port (env)".to_string());
    }
    if env.contains_key("CCP_ALIAS_PROVIDER") {
        out.push("aliasProvider (env)".to_string());
    }
    if env.contains_key("CCP_LOG_VERBOSE") {
        out.push("log.verbose (env)".to_string());
    }
    if env.contains_key("CCP_LOG_STDERR") {
        out.push("log.stderr (env)".to_string());
    }
    if env.contains_key("CCP_CODEX_RESPONSES_API") {
        out.push("codex.responsesApi (env)".to_string());
    }
    if env.contains_key("CCP_CODEX_FULL_LANE") {
        out.push("codex.fullLane (env)".to_string());
    }
    if env.contains_key("CCP_CODEX_IMAGES_API") {
        out.push("codex.imagesApi (env)".to_string());
    }
    if env.contains_key("CCP_CODEX_IMAGES_BASE_URL") {
        out.push("codex.imagesBaseUrl (env)".to_string());
    }
    if env.contains_key("CCP_CODEX_TRANSCRIPTIONS_API") {
        out.push("codex.transcriptionsApi (env)".to_string());
    }
    if env.contains_key("CCP_KIMI_OAUTH_HOST") {
        out.push("kimi.oauthHost (env)".to_string());
    }
    if env.contains_key("CCP_KIMI_BASE_URL") {
        out.push("kimi.baseUrl (env)".to_string());
    }
    if env.contains_key("CCP_KIMI_API_KEY_BASE_URL") {
        out.push("kimi.apiKeyBaseUrl (env)".to_string());
    }
    if env.contains_key("CCP_CURSOR_BASE_URL") {
        out.push("cursor.baseUrl (env)".to_string());
    }
    if env.contains_key("CCP_CURSOR_CLIENT_VERSION") {
        out.push("cursor.clientVersion (env)".to_string());
    }
    if env.contains_key("CCP_KIMI_USER_AGENT") {
        out.push("kimi.userAgent (env)".to_string());
    }
    if env.contains_key("CCP_GROK_BASE_URL") {
        out.push("grok.baseUrl (env)".to_string());
    }
    if env.contains_key("CCP_GROK_CLIENT_VERSION") {
        out.push("grok.clientVersion (env)".to_string());
    }
    if env
        .get("CCP_CODEX_REASONING_SUMMARY")
        .is_some_and(|raw| !raw.is_empty())
    {
        out.push("CCP_CODEX_REASONING_SUMMARY (env)".to_string());
    }
    if env.contains_key("CCP_CODEX_SERVER_COMPACTION") {
        out.push("CCP_CODEX_SERVER_COMPACTION (env)".to_string());
    }
    if env.contains_key("CCP_CODEX_REQUEST_COMPRESSION") {
        out.push("CCP_CODEX_REQUEST_COMPRESSION (env)".to_string());
    }
    if env
        .get("CCP_AUTO_REVIEW_MODEL")
        .is_some_and(|raw| !raw.is_empty())
    {
        out.push("CCP_AUTO_REVIEW_MODEL (env)".to_string());
    }
    if env
        .get("CCP_AUTO_REVIEW_EFFORT")
        .is_some_and(|raw| valid_auto_review_effort(raw))
    {
        out.push("CCP_AUTO_REVIEW_EFFORT (env)".to_string());
    }
    if let Some(file_cfg) = file {
        if let Some(bind_address) = file_cfg.bind_address {
            out.push(format!("bindAddress: {bind_address}"));
        }
        if let Some(p) = file_cfg.port {
            out.push(format!("port: {p}"));
        }
        if let Some(alias) = file_cfg.alias_provider {
            out.push(format!("aliasProvider: {alias}"));
        }
        if file_cfg
            .auto_review_model
            .is_some_and(|model| !model.is_empty())
        {
            out.push("autoReviewModel (config)".to_string());
        }
        if file_cfg
            .auto_review_effort
            .as_ref()
            .and_then(serde_json::Value::as_str)
            .is_some_and(valid_auto_review_effort)
        {
            out.push("autoReviewEffort (config)".to_string());
        }
        if let Some(log) = file_cfg.log {
            if let Some(v) = log.verbose {
                out.push(format!("log.verbose: {v}"));
            }
            if let Some(v) = log.stderr {
                out.push(format!("log.stderr: {v}"));
            }
        }
        if let Some(codex) = file_cfg.codex {
            if codex
                .reasoning_summary
                .is_some_and(|value| !value.is_empty())
            {
                out.push("codex.reasoningSummary (config)".to_string());
            }
            if let Some(enabled) = codex.server_compaction {
                out.push(format!("codex.serverCompaction: {enabled}"));
            }
            if let Some(enabled) = codex.request_compression {
                out.push(format!("codex.requestCompression: {enabled}"));
            }
            if codex.responses_api == Some(true) {
                out.push("codex.responsesApi: true".to_string());
            }
            if codex.full_lane == Some(true) {
                out.push("codex.fullLane: true".to_string());
            }
            if codex.images_api == Some(true) {
                out.push("codex.imagesApi: true".to_string());
            }
            if codex.images_base_url.is_some() {
                out.push("codex.imagesBaseUrl (config)".to_string());
            }
            if codex.transcriptions_api == Some(true) {
                out.push("codex.transcriptionsApi: true".to_string());
            }
            if let Some(ms) = codex.header_timeout_ms {
                out.push(format!("codex.headerTimeoutMs: {ms}"));
            }
        }
    }
    out
}

pub fn grok_base_url() -> String {
    let env: HashMap<_, _> = std::env::vars().collect();
    if let Some(raw) = env.get("CCP_GROK_BASE_URL") {
        return raw.clone();
    }
    if let Some(grok) = read_file_config(&paths::config_dir()).and_then(|f| f.grok)
        && let Some(url) = grok.base_url
    {
        return url;
    }
    "https://cli-chat-proxy.grok.com/v1".to_string()
}

pub fn grok_client_version() -> String {
    let env: HashMap<_, _> = std::env::vars().collect();
    if let Some(raw) = env.get("CCP_GROK_CLIENT_VERSION") {
        return raw.clone();
    }
    if let Some(grok) = read_file_config(&paths::config_dir()).and_then(|f| f.grok)
        && let Some(version) = grok.client_version
    {
        return version;
    }
    "1.0.13".to_string()
}

// ---------------------------------------------------------------------------
// Grok tool-image policy (CCP_GROK_TOOL_IMAGE)
// ---------------------------------------------------------------------------

/// How the Grok translator treats Anthropic `image` blocks (tool results and
/// top-level user messages). `omit` is the safe default: degrade to the L1
/// placeholder string. `reattach` keeps the placeholder in the tool output and
/// additionally appends a user message carrying the images as `input_image`
/// data URLs. `inline` sends the tool output itself as an array of
/// `input_text` + `input_image` parts (string-only outputs still serialize as
/// plain strings). `reject` restores the pre-L1 hard error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GrokToolImageMode {
    Omit,
    Reattach,
    Inline,
    Reject,
}

pub fn parse_grok_tool_image_mode(raw: Option<&str>) -> GrokToolImageMode {
    match raw.map(str::trim) {
        Some("reattach") => GrokToolImageMode::Reattach,
        Some("inline") => GrokToolImageMode::Inline,
        Some("reject") => GrokToolImageMode::Reject,
        // Any unknown/empty value degrades to the safe default.
        _ => GrokToolImageMode::Omit,
    }
}

pub fn grok_tool_image_mode() -> GrokToolImageMode {
    parse_grok_tool_image_mode(std::env::var("CCP_GROK_TOOL_IMAGE").ok().as_deref())
}

/// Warn once at startup when an unknown mode was requested. Called from the
/// Grok provider constructor rather than per request.
pub fn warn_grok_tool_image_mode_once(log: &crate::logging::Logger) {
    match std::env::var("CCP_GROK_TOOL_IMAGE")
        .ok()
        .as_deref()
        .map(str::trim)
    {
        Some(other) if !matches!(other, "" | "omit" | "reattach" | "inline" | "reject") => {
            let mut fields = serde_json::Map::new();
            fields.insert(
                "value".to_string(),
                serde_json::Value::String(other.to_string()),
            );
            log.warn(
                "unrecognized CCP_GROK_TOOL_IMAGE value; falling back to omit",
                Some(fields),
            );
        }
        _ => {}
    }
}

// ---------------------------------------------------------------------------
// Grok hosted-search policy (CCP_GROK_HOSTED_SEARCH)
// ---------------------------------------------------------------------------

/// Whether the Grok translator replaces caller search tools with xAI-hosted
/// search and requires hosted tool use on explicit search turns.
///
/// The disabled policy preserves caller tools, instructions, and tool choice.
/// It adds `x_search` only to X-specific turns because the caller has no
/// equivalent access to xAI's X index.
///
/// The enabled policy favors xAI-hosted search and citations. Hosted tools
/// replace caller search implementations, matching turns receive search
/// guidance, and explicit search turns use `tool_choice: required`.
///
/// Set `CCP_GROK_HOSTED_SEARCH` to `1`, `on`, or `true` to enable this policy.
pub fn parse_grok_hosted_search(raw: Option<&str>) -> bool {
    matches!(raw.map(str::trim), Some("1" | "on" | "true"))
}

pub fn grok_hosted_search() -> bool {
    parse_grok_hosted_search(std::env::var("CCP_GROK_HOSTED_SEARCH").ok().as_deref())
}

// ---------------------------------------------------------------------------
// Grok hosted-search block shape (CCP_GROK_SEARCH_BLOCKS)
// ---------------------------------------------------------------------------

/// How a hosted search that xAI ran is reported to the client.
///
/// `Text` projects the search query into a standard `text` block.
///
/// `Native` preserves the Anthropic server-tool shape: `server_tool_use`
/// followed by `web_search_tool_result` or `x_search_tool_result`. Select this
/// shape for clients that consume hosted-tool blocks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GrokSearchBlocks {
    Text,
    Native,
}

pub fn parse_grok_search_blocks(raw: Option<&str>) -> GrokSearchBlocks {
    match raw.map(str::trim) {
        Some("native") => GrokSearchBlocks::Native,
        // Text is the compatibility-safe fallback for empty or unknown values.
        _ => GrokSearchBlocks::Text,
    }
}

pub fn grok_search_blocks() -> GrokSearchBlocks {
    parse_grok_search_blocks(std::env::var("CCP_GROK_SEARCH_BLOCKS").ok().as_deref())
}

pub fn is_verbose() -> bool {
    log_verbose()
}

pub fn anthropic_base_url() -> String {
    let env: HashMap<_, _> = std::env::vars().collect();
    if let Some(raw) = env.get("CCP_ANTHROPIC_BASE_URL") {
        return raw.clone();
    }
    "https://api.anthropic.com".to_string()
}

/// A cascaded `--serve` reaches Anthropic through the next account proxy, which
/// intercepts TLS, so its CA (PEM) must be trusted too.
pub fn anthropic_upstream_proxy() -> Option<(String, String)> {
    let proxy = std::env::var("CCP_ANTHROPIC_PROXY").ok()?;
    let ca = std::env::var("CCP_ANTHROPIC_PROXY_CA").ok()?;
    Some((proxy, ca))
}

pub fn kimi_oauth_host() -> String {
    let env: HashMap<_, _> = std::env::vars().collect();
    if let Some(raw) = env.get("CCP_KIMI_OAUTH_HOST") {
        return raw.clone();
    }
    let config_dir = paths::config_dir();
    if let Some(file) = read_file_config(&config_dir)
        && let Some(kimi) = file.kimi
        && let Some(host) = kimi.oauth_host
    {
        return host;
    }
    "https://auth.kimi.com".to_string()
}

pub fn kimi_base_url() -> String {
    let env: HashMap<_, _> = std::env::vars().collect();
    if let Some(raw) = env.get("CCP_KIMI_BASE_URL") {
        return raw.clone();
    }
    let config_dir = paths::config_dir();
    if let Some(file) = read_file_config(&config_dir)
        && let Some(kimi) = file.kimi
        && let Some(url) = kimi.base_url
    {
        return url;
    }
    "https://api.kimi.com/coding/v1".to_string()
}

pub fn kimi_api_key_base_url() -> String {
    std::env::var("CCP_KIMI_API_KEY_BASE_URL").unwrap_or_else(|_| {
        crate::providers::kimi::translate::model_allowlist::MOONSHOT_BASE_URL.to_string()
    })
}

/// `CCP_ZAI_BASE_URL`, `CCP_MINIMAX_BASE_URL`: the vendor's `base_url_env`.
pub fn keyed_base_url(vendor: &crate::providers::keyed::Vendor) -> String {
    std::env::var(vendor.base_url_env).unwrap_or_else(|_| vendor.default_base_url.to_string())
}

/// `CCP_<NAME>_BASE_URL`, else the row's default.
pub fn openai_vendor_base_url(vendor: &crate::providers::openai_vendors::Vendor) -> String {
    std::env::var(vendor.base_url_env).unwrap_or_else(|_| vendor.default_base_url.to_string())
}

pub fn kimi_user_agent(default: &str) -> String {
    let env: HashMap<_, _> = std::env::vars().collect();
    if let Some(raw) = env.get("CCP_KIMI_USER_AGENT") {
        return raw.clone();
    }
    if let Some(raw) = env.get("CCP_USER_AGENT") {
        return raw.clone();
    }
    let config_dir = paths::config_dir();
    if let Some(file) = read_file_config(&config_dir)
        && let Some(kimi) = file.kimi
        && let Some(ua) = kimi.user_agent
    {
        return ua;
    }
    default.to_string()
}

// ---------------------------------------------------------------------------
// Codex config
// ---------------------------------------------------------------------------

pub fn codex_base_url(default: &str) -> String {
    let env: HashMap<_, _> = std::env::vars().collect();
    if let Some(raw) = env.get("CCP_CODEX_BASE_URL") {
        return raw.clone();
    }
    if let Some(raw) = env.get("CLAUDE_CODE_PROXY_CODEX_BASE_URL") {
        return raw.clone();
    }
    let config_dir = paths::config_dir();
    if let Some(file) = read_file_config(&config_dir)
        && let Some(codex) = file.codex
        && let Some(url) = codex.base_url
    {
        return url;
    }
    default.to_string()
}

pub fn codex_originator(default: &str) -> String {
    let env: HashMap<_, _> = std::env::vars().collect();
    if let Some(raw) = env.get("CCP_CODEX_ORIGINATOR") {
        return raw.clone();
    }
    let config_dir = paths::config_dir();
    if let Some(file) = read_file_config(&config_dir)
        && let Some(codex) = file.codex
        && let Some(val) = codex.originator
    {
        return val;
    }
    default.to_string()
}

pub fn codex_user_agent(default: &str) -> String {
    let env: HashMap<_, _> = std::env::vars().collect();
    if let Some(raw) = env.get("CCP_CODEX_USER_AGENT") {
        return raw.clone();
    }
    if let Some(raw) = env.get("CCP_USER_AGENT") {
        return raw.clone();
    }
    let config_dir = paths::config_dir();
    if let Some(file) = read_file_config(&config_dir)
        && let Some(codex) = file.codex
        && let Some(ua) = codex.user_agent
    {
        return ua;
    }
    default.to_string()
}

pub fn codex_previous_response_id() -> bool {
    let env: HashMap<_, _> = std::env::vars().collect();
    if let Some(raw) = env.get("CCP_CODEX_PREVIOUS_RESPONSE_ID") {
        return matches!(raw.to_ascii_lowercase().as_str(), "1" | "true" | "yes");
    }
    let config_dir = paths::config_dir();
    if let Some(file) = read_file_config(&config_dir)
        && let Some(codex) = file.codex
        && let Some(val) = codex.previous_response_id
    {
        return val;
    }
    false
}

pub fn codex_request_compression() -> bool {
    let env: HashMap<_, _> = std::env::vars().collect();
    if let Some(raw) = env.get("CCP_CODEX_REQUEST_COMPRESSION") {
        match raw.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => return true,
            "0" | "false" | "no" | "off" => return false,
            _ => {}
        }
    }
    let config_dir = paths::config_dir();
    if let Some(file) = read_file_config(&config_dir)
        && let Some(codex) = file.codex
        && let Some(enabled) = codex.request_compression
    {
        return enabled;
    }
    false
}

pub fn codex_server_compaction() -> bool {
    let env: HashMap<_, _> = std::env::vars().collect();
    if let Some(raw) = env.get("CCP_CODEX_SERVER_COMPACTION") {
        match raw.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => return true,
            "0" | "false" | "no" | "off" => return false,
            _ => {}
        }
    }
    let config_dir = paths::config_dir();
    if let Some(file) = read_file_config(&config_dir)
        && let Some(codex) = file.codex
        && let Some(enabled) = codex.server_compaction
    {
        return enabled;
    }
    false
}

pub fn codex_responses_api() -> bool {
    let env: HashMap<_, _> = std::env::vars().collect();
    if let Some(raw) = env.get("CCP_CODEX_RESPONSES_API") {
        return matches!(raw.to_ascii_lowercase().as_str(), "1" | "true" | "yes");
    }
    let config_dir = paths::config_dir();
    if let Some(file) = read_file_config(&config_dir)
        && let Some(codex) = file.codex
        && let Some(enabled) = codex.responses_api
    {
        return enabled;
    }
    false
}

pub fn codex_full_lane() -> bool {
    let env: HashMap<_, _> = std::env::vars().collect();
    if let Some(raw) = env.get("CCP_CODEX_FULL_LANE") {
        return matches!(raw.to_ascii_lowercase().as_str(), "1" | "true" | "yes");
    }
    let config_dir = paths::config_dir();
    if let Some(file) = read_file_config(&config_dir)
        && let Some(codex) = file.codex
        && let Some(enabled) = codex.full_lane
    {
        return enabled;
    }
    false
}

pub fn codex_images_api() -> bool {
    let env: HashMap<_, _> = std::env::vars().collect();
    if let Some(raw) = env.get("CCP_CODEX_IMAGES_API") {
        return matches!(raw.to_ascii_lowercase().as_str(), "1" | "true" | "yes");
    }
    let config_dir = paths::config_dir();
    if let Some(file) = read_file_config(&config_dir)
        && let Some(codex) = file.codex
        && let Some(enabled) = codex.images_api
    {
        return enabled;
    }
    false
}

pub fn codex_transcriptions_api() -> bool {
    let env: HashMap<_, _> = std::env::vars().collect();
    if let Some(raw) = env.get("CCP_CODEX_TRANSCRIPTIONS_API") {
        return matches!(raw.to_ascii_lowercase().as_str(), "1" | "true" | "yes");
    }
    let config_dir = paths::config_dir();
    if let Some(file) = read_file_config(&config_dir)
        && let Some(codex) = file.codex
        && let Some(enabled) = codex.transcriptions_api
    {
        return enabled;
    }
    false
}

pub fn codex_images_base_url() -> String {
    let env: HashMap<_, _> = std::env::vars().collect();
    if let Some(raw) = env.get("CCP_CODEX_IMAGES_BASE_URL") {
        return raw.clone();
    }
    let config_dir = paths::config_dir();
    if let Some(file) = read_file_config(&config_dir)
        && let Some(codex) = file.codex
        && let Some(url) = codex.images_base_url
    {
        return url;
    }
    "https://chatgpt.com/backend-api/codex".to_string()
}

pub fn codex_service_tier() -> Option<String> {
    let env: HashMap<_, _> = std::env::vars().collect();
    if let Some(raw) = env.get("CCP_CODEX_SERVICE_TIER") {
        return Some(raw.clone());
    }
    let config_dir = paths::config_dir();
    if let Some(file) = read_file_config(&config_dir)
        && let Some(codex) = file.codex
    {
        return codex.service_tier;
    }
    None
}

pub fn codex_effort() -> Option<String> {
    let env: HashMap<_, _> = std::env::vars().collect();
    if let Some(raw) = env.get("CCP_CODEX_EFFORT") {
        return Some(raw.clone());
    }
    let config_dir = paths::config_dir();
    if let Some(file) = read_file_config(&config_dir)
        && let Some(codex) = file.codex
    {
        return codex.effort;
    }
    None
}

pub fn codex_reasoning_summary() -> Option<String> {
    let env: HashMap<_, _> = std::env::vars().collect();
    if let Some(raw) = env
        .get("CCP_CODEX_REASONING_SUMMARY")
        .filter(|raw| !raw.is_empty())
    {
        return Some(raw.clone());
    }
    let config_dir = paths::config_dir();
    if let Some(file) = read_file_config(&config_dir)
        && let Some(codex) = file.codex
        && let Some(summary) = codex.reasoning_summary.filter(|raw| !raw.is_empty())
    {
        return Some(summary);
    }
    None
}

pub fn codex_model() -> Option<String> {
    let env: HashMap<_, _> = std::env::vars().collect();
    if let Some(raw) = env.get("CCP_CODEX_MODEL") {
        return Some(raw.clone());
    }
    let config_dir = paths::config_dir();
    if let Some(file) = read_file_config(&config_dir)
        && let Some(codex) = file.codex
    {
        return codex.model;
    }
    None
}

pub fn auto_review_model() -> Option<String> {
    let env: HashMap<_, _> = std::env::vars().collect();
    if let Some(raw) = env
        .get("CCP_AUTO_REVIEW_MODEL")
        .filter(|raw| !raw.is_empty())
    {
        return Some(raw.clone());
    }
    read_file_config(&paths::config_dir())
        .and_then(|file| file.auto_review_model)
        .filter(|model| !model.is_empty())
}

pub fn auto_review_effort() -> Option<String> {
    std::env::var("CCP_AUTO_REVIEW_EFFORT")
        .ok()
        .filter(|raw| valid_auto_review_effort(raw))
        .or_else(|| {
            let value = read_file_config(&paths::config_dir())?.auto_review_effort?;
            value
                .as_str()
                .filter(|raw| valid_auto_review_effort(raw))
                .map(str::to_owned)
        })
}

fn valid_auto_review_effort(effort: &str) -> bool {
    matches!(effort, "low" | "medium" | "high" | "xhigh" | "max")
}

// ---------------------------------------------------------------------------
// Codex transport config
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodexTransport {
    Http,
    WebSocket,
    Auto,
}

impl CodexTransport {
    pub fn as_str(self) -> &'static str {
        match self {
            CodexTransport::Http => "http",
            CodexTransport::WebSocket => "websocket",
            CodexTransport::Auto => "auto",
        }
    }
}

fn parse_codex_transport(raw: &str) -> Option<CodexTransport> {
    match raw {
        "http" => Some(CodexTransport::Http),
        "websocket" => Some(CodexTransport::WebSocket),
        "auto" => Some(CodexTransport::Auto),
        _ => None,
    }
}

pub fn codex_transport() -> CodexTransport {
    let env: HashMap<_, _> = std::env::vars().collect();
    if let Some(raw) = env.get("CCP_CODEX_TRANSPORT")
        && let Some(transport) = parse_codex_transport(raw)
    {
        return transport;
    }
    let config_dir = paths::config_dir();
    if let Some(file) = read_file_config(&config_dir)
        && let Some(codex) = file.codex
        && let Some(transport) = codex.transport.as_deref().and_then(parse_codex_transport)
    {
        return transport;
    }
    if codex_request_compression() {
        return CodexTransport::Http;
    }
    CodexTransport::Auto
}

/// How long an HTTP-transport request waits for the Codex response headers.
///
/// Codex withholds the response head until the model produces its first
/// output, so the wait tracks how much reasoning the request asks for rather
/// than the health of the connection. A large request to a high-effort model
/// can hold the head for minutes, and the timeout firing fails the request
/// outright, so the default is generous. Lower it only where a request that
/// slow is better failed than waited out. Values below
/// `CODEX_MIN_HEADER_TIMEOUT_MS` are ignored rather than clamped, so a typo
/// does not hide behind a working default.
pub const CODEX_DEFAULT_HEADER_TIMEOUT_MS: u64 = 300_000;
pub const CODEX_MIN_HEADER_TIMEOUT_MS: u64 = 1_000;

pub fn codex_header_timeout_ms() -> u64 {
    let env: HashMap<_, _> = std::env::vars().collect();
    if let Some(ms) = env
        .get("CCP_CODEX_HEADER_TIMEOUT_MS")
        .and_then(|raw| raw.trim().parse::<u64>().ok())
        .filter(|ms| *ms >= CODEX_MIN_HEADER_TIMEOUT_MS)
    {
        return ms;
    }
    let config_dir = paths::config_dir();
    if let Some(file) = read_file_config(&config_dir)
        && let Some(codex) = file.codex
        && let Some(ms) = codex
            .header_timeout_ms
            .filter(|ms| *ms >= CODEX_MIN_HEADER_TIMEOUT_MS)
    {
        return ms;
    }
    CODEX_DEFAULT_HEADER_TIMEOUT_MS
}

// ---------------------------------------------------------------------------
// Cursor config
// ---------------------------------------------------------------------------

pub fn cursor_base_url() -> String {
    let env: HashMap<_, _> = std::env::vars().collect();
    if let Some(raw) = env.get("CCP_CURSOR_BASE_URL") {
        return raw.clone();
    }
    let config_dir = paths::config_dir();
    if let Some(file) = read_file_config(&config_dir)
        && let Some(cursor) = file.cursor
        && let Some(url) = cursor.base_url
    {
        return url;
    }
    "https://api2.cursor.sh".to_string()
}

pub fn cursor_client_version() -> String {
    let env: HashMap<_, _> = std::env::vars().collect();
    if let Some(raw) = env.get("CCP_CURSOR_CLIENT_VERSION") {
        return raw.clone();
    }
    let config_dir = paths::config_dir();
    if let Some(file) = read_file_config(&config_dir)
        && let Some(cursor) = file.cursor
        && let Some(version) = cursor.client_version
    {
        return version;
    }
    // RunInference answers `permission_denied` unless the version ends in `-agent-host`, as the
    // Grok Build CLI's agent host sends it (2026-12-11; a cursor-agent `cli-<date>-<hash>` is refused).
    "cli-2026.12.11-agent-host".to_string()
}

pub fn cursor_agent_bundle() -> Option<String> {
    let env: HashMap<_, _> = std::env::vars().collect();
    if let Some(raw) = env.get("CCP_CURSOR_AGENT_BUNDLE") {
        return Some(raw.clone());
    }
    let config_dir = paths::config_dir();
    if let Some(file) = read_file_config(&config_dir)
        && let Some(cursor) = file.cursor
        && let Some(bundle) = cursor.agent_bundle
    {
        return Some(bundle);
    }
    None
}

// ---------------------------------------------------------------------------
// Inbound proxy auth
// ---------------------------------------------------------------------------

/// Token required on inbound `/v1/*` requests. `None` leaves the proxy open,
/// which is the default and preserves existing deployments.
pub fn inbound_auth_token() -> Option<String> {
    let env: HashMap<_, _> = std::env::vars().collect();
    if let Some(raw) = env.get("CCP_AUTH_TOKEN") {
        return non_blank(raw.clone());
    }
    if let Some(path) = env.get("CCP_AUTH_TOKEN_FILE")
        && let Some(token) = read_token_file(Path::new(path))
    {
        return Some(token);
    }
    let config_dir = paths::config_dir();
    let file = read_file_config(&config_dir)?;
    let auth = file.auth?;
    if let Some(token) = auth.token.and_then(non_blank) {
        return Some(token);
    }
    auth.token_file
        .as_deref()
        .and_then(|path| read_token_file(Path::new(path)))
}

fn non_blank(value: String) -> Option<String> {
    let trimmed = value.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn read_token_file(path: &Path) -> Option<String> {
    fs::read_to_string(path).ok().and_then(non_blank)
}

/// True when the bind address accepts connections from outside this machine.
pub fn is_loopback_bind(bind_address: &str) -> bool {
    bind_address
        .parse::<std::net::IpAddr>()
        .map(|ip| ip.is_loopback())
        .unwrap_or(false)
}

// ---------------------------------------------------------------------------
// Gemini config (gemini-web-api, OpenAI-compatible)
// ---------------------------------------------------------------------------

pub fn gemini_base_url() -> String {
    let env: HashMap<_, _> = std::env::vars().collect();
    if let Some(raw) = env.get("CCP_GEMINI_BASE_URL") {
        return raw.clone();
    }
    let config_dir = paths::config_dir();
    if let Some(file) = read_file_config(&config_dir)
        && let Some(gemini) = file.gemini
        && let Some(url) = gemini.base_url
    {
        return url;
    }
    "http://localhost:8100/v1".to_string()
}

/// Optional key for the gemini-web-api server. That server accepts any value by
/// default, so this is only needed when it is deployed behind its own auth.
pub fn gemini_api_key() -> Option<String> {
    let env: HashMap<_, _> = std::env::vars().collect();
    if let Some(raw) = env.get("CCP_GEMINI_API_KEY") {
        return non_blank(raw.clone());
    }
    let config_dir = paths::config_dir();
    read_file_config(&config_dir)?
        .gemini?
        .api_key
        .and_then(non_blank)
}

// ---------------------------------------------------------------------------
// cursor-agent CLI config
// ---------------------------------------------------------------------------

pub fn cursor_cli_binary() -> String {
    let env: HashMap<_, _> = std::env::vars().collect();
    if let Some(raw) = env.get("CCP_CURSOR_CLI_BINARY") {
        return raw.clone();
    }
    let config_dir = paths::config_dir();
    if let Some(file) = read_file_config(&config_dir)
        && let Some(cursor_cli) = file.cursor_cli
        && let Some(binary) = cursor_cli.binary
    {
        return binary;
    }
    "cursor-agent".to_string()
}

/// Gate on write access. `cursor-agent` runs its own tools, so a write-enabled
/// run can edit the workspace; that stays opt-in.
pub fn cursor_cli_allow_write() -> bool {
    let env: HashMap<_, _> = std::env::vars().collect();
    if let Some(raw) = env.get("CCP_CURSOR_CLI_ALLOW_WRITE") {
        return matches!(
            raw.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        );
    }
    let config_dir = paths::config_dir();
    if let Some(file) = read_file_config(&config_dir)
        && let Some(cursor_cli) = file.cursor_cli
        && let Some(allow) = cursor_cli.allow_write
    {
        return allow;
    }
    false
}

pub fn cursor_cli_timeout_secs() -> u64 {
    let env: HashMap<_, _> = std::env::vars().collect();
    if let Some(raw) = env.get("CCP_CURSOR_CLI_TIMEOUT_SECS")
        && let Ok(parsed) = raw.trim().parse::<u64>()
        && parsed > 0
    {
        return parsed;
    }
    let config_dir = paths::config_dir();
    if let Some(file) = read_file_config(&config_dir)
        && let Some(cursor_cli) = file.cursor_cli
        && let Some(secs) = cursor_cli.timeout_secs
        && secs > 0
    {
        return secs;
    }
    900
}

// ---------------------------------------------------------------------------
// agy (Antigravity CLI) config
// ---------------------------------------------------------------------------

fn agy_file_config() -> Option<AgyConfig> {
    read_file_config(&paths::config_dir())?.agy
}

pub fn agy_binary() -> String {
    std::env::var("CCP_AGY_BINARY")
        .ok()
        .and_then(non_blank)
        .or_else(|| agy_file_config()?.binary.and_then(non_blank))
        .unwrap_or_else(|| "agy".to_string())
}

/// `agy-agent:` runs agy in `auto` mode, which edits the workspace; opt-in.
pub fn agy_allow_write() -> bool {
    if let Ok(raw) = std::env::var("CCP_AGY_ALLOW_WRITE") {
        return matches!(
            raw.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        );
    }
    agy_file_config()
        .and_then(|agy| agy.allow_write)
        .unwrap_or(false)
}

pub fn agy_timeout_secs() -> u64 {
    std::env::var("CCP_AGY_TIMEOUT_SECS")
        .ok()
        .and_then(|raw| raw.trim().parse::<u64>().ok())
        .or_else(|| agy_file_config()?.timeout_secs)
        .filter(|secs| *secs > 0)
        .unwrap_or(900)
}

pub fn agy_workspace() -> Option<String> {
    std::env::var("CCP_AGY_WORKSPACE")
        .ok()
        .and_then(non_blank)
        .or_else(|| agy_file_config()?.workspace.and_then(non_blank))
}

// ---------------------------------------------------------------------------
// agy-api (Antigravity model endpoint over HTTPS) config
// ---------------------------------------------------------------------------

const AGY_API_USER_AGENT: &str =
    "antigravity/2.37.0 (aidev_client; os_type=linux; arch=amd64; cl=1031268331)";

fn agy_api_file_config() -> Option<AgyApiConfig> {
    read_file_config(&paths::config_dir())?.agy_api
}

fn agy_api_setting(env: &str, file: fn(AgyApiConfig) -> Option<String>) -> Option<String> {
    std::env::var(env)
        .ok()
        .and_then(non_blank)
        .or_else(|| file(agy_api_file_config()?).and_then(non_blank))
}

fn agy_api_switch(env: &str, file: fn(AgyApiConfig) -> Option<bool>) -> bool {
    if let Ok(raw) = std::env::var(env) {
        return matches!(
            raw.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        );
    }
    agy_api_file_config().and_then(file).unwrap_or(false)
}

/// Whether the Antigravity login may be used at all. Off by default: Google restricts
/// accounts whose login is used outside its own app (it did on 2026-12-25). While off,
/// the session file is never read and nothing is sent to Google.
pub fn agy_api_enabled() -> bool {
    agy_api_switch("CCP_AGY_API_ENABLED", |c| c.enabled)
}

/// Whether `agy-api` ids are listed. Off by default: Cloud Code refuses Claude
/// Code's own system prompt in `systemInstruction`, so for this proxy's main
/// client a listed id answers 429 unless `agy_api_system_as_user` is on. An id
/// asked for by name still routes.
pub fn agy_api_listed() -> bool {
    agy_api_enabled() && agy_api_switch("CCP_AGY_API_LIST", |c| c.list)
}

/// Whether `agy-api` sends the client's system prompt as the first part of the
/// first user turn instead of `systemInstruction`. Off by default: Cloud Code
/// answers a fake 429 to Claude Code's prompt in `systemInstruction` and serves
/// the same text in a user turn (measured 2026-12-09).
pub fn agy_api_system_as_user() -> bool {
    agy_api_switch("CCP_AGY_API_SYSTEM_AS_USER", |c| c.system_as_user)
}

/// The session file the `agy` CLI writes when no OS keyring is available.
pub fn agy_api_token_file() -> PathBuf {
    agy_api_setting("CCP_AGY_API_TOKEN_FILE", |c| c.token_file)
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            std::env::var_os("HOME")
                .map(PathBuf::from)
                .unwrap_or_default()
                .join(".gemini/antigravity-cli/antigravity-oauth-token")
        })
}

pub fn agy_api_base_url() -> String {
    agy_api_setting("CCP_AGY_API_BASE_URL", |c| c.base_url)
        .unwrap_or_else(|| "https://daily-cloudcode-pa.googleapis.com".to_string())
        .trim_end_matches('/')
        .to_string()
}

pub fn agy_api_token_url() -> String {
    agy_api_setting("CCP_AGY_API_TOKEN_URL", |c| c.token_url)
        .unwrap_or_else(|| "https://oauth2.googleapis.com/token".to_string())
}

/// The OAuth client the session refreshes with, taken from the user's own
/// Antigravity install. Nothing is built in: without it the backend is unavailable.
pub fn agy_api_client_id() -> Option<String> {
    agy_api_setting("CCP_AGY_API_CLIENT_ID", |c| c.client_id)
}

pub fn agy_api_client_secret() -> Option<String> {
    agy_api_setting("CCP_AGY_API_CLIENT_SECRET", |c| c.client_secret)
}

pub fn agy_api_user_agent() -> String {
    agy_api_setting("CCP_AGY_API_USER_AGENT", |c| c.user_agent)
        .unwrap_or_else(|| AGY_API_USER_AGENT.to_string())
}

/// List every backend, including ones nothing is signed into.
///
/// Off by default: an id in the `/model` picker that can only ever 400 is worse
/// than an id that is missing, and the unknown-model error stays readable.
pub fn show_all_models() -> bool {
    matches!(
        std::env::var("CCP_SHOW_ALL_MODELS").ok().as_deref(),
        Some("1") | Some("true")
    )
}

pub fn cursor_cli_workspace() -> Option<String> {
    let env: HashMap<_, _> = std::env::vars().collect();
    if let Some(raw) = env.get("CCP_CURSOR_CLI_WORKSPACE") {
        return non_blank(raw.clone());
    }
    let config_dir = paths::config_dir();
    read_file_config(&config_dir)?
        .cursor_cli?
        .workspace
        .and_then(non_blank)
}

pub fn cursor_cli_default_model() -> Option<String> {
    let env: HashMap<_, _> = std::env::vars().collect();
    if let Some(raw) = env.get("CCP_CURSOR_CLI_DEFAULT_MODEL") {
        return non_blank(raw.clone());
    }
    let config_dir = paths::config_dir();
    read_file_config(&config_dir)?
        .cursor_cli?
        .default_model
        .and_then(non_blank)
}

#[cfg(test)]
mod tests {
    use super::*;
    use once_cell::sync::Lazy;
    use std::sync::Mutex;

    static ENV_LOCK: Lazy<Mutex<()>> = Lazy::new(|| Mutex::new(()));

    /// Clears the environment knobs the config accessors read and points the
    /// config dir at `config`, so neither the developer's shell nor their real
    /// config.json can leak into the test. Every change is restored when the
    /// guards drop, including `CCP_CONFIG_DIR`: a plain `remove_var` here would
    /// strip a `CCP_CONFIG_DIR` the developer exported to isolate the whole
    /// run, and every later test in the process that reads config through
    /// `paths::config_dir()` would fall back to the real config file.
    fn isolated_env(config: &tempfile::TempDir) -> Vec<EnvGuard> {
        let mut guards = vec![
            EnvGuard::unset("CCP_BIND_ADDRESS"),
            EnvGuard::unset("CCP_CODEX_TRANSPORT"),
            EnvGuard::unset("CCP_LOG_VERBOSE"),
            EnvGuard::unset("CCP_LOG_STDERR"),
            EnvGuard::unset("CCP_CODEX_REASONING_SUMMARY"),
            EnvGuard::unset("CCP_CODEX_REQUEST_COMPRESSION"),
            EnvGuard::unset("CCP_CODEX_SERVER_COMPACTION"),
            EnvGuard::unset("CCP_CODEX_RESPONSES_API"),
            EnvGuard::unset("CCP_CODEX_FULL_LANE"),
            EnvGuard::unset("CCP_CODEX_IMAGES_API"),
            EnvGuard::unset("CCP_CODEX_IMAGES_BASE_URL"),
            EnvGuard::unset("CCP_CODEX_TRANSCRIPTIONS_API"),
            EnvGuard::unset("CCP_CODEX_HEADER_TIMEOUT_MS"),
            EnvGuard::unset("CCP_AUTO_REVIEW_MODEL"),
            EnvGuard::unset("CCP_AUTO_REVIEW_EFFORT"),
            EnvGuard::unset("CCP_GROK_CLIENT_VERSION"),
        ];
        guards.push(EnvGuard::set("CCP_CONFIG_DIR", config.path()));
        guards
    }

    fn config_env(config: &tempfile::TempDir) -> HashMap<String, String> {
        HashMap::from([(
            "CCP_CONFIG_DIR".to_string(),
            config.path().to_string_lossy().into_owned(),
        )])
    }

    #[test]
    fn grok_client_version_defaults_and_overrides() {
        let _lock = ENV_LOCK.lock().unwrap();
        let config = tempfile::TempDir::new().unwrap();
        let _guards = isolated_env(&config);
        assert_eq!(grok_client_version(), "1.0.13");

        std::fs::write(
            config.path().join("config.json"),
            r#"{"grok":{"clientVersion":"1.0.14"}}"#,
        )
        .unwrap();
        assert_eq!(grok_client_version(), "1.0.14");

        let _version = EnvGuard::set("CCP_GROK_CLIENT_VERSION", "1.0.15");
        assert_eq!(grok_client_version(), "1.0.15");
    }

    #[test]
    fn bind_address_defaults_to_loopback() {
        let config = tempfile::TempDir::new().unwrap();
        let env = config_env(&config);

        assert_eq!(load_config_for_env(&env).bind_address, "127.0.0.1");
    }

    #[test]
    fn bind_address_reads_config_and_env_takes_precedence() {
        let config = tempfile::TempDir::new().unwrap();
        std::fs::write(
            config.path().join("config.json"),
            r#"{"bindAddress":"192.0.2.10"}"#,
        )
        .unwrap();
        let mut env = config_env(&config);

        assert_eq!(load_config_for_env(&env).bind_address, "192.0.2.10");
        env.insert("CCP_BIND_ADDRESS".to_string(), "0.0.0.0".to_string());
        assert_eq!(load_config_for_env(&env).bind_address, "0.0.0.0");
    }

    struct EnvGuard {
        key: &'static str,
        previous: Option<std::ffi::OsString>,
    }

    impl EnvGuard {
        fn set(key: &'static str, value: impl AsRef<std::ffi::OsStr>) -> Self {
            let previous = std::env::var_os(key);
            unsafe {
                std::env::set_var(key, value);
            }
            Self { key, previous }
        }

        fn unset(key: &'static str) -> Self {
            let previous = std::env::var_os(key);
            unsafe {
                std::env::remove_var(key);
            }
            Self { key, previous }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            unsafe {
                match self.previous.take() {
                    Some(value) => std::env::set_var(self.key, value),
                    None => std::env::remove_var(self.key),
                }
            }
        }
    }

    #[test]
    fn isolated_env_restores_an_exported_config_dir() {
        let _guard = ENV_LOCK.lock().unwrap();
        let exported = tempfile::TempDir::new().unwrap();
        let _exported_env = EnvGuard::set("CCP_CONFIG_DIR", exported.path());
        {
            let config = tempfile::TempDir::new().unwrap();
            let _env = isolated_env(&config);
            assert_eq!(paths::config_dir(), config.path());
        }
        assert_eq!(paths::config_dir(), exported.path());
    }

    #[test]
    fn codex_transport_defaults_to_auto() {
        let _guard = ENV_LOCK.lock().unwrap();
        let config = tempfile::TempDir::new().unwrap();
        let _env = isolated_env(&config);
        assert_eq!(codex_transport(), CodexTransport::Auto);
    }

    #[test]
    fn codex_transport_reads_env() {
        let _guard = ENV_LOCK.lock().unwrap();
        let config = tempfile::TempDir::new().unwrap();
        let _env = isolated_env(&config);
        let _transport = EnvGuard::set("CCP_CODEX_TRANSPORT", "auto");
        assert_eq!(codex_transport(), CodexTransport::Auto);
    }

    #[test]
    fn codex_transport_env_websocket() {
        let _guard = ENV_LOCK.lock().unwrap();
        let config = tempfile::TempDir::new().unwrap();
        let _env = isolated_env(&config);
        let _transport = EnvGuard::set("CCP_CODEX_TRANSPORT", "websocket");
        assert_eq!(codex_transport(), CodexTransport::WebSocket);
    }

    #[test]
    fn codex_transport_invalid_env_falls_back_to_auto() {
        let _guard = ENV_LOCK.lock().unwrap();
        let config = tempfile::TempDir::new().unwrap();
        let _env = isolated_env(&config);
        let _transport = EnvGuard::set("CCP_CODEX_TRANSPORT", "invalid");
        assert_eq!(codex_transport(), CodexTransport::Auto);
    }

    #[test]
    fn codex_transport_empty_env_falls_back_to_auto() {
        let _guard = ENV_LOCK.lock().unwrap();
        let config = tempfile::TempDir::new().unwrap();
        let _env = isolated_env(&config);
        let _transport = EnvGuard::set("CCP_CODEX_TRANSPORT", "");
        assert_eq!(codex_transport(), CodexTransport::Auto);
    }

    #[test]
    fn codex_transport_file_and_env_precedence() {
        let _guard = ENV_LOCK.lock().unwrap();
        let config = tempfile::TempDir::new().unwrap();
        let _env = isolated_env(&config);
        for (file_value, expected) in [
            ("http", CodexTransport::Http),
            ("websocket", CodexTransport::WebSocket),
            ("auto", CodexTransport::Auto),
        ] {
            std::fs::write(
                config.path().join("config.json"),
                serde_json::json!({"codex": {"transport": file_value}}).to_string(),
            )
            .unwrap();
            assert_eq!(codex_transport(), expected);
            for env_value in ["", "invalid"] {
                let _transport = EnvGuard::set("CCP_CODEX_TRANSPORT", env_value);
                assert_eq!(codex_transport(), expected);
            }
            for (env_value, expected) in [
                ("http", CodexTransport::Http),
                ("websocket", CodexTransport::WebSocket),
                ("auto", CodexTransport::Auto),
            ] {
                let _transport = EnvGuard::set("CCP_CODEX_TRANSPORT", env_value);
                assert_eq!(codex_transport(), expected);
            }
        }
    }

    #[test]
    fn codex_transport_invalid_or_empty_file_falls_back_to_auto() {
        let _guard = ENV_LOCK.lock().unwrap();
        let config = tempfile::TempDir::new().unwrap();
        let _env = isolated_env(&config);
        for value in ["", "invalid"] {
            std::fs::write(
                config.path().join("config.json"),
                serde_json::json!({"codex": {"transport": value}}).to_string(),
            )
            .unwrap();
            assert_eq!(codex_transport(), CodexTransport::Auto);
        }
    }

    #[test]
    fn codex_header_timeout_defaults_overrides_and_floors() {
        let _guard = ENV_LOCK.lock().unwrap();
        let config = tempfile::TempDir::new().unwrap();
        let _env = isolated_env(&config);

        assert_eq!(codex_header_timeout_ms(), CODEX_DEFAULT_HEADER_TIMEOUT_MS);
        std::fs::write(
            config.path().join("config.json"),
            r#"{"codex":{"headerTimeoutMs":600000}}"#,
        )
        .unwrap();
        assert_eq!(codex_header_timeout_ms(), 600_000);
        {
            let _timeout_env = EnvGuard::set("CCP_CODEX_HEADER_TIMEOUT_MS", "120000");
            assert_eq!(codex_header_timeout_ms(), 120_000);
        }
        // Below the floor is ignored, not clamped: a value that small is a typo,
        // and clamping it would hide the typo behind a working default.
        std::fs::write(
            config.path().join("config.json"),
            r#"{"codex":{"headerTimeoutMs":5}}"#,
        )
        .unwrap();
        assert_eq!(codex_header_timeout_ms(), CODEX_DEFAULT_HEADER_TIMEOUT_MS);
        let _timeout_env = EnvGuard::set("CCP_CODEX_HEADER_TIMEOUT_MS", "0");
        assert_eq!(codex_header_timeout_ms(), CODEX_DEFAULT_HEADER_TIMEOUT_MS);
    }

    #[test]
    fn parse_codex_transport_variants() {
        assert_eq!(parse_codex_transport("http"), Some(CodexTransport::Http));
        assert_eq!(
            parse_codex_transport("websocket"),
            Some(CodexTransport::WebSocket)
        );
        assert_eq!(parse_codex_transport("auto"), Some(CodexTransport::Auto));
        assert_eq!(parse_codex_transport(""), None);
        assert_eq!(parse_codex_transport("HTTP"), None);
        assert_eq!(parse_codex_transport("ws"), None);
    }

    #[test]
    fn codex_transport_as_str() {
        assert_eq!(CodexTransport::Http.as_str(), "http");
        assert_eq!(CodexTransport::WebSocket.as_str(), "websocket");
        assert_eq!(CodexTransport::Auto.as_str(), "auto");
    }

    #[test]
    fn log_env_presence_enables_legacy_verbose_and_stderr() {
        let config = tempfile::TempDir::new().unwrap();
        let mut env = config_env(&config);
        env.insert("CCP_LOG_VERBOSE".to_string(), "0".to_string());
        env.insert("CCP_LOG_STDERR".to_string(), String::new());

        let loaded = load_config_for_env(&env);
        assert!(loaded.log_verbose);
        assert!(loaded.log_stderr);
    }

    #[test]
    fn log_config_values_apply_without_env() {
        let config = tempfile::TempDir::new().unwrap();
        std::fs::write(
            config.path().join("config.json"),
            r#"{"log":{"verbose":true,"stderr":true}}"#,
        )
        .unwrap();
        let env = config_env(&config);

        let loaded = load_config_for_env(&env);
        assert!(loaded.log_verbose);
        assert!(loaded.log_stderr);
    }

    #[test]
    fn codex_responses_api_defaults_to_disabled() {
        let _guard = ENV_LOCK.lock().unwrap();
        let config = tempfile::TempDir::new().unwrap();
        let _env = isolated_env(&config);

        assert!(!codex_responses_api());
    }

    #[test]
    fn codex_responses_api_reads_config_and_env_takes_precedence() {
        let _guard = ENV_LOCK.lock().unwrap();
        let config = tempfile::TempDir::new().unwrap();
        std::fs::write(
            config.path().join("config.json"),
            r#"{"codex":{"responsesApi":true}}"#,
        )
        .unwrap();
        let _env = isolated_env(&config);

        assert!(codex_responses_api());
        let _responses_env = EnvGuard::set("CCP_CODEX_RESPONSES_API", "false");
        assert!(!codex_responses_api());
    }

    #[test]
    fn codex_full_lane_defaults_off_reads_config_and_env_takes_precedence() {
        let _guard = ENV_LOCK.lock().unwrap();
        let config = tempfile::TempDir::new().unwrap();
        let _env = isolated_env(&config);
        assert!(!codex_full_lane());

        std::fs::write(
            config.path().join("config.json"),
            r#"{"codex":{"fullLane":true}}"#,
        )
        .unwrap();
        assert!(codex_full_lane());
        let _full_lane_env = EnvGuard::set("CCP_CODEX_FULL_LANE", "false");
        assert!(!codex_full_lane());
    }

    #[test]
    fn codex_full_lane_accepts_boolean_env_values() {
        let _guard = ENV_LOCK.lock().unwrap();
        let config = tempfile::TempDir::new().unwrap();
        let _env = isolated_env(&config);
        for value in ["1", "true", "TRUE", "yes"] {
            let _flag = EnvGuard::set("CCP_CODEX_FULL_LANE", value);
            assert!(codex_full_lane(), "{value}");
        }
        for value in ["0", "false", "no", "invalid", ""] {
            let _flag = EnvGuard::set("CCP_CODEX_FULL_LANE", value);
            assert!(!codex_full_lane(), "{value}");
        }
    }

    #[test]
    fn codex_responses_api_accepts_enabled_env_values() {
        let _guard = ENV_LOCK.lock().unwrap();
        let config = tempfile::TempDir::new().unwrap();
        let _env = isolated_env(&config);

        for value in ["1", "true", "TRUE", "yes"] {
            let _responses_env = EnvGuard::set("CCP_CODEX_RESPONSES_API", value);
            assert!(codex_responses_api(), "{value}");
        }
    }

    #[test]
    fn codex_images_api_defaults_to_disabled_and_env_overrides_config() {
        let _guard = ENV_LOCK.lock().unwrap();
        let config = tempfile::TempDir::new().unwrap();
        std::fs::write(
            config.path().join("config.json"),
            r#"{"codex":{"imagesApi":true,"imagesBaseUrl":"https://chatgpt.com/backend-api/codex-custom"}}"#,
        )
        .unwrap();
        let _env = isolated_env(&config);

        assert!(codex_images_api());
        assert_eq!(
            codex_images_base_url(),
            "https://chatgpt.com/backend-api/codex-custom"
        );
        let _enabled_env = EnvGuard::set("CCP_CODEX_IMAGES_API", "false");
        let _base_env = EnvGuard::set(
            "CCP_CODEX_IMAGES_BASE_URL",
            "https://chatgpt.com/backend-api/codex",
        );
        assert!(!codex_images_api());
        assert_eq!(
            codex_images_base_url(),
            "https://chatgpt.com/backend-api/codex"
        );
    }

    #[test]
    fn codex_transcriptions_api_defaults_to_disabled_and_env_overrides_config() {
        let _guard = ENV_LOCK.lock().unwrap();
        let config = tempfile::TempDir::new().unwrap();
        std::fs::write(
            config.path().join("config.json"),
            r#"{"codex":{"transcriptionsApi":true}}"#,
        )
        .unwrap();
        let _env = isolated_env(&config);

        assert!(codex_transcriptions_api());
        let _enabled_env = EnvGuard::set("CCP_CODEX_TRANSCRIPTIONS_API", "false");
        assert!(!codex_transcriptions_api());
    }

    #[test]
    fn codex_reasoning_summary_reads_config() {
        let _guard = ENV_LOCK.lock().unwrap();
        let config = tempfile::TempDir::new().unwrap();
        std::fs::write(
            config.path().join("config.json"),
            r#"{"codex":{"reasoningSummary":"off"}}"#,
        )
        .unwrap();
        let _env = isolated_env(&config);

        assert_eq!(codex_reasoning_summary().as_deref(), Some("off"));
    }

    #[test]
    fn codex_reasoning_summary_env_overrides_config_and_empty_falls_through() {
        let _guard = ENV_LOCK.lock().unwrap();
        let config = tempfile::TempDir::new().unwrap();
        std::fs::write(
            config.path().join("config.json"),
            r#"{"codex":{"reasoningSummary":"off"}}"#,
        )
        .unwrap();
        let _env = isolated_env(&config);
        {
            let _summary_env = EnvGuard::set("CCP_CODEX_REASONING_SUMMARY", "auto");
            assert_eq!(codex_reasoning_summary().as_deref(), Some("auto"));
        }
        {
            let _summary_env = EnvGuard::set("CCP_CODEX_REASONING_SUMMARY", "");
            assert_eq!(codex_reasoning_summary().as_deref(), Some("off"));
        }
    }

    #[test]
    fn auto_review_model_reads_top_level_config_and_env_takes_precedence() {
        let _guard = ENV_LOCK.lock().unwrap();
        let config = tempfile::TempDir::new().unwrap();
        std::fs::write(
            config.path().join("config.json"),
            r#"{"autoReviewModel":"grok-4.5"}"#,
        )
        .unwrap();
        let _env = isolated_env(&config);

        assert_eq!(auto_review_model().as_deref(), Some("grok-4.5"));
        {
            let _model_env = EnvGuard::set("CCP_AUTO_REVIEW_MODEL", "gpt-5.6-terra");
            assert_eq!(auto_review_model().as_deref(), Some("gpt-5.6-terra"));
        }
        {
            let _model_env = EnvGuard::set("CCP_AUTO_REVIEW_MODEL", "");
            assert_eq!(auto_review_model().as_deref(), Some("grok-4.5"));
        }
    }

    #[test]
    fn auto_review_effort_reads_top_level_config_and_env_takes_precedence() {
        let _guard = ENV_LOCK.lock().unwrap();
        let config = tempfile::TempDir::new().unwrap();
        let _env = isolated_env(&config);
        let path = config.path().join("config.json");
        assert_eq!(auto_review_effort(), None);

        std::fs::write(&path, r#"{"autoReviewEffort":"medium"}"#).unwrap();
        assert_eq!(auto_review_effort().as_deref(), Some("medium"));
        for (raw, expected) in [("high", "high"), ("", "medium"), ("off", "medium")] {
            let _effort_env = EnvGuard::set("CCP_AUTO_REVIEW_EFFORT", raw);
            assert_eq!(auto_review_effort().as_deref(), Some(expected));
        }

        std::fs::write(
            &path,
            r#"{"autoReviewEffort":42,"autoReviewModel":"grok-4.5"}"#,
        )
        .unwrap();
        assert_eq!(auto_review_effort(), None);
        assert_eq!(auto_review_model().as_deref(), Some("grok-4.5"));
    }

    #[test]
    fn codex_server_compaction_defaults_and_overrides() {
        let _guard = ENV_LOCK.lock().unwrap();
        let config = tempfile::TempDir::new().unwrap();
        let _env = isolated_env(&config);

        assert!(!codex_server_compaction());
        {
            let _enabled_env = EnvGuard::set("CCP_CODEX_SERVER_COMPACTION", "on");
            assert!(codex_server_compaction());
        }
        std::fs::write(
            config.path().join("config.json"),
            r#"{"codex":{"serverCompaction":true}}"#,
        )
        .unwrap();
        assert!(codex_server_compaction());
        let _disabled_env = EnvGuard::set("CCP_CODEX_SERVER_COMPACTION", "false");
        assert!(!codex_server_compaction());
    }

    #[test]
    fn codex_request_compression_defaults_and_overrides() {
        let _guard = ENV_LOCK.lock().unwrap();
        let config = tempfile::TempDir::new().unwrap();
        let _env = isolated_env(&config);

        assert!(!codex_request_compression());
        {
            let _enabled_env = EnvGuard::set("CCP_CODEX_REQUEST_COMPRESSION", "on");
            assert!(codex_request_compression());
        }
        std::fs::write(
            config.path().join("config.json"),
            r#"{"codex":{"requestCompression":true}}"#,
        )
        .unwrap();
        assert!(codex_request_compression());
        assert_eq!(codex_transport(), CodexTransport::Http);
        {
            let _transport_env = EnvGuard::set("CCP_CODEX_TRANSPORT", "auto");
            assert_eq!(codex_transport(), CodexTransport::Auto);
        }
        let _disabled_env = EnvGuard::set("CCP_CODEX_REQUEST_COMPRESSION", "false");
        assert!(!codex_request_compression());
        assert_eq!(codex_transport(), CodexTransport::Auto);
    }
}
