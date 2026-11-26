//! Session-owned MCP clients and live tool contributions.

mod cache;
mod client;
mod http;
pub mod oauth;
mod output;
mod resources;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use rmcp::{Peer, RoleClient};
use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tiechui_plugin_api::model::ToolSpec;
use tiechui_plugin_api::process::{KillHandle, ProcessGroup};
use tiechui_plugin_api::protocol::CommandInfo;
use tiechui_plugin_api::tools::ToolSource;
use tiechui_plugin_api::{
    CancellationToken, Command, McpOrigin, McpServerDefinition, McpSource, Module, ModuleConfig,
    NetworkConfig, Registry, Tool, ToolError, async_trait, serde_json,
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
    oauth: Option<oauth::OAuthStore>,
    status: ServerStatus,
    peer: Option<Peer<RoleClient>>,
    lazy: Option<Arc<LazyServer>>,
    tools: Vec<rmcp::model::Tool>,
    resources: bool,
    timeout: Duration,
}

struct Inner {
    servers: RwLock<BTreeMap<String, Server>>,
    live_groups: Mutex<BTreeMap<u64, KillHandle>>,
    next_group_id: AtomicU64,
    cancel: CancellationToken,
    network: NetworkConfig,
    home: Option<PathBuf>,
}

impl Inner {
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

/// A file is one way to produce the same parsed contributions plugins provide.
pub struct FileMcpSource(pub Vec<McpServerDefinition>);
impl FileMcpSource {
    pub fn load(path: &Path, project: bool) -> Result<Self, ToolError> {
        #[derive(serde::Deserialize)]
        struct File {
            #[serde(default)]
            mcp_servers: BTreeMap<String, tiechui_plugin_api::McpServerConfig>,
        }
        let file: File = toml::from_str(&std::fs::read_to_string(path)?)
            .map_err(|_| ToolError(format!("{}: invalid MCP configuration", path.display())))?;
        Ok(Self(
            file.mcp_servers
                .into_iter()
                .map(|(name, config)| McpServerDefinition {
                    name,
                    config,
                    origin: if project {
                        McpOrigin::Project(path.into())
                    } else {
                        McpOrigin::User(path.into())
                    },
                })
                .collect(),
        ))
    }
}
impl McpSource for FileMcpSource {
    fn servers(&self) -> Vec<McpServerDefinition> {
        self.0.clone()
    }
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
            live_groups: Mutex::default(),
            next_group_id: AtomicU64::new(1),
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
                home,
                &tool_cache,
            );
        }
        module
    }

    #[allow(clippy::too_many_arguments)]
    pub fn from_config(
        config: &ModuleConfig,
        sources: &[Arc<dyn McpSource>],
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
            sources,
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
        sources: &[Arc<dyn McpSource>],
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
            sources,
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
        sources: &[Arc<dyn McpSource>],
        cwd: &Path,
        project: Option<&Path>,
        trusted: bool,
        cancel: CancellationToken,
        elicitation: Arc<dyn ElicitationHandler>,
        home: Option<&Path>,
    ) -> Self {
        Self::from_config_with_cache(
            config,
            sources,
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
        sources: &[Arc<dyn McpSource>],
        cwd: &Path,
        project: Option<&Path>,
        trusted: bool,
        cancel: CancellationToken,
        elicitation: Arc<dyn ElicitationHandler>,
        home: Option<&Path>,
        tool_cache: cache::ToolCache,
    ) -> Self {
        let definitions = collect_definitions(config, sources, project);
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
                let names: BTreeSet<_> = server
                    .tools
                    .iter()
                    .flat_map(|raw| {
                        [
                            tool_name(&status.name, &raw.name, false),
                            tool_name(&status.name, &raw.name, true),
                        ]
                    })
                    .collect();
                status.tools = tools
                    .iter()
                    .filter_map(|tool| {
                        let name = tool.spec().name.clone();
                        names.contains(&name).then_some(name)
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
}

impl Module for McpModule {
    fn id(&self) -> &'static str {
        "mcp"
    }
    fn register(&self, registry: &mut Registry, _: &ModuleConfig) -> Result<(), ToolError> {
        registry.register_tool_source(Arc::new(self.clone()));
        registry.register_resources(Arc::new(self.clone()));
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
        let mut counts = BTreeMap::<String, usize>::new();
        for (name, server) in servers.iter() {
            for tool in &server.tools {
                *counts
                    .entry(tool_name(name, &tool.name, false))
                    .or_default() += 1;
            }
        }
        let mut tools: Vec<Arc<dyn Tool>> = Vec::new();
        for (name, server) in servers.iter() {
            if server.peer.is_none() && server.lazy.is_none() {
                continue;
            }
            for tool in &server.tools {
                let base = tool_name(name, &tool.name, false);
                let mut schema = Value::Object((*tool.input_schema).clone());
                if let Some(schema) = schema.as_object_mut() {
                    schema.entry("type").or_insert(json!("object"));
                    schema.entry("properties").or_insert(json!({}));
                }
                tools.push(Arc::new(client::McpTool {
                    read_only: tool.annotations.as_ref().and_then(|a| a.read_only_hint)
                        == Some(true),
                    spec: ToolSpec {
                        name: tool_name(name, &tool.name, counts[&base] > 1),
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
                    tool: tool.name.to_string(),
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
        McpOrigin::Plugin { name, root, .. } => format!("plugin:{name}:{}", root.display()),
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

fn collect_definitions(
    config: &ModuleConfig,
    sources: &[Arc<dyn McpSource>],
    project: Option<&Path>,
) -> Vec<McpServerDefinition> {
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
    definitions.extend(sources.iter().flat_map(|source| source.servers()));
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

fn register_server(
    inner: &Arc<Inner>,
    definition: McpServerDefinition,
    cwd: &Path,
    project_trusted: bool,
    elicitation: &Arc<dyn ElicitationHandler>,
    home: Option<&Path>,
    tool_cache: &cache::ToolCache,
) {
    let name = definition.name.clone();
    let trusted = project_trusted
        || !matches!(
            definition.origin,
            McpOrigin::Project(_) | McpOrigin::Plugin { project: true, .. }
        );
    let disabled = definition.config.enabled == Some(false) || !trusted;
    let oauth = server_oauth(home, &definition, &inner.network);
    let origin = origin_label(&definition.origin);
    let mut servers = inner.servers.write().unwrap_or_else(|e| e.into_inner());
    if let Some(existing) = servers.get_mut(&name) {
        existing
            .status
            .diagnostics
            .push(format!("Duplicate server from {origin} ignored"));
        return;
    }
    let diagnostics = if !trusted {
        vec!["Untrusted project server ignored".into()]
    } else {
        definition
            .config
            .unknown
            .keys()
            .map(|key| format!("Unknown MCP key: {key}"))
            .collect()
    };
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
    let spawn_eager = !disabled && lazy.is_none();
    servers.insert(
        name.clone(),
        Server {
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
            resources,
            timeout,
        },
    );
    drop(servers);
    if spawn_eager {
        tokio::spawn(client::run_server(
            inner.clone(),
            definition,
            cwd.to_owned(),
            elicitation.clone(),
            oauth,
        ));
    }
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
                    owner: None,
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
