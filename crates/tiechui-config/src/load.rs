use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use toml::{Table, Value};

use crate::{
    Config, ConfigError, ConfigPaths, Diagnostic, IgnoredReason, LoadedConfig, ProviderConfig,
    StatusLineConfig, StatusLineItem, TuiConfig, Wire, WorktreesConfig, validate_env_name,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProjectPostCreate {
    None,
    Trusted(String),
    Untrusted(String),
    Invalid(ConfigError),
}

#[derive(Default, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
#[schemars(rename = "ConfigLayer")]
struct Layer {
    /// Default model reference in `<provider>/<id>` form.
    model: Option<String>,
    /// User configuration only: model for auxiliary tasks in `<provider>/<id>` form.
    lightweight_model: Option<String>,
    thinking: Option<crate::ThinkingLevel>,
    modules: BTreeMap<String, bool>,
    retry: Option<crate::RetryConfig>,
    compaction: Option<crate::CompactionConfig>,
    permissions: Option<crate::PermissionsConfig>,
    mcp_servers: BTreeMap<String, crate::McpServerConfig>,
    tui: TuiLayer,
    network: Option<crate::NetworkConfig>,
    ask: Option<crate::AskConfig>,
    claude: Option<crate::ClaudeConfig>,
    session: SessionLayer,
    sessions: Option<crate::SessionsConfig>,
    retention: Option<crate::RetentionConfig>,
    skills: Option<crate::SkillsConfig>,
    terminal: Option<crate::TerminalConfig>,
    worktrees: WorktreesLayer,
    bots: Option<crate::BotsConfig>,
}

#[derive(Default, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
struct SessionLayer {
    /// Maximum tool-execution steps per turn before stopping gracefully; unset is unlimited.
    #[schemars(range(min = 1, max = 9007199254740991u64))]
    max_tool_steps: Option<u64>,
    /// Maximum wall-clock seconds per turn before stopping gracefully; unset is unlimited.
    #[schemars(range(min = 1, max = 9007199254740991u64))]
    max_turn_duration_sec: Option<u64>,
}

#[derive(Default, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
struct WorktreesLayer {
    /// Project configuration: shell command run once inside a newly created session worktree when the project is trusted.
    post_create_script: Option<String>,
    /// User configuration only: days of inactivity after which `chui app-server` removes clean idle session worktrees (`0` cleans immediately when idle); unset disables idle cleanup.
    #[schemars(range(min = 0, max = 3650))]
    auto_clean_idle_days: Option<u32>,
    /// User configuration only: remove clean session worktrees whose sessions have all been deleted during `chui app-server` cleanup sweeps.
    auto_clean_on_session_delete: Option<bool>,
}

#[derive(Default, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
struct TuiLayer {
    theme: Option<String>,
    copy_on_select: Option<bool>,
    status_line: StatusLineLayer,
}

/// Each field replaces the earlier layer's value on its own.
#[derive(Default, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
struct StatusLineLayer {
    items: Option<Vec<StatusLineItem>>,
    use_theme_colors: Option<bool>,
    icons: Option<Vec<StatusLineItem>>,
}

/// Schema for one config file or CLI layer.
pub fn schema() -> schemars::schema::RootSchema {
    schemars::schema_for!(Layer)
}

/// Schema for `providers.toml`: each top-level table is one provider.
pub fn providers_schema() -> schemars::schema::RootSchema {
    schemars::schema_for!(BTreeMap<String, ProviderConfig>)
}

pub fn project_post_create_script(
    home: &Path,
    project_root: &Path,
) -> Result<ProjectPostCreate, ConfigError> {
    let paths = ConfigPaths::for_home(home, project_root)?;
    let Some(project_path) = paths.project else {
        return Ok(ProjectPostCreate::None);
    };
    let Some(text) = read_optional(&project_path)? else {
        return Ok(ProjectPostCreate::None);
    };
    let cancel = tokio_util::sync::CancellationToken::new();
    let trusted = crate::TrustStore::new(home).get(project_root, &cancel)? == Some(true);
    if trusted {
        Ok(parse_trusted_post_create(&project_path, &text))
    } else {
        Ok(parse_untrusted_post_create(&project_path, &text))
    }
}

fn parse_untrusted_post_create(path: &Path, text: &str) -> ProjectPostCreate {
    let Ok(table) = parse_table(path, text) else {
        return ProjectPostCreate::None;
    };
    let script = table
        .get("worktrees")
        .and_then(Value::as_table)
        .and_then(|wt| wt.get("post_create_script"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty());
    match script {
        Some(raw) => ProjectPostCreate::Untrusted(raw.to_owned()),
        None => ProjectPostCreate::None,
    }
}

fn parse_trusted_post_create(path: &Path, text: &str) -> ProjectPostCreate {
    let table = match parse_table(path, text) {
        Ok(table) => table,
        Err(err) => return ProjectPostCreate::Invalid(err),
    };
    let mut diagnostics = Vec::new();
    match parse_trusted_project_layer(path, table, &mut diagnostics) {
        Ok((layer, _)) => {
            if let Some(diag) = diagnostics.into_iter().find(|d| {
                d.reason == IgnoredReason::SectionFallback
                    && (d.key == "worktrees" || d.key.starts_with("worktrees."))
            }) {
                return ProjectPostCreate::Invalid(ConfigError::new(
                    path,
                    diag.key,
                    diag.detail
                        .unwrap_or_else(|| "invalid worktrees section".into()),
                ));
            }
            match layer
                .worktrees
                .post_create_script
                .filter(|s| !s.trim().is_empty())
            {
                Some(script) => ProjectPostCreate::Trusted(script),
                None => ProjectPostCreate::None,
            }
        }
        Err(err) => ProjectPostCreate::Invalid(err),
    }
}

const MAX_SAFE_INT: u64 = 9007199254740991;

pub(crate) const FALLBACK_SECTIONS: &[&str] = &[
    "thinking",
    "retry",
    "compaction",
    "tui",
    "ask",
    "claude",
    "session",
    "sessions",
    "retention",
    "skills",
    "terminal",
    "worktrees",
    "bots",
];

/// Merge defaults, user, trusted project, then CLI settings; module keys merge
/// individually. Providers are read from `providers.toml` alone.
pub fn load(
    paths: &ConfigPaths,
    project_trusted: bool,
    cli: &Table,
) -> Result<LoadedConfig, ConfigError> {
    load_with_mandatory_modules(paths, project_trusted, cli, &[])
}

/// Detailed inspection of a single user `config.toml` file, preserving any
/// `SectionFallback` diagnostics collected before a strict error occurs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UserConfigReport {
    pub diagnostics: Vec<Diagnostic>,
    pub error: Option<ConfigError>,
}

/// Inspects a user `config.toml` file in isolation from `providers.toml`, returning
/// both any collected diagnostics (including `SectionFallback` entries) and any strict error.
pub fn inspect_user_config(path: &Path) -> UserConfigReport {
    let mut diagnostics = Vec::new();
    match load_user_layer(path, &mut diagnostics) {
        Ok(Some(mut layer)) => {
            let error = normalize_layer_network(path, &mut layer).err();
            UserConfigReport { diagnostics, error }
        }
        Ok(None) => UserConfigReport {
            diagnostics,
            error: None,
        },
        Err(error) => UserConfigReport {
            diagnostics,
            error: Some(error),
        },
    }
}

/// Validates a user `config.toml` file in isolation from `providers.toml`, returning
/// any load diagnostics (including `SectionFallback` entries) or a hard config error.
pub fn diagnose_user_config(path: &Path) -> Result<Vec<Diagnostic>, ConfigError> {
    let report = inspect_user_config(path);
    match report.error {
        Some(error) => Err(error),
        None => Ok(report.diagnostics),
    }
}

/// Loads a candidate user `config.toml` string in memory (without reading from disk or
/// loading `providers.toml`), applying the same strict/fallback rules as `load`.
pub fn load_user_from_str(path: &Path, text: &str) -> Result<LoadedConfig, ConfigError> {
    let mut merged = Layer::default();
    let mut mcp_origins = BTreeMap::new();
    let mut diagnostics = Vec::new();
    let user_layer = load_user_layer_from_text(path, text, &mut diagnostics)?;
    merge(
        &mut merged,
        user_layer,
        path,
        &mut mcp_origins,
        &mut diagnostics,
    );
    normalize_layer_network(path, &mut merged)?;
    let config = build_config(merged, mcp_origins, Vec::new(), false, BTreeMap::new());
    Ok(LoadedConfig {
        config,
        diagnostics,
    })
}

fn normalize_layer_network(path: &Path, layer: &mut Layer) -> Result<(), ConfigError> {
    if let Some(network) = &mut layer.network {
        network
            .normalize()
            .map_err(|message| ConfigError::new(path, "network", message))?;
    }
    Ok(())
}

/// Mandatory module identities come from the host's statically linked modules.
pub fn load_with_mandatory_modules(
    paths: &ConfigPaths,
    project_trusted: bool,
    cli: &Table,
    mandatory: &[&str],
) -> Result<LoadedConfig, ConfigError> {
    let mut merged = Layer::default();
    let mut mcp_origins = BTreeMap::new();
    let mut diagnostics = Vec::new();
    let mut project_rules = Vec::new();
    if let Some(user_layer) = load_user_layer(&paths.user, &mut diagnostics)? {
        merge(
            &mut merged,
            user_layer,
            &paths.user,
            &mut mcp_origins,
            &mut diagnostics,
        );
    }
    let project_invalid = merge_project_layer(
        paths.project.as_deref(),
        project_trusted,
        mandatory,
        &mut merged,
        &mut mcp_origins,
        &mut project_rules,
        &mut diagnostics,
    )?;
    let cli_path = Path::new("<cli>");
    merge(
        &mut merged,
        parse_layer(cli_path, cli.clone())?,
        cli_path,
        &mut mcp_origins,
        &mut diagnostics,
    );
    normalize_layer_network(&paths.user, &mut merged)?;
    let config = build_config(
        merged,
        mcp_origins,
        project_rules,
        project_invalid,
        load_providers(&paths.providers())?,
    );
    Ok(LoadedConfig {
        config,
        diagnostics,
    })
}

fn merge_project_layer(
    project: Option<&Path>,
    project_trusted: bool,
    mandatory: &[&str],
    merged: &mut Layer,
    mcp_origins: &mut BTreeMap<String, PathBuf>,
    project_rules: &mut Vec<crate::PermissionRule>,
    diagnostics: &mut Vec<Diagnostic>,
) -> Result<bool, ConfigError> {
    let Some(path) = project else {
        return Ok(false);
    };
    let (layer, project_invalid) =
        load_project_layer(path, project_trusted, mandatory, project_rules, diagnostics)?;
    if let Some(project_layer) = layer {
        merge(merged, project_layer, path, mcp_origins, diagnostics);
    }
    Ok(project_invalid)
}

fn load_user_layer(
    path: &Path,
    diagnostics: &mut Vec<Diagnostic>,
) -> Result<Option<Layer>, ConfigError> {
    let Some(text) = read_optional(path)? else {
        return Ok(None);
    };
    load_user_layer_from_text(path, &text, diagnostics).map(Some)
}

fn load_user_layer_from_text(
    path: &Path,
    text: &str,
    diagnostics: &mut Vec<Diagnostic>,
) -> Result<Layer, ConfigError> {
    let mut table = parse_table(path, text)?;
    let mut user_layer = parse_layer_tolerant(path, &mut table, diagnostics)?;
    if user_layer.worktrees.post_create_script.take().is_some() {
        diagnostics.push(Diagnostic::ignored(
            path,
            "worktrees.post_create_script",
            IgnoredReason::ProjectOnly,
        ));
    }
    Ok(user_layer)
}

fn load_project_layer(
    path: &Path,
    project_trusted: bool,
    mandatory: &[&str],
    project_rules: &mut Vec<crate::PermissionRule>,
    diagnostics: &mut Vec<Diagnostic>,
) -> Result<(Option<Layer>, bool), ConfigError> {
    let project =
        read_optional(path).and_then(|text| text.map(|text| parse_table(path, &text)).transpose());
    match project {
        Ok(Some(mut table)) if project_trusted => {
            strip_mandatory_module_disables(path, &mut table, mandatory, diagnostics);
            let (mut project_layer, project_invalid) =
                parse_trusted_project_layer(path, table, diagnostics)?;
            let user_only = strip_user_only(&mut project_layer, project_rules);
            diagnostics.extend(
                user_only
                    .into_iter()
                    .map(|key| Diagnostic::ignored(path, key, IgnoredReason::UserOnly)),
            );
            Ok((Some(project_layer), project_invalid))
        }
        Ok(Some(table)) => {
            ignored_keys(&Value::Table(table), "", path, diagnostics);
            Ok((None, false))
        }
        Ok(None) | Err(_) if !project_trusted => {
            diagnostics.push(Diagnostic::ignored(
                path,
                "*",
                IgnoredReason::UntrustedProject,
            ));
            Ok((None, false))
        }
        Ok(None) => Ok((None, false)),
        Err(error) => Err(error),
    }
}

fn strip_mandatory_module_disables(
    path: &Path,
    table: &mut Table,
    mandatory: &[&str],
    diagnostics: &mut Vec<Diagnostic>,
) {
    let Some(modules) = table.get_mut("modules").and_then(Value::as_table_mut) else {
        return;
    };
    modules.retain(|id, value| {
        if mandatory.contains(&id) && value.as_bool() == Some(false) {
            diagnostics.push(Diagnostic::ignored(
                path,
                format!("modules.{id}"),
                IgnoredReason::MandatoryModule,
            ));
            false
        } else {
            true
        }
    });
}

fn build_config(
    merged: Layer,
    mcp_origins: BTreeMap<String, PathBuf>,
    project_rules: Vec<crate::PermissionRule>,
    project_invalid: bool,
    providers: BTreeMap<String, ProviderConfig>,
) -> Config {
    Config {
        model: merged.model,
        lightweight_model: merged.lightweight_model,
        thinking: merged.thinking,
        modules: merged.modules,
        retry: merged.retry.unwrap_or_default(),
        compaction: merged.compaction.unwrap_or_default(),
        permissions: crate::PermissionsConfig {
            project_rules,
            project_invalid,
            ..merged.permissions.unwrap_or_default()
        },
        mcp_servers: merged.mcp_servers,
        mcp_origins,
        tui: tui(merged.tui),
        network: merged.network.unwrap_or_default(),
        ask: merged.ask.unwrap_or_default(),
        claude: merged.claude.unwrap_or_default(),
        session: crate::SessionBudgetConfig {
            max_tool_steps: merged.session.max_tool_steps,
            max_turn_duration_sec: merged.session.max_turn_duration_sec,
        },
        sessions: merged.sessions.unwrap_or_default(),
        retention: merged.retention.unwrap_or_default(),
        skills: merged.skills.unwrap_or_default(),
        terminal: crate::TerminalConfig {
            shell: crate::normalize_terminal_shell(
                merged.terminal.and_then(|t| t.shell).as_deref(),
            ),
        },
        worktrees: WorktreesConfig {
            post_create_script: merged.worktrees.post_create_script,
            auto_clean_idle_days: merged.worktrees.auto_clean_idle_days,
            auto_clean_on_session_delete: merged
                .worktrees
                .auto_clean_on_session_delete
                .unwrap_or(false),
        },
        bots: merged.bots.unwrap_or_default(),
        providers,
    }
}

fn strip_user_only(
    project_layer: &mut Layer,
    project_rules: &mut Vec<crate::PermissionRule>,
) -> Vec<&'static str> {
    let mut user_only = vec![];
    if project_layer.lightweight_model.take().is_some() {
        user_only.push("lightweight_model");
    }
    if let Some(permissions) = project_layer.permissions.take() {
        if permissions.mode.is_some() {
            user_only.push("permissions.mode");
        }
        if permissions.classifier_model.is_some() {
            user_only.push("permissions.classifier_model");
        }
        *project_rules = permissions.rules.unwrap_or_default();
    }
    for (present, key) in [
        (project_layer.network.take().is_some(), "network"),
        (project_layer.claude.take().is_some(), "claude"),
        (project_layer.sessions.take().is_some(), "sessions"),
        (project_layer.retention.take().is_some(), "retention"),
        (project_layer.skills.take().is_some(), "skills"),
        (project_layer.terminal.take().is_some(), "terminal"),
        (project_layer.bots.take().is_some(), "bots"),
        (
            project_layer
                .worktrees
                .auto_clean_idle_days
                .take()
                .is_some(),
            "worktrees.auto_clean_idle_days",
        ),
        (
            project_layer
                .worktrees
                .auto_clean_on_session_delete
                .take()
                .is_some(),
            "worktrees.auto_clean_on_session_delete",
        ),
    ] {
        if present {
            user_only.push(key);
        }
    }
    user_only
}

