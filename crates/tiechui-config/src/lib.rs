//! Typed configuration with explicit project trust and environment-only credentials.

mod load;
mod range;
pub use range::*;
mod mcp;
mod paths;
mod permissions;
pub mod private;
mod save;
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod test_support;
mod trust;

use std::collections::BTreeMap;
use std::env::VarError;
use std::fmt;
use std::path::{Path, PathBuf};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

pub use load::{
    ProjectPostCreate, UserConfigReport, diagnose_user_config, inspect_user_config, load,
    load_providers, load_user_from_str, load_with_mandatory_modules, project_post_create_script,
    providers_schema, schema,
};
pub use mcp::McpServerConfig;
pub use paths::ConfigPaths;
pub use permissions::{PermissionAction, PermissionMode, PermissionRule, PermissionsConfig};
pub use save::{
    add_provider, remove_mcp_server, remove_model, remove_preference, remove_preference_checked,
    remove_provider, save_mcp_server, save_model, save_preference, save_preference_checked,
    save_provider, save_status_line,
};
pub use trust::{TrustEntry, TrustStore};

/// `HOME`, falling back to `USERPROFILE` where Windows leaves `HOME` unset.
pub fn user_home() -> Option<std::path::PathBuf> {
    std::env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .or_else(|| std::env::var_os("USERPROFILE").filter(|value| !value.is_empty()))
        .map(std::path::PathBuf::from)
}

const BUILTIN_SECRET_ENV_VARS: &[&str] = &[
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "AZURE_OPENAI_API_KEY",
    "CODEX_EXEC_SERVER_NOISE_AUTH_TOKEN",
    "CODEX_GUARDIAN_DECISIONS_API_KEY",
    "COHERE_API_KEY",
    "DASHSCOPE_API_KEY",
    "DEEPSEEK_API_KEY",
    "FIREWORKS_API_KEY",
    "GEMINI_API_KEY",
    "GOOGLE_API_KEY",
    "GROQ_API_KEY",
    "MISTRAL_API_KEY",
    "MOONSHOT_API_KEY",
    "NODE_REPL_AUTH_TOKEN",
    "OPENAI_API_KEY",
    "OPENAI_FEDERATION_RULE_ID",
    "OPENAI_IDENTITY_TOKEN_FILE",
    "OPENAI_WORKLOAD_IDENTITY_CONTEXT",
    "OPENROUTER_API_KEY",
    "TOGETHER_API_KEY",
    "XAI_API_KEY",
    "ZHIPU_API_KEY",
];

fn custom_secret_env_vars() -> &'static std::sync::RwLock<std::collections::BTreeSet<String>> {
    static VARS: std::sync::OnceLock<std::sync::RwLock<std::collections::BTreeSet<String>>> =
        std::sync::OnceLock::new();
    VARS.get_or_init(|| std::sync::RwLock::new(std::collections::BTreeSet::new()))
}

pub fn register_secret_env_var(name: &str) {
    if !name.is_empty() {
        custom_secret_env_vars()
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(name.to_owned());
    }
}

pub fn scrubbed_secret_env_vars() -> Vec<String> {
    let mut names: std::collections::BTreeSet<String> = BUILTIN_SECRET_ENV_VARS
        .iter()
        .map(|name| (*name).to_owned())
        .collect();
    names.extend(
        custom_secret_env_vars()
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .cloned(),
    );
    names.into_iter().collect()
}

