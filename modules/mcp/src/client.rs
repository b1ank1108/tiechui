use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use rmcp::model::{
    ClientConfig, ClientRequest, ElicitRequestParams, ElicitResult, ElicitationAction,
};
use rmcp::service::{
    NotificationContext, RequestContext, RoleClient, RunningService, serve_client_with_ct,
};
use rmcp::transport::{
    StreamableHttpClientTransport, streamable_http_client::StreamableHttpClientTransportConfig,
};
use rmcp::{ClientHandler, Peer};
use tiechui_plugin_api::model::{ToolCall, ToolSpec};
use tiechui_plugin_api::process::{ProcessGroup, deadline, seconds};
use tiechui_plugin_api::protocol::TurnId;
use tiechui_plugin_api::serde_json::{self, Value, json};
use tiechui_plugin_api::{
    CancellationToken, Concurrency, McpServerDefinition, Tool, ToolContext, ToolError, ToolOutput,
    async_trait,
};

use crate::{Inner, ServerState};

/// Answers server elicitations; hosts supply interactive or declining implementations.
#[async_trait]
pub trait ElicitationHandler: Send + Sync {
    async fn elicit(
        &self,
        server: &str,
        turn_id: Option<TurnId>,
        request: Value,
        cancel: CancellationToken,
    ) -> Result<Value, ToolError>;
}

pub struct DeclineElicitation;
#[async_trait]
impl ElicitationHandler for DeclineElicitation {
    async fn elicit(
        &self,
        _: &str,
        _: Option<TurnId>,
        _: Value,
        _: CancellationToken,
    ) -> Result<Value, ToolError> {
        Ok(json!({"action":"decline"}))
    }
}

fn unique_active_turn(active_turns: &Mutex<Vec<TurnId>>) -> Option<TurnId> {
    let turns = active_turns.lock().unwrap_or_else(|e| e.into_inner());
    let first = turns.first()?;
    turns
        .iter()
        .all(|turn| turn == first)
        .then(|| first.clone())
}

struct ActiveTurnGuard {
    active_turns: Arc<Mutex<Vec<TurnId>>>,
    turn_id: TurnId,
}

impl ActiveTurnGuard {
    fn push(active_turns: Arc<Mutex<Vec<TurnId>>>, turn_id: TurnId) -> Self {
        active_turns
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(turn_id.clone());
        Self {
            active_turns,
            turn_id,
        }
    }
}

impl Drop for ActiveTurnGuard {
    fn drop(&mut self) {
        let mut turns = self.active_turns.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pos) = turns.iter().rposition(|turn| turn == &self.turn_id) {
            turns.swap_remove(pos);
        }
    }
}

fn filter_tools(tools: &mut Vec<rmcp::model::Tool>, config: &tiechui_plugin_api::McpServerConfig) {
    tools.retain(|tool| {
        let tool = tool.name.as_ref();
        !config.disabled_tools.iter().any(|name| name == tool)
            && config
                .enabled_tools
                .as_ref()
                .is_none_or(|names| names.iter().any(|name| name == tool))
    });
}

fn apply_refreshed_tools(
    inner: &Inner,
    server_name: &str,
    generation: u64,
    tools: &[rmcp::model::Tool],
) -> Option<(bool, u64, u64)> {
    let mut servers = inner.servers.write().unwrap_or_else(|e| e.into_inner());
    let server = servers.get_mut(server_name)?;
    if server.generation != generation
        || server.status.state != ServerState::Ready
        || server.peer.is_none()
    {
        return None;
    }
    server.tools = tools.to_vec();
    server.tools_revision = server.tools_revision.saturating_add(1);
    Some((
        server.resources,
        server.tools_revision,
        crate::cache::next_write_seq(),
    ))
}

enum RefreshReadiness {
    Ready,
    DeferredUntilReady,
    Stopped,
}

fn check_refresh_readiness(inner: &Inner, server_name: &str, generation: u64) -> RefreshReadiness {
    let mut servers = inner.servers.write().unwrap_or_else(|e| e.into_inner());
    let Some(server) = servers
        .get_mut(server_name)
        .filter(|server| server.generation == generation)
    else {
        return RefreshReadiness::Stopped;
    };
    match server.status.state {
        ServerState::Ready if server.peer.is_some() => RefreshReadiness::Ready,
        ServerState::Starting => {
            server.refresh_pending = true;
            RefreshReadiness::DeferredUntilReady
        }
        ServerState::Ready if server.lazy.is_some() => {
            server.refresh_pending = true;
            RefreshReadiness::DeferredUntilReady
        }
        _ => RefreshReadiness::Stopped,
    }
}