fn tui(layer: TuiLayer) -> TuiConfig {
    let defaults = StatusLineConfig::default();
    let line = layer.status_line;
    TuiConfig {
        theme: layer.theme,
        copy_on_select: layer
            .copy_on_select
            .unwrap_or(TuiConfig::default().copy_on_select),
        status_line: StatusLineConfig {
            items: line.items.unwrap_or(defaults.items),
            use_theme_colors: line.use_theme_colors.unwrap_or(defaults.use_theme_colors),
            icons: line.icons.unwrap_or(defaults.icons),
        },
    }
}

pub(crate) fn read_optional(path: &Path) -> Result<Option<String>, ConfigError> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(ConfigError::new(path, "<file>", error.to_string())),
    }
}

fn line_col(text: &str, offset: usize) -> (usize, usize) {
    let mut clamped = offset.min(text.len());
    while clamped > 0 && !text.is_char_boundary(clamped) {
        clamped -= 1;
    }
    let prefix = &text[..clamped];
    let line = prefix.bytes().filter(|&b| b == b'\n').count() + 1;
    let col = prefix
        .rsplit('\n')
        .next()
        .map_or(1, |tail| tail.chars().count() + 1);
    (line, col)
}

fn parse_table(path: &Path, text: &str) -> Result<Table, ConfigError> {
    toml::from_str(text).map_err(|error: toml::de::Error| {
        let detail = match error.span() {
            Some(span) => {
                let (line, col) = line_col(text, span.start);
                format!("line {line}, column {col}: {}", error.message())
            }
            None => error.message().to_owned(),
        };
        ConfigError::new(path, "<document>", crate::redact_proxy_secrets(&detail))
    })
}