/// Built-in defaults leave model selection and providers unset. Providers come from
/// `providers.toml` beside the user config, never from a project or the command line.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// Default model reference in `<provider>/<id>` form; the id may contain slashes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// User configuration only: model for auxiliary tasks in `<provider>/<id>` form.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lightweight_model: Option<String>,
    /// Default thinking level, clamped to the levels each model accepts.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking: Option<ThinkingLevel>,
    pub providers: BTreeMap<String, ProviderConfig>,
    /// Overrides each registered module's default activation.
    pub modules: BTreeMap<String, bool>,
    pub retry: RetryConfig,
    pub compaction: CompactionConfig,
    pub permissions: PermissionsConfig,
    pub mcp_servers: BTreeMap<String, McpServerConfig>,
    pub tui: TuiConfig,
    /// User configuration only.
    pub network: NetworkConfig,
    pub ask: AskConfig,
    pub claude: ClaudeConfig,
    pub session: SessionBudgetConfig,
    /// User configuration only.
    pub sessions: SessionsConfig,
    /// User configuration only.
    pub retention: RetentionConfig,
    /// User configuration only.
    pub skills: SkillsConfig,
    /// User configuration only.
    pub terminal: TerminalConfig,
    pub worktrees: WorktreesConfig,
    /// User configuration only.
    pub bots: BotsConfig,
    #[serde(skip)]
    #[schemars(skip)]
    pub mcp_origins: BTreeMap<String, PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct CompactionConfig {
    #[schemars(range(min = 1, max = 9007199254740991u64))]
    pub context_window_cap: u64,
    #[schemars(range(min = 1, max = 9007199254740991u64))]
    pub fallback_context_window: u64,
    #[schemars(range(max = 9007199254740991u64))]
    pub preserve_recent_messages: usize,
    #[schemars(range(max = 9007199254740991u64))]
    pub preserve_recent_tokens: u64,
    pub protected_tools: Vec<String>,
    pub nudge: RangeNudge,
    pub tiers: RangeTiers,
    pub compress: RangeCompress,
    pub search: RangeSearch,
    pub output: RangeOutput,
    /// Ignored since read_history replaced decompress; kept so older configurations still load.
    pub decompress: RangeDecompress,

    /// Automatically compact at the context threshold and recover overflow (default: true).
    pub enabled: bool,
    /// Space reserved below the model window (default: 16384; zero is allowed).
    #[schemars(range(max = 9007199254740991u64))]
    pub reserve_tokens: u64,
    /// Recent history to retain at a safe message boundary (default: 20000).
    #[schemars(range(max = 9007199254740991u64))]
    pub keep_recent_tokens: u64,
    /// Optional context-window ratio in (0, 1] for early native compaction when prompt cache is cold; unset disables early cold-cache compaction.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(schema_with = "range::optional_ratio_schema")]
    pub cold_threshold_ratio: Option<f64>,
    /// Per-model token overrides keyed by `<provider>/<model>`; unspecified fields inherit.
    pub model_overrides: BTreeMap<String, CompactionTokenOverride>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct CompactionTokenOverride {
    #[schemars(range(max = 9007199254740991u64))]
    pub reserve_tokens: Option<u64>,
    #[schemars(range(max = 9007199254740991u64))]
    pub keep_recent_tokens: Option<u64>,
}

impl CompactionConfig {
    pub fn for_model(&self, key: &str) -> Self {
        let mut resolved = self.clone();
        if let Some(overrides) = self.model_overrides.get(key) {
            resolved.reserve_tokens = overrides.reserve_tokens.unwrap_or(self.reserve_tokens);
            resolved.keep_recent_tokens = overrides
                .keep_recent_tokens
                .unwrap_or(self.keep_recent_tokens);
        }
        resolved
    }
}

impl Default for CompactionConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            reserve_tokens: 16384,
            keep_recent_tokens: 20000,
            cold_threshold_ratio: None,
            model_overrides: BTreeMap::new(),
            context_window_cap: 300000,
            fallback_context_window: 32768,
            preserve_recent_messages: 5,
            preserve_recent_tokens: 5000,
            protected_tools: vec![],
            nudge: RangeNudge::default(),
            tiers: RangeTiers::default(),
            compress: RangeCompress::default(),
            search: RangeSearch::default(),
            output: RangeOutput::default(),
            decompress: RangeDecompress::default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct RetryConfig {
    /// Enable automatic transient-error retries (default: true).
    pub enabled: bool,
    /// Retries after the initial request, independently for each tool step.
    pub max_retries: u32,
    /// Initial exponential backoff in milliseconds (default: 2000, must be positive).
    pub base_delay_ms: u64,
    /// Caps backoff; a longer server-requested delay fails immediately.
    pub max_delay_ms: u64,
}

impl Default for RetryConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_retries: 3,
            base_delay_ms: 2000,
            max_delay_ms: 60000,
        }
    }
}

/// HTTP settings for provider and MCP requests.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct NetworkConfig {
    /// Proxy URL for every request; unset leaves the `*_PROXY` environment variables in effect.
    pub proxy: Option<String>,
    /// Comma-separated hosts, domains and IP ranges reached without `proxy`.
    pub no_proxy: Option<String>,
    /// PEM file of root certificates trusted besides the system's.
    pub ca_cert: Option<PathBuf>,
}

impl fmt::Debug for NetworkConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let proxy = self.proxy.as_deref().map(redact_proxy_url);
        f.debug_struct("NetworkConfig")
            .field("proxy", &proxy)
            .field("no_proxy", &self.no_proxy)
            .field("ca_cert", &self.ca_cert)
            .finish()
    }
}

const INVALID_PROXY_URL: &str = "network.proxy: invalid proxy URL";

pub fn normalize_proxy_url(raw: &str) -> Result<Option<String>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let (candidate, bare) = split_proxy_scheme(trimmed)?;
    let (raw_host, raw_port) = extract_host_and_port(&candidate)?;
    validate_host_and_port(raw_host, raw_port, bare)?;
    validate_parsed_proxy_url(&candidate).map(Some)
}

fn is_scheme_token(scheme: &str) -> bool {
    !scheme.is_empty()
        && scheme
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
}

