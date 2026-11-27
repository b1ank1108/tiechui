use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use tiechui_config::{ConfigPaths, IgnoredReason, LoadedConfig, TrustStore};
use tiechui_core::{BoundedRetry, Inbox, Interactions, SessionActor, SessionConfig};
use tiechui_model::ReasoningLevel;
use tiechui_module_context_files::ContextFilesModule;
use tiechui_module_mcp::{DeclineElicitation, McpModule};
use tiechui_module_permissions::PermissionsModule;
use tiechui_module_plugins::Extension;
use tiechui_module_prompts::PromptsModule;
use tiechui_plugin_api::{
    LifecycleContext, LifecycleEvent, LifecycleInterceptor, Module, PermissionMode, Registry,
    StaticContext,
};
use tiechui_protocol::SessionEpoch;
use tiechui_providers::{ErrorKind, ModelProvider};
use tiechui_session::{EntryKind, ModelRef, SessionStore};
use tokio_util::sync::CancellationToken;

use crate::approvals::{Prompts, Requester};
use crate::exec::{
    BASE_SYSTEM_PROMPT, Failure, Open, Options, Prepared, config_error, locations,
    locations_with_home, parse_model, runtime_error,
};

const MCP_STARTUP_GRACE: Duration = Duration::from_secs(2);
const TEARDOWN_TIMEOUT: Duration = Duration::from_secs(2);

const BUILTIN_STATUS_MODULES: [&str; 16] = [
    "compaction",
    "btw",
    "goal",
    "loop",
    "rewind",
    "context",
    "ask",
    "exec",
    "editing",
    "hooks",
    "permissions",
    "skills",
    "prompts",
    "mcp",
    "subagents",
    "context-files",
];

#[derive(Clone, Default)]
pub(crate) struct SessionSubprocesses {
    extensions: Vec<Extension>,
    mcp: Option<McpModule>,
}

impl SessionSubprocesses {
    pub(crate) fn kill_now(&self) {
        for extension in &self.extensions {
            extension.kill_subprocesses();
        }
        if let Some(mcp) = &self.mcp {
            mcp.kill_live_subprocesses();
        }
    }

    pub(crate) async fn teardown(self) {
        teardown_extensions(self.extensions).await;
        teardown_mcp(self.mcp).await;
    }
}

/// Tracks background subprocesses started during session preparation so failure or
/// future cancellation at any stage tears them down cleanly with zero leaks.
pub(crate) struct StartupGuard {
    session_cancel: CancellationToken,
    subprocesses: SessionSubprocesses,
    bot_lease: Option<Arc<dyn crate::bot::BotCredentialHandle>>,
    armed: bool,
}

impl StartupGuard {
    fn new(session_cancel: CancellationToken) -> Self {
        Self {
            session_cancel,
            subprocesses: SessionSubprocesses::default(),
            bot_lease: None,
            armed: true,
        }
    }

    fn token(&self) -> CancellationToken {
        self.session_cancel.clone()
    }

    fn track_extension(&mut self, extension: Extension) {
        self.subprocesses.extensions.push(extension);
    }

    fn set_bot_lease(&mut self, lease: Arc<dyn crate::bot::BotCredentialHandle>) {
        self.bot_lease = Some(lease);
    }

    fn take_bot_lease(&mut self) -> Option<Arc<dyn crate::bot::BotCredentialHandle>> {
        self.bot_lease.take()
    }

    fn revoke_bot_lease(&mut self) {
        if let Some(lease) = self.bot_lease.take() {
            lease.revoke();
        }
    }

    fn track_mcp(&mut self, mcp: McpModule) {
        self.subprocesses.mcp = Some(mcp);
    }

    fn disarm(&mut self) -> SessionSubprocesses {
        self.armed = false;
        std::mem::take(&mut self.subprocesses)
    }

    async fn teardown(mut self, registry: Option<Registry>) {
        self.armed = false;
        self.revoke_bot_lease();
        self.session_cancel.cancel();
        drop(registry);
        let subprocesses = std::mem::take(&mut self.subprocesses);
        subprocesses.teardown().await;
    }
}

impl Drop for StartupGuard {
    fn drop(&mut self) {
        if self.armed {
            self.revoke_bot_lease();
            self.session_cancel.cancel();
            self.subprocesses.kill_now();
        }
    }
}

async fn teardown_extensions(extensions: Vec<Extension>) {
    if extensions.is_empty() {
        return;
    }
    let ctx = LifecycleContext {
        session_id: String::new(),
        turn_id: String::new(),
        cwd: PathBuf::new(),
        transcript_path: None,
        model: String::new(),
    };
    let deadline = CancellationToken::new();
    let _ = tokio::time::timeout(TEARDOWN_TIMEOUT, async {
        for extension in &extensions {
            let _ = extension
                .on_event(&LifecycleEvent::SessionEnd, &ctx, deadline.clone())
                .await;
        }
        for extension in &extensions {
            extension.wait_stopped().await;
        }
    })
    .await;
    for extension in &extensions {
        extension.kill_subprocesses();
    }
}

