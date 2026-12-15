//! Session-owned MCP clients and live tool contributions.

mod cache;
mod client;
mod http;
pub mod oauth;
mod output;
mod resources;
#[cfg(test)]
mod window;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use rmcp::{Peer, RoleClient};
use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tiechui_plugin_api::model::ToolSpec;
use tiechui_plugin_api::process::{KillHandle, ProcessGroup};
use tiechui_plugin_api::protocol::{CommandInfo, TurnId};
use tiechui_plugin_api::tools::ToolSource;
use tiechui_plugin_api::{
    BranchView, CancellationToken, Command, LifecycleContext, LifecycleEvent, LifecycleInterceptor,
    LifecycleOutcome, McpOrigin, McpServerDefinition, Module, ModuleConfig, NetworkConfig,
    Registry, RuntimeEvent, RuntimeExtension, RuntimeOutput, Tool, ToolError, async_trait,
    serde_json,
};

pub use client::{DeclineElicitation, ElicitationHandler};

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ServerState {
    Starting,
    Ready,
    Disabled,
    Failed,
    Stopped,
}

#[derive(Debug, Clone, Serialize)]
pub struct ServerStatus {
    pub name: String,
    pub origin: String,
    pub state: ServerState,
    pub tools: Vec<String>,
    pub error: Option<String>,
    pub diagnostics: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub oauth: Option<String>,
}

pub(crate) struct LazyServer {
    pub definition: McpServerDefinition,
    pub cwd: PathBuf,
    pub elicitation: Arc<dyn ElicitationHandler>,
    pub fingerprint: String,
    pub connect_lock: Arc<tokio::sync::Mutex<()>>,
}

struct Server {
    generation: u64,
    definition: McpServerDefinition,
    cwd: PathBuf,
    elicitation: Arc<dyn ElicitationHandler>,
    cancel: CancellationToken,
    oauth: Option<oauth::OAuthStore>,
    status: ServerStatus,
    peer: Option<Peer<RoleClient>>,
    lazy: Option<Arc<LazyServer>>,
    tools: Vec<rmcp::model::Tool>,
    tools_revision: u64,
    refresh_pending: bool,
    resources: bool,
    timeout: Duration,
    active_turns: Arc<Mutex<Vec<TurnId>>>,
    retryable_http_startup: bool,
    retry_attempts: u32,
    next_retry_at: Option<Instant>,
}

#[derive(Default)]
struct AliasBindings {
    public_to_identity: BTreeMap<String, (String, String)>,
    identity_to_public: BTreeMap<(String, String), String>,
}

impl AliasBindings {
    fn resolve_for_servers(
        lock: &RwLock<Self>,
        servers: &BTreeMap<String, Server>,
    ) -> BTreeMap<(String, String), String> {
        let mut live_ids = Vec::new();
        let mut counts = BTreeMap::<String, usize>::new();
        for (server_name, server) in servers {
            if server.peer.is_none() && server.lazy.is_none() {
                continue;
            }
            for tool in &server.tools {
                let raw = tool.name.to_string();
                let base = tool_name(server_name, &raw, false);
                *counts.entry(base).or_default() += 1;
                live_ids.push((server_name.clone(), raw));
            }
        }
        {
            let bindings = lock.read().unwrap_or_else(|e| e.into_inner());
            if live_ids
                .iter()
                .all(|id| bindings.identity_to_public.contains_key(id))
            {
                return live_ids
                    .into_iter()
                    .filter_map(|id| {
                        let public = bindings.identity_to_public.get(&id)?.clone();
                        Some((id, public))
                    })
                    .collect();
            }
        }
        let mut bindings = lock.write().unwrap_or_else(|e| e.into_inner());
        let mut resolved = BTreeMap::new();
        for (server_name, raw_name) in live_ids {
            let id = (server_name.clone(), raw_name.clone());
            if let Some(existing) = bindings.identity_to_public.get(&id) {
                resolved.insert(id, existing.clone());
                continue;
            }
            let base = tool_name(&server_name, &raw_name, false);
            let can_use_base = counts.get(&base).copied().unwrap_or(0) <= 1
                && !bindings.public_to_identity.contains_key(&base);
            let mut public = if can_use_base {
                base
            } else {
                tool_name(&server_name, &raw_name, true)
            };
            let mut salt = 1u64;
            while bindings
                .public_to_identity
                .get(&public)
                .is_some_and(|owner| owner != &id)
            {
                let digest =
                    Sha256::digest(format!("{server_name}\0{raw_name}\0{salt}").as_bytes());
                let hash = format!("{digest:x}");
                let base_prefix = tool_name(&server_name, &raw_name, false);
                public = format!(
                    "{}_{}",
                    &base_prefix[..base_prefix.len().min(55)],
                    &hash[..8]
                );
                salt += 1;
            }
            bindings
                .public_to_identity
                .insert(public.clone(), id.clone());
            bindings
                .identity_to_public
                .insert(id.clone(), public.clone());
            resolved.insert(id, public);
        }
        resolved
    }