fn split_proxy_scheme(trimmed: &str) -> Result<(String, bool), String> {
    let Some((scheme, _)) = trimmed.split_once("://") else {
        if trimmed.contains(char::is_whitespace) {
            return Err(INVALID_PROXY_URL.to_owned());
        }
        return Ok((format!("http://{trimmed}"), true));
    };
    let lower = scheme.to_ascii_lowercase();
    if ["http", "https", "socks5"].contains(&lower.as_str()) {
        return Ok((trimmed.to_owned(), false));
    }
    if is_scheme_token(scheme) {
        return Err(format!("network.proxy: {lower} proxies are not supported"));
    }
    Err(INVALID_PROXY_URL.to_owned())
}

fn extract_host_and_port(candidate: &str) -> Result<(&str, Option<&str>), String> {
    let (_, rest) = candidate
        .split_once("://")
        .ok_or_else(|| INVALID_PROXY_URL.to_owned())?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host_port = authority.rsplit_once('@').map_or(authority, |(_, hp)| hp);
    if let Some(after_bracket) = host_port.strip_prefix('[') {
        return split_bracketed_host_port(host_port, after_bracket);
    }
    Ok(match host_port.rsplit_once(':') {
        Some((host, port)) => (host, Some(port)),
        None => (host_port, None),
    })
}

fn split_bracketed_host_port<'a>(
    host_port: &'a str,
    after_bracket: &'a str,
) -> Result<(&'a str, Option<&'a str>), String> {
    let (ipv6, tail) = after_bracket
        .split_once(']')
        .ok_or_else(|| INVALID_PROXY_URL.to_owned())?;
    if ipv6.is_empty() {
        return Err(INVALID_PROXY_URL.to_owned());
    }
    let port = match tail.strip_prefix(':') {
        Some(p) => Some(p),
        None if tail.is_empty() => None,
        None => return Err(INVALID_PROXY_URL.to_owned()),
    };
    Ok((&host_port[..=ipv6.len() + 1], port))
}

fn validate_host_and_port(
    raw_host: &str,
    raw_port: Option<&str>,
    bare: bool,
) -> Result<(), String> {
    if raw_host.is_empty() {
        return Err(INVALID_PROXY_URL.to_owned());
    }
    let Some(port_str) = raw_port else {
        return if bare {
            Err(INVALID_PROXY_URL.to_owned())
        } else {
            Ok(())
        };
    };
    let valid_digits = !port_str.is_empty() && port_str.bytes().all(|b| b.is_ascii_digit());
    let port = valid_digits
        .then(|| port_str.parse::<u16>().ok())
        .flatten()
        .filter(|&port| port > 0);
    port.map(|_| ()).ok_or_else(|| INVALID_PROXY_URL.to_owned())
}

fn is_acceptable_proxy_url(parsed: &url::Url) -> bool {
    let has_host = parsed.host_str().is_some_and(|host| !host.is_empty());
    let empty_path = parsed.path().is_empty() || parsed.path() == "/";
    has_host
        && empty_path
        && parsed.port() != Some(0)
        && parsed.query().is_none()
        && parsed.fragment().is_none()
}

fn validate_parsed_proxy_url(candidate: &str) -> Result<String, String> {
    let invalid = || INVALID_PROXY_URL.to_owned();
    let parsed = url::Url::parse(candidate).map_err(|_| invalid())?;
    if !is_acceptable_proxy_url(&parsed) {
        return Err(invalid());
    }
    reqwest::Proxy::all(parsed.as_str()).map_err(|_| invalid())?;
    let mut normalized = parsed.to_string();
    if parsed.path() == "/" && normalized.ends_with('/') {
        normalized.pop();
    }
    Ok(normalized)
}

pub fn proxy_has_credentials(url: &str) -> bool {
    let candidate = if url.contains("://") {
        url.to_owned()
    } else {
        format!("http://{url}")
    };
    url::Url::parse(&candidate)
        .map(|parsed| !parsed.username().is_empty() || parsed.password().is_some())
        .unwrap_or(false)
}

fn redact_authority(authority: &str, out: &mut String) {
    if let Some((userinfo, host_port)) = authority.rsplit_once('@')
        && let Some((user, _)) = userinfo.split_once(':')
    {
        out.push_str(user);
        out.push_str(":<redacted>@");
        out.push_str(host_port);
    } else {
        out.push_str(authority);
    }
}

fn redact_proxy_url(raw: &str) -> String {
    let (prefix, body) = match raw.find("://") {
        Some(pos) => (&raw[..pos + 3], &raw[pos + 3..]),
        None => ("", raw),
    };
    let authority_end = body.find(['/', '?', '#']).unwrap_or(body.len());
    let mut out = String::with_capacity(raw.len());
    out.push_str(prefix);
    redact_authority(&body[..authority_end], &mut out);
    out.push_str(&body[authority_end..]);
    out
}