async fn teardown_mcp(mcp: Option<McpModule>) {
    let Some(mcp) = mcp else {
        return;
    };
    mcp.kill_live_subprocesses();
    let _ = tokio::time::timeout(TEARDOWN_TIMEOUT, async {
        while mcp.has_live_connections() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    mcp.kill_live_subprocesses();
    drop(mcp);
    tokio::task::yield_now().await;
}

fn check_stage_cancel(cancel: &CancellationToken) -> Result<(), Failure> {
    if cancel.is_cancelled() {
        return Err(runtime_error("session preparation cancelled"));
    }
    Ok(())
}

struct EnvironmentStage {
    given: PathBuf,
    context_files_cwd: PathBuf,
    cwd: PathBuf,
    paths: ConfigPaths,
    home: PathBuf,
    trusted: bool,
    agent_trusted: bool,
    permissions: PermissionsModule,
    loaded: LoadedConfig,
    explicit_mode: Option<PermissionMode>,
    inbox: Inbox,
    prompts: Arc<Prompts>,
    bot_host: Option<crate::bot::BotHostRef>,
    bot_session_file: std::sync::Mutex<Option<PathBuf>>,
}

struct SessionStage {
    store: SessionStore,
    given: PathBuf,
    model: ModelRef,
    provider: Box<dyn ModelProvider>,
}

struct AssemblyInput<'a> {
    options: &'a Options,
    cancel: CancellationToken,
    interactive: bool,
    open: Open,
    epoch: SessionEpoch,
    schedules: &'a tiechui_module_loop::Schedules,
}

pub(crate) async fn run(
    options: &Options,
    cancel: CancellationToken,
    interactive: bool,
    open: Open,
    epoch: SessionEpoch,
    schedules: &tiechui_module_loop::Schedules,
    warnings: &mut Vec<String>,
) -> Result<Prepared, Failure> {
    let input = AssemblyInput {
        options,
        cancel,
        interactive,
        open,
        epoch,
        schedules,
    };
    run_with_hook(input, warnings, std::future::ready(Ok(()))).await
}

async fn run_with_hook(
    input: AssemblyInput<'_>,
    warnings: &mut Vec<String>,
    after_runtime: impl std::future::Future<Output = Result<(), Failure>>,
) -> Result<Prepared, Failure> {
    let mut guard = StartupGuard::new(input.cancel.child_token());
    let mut registry = None;
    let result = run_staged(input, warnings, &mut guard, &mut registry, after_runtime).await;
    match result {
        Ok(mut prepared) => {
            prepared.subprocesses = guard.disarm();
            Ok(prepared)
        }
        Err(error) => {
            guard.teardown(registry).await;
            Err(error)
        }
    }
}

async fn run_staged(
    input: AssemblyInput<'_>,
    warnings: &mut Vec<String>,
    guard: &mut StartupGuard,
    registry_slot: &mut Option<Registry>,
    after_runtime: impl std::future::Future<Output = Result<(), Failure>>,
) -> Result<Prepared, Failure> {
    let stage_cancel = guard.token();
    let (env, session, prompts) =
        prepare_stages(&input, &stage_cancel, warnings, guard, registry_slot).await?;
    check_stage_cancel(&stage_cancel)?;
    after_runtime.await?;
    check_stage_cancel(&stage_cancel)?;
    let registry = registry_slot
        .take()
        .ok_or_else(|| runtime_error("missing prepared registry"))?;
    let bot_lease = guard.take_bot_lease();
    finalize_session(
        env,
        registry,
        session,
        prompts,
        input.epoch,
        input.interactive,
        input.cancel,
        bot_lease,
        warnings,
    )
}

async fn prepare_stages(
    input: &AssemblyInput<'_>,
    stage_cancel: &CancellationToken,
    warnings: &mut Vec<String>,
    guard: &mut StartupGuard,
    registry_slot: &mut Option<Registry>,
) -> Result<(EnvironmentStage, SessionStage, Option<PromptsModule>), Failure> {
    check_stage_cancel(stage_cancel)?;
    let env = resolve_environment(
        input.options,
        &input.open,
        input.interactive,
        stage_cancel,
        warnings,
    )
    .await?;
    check_stage_cancel(stage_cancel)?;
    assemble_core_registry(
        &env,
        input.interactive,
        input.schedules,
        guard,
        registry_slot,
        warnings,
    )
    .await?;
    check_stage_cancel(stage_cancel)?;
    let mut session =
        open_and_resolve_session(&env, input.options, &input.open, stage_cancel, warnings).await?;
    check_stage_cancel(stage_cancel)?;
    let prompts = attach_runtime_modules(
        &env,
        &mut session.store,
        input.interactive,
        guard,
        registry_slot,
        warnings,
    )
    .await?;
    Ok((env, session, prompts))
}

async fn resolve_environment(
    options: &Options,
    open: &Open,
    interactive: bool,
    cancel: &CancellationToken,
    warnings: &mut Vec<String>,
) -> Result<EnvironmentStage, Failure> {
    let (interactions, inbox) = Interactions::new();
    let (context_files_cwd, cwd, paths, home) = resolve_locations(options, open, cancel).await?;
    let given = context_files_cwd.clone();
    let (trusted, agent_trusted) =
        resolve_trust(&home, &cwd, paths.project.is_some(), cancel, warnings).await?;
    let approval = (!interactive)
        .then_some(options.approval.as_deref())
        .flatten();
    let permissions = build_permissions(
        &cwd,
        &home,
        &paths,
        trusted,
        interactive,
        approval,
        &interactions,
    );
    let loaded = load_config(&paths, trusted, options, &permissions, warnings)?;
    let explicit_mode = explicit_permission_mode(options.mode.as_deref(), approval);
    permissions.mode().set(
        explicit_mode
            .or(loaded.config.permissions.mode)
            .unwrap_or_default(),
    );
    let prompts = Arc::new(Prompts::new(interactions, permissions.mode()));
    Ok(EnvironmentStage {
        given,
        context_files_cwd,
        cwd,
        paths,
        home,
        trusted,
        agent_trusted,
        permissions,
        loaded,
        explicit_mode,
        inbox,
        prompts,
        bot_host: options.bot_host.clone(),
        bot_session_file: std::sync::Mutex::new(None),
    })
}

async fn resolve_locations(
    options: &Options,
    open: &Open,
    cancel: &CancellationToken,
) -> Result<(PathBuf, PathBuf, ConfigPaths, PathBuf), Failure> {
    match open {
        Open::Args => {
            let opts = options.clone();
            tokio::task::spawn_blocking(move || locations(&opts))
                .await
                .map_err(runtime_error)?
        }
        Open::New(cwd) => {
            let (cwd, explicit_home) = (cwd.clone(), options.home.clone());
            tokio::task::spawn_blocking(move || locations_with_home(cwd, explicit_home.as_deref()))
                .await
                .map_err(runtime_error)?
        }
        Open::Path(path) => {
            let (path, header_cancel, explicit_home) =
                (path.clone(), cancel.clone(), options.home.clone());
            tokio::task::spawn_blocking(move || {
                let cwd = SessionStore::open_read_only(&path, &header_cancel)
                    .map(|store| store.header().cwd.clone())
                    .map_err(runtime_error)?;
                locations_with_home(cwd, explicit_home.as_deref())
            })
            .await
            .map_err(runtime_error)?
        }
    }
}

async fn resolve_trust(
    home: &Path,
    cwd: &Path,
    project_config: bool,
    cancel: &CancellationToken,
    warnings: &mut Vec<String>,
) -> Result<(bool, bool), Failure> {
    let trust_home = home.to_path_buf();
    let trust_cwd = cwd.to_path_buf();
    let trust_cancel = cancel.clone();
    let (trusted, agent_trusted, allow_dir) = tokio::task::spawn_blocking(move || {
        let trust_target = crate::trust::effective_cwd(&trust_home, &trust_cwd);
        let requires_trust =
            project_config || crate::trust::has_project_resources(&trust_cwd, &trust_home);
        let allowed = TrustStore::new(&trust_home)
            .get(&trust_target, &trust_cancel)
            .map_err(config_error)?
            == Some(true);
        Ok::<_, Failure>((!requires_trust || allowed, allowed, trust_target))
    })
    .await
    .map_err(runtime_error)??;
    if !trusted {
        warnings.push(format!(
            "trust: skipping untrusted project content in {}; use chui trust --cwd {} allow",
            cwd.display(),
            allow_dir.display()
        ));
    }
    Ok((trusted, agent_trusted))
}

fn build_permissions(
    cwd: &Path,
    home: &Path,
    paths: &ConfigPaths,
    trusted: bool,
    interactive: bool,
    approval: Option<&str>,
    interactions: &Interactions,
) -> PermissionsModule {
    let user_home = tiechui_config::user_home().unwrap_or_else(|| home.to_path_buf());
    let permissions = if interactive {
        PermissionsModule::with_requester(
            cwd.to_path_buf(),
            user_home,
            Arc::new(Requester(interactions.clone())),
        )
    } else {
        let policy = if approval == Some("deny") {
            tiechui_module_permissions::HeadlessPolicy::Deny
        } else {
            tiechui_module_permissions::HeadlessPolicy::Unavailable
        };
        PermissionsModule::headless(cwd.to_path_buf(), user_home, policy)
    };
    permissions.with_sources(&paths.user, paths.project.as_deref(), trusted)
}

fn load_config(
    paths: &ConfigPaths,
    trusted: bool,
    options: &Options,
    permissions: &PermissionsModule,
    warnings: &mut Vec<String>,
) -> Result<LoadedConfig, Failure> {
    let mandatory = if permissions.mandatory() {
        vec![permissions.id()]
    } else {
        vec![]
    };
    let mut cli = toml::Table::new();
    for (key, value) in [("model", &options.model), ("thinking", &options.thinking)] {
        if let Some(value) = value {
            cli.insert(key.into(), toml::Value::String(value.clone()));
        }
    }
    let loaded = tiechui_config::load_with_mandatory_modules(paths, trusted, &cli, &mandatory)
        .map_err(config_error)?;
    for diagnostic in &loaded.diagnostics {
        if diagnostic.reason != IgnoredReason::UntrustedProject {
            warnings.push(format!(
                "config: {}: {}: {:?}",
                diagnostic.file.display(),
                diagnostic.key,
                diagnostic.reason
            ));
        }
    }
    Ok(loaded)
}

async fn assemble_core_registry(
    env: &EnvironmentStage,
    interactive: bool,
    schedules: &tiechui_module_loop::Schedules,
    guard: &mut StartupGuard,
    registry_slot: &mut Option<Registry>,
    warnings: &mut Vec<String>,
) -> Result<(), Failure> {
    let cancel = guard.token();
    let plugins = crate::plugins::discovered(
        &env.cwd,
        &env.home,
        env.trusted,
        &env.loaded.config,
        &cancel,
        warnings,
    )
    .map_err(config_error)?;
    let registry = plugins.registry(&env.loaded.config).map_err(config_error)?;
    *registry_slot = Some(registry);
    start_plugin_extensions(env, &plugins, interactive, guard, registry_slot).await?;
    let registry = registry_slot
        .as_mut()
        .ok_or_else(|| runtime_error("missing prepared registry"))?;
    let hooks = load_hooks_module(env, registry, &cancel, warnings)?;
    register_builtin_modules(env, &hooks, interactive, schedules, registry)
}

async fn start_plugin_extensions(
    env: &EnvironmentStage,
    plugins: &tiechui_module_plugins::Plugins,
    interactive: bool,
    guard: &mut StartupGuard,
    registry_slot: &mut Option<Registry>,
) -> Result<(), Failure> {
    let cancel = guard.token();
    for plugin in &plugins.plugins {
        check_stage_cancel(&cancel)?;
        let host =
            interactive.then(|| env.prompts.clone() as Arc<dyn tiechui_module_plugins::PluginHost>);
        let Some(extension) =
            Extension::start(plugin, &env.home, env.agent_trusted, host, cancel.clone())
        else {
            continue;
        };
        guard.track_extension(extension.clone());
        let registry = registry_slot
            .as_mut()
            .ok_or_else(|| runtime_error("missing prepared registry"))?;
        extension
            .register(registry, &env.loaded.config)
            .map_err(runtime_error)?;
        if !interactive {
            extension.wait_for_startup(cancel.clone()).await;
            check_stage_cancel(&cancel)?;
        }
    }
    Ok(())
}

fn load_hooks_module(
    env: &EnvironmentStage,
    registry: &Registry,
    cancel: &CancellationToken,
    warnings: &mut Vec<String>,
) -> Result<tiechui_module_hooks::HooksModule, Failure> {
    let hooks = tiechui_module_hooks::HooksModule::load_with_sources(
        &env.cwd,
        &env.home,
        env.trusted,
        env.permissions.mode(),
        registry.hook_sources(),
        cancel,
    )
    .map_err(config_error)?;
    for diagnostic in &hooks.diagnostics {
        warnings.push(format!("hooks: {diagnostic}"));
    }
    Ok(hooks)
}

fn register_builtin_modules(
    env: &EnvironmentStage,
    hooks: &tiechui_module_hooks::HooksModule,
    interactive: bool,
    schedules: &tiechui_module_loop::Schedules,
    registry: &mut Registry,
) -> Result<(), Failure> {
    let ask = tiechui_module_ask::AskModule(
        interactive.then(|| env.prompts.clone() as Arc<dyn tiechui_module_ask::QuestionRequester>),
    );
    let rewind = tiechui_module_rewind::RewindModule {
        directory: env.home.join("state/rewind"),
    };
    let compaction = tiechui_module_compaction::CompactionModule;
    let scheduled = tiechui_module_loop::LoopModule {
        schedule: interactive,
        root: env.trusted.then(|| {
            env.cwd
                .ancestors()
                .find(|dir| dir.join(".git").exists())
                .unwrap_or(&env.cwd)
                .to_owned()
        }),
        schedules: schedules.clone(),
    };
    if env.bot_host.is_some() {
        crate::bot::register_bot_approval_interceptor(registry);
    }
    let modules: [&dyn Module; 13] = [
        &compaction,
        &tiechui_module_btw::BtwModule,
        &tiechui_module_goal::GoalModule,
        &scheduled,
        &rewind,
        &tiechui_module_context::ContextModule,
        &tiechui_module_tool_search::ToolSearchModule,
        &tiechui_module_ptc::PtcModule,
        &ask,
        &tiechui_module_exec::ExecModule { background: true },
        &tiechui_module_editing::EditingModule,
        hooks,
        &env.permissions,
    ];
    for module in modules {
        let enabled = env
            .loaded
            .config
            .modules
            .get(module.id())
            .copied()
            .unwrap_or_else(|| module.default_enabled());
        if enabled {
            module
                .register(registry, &env.loaded.config)
                .map_err(runtime_error)?;
        }
    }
    Ok(())
}

async fn open_and_resolve_session(
    env: &EnvironmentStage,
    options: &Options,
    open: &Open,
    cancel: &CancellationToken,
    warnings: &mut Vec<String>,
) -> Result<SessionStage, Failure> {
    let resume = match open {
        Open::Args => options.resume.clone(),
        _ => None,
    };
    let session = match open {
        Open::Path(path) => Some(path.clone()),
        _ => None,
    };
    let (home, cwd, session_cwd, explicit_mode, storage_cancel) = (
        env.home.clone(),
        env.cwd.clone(),
        env.given.clone(),
        env.explicit_mode,
        cancel.clone(),
    );
    let (store, stored_mode) = tokio::task::spawn_blocking(move || {
        open_session_store(
            &home,
            &cwd,
            &session_cwd,
            session.as_deref(),
            resume.as_deref(),
            explicit_mode,
            &storage_cancel,
        )
    })
    .await
    .map_err(runtime_error)??;
    env.permissions.mode().set(
        env.explicit_mode
            .or(stored_mode)
            .or(env.loaded.config.permissions.mode)
            .unwrap_or_default(),
    );
    let given = store.header().cwd.clone();
    for diagnostic in store.diagnostics() {
        warnings.push(format!(
            "session: line {}: {}",
            diagnostic.line, diagnostic.message
        ));
    }
    let model = resolve_session_model(&store, env, options, open)?;
    let provider = build_primary_provider(&model, env)?;
    Ok(SessionStage {
        store,
        given,
        model,
        provider,
    })
}

fn resolve_session_model(
    store: &SessionStore,
    env: &EnvironmentStage,
    options: &Options,
    open: &Open,
) -> Result<ModelRef, Failure> {
    let saved = store
        .path_to_root(store.current_leaf().unwrap_or(&store.header().id))
        .map_err(runtime_error)?
        .into_iter()
        .rev()
        .find_map(|entry| match &entry.kind {
            EntryKind::ModelChange { model } => Some(model.clone()),
            _ => None,
        });
    let configured = env
        .loaded
        .config
        .model
        .as_deref()
        .map(parse_model)
        .transpose()?;
    // The command line's model replaces a resumed session's own only at startup.
    let model = if matches!(open, Open::Args) && options.model.is_some() {
        configured
    } else {
        saved.or(configured)
    };
    model.ok_or_else(|| {
        config_error("set model in config.toml, use --model <provider>/<id>, or run chui setup")
    })
}

fn build_primary_provider(
    model: &ModelRef,
    env: &EnvironmentStage,
) -> Result<Box<dyn ModelProvider>, Failure> {
    let provider_config = env
        .loaded
        .config
        .providers
        .get(&model.provider)
        .ok_or_else(|| config_error(format!("unknown provider {}", model.provider)))?;
    let provider = tiechui_providers::from_config(
        &model.provider,
        provider_config,
        &env.loaded.config.network,
    )
    .map_err(config_error)?;
    if provider.capabilities(&model.model).context_window == 0 {
        return Err(config_error(format!("unknown model {}", model.model.0)));
    }
    Ok(provider)
}

async fn attach_runtime_modules(
    env: &EnvironmentStage,
    store: &mut SessionStore,
    interactive: bool,
    guard: &mut StartupGuard,
    registry_slot: &mut Option<Registry>,
    warnings: &mut Vec<String>,
) -> Result<Option<PromptsModule>, Failure> {
    let cancel = guard.token();
    let mcp = start_mcp_module(env, interactive, guard, registry_slot).await?;
    {
        let registry = registry_slot
            .as_mut()
            .ok_or_else(|| runtime_error("missing prepared registry"))?;
        register_subagents(
            env,
            store.header().id.as_str(),
            interactive,
            mcp,
            guard,
            registry,
        )?;
        registry
            .register_context_provider(Arc::new(StaticContext(vec![BASE_SYSTEM_PROMPT.into()])));
    }
    load_and_register_skills(env, &cancel, registry_slot, warnings).await?;
    let prompts = load_prompts_module(env, warnings).await?;
    let registry = registry_slot
        .as_mut()
        .ok_or_else(|| runtime_error("missing prepared registry"))?;
    register_bot_context_provider(env, registry, warnings).await?;
    load_and_register_context_files(env, store, registry, &cancel, warnings).await?;
    Ok(prompts)
}

async fn start_mcp_module(
    env: &EnvironmentStage,
    interactive: bool,
    guard: &mut StartupGuard,
    registry_slot: &mut Option<Registry>,
) -> Result<Option<McpModule>, Failure> {
    if env.loaded.config.modules.get("mcp") == Some(&false) {
        return Ok(None);
    }
    let cancel = guard.token();
    let elicitation: Arc<dyn tiechui_module_mcp::ElicitationHandler> = if interactive {
        env.prompts.clone()
    } else {
        Arc::new(DeclineElicitation)
    };
    let registry = registry_slot
        .as_mut()
        .ok_or_else(|| runtime_error("missing prepared registry"))?;
    let mcp = McpModule::from_config_async(
        &env.loaded.config,
        registry.mcp_sources(),
        &env.cwd,
        env.paths.project.as_deref(),
        env.trusted,
        cancel.clone(),
        elicitation,
        Some(&env.home),
    )
    .await;
    guard.track_mcp(mcp.clone());
    mcp.register(registry, &env.loaded.config)
        .map_err(runtime_error)?;
    if !interactive && mcp.has_starting() {
        // Bound the handshake grace so a slow local server cannot stall the first turn.
        let _ = tokio::time::timeout(MCP_STARTUP_GRACE, mcp.wait_for_startup(cancel.clone())).await;
        check_stage_cancel(&cancel)?;
    }
    Ok(Some(mcp))
}

fn bind_bot_session(
    env: &EnvironmentStage,
    session_id: &str,
    guard: &mut StartupGuard,
) -> Result<Option<PathBuf>, Failure> {
    let Some(host_ref) = &env.bot_host else {
        return Ok(None);
    };
    let Some(binding) = host_ref
        .0
        .issue_session_file(session_id, &env.cwd)
        .map_err(runtime_error)?
    else {
        return Ok(None);
    };
    guard.set_bot_lease(binding.lease);
    Ok(Some(binding.file_path))
}

fn register_subagents(
    env: &EnvironmentStage,
    session_id: &str,
    interactive: bool,
    mcp: Option<McpModule>,
    guard: &mut StartupGuard,
    registry: &mut Registry,
) -> Result<(), Failure> {
    let bot_session_file = bind_bot_session(env, session_id, guard)?;
    *env.bot_session_file
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = bot_session_file.clone();
    let confirmation = interactive
        .then(|| env.prompts.clone() as Arc<dyn tiechui_module_subagents::ProjectConfirmation>);
    crate::subagents::register(
        registry,
        crate::subagents::Children {
            home: env.home.clone(),
            trusted: env.agent_trusted,
            config: env.loaded.config.clone(),
            permissions: env.permissions.clone(),
            rewind: env.home.join("state/rewind"),
            mcp,
            bot_session_file,
        },
        env.home.clone(),
        env.agent_trusted,
        confirmation,
    )
    .map_err(runtime_error)
}

async fn load_and_register_skills(
    env: &EnvironmentStage,
    cancel: &CancellationToken,
    registry_slot: &mut Option<Registry>,
    warnings: &mut Vec<String>,
) -> Result<(), Failure> {
    if env.loaded.config.modules.get("skills") == Some(&false) {
        return Ok(());
    }
    let registry = registry_slot
        .take()
        .ok_or_else(|| runtime_error("missing prepared registry"))?;
    let (skills_cwd, skills_home, trusted, skills_cancel) = (
        env.cwd.clone(),
        env.home.clone(),
        env.trusted,
        cancel.clone(),
    );
    let (mut registry, skills) = tokio::task::spawn_blocking(move || {
        let skills = crate::skills::load(
            &skills_cwd,
            &skills_home,
            trusted,
            &registry,
            &skills_cancel,
        )
        .map_err(runtime_error)?;
        Ok::<_, Failure>((registry, skills))
    })
    .await
    .map_err(runtime_error)??;
    for diagnostic in &skills.diagnostics {
        warnings.push(format!(
            "skills: {}: {}",
            diagnostic.path.display(),
            diagnostic.message
        ));
    }
    skills
        .register(&mut registry, &env.loaded.config)
        .map_err(runtime_error)?;
    *registry_slot = Some(registry);
    Ok(())
}

async fn load_prompts_module(
    env: &EnvironmentStage,
    warnings: &mut Vec<String>,
) -> Result<Option<PromptsModule>, Failure> {
    if env.loaded.config.modules.get("prompts") == Some(&false) {
        return Ok(None);
    }
    let (cwd, home, trusted) = (env.cwd.clone(), env.home.clone(), env.trusted);
    let prompts = tokio::task::spawn_blocking(move || PromptsModule::load(&cwd, &home, trusted))
        .await
        .map_err(runtime_error)?;
    warnings.extend(prompts.warnings.iter().map(|w| format!("prompts: {w}")));
    Ok(Some(prompts))
}

#[cfg(feature = "workspace")]
struct BotContextProvider {
    home: PathBuf,
    ctx: tiechui_workspace::BotPromptContext,
}

#[cfg(feature = "workspace")]
#[tiechui_plugin_api::async_trait]
impl tiechui_plugin_api::ContextProvider for BotContextProvider {
    fn describe(&self, fragments: &[String]) -> Vec<tiechui_plugin_api::PromptFragment> {
        fragments
            .iter()
            .map(|text| describe_bot_fragment(&self.ctx, text))
            .collect()
    }

    async fn fragments(
        &self,
        _: &tiechui_plugin_api::TurnInput,
        cancel: CancellationToken,
    ) -> Result<Vec<String>, tiechui_plugin_api::ToolError> {
        if cancel.is_cancelled() {
            return Err(tiechui_plugin_api::ToolError("Operation aborted".into()));
        }
        let home = self.home.clone();
        let projects =
            tokio::task::spawn_blocking(move || tiechui_workspace::load_bot_projects(&home))
                .await
                .ok()
                .and_then(Result::ok);
        let mut out = match projects {
            Some(list) => self.ctx.render_fragments_with_projects(&list),
            None => self.ctx.render_fragments(),
        };
        out.push(tiechui_workspace::render_bot_items_guidelines(
            &self.ctx.bot_name,
        ));
        Ok(out)
    }
}

#[cfg(feature = "workspace")]
fn describe_bot_fragment(
    ctx: &tiechui_workspace::BotPromptContext,
    text: &str,
) -> tiechui_plugin_api::PromptFragment {
    if text.starts_with("<bot_items_guidelines") {
        return tiechui_plugin_api::PromptFragment {
            label: "bot_items_guidelines".into(),
            category: "Instructions".into(),
            source: "bot-context".into(),
            text: text.to_owned(),
            references: Vec::new(),
        };
    }
    if text.starts_with("<bot_soul") {
        let references = ctx
            .soul
            .as_ref()
            .map(|s| vec![(ctx.soul_path.display().to_string(), s.clone())])
            .unwrap_or_default();
        return tiechui_plugin_api::PromptFragment {
            label: "bot_soul".into(),
            category: "Instructions".into(),
            source: "bot-context".into(),
            text: text.to_owned(),
            references,
        };
    }
    if text.starts_with("<bot_projects") {
        return tiechui_plugin_api::PromptFragment {
            label: "bot_projects".into(),
            category: "Instructions".into(),
            source: "bot-context".into(),
            text: text.to_owned(),
            references: vec![(ctx.projects_path.display().to_string(), text.to_owned())],
        };
    }
    let references = ctx
        .memory_full
        .as_ref()
        .map(|m| vec![(ctx.memory_path.display().to_string(), m.clone())])
        .unwrap_or_default();
    tiechui_plugin_api::PromptFragment {
        label: "bot_memory".into(),
        category: "Instructions".into(),
        source: "bot-context".into(),
        text: text.to_owned(),
        references,
    }
}

fn attach_bot_tools(env: &EnvironmentStage, registry: &mut Registry) -> Result<(), Failure> {
    let file = env
        .bot_session_file
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    if let (Some(host_ref), Some(session_file)) = (&env.bot_host, file.as_deref()) {
        crate::bot::register_native_bot_tools(registry, host_ref.0.clone(), session_file)
            .map_err(runtime_error)?;
    }
    Ok(())
}

async fn register_bot_context_provider(
    env: &EnvironmentStage,
    registry: &mut Registry,
    warnings: &mut Vec<String>,
) -> Result<(), Failure> {
    attach_bot_tools(env, registry)?;
    #[cfg(not(feature = "workspace"))]
    {
        let _ = warnings;
        Ok(())
    }
    #[cfg(feature = "workspace")]
    {
        let (home, cwd) = (env.home.clone(), env.cwd.clone());
        let loaded = tokio::task::spawn_blocking(move || {
            tiechui_workspace::load_bot_prompt_context(&home, &cwd)
        })
        .await
        .map_err(runtime_error)?;
        match loaded {
            Ok(Some(ctx)) => {
                registry.register_context_provider(Arc::new(BotContextProvider {
                    home: env.home.clone(),
                    ctx,
                }));
            }
            Ok(None) => {}
            Err(err) => warnings.push(format!("bot-context: {}", err.0)),
        }
        Ok(())
    }
}

async fn load_and_register_context_files(
    env: &EnvironmentStage,
    store: &mut SessionStore,
    registry: &mut Registry,
    cancel: &CancellationToken,
    warnings: &mut Vec<String>,
) -> Result<(), Failure> {
    if env.loaded.config.modules.get("context-files") == Some(&false) {
        return Ok(());
    }
    let last_recorded = last_recorded_context_files(store)?;
    let (cwd, home, context_cancel) = (
        env.context_files_cwd.clone(),
        env.home.clone(),
        cancel.clone(),
    );
    let (context, diagnostics) = tokio::task::spawn_blocking(move || {
        ContextFilesModule::load(&cwd, &home, &context_cancel).map_err(runtime_error)
    })
    .await
    .map_err(runtime_error)??;
    let audit = context.entry_data();
    if last_recorded.as_ref() != Some(&audit) {
        let entry = EntryKind::Custom {
            kind: tiechui_module_context_files::ENTRY_KIND.into(),
            data: audit,
        };
        store.append(entry, cancel).map_err(runtime_error)?;
    }
    for diagnostic in diagnostics {
        warnings.push(format!(
            "context: {}: {}",
            diagnostic.path.display(),
            diagnostic.message
        ));
    }
    context
        .register(registry, &env.loaded.config)
        .map_err(runtime_error)
}

fn last_recorded_context_files(store: &SessionStore) -> Result<Option<serde_json::Value>, Failure> {
    let leaf = store.current_leaf().unwrap_or(&store.header().id);
    Ok(store
        .path_to_root(leaf)
        .map_err(runtime_error)?
        .into_iter()
        .rev()
        .find_map(|entry| match &entry.kind {
            EntryKind::Custom { kind, data }
                if kind == tiechui_module_context_files::ENTRY_KIND =>
            {
                Some(data.clone())
            }
            _ => None,
        }))
}

#[allow(clippy::too_many_arguments)]
fn finalize_session(
    env: EnvironmentStage,
    mut registry: Registry,
    session: SessionStage,
    prompts: Option<PromptsModule>,
    epoch: SessionEpoch,
    interactive: bool,
    cancel: CancellationToken,
    bot_lease: Option<Arc<dyn crate::bot::BotCredentialHandle>>,
    warnings: &mut Vec<String>,
) -> Result<Prepared, Failure> {
    let providers = build_provider_map(&session.model, session.provider, &env.loaded, warnings);
    register_status_command(&env.paths, &env.loaded, warnings, &mut registry);
    if let Some(prompts) = prompts {
        prompts
            .register(&mut registry, &env.loaded.config)
            .map_err(runtime_error)?;
    }
    let tui = env.loaded.config.tui.clone();
    let path = session.store.path().to_owned();
    let id = session.store.header().id.clone();
    let retry_config = &env.loaded.config.retry;
    let handle = SessionActor::spawn(
        session.store,
        SessionConfig {
            compaction: env.loaded.config.compaction.clone(),
            session: env.loaded.config.session.clone(),
            model: session.model,
            thinking: env.loaded.config.thinking.and_then(reasoning),
            providers,
            registry,
            retry: Arc::new(BoundedRetry {
                max_retries: if retry_config.enabled {
                    retry_config.max_retries
                } else {
                    0
                },
                initial_delay: Duration::from_millis(retry_config.base_delay_ms),
                max_delay: Duration::from_millis(retry_config.max_delay_ms),
            }),
            interactions: interactive.then_some(env.inbox),
            epoch,
            short_cache: false,
        },
        cancel,
    );
    Ok(Prepared {
        handle,
        subprocesses: SessionSubprocesses::default(),
        id,
        tui,
        cwd: session.given,
        path,
        bot_lease,
    })
}

fn build_provider_map(
    primary_model: &ModelRef,
    primary_provider: Box<dyn ModelProvider>,
    loaded: &LoadedConfig,
    warnings: &mut Vec<String>,
) -> BTreeMap<String, Arc<dyn ModelProvider>> {
    let mut providers: BTreeMap<String, Arc<dyn ModelProvider>> =
        BTreeMap::from([(primary_model.provider.clone(), Arc::from(primary_provider))]);
    for (name, config) in &loaded.config.providers {
        if providers.contains_key(name) {
            continue;
        }
        match tiechui_providers::from_config(name, config, &loaded.config.network) {
            Ok(provider) => {
                providers.insert(name.clone(), Arc::from(provider));
            }
            // Providers without a usable key stay out of the model list.
            Err(error) if error.kind == ErrorKind::Auth => {}
            Err(error) => warnings.push(format!("providers.toml: {name}: {error}")),
        }
    }
    providers
}

fn register_status_command(
    paths: &ConfigPaths,
    loaded: &LoadedConfig,
    warnings: &[String],
    registry: &mut Registry,
) {
    let mut status = vec![
        format!("User config: {}", paths.user.display()),
        format!(
            "Project config: {}",
            paths
                .project
                .as_ref()
                .map_or_else(|| "none".into(), |p| p.display().to_string())
        ),
    ];
    for name in BUILTIN_STATUS_MODULES {
        let state = if loaded.config.modules.get(name) == Some(&false) {
            "disabled"
        } else {
            "active"
        };
        status.push(format!("{name}: {state}"));
    }
    status.extend(registry.module_states().iter().map(|(name, enabled)| {
        format!("{name}: {}", if *enabled { "active" } else { "disabled" })
    }));
    status.extend(warnings.iter().cloned());
    let sources = registry
        .commands()
        .iter()
        .filter(|c| c.info().name == "mcp")
        .cloned()
        .collect();
    registry.register_command(Arc::new(crate::diagnostics::Status {
        text: status.join("\n"),
        sources,
    }));
}

fn explicit_permission_mode(mode: Option<&str>, approval: Option<&str>) -> Option<PermissionMode> {
    match mode {
        Some("auto") => Some(PermissionMode::Auto),
        Some("yolo") => Some(PermissionMode::Yolo),
        Some(_) => Some(PermissionMode::Rules),
        None => (approval == Some("yolo")).then_some(PermissionMode::Yolo),
    }
}

fn permission_mode_from_str(mode: &str) -> PermissionMode {
    match mode {
        "auto" => PermissionMode::Auto,
        "yolo" => PermissionMode::Yolo,
        _ => PermissionMode::Rules,
    }
}

fn permission_mode_str(mode: PermissionMode) -> &'static str {
    match mode {
        PermissionMode::Rules => "rules",
        PermissionMode::Auto => "auto",
        PermissionMode::Yolo => "yolo",
    }
}