/// Rejects a config file that would not load.
pub(crate) fn check_layer(path: &Path, text: &str) -> Result<(), ConfigError> {
    let mut table = parse_table(path, text)?;
    parse_layer_tolerant(path, &mut table, &mut Vec::new()).map(drop)
}

/// Validates every provider without reading credential values.
pub fn load_providers(path: &Path) -> Result<BTreeMap<String, ProviderConfig>, ConfigError> {
    match read_optional(path)? {
        Some(text) => parse_providers(path, &text),
        None => Ok(BTreeMap::new()),
    }
}

pub(crate) fn parse_providers(
    path: &Path,
    text: &str,
) -> Result<BTreeMap<String, ProviderConfig>, ConfigError> {
    let providers: BTreeMap<String, ProviderConfig> = serde_path_to_error::deserialize(
        Value::Table(parse_table(path, text)?),
    )
    .map_err(|error| ConfigError::new(path, error.path().to_string(), error.inner().message()))?;
    for (name, provider) in &providers {
        validate_provider_credentials(path, name, provider)?;
        for (index, model) in provider.models.iter().enumerate() {
            validate_provider_model(path, name, provider, index, model)?;
        }
    }
    Ok(providers)
}

fn validate_provider_credentials(
    path: &Path,
    name: &str,
    provider: &ProviderConfig,
) -> Result<(), ConfigError> {
    if let Some(env) = &provider.api_key_env {
        validate_env_name(path, &format!("{name}.api_key_env"), env)?;
        crate::register_secret_env_var(env);
    }
    let invalid_key = match (&provider.api_key, &provider.api_key_env) {
        (Some(_), Some(_)) => Some("set api_key or api_key_env, not both"),
        (Some(key), None) if key.0.is_empty() => Some("must not be empty"),
        _ => None,
    };
    if let Some(message) = invalid_key {
        return Err(ConfigError::new(path, format!("{name}.api_key"), message));
    }
    Ok(())
}