pub fn redact_proxy_secrets(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(pos) = rest.find("://") {
        let head_end = pos + 3;
        out.push_str(&rest[..head_end]);
        let after = &rest[head_end..];
        let mut authority_end = after
            .find(['/', '?', '#', ' ', '\t', '\r', '\n', '"', '>'])
            .unwrap_or(after.len());
        if after[..authority_end].ends_with(':') && after[authority_end..].starts_with("//") {
            authority_end -= 1;
        }
        redact_authority(&after[..authority_end], &mut out);
        rest = &after[authority_end..];
    }
    out.push_str(rest);
    out
}

fn decode_percent_utf8(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (
                (bytes[i + 1] as char).to_digit(16),
                (bytes[i + 2] as char).to_digit(16),
            )
        {
            out.push(((hi << 4) | lo) as u8);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn expand_tilde(path: &Path) -> PathBuf {
    let Some(raw) = path.to_str() else {
        return path.to_path_buf();
    };
    if raw == "~" {
        return user_home().unwrap_or_else(|| path.to_path_buf());
    }
    if let Some(rest) = raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\"))
        && let Some(home) = user_home()
    {
        let rest = rest.trim_start_matches(['/', '\\']);
        return if rest.is_empty() {
            home
        } else {
            home.join(rest)
        };
    }
    path.to_path_buf()
}

fn normalize_no_proxy(raw: &str) -> String {
    raw.split(|c: char| c.is_whitespace() || matches!(c, ',' | ';'))
        .filter(|token| !token.is_empty())
        .map(|token| match token.strip_prefix("*.") {
            Some(rest) if !rest.is_empty() && !rest.starts_with(':') => &token[1..],
            _ => token,
        })
        .collect::<Vec<_>>()
        .join(",")
}

impl NetworkConfig {
    pub fn normalize(&mut self) -> Result<(), String> {
        if let Some(raw) = &self.proxy {
            self.proxy = normalize_proxy_url(raw)?;
        }
        Ok(())
    }

    pub fn redact(&self, message: impl Into<String>) -> String {
        let mut out = redact_proxy_secrets(&message.into());
        if let Some(raw) = &self.proxy {
            let candidate = if raw.contains("://") {
                raw.clone()
            } else {
                format!("http://{raw}")
            };
            if let Ok(parsed) = url::Url::parse(&candidate)
                && let Some(password) = parsed.password()
                && !password.is_empty()
            {
                out = out.replace(password, "<redacted>");
                let decoded = decode_percent_utf8(password);
                if !decoded.is_empty() && decoded != password {
                    out = out.replace(&decoded, "<redacted>");
                }
            }
        }
        out
    }

    pub fn subprocess_env(&self) -> BTreeMap<String, String> {
        let mut env = BTreeMap::new();
        if let Some(proxy) = self
            .proxy
            .as_deref()
            .and_then(|raw| normalize_proxy_url(raw).ok().flatten())
        {
            let no_proxy = self
                .no_proxy
                .as_deref()
                .map(normalize_no_proxy)
                .unwrap_or_default();
            for key in [
                "HTTP_PROXY",
                "HTTPS_PROXY",
                "ALL_PROXY",
                "http_proxy",
                "https_proxy",
                "all_proxy",
            ] {
                env.insert(key.into(), proxy.clone());
            }
            for key in ["NO_PROXY", "no_proxy"] {
                env.insert(key.into(), no_proxy.clone());
            }
        }
        if let Some(ca_cert) = &self.ca_cert
            && !ca_cert.as_os_str().is_empty()
        {
            let path = expand_tilde(ca_cert).display().to_string();
            for key in [
                "SSL_CERT_FILE",
                "NODE_EXTRA_CA_CERTS",
                "CURL_CA_BUNDLE",
                "REQUESTS_CA_BUNDLE",
                "GIT_SSL_CAINFO",
            ] {
                env.insert(key.into(), path.clone());
            }
        }
        env
    }

    /// `builder` with the proxy and the extra root certificates, read now.
    pub fn apply(
        &self,
        mut builder: reqwest::ClientBuilder,
    ) -> Result<reqwest::ClientBuilder, String> {
        if let Some(proxy) = self.proxy()? {
            builder = builder.no_proxy().proxy(proxy);
        }
        if let Some(path) = &self.ca_cert {
            let path = expand_tilde(path);
            let error = |e: &dyn fmt::Display| format!("network.ca_cert {}: {e}", path.display());
            let pem = std::fs::read(&path).map_err(|e| error(&e))?;
            let certs = reqwest::Certificate::from_pem_bundle(&pem).map_err(|e| error(&e))?;
            if certs.is_empty() {
                return Err(error(&"no certificates"));
            }
            builder = certs
                .into_iter()
                .fold(builder, reqwest::ClientBuilder::add_root_certificate);
        }
        Ok(builder)
    }

    pub(crate) fn proxy(&self) -> Result<Option<reqwest::Proxy>, String> {
        let Some(raw) = self.proxy.as_deref() else {
            return Ok(None);
        };
        let Some(url) = normalize_proxy_url(raw)? else {
            return Ok(None);
        };
        let no_proxy = self
            .no_proxy
            .as_deref()
            .map(normalize_no_proxy)
            .filter(|normalized| !normalized.is_empty())
            .and_then(|normalized| reqwest::NoProxy::from_string(&normalized));
        match reqwest::Proxy::all(&url) {
            Ok(proxy) => Ok(Some(proxy.no_proxy(no_proxy))),
            Err(e) => {
                let mut cause: &dyn std::error::Error = &e;
                while let Some(source) = cause.source() {
                    cause = source;
                }
                Err(self.redact(format!("network.proxy: {cause}")))
            }
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct AskConfig {
    /// Seconds to wait for answers before the agent continues on its own judgment; unset waits.
    #[schemars(range(min = 1, max = 9007199254740991u64))]
    pub auto_continue_after_sec: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct ClaudeConfig {
    /// User configuration only. Allow Claude Code to compact long idle sessions before expiry.
    pub idle_compaction: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct SessionBudgetConfig {
    /// Maximum tool-execution steps per turn before stopping gracefully; unset is unlimited.
    #[schemars(range(min = 1, max = 9007199254740991u64))]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_tool_steps: Option<u64>,
    /// Maximum wall-clock seconds per turn before stopping gracefully; unset is unlimited.
    #[schemars(range(min = 1, max = 9007199254740991u64))]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_turn_duration_sec: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct SessionsConfig {
    /// Days without activity after which `chui app-server` archives a session; unset keeps them.
    #[schemars(range(min = 1, max = 9007199254740991u64))]
    pub archive_after_days: Option<u64>,
}

pub const DEFAULT_SUBAGENT_OUTPUT_MAX_DAYS: u32 = 30;
pub const DEFAULT_SUBAGENT_OUTPUT_MAX_MB: u32 = 256;
pub const MAX_RETENTION_DAYS: u32 = 3650;
pub const MAX_RETENTION_MB: u32 = 102_400;

/// User configuration only: automatic retention cleanup for local archive directories.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct RetentionConfig {
    /// Enable automatic local archive retention sweeps in `chui app-server` (default: true).
    pub enabled: bool,
    /// Days after which unreferenced subagent output archives are removed (`0` disables age-based expiry; default: 30).
    #[schemars(range(min = 0, max = 3650))]
    pub subagent_output_max_days: u32,
    /// Maximum total MiB kept for subagent output archives (`0` disables size-based eviction; default: 256).
    #[schemars(range(min = 0, max = 102400))]
    pub subagent_output_max_mb: u32,
}

impl Default for RetentionConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            subagent_output_max_days: DEFAULT_SUBAGENT_OUTPUT_MAX_DAYS,
            subagent_output_max_mb: DEFAULT_SUBAGENT_OUTPUT_MAX_MB,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct SkillsConfig {
    /// Names of discovered skills that sessions leave out.
    pub disabled: Vec<String>,
    /// Omit skill descriptions from the system prompt catalog to save tokens while keeping names and file locations.
    pub omit_descriptions: bool,
}

/// User configuration only.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct TerminalConfig {
    /// Shell id or executable path for built-in terminals; unset auto-detects.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shell: Option<String>,
}

pub fn normalize_terminal_shell(raw: Option<&str>) -> Option<String> {
    let trimmed = raw?.trim();
    (!trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("auto")).then(|| trimmed.to_owned())
}

pub const MAX_WORKTREE_IDLE_DAYS: u32 = 3650;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct WorktreesConfig {
    /// Project configuration: shell command run once inside a newly created session worktree when the project is trusted.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub post_create_script: Option<String>,
    /// User configuration only: days of inactivity after which `chui app-server` removes clean idle session worktrees (`0` cleans immediately when idle); unset disables idle cleanup.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 0, max = 3650))]
    pub auto_clean_idle_days: Option<u32>,
    /// User configuration only: remove clean session worktrees whose sessions have all been deleted during `chui app-server` cleanup sweeps.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub auto_clean_on_session_delete: bool,
}

pub const DEFAULT_BOT_MEMORY_IDLE_SECS: u64 = 1800;
pub const DEFAULT_BOT_MEMORY_COOLDOWN_SECS: u64 = 1800;
pub const MIN_BOT_MEMORY_SECS: u64 = 1;
pub const MAX_BOT_MEMORY_SECS: u64 = 86_400;

/// User configuration only: idle and cooldown timings for automatic Bot memory consolidation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct BotMemoryConfig {
    /// Seconds a Bot's sessions must remain idle before automatic memory consolidation runs (1..=86400; default: 1800).
    #[schemars(range(min = 1, max = 86400))]
    pub idle_secs: u64,
    /// Minimum seconds between consecutive automatic memory consolidations for a Bot (1..=86400; default: 1800).
    #[schemars(range(min = 1, max = 86400))]
    pub cooldown_secs: u64,
}

impl Default for BotMemoryConfig {
    fn default() -> Self {
        Self {
            idle_secs: DEFAULT_BOT_MEMORY_IDLE_SECS,
            cooldown_secs: DEFAULT_BOT_MEMORY_COOLDOWN_SECS,
        }
    }
}

/// User configuration only: host-wide Bot controls.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct BotsConfig {
    /// Enable Bot runtime operations on this execution host (default: true).
    pub enabled: bool,
    /// Automatic Bot memory consolidation timings.
    #[serde(default)]
    pub memory: BotMemoryConfig,
}

impl Default for BotsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            memory: BotMemoryConfig::default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct TuiConfig {
    /// Syntax theme name; `automatic` follows the terminal's background.
    pub theme: Option<String>,
    /// Copy non-blank text selections to the terminal on mouse release.
    pub copy_on_select: bool,
    pub status_line: StatusLineConfig,
}

impl Default for TuiConfig {
    fn default() -> Self {
        Self {
            theme: None,
            copy_on_select: true,
            status_line: StatusLineConfig::default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct StatusLineConfig {
    /// Items in display order; an empty list keeps only the shortcut and context hint.
    pub items: Vec<StatusLineItem>,
    /// False shows every item in the dim text color.
    pub use_theme_colors: bool,
    /// Items drawn as Nerd Font v3 glyphs; entries for hidden items are kept.
    pub icons: Vec<StatusLineItem>,
}

impl Default for StatusLineConfig {
    fn default() -> Self {
        Self {
            items: vec![
                StatusLineItem::ModelWithReasoning,
                StatusLineItem::CurrentDir,
                StatusLineItem::GitBranch,
                StatusLineItem::PermissionMode,
                StatusLineItem::ContextRemaining,
                StatusLineItem::ContextWindowSize,
            ],
            use_theme_colors: true,
            icons: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum StatusLineItem {
    Model,
    ModelWithReasoning,
    Reasoning,
    CurrentDir,
    ProjectName,
    Hostname,
    GitBranch,
    BranchChanges,
    RunState,
    PermissionMode,
    ContextRemaining,
    ContextUsed,
    Version,
    ContextWindowSize,
    UsedTokens,
    TotalInputTokens,
    TotalOutputTokens,
    CacheHitRate,
    EstimatedThreadCost,
    ThreadId,
    ThreadTitle,
}

impl StatusLineItem {
    pub const ALL: [Self; 21] = [
        Self::Model,
        Self::ModelWithReasoning,
        Self::Reasoning,
        Self::CurrentDir,
        Self::ProjectName,
        Self::Hostname,
        Self::GitBranch,
        Self::BranchChanges,
        Self::RunState,
        Self::PermissionMode,
        Self::ContextRemaining,
        Self::ContextUsed,
        Self::Version,
        Self::ContextWindowSize,
        Self::UsedTokens,
        Self::TotalInputTokens,
        Self::TotalOutputTokens,
        Self::CacheHitRate,
        Self::EstimatedThreadCost,
        Self::ThreadId,
        Self::ThreadTitle,
    ];

    /// The configuration spelling.
    pub fn id(self) -> &'static str {
        match self {
            Self::Model => "model",
            Self::ModelWithReasoning => "model-with-reasoning",
            Self::Reasoning => "reasoning",
            Self::CurrentDir => "current-dir",
            Self::ProjectName => "project-name",
            Self::Hostname => "hostname",
            Self::GitBranch => "git-branch",
            Self::BranchChanges => "branch-changes",
            Self::RunState => "run-state",
            Self::PermissionMode => "permission-mode",
            Self::ContextRemaining => "context-remaining",
            Self::ContextUsed => "context-used",
            Self::Version => "version",
            Self::ContextWindowSize => "context-window-size",
            Self::UsedTokens => "used-tokens",
            Self::TotalInputTokens => "total-input-tokens",
            Self::TotalOutputTokens => "total-output-tokens",
            Self::CacheHitRate => "cache-hit-rate",
            Self::EstimatedThreadCost => "estimated-thread-cost",
            Self::ThreadId => "thread-id",
            Self::ThreadTitle => "thread-title",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum Wire {
    AnthropicMessages,
    OpenaiCompletions,
    OpenaiResponses,
    GoogleGemini,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ProviderConfig {
    pub wire: Wire,
    /// API root; `/v1` (or `/v1beta` for `google-gemini`) and the wire path are appended unless it
    /// ends with `#`. When absent, endpoint selection belongs to the provider implementation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    /// Inline key; set this or `api_key_env`, not both.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<ApiKey>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_env: Option<String>,
    #[serde(default)]
    pub compat: CompletionsCompat,
    #[serde(default)]
    pub models: Vec<ModelConfig>,
}

/// Keeps inline keys out of `Debug` output and logs.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(transparent)]
pub struct ApiKey(pub String);

impl std::fmt::Debug for ApiKey {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("ApiKey(<redacted>)")
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ModelConfig {
    pub id: String,
    /// Anthropic cache retention: none, short (default), or long (one hour).
    #[serde(default)]
    pub cache_retention: CacheRetention,
    /// USD per million tokens. Omit when prices are unknown; no cost is then reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prices: Option<ModelPrices>,
    /// Server-side alternatives, using model IDs from this Anthropic provider.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fallback_models: Vec<String>,
    pub context_window: u64,
    pub max_output: u64,
    #[serde(default)]
    pub reasoning: bool,
    #[serde(default)]
    pub thinking: Thinking,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(schema_with = "thinking_levels_schema")]
    pub thinking_levels: Option<BTreeMap<ThinkingLevel, ThinkingLevelValue>>,
    /// Each supplied member replaces the provider's value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compat: Option<CompatOverride>,
    #[serde(default)]
    pub images: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CacheRetention {
    None,
    #[default]
    Short,
    Long,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ModelPrices {
    pub input: f64,
    pub output: f64,
    pub cache_read: f64,
    pub cache_write: f64,
}

impl ModelPrices {
    pub fn valid(&self) -> bool {
        [self.input, self.output, self.cache_read, self.cache_write]
            .into_iter()
            .all(|rate| rate.is_finite() && rate >= 0.0)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Thinking {
    #[default]
    Budget,
    Adaptive,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct CompletionsCompat {
    pub supports_store: bool,
    pub supports_developer_role: bool,
    pub supports_strict_mode: bool,
    pub supports_reasoning_effort: bool,
    pub supports_usage_in_streaming: bool,
    pub max_tokens_field: MaxTokensField,
    pub thinking_format: ThinkingFormat,
    pub requires_reasoning_content_on_assistant_messages: bool,
}

impl Default for CompletionsCompat {
    fn default() -> Self {
        Self {
            supports_store: true,
            supports_developer_role: true,
            supports_strict_mode: false,
            supports_reasoning_effort: true,
            supports_usage_in_streaming: true,
            max_tokens_field: MaxTokensField::MaxCompletionTokens,
            thinking_format: ThinkingFormat::Openai,
            requires_reasoning_content_on_assistant_messages: false,
        }
    }
}

impl CompletionsCompat {
    pub fn with(&self, model: Option<&CompatOverride>) -> Self {
        let Some(model) = model else {
            return self.clone();
        };
        Self {
            supports_store: model.supports_store.unwrap_or(self.supports_store),
            supports_developer_role: model
                .supports_developer_role
                .unwrap_or(self.supports_developer_role),
            supports_strict_mode: model
                .supports_strict_mode
                .unwrap_or(self.supports_strict_mode),
            supports_reasoning_effort: model
                .supports_reasoning_effort
                .unwrap_or(self.supports_reasoning_effort),
            supports_usage_in_streaming: model
                .supports_usage_in_streaming
                .unwrap_or(self.supports_usage_in_streaming),
            max_tokens_field: model.max_tokens_field.unwrap_or(self.max_tokens_field),
            thinking_format: model.thinking_format.unwrap_or(self.thinking_format),
            requires_reasoning_content_on_assistant_messages: model
                .requires_reasoning_content_on_assistant_messages
                .unwrap_or(self.requires_reasoning_content_on_assistant_messages),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct CompatOverride {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supports_store: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supports_developer_role: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supports_strict_mode: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supports_reasoning_effort: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supports_usage_in_streaming: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_tokens_field: Option<MaxTokensField>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking_format: Option<ThinkingFormat>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub requires_reasoning_content_on_assistant_messages: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MaxTokensField {
    MaxTokens,
    MaxCompletionTokens,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ThinkingFormat {
    Deepseek,
    Openai,
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum ThinkingLevel {
    Off,
    Minimal,
    Low,
    Medium,
    High,
    Xhigh,
    Max,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum ThinkingLevelValue {
    Wire(String),
    Unsupported(UnsupportedLevel),
}

fn thinking_levels_schema(
    generator: &mut schemars::r#gen::SchemaGenerator,
) -> schemars::schema::Schema {
    let mut schema = generator
        .subschema_for::<Option<BTreeMap<ThinkingLevel, ThinkingLevelValue>>>()
        .into_object();
    schema
        .object
        .get_or_insert_with(Default::default)
        .property_names = Some(Box::new(generator.subschema_for::<ThinkingLevel>()));
    schema.into()
}

/// The only boolean accepted in a level map is false.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "bool", into = "bool")]
pub struct UnsupportedLevel;

impl TryFrom<bool> for UnsupportedLevel {
    type Error = &'static str;

    fn try_from(value: bool) -> Result<Self, Self::Error> {
        if value {
            Err("expected false")
        } else {
            Ok(Self)
        }
    }
}

impl From<UnsupportedLevel> for bool {
    fn from(_: UnsupportedLevel) -> Self {
        false
    }
}

impl JsonSchema for UnsupportedLevel {
    fn schema_name() -> String {
        "UnsupportedLevel".into()
    }

    fn json_schema(_: &mut schemars::r#gen::SchemaGenerator) -> schemars::schema::Schema {
        schemars::schema::SchemaObject {
            instance_type: Some(schemars::schema::InstanceType::Boolean.into()),
            enum_values: Some(vec![false.into()]),
            ..Default::default()
        }
        .into()
    }
}

impl ProviderConfig {
    /// Resolve credentials only on request; loading config never reads environment values.
    pub fn api_key(&self) -> Result<Option<String>, ConfigError> {
        self.api_key_with(|name| std::env::var(name))
    }

    fn api_key_with(
        &self,
        lookup: impl FnOnce(&str) -> Result<String, VarError>,
    ) -> Result<Option<String>, ConfigError> {
        if let Some(ApiKey(key)) = &self.api_key {
            return Ok(Some(key.clone()));
        }
        let Some(name) = &self.api_key_env else {
            return Ok(None);
        };
        validate_env_name(Path::new("<environment>"), name, name)?;
        register_secret_env_var(name);
        match lookup(name) {
            Ok(value) if !value.is_empty() => Ok(Some(value)),
            Ok(_) => Err(ConfigError::new("<environment>", name, "variable is empty")),
            Err(VarError::NotPresent) => Err(ConfigError::new(
                "<environment>",
                name,
                "variable is not set",
            )),
            Err(VarError::NotUnicode(_)) => Err(ConfigError::new(
                "<environment>",
                name,
                "variable is not valid Unicode",
            )),
        }
    }
}

fn validate_env_name(file: &Path, key: &str, name: &str) -> Result<(), ConfigError> {
    let mut bytes = name.bytes();
    let valid = bytes
        .next()
        .is_some_and(|byte| byte.is_ascii_alphabetic() || byte == b'_')
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_');
    if !valid {
        return Err(ConfigError::new(
            file,
            key,
            "expected an environment variable name without a '$' prefix",
        ));
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigError {
    pub file: PathBuf,
    pub key: String,
    pub message: String,
}

impl ConfigError {
    pub fn new(
        file: impl Into<PathBuf>,
        key: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            file: file.into(),
            key: key.into(),
            message: message.into(),
        }
    }
}

impl fmt::Display for ConfigError {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            output,
            "{}: {}: {}",
            self.file.display(),
            self.key,
            self.message
        )
    }
}

impl std::error::Error for ConfigError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IgnoredReason {
    UnknownMcpKey,
    MandatoryModule,
    UntrustedProject,
    ProjectPermissionsInvalid,
    UserOnly,
    ProjectOnly,
    SectionFallback,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diagnostic {
    pub file: PathBuf,
    pub key: String,
    pub reason: IgnoredReason,
    pub detail: Option<String>,
}

impl Diagnostic {
    pub(crate) fn ignored(
        file: impl Into<PathBuf>,
        key: impl Into<String>,
        reason: IgnoredReason,
    ) -> Self {
        Self {
            file: file.into(),
            key: key.into(),
            reason,
            detail: None,
        }
    }

    pub(crate) fn section_fallback(
        file: impl Into<PathBuf>,
        key: impl Into<String>,
        section: &str,
        message: &str,
    ) -> Self {
        Self {
            file: file.into(),
            key: key.into(),
            reason: IgnoredReason::SectionFallback,
            detail: Some(format!(
                "section `{section}` fell back to defaults: {message}"
            )),
        }
    }

    pub fn to_json(&self) -> serde_json::Value {
        let mut entry = serde_json::json!({
            "path": self.file,
            "key": self.key,
            "reason": format!("{:?}", self.reason),
        });
        if let Some(detail) = &self.detail {
            entry["detail"] = serde_json::json!(detail);
        }
        entry
    }
}

impl fmt::Display for Diagnostic {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.detail {
            Some(detail) => write!(output, "{}: {}: {}", self.file.display(), self.key, detail),
            None => write!(
                output,
                "{}: {}: {:?}",
                self.file.display(),
                self.key,
                self.reason
            ),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct LoadedConfig {
    pub config: Config,
    pub diagnostics: Vec<Diagnostic>,
}

#[cfg(test)]
mod tests;
