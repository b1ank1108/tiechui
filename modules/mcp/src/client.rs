use std::path::PathBuf;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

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
) -> Option<bool> {
    let mut servers = inner.servers.write().unwrap_or_else(|e| e.into_inner());
    let server = servers.get_mut(server_name)?;
    if server.generation != generation
        || server.status.state != ServerState::Ready
        || server.peer.is_none()
    {
        return None;
    }
    server.tools = tools.to_vec();
    Some(server.resources)
}

struct Handler {
    server: String,
    generation: u64,
    definition: McpServerDefinition,
    cwd: PathBuf,
    inner: Weak<Inner>,
    server_cancel: CancellationToken,
    elicitation: Arc<dyn ElicitationHandler>,
    active_turns: Arc<Mutex<Vec<TurnId>>>,
    refresh_lock: Arc<tokio::sync::Mutex<()>>,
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
        let _guard = self.refresh_lock.lock().await;
        let Some(inner) = self.inner.upgrade() else {
            return;
        };
        if self.server_cancel.is_cancelled() {
            return;
        }
        let timeout = seconds(self.definition.config.startup_timeout_sec, 10.0)
            .unwrap_or(Duration::from_secs(10));
        let Ok(mut tools) = deadline(timeout, self.server_cancel.clone(), async {
            context.peer.list_all_tools().await.map_err(error)
        })
        .await
        else {
            return;
        };
        filter_tools(&mut tools, &self.definition.config);
        if let Some(resources) =
            apply_refreshed_tools(&inner, &self.server, self.generation, &tools)
        {
            save_stdio_cache(&inner, &self.definition, &self.cwd, &tools, resources).await;
        }
    }
}

async fn connect(
    inner: &Arc<Inner>,
    definition: &McpServerDefinition,
    cwd: PathBuf,
    handler: Handler,
    cancel: CancellationToken,
    oauth: Option<crate::oauth::OAuthStore>,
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
                crate::http::HttpClient(http, oauth, cancel.clone()),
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
);

async fn connect_and_discover(
    inner: &Arc<Inner>,
    lease: &ServerLease,
    definition: &McpServerDefinition,
    cwd: PathBuf,
    elicitation: Arc<dyn ElicitationHandler>,
    oauth: Option<crate::oauth::OAuthStore>,
) -> Result<ConnectedServer, ToolError> {
    let name = definition.name.clone();
    let startup_timeout = seconds(definition.config.startup_timeout_sec, 10.0)?;
    let tool_timeout = seconds(definition.config.tool_timeout_sec, 60.0)?;
    let active_turns = inner.active_turns(&name);
    let startup = async {
        let handler = Handler {
            server: name,
            generation: lease.generation,
            definition: definition.clone(),
            cwd: cwd.clone(),
            inner: Arc::downgrade(inner),
            server_cancel: lease.cancel.clone(),
            elicitation,
            active_turns,
            refresh_lock: Arc::new(tokio::sync::Mutex::new(())),
        };
        let (service, group) = connect(
            inner,
            definition,
            cwd,
            handler,
            lease.cancel.child_token(),
            oauth,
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
        Ok::<_, ToolError>((service, group, tools, resources, tool_timeout))
    };
    deadline(startup_timeout, lease.cancel.clone(), startup).await
}

async fn save_stdio_cache(
    inner: &Inner,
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
            crate::cache::save_entry(&home, &fp, &tools, resources);
        })
        .await;
    }
}