fn validate_provider_model(
    path: &Path,
    name: &str,
    provider: &ProviderConfig,
    index: usize,
    model: &crate::ModelConfig,
) -> Result<(), ConfigError> {
    if model.prices.is_some_and(|prices| !prices.valid()) {
        return Err(ConfigError::new(
            path,
            format!("{name}.models[{index}].prices"),
            "prices must be finite, non-negative USD per million tokens",
        ));
    }
    let mut seen = std::collections::BTreeSet::new();
    for fallback in &model.fallback_models {
        if provider.wire != Wire::AnthropicMessages
            || fallback == &model.id
            || !provider
                .models
                .iter()
                .any(|candidate| &candidate.id == fallback)
            || !seen.insert(fallback)
        {
            return Err(ConfigError::new(
                path,
                format!("{name}.models[{index}].fallback_models"),
                "fallbacks must be distinct other models configured in the same Anthropic provider",
            ));
        }
    }
    Ok(())
}

fn check_reserved_top_level(path: &Path, table: &Table) -> Result<(), ConfigError> {
    if table.contains_key("providers") {
        return Err(ConfigError::new(
            path,
            "providers",
            "providers are defined in providers.toml beside the user config.toml",
        ));
    }
    if table.contains_key("config_version") {
        return Err(ConfigError::new(
            path,
            "config_version",
            "unsupported config_version",
        ));
    }
    Ok(())
}