#[derive(Default)]
struct RefreshState {
    running: bool,
    dirty: bool,
}

pub(super) struct ToolRefresher {
    server: String,
    generation: u64,
    definition: McpServerDefinition,
    cwd: PathBuf,
    inner: Weak<Inner>,
    server_cancel: CancellationToken,
    state: Mutex<RefreshState>,
    idle: tokio::sync::Notify,
}

struct RefreshRunGuard {
    refresher: Arc<ToolRefresher>,
    active: bool,
}

impl Drop for RefreshRunGuard {
    fn drop(&mut self) {
        if self.active {
            let mut state = self
                .refresher
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            state.running = false;
            drop(state);
            self.refresher.idle.notify_waiters();
        }
    }
}

impl ToolRefresher {
    fn trigger(self: &Arc<Self>, peer: Peer<RoleClient>) {
        {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.running {
                state.dirty = true;
                return;
            }
            state.running = true;
            state.dirty = false;
        }
        let refresher = Arc::clone(self);
        tokio::spawn(async move {
            refresher.run_loop(peer).await;
        });
    }

    async fn wait_until_idle(&self, cancel: &CancellationToken) -> Result<(), ToolError> {
        loop {
            let notified = self.idle.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                if !state.running && !state.dirty {
                    return Ok(());
                }
            }
            tokio::select! {
                biased;
                _ = self.server_cancel.cancelled() => return Err(ToolError("MCP session stopped".into())),
                _ = cancel.cancelled() => return Err(ToolError("Operation aborted".into())),
                _ = &mut notified => {}
            }
        }
    }

    async fn run_loop(self: Arc<Self>, peer: Peer<RoleClient>) {
        let mut guard = RefreshRunGuard {
            refresher: Arc::clone(&self),
            active: true,
        };
        loop {
            if self.server_cancel.is_cancelled() {
                let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                state.running = false;
                state.dirty = false;
                guard.active = false;
                drop(state);
                self.idle.notify_waiters();
                break;
            }
            if let Some(inner) = self.inner.upgrade()
                && matches!(
                    check_refresh_readiness(&inner, &self.server, self.generation),
                    RefreshReadiness::Ready
                )
            {
                let timeout = seconds(self.definition.config.startup_timeout_sec, 10.0)
                    .unwrap_or(Duration::from_secs(10));
                if let Ok(mut tools) = deadline(timeout, self.server_cancel.clone(), async {
                    peer.list_all_tools().await.map_err(error)
                })
                .await
                {
                    filter_tools(&mut tools, &self.definition.config);
                    if let Some((resources, tools_revision, write_seq)) =
                        apply_refreshed_tools(&inner, &self.server, self.generation, &tools)
                    {
                        spawn_save_stdio_cache(
                            Arc::clone(&inner),
                            self.server.clone(),
                            ServerLease {
                                generation: self.generation,
                                cancel: self.server_cancel.clone(),
                            },
                            tools_revision,
                            write_seq,
                            self.definition.clone(),
                            self.cwd.clone(),
                            tools,
                            resources,
                        );
                    }
                }
            }
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.dirty && !self.server_cancel.is_cancelled() && self.inner.strong_count() > 0 {
                state.dirty = false;
                continue;
            }
            state.running = false;
            state.dirty = false;
            guard.active = false;
            drop(state);
            self.idle.notify_waiters();
            break;
        }
    }
}

struct Handler {
    server: String,
    elicitation: Arc<dyn ElicitationHandler>,
    active_turns: Arc<Mutex<Vec<TurnId>>>,
    refresher: Arc<ToolRefresher>,
}
impl ClientHandler for Handler {
    fn get_info(&self) -> ClientConfig {
        let mut info = ClientConfig::default();
        info.client_info.name = "tiechui".into();
        info.client_info.version = env!("CARGO_PKG_VERSION").into();
        info.capabilities =
            serde_json::from_value(json!({"elicitation":{"form":{},"url":{}}})).unwrap_or_default();
        info
    }