    fn clear(&mut self) {
        self.public_to_identity.clear();
        self.identity_to_public.clear();
    }
}

struct Inner {
    servers: RwLock<BTreeMap<String, Server>>,
    reconcile_lock: Mutex<()>,
    alias_bindings: RwLock<AliasBindings>,
    live_groups: Mutex<BTreeMap<u64, KillHandle>>,
    next_group_id: AtomicU64,
    next_server_generation: AtomicU64,
    cancel: CancellationToken,
    network: NetworkConfig,
    home: Option<PathBuf>,
}

impl Inner {
    pub(crate) fn active_turns(&self, name: &str) -> Arc<Mutex<Vec<TurnId>>> {
        self.servers
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(name)
            .map(|server| server.active_turns.clone())
            .unwrap_or_default()
    }

    pub(crate) fn track_group(self: &Arc<Self>, group: &mut ProcessGroup) {
        let id = self.next_group_id.fetch_add(1, Ordering::Relaxed);
        self.live_groups
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id, group.kill_handle());
        let inner = Arc::downgrade(self);
        group.on_reap(move || {
            if let Some(inner) = inner.upgrade() {
                inner
                    .live_groups
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&id);
            }
        });
    }
}

struct Lifetime(CancellationToken);
impl Drop for Lifetime {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

#[derive(Clone)]
pub struct McpModule {
    inner: Arc<Inner>,
    _lifetime: Arc<Lifetime>,
}

impl McpModule {
    /// Returns immediately; each server initializes independently on the runtime.
    pub fn start(
        definitions: Vec<McpServerDefinition>,
        cwd: &Path,
        project_trusted: bool,
        cancel: CancellationToken,
        elicitation: Arc<dyn ElicitationHandler>,
    ) -> Self {
        Self::start_with_profile(
            definitions,
            cwd,
            project_trusted,
            cancel,
            elicitation,
            None,
            NetworkConfig::default(),
        )
    }

    pub fn start_with_profile(
        definitions: Vec<McpServerDefinition>,
        cwd: &Path,
        project_trusted: bool,
        cancel: CancellationToken,
        elicitation: Arc<dyn ElicitationHandler>,
        home: Option<&Path>,
        network: NetworkConfig,
    ) -> Self {
        let tool_cache = load_tool_cache_sync(home, true);
        Self::start_with_cache(
            definitions,
            cwd,
            project_trusted,
            cancel,
            elicitation,
            home,
            network,
            tool_cache,
        )
    }