fn strip_invalid_fallback_sections(
    path: &Path,
    table: &mut Table,
    diagnostics: &mut Vec<Diagnostic>,
) {
    for &section in FALLBACK_SECTIONS {
        let Some(value) = table.get(section) else {
            continue;
        };
        let mut single = Table::new();
        single.insert(section.to_owned(), value.clone());
        if let Err(error) = parse_layer(path, single) {
            table.remove(section);
            diagnostics.push(Diagnostic::section_fallback(
                path,
                error.key,
                section,
                &error.message,
            ));
        }
    }
}

fn parse_layer_tolerant(
    path: &Path,
    table: &mut Table,
    diagnostics: &mut Vec<Diagnostic>,
) -> Result<Layer, ConfigError> {
    if check_reserved_top_level(path, table).is_ok()
        && let Ok(layer) = parse_layer(path, table.clone())
    {
        return Ok(layer);
    }
    strip_invalid_fallback_sections(path, table, diagnostics);
    check_reserved_top_level(path, table)?;
    parse_layer(path, table.clone())
}

fn parse_trusted_project_layer(
    path: &Path,
    mut table: Table,
    diagnostics: &mut Vec<Diagnostic>,
) -> Result<(Layer, bool), ConfigError> {
    match parse_layer_tolerant(path, &mut table, diagnostics) {
        Ok(layer) => Ok((layer, false)),
        Err(error) if error.key.starts_with("permissions") => {
            diagnostics.push(Diagnostic::ignored(
                path,
                error.key,
                IgnoredReason::ProjectPermissionsInvalid,
            ));
            table.remove("permissions");
            parse_layer(path, table).map(|layer| (layer, true))
        }
        Err(error) => Err(error),
    }
}