    async fn create_elicitation(
        &self,
        request: ElicitRequestParams,
        context: RequestContext<RoleClient>,
    ) -> Result<ElicitResult, rmcp::ErrorData> {
        let turn_id = unique_active_turn(&self.active_turns);
        let request = serde_json::to_value(request).unwrap_or(Value::Null);
        let response = tokio::select! {
            _ = context.ct.cancelled() => None,
            result = self.elicitation.elicit(&self.server, turn_id, request, context.ct.clone()) => result.ok(),
        };
        Ok(response
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_else(|| ElicitResult::new(ElicitationAction::Decline)))
    }

    async fn on_tool_list_changed(&self, context: NotificationContext<RoleClient>) {
        self.refresher.trigger(context.peer);
    }
}

async fn connect(
    inner: &Arc<Inner>,
    definition: &McpServerDefinition,
    cwd: PathBuf,
    handler: Handler,
    cancel: CancellationToken,
    oauth: Option<crate::oauth::OAuthStore>,
    retryable_probe: Option<Arc<AtomicBool>>,
) -> Result<(RunningService<RoleClient, Handler>, Option<ProcessGroup>), ToolError> {
    let config = &definition.config;
    let network = &inner.network;
    if definition.name.is_empty()
        || !definition
            .name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        return Err(ToolError(
            "Invalid MCP server name; use letters, digits, '_' and '-'".into(),
        ));
    }
    match (&config.command, &config.url) {
        (Some(command), None) => {
            let mut env = network.subprocess_env();
            for (key, value) in &config.env {
                env.insert(key.clone(), value.clone());
            }
            let mut group = ProcessGroup::spawn(
                std::path::Path::new(command),
                &config.args,
                &config.cwd.as_ref().map_or(cwd.clone(), |p| cwd.join(p)),
                &config.env_vars,
                &env,
            )?;
            inner.track_group(&mut group);
            let stdout = group
                .take_stdout()
                .ok_or_else(|| ToolError("MCP stdout unavailable".into()))?;
            let stdin = group
                .take_stdin()
                .ok_or_else(|| ToolError("MCP stdin unavailable".into()))?;
            let service = serve_client_with_ct(handler, (stdout, stdin), cancel)
                .await
                .map_err(error)?;
            Ok((service, Some(group)))
        }
        (None, Some(url)) => {
            let parsed =
                reqwest::Url::parse(url).map_err(|_| ToolError("Invalid MCP URL".into()))?;
            if !matches!(parsed.scheme(), "http" | "https") {
                return Err(ToolError("MCP URL must use HTTP or HTTPS".into()));
            }
            let mut transport = StreamableHttpClientTransportConfig::with_uri(url.clone());
            for (name, value) in &config.http_headers {
                if matches!(
                    name.to_ascii_lowercase().as_str(),
                    "accept" | "content-type" | "mcp-session-id" | "last-event-id"
                ) {
                    return Err(ToolError(format!("Reserved MCP HTTP header: {name}")));
                }
                transport.custom_headers.insert(
                    name.parse()
                        .map_err(|_| ToolError(format!("Invalid HTTP header name: {name}")))?,
                    value
                        .parse()
                        .map_err(|_| ToolError(format!("Invalid HTTP header value for {name}")))?,
                );
            }
            if let Some(key) = &config.bearer_token_env_var {
                let token = std::env::var(key)
                    .ok()
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        ToolError(format!(
                            "MCP bearer token environment variable {key} is unset or empty"
                        ))
                    })?;
                transport.auth_header = Some(token);
            }
            let http = network
                .apply(reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()))
                .map_err(ToolError)?
                .build()
                .map_err(error)?;
            let transport = StreamableHttpClientTransport::with_client(
                crate::http::HttpClient {
                    client: http,
                    oauth,
                    cancel: cancel.clone(),
                    retryable: retryable_probe,
                },
                transport,
            );
            let service = serve_client_with_ct(handler, transport, cancel)
                .await
                .map_err(error)?;
            Ok((service, None))
        }
        _ => Err(ToolError(
            "MCP server needs exactly one of command or url".into(),
        )),
    }
}

#[derive(Clone)]
pub(super) struct ServerLease {
    pub(super) generation: u64,
    pub(super) cancel: CancellationToken,
}