fn load_session_store(
    home: &Path,
    cwd: &Path,
    session_cwd: &Path,
    session: Option<&Path>,
    resume: Option<&str>,
    cancel: &CancellationToken,
) -> Result<SessionStore, Failure> {
    if let Some(path) = session {
        return SessionStore::open(path, cancel).map_err(runtime_error);
    }
    if let Some(id) = resume {
        let sessions = tiechui_session::list(home, cwd, cancel).map_err(runtime_error)?;
        let session = sessions
            .sessions
            .into_iter()
            .find(|session| session.header.id == id)
            .ok_or_else(|| config_error(format!("unknown session {id} for {}", cwd.display())))?;
        return SessionStore::open(&session.path, cancel).map_err(runtime_error);
    }
    SessionStore::create(home, session_cwd, cancel).map_err(runtime_error)
}

fn sync_permission_mode(
    store: &mut SessionStore,
    explicit_mode: Option<PermissionMode>,
    cancel: &CancellationToken,
) -> Result<Option<PermissionMode>, Failure> {
    let stored_mode = tiechui_session::stored_permission_mode(store).map(permission_mode_from_str);
    if let Some(mode) = explicit_mode
        && stored_mode != Some(mode)
        && let Some(entry) = tiechui_session::permission_mode_entry(permission_mode_str(mode))
    {
        store.append(entry, cancel).map_err(runtime_error)?;
    }
    Ok(stored_mode)
}