fn parse_layer(path: &Path, table: Table) -> Result<Layer, ConfigError> {
    check_reserved_top_level(path, &table)?;
    let layer: Layer = serde_path_to_error::deserialize(Value::Table(table)).map_err(|error| {
        ConfigError::new(path, error.path().to_string(), error.inner().message())
    })?;
    if let Some(retry) = &layer.retry {
        validate_retry(retry, path)?;
    }
    validate_positive_safe_ints(&layer, path)?;
    if let Some(compaction) = &layer.compaction {
        validate_compaction(compaction, path)?;
    }
    validate_layer_semantics(&layer, path)?;
    Ok(layer)
}

fn validate_retry(retry: &crate::RetryConfig, path: &Path) -> Result<(), ConfigError> {
    let key = if retry.base_delay_ms == 0 {
        Some("retry.base_delay_ms")
    } else if retry.max_delay_ms < retry.base_delay_ms {
        Some("retry.max_delay_ms")
    } else {
        None
    };
    if let Some(key) = key {
        return Err(ConfigError::new(
            path,
            key,
            "delays must be positive and max_delay_ms must be at least base_delay_ms",
        ));
    }
    Ok(())
}

fn validate_positive_safe_ints(layer: &Layer, path: &Path) -> Result<(), ConfigError> {
    for (key, value) in [
        (
            "ask.auto_continue_after_sec",
            layer
                .ask
                .as_ref()
                .and_then(|ask| ask.auto_continue_after_sec),
        ),
        ("session.max_tool_steps", layer.session.max_tool_steps),
        (
            "session.max_turn_duration_sec",
            layer.session.max_turn_duration_sec,
        ),
        (
            "sessions.archive_after_days",
            layer.sessions.as_ref().and_then(|s| s.archive_after_days),
        ),
    ] {
        if value == Some(0) {
            return Err(ConfigError::new(path, key, "must be positive"));
        }
        if value.is_some_and(|v| v > MAX_SAFE_INT) {
            return Err(ConfigError::new(
                path,
                key,
                "must be a positive safe integer",
            ));
        }
    }
    Ok(())
}