type ConnectedServer = (
    RunningService<RoleClient, Handler>,
    Option<ProcessGroup>,
    Vec<rmcp::model::Tool>,
    bool,
    Duration,
    Arc<ToolRefresher>,
);

struct StartupError {
    error: ToolError,
    retryable_http: bool,
}

fn http_retry_backoff(attempts: u32) -> Duration {
    if attempts == 0 {
        Duration::ZERO
    } else {
        Duration::from_secs(2u64.saturating_pow((attempts - 1).min(4)).min(30))
    }
}

async fn connect_and_discover(
    inner: &Arc<Inner>,
    lease: &ServerLease,
    definition: &McpServerDefinition,
    cwd: PathBuf,
    elicitation: Arc<dyn ElicitationHandler>,
    oauth: Option<crate::oauth::OAuthStore>,
) -> Result<ConnectedServer, StartupError> {
    let name = definition.name.clone();
    let is_http = definition.config.url.is_some();
    let retryable_probe = is_http.then(|| Arc::new(AtomicBool::new(false)));
    let startup_timeout =
        seconds(definition.config.startup_timeout_sec, 10.0).map_err(|error| StartupError {
            error,
            retryable_http: false,
        })?;
    let tool_timeout =
        seconds(definition.config.tool_timeout_sec, 60.0).map_err(|error| StartupError {
            error,
            retryable_http: false,
        })?;
    let active_turns = inner.active_turns(&name);
    let probe_for_connect = retryable_probe.clone();
    let startup = async {
        let refresher = Arc::new(ToolRefresher {
            server: name.clone(),
            generation: lease.generation,
            definition: definition.clone(),
            cwd: cwd.clone(),
            inner: Arc::downgrade(inner),
            server_cancel: lease.cancel.clone(),
            state: Mutex::default(),
            idle: tokio::sync::Notify::new(),
        });
        let handler = Handler {
            server: name,
            elicitation,
            active_turns,
            refresher: Arc::clone(&refresher),
        };
        let (service, group) = connect(
            inner,
            definition,
            cwd,
            handler,
            lease.cancel.child_token(),
            oauth,
            probe_for_connect,
        )
        .await?;
        let info = service.peer_info();
        let resources = info
            .as_ref()
            .is_some_and(|info| info.capabilities.resources.is_some());
        let mut tools = if info
            .as_ref()
            .is_some_and(|info| info.capabilities.tools.is_some())
        {
            service.list_all_tools().await.map_err(error)?
        } else {
            vec![]
        };
        filter_tools(&mut tools, &definition.config);
        Ok::<_, ToolError>((service, group, tools, resources, tool_timeout, refresher))
    };
    deadline(startup_timeout, lease.cancel.clone(), startup)
        .await
        .map_err(|error| {
            let timed_out =
                is_http && !lease.cancel.is_cancelled() && error.0.contains("timed out");
            let http_transient = retryable_probe
                .as_ref()
                .is_some_and(|flag| flag.load(Ordering::Relaxed));
            StartupError {
                error,
                retryable_http: timed_out || http_transient,
            }
        })
}

fn cache_snapshot_is_current(
    inner: &Inner,
    server_name: &str,
    lease: &ServerLease,
    expected_revision: u64,
) -> bool {
    !lease.cancel.is_cancelled()
        && inner
            .servers
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(server_name)
            .is_some_and(|server| {
                server.generation == lease.generation && server.tools_revision == expected_revision
            })
}

#[allow(clippy::too_many_arguments)]
async fn save_stdio_cache_guarded(
    inner: Arc<Inner>,
    server_name: String,
    lease: ServerLease,
    expected_revision: u64,
    write_seq: u64,
    definition: &McpServerDefinition,
    cwd: &std::path::Path,
    tools: &[rmcp::model::Tool],
    resources: bool,
) {
    if let Some(home) = &inner.home
        && crate::cache::is_stdio(&definition.config)
    {
        let home = home.clone();
        let fp = crate::cache::fingerprint(definition, cwd, &inner.network);
        let tools = tools.to_vec();
        let _ = tokio::task::spawn_blocking(move || {
            crate::cache::save_entry_guarded(&home, &fp, &tools, resources, write_seq, || {
                cache_snapshot_is_current(&inner, &server_name, &lease, expected_revision)
            });
        })
        .await;
    }
}