fn open_session_store(
    home: &Path,
    cwd: &Path,
    session_cwd: &Path,
    session: Option<&Path>,
    resume: Option<&str>,
    explicit_mode: Option<PermissionMode>,
    cancel: &CancellationToken,
) -> Result<(SessionStore, Option<PermissionMode>), Failure> {
    let mut store = load_session_store(home, cwd, session_cwd, session, resume, cancel)?;
    let stored_mode = sync_permission_mode(&mut store, explicit_mode, cancel)?;
    Ok((store, stored_mode))
}

fn reasoning(level: tiechui_config::ThinkingLevel) -> Option<ReasoningLevel> {
    use tiechui_config::ThinkingLevel as L;
    match level {
        L::Off => None,
        L::Minimal => Some(ReasoningLevel::Minimal),
        L::Low => Some(ReasoningLevel::Low),
        L::Medium => Some(ReasoningLevel::Medium),
        L::High => Some(ReasoningLevel::High),
        L::Xhigh => Some(ReasoningLevel::Xhigh),
        L::Max => Some(ReasoningLevel::Max),
    }
}

#[cfg(all(test, unix))]
mod tests {
    #![allow(clippy::unwrap_used)]

    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    use serde_json::json;
    use tiechui_module_loop::Schedules;

    use super::*;