    pub async fn start_with_profile_async(
        definitions: Vec<McpServerDefinition>,
        cwd: &Path,
        project_trusted: bool,
        cancel: CancellationToken,
        elicitation: Arc<dyn ElicitationHandler>,
        home: Option<&Path>,
        network: NetworkConfig,
    ) -> Self {
        let tool_cache = load_tool_cache_async(home, true).await;
        Self::start_with_cache(
            definitions,
            cwd,
            project_trusted,
            cancel,
            elicitation,
            home,
            network,
            tool_cache,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn start_with_cache(
        definitions: Vec<McpServerDefinition>,
        cwd: &Path,
        project_trusted: bool,
        cancel: CancellationToken,
        elicitation: Arc<dyn ElicitationHandler>,
        home: Option<&Path>,
        network: NetworkConfig,
        tool_cache: cache::ToolCache,
    ) -> Self {
        let cancel = cancel.child_token();
        let inner = Arc::new(Inner {
            servers: RwLock::default(),
            reconcile_lock: Mutex::new(()),
            alias_bindings: RwLock::default(),
            live_groups: Mutex::default(),
            next_group_id: AtomicU64::new(1),
            next_server_generation: AtomicU64::new(1),
            cancel: cancel.clone(),
            network,
            home: home.map(Path::to_owned),
        });
        let module = Self {
            inner: inner.clone(),
            _lifetime: Arc::new(Lifetime(cancel)),
        };
        for definition in definitions {
            register_server(
                &inner,
                definition,
                cwd,
                project_trusted,
                &elicitation,
                &tool_cache,
                false,
            );
        }
        module
    }

    #[allow(clippy::too_many_arguments)]
    pub fn from_config(
        config: &ModuleConfig,
        cwd: &Path,
        project: Option<&Path>,
        trusted: bool,
        cancel: CancellationToken,
        elicitation: Arc<dyn ElicitationHandler>,
        home: Option<&Path>,
    ) -> Self {
        let tool_cache = load_tool_cache_sync(home, true);
        Self::from_config_with_cache(
            config,
            cwd,
            project,
            trusted,
            cancel,
            elicitation,
            home,
            tool_cache,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn from_config_async(
        config: &ModuleConfig,
        cwd: &Path,
        project: Option<&Path>,
        trusted: bool,
        cancel: CancellationToken,
        elicitation: Arc<dyn ElicitationHandler>,
        home: Option<&Path>,
    ) -> Self {
        let tool_cache = load_tool_cache_async(home, true).await;
        Self::from_config_with_cache(
            config,
            cwd,
            project,
            trusted,
            cancel,
            elicitation,
            home,
            tool_cache,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn from_config_live(
        config: &ModuleConfig,
        cwd: &Path,
        project: Option<&Path>,
        trusted: bool,
        cancel: CancellationToken,
        elicitation: Arc<dyn ElicitationHandler>,
        home: Option<&Path>,
    ) -> Self {
        Self::from_config_with_cache(
            config,
            cwd,
            project,
            trusted,
            cancel,
            elicitation,
            home,
            cache::ToolCache::default(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn from_config_with_cache(
        config: &ModuleConfig,
        cwd: &Path,
        project: Option<&Path>,
        trusted: bool,
        cancel: CancellationToken,
        elicitation: Arc<dyn ElicitationHandler>,
        home: Option<&Path>,
        tool_cache: cache::ToolCache,
    ) -> Self {
        let definitions = collect_definitions(config, project);
        Self::start_with_cache(
            definitions,
            cwd,
            trusted,
            cancel,
            elicitation,
            home,
            config.network.clone(),
            tool_cache,
        )
    }

    pub fn has_starting(&self) -> bool {
        let servers = self.inner.servers.read().unwrap_or_else(|e| e.into_inner());
        servers
            .values()
            .any(|server| server.status.state == ServerState::Starting)
    }

    pub fn kill_live_subprocesses(&self) {
        let handles: Vec<_> = self
            .inner
            .live_groups
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .cloned()
            .collect();
        for handle in handles {
            handle.kill();
        }
    }

    pub fn has_live_connections(&self) -> bool {
        if !self
            .inner
            .live_groups
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty()
        {
            return true;
        }
        let servers = self.inner.servers.read().unwrap_or_else(|e| e.into_inner());
        servers.values().any(|server| {
            server.status.state == ServerState::Starting
                || (server.status.state == ServerState::Ready && server.lazy.is_none())
        })
    }

    pub fn statuses(&self) -> Vec<ServerStatus> {
        let tools = self.tools();
        let servers = self.inner.servers.read().unwrap_or_else(|e| e.into_inner());
        servers
            .values()
            .map(|server| {
                let mut status = server.status.clone();
                status.oauth = server.oauth.as_ref().map(|store| store.status().into());
                status.tools = tools
                    .iter()
                    .filter_map(|tool| {
                        let (srv, _) = tool.remote_identity()?;
                        (srv == status.name).then(|| tool.spec().name.clone())
                    })
                    .collect();
                status
            })
            .collect()
    }

    pub async fn wait_for_startup(&self, cancel: CancellationToken) {
        loop {
            if !self
                .statuses()
                .iter()
                .any(|s| s.state == ServerState::Starting)
            {
                return;
            }
            tokio::select! {
                _ = cancel.cancelled() => return,
                _ = self.inner.cancel.cancelled() => return,
                _ = tokio::time::sleep(Duration::from_millis(10)) => {}
            }
        }
    }

    /// Registers and spawns a server into a live module; returns false if a live server with the
    /// same name is already present.
    pub fn add_server(
        &self,
        definition: McpServerDefinition,
        cwd: &Path,
        project_trusted: bool,
        elicitation: Arc<dyn ElicitationHandler>,
    ) -> bool {
        register_server(
            &self.inner,
            definition,
            cwd,
            project_trusted,
            &elicitation,
            &cache::ToolCache::default(),
            true,
        )
    }

    pub fn disconnect_server(&self, name: &str) -> bool {
        let cancel = {
            let mut servers = self
                .inner
                .servers
                .write()
                .unwrap_or_else(|e| e.into_inner());
            let Some(server) = servers.get_mut(name) else {
                return false;
            };
            server.peer = None;
            server.lazy = None;
            server.tools.clear();
            server.resources = false;
            server.status.state = ServerState::Stopped;
            server.status.error = None;
            server.retryable_http_startup = false;
            server.next_retry_at = None;
            server.cancel.clone()
        };
        cancel.cancel();
        true
    }

    pub fn remove_server(&self, name: &str) -> bool {
        let removed = self
            .inner
            .servers
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(name);
        if let Some(server) = removed {
            server.cancel.cancel();
            true
        } else {
            false
        }
    }

    pub fn reset_alias_bindings(&self) {
        self.inner
            .alias_bindings
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    /// Reconciles live servers against a reloaded configuration in place, preserving unchanged
    /// servers and the session's frozen prefix windows. Returns whether any server was added,
    /// replaced, or removed.
    pub fn reconcile_config(
        &self,
        config: &ModuleConfig,
        cwd: &Path,
        project: Option<&Path>,
        project_trusted: bool,
        elicitation: Arc<dyn ElicitationHandler>,
    ) -> bool {
        let _reconcile_guard = self
            .inner
            .reconcile_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let desired: BTreeMap<String, McpServerDefinition> = collect_definitions(config, project)
            .into_iter()
            .map(|def| (def.name.clone(), def))
            .collect();
        let existing: Vec<(String, McpServerDefinition, ServerState)> = {
            let servers = self.inner.servers.read().unwrap_or_else(|e| e.into_inner());
            servers
                .iter()
                .map(|(name, server)| {
                    (
                        name.clone(),
                        server.definition.clone(),
                        server.status.state.clone(),
                    )
                })
                .collect()
        };
        let mut changed = false;
        let mut keep = BTreeMap::new();
        for (name, current_def, state) in existing {
            match desired.get(&name) {
                Some(next_def) if next_def == &current_def && state != ServerState::Stopped => {
                    keep.insert(name, ());
                }
                _ => {
                    changed |= self.remove_server(&name);
                }
            }
        }
        for (name, def) in desired {
            if keep.contains_key(&name) {
                continue;
            }
            changed |= self.add_server(def, cwd, project_trusted, elicitation.clone());
        }
        changed
    }

    pub async fn retry_failed_http_servers(&self, cancel: CancellationToken) {
        let mut to_spawn = Vec::new();
        let mut receivers = Vec::new();
        {
            let now = Instant::now();
            let mut servers = self
                .inner
                .servers
                .write()
                .unwrap_or_else(|e| e.into_inner());
            for server in servers.values_mut() {
                if server.status.state != ServerState::Failed
                    || !server.retryable_http_startup
                    || server.definition.config.url.is_none()
                    || server.next_retry_at.is_some_and(|at| now < at)
                {
                    continue;
                }
                let generation = self
                    .inner
                    .next_server_generation
                    .fetch_add(1, Ordering::Relaxed);
                let server_cancel = self.inner.cancel.child_token();
                server.generation = generation;
                server.cancel = server_cancel.clone();
                server.status.state = ServerState::Starting;
                server.status.error = None;
                server.retryable_http_startup = false;
                server.next_retry_at = None;
                server.retry_attempts = server.retry_attempts.saturating_add(1);
                let (done_tx, done_rx) = tokio::sync::oneshot::channel();
                receivers.push(done_rx);
                to_spawn.push((
                    client::ServerLease {
                        generation,
                        cancel: server_cancel,
                    },
                    server.definition.clone(),
                    server.cwd.clone(),
                    server.elicitation.clone(),
                    server.oauth.clone(),
                    done_tx,
                ));
            }
        }
        if to_spawn.is_empty() {
            return;
        }
        for (lease, definition, cwd, elicitation, oauth, done_tx) in to_spawn {
            tokio::spawn(client::run_server(
                self.inner.clone(),
                lease,
                definition,
                cwd,
                elicitation,
                oauth,
                Some(done_tx),
            ));
        }
        let wait_all = futures::future::join_all(receivers);
        tokio::select! {
            biased;
            _ = cancel.cancelled() => {}
            _ = self.inner.cancel.cancelled() => {}
            _ = wait_all => {}
        }
    }
}

#[async_trait]
impl LifecycleInterceptor for McpModule {
    async fn on_event(
        &self,
        event: &LifecycleEvent,
        _: &LifecycleContext,
        cancel: CancellationToken,
    ) -> Result<LifecycleOutcome, ToolError> {
        if matches!(event, LifecycleEvent::UserInput { .. }) {
            self.retry_failed_http_servers(cancel).await;
        }
        Ok(LifecycleOutcome::default())
    }
}

impl RuntimeExtension for McpModule {
    fn event(&self, event: &RuntimeEvent, _: &BranchView) -> Result<RuntimeOutput, ToolError> {
        if let RuntimeEvent::Extension { name, data } = event {
            if data["is_child"].as_bool() == Some(true) {
                return Ok(RuntimeOutput::default());
            }
            let reset = name == "runtime.prefix_window_reset"
                || (name == "runtime.prefix_window_sync"
                    && data["navigation"].as_bool() != Some(true));
            if reset {
                self.reset_alias_bindings();
            }
        }
        Ok(RuntimeOutput::default())
    }
}

impl Module for McpModule {
    fn id(&self) -> &'static str {
        "mcp"
    }
    fn register(&self, registry: &mut Registry, _: &ModuleConfig) -> Result<(), ToolError> {
        registry.register_tool_source(Arc::new(self.clone()));
        registry.register_resources(Arc::new(self.clone()));
        registry.register_runtime(Arc::new(self.clone()));
        registry.register_lifecycle_interceptor(Arc::new(self.clone()));
        registry.register_command(Arc::new(StatusCommand(self.clone())));
        Ok(())
    }
}

/// `/mcp`: each server's state, origin, tools and last error.
struct StatusCommand(McpModule);

#[async_trait]
impl Command for StatusCommand {
    fn info(&self) -> CommandInfo {
        CommandInfo {
            name: "mcp".into(),
            description: "Show MCP servers and their tools".into(),
            argument_hint: None,
            kind: Default::default(),
        }
    }

    async fn run(&self, _: &str, _: CancellationToken) -> Result<String, ToolError> {
        let statuses = self.0.statuses();
        if statuses.is_empty() {
            return Ok("No MCP servers configured.".into());
        }
        let mut lines = Vec::new();
        for status in statuses {
            let state = serde_json::to_value(&status.state)
                .ok()
                .and_then(|state| state.as_str().map(str::to_owned))
                .unwrap_or_default();
            lines.push(format!("{} · {state} · {}", status.name, status.origin));
            if let Some(oauth) = &status.oauth {
                lines.push(format!("  OAuth: {oauth}"));
            }
            if !status.tools.is_empty() {
                lines.push(format!("  tools: {}", status.tools.join(", ")));
            }
            if let Some(error) = &status.error {
                lines.push(format!("  error: {error}"));
            }
        }
        Ok(lines.join("\n"))
    }
}

impl ToolSource for McpModule {
    fn tools(&self) -> Vec<Arc<dyn Tool>> {
        let servers = self.inner.servers.read().unwrap_or_else(|e| e.into_inner());
        let resolved_names =
            AliasBindings::resolve_for_servers(&self.inner.alias_bindings, &servers);
        let mut tools: Vec<Arc<dyn Tool>> = Vec::new();
        for (name, server) in servers.iter() {
            if server.peer.is_none() && server.lazy.is_none() {
                continue;
            }
            for tool in &server.tools {
                let raw_name = tool.name.to_string();
                let public_name = resolved_names
                    .get(&(name.clone(), raw_name.clone()))
                    .cloned()
                    .unwrap_or_else(|| tool_name(name, &raw_name, true));
                let mut schema = Value::Object((*tool.input_schema).clone());
                if let Some(schema) = schema.as_object_mut() {
                    schema.entry("type").or_insert(json!("object"));
                    schema.entry("properties").or_insert(json!({}));
                }
                tools.push(Arc::new(client::McpTool {
                    read_only: tool.annotations.as_ref().and_then(|a| a.read_only_hint)
                        == Some(true),
                    spec: ToolSpec {
                        name: public_name,
                        description: tool
                            .description
                            .as_deref()
                            .filter(|s| !s.trim().is_empty())
                            .or(tool.title.as_deref())
                            .map(str::to_owned)
                            .unwrap_or_else(|| {
                                format!("MCP tool {} from server {name}", tool.name)
                            }),
                        input_schema: schema,
                    },
                    server: name.clone(),
                    tool: raw_name,
                    server_generation: server.generation,
                    cached_tool: tool.clone(),
                    inner: Arc::downgrade(&self.inner),
                    session: self.inner.cancel.clone(),
                }));
            }
        }
        if servers
            .values()
            .any(|server| (server.peer.is_some() || server.lazy.is_some()) && server.resources)
        {
            tools.extend(resources::tools(Arc::downgrade(&self.inner)));
        }
        tools
    }
}

fn origin_label(origin: &McpOrigin) -> String {
    match origin {
        McpOrigin::User(path) | McpOrigin::Project(path) => path.display().to_string(),
        McpOrigin::Extension(id) => id.clone(),
    }
}

fn server_oauth(
    home: Option<&Path>,
    definition: &McpServerDefinition,
    network: &NetworkConfig,
) -> Option<oauth::OAuthStore> {
    home.zip(definition.config.url.as_deref())
        .filter(|_| {
            definition.config.bearer_token_env_var.is_none()
                && !definition
                    .config
                    .http_headers
                    .keys()
                    .any(|key| key.eq_ignore_ascii_case("authorization"))
        })
        .map(|(home, url)| oauth::OAuthStore::new(home, &definition.name, url, network.clone()))
}

fn load_tool_cache_sync(home: Option<&Path>, use_cache: bool) -> cache::ToolCache {
    home.filter(|_| use_cache)
        .map(cache::load)
        .unwrap_or_default()
}

async fn load_tool_cache_async(home: Option<&Path>, use_cache: bool) -> cache::ToolCache {
    let Some(home) = home.filter(|_| use_cache).map(Path::to_owned) else {
        return cache::ToolCache::default();
    };
    tokio::task::spawn_blocking(move || cache::load(&home))
        .await
        .unwrap_or_default()
}

fn collect_definitions(config: &ModuleConfig, project: Option<&Path>) -> Vec<McpServerDefinition> {
    let mut definitions: Vec<_> = config
        .mcp_servers
        .iter()
        .map(|(name, server)| {
            let path = config.mcp_origins.get(name).cloned().unwrap_or_default();
            McpServerDefinition {
                name: name.clone(),
                config: server.clone(),
                origin: if project == Some(path.as_path()) {
                    McpOrigin::Project(path)
                } else {
                    McpOrigin::User(path)
                },
            }
        })
        .collect();
    if config.modules.get("mcp") == Some(&false) {
        for definition in &mut definitions {
            definition.config.enabled = Some(false);
        }
    }
    definitions
}

type InitialServerState = (
    ServerState,
    Vec<rmcp::model::Tool>,
    bool,
    Option<Arc<LazyServer>>,
);

fn initial_server_state(
    definition: &McpServerDefinition,
    cwd: &Path,
    network: &NetworkConfig,
    disabled: bool,
    elicitation: &Arc<dyn ElicitationHandler>,
    tool_cache: &cache::ToolCache,
) -> InitialServerState {
    if disabled {
        return (ServerState::Disabled, vec![], false, None);
    }
    if cache::is_stdio(&definition.config) {
        let fp = cache::fingerprint(definition, cwd, network);
        if let Some(entry) = tool_cache.servers.get(&fp) {
            return (
                ServerState::Ready,
                entry.tools.clone(),
                entry.resources,
                Some(Arc::new(LazyServer {
                    definition: definition.clone(),
                    cwd: cwd.to_owned(),
                    elicitation: elicitation.clone(),
                    fingerprint: fp,
                    connect_lock: Arc::new(tokio::sync::Mutex::new(())),
                })),
            );
        }
    }
    (ServerState::Starting, vec![], false, None)
}

fn server_diagnostics(definition: &McpServerDefinition, trusted: bool) -> Vec<String> {
    if !trusted {
        return vec!["Untrusted project server ignored".into()];
    }
    definition
        .config
        .unknown
        .keys()
        .map(|key| format!("Unknown MCP key: {key}"))
        .collect()
}

fn register_server(
    inner: &Arc<Inner>,
    definition: McpServerDefinition,
    cwd: &Path,
    project_trusted: bool,
    elicitation: &Arc<dyn ElicitationHandler>,
    tool_cache: &cache::ToolCache,
    replace_stopped: bool,
) -> bool {
    let name = definition.name.clone();
    let trusted = project_trusted || !matches!(definition.origin, McpOrigin::Project(_));
    let disabled = definition.config.enabled == Some(false) || !trusted;
    let oauth = server_oauth(inner.home.as_deref(), &definition, &inner.network);
    let origin = origin_label(&definition.origin);
    let mut servers = inner.servers.write().unwrap_or_else(|e| e.into_inner());
    let mut replaced_cancel = None;
    if let Some(existing) = servers.get_mut(&name) {
        let can_replace = replace_stopped
            && matches!(
                existing.status.state,
                ServerState::Stopped | ServerState::Failed
            );
        if !can_replace {
            existing
                .status
                .diagnostics
                .push(format!("Duplicate server from {origin} ignored"));
            return false;
        }
        replaced_cancel = Some(existing.cancel.clone());
    }
    let diagnostics = server_diagnostics(&definition, trusted);
    let timeout = tiechui_plugin_api::process::seconds(definition.config.tool_timeout_sec, 60.0)
        .unwrap_or(Duration::from_secs(60));
    let (state, tools, resources, lazy) = initial_server_state(
        &definition,
        cwd,
        &inner.network,
        disabled,
        elicitation,
        tool_cache,
    );
    let generation = inner.next_server_generation.fetch_add(1, Ordering::Relaxed);
    let server_cancel = inner.cancel.child_token();
    let spawn_eager = !disabled && lazy.is_none();
    servers.insert(
        name.clone(),
        Server {
            generation,
            definition: definition.clone(),
            cwd: cwd.to_owned(),
            elicitation: elicitation.clone(),
            cancel: server_cancel.clone(),
            oauth: oauth.clone(),
            status: ServerStatus {
                name,
                origin,
                state,
                tools: vec![],
                error: None,
                oauth: None,
                diagnostics,
            },
            peer: None,
            lazy,
            tools,
            tools_revision: 0,
            refresh_pending: false,
            resources,
            timeout,
            active_turns: Arc::new(Mutex::new(Vec::new())),
            retryable_http_startup: false,
            retry_attempts: 0,
            next_retry_at: None,
        },
    );
    drop(servers);
    if let Some(old_cancel) = replaced_cancel {
        old_cancel.cancel();
    }
    if spawn_eager {
        tokio::spawn(client::run_server(
            inner.clone(),
            client::ServerLease {
                generation,
                cancel: server_cancel,
            },
            definition,
            cwd.to_owned(),
            elicitation.clone(),
            oauth,
            None,
        ));
    }
    true
}

pub fn tool_name(server: &str, tool: &str, collision: bool) -> String {
    let name: String = format!("mcp__{server}__{tool}")
        .encode_utf16()
        .map(|c| {
            char::from_u32(u32::from(c))
                .filter(|c| c.is_ascii_alphanumeric() || *c == '_')
                .unwrap_or('_')
        })
        .collect();
    if name.len() <= 64 && !collision {
        return name;
    }
    let digest = Sha256::digest(format!("{server}\0{tool}").as_bytes());
    let hash = format!("{digest:x}");
    format!("{}_{}", &name[..name.len().min(55)], &hash[..8])
}

impl tiechui_plugin_api::ResourceProvider for McpModule {
    fn resources(
        &self,
        active: &[String],
        _: &[tiechui_plugin_api::protocol::Resource],
    ) -> Vec<tiechui_plugin_api::protocol::Resource> {
        use tiechui_plugin_api::protocol::{Resource, ResourceKind};
        self.statuses()
            .into_iter()
            .filter_map(|server| {
                let tools = server
                    .tools
                    .iter()
                    .filter(|name| active.contains(name))
                    .take(32)
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ");
                if tools.is_empty() {
                    return None;
                }
                let description =
                    format!("Tools: {}", tools.chars().take(1000).collect::<String>());
                Some(Resource {
                    source: Some("mcp".into()),
                    manual: false,
                    id: format!("mcp:{}", server.name),
                    kind: ResourceKind::Plugin,
                    name: server.name.clone(),
                    description: description.clone(),
                    path: None,
                    search_terms: vec![format!("mcp__{}", server.name)],
                    reference: format!(
                        "@{} (available MCP capabilities: {description})",
                        server.name
                    ),
                })
            })
            .collect()
    }
}