#[allow(clippy::too_many_arguments)]
fn spawn_save_stdio_cache(
    inner: Arc<Inner>,
    server_name: String,
    lease: ServerLease,
    expected_revision: u64,
    write_seq: u64,
    definition: McpServerDefinition,
    cwd: PathBuf,
    tools: Vec<rmcp::model::Tool>,
    resources: bool,
) {
    if inner.home.is_none() || !crate::cache::is_stdio(&definition.config) {
        return;
    }
    tokio::spawn(async move {
        save_stdio_cache_guarded(
            inner,
            server_name,
            lease,
            expected_revision,
            write_seq,
            &definition,
            &cwd,
            &tools,
            resources,
        )
        .await;
    });
}

fn finish_server(
    inner: &Inner,
    name: &str,
    lease: &ServerLease,
    result: Result<(), ToolError>,
    retryable_http: bool,
) {
    let mut servers = inner.servers.write().unwrap_or_else(|e| e.into_inner());
    if let Some(server) = servers
        .get_mut(name)
        .filter(|server| server.generation == lease.generation)
    {
        server.peer = None;
        server.lazy = None;
        server.tools.clear();
        server.resources = false;
        let stopped = lease.cancel.is_cancelled();
        server.status.state = if stopped {
            ServerState::Stopped
        } else {
            ServerState::Failed
        };
        server.status.error = result.err().map(|e| inner.network.redact(e.0));
        if !stopped && retryable_http && server.definition.config.url.is_some() {
            server.retryable_http_startup = true;
            server.next_retry_at = Some(Instant::now() + http_retry_backoff(server.retry_attempts));
        } else {
            server.retryable_http_startup = false;
            server.next_retry_at = None;
        }
    }
}

async fn monitor_server(
    inner: Arc<Inner>,
    name: String,
    lease: ServerLease,
    service: RunningService<RoleClient, Handler>,
    group: Option<ProcessGroup>,
) {
    let stopped = service.cancellation_token();
    let result = tokio::select! {
        _ = lease.cancel.cancelled() => { stopped.cancel(); Ok(()) },
        result = service.waiting() => Err(ToolError(format!("MCP connection closed: {result:?}"))),
    };
    if let Some(mut group) = group {
        group.kill_and_wait().await;
    }
    finish_server(&inner, &name, &lease, result, false);
}

struct ConnectedPayload {
    peer: Peer<RoleClient>,
    tools: Vec<rmcp::model::Tool>,
    resources: bool,
    timeout: Duration,
}

struct InstalledServer {
    needs_refresh: bool,
    tools_revision: u64,
    write_seq: u64,
}

fn install_connected_server(
    inner: &Inner,
    name: &str,
    lease: &ServerLease,
    payload: ConnectedPayload,
) -> Option<InstalledServer> {
    if lease.cancel.is_cancelled() {
        return None;
    }
    let mut servers = inner.servers.write().unwrap_or_else(|e| e.into_inner());
    let server = servers
        .get_mut(name)
        .filter(|server| server.generation == lease.generation)?;
    server.status.state = ServerState::Ready;
    server.status.error = None;
    server.retryable_http_startup = false;
    server.retry_attempts = 0;
    server.next_retry_at = None;
    server.peer = Some(payload.peer);
    server.lazy = None;
    server.tools = payload.tools;
    server.resources = payload.resources;
    server.timeout = payload.timeout;
    server.tools_revision = server.tools_revision.saturating_add(1);
    let needs_refresh = std::mem::take(&mut server.refresh_pending);
    Some(InstalledServer {
        needs_refresh,
        tools_revision: server.tools_revision,
        write_seq: crate::cache::next_write_seq(),
    })
}

