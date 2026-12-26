use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use tiechui_config::{ConfigPaths, IgnoredReason, LoadedConfig, TrustStore};
use tiechui_core::{BoundedRetry, Inbox, Interactions, SessionActor, SessionConfig};
use tiechui_model::ReasoningLevel;
use tiechui_module_api::{Module, PermissionMode, Registry, StaticContext};
use tiechui_module_context_files::ContextFilesModule;
use tiechui_module_mcp::{DeclineElicitation, McpModule};
use tiechui_module_permissions::PermissionsModule;
use tiechui_module_prompts::PromptsModule;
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
const CONTEXT_FILES_LOAD_TIMEOUT: Duration = Duration::from_secs(10);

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
    mcp: Option<McpModule>,
}

#[derive(Clone)]
pub(crate) struct McpHotReload {
    pub mcp: McpModule,
    pub cwd: PathBuf,
    pub elicitation: Arc<dyn tiechui_module_mcp::ElicitationHandler>,
}

impl SessionSubprocesses {
    pub(crate) fn kill_now(&self) {
        if let Some(mcp) = &self.mcp {
            mcp.kill_live_subprocesses();
        }
    }

    pub(crate) async fn teardown(self) {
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
    task_host: Option<crate::task_cli::TaskHostRef>,
    session_host: Option<crate::session_tools::SessionHostRef>,
    runtimes: Arc<tiechui_runtime::Registry>,
}

struct SessionStage {
    store: SessionStore,
    visuals: Option<tiechui_session::SessionVisuals>,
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
    let (env, session, prompts, mcp_hot, subagents) =
        prepare_stages(&input, &stage_cancel, warnings, guard, registry_slot).await?;
    check_stage_cancel(&stage_cancel)?;
    after_runtime.await?;
    check_stage_cancel(&stage_cancel)?;
    let registry = registry_slot
        .take()
        .ok_or_else(|| runtime_error("missing prepared registry"))?;
    let bot_lease = guard.take_bot_lease();
    finalize_session(
        FinalizeSessionInput {
            env,
            registry,
            session,
            prompts,
            mcp_hot,
            subagents,
            epoch: input.epoch,
            interactive: input.interactive,
            cancel: input.cancel,
            bot_lease,
        },
        warnings,
    )
}

async fn prepare_stages(
    input: &AssemblyInput<'_>,
    stage_cancel: &CancellationToken,
    warnings: &mut Vec<String>,
    guard: &mut StartupGuard,
    registry_slot: &mut Option<Registry>,
) -> Result<
    (
        EnvironmentStage,
        SessionStage,
        Option<PromptsModule>,
        Option<McpHotReload>,
        Option<tiechui_module_subagents::SubagentsHandle>,
    ),
    Failure,
> {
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
    let (prompts, mcp_hot, subagents) = attach_runtime_modules(
        &env,
        &mut session,
        input.interactive,
        guard,
        registry_slot,
        warnings,
    )
    .await?;
    Ok((env, session, prompts, mcp_hot, subagents))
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
        task_host: options.task_host.clone(),
        session_host: options.session_host.clone(),
        runtimes: options
            .runtimes
            .as_ref()
            .map(|r| r.0.clone())
            .unwrap_or_else(|| {
                Arc::new(tiechui_runtime::Registry::builtin(
                    tiechui_runtime::Launch::from_env(),
                ))
            }),
    })
}

async fn resolve_locations(
    options: &Options,
    open: &Open,
    cancel: &CancellationToken,
) -> Result<(PathBuf, PathBuf, ConfigPaths, PathBuf), Failure> {
    match open {
        Open::Args => {
            let (opts, resume_cancel) = (options.clone(), cancel.clone());
            tokio::task::spawn_blocking(move || resolve_args_locations(&opts, &resume_cancel))
                .await
                .map_err(runtime_error)?
        }
        Open::New { cwd, .. } => {
            let (cwd, explicit_home) = (cwd.clone(), options.home.clone());
            tokio::task::spawn_blocking(move || locations_with_home(cwd, explicit_home.as_deref()))
                .await
                .map_err(runtime_error)?
        }
        Open::Path(path) => {
            let (path, explicit_home) = (path.clone(), options.home.clone());
            tokio::task::spawn_blocking(move || {
                let ro = SessionStore::open_read_only(&path, &CancellationToken::new())
                    .map_err(runtime_error)?;
                let runtime = tiechui_session::stored_runtime(&ro);
                reject_external_runtime(runtime.as_deref())?;
                let cwd = ro.header().cwd.clone();
                drop(ro);
                locations_with_home(cwd, explicit_home.as_deref())
            })
            .await
            .map_err(runtime_error)?
        }
    }
}