const SAFE_TOKEN_ERROR: &str = "token settings must be non-negative safe integers";

fn validate_compaction(
    compaction: &crate::CompactionConfig,
    path: &Path,
) -> Result<(), ConfigError> {
    compaction
        .validate_range_field()
        .map_err(|(key, message)| ConfigError::new(path, key, message))?;
    if compaction.reserve_tokens > MAX_SAFE_INT {
        return Err(ConfigError::new(
            path,
            "compaction.reserve_tokens",
            SAFE_TOKEN_ERROR,
        ));
    }
    if compaction.keep_recent_tokens > MAX_SAFE_INT {
        return Err(ConfigError::new(
            path,
            "compaction.keep_recent_tokens",
            SAFE_TOKEN_ERROR,
        ));
    }
    validate_compaction_overrides(&compaction.model_overrides, path)
}

fn validate_compaction_overrides(
    overrides: &BTreeMap<String, crate::CompactionTokenOverride>,
    path: &Path,
) -> Result<(), ConfigError> {
    for (model, value) in overrides {
        if value.reserve_tokens.is_some_and(|t| t > MAX_SAFE_INT) {
            return Err(ConfigError::new(
                path,
                format!("compaction.model_overrides.{model}.reserve_tokens"),
                SAFE_TOKEN_ERROR,
            ));
        }
        if value.keep_recent_tokens.is_some_and(|t| t > MAX_SAFE_INT) {
            return Err(ConfigError::new(
                path,
                format!("compaction.model_overrides.{model}.keep_recent_tokens"),
                SAFE_TOKEN_ERROR,
            ));
        }
    }
    Ok(())
}

fn validate_layer_semantics(layer: &Layer, path: &Path) -> Result<(), ConfigError> {
    validate_models_and_permissions(layer, path)?;
    validate_worktrees(&layer.worktrees, path)?;
    validate_retention(layer.retention.as_ref(), path)?;
    validate_bots(layer.bots.as_ref(), path)
}

fn validate_bots(bots: Option<&crate::BotsConfig>, path: &Path) -> Result<(), ConfigError> {
    let Some(bots) = bots else {
        return Ok(());
    };
    for (key, value) in [
        ("bots.memory.idle_secs", bots.memory.idle_secs),
        ("bots.memory.cooldown_secs", bots.memory.cooldown_secs),
    ] {
        if !(crate::MIN_BOT_MEMORY_SECS..=crate::MAX_BOT_MEMORY_SECS).contains(&value) {
            return Err(ConfigError::new(
                path,
                key,
                format!(
                    "must be between {} and {}",
                    crate::MIN_BOT_MEMORY_SECS,
                    crate::MAX_BOT_MEMORY_SECS
                ),
            ));
        }
    }
    Ok(())
}

fn validate_retention(
    retention: Option<&crate::RetentionConfig>,
    path: &Path,
) -> Result<(), ConfigError> {
    let Some(retention) = retention else {
        return Ok(());
    };
    if retention.subagent_output_max_days > crate::MAX_RETENTION_DAYS {
        return Err(ConfigError::new(
            path,
            "retention.subagent_output_max_days",
            format!("must be between 0 and {}", crate::MAX_RETENTION_DAYS),
        ));
    }
    if retention.subagent_output_max_mb > crate::MAX_RETENTION_MB {
        return Err(ConfigError::new(
            path,
            "retention.subagent_output_max_mb",
            format!("must be between 0 and {}", crate::MAX_RETENTION_MB),
        ));
    }
    Ok(())
}

fn validate_worktrees(worktrees: &WorktreesLayer, path: &Path) -> Result<(), ConfigError> {
    if worktrees
        .auto_clean_idle_days
        .is_some_and(|days| days > crate::MAX_WORKTREE_IDLE_DAYS)
    {
        return Err(ConfigError::new(
            path,
            "worktrees.auto_clean_idle_days",
            format!("must be between 0 and {}", crate::MAX_WORKTREE_IDLE_DAYS),
        ));
    }
    Ok(())
}