pub(super) async fn run_server(
    inner: Arc<Inner>,
    lease: ServerLease,
    definition: McpServerDefinition,
    cwd: PathBuf,
    elicitation: Arc<dyn ElicitationHandler>,
    oauth: Option<crate::oauth::OAuthStore>,
    startup_done: Option<tokio::sync::oneshot::Sender<()>>,
) {
    let name = definition.name.clone();
    let outcome = tokio::select! {
        biased;
        _ = lease.cancel.cancelled() => Err(StartupError {
            error: ToolError("MCP session stopped".into()),
            retryable_http: false,
        }),
        result = connect_and_discover(
            &inner,
            &lease,
            &definition,
            cwd.clone(),
            elicitation,
            oauth,
        ) => result,
    };
    match outcome {
        Ok((service, mut group, tools, resources, timeout, refresher)) => {
            let initial_seq = crate::cache::next_write_seq();
            if cache_snapshot_is_current(&inner, &name, &lease, 0) {
                save_stdio_cache_guarded(
                    Arc::clone(&inner),
                    name.clone(),
                    lease.clone(),
                    0,
                    initial_seq,
                    &definition,
                    &cwd,
                    &tools,
                    resources,
                )
                .await;
            }
            let Some(installed) = install_connected_server(
                &inner,
                &name,
                &lease,
                ConnectedPayload {
                    peer: service.peer().clone(),
                    tools: tools.clone(),
                    resources,
                    timeout,
                },
            ) else {
                service.cancellation_token().cancel();
                if let Some(group) = group.as_mut() {
                    group.kill_and_wait().await;
                }
                if let Some(done) = startup_done {
                    let _ = done.send(());
                }
                return;
            };
            if installed.needs_refresh {
                refresher.trigger(service.peer().clone());
            }
            if let Some(done) = startup_done {
                let _ = done.send(());
            }
            monitor_server(inner, name, lease, service, group).await;
        }
        Err(StartupError {
            error,
            retryable_http,
        }) => {
            finish_server(&inner, &name, &lease, Err(error), retryable_http);
            if let Some(done) = startup_done {
                let _ = done.send(());
            }
        }
    }
}

type PermissionAnnotations = (Option<bool>, Option<bool>, Option<bool>, Option<bool>);

fn permission_annotations(tool: &rmcp::model::Tool) -> PermissionAnnotations {
    tool.annotations
        .as_ref()
        .map_or((None, None, None, None), |annotations| {
            (
                annotations.read_only_hint,
                annotations.destructive_hint,
                annotations.idempotent_hint,
                annotations.open_world_hint,
            )
        })
}

#[derive(Clone, Copy)]
pub(super) struct ExpectedTool<'a> {
    pub tool: &'a rmcp::model::Tool,
    pub server_generation: u64,
}

fn check_tool_drift(
    server_name: &str,
    expected: &rmcp::model::Tool,
    fresh: &[rmcp::model::Tool],
) -> Result<(), ToolError> {
    let Some(actual) = fresh.iter().find(|tool| tool.name == expected.name) else {
        return Err(ToolError(format!(
            "Cached MCP tool '{}' on server '{}' is no longer available after connecting; refreshed tool cache. Retry with the updated tool list.",
            expected.name, server_name
        )));
    };
    if actual.input_schema != expected.input_schema {
        return Err(ToolError(format!(
            "Cached MCP tool '{}' on server '{}' changed its input schema after connecting; refreshed tool cache. Retry with the updated tool schema.",
            expected.name, server_name
        )));
    }
    if permission_annotations(actual) != permission_annotations(expected) {
        return Err(ToolError(format!(
            "MCP tool '{}' on server '{}' changed its permission annotations after approval; retry to re-evaluate permissions.",
            expected.name, server_name
        )));
    }
    Ok(())
}

fn connected_peer(
    inner: &Inner,
    server_name: &str,
    expected: Option<ExpectedTool<'_>>,
) -> Result<Option<(Peer<RoleClient>, bool, Duration)>, ToolError> {
    let servers = inner.servers.read().unwrap_or_else(|e| e.into_inner());
    let Some(server) = servers.get(server_name) else {
        return Err(ToolError(format!("Unknown MCP server {server_name}")));
    };
    if let Some(expected) = expected
        && server.generation != expected.server_generation
    {
        return Err(ToolError(format!(
            "MCP server '{server_name}' reconnected or changed generation after approval; retry to re-evaluate permissions."
        )));
    }
    let Some(peer) = &server.peer else {
        return Ok(None);
    };
    if let Some(expected) = expected {
        check_tool_drift(server_name, expected.tool, &server.tools)?;
    }
    Ok(Some((peer.clone(), server.resources, server.timeout)))
}