fn resolve_args_locations(
    options: &Options,
    cancel: &CancellationToken,
) -> Result<(PathBuf, PathBuf, ConfigPaths, PathBuf), Failure> {
    let (given, cwd, paths, home) = locations(options)?;
    let Some(id) = options.resume.as_deref().filter(|id| !id.is_empty()) else {
        return Ok((given, cwd, paths, home));
    };
    let session = find_resume_session(&home, &cwd, id, cancel)?;
    let ro = SessionStore::open_read_only(&session.path, cancel).map_err(runtime_error)?;
    let runtime = tiechui_session::stored_runtime(&ro);
    reject_external_runtime(runtime.as_deref())?;
    drop(ro);
    if same_dir(&session.header.cwd, &cwd) {
        return Ok((given, cwd, paths, home));
    }
    locations_with_home(session.header.cwd, options.home.as_deref())
}

fn same_dir(left: &Path, right: &Path) -> bool {
    match (left.canonicalize(), right.canonicalize()) {
        (Ok(left), Ok(right)) => left == right,
        _ => left == right,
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
    permissions
        .with_sources(&paths.user, paths.project.as_deref(), trusted)
        .with_tiechui_home(home.to_path_buf())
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
            warnings.push(format!("config: {diagnostic}"));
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
    let registry = registry_slot.insert(Registry::default());
    let hooks = load_hooks_module(env, &cancel, warnings)?;
    register_builtin_modules(env, &hooks, interactive, schedules, registry)
}

fn load_hooks_module(
    env: &EnvironmentStage,
    cancel: &CancellationToken,
    warnings: &mut Vec<String>,
) -> Result<tiechui_module_hooks::HooksModule, Failure> {
    let hooks = tiechui_module_hooks::HooksModule::load(
        &env.cwd,
        &env.home,
        env.trusted,
        env.permissions.mode(),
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
    if env.task_host.is_some() {
        crate::task_cli::register_task_approval_interceptor(registry);
    }
    let ptc = tiechui_module_ptc::PtcModule::for_home(&env.home);
    let modules: [&dyn Module; 13] = [
        &compaction,
        &tiechui_module_btw::BtwModule,
        &tiechui_module_goal::GoalModule,
        &scheduled,
        &rewind,
        &tiechui_module_context::ContextModule,
        &tiechui_module_tool_search::ToolSearchModule,
        &ptc,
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
    let resume = options.resume.clone();
    let target = open.clone();
    let (home, cwd, session_cwd, explicit_mode, storage_cancel) = (
        env.home.clone(),
        env.cwd.clone(),
        env.given.clone(),
        env.explicit_mode,
        cancel.clone(),
    );
    let (store, stored_mode, visuals) = tokio::task::spawn_blocking(move || {
        let mut store = load_session_store(
            &home,
            &cwd,
            &session_cwd,
            &target,
            resume.as_deref(),
            &storage_cancel,
        )?;
        let stored_mode = sync_permission_mode(&mut store, explicit_mode, &storage_cancel)?;
        let visuals = store.visuals(&home).map_err(runtime_error)?;
        Ok::<_, Failure>((store, stored_mode, visuals))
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
        visuals,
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
            EntryKind::ModelChange { model }
                if env.loaded.config.providers.contains_key(&model.provider) =>
            {
                Some(model.clone())
            }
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
    session: &mut SessionStage,
    interactive: bool,
    guard: &mut StartupGuard,
    registry_slot: &mut Option<Registry>,
    warnings: &mut Vec<String>,
) -> Result<
    (
        Option<PromptsModule>,
        Option<McpHotReload>,
        Option<tiechui_module_subagents::SubagentsHandle>,
    ),
    Failure,
> {
    let cancel = guard.token();
    let mcp_hot = start_mcp_module(env, interactive, guard, registry_slot).await?;
    let available_runtimes = if env.loaded.config.modules.get("subagents") == Some(&false) {
        Vec::new()
    } else {
        crate::subagents::probe_available_runtimes(&env.runtimes).await
    };
    check_stage_cancel(&cancel)?;
    let subagents = {
        let registry = registry_slot
            .as_mut()
            .ok_or_else(|| runtime_error("missing prepared registry"))?;
        let subagents = register_subagents(
            env,
            session.store.header().id.as_str(),
            interactive,
            mcp_hot.as_ref().map(|hot| hot.mcp.clone()),
            available_runtimes,
            guard,
            registry,
        )?;
        crate::plan::PlanModule
            .register(registry, &env.loaded.config)
            .map_err(runtime_error)?;
        let mut system = vec![BASE_SYSTEM_PROMPT.into()];
        if let Some(visuals) = &session.visuals {
            system.push(tiechui_runtime::visuals::instructions(visuals));
            registry
                .register_tool(Arc::new(crate::visuals::WriteVisual::new(visuals.clone())))
                .map_err(runtime_error)?;
        }
        registry.register_context_provider(Arc::new(StaticContext(system)));
        subagents
    };
    load_and_register_skills(env, &cancel, registry_slot, warnings).await?;
    let prompts = load_prompts_module(env, warnings).await?;
    let registry = registry_slot
        .as_mut()
        .ok_or_else(|| runtime_error("missing prepared registry"))?;
    register_bot_context_provider(env, session, registry, warnings).await?;
    load_and_register_context_files(env, &mut session.store, registry, &cancel, warnings).await?;
    Ok((prompts, mcp_hot, subagents))
}

async fn start_mcp_module(
    env: &EnvironmentStage,
    interactive: bool,
    guard: &mut StartupGuard,
    registry_slot: &mut Option<Registry>,
) -> Result<Option<McpHotReload>, Failure> {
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
        &env.cwd,
        env.paths.project.as_deref(),
        env.trusted,
        cancel.clone(),
        elicitation.clone(),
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
    Ok(Some(McpHotReload {
        mcp,
        cwd: env.cwd.clone(),
        elicitation,
    }))
}

fn bind_bot_session(
    env: &EnvironmentStage,
    session_id: &str,
    guard: &mut StartupGuard,
    registry: &mut Registry,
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
    crate::bot::register_native_bot_tools(registry, host_ref.0.clone(), &binding.file_path)
        .map_err(runtime_error)?;
    Ok(Some(binding.file_path))
}

fn register_subagents(
    env: &EnvironmentStage,
    session_id: &str,
    interactive: bool,
    mcp: Option<McpModule>,
    available_runtimes: Vec<String>,
    guard: &mut StartupGuard,
    registry: &mut Registry,
) -> Result<Option<tiechui_module_subagents::SubagentsHandle>, Failure> {
    let bot_session_file = bind_bot_session(env, session_id, guard, registry)?;
    let confirmation = interactive
        .then(|| env.prompts.clone() as Arc<dyn tiechui_module_subagents::ProjectConfirmation>);
    let external_runtimes: Arc<dyn tiechui_module_subagents::ExternalRuntimes> =
        Arc::new(crate::subagents::ExternalChildren {
            home: env.home.clone(),
            runtimes: env.runtimes.clone(),
            initial_available: available_runtimes,
            permission_mode: env.permissions.mode(),
            interactions: interactive.then(|| env.prompts.interactions.clone()),
        });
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
        Some(external_runtimes),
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
    let (skills_cwd, skills_home, trusted, skills_cancel) = (
        env.cwd.clone(),
        env.home.clone(),
        env.trusted,
        cancel.clone(),
    );
    let skills = tokio::task::spawn_blocking(move || {
        crate::skills::load(&skills_cwd, &skills_home, trusted, &skills_cancel)
    })
    .await
    .map_err(runtime_error)?
    .map_err(runtime_error)?;
    let registry = registry_slot
        .as_mut()
        .ok_or_else(|| runtime_error("missing prepared registry"))?;
    for diagnostic in &skills.diagnostics {
        warnings.push(format!(
            "skills: {}: {}",
            diagnostic.path.display(),
            diagnostic.message
        ));
    }
    skills
        .register(registry, &env.loaded.config)
        .map_err(runtime_error)?;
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
    cwd: PathBuf,
    ctx: tiechui_workspace::BotPromptContext,
    allow_first_run: bool,
}

#[cfg(feature = "workspace")]
#[tiechui_module_api::async_trait]
impl tiechui_module_api::ContextProvider for BotContextProvider {
    fn describe(&self, fragments: &[String]) -> Vec<tiechui_module_api::PromptFragment> {
        fragments
            .iter()
            .map(|text| describe_bot_fragment(&self.ctx, text))
            .collect()
    }

    async fn fragments(
        &self,
        _: &tiechui_module_api::TurnInput,
        cancel: CancellationToken,
    ) -> Result<Vec<String>, tiechui_module_api::ToolError> {
        if cancel.is_cancelled() {
            return Err(tiechui_module_api::ToolError("Operation aborted".into()));
        }
        let home = self.home.clone();
        let cwd = self.cwd.clone();
        let (projects, live_bot) = tokio::task::spawn_blocking(move || {
            let projects = tiechui_workspace::load_bot_projects(&home).ok();
            let bot = tiechui_workspace::bot_for_cwd(&home, &cwd);
            (projects, bot)
        })
        .await
        .unwrap_or((None, None));
        let mut out = match projects {
            Some(list) => self.ctx.render_fragments_with_projects(&list),
            None => self.ctx.render_fragments(),
        };
        out.push(tiechui_workspace::render_bot_memory_guidelines(
            &self.ctx.bot_name,
        ));
        if self.allow_first_run && live_bot.as_ref().is_some_and(|bot| bot.first_run) {
            out.push(tiechui_workspace::render_first_run_fragment(
                live_bot
                    .as_ref()
                    .map_or(&self.ctx.bot_name, |b| b.name.as_str()),
            ));
        }
        Ok(out)
    }
}

#[cfg(feature = "workspace")]
fn describe_bot_fragment(
    ctx: &tiechui_workspace::BotPromptContext,
    text: &str,
) -> tiechui_module_api::PromptFragment {
    if text.starts_with("<bot_first_run") {
        return tiechui_module_api::PromptFragment {
            label: "bot_first_run".into(),
            category: "Instructions".into(),
            source: "bot-context".into(),
            text: text.to_owned(),
            references: Vec::new(),
        };
    }
    if text.starts_with("<bot_memory_guidelines") {
        return tiechui_module_api::PromptFragment {
            label: "bot_memory_guidelines".into(),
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
        return tiechui_module_api::PromptFragment {
            label: "bot_soul".into(),
            category: "Instructions".into(),
            source: "bot-context".into(),
            text: text.to_owned(),
            references,
        };
    }
    if text.starts_with("<bot_projects") {
        return tiechui_module_api::PromptFragment {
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
    tiechui_module_api::PromptFragment {
        label: "bot_memory".into(),
        category: "Instructions".into(),
        source: "bot-context".into(),
        text: text.to_owned(),
        references,
    }
}

fn attach_task_tools(
    env: &EnvironmentStage,
    registry: &mut Registry,
    is_bot: bool,
) -> Result<(), Failure> {
    if let Some(host_ref) = &env.task_host {
        crate::task_cli::register_native_task_tools(
            registry,
            host_ref.0.clone(),
            env.home.clone(),
            env.cwd.clone(),
            is_bot,
        )
        .map_err(runtime_error)?;
    }
    Ok(())
}

fn attach_session_tools(
    env: &EnvironmentStage,
    session: &SessionStage,
    registry: &mut Registry,
    bot_id: Option<String>,
) -> Result<(), Failure> {
    let Some(host_ref) = &env.session_host else {
        return Ok(());
    };
    let kind = crate::session_tools::CallerKind::from_identity(
        session.store.header().origin.as_ref(),
        bot_id,
    );
    let caller = crate::session_tools::SessionCaller {
        session_id: session.store.header().id.clone(),
        cwd: env.cwd.clone(),
        kind,
    };
    crate::session_tools::register_native_session_tools(registry, host_ref.0.clone(), caller)
        .map_err(runtime_error)
}

async fn register_bot_context_provider(
    env: &EnvironmentStage,
    session: &SessionStage,
    registry: &mut Registry,
    warnings: &mut Vec<String>,
) -> Result<(), Failure> {
    #[cfg(not(feature = "workspace"))]
    {
        let _ = warnings;
        attach_task_tools(env, registry, false)?;
        attach_session_tools(env, session, registry, None)?;
        Ok(())
    }
    #[cfg(feature = "workspace")]
    {
        let (home, cwd) = (env.home.clone(), env.cwd.clone());
        let (loaded, bot_id) = tokio::task::spawn_blocking(move || {
            let loaded = tiechui_workspace::load_bot_prompt_context(&home, &cwd);
            let bot_id = tiechui_workspace::bot_for_cwd(&home, &cwd).map(|bot| bot.id);
            (loaded, bot_id)
        })
        .await
        .map_err(runtime_error)?;
        let is_bot = matches!(loaded, Ok(Some(_)));
        attach_task_tools(env, registry, is_bot)?;
        attach_session_tools(env, session, registry, bot_id)?;
        match loaded {
            Ok(Some(ctx)) => {
                registry.register_context_provider(Arc::new(BotContextProvider {
                    home: env.home.clone(),
                    cwd: env.cwd.clone(),
                    ctx,
                    allow_first_run: session.store.header().origin.is_none(),
                }));
            }
            Ok(None) => {}
            Err(err) => warnings.push(format!("bot-context: {}", err.0)),
        }
        Ok(())
    }
}

async fn run_blocking_with_timeout<T, F>(
    cancel: &CancellationToken,
    timeout: Duration,
    task: F,
) -> Result<Option<T>, Failure>
where
    T: Send + 'static,
    F: FnOnce(CancellationToken) -> Result<T, Failure> + Send + 'static,
{
    let child_cancel = cancel.child_token();
    let worker_cancel = child_cancel.clone();
    let handle = tokio::task::spawn_blocking(move || task(worker_cancel));
    match tokio::time::timeout(timeout, handle).await {
        Ok(joined) => joined.map_err(runtime_error)?.map(Some),
        Err(_) => {
            if cancel.is_cancelled() {
                Err(runtime_error("Operation aborted"))
            } else {
                child_cancel.cancel();
                Ok(None)
            }
        }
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
    let (cwd, home) = (env.context_files_cwd.clone(), env.home.clone());
    let Some((context, diagnostics)) =
        run_blocking_with_timeout(cancel, CONTEXT_FILES_LOAD_TIMEOUT, move |context_cancel| {
            ContextFilesModule::load(&cwd, &home, &context_cancel).map_err(runtime_error)
        })
        .await?
    else {
        warnings.push(format!(
            "context: timed out loading project context files after {}s in {}",
            CONTEXT_FILES_LOAD_TIMEOUT.as_secs(),
            env.context_files_cwd.display()
        ));
        return Ok(());
    };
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

struct FinalizeSessionInput {
    env: EnvironmentStage,
    registry: Registry,
    session: SessionStage,
    prompts: Option<PromptsModule>,
    mcp_hot: Option<McpHotReload>,
    subagents: Option<tiechui_module_subagents::SubagentsHandle>,
    epoch: SessionEpoch,
    interactive: bool,
    cancel: CancellationToken,
    bot_lease: Option<Arc<dyn crate::bot::BotCredentialHandle>>,
}

fn finalize_session(
    input: FinalizeSessionInput,
    warnings: &mut Vec<String>,
) -> Result<Prepared, Failure> {
    let FinalizeSessionInput {
        env,
        mut registry,
        session,
        prompts,
        mcp_hot,
        subagents,
        epoch,
        interactive,
        cancel,
        bot_lease,
    } = input;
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
    let origin = session.store.header().origin.clone();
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
        visuals: session.visuals,
        subprocesses: SessionSubprocesses::default(),
        mcp_hot,
        id,
        tui,
        cwd: session.given,
        path,
        origin,
        bot_lease,
        subagents,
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

pub(crate) fn resume_scope_cwds(home: &Path, cwd: &Path) -> Vec<PathBuf> {
    #[cfg(feature = "workspace")]
    {
        let mut cwds = vec![cwd.to_path_buf()];
        cwds.extend(
            tiechui_workspace::project_worktree_paths(home, cwd)
                .into_iter()
                .filter(|path| !tiechui_workspace::is_under_bots_root(home, path)),
        );
        cwds
    }
    #[cfg(not(feature = "workspace"))]
    {
        let _ = home;
        vec![cwd.to_path_buf()]
    }
}

fn find_resume_session(
    home: &Path,
    cwd: &Path,
    id: &str,
    cancel: &CancellationToken,
) -> Result<tiechui_session::SessionInfo, Failure> {
    let cwds = resume_scope_cwds(home, cwd);
    let sessions = tiechui_session::list_in(home, &cwds, cancel).map_err(runtime_error)?;
    sessions
        .sessions
        .into_iter()
        .filter(|session| crate::app_server::is_non_bot_session_cwd(home, &session.header.cwd))
        .find(|session| session.header.id == id)
        .ok_or_else(|| config_error(format!("unknown session {id} for {}", cwd.display())))
}

fn reject_external_runtime(runtime: Option<&str>) -> Result<(), Failure> {
    if let Some(runtime) = tiechui_tui::resume::external_runtime(runtime) {
        return Err(config_error(tiechui_tui::resume::external_runtime_notice(
            runtime,
        )));
    }
    Ok(())
}

fn load_session_store(
    home: &Path,
    cwd: &Path,
    session_cwd: &Path,
    open: &Open,
    resume: Option<&str>,
    cancel: &CancellationToken,
) -> Result<SessionStore, Failure> {
    let path = match (open, resume) {
        (Open::Path(path), _) => path.clone(),
        (Open::Args, Some(id)) => find_resume_session(home, cwd, id, cancel)?.path,
        (
            Open::New {
                inline_visuals,
                origin,
                ..
            },
            _,
        ) => {
            return SessionStore::create_for_runtime(
                home,
                session_cwd,
                None,
                *inline_visuals,
                origin.clone(),
                cancel,
            )
            .map_err(runtime_error);
        }
        (Open::Args, None) => {
            return SessionStore::create(home, session_cwd, cancel).map_err(runtime_error);
        }
    };
    let store = SessionStore::open_read_only(&path, cancel).map_err(runtime_error)?;
    reject_external_runtime(tiechui_session::stored_runtime(&store).as_deref())?;
    drop(store);
    SessionStore::open(&path, cancel).map_err(runtime_error)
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

#[cfg(test)]
#[cfg(unix)]
mod tests {

    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    use tiechui_module_loop::Schedules;

    use super::*;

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
    async fn prepare_failure_after_mcp_start_terminates_mcp_subprocess() {
        let temp = tempfile::tempdir().unwrap();
        let (home, cwd) = setup_fixture(temp.path());
        let mcp_pid_file = temp.path().join("mcp.pid");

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

        let mcp_pid = read_pid(&mcp_pid_file);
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

        let lazy_def = tiechui_module_api::McpServerDefinition {
            name: "lazy_mcp".into(),
            config: tiechui_module_api::McpServerConfig {
                command: Some(lazy_script.display().to_string()),
                args: vec![lazy_pid_file.display().to_string(), "after".into()],
                ..Default::default()
            },
            origin: tiechui_module_api::McpOrigin::User(home.join("config.toml")),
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

        let fast_def = tiechui_module_api::McpServerDefinition {
            name: "fast_mcp".into(),
            config: tiechui_module_api::McpServerConfig {
                command: Some(fast_script.display().to_string()),
                args: vec![fast_pid_file.display().to_string(), "after".into()],
                ..Default::default()
            },
            origin: tiechui_module_api::McpOrigin::User(home.join("config.toml")),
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
    async fn prepare_cancelled_or_dropped_mid_flight_kills_mcp_servers() {
        for drop_future in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let (home, cwd) = setup_fixture(temp.path());
            let fast_pid_file = temp.path().join("fast.pid");
            let slow_pid_file = temp.path().join("slow.pid");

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
            let hook_fast = fast_pid_file.clone();
            let hook_slow = slow_pid_file.clone();
            let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
            let mut fut = Box::pin(run_with_hook(input, &mut warnings, async move {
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

            let fast_pid = read_pid(&fast_pid_file);
            let slow_pid = read_pid(&slow_pid_file);

            if drop_future {
                drop(fut);
            } else {
                cancel.cancel();
                assert!(fut.await.is_err());
            }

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

#[cfg(test)]
#[cfg(feature = "workspace")]
pub(crate) mod resume_tests {

    use std::fs;

    use super::*;

    pub(crate) struct ResumeFixture {
        _temp: tempfile::TempDir,
        pub(crate) home: PathBuf,
        pub(crate) project: PathBuf,
        pub(crate) other: PathBuf,
        pub(crate) bot_dir: PathBuf,
        pub(crate) wt_path: PathBuf,
    }

    impl ResumeFixture {
        pub(crate) fn new() -> Self {
            let temp = tempfile::tempdir().unwrap();
            let home = temp.path().join("home");
            let project = temp.path().join("project");
            let other = temp.path().join("other");
            let bot_dir = home.join("bots").join("helper");
            for dir in [&home, &project, &other, &bot_dir] {
                fs::create_dir_all(dir).unwrap();
            }
            let run_git = |args: &[&str]| {
                let out = std::process::Command::new("git")
                    .args(args)
                    .current_dir(&project)
                    .env("GIT_AUTHOR_NAME", "test")
                    .env("GIT_AUTHOR_EMAIL", "test@example.com")
                    .env("GIT_COMMITTER_NAME", "test")
                    .env("GIT_COMMITTER_EMAIL", "test@example.com")
                    .output()
                    .unwrap();
                assert!(out.status.success(), "git {args:?} failed");
            };
            run_git(&["init", "-q", "-b", "main"]);
            fs::write(project.join("README.md"), "hello\n").unwrap();
            run_git(&["add", "README.md"]);
            run_git(&["commit", "-q", "-m", "init"]);
            let wt = tiechui_workspace::create_worktree_with_env(
                &home,
                &project,
                None,
                &BTreeMap::new(),
            )
            .unwrap();
            Self {
                _temp: temp,
                home,
                project,
                other,
                bot_dir,
                wt_path: PathBuf::from(&wt.path),
            }
        }
    }

    #[test]
    fn resume_load_session_store_finds_managed_worktree_and_excludes_bots() {
        let fx = ResumeFixture::new();
        let cancel = CancellationToken::new();

        let wt_id = SessionStore::create(&fx.home, &fx.wt_path, &cancel)
            .unwrap()
            .header()
            .id
            .clone();
        let other_id = SessionStore::create(&fx.home, &fx.other, &cancel)
            .unwrap()
            .header()
            .id
            .clone();
        let bot_id = SessionStore::create(&fx.home, &fx.bot_dir, &cancel)
            .unwrap()
            .header()
            .id
            .clone();

        let opened = load_session_store(
            &fx.home,
            &fx.project,
            &fx.project,
            &Open::Args,
            Some(&wt_id),
            &cancel,
        )
        .unwrap();
        assert_eq!(opened.header().id, wt_id);
        assert_eq!(
            opened.header().cwd.canonicalize().unwrap(),
            fx.wt_path.canonicalize().unwrap()
        );
        drop(opened);

        let err = load_session_store(
            &fx.home,
            &fx.project,
            &fx.project,
            &Open::Args,
            Some(&other_id),
            &cancel,
        )
        .unwrap_err();
        assert_eq!(err.0, 2);

        let err = load_session_store(
            &fx.home,
            &fx.bot_dir,
            &fx.bot_dir,
            &Open::Args,
            Some(&bot_id),
            &cancel,
        )
        .unwrap_err();
        assert_eq!(err.0, 2);

        let options = Options {
            home: Some(fx.home.clone()),
            cwd: Some(fx.project.clone()),
            resume: Some(wt_id),
            ..Options::default()
        };
        let (resolved_given, resolved_cwd, _, _) =
            resolve_args_locations(&options, &cancel).unwrap();
        assert_eq!(
            resolved_given.canonicalize().unwrap(),
            fx.wt_path.canonicalize().unwrap()
        );
        assert_eq!(resolved_cwd, fx.wt_path.canonicalize().unwrap());

        let (codex_id, codex_path) = {
            let store = SessionStore::create_for_runtime(
                &fx.home,
                &fx.project,
                Some("codex"),
                false,
                None,
                &cancel,
            )
            .unwrap();
            (store.header().id.clone(), store.path().to_path_buf())
        };
        let by_id = load_session_store(
            &fx.home,
            &fx.project,
            &fx.project,
            &Open::Args,
            Some(&codex_id),
            &cancel,
        )
        .unwrap_err();
        assert_eq!(by_id.0, 2);
        assert!(by_id.1.contains("codex") && by_id.1.contains("desktop app"));

        let by_path = load_session_store(
            &fx.home,
            &fx.project,
            &fx.project,
            &Open::Path(codex_path),
            None,
            &cancel,
        )
        .unwrap_err();
        assert_eq!(by_path.0, 2);
        assert!(by_path.1.contains("codex") && by_path.1.contains("desktop app"));

        let native_explicit_id = SessionStore::create_for_runtime(
            &fx.home,
            &fx.project,
            Some("chui"),
            false,
            None,
            &cancel,
        )
        .unwrap()
        .header()
        .id
        .clone();
        let opened_native = load_session_store(
            &fx.home,
            &fx.project,
            &fx.project,
            &Open::Args,
            Some(&native_explicit_id),
            &cancel,
        )
        .unwrap();
        assert_eq!(opened_native.header().id, native_explicit_id);
    }

    #[tokio::test]
    async fn context_files_timeout_cancels_worker_without_hanging() {
        let cancel = CancellationToken::new();
        let saw_cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = Arc::clone(&saw_cancel);
        let started = std::time::Instant::now();
        let result =
            run_blocking_with_timeout(&cancel, Duration::from_millis(50), move |worker_cancel| {
                while !worker_cancel.is_cancelled() {
                    std::thread::sleep(Duration::from_millis(5));
                }
                flag.store(true, std::sync::atomic::Ordering::SeqCst);
                Ok::<_, Failure>(())
            })
            .await
            .unwrap();
        assert!(result.is_none());
        assert!(started.elapsed() < Duration::from_secs(1));
        tokio::time::timeout(Duration::from_secs(1), async {
            while !saw_cancel.load(std::sync::atomic::Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
    }

    #[cfg(feature = "workspace")]
    #[tokio::test]
    async fn bot_handoff_access_skips_first_run_guidance() {
        use tiechui_module_api::ContextProvider as _;

        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        tiechui_config::private::create_dir_all(&home).unwrap();
        let reg = tiechui_workspace::BotRegistry::new(home.clone());
        let bot = reg
            .create(
                &tiechui_protocol::app::BotCreateParams {
                    name: "GuideBot".into(),
                    ..Default::default()
                },
                Path::new("/usr/bin/true"),
            )
            .unwrap();
        let ctx = tiechui_workspace::load_bot_prompt_context(&home, &bot.path)
            .unwrap()
            .unwrap();
        let input = tiechui_module_api::TurnInput {
            cwd: bot.path.clone(),
            content: vec![],
        };
        let cancel = CancellationToken::new();
        for (allow_first_run, expect) in [(true, true), (false, false)] {
            let provider = BotContextProvider {
                home: home.clone(),
                cwd: bot.path.clone(),
                ctx: ctx.clone(),
                allow_first_run,
            };
            let frags = provider.fragments(&input, cancel.clone()).await.unwrap();
            assert_eq!(
                frags.iter().any(|f| f.starts_with("<bot_first_run")),
                expect,
                "allow_first_run={allow_first_run}: {frags:?}"
            );
        }
    }
}