    const PLUGIN_SCRIPT: &str = r#"#!/usr/bin/env python3
import json, os, sys, time
with open(sys.argv[1], "w") as f:
    f.write(str(os.getpid()))
for line in sys.stdin:
    msg = json.loads(line)
    if msg.get("method") == "initialize":
        resp = {"jsonrpc": "2.0", "id": msg["id"], "result": msg.get("params", {})}
        sys.stdout.write(json.dumps(resp) + "\n")
        sys.stdout.flush()
        break
time.sleep(60)
"#;

    const MCP_SCRIPT: &str = r#"#!/usr/bin/env python3
import json, os, sys, time
after = len(sys.argv) > 2 and sys.argv[2] == "after"
if not after:
    with open(sys.argv[1], "w") as f:
        f.write(str(os.getpid()))
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method")
    if method == "initialize":
        result = {
            "protocolVersion": "2025-03-26",
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "leak-mcp", "version": "1"},
        }
        sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": msg["id"], "result": result}) + "\n")
        sys.stdout.flush()
    elif method == "tools/list":
        sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": msg["id"], "result": {"tools": []}}) + "\n")
        sys.stdout.flush()
        if after:
            with open(sys.argv[1], "w") as f:
                f.write(str(os.getpid()))
        break
time.sleep(60)
"#;

    fn write_executable(path: &Path, body: &str) {
        fs::write(path, body).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }

    fn install_authorized_plugin(home: &Path, pid_file: &Path) {
        let root = home.join("plugins/leak-plugin");
        fs::create_dir_all(root.join(".tiechui-plugin")).unwrap();
        let root = root.canonicalize().unwrap();
        write_executable(&root.join("server.py"), PLUGIN_SCRIPT);
        fs::write(
            root.join(".tiechui-plugin/plugin.json"),
            json!({
                "name": "leak-plugin",
                "tiechui": { "apiVersion": 1 },
                "extension": {
                    "command": "server.py",
                    "args": [pid_file.to_string_lossy()],
                    "capabilities": [],
                    "contributions": {}
                }
            })
            .to_string(),
        )
        .unwrap();
        let cancel = CancellationToken::new();
        let hash = tiechui_module_plugins::content_hash(&root, &cancel).unwrap();
        fs::create_dir_all(home.join("plugin-grants")).unwrap();
        fs::write(
            home.join("plugin-grants/leak-plugin.json"),
            json!({
                "plugin": "leak-plugin",
                "root": root,
                "hash": hash,
                "capabilities": []
            })
            .to_string(),
        )
        .unwrap();
    }

    fn setup_fixture(temp: &Path) -> (PathBuf, PathBuf) {
        let home = temp.join("home");
        let cwd = temp.join("work");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&cwd).unwrap();
        let canonical = cwd.canonicalize().unwrap();
        TrustStore::new(&home)
            .set(&canonical, Some(true), &CancellationToken::new())
            .unwrap();
        (home, canonical)
    }

    fn write_valid_provider(home: &Path) {
        fs::write(
            home.join("providers.toml"),
            "[fixture]\nwire = 'anthropic-messages'\nbase_url = 'http://127.0.0.1:9'\napi_key_env = 'PATH'\nmodels = [{id = 'model', context_window = 200000, max_output = 4096}]\n",
        )
        .unwrap();
    }

    fn read_pid(path: &Path) -> i32 {
        fs::read_to_string(path)
            .unwrap_or_else(|e| panic!("expected pid file {}: {e}", path.display()))
            .trim()
            .parse()
            .unwrap()
    }

    fn process_gone(pid: i32) -> bool {
        (unsafe { libc::kill(pid, 0) } == -1)
            && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
    }

    async fn assert_pid_terminated(pid: i32, label: &str) {
        let deadline = Duration::from_secs(5);
        let gone = tokio::time::timeout(deadline, async {
            while !process_gone(pid) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
        if gone.is_err() {
            let ps = std::process::Command::new("ps")
                .args([
                    "-o",
                    "pid=,ppid=,pgid=,stat=,command=",
                    "-p",
                    &pid.to_string(),
                ])
                .output()
                .ok()
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
                .unwrap_or_default();
            panic!("{label} subprocess pid {pid} leaked (ps: {ps})");
        }
    }

    #[tokio::test]
    async fn prepare_failure_after_plugin_start_terminates_plugin_subprocess() {
        let temp = tempfile::tempdir().unwrap();
        let (home, cwd) = setup_fixture(temp.path());
        let plugin_pid_file = temp.path().join("plugin.pid");
        install_authorized_plugin(&home, &plugin_pid_file);

        let options = Options {
            home: Some(home),
            cwd: Some(cwd),
            model: Some("missing-provider/model".into()),
            ..Options::default()
        };
        let mut warnings = Vec::new();
        let schedules = Schedules::default();
        let err = run(
            &options,
            CancellationToken::new(),
            false,
            Open::Args,
            SessionEpoch(0),
            &schedules,
            &mut warnings,
        )
        .await
        .err()
        .expect("prepare must fail on unknown provider");
        assert_eq!(err.0, 2);
        assert!(err.1.contains("unknown provider"), "{}", err.1);

        let plugin_pid = read_pid(&plugin_pid_file);
        assert_pid_terminated(plugin_pid, "plugin").await;
    }

    #[tokio::test]
    async fn prepare_failure_after_plugin_and_mcp_start_terminates_all_subprocesses() {
        let temp = tempfile::tempdir().unwrap();
        let (home, cwd) = setup_fixture(temp.path());
        let plugin_pid_file = temp.path().join("plugin.pid");
        let mcp_pid_file = temp.path().join("mcp.pid");
        install_authorized_plugin(&home, &plugin_pid_file);

        let mcp_script = temp.path().join("mcp-server.py");
        write_executable(&mcp_script, MCP_SCRIPT);
        write_valid_provider(&home);
        fs::write(
            home.join("config.toml"),
            format!(
                "model = 'fixture/model'\n[mcp_servers.leak_mcp]\ncommand = '{}'\nargs = ['{}']\n",
                mcp_script.display(),
                mcp_pid_file.display()
            ),
        )
        .unwrap();

        let options = Options {
            home: Some(home),
            cwd: Some(cwd),
            ..Options::default()
        };
        let mut warnings = Vec::new();
        let schedules = Schedules::default();
        let input = AssemblyInput {
            options: &options,
            cancel: CancellationToken::new(),
            interactive: false,
            open: Open::Args,
            epoch: SessionEpoch(0),
            schedules: &schedules,
        };
        let err = run_with_hook(input, &mut warnings, async {
            wait_for_file(&mcp_pid_file).await;
            Err(config_error("injected post-mcp failure"))
        })
        .await
        .err()
        .expect("prepare must fail after runtime stage");
        assert_eq!(err.0, 2);
        assert!(err.1.contains("injected post-mcp failure"), "{}", err.1);

        let plugin_pid = read_pid(&plugin_pid_file);
        let mcp_pid = read_pid(&mcp_pid_file);
        assert_pid_terminated(plugin_pid, "plugin").await;
        assert_pid_terminated(mcp_pid, "mcp").await;
    }

    const SLOW_MCP_SCRIPT: &str = "#!/bin/sh\necho $$ > \"$1\"\nexec sleep 60\n";

    async fn wait_for_file(path: &Path) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while !path.exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {}", path.display()));
    }

    #[tokio::test]
    async fn track_mcp_reaps_already_ready_eager_server_without_spawning_cached_lazy_server() {
        let temp = tempfile::tempdir().unwrap();
        let (home, cwd) = setup_fixture(temp.path());
        let fast_script = temp.path().join("fast-mcp.py");
        let lazy_script = temp.path().join("lazy-mcp.py");
        let fast_pid_file = temp.path().join("fast.pid");
        let lazy_pid_file = temp.path().join("lazy.pid");
        write_executable(&fast_script, MCP_SCRIPT);
        write_executable(&lazy_script, MCP_SCRIPT);

        let lazy_def = tiechui_plugin_api::McpServerDefinition {
            name: "lazy_mcp".into(),
            config: tiechui_plugin_api::McpServerConfig {
                command: Some(lazy_script.display().to_string()),
                args: vec![lazy_pid_file.display().to_string(), "after".into()],
                ..Default::default()
            },
            origin: tiechui_plugin_api::McpOrigin::User(home.join("config.toml")),
        };
        let seed_cancel = CancellationToken::new();
        let seed = McpModule::start_with_profile(
            vec![lazy_def.clone()],
            &cwd,
            true,
            seed_cancel.clone(),
            Arc::new(DeclineElicitation),
            Some(&home),
            Default::default(),
        );
        wait_for_file(&lazy_pid_file).await;
        tokio::time::sleep(Duration::from_millis(30)).await;
        let seed_pid = read_pid(&lazy_pid_file);
        seed_cancel.cancel();
        seed.kill_live_subprocesses();
        assert_pid_terminated(seed_pid, "seed_lazy").await;
        fs::remove_file(&lazy_pid_file).unwrap();
        write_executable(&lazy_script, SLOW_MCP_SCRIPT);

        let fast_def = tiechui_plugin_api::McpServerDefinition {
            name: "fast_mcp".into(),
            config: tiechui_plugin_api::McpServerConfig {
                command: Some(fast_script.display().to_string()),
                args: vec![fast_pid_file.display().to_string(), "after".into()],
                ..Default::default()
            },
            origin: tiechui_plugin_api::McpOrigin::User(home.join("config.toml")),
        };
        let mut guard = StartupGuard::new(CancellationToken::new());
        let mcp = McpModule::start_with_profile(
            vec![fast_def, lazy_def],
            &cwd,
            true,
            guard.token(),
            Arc::new(DeclineElicitation),
            Some(&home),
            Default::default(),
        );
        wait_for_file(&fast_pid_file).await;
        tokio::time::timeout(Duration::from_secs(5), async {
            while mcp
                .statuses()
                .iter()
                .any(|s| s.name == "fast_mcp" && s.state != tiechui_module_mcp::ServerState::Ready)
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();

        let fast_pid = read_pid(&fast_pid_file);
        guard.track_mcp(mcp);
        let started = std::time::Instant::now();
        guard.teardown(None).await;
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "cached lazy server must not stall teardown"
        );
        assert!(
            !lazy_pid_file.exists(),
            "cached lazy server must stay unspawned"
        );
        assert_pid_terminated(fast_pid, "fast_mcp").await;
    }

    #[tokio::test]
    async fn prepare_cancelled_or_dropped_mid_flight_kills_plugin_and_fast_ready_mcp() {
        for drop_future in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let (home, cwd) = setup_fixture(temp.path());
            let plugin_pid_file = temp.path().join("plugin.pid");
            let fast_pid_file = temp.path().join("fast.pid");
            let slow_pid_file = temp.path().join("slow.pid");
            install_authorized_plugin(&home, &plugin_pid_file);

            let fast_script = temp.path().join("fast-mcp.py");
            let slow_script = temp.path().join("slow-mcp.py");
            write_executable(&fast_script, MCP_SCRIPT);
            write_executable(&slow_script, SLOW_MCP_SCRIPT);
            write_valid_provider(&home);
            fs::write(
                home.join("config.toml"),
                format!(
                    "model = 'fixture/model'\n[mcp_servers.fast_mcp]\ncommand = '{}'\nargs = ['{}', 'after']\n[mcp_servers.slow_mcp]\ncommand = '{}'\nargs = ['{}']\n",
                    fast_script.display(),
                    fast_pid_file.display(),
                    slow_script.display(),
                    slow_pid_file.display(),
                ),
            )
            .unwrap();

            let options = Options {
                home: Some(home),
                cwd: Some(cwd),
                ..Options::default()
            };
            let mut warnings = Vec::new();
            let schedules = Schedules::default();
            let cancel = CancellationToken::new();
            let input = AssemblyInput {
                options: &options,
                cancel: cancel.clone(),
                interactive: false,
                open: Open::Args,
                epoch: SessionEpoch(0),
                schedules: &schedules,
            };
            let hook_cancel = cancel.clone();
            let hook_plugin = plugin_pid_file.clone();
            let hook_fast = fast_pid_file.clone();
            let hook_slow = slow_pid_file.clone();
            let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
            let mut fut = Box::pin(run_with_hook(input, &mut warnings, async move {
                wait_for_file(&hook_plugin).await;
                wait_for_file(&hook_fast).await;
                wait_for_file(&hook_slow).await;
                tokio::time::sleep(Duration::from_millis(30)).await;
                let _ = ready_tx.send(());
                hook_cancel.cancelled().await;
                Err(runtime_error("session preparation cancelled"))
            }));

            tokio::select! {
                res = &mut fut => panic!("prepare finished unexpectedly: {:?}", res.err()),
                ready = ready_rx => ready.unwrap(),
            }

            let plugin_pid = read_pid(&plugin_pid_file);
            let fast_pid = read_pid(&fast_pid_file);
            let slow_pid = read_pid(&slow_pid_file);

            if drop_future {
                drop(fut);
            } else {
                cancel.cancel();
                assert!(fut.await.is_err());
            }

            assert_pid_terminated(plugin_pid, &format!("plugin(drop={drop_future})")).await;
            assert_pid_terminated(slow_pid, &format!("slow_mcp(drop={drop_future})")).await;
            assert_pid_terminated(fast_pid, &format!("fast_mcp(drop={drop_future})")).await;
        }
    }

    #[tokio::test]
    async fn startup_guard_drop_cancels_session_token_when_armed() {
        let root = CancellationToken::new();
        let token = {
            let guard = StartupGuard::new(root.child_token());
            let token = guard.token();
            assert!(!token.is_cancelled());
            token
        };
        assert!(token.is_cancelled());
        assert!(!root.is_cancelled());

        let token = {
            let mut guard = StartupGuard::new(root.child_token());
            let token = guard.token();
            let _ = guard.disarm();
            token
        };
        assert!(!token.is_cancelled());
    }
}