async fn commit_lazy_connection(
    inner: &Arc<Inner>,
    server_name: &str,
    lease: ServerLease,
    lazy: &crate::LazyServer,
    connected: ConnectedServer,
    call_cancel: &CancellationToken,
) -> Result<(), ToolError> {
    let (service, mut group, tools, resources, timeout, refresher) = connected;
    let peer = service.peer().clone();
    let Some(installed) = install_connected_server(
        inner,
        server_name,
        &lease,
        ConnectedPayload {
            peer: peer.clone(),
            tools: tools.clone(),
            resources,
            timeout,
        },
    ) else {
        service.cancellation_token().cancel();
        if let Some(group) = group.as_mut() {
            group.kill_and_wait().await;
        }
        return Err(ToolError(format!("MCP server {server_name} stopped")));
    };
    if let Some(home) = &inner.home {
        let home = home.clone();
        let fp = lazy.fingerprint.clone();
        let cached_tools = tools.clone();
        let inner_for_save = Arc::clone(inner);
        let server_for_save = server_name.to_owned();
        let lease_for_save = lease.clone();
        let expected_rev = installed.tools_revision;
        let write_seq = installed.write_seq;
        let _ = tokio::task::spawn_blocking(move || {
            crate::cache::save_entry_guarded(
                &home,
                &fp,
                &cached_tools,
                resources,
                write_seq,
                || {
                    cache_snapshot_is_current(
                        &inner_for_save,
                        &server_for_save,
                        &lease_for_save,
                        expected_rev,
                    )
                },
            );
        })
        .await;
    }
    if installed.needs_refresh {
        refresher.trigger(peer.clone());
    }
    tokio::spawn(monitor_server(
        inner.clone(),
        server_name.to_owned(),
        lease,
        service,
        group,
    ));
    refresher.wait_until_idle(call_cancel).await?;
    Ok(())
}

pub(super) async fn ensure_connected(
    inner: &Arc<Inner>,
    server_name: &str,
    expected: Option<ExpectedTool<'_>>,
    call_cancel: &CancellationToken,
) -> Result<(Peer<RoleClient>, bool, Duration), ToolError> {
    if let Some(ready) = connected_peer(inner, server_name, expected)? {
        return Ok(ready);
    }
    let (lazy, lease) = {
        let servers = inner.servers.read().unwrap_or_else(|e| e.into_inner());
        let server = servers
            .get(server_name)
            .ok_or_else(|| ToolError(format!("Unknown MCP server {server_name}")))?;
        if let Some(expected) = expected
            && server.generation != expected.server_generation
        {
            return Err(ToolError(format!(
                "MCP server '{server_name}' reconnected or changed generation after approval; retry to re-evaluate permissions."
            )));
        }
        let lazy = server
            .lazy
            .clone()
            .ok_or_else(|| ToolError(format!("MCP server {server_name} is not connected")))?;
        (
            lazy,
            ServerLease {
                generation: server.generation,
                cancel: server.cancel.clone(),
            },
        )
    };

    let _guard = tokio::select! {
        biased;
        _ = lease.cancel.cancelled() => return Err(ToolError("MCP session stopped".into())),
        _ = call_cancel.cancelled() => return Err(ToolError("Operation aborted".into())),
        guard = lazy.connect_lock.lock() => guard,
    };
    if let Some(ready) = connected_peer(inner, server_name, expected)? {
        return Ok(ready);
    }
    let outcome = tokio::select! {
        biased;
        _ = lease.cancel.cancelled() => Err(ToolError("MCP session stopped".into())),
        _ = call_cancel.cancelled() => Err(ToolError("Operation aborted".into())),
        result = connect_and_discover(
            inner,
            &lease,
            &lazy.definition,
            lazy.cwd.clone(),
            lazy.elicitation.clone(),
            None,
        ) => result.map_err(|err| err.error),
    };
    let connected = match outcome {
        Ok(connected) => connected,
        Err(error) => {
            if !call_cancel.is_cancelled() || lease.cancel.is_cancelled() {
                finish_server(
                    inner,
                    server_name,
                    &lease,
                    Err(ToolError(error.0.clone())),
                    false,
                );
            }
            return Err(error);
        }
    };
    commit_lazy_connection(inner, server_name, lease, &lazy, connected, call_cancel).await?;
    connected_peer(inner, server_name, expected)?
        .ok_or_else(|| ToolError(format!("MCP server {server_name} is not connected")))
}