fn finish_server(inner: &Inner, name: &str, lease: &ServerLease, result: Result<(), ToolError>) {
    let mut servers = inner.servers.write().unwrap_or_else(|e| e.into_inner());
    if let Some(server) = servers
        .get_mut(name)
        .filter(|server| server.generation == lease.generation)
    {
        server.peer = None;
        server.lazy = None;
        server.tools.clear();
        server.resources = false;
        server.status.state = if lease.cancel.is_cancelled() {
            ServerState::Stopped
        } else {
            ServerState::Failed
        };
        server.status.error = result.err().map(|e| inner.network.redact(e.0));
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
    finish_server(&inner, &name, &lease, result);
}

struct ConnectedPayload {
    peer: Peer<RoleClient>,
    tools: Vec<rmcp::model::Tool>,
    resources: bool,
    timeout: Duration,
}

fn lease_is_active(inner: &Inner, name: &str, lease: &ServerLease) -> bool {
    !lease.cancel.is_cancelled()
        && inner
            .servers
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(name)
            .is_some_and(|server| server.generation == lease.generation)
}

fn install_connected_server(
    inner: &Inner,
    name: &str,
    lease: &ServerLease,
    payload: ConnectedPayload,
) -> bool {
    if lease.cancel.is_cancelled() {
        return false;
    }
    let mut servers = inner.servers.write().unwrap_or_else(|e| e.into_inner());
    let Some(server) = servers
        .get_mut(name)
        .filter(|server| server.generation == lease.generation)
    else {
        return false;
    };
    server.status.state = ServerState::Ready;
    server.status.error = None;
    server.peer = Some(payload.peer);
    server.lazy = None;
    server.tools = payload.tools;
    server.resources = payload.resources;
    server.timeout = payload.timeout;
    true
}

pub(super) async fn run_server(
    inner: Arc<Inner>,
    lease: ServerLease,
    definition: McpServerDefinition,
    cwd: PathBuf,
    elicitation: Arc<dyn ElicitationHandler>,
    oauth: Option<crate::oauth::OAuthStore>,
) {
    let name = definition.name.clone();
    let outcome = tokio::select! {
        biased;
        _ = lease.cancel.cancelled() => Err(ToolError("MCP session stopped".into())),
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
        Ok((service, mut group, tools, resources, timeout)) => {
            if lease_is_active(&inner, &name, &lease) {
                save_stdio_cache(&inner, &definition, &cwd, &tools, resources).await;
            }
            let installed = install_connected_server(
                &inner,
                &name,
                &lease,
                ConnectedPayload {
                    peer: service.peer().clone(),
                    tools: tools.clone(),
                    resources,
                    timeout,
                },
            );
            if !installed {
                service.cancellation_token().cancel();
                if let Some(group) = group.as_mut() {
                    group.kill_and_wait().await;
                }
                return;
            }
            monitor_server(inner, name, lease, service, group).await;
        }
        Err(error) => finish_server(&inner, &name, &lease, Err(error)),
    }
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
    Ok(())
}

fn connected_peer(
    inner: &Inner,
    server_name: &str,
    expected: Option<&rmcp::model::Tool>,
) -> Result<Option<(Peer<RoleClient>, bool, Duration)>, ToolError> {
    let servers = inner.servers.read().unwrap_or_else(|e| e.into_inner());
    let Some(server) = servers.get(server_name) else {
        return Err(ToolError(format!("Unknown MCP server {server_name}")));
    };
    let Some(peer) = &server.peer else {
        return Ok(None);
    };
    if let Some(expected) = expected {
        check_tool_drift(server_name, expected, &server.tools)?;
    }
    Ok(Some((peer.clone(), server.resources, server.timeout)))
}

async fn commit_lazy_connection(
    inner: &Arc<Inner>,
    server_name: &str,
    lease: ServerLease,
    lazy: &crate::LazyServer,
    connected: ConnectedServer,
) -> Result<(Peer<RoleClient>, Vec<rmcp::model::Tool>, bool, Duration), ToolError> {
    let (service, mut group, tools, resources, timeout) = connected;
    let peer = service.peer().clone();
    if !install_connected_server(
        inner,
        server_name,
        &lease,
        ConnectedPayload {
            peer: peer.clone(),
            tools: tools.clone(),
            resources,
            timeout,
        },
    ) {
        service.cancellation_token().cancel();
        if let Some(group) = group.as_mut() {
            group.kill_and_wait().await;
        }
        return Err(ToolError(format!("MCP server {server_name} stopped")));
    }
    if let Some(home) = &inner.home {
        let home = home.clone();
        let fp = lazy.fingerprint.clone();
        let cached_tools = tools.clone();
        let _ = tokio::task::spawn_blocking(move || {
            crate::cache::save_entry(&home, &fp, &cached_tools, resources);
        })
        .await;
    }
    tokio::spawn(monitor_server(
        inner.clone(),
        server_name.to_owned(),
        lease,
        service,
        group,
    ));
    Ok((peer, tools, resources, timeout))
}

pub(super) async fn ensure_connected(
    inner: &Arc<Inner>,
    server_name: &str,
    expected: Option<&rmcp::model::Tool>,
    call_cancel: &CancellationToken,
) -> Result<(Peer<RoleClient>, bool, Duration), ToolError> {
    if let Some(ready) = connected_peer(inner, server_name, expected)? {
        return Ok(ready);
    }
    let (lazy, lease) = {
        let servers = inner.servers.read().unwrap_or_else(|e| e.into_inner());
        servers.get(server_name).and_then(|s| {
            Some((
                s.lazy.clone()?,
                ServerLease {
                    generation: s.generation,
                    cancel: s.cancel.clone(),
                },
            ))
        })
    }
    .ok_or_else(|| ToolError(format!("MCP server {server_name} is not connected")))?;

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
        ) => result,
    };
    let connected = match outcome {
        Ok(connected) => connected,
        Err(error) => {
            if !call_cancel.is_cancelled() || lease.cancel.is_cancelled() {
                finish_server(inner, server_name, &lease, Err(ToolError(error.0.clone())));
            }
            return Err(error);
        }
    };
    let (peer, tools, resources, timeout) =
        commit_lazy_connection(inner, server_name, lease, &lazy, connected).await?;
    if let Some(expected) = expected {
        check_tool_drift(server_name, expected, &tools)?;
    }
    Ok((peer, resources, timeout))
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
        let (peer, readable_resources, timeout) =
            ensure_connected(&inner, &self.server, Some(&self.cached_tool), &ctx.cancel).await?;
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