fn validate_models_and_permissions(layer: &Layer, path: &Path) -> Result<(), ConfigError> {
    let model_ref = |model: &str| {
        model
            .split_once('/')
            .is_some_and(|(provider, id)| !provider.is_empty() && !id.is_empty())
    };
    for (key, value) in [
        ("model", layer.model.as_deref()),
        ("lightweight_model", layer.lightweight_model.as_deref()),
    ] {
        if value.is_some_and(|model| !model_ref(model)) {
            return Err(ConfigError::new(path, key, "expected <provider>/<id>"));
        }
    }
    if let Some(permissions) = &layer.permissions {
        if permissions
            .classifier_model
            .as_deref()
            .is_some_and(|model| !model_ref(model))
        {
            return Err(ConfigError::new(
                path,
                "permissions.classifier_model",
                "expected <provider>/<id>",
            ));
        }
        for (index, rule) in permissions.rules.iter().flatten().enumerate() {
            rule.validate_field().map_err(|(field, error)| {
                ConfigError::new(path, format!("permissions.rules[{index}].{field}"), error)
            })?;
        }
    }
    Ok(())
}

fn merge(
    base: &mut Layer,
    layer: Layer,
    source: &Path,
    mcp_origins: &mut BTreeMap<String, PathBuf>,
    diagnostics: &mut Vec<Diagnostic>,
) {
    for (name, server) in layer.mcp_servers {
        for key in server.unknown.keys() {
            diagnostics.push(Diagnostic::ignored(
                source,
                format!("mcp_servers.{name}.{key}"),
                IgnoredReason::UnknownMcpKey,
            ));
        }
        mcp_origins.insert(name.clone(), source.to_owned());
        base.mcp_servers.insert(name, server);
    }
    base.model = layer.model.or(base.model.take());
    base.lightweight_model = layer.lightweight_model.or(base.lightweight_model.take());
    base.thinking = layer.thinking.or(base.thinking);
    base.modules.extend(layer.modules);
    base.retry = layer.retry.or(base.retry.take());
    base.compaction = layer.compaction.or(base.compaction.take());
    base.permissions = layer.permissions.or(base.permissions.take());
    base.network = layer.network.or(base.network.take());
    base.ask = layer.ask.or(base.ask.take());
    base.claude = layer.claude.or(base.claude.take());
    base.session.max_tool_steps = layer.session.max_tool_steps.or(base.session.max_tool_steps);
    base.session.max_turn_duration_sec = layer
        .session
        .max_turn_duration_sec
        .or(base.session.max_turn_duration_sec);
    base.sessions = layer.sessions.or(base.sessions.take());
    base.retention = layer.retention.or(base.retention.take());
    base.skills = layer.skills.or(base.skills.take());
    base.terminal = layer.terminal.or(base.terminal.take());
    base.worktrees.post_create_script = layer
        .worktrees
        .post_create_script
        .or(base.worktrees.post_create_script.take());
    base.worktrees.auto_clean_idle_days = layer
        .worktrees
        .auto_clean_idle_days
        .or(base.worktrees.auto_clean_idle_days);
    base.worktrees.auto_clean_on_session_delete = layer
        .worktrees
        .auto_clean_on_session_delete
        .or(base.worktrees.auto_clean_on_session_delete);
    base.bots = layer.bots.or(base.bots.take());
    base.tui.theme = layer.tui.theme.or(base.tui.theme.take());
    base.tui.copy_on_select = layer.tui.copy_on_select.or(base.tui.copy_on_select);
    let (line, next) = (&mut base.tui.status_line, layer.tui.status_line);
    line.items = next.items.or(line.items.take());
    line.use_theme_colors = next.use_theme_colors.or(line.use_theme_colors);
    line.icons = next.icons.or(line.icons.take());
}

fn ignored_keys(value: &Value, key: &str, file: &Path, diagnostics: &mut Vec<Diagnostic>) {
    if let Value::Table(table) = value
        && !table.is_empty()
    {
        for (name, value) in table {
            let key = if key.is_empty() {
                name.clone()
            } else {
                format!("{key}.{name}")
            };
            ignored_keys(value, &key, file, diagnostics);
        }
    } else {
        diagnostics.push(Diagnostic::ignored(
            file,
            if key.is_empty() { "*" } else { key },
            IgnoredReason::UntrustedProject,
        ));
    }
}