fn error(error: impl std::fmt::Display) -> ToolError {
    ToolError(tiechui_plugin_api::redact_proxy_secrets(&error.to_string()))
}

pub(super) async fn request(
    peer: &Peer<RoleClient>,
    method: &str,
    params: Value,
    timeout: Duration,
    cancel: CancellationToken,
    session: CancellationToken,
) -> Result<Value, ToolError> {
    let request: ClientRequest =
        serde_json::from_value(json!({"method":method,"params":params})).map_err(error)?;
    tiechui_plugin_api::process::request(peer, request, timeout, cancel, session, None).await
}

pub(super) struct McpTool {
    pub read_only: bool,
    pub spec: ToolSpec,
    pub server: String,
    pub tool: String,
    pub server_generation: u64,
    pub cached_tool: rmcp::model::Tool,
    pub inner: Weak<Inner>,
    pub session: CancellationToken,
}
#[async_trait]
impl Tool for McpTool {
    fn programmatic(&self) -> bool {
        true
    }
    fn deferrable(&self) -> bool {
        true
    }
    fn read_only(&self) -> bool {
        self.read_only
    }
    fn remote_identity(&self) -> Option<(String, String)> {
        Some((self.server.clone(), self.tool.clone()))
    }
    fn verify_dispatch(&self) -> Result<(), ToolError> {
        let inner = self
            .inner
            .upgrade()
            .ok_or_else(|| ToolError("MCP session ended".into()))?;
        let servers = inner.servers.read().unwrap_or_else(|e| e.into_inner());
        let server = servers
            .get(&self.server)
            .ok_or_else(|| ToolError(format!("Unknown MCP server {}", self.server)))?;
        if server.generation != self.server_generation {
            return Err(ToolError(format!(
                "MCP server '{}' reconnected or changed generation after approval; retry to re-evaluate permissions.",
                self.server
            )));
        }
        if server.peer.is_none() && server.lazy.is_none() {
            return Err(ToolError(format!(
                "MCP server {} is not connected",
                self.server
            )));
        }
        check_tool_drift(&self.server, &self.cached_tool, &server.tools)
    }
    fn source(&self) -> Option<String> {
        Some(format!("MCP server: {}", self.server))
    }
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }
    fn concurrency(&self, _: &Value) -> Concurrency {
        if self.read_only {
            Concurrency::Shared
        } else {
            Concurrency::Exclusive
        }
    }
    async fn run(&self, call: ToolCall, ctx: ToolContext) -> Result<ToolOutput, ToolError> {
        let inner = self
            .inner
            .upgrade()
            .ok_or_else(|| ToolError("MCP session ended".into()))?;
        let expected = ExpectedTool {
            tool: &self.cached_tool,
            server_generation: self.server_generation,
        };
        let (peer, readable_resources, timeout) =
            ensure_connected(&inner, &self.server, Some(expected), &ctx.cancel).await?;
        let _active_turn =
            ActiveTurnGuard::push(inner.active_turns(&self.server), ctx.scope.turn_id);
        let result = request(
            &peer,
            "tools/call",
            json!({"name":self.tool,"arguments":call.arguments}),
            timeout,
            ctx.cancel,
            self.session.clone(),
        )
        .await?;
        crate::output::convert(&self.server, &self.tool, result, readable_resources)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn active_turn_guard_resolves_only_single_unique_turn_id() {
        let turns = Arc::new(Mutex::new(Vec::new()));
        assert_eq!(unique_active_turn(&turns), None);

        let side_a = ActiveTurnGuard::push(turns.clone(), TurnId("side-1".into()));
        assert_eq!(unique_active_turn(&turns), Some(TurnId("side-1".into())));

        let side_b = ActiveTurnGuard::push(turns.clone(), TurnId("side-1".into()));
        assert_eq!(unique_active_turn(&turns), Some(TurnId("side-1".into())));

        let main = ActiveTurnGuard::push(turns.clone(), TurnId("main-1".into()));
        assert_eq!(unique_active_turn(&turns), None);

        drop(main);
        assert_eq!(unique_active_turn(&turns), Some(TurnId("side-1".into())));

        drop(side_a);
        assert_eq!(unique_active_turn(&turns), Some(TurnId("side-1".into())));

        drop(side_b);
        assert_eq!(unique_active_turn(&turns), None);
    }
}
