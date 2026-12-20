//! Built-in local Streamable HTTP MCP server (`127.0.0.1:0/mcp`) for external runtimes.
//!
//! Each open external session gets a per-session `BuiltinMcpLease` with a random Bearer token
//! bound to `(thread_id, cwd, runtime, is_bot)`. Core tools (`subagent*`, `set_plan`, `task_*`,
//! `tool_search`) are always listed; `bot_*` and `room_*` tools follow deferred loading unless
//! the session belongs to a bot or unlocks them via `tool_search`.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::Router;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use serde::Deserialize;
use serde_json::{Value, json};
use tiechui_module_subagents::child_session_path;
use tiechui_plugin_api::Tool;
use tiechui_protocol::{
    AgentDispatch, AgentState, AgentTask, ApprovalDecision, ApprovalId, ApprovalRequest,
    DEFAULT_RUNTIME, EventKind, InputContent, InputDelivery, Item, KnownItem, Op,
    PERMISSION_MODE_EVENT, RuntimeOptions, SUBAGENTS_EVENT, SessionEpoch, SubagentsView,
    Submission, SubmissionId, ThinkingLevel, ThreadId, TokenUsage,
};
use tiechui_runtime::{
    BuiltinMcpConfig, McpPlanRequest, Open as ExternalOpen, clamp_child_permission_mode,
};
use tokio::net::TcpListener;
use tokio::sync::{Semaphore, mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use super::bot_sessions::{constant_time_eq, generate_secret_token};
use super::{Server, lock};
use crate::bot::{BotSessionAction, BotSessionHost as _, group_cli};
use crate::task_cli::{TaskAgentAction, TaskCaller, TaskSessionHost as _};
use crate::visuals::WriteVisual;

const MCP_SERVER_NAME: &str = "tiechui";
const DEFAULT_MCP_PROTOCOL_VERSION: &str = "2025-03-26";
const MAX_PARALLEL_TASKS: usize = 8;
const MAX_CONCURRENT_TASKS: usize = 8;
const PREVIEW_BYTES: usize = 50 * 1024;

fn now_ms_i64() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[derive(Clone)]
struct ActiveMcpLease {
    lease_id: u64,
    token: String,
    thread_id: ThreadId,
    cwd: PathBuf,
    runtime: String,
    is_bot: bool,
    allow_worktree: bool,
    unlocked_tools: HashSet<String>,
    write_visual: Option<Arc<WriteVisual>>,
    plans: mpsc::Sender<McpPlanRequest>,
}

pub(super) struct BuiltinMcpLease {
    hub: Weak<BuiltinMcpHub>,
    thread_id: ThreadId,
    lease_id: u64,
    revoked: AtomicBool,
}

impl BuiltinMcpLease {
    pub(super) fn revoke(&self) {
        if self.revoked.swap(true, Ordering::AcqRel) {
            return;
        }
        if let Some(hub) = self.hub.upgrade() {
            hub.release_lease(&self.thread_id, self.lease_id);
        }
    }
}

impl Drop for BuiltinMcpLease {
    fn drop(&mut self) {
        self.revoke();
    }
}

struct ActiveExtChild {
    cancel: CancellationToken,
    steer: mpsc::UnboundedSender<String>,
}

struct PendingExtApproval {
    agent_id: String,
    responder: oneshot::Sender<ApprovalDecision>,
}

struct ParentSubagents {
    records: Vec<AgentDispatch>,
    next_seq: u64,
    active: HashMap<String, ActiveExtChild>,
    pending_approvals: HashMap<ApprovalId, PendingExtApproval>,
    slots: Arc<Semaphore>,
}

impl Default for ParentSubagents {
    fn default() -> Self {
        Self {
            records: Vec::new(),
            next_seq: 0,
            active: HashMap::new(),
            pending_approvals: HashMap::new(),
            slots: Arc::new(Semaphore::new(MAX_CONCURRENT_TASKS)),
        }
    }
}

impl ParentSubagents {
    fn view(&self) -> SubagentsView {
        SubagentsView {
            records: self.records.clone(),
            open: false,
            pending_notifications: 0,
        }
    }

    fn allocate_id(&mut self, home: &Path, thread_id: &str) -> String {
        loop {
            self.next_seq += 1;
            let id = format!("ag{}", self.next_seq);
            let exists_on_disk = child_session_path(home, thread_id, &id)
                .ok()
                .flatten()
                .is_some_and(|p| p.exists());
            let exists_in_records = self
                .records
                .iter()
                .any(|r| r.tasks.iter().any(|t| t.id == id));
            if !exists_on_disk && !exists_in_records {
                return id;
            }
        }
    }

    fn find_latest_task(&self, id_or_name: &str) -> Option<(usize, usize, &AgentTask)> {
        let query = id_or_name.trim();
        for (ri, record) in self.records.iter().enumerate().rev() {
            for (ti, task) in record.tasks.iter().enumerate().rev() {
                if task.id == query || task.name.as_deref() == Some(query) {
                    return Some((ri, ti, task));
                }
            }
        }
        None
    }

    fn find_active_by_name(&self, name: &str) -> Option<&AgentTask> {
        for record in self.records.iter().rev() {
            for task in record.tasks.iter().rev() {
                if task.state.active() && task.name.as_deref() == Some(name) {
                    return Some(task);
                }
            }
        }
        None
    }

    fn format_children_summary(&self) -> Option<String> {
        let mut latest: Vec<&AgentTask> = Vec::new();
        let mut seen = HashSet::new();
        for record in self.records.iter().rev() {
            for task in record.tasks.iter().rev() {
                if !task.id.is_empty() && seen.insert(task.id.as_str()) {
                    latest.push(task);
                }
            }
        }
        if latest.is_empty() {
            return None;
        }
        latest.reverse();
        let active: Vec<_> = latest
            .iter()
            .copied()
            .filter(|t| t.state.active())
            .collect();
        let settled: Vec<_> = latest
            .iter()
            .copied()
            .filter(|t| !t.state.active())
            .collect();
        let mut lines = vec!["Existing subagents in this session:".to_owned()];
        if !active.is_empty() {
            lines.push(format!("Active ({}):", active.len()));
            for task in active.iter().take(12) {
                lines.push(format_summary_line(task));
            }
        }
        if !settled.is_empty() {
            lines.push(format!("Reusable settled ({}):", settled.len()));
            for task in settled.iter().take(12) {
                lines.push(format_summary_line(task));
            }
        }
        lines.push(
            "Use `subagent_send` to reuse a settled subagent or `subagent_stop` to stop an active one."
                .into(),
        );
        Some(lines.join("\n"))
    }
}

fn format_summary_line(task: &AgentTask) -> String {
    let runtime = task.runtime.as_deref().unwrap_or(DEFAULT_RUNTIME);
    let state = format!("{:?}", task.state).to_ascii_lowercase();
    let name_part = task
        .name
        .as_deref()
        .map(|n| format!("name: {n}, "))
        .unwrap_or_default();
    let snippet: String = task
        .task
        .lines()
        .next()
        .unwrap_or("")
        .trim()
        .chars()
        .take(80)
        .collect();
    format!(
        "- {} ({name_part}runtime: {runtime}, state: {state}): \"{snippet}\"",
        task.id
    )
}

pub(super) struct BuiltinMcpHub {
    home: PathBuf,
    server: Weak<Server>,
    self_weak: Weak<Self>,
    endpoint: Mutex<Option<SocketAddr>>,
    server_task: Mutex<Option<JoinHandle<()>>>,
    leases: Mutex<HashMap<ThreadId, ActiveMcpLease>>,
    subagents: Mutex<HashMap<ThreadId, ParentSubagents>>,
    next_lease: AtomicU64,
    next_approval: AtomicU64,
}

impl BuiltinMcpHub {
    pub(super) fn new(home: PathBuf, server: Weak<Server>) -> Arc<Self> {
        Arc::new_cyclic(|self_weak| Self {
            home,
            server,
            self_weak: self_weak.clone(),
            endpoint: Mutex::new(None),
            server_task: Mutex::new(None),
            leases: Mutex::default(),
            subagents: Mutex::default(),
            next_lease: AtomicU64::new(1),
            next_approval: AtomicU64::new(1),
        })
    }

    pub(super) fn shutdown(&self) {
        if let Some(task) = lock(&self.server_task).take() {
            task.abort();
        }
        *lock(&self.endpoint) = None;
        lock(&self.leases).clear();
        let mut all = lock(&self.subagents);
        for parent in all.values_mut() {
            for (_, child) in parent.active.drain() {
                child.cancel.cancel();
            }
            parent.pending_approvals.clear();
        }
        all.clear();
    }

    fn ensure_endpoint(&self) -> Result<SocketAddr, String> {
        let mut guard = lock(&self.endpoint);
        if let Some(addr) = *guard {
            return Ok(addr);
        }
        let handle = tokio::runtime::Handle::try_current()
            .map_err(|e| format!("missing tokio runtime for builtin MCP server: {e}"))?;
        let std_listener = std::net::TcpListener::bind(("127.0.0.1", 0))
            .map_err(|e| format!("bind builtin MCP listener: {e}"))?;
        std_listener
            .set_nonblocking(true)
            .map_err(|e| format!("configure builtin MCP listener: {e}"))?;
        let addr = std_listener
            .local_addr()
            .map_err(|e| format!("builtin MCP local_addr: {e}"))?;
        let _enter = handle.enter();
        let listener = TcpListener::from_std(std_listener)
            .map_err(|e| format!("adopt builtin MCP listener: {e}"))?;
        let hub = self
            .self_weak
            .upgrade()
            .ok_or_else(|| "builtin MCP hub dropped".to_owned())?;
        let app = Router::new()
            .route(
                "/mcp",
                post(handle_mcp_post)
                    .get(handle_mcp_get)
                    .delete(handle_mcp_delete),
            )
            .with_state(hub);
        let task = handle.spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        *lock(&self.server_task) = Some(task);
        *guard = Some(addr);
        Ok(addr)
    }

    pub(super) fn issue_lease(
        &self,
        thread_id: &str,
        cwd: &Path,
        runtime: &str,
        visuals: Option<&tiechui_session::SessionVisuals>,
        plans: mpsc::Sender<McpPlanRequest>,
    ) -> Result<(BuiltinMcpConfig, Arc<BuiltinMcpLease>), String> {
        let addr = self.ensure_endpoint()?;
        let lease_id = self.next_lease.fetch_add(1, Ordering::Relaxed);
        let token = generate_secret_token(lease_id)?;
        let tid = ThreadId(thread_id.to_owned());
        #[cfg(feature = "workspace")]
        let (is_bot, allow_worktree, unlocked_tools) = {
            let is_bot = tiechui_workspace::bot_for_cwd(&self.home, cwd).is_some();
            let is_derived = self
                .server
                .upgrade()
                .map(|server| server.bot_groups.is_derived_seat_session(&self.home, &tid))
                .unwrap_or_else(|| {
                    tiechui_workspace::is_derived_seat_session(&self.home, &tid).unwrap_or(false)
                });
            let allow_worktree = is_bot && !is_derived;
            let unlocked = if super::bot_sessions::is_seat_directory(&self.home, cwd)? {
                group_cli::specs()
                    .into_iter()
                    .map(|(_, name, ..)| name.to_owned())
                    .collect()
            } else {
                HashSet::new()
            };
            (is_bot, allow_worktree, unlocked)
        };
        #[cfg(not(feature = "workspace"))]
        let (is_bot, allow_worktree, unlocked_tools) = (false, false, HashSet::new());
        lock(&self.leases).insert(
            tid.clone(),
            ActiveMcpLease {
                lease_id,
                token: token.clone(),
                thread_id: tid.clone(),
                cwd: cwd.to_path_buf(),
                runtime: runtime.to_owned(),
                is_bot,
                allow_worktree,
                unlocked_tools,
                write_visual: visuals
                    .filter(|_| runtime == "codex")
                    .map(|v| Arc::new(WriteVisual::new(v.clone()))),
                plans,
            },
        );
        let lease = Arc::new(BuiltinMcpLease {
            hub: self.self_weak.clone(),
            thread_id: tid,
            lease_id,
            revoked: AtomicBool::new(false),
        });
        let config = BuiltinMcpConfig {
            name: MCP_SERVER_NAME.to_owned(),
            url: format!("http://{addr}/mcp"),
            bearer_token: token,
        };
        Ok((config, lease))
    }

    fn release_lease(&self, thread_id: &ThreadId, lease_id: u64) {
        let mut leases = lock(&self.leases);
        if leases
            .get(thread_id)
            .is_some_and(|l| l.lease_id == lease_id)
        {
            leases.remove(thread_id);
        }
        drop(leases);
        let mut subagents = lock(&self.subagents);
        if let Some(parent) = subagents.get_mut(thread_id) {
            for (_, child) in parent.active.drain() {
                child.cancel.cancel();
            }
            parent.pending_approvals.clear();
        }
    }

    fn authenticate(&self, headers: &HeaderMap) -> Option<ActiveMcpLease> {
        let raw = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
        let token = raw.strip_prefix("Bearer ")?.trim();
        if token.is_empty() {
            return None;
        }
        let leases = lock(&self.leases);
        let mut matched = None;
        for lease in leases.values() {
            if constant_time_eq(lease.token.as_bytes(), token.as_bytes()) {
                matched = Some(lease.clone());
            }
        }
        matched
    }

    fn unlock_tools(&self, thread_id: &ThreadId, names: &[String]) {
        let mut leases = lock(&self.leases);
        if let Some(lease) = leases.get_mut(thread_id) {
            for name in names {
                lease.unlocked_tools.insert(name.clone());
            }
        }
    }

    pub(super) fn compaction_blocker(
        &self,
        thread: &ThreadId,
    ) -> Option<tiechui_protocol::IdleCompactionSkip> {
        let parents = lock(&self.subagents);
        let parent = parents.get(thread)?;
        if !parent.pending_approvals.is_empty() {
            return Some(tiechui_protocol::IdleCompactionSkip::PendingApproval);
        }
        (!parent.active.is_empty()).then_some(tiechui_protocol::IdleCompactionSkip::BackgroundWork)
    }

    pub(super) fn hydrate_session(&self, thread_id: &ThreadId) {
        let Some(server) = self.server.upgrade() else {
            return;
        };
        let records = load_external_records(&self.home, &thread_id.0);
        if !records.is_empty() {
            let view = {
                let mut map = lock(&self.subagents);
                let parent = map.entry(thread_id.clone()).or_default();
                if parent.records.is_empty() {
                    let mut max_seq = 0u64;
                    for r in &records {
                        for t in &r.tasks {
                            if let Some(num) =
                                t.id.strip_prefix("ag").and_then(|s| s.parse::<u64>().ok())
                            {
                                max_seq = max_seq.max(num);
                            }
                        }
                    }
                    parent.records = records;
                    parent.next_seq = parent.next_seq.max(max_seq);
                }
                parent.view()
            };
            server.emit_synthetic_event(
                thread_id,
                EventKind::Extension {
                    name: SUBAGENTS_EVENT.into(),
                    data: json!(view),
                },
            );
        }
    }

    pub(super) fn try_answer_approval(
        &self,
        thread_id: &ThreadId,
        approval_id: &ApprovalId,
        decision: ApprovalDecision,
    ) -> bool {
        let pending = {
            let mut map = lock(&self.subagents);
            map.get_mut(thread_id)
                .and_then(|parent| parent.pending_approvals.remove(approval_id))
        };
        let Some(pending) = pending else {
            return false;
        };
        let _ = pending.responder.send(decision);
        if let Some(server) = self.server.upgrade() {
            server.emit_synthetic_event(
                thread_id,
                EventKind::ApprovalResolved {
                    approval_id: approval_id.clone(),
                },
            );
        }
        true
    }

    pub(super) fn try_stop_from_command(&self, thread_id: &ThreadId, data: &Value) -> bool {
        let Some(target) = data["stop"].as_str().or_else(|| data["cancel"].as_str()) else {
            return false;
        };
        self.stop_subagent_sync(thread_id, target).is_ok()
    }

    pub(super) async fn direct_send(
        self: &Arc<Self>,
        thread_id: &ThreadId,
        cwd: PathBuf,
        agent_id: &str,
        message: &str,
        wake_parent: bool,
    ) -> Result<(String, String), String> {
        self.send_subagent(thread_id, &cwd, agent_id, message, true, wake_parent)
            .await
            .map(|(id, status, _)| (id, status))
    }

    fn register_pending_approval(
        &self,
        thread_id: &ThreadId,
        agent_id: &str,
        mut request: ApprovalRequest,
    ) -> Option<(ApprovalId, oneshot::Receiver<ApprovalDecision>)> {
        let server = self.server.upgrade()?;
        if let ApprovalRequest::Permission { actor, .. } = &mut request {
            *actor = Some(agent_id.into());
        }
        let seq = self.next_approval.fetch_add(1, Ordering::Relaxed);
        let approval_id = ApprovalId(format!("ext-child-{seq}"));
        let (tx, rx) = oneshot::channel();
        {
            let mut map = lock(&self.subagents);
            let parent = map.entry(thread_id.clone()).or_default();
            parent.pending_approvals.insert(
                approval_id.clone(),
                PendingExtApproval {
                    agent_id: agent_id.to_owned(),
                    responder: tx,
                },
            );
        }
        server.emit_synthetic_event(
            thread_id,
            EventKind::ApprovalRequested {
                turn_id: None,
                approval_id: approval_id.clone(),
                request,
            },
        );
        Some((approval_id, rx))
    }

    fn withdraw_child_approvals(&self, thread_id: &ThreadId, agent_id: &str) {
        let removed: Vec<ApprovalId> = {
            let mut map = lock(&self.subagents);
            let Some(parent) = map.get_mut(thread_id) else {
                return;
            };
            let ids: Vec<ApprovalId> = parent
                .pending_approvals
                .iter()
                .filter(|(_, p)| p.agent_id == agent_id)
                .map(|(id, _)| id.clone())
                .collect();
            for id in &ids {
                parent.pending_approvals.remove(id);
            }
            ids
        };
        if let Some(server) = self.server.upgrade() {
            for approval_id in removed {
                server.emit_synthetic_event(thread_id, EventKind::ApprovalResolved { approval_id });
            }
        }
    }

    fn emit_subagents_view(&self, thread_id: &ThreadId) {
        let (view, records) = {
            let map = lock(&self.subagents);
            let Some(parent) = map.get(thread_id) else {
                return;
            };
            (parent.view(), parent.records.clone())
        };
        let _ = save_external_records(&self.home, &thread_id.0, &records);
        if let Some(server) = self.server.upgrade() {
            server.emit_synthetic_event(
                thread_id,
                EventKind::Extension {
                    name: SUBAGENTS_EVENT.into(),
                    data: json!(view),
                },
            );
        }
    }

    fn parent_permission_mode(&self, thread_id: &ThreadId) -> String {
        let Some(server) = self.server.upgrade() else {
            return "rules".into();
        };
        let sessions = lock(&server.sessions);
        let Some(live) = sessions.get(thread_id) else {
            return "rules".into();
        };
        let proj = lock(&live.projection);
        proj.extension_data(PERMISSION_MODE_EVENT)
            .and_then(Value::as_str)
            .unwrap_or("rules")
            .to_owned()
    }

    async fn call_tool(
        self: &Arc<Self>,
        lease: &ActiveMcpLease,
        name: &str,
        arguments: Value,
    ) -> Result<ToolReply, String> {
        match name {
            "set_plan" => Self::tool_set_plan(lease, &arguments).await,
            "write_visual" => {
                let writer = lease
                    .write_visual
                    .as_ref()
                    .ok_or("Visual writing is not enabled")?;
                Ok(ToolReply::ok(writer.save(arguments).await?, None))
            }
            "subagent" => self.tool_subagent(lease, &arguments).await,
            "subagent_send" => self.tool_subagent_send(lease, &arguments).await,
            "subagent_result" => self.tool_subagent_result(lease, &arguments),
            "subagent_stop" => self.tool_subagent_stop(lease, &arguments).await,
            "subagent_list" => self.tool_subagent_list(lease),
            "task_list" => self.tool_task_list(lease, &arguments).await,
            "task_get" => self.tool_task_get(lease, &arguments).await,
            "task_add" => self.tool_task_add(lease, &arguments).await,
            "task_update" => self.tool_task_update(lease, &arguments).await,
            "tool_search" => self.tool_search(lease, &arguments),
            other if other.starts_with("bot_") || other.starts_with("room_") => {
                self.tool_bot(lease, other, &arguments).await
            }
            other => Err(format!("Unknown MCP tool '{other}'")),
        }
    }

    async fn tool_set_plan(lease: &ActiveMcpLease, arguments: &Value) -> Result<ToolReply, String> {
        let plan = crate::plan::parse_plan_args(arguments)?;
        let result = ToolReply::ok(crate::plan::plan_summary(&plan), Some(json!(&plan)));
        let (reply, saved) = oneshot::channel();
        lease
            .plans
            .send(McpPlanRequest { plan, reply })
            .await
            .map_err(|_| "session closed")?;
        saved.await.map_err(|_| "session closed")??;
        Ok(result)
    }

    fn tool_search(&self, lease: &ActiveMcpLease, arguments: &Value) -> Result<ToolReply, String> {
        let query = arguments["query"]
            .as_str()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        let deferred = deferred_tool_defs();
        let matched: Vec<Value> = deferred
            .into_iter()
            .filter(|def| {
                if query.is_empty() {
                    return true;
                }
                let name = def["name"].as_str().unwrap_or("").to_ascii_lowercase();
                let desc = def["description"]
                    .as_str()
                    .unwrap_or("")
                    .to_ascii_lowercase();
                name.contains(&query) || desc.contains(&query)
            })
            .collect();
        let names: Vec<String> = matched
            .iter()
            .filter_map(|def| def["name"].as_str().map(str::to_owned))
            .collect();
        self.unlock_tools(&lease.thread_id, &names);
        let text = if names.is_empty() {
            format!("No deferred tools matched query '{query}'.")
        } else {
            format!(
                "Unlocked {} deferred tool(s): {}",
                names.len(),
                names.join(", ")
            )
        };
        Ok(ToolReply::ok(
            text,
            Some(json!({ "tools": matched, "unlocked": names })),
        ))
    }

    async fn tool_task_list(
        &self,
        lease: &ActiveMcpLease,
        arguments: &Value,
    ) -> Result<ToolReply, String> {
        let server = self
            .server
            .upgrade()
            .ok_or_else(|| "app-server is shutting down".to_owned())?;
        let action: TaskAgentAction = TaskAgentAction::List {
            scope: parse_opt_json(arguments.get("scope"))?,
            project_path: arguments["project_path"].as_str().map(str::to_owned),
            status: parse_opt_json(arguments.get("status"))?,
        };
        let result = server
            .task_sessions
            .execute(task_caller(lease), action)
            .await?;
        Ok(ToolReply::json(result))
    }

    async fn tool_task_get(
        &self,
        lease: &ActiveMcpLease,
        arguments: &Value,
    ) -> Result<ToolReply, String> {
        let server = self
            .server
            .upgrade()
            .ok_or_else(|| "app-server is shutting down".to_owned())?;
        let task = arguments["task"]
            .as_str()
            .or_else(|| arguments["id"].as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "`task` (or `id`) is required".to_owned())?
            .to_owned();
        let action = TaskAgentAction::Show {
            scope: parse_opt_json(arguments.get("scope"))?,
            project_path: arguments["project_path"].as_str().map(str::to_owned),
            task,
        };
        let result = server
            .task_sessions
            .execute(task_caller(lease), action)
            .await?;
        Ok(ToolReply::json(result))
    }

    async fn tool_task_add(
        &self,
        lease: &ActiveMcpLease,
        arguments: &Value,
    ) -> Result<ToolReply, String> {
        let server = self
            .server
            .upgrade()
            .ok_or_else(|| "app-server is shutting down".to_owned())?;
        let title = arguments["title"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "`title` is required".to_owned())?
            .to_owned();
        let action = TaskAgentAction::Add {
            scope: parse_opt_json(arguments.get("scope"))?,
            project_path: arguments["project_path"].as_str().map(str::to_owned),
            title,
            description: arguments["description"].as_str().map(str::to_owned),
            status: parse_opt_json(arguments.get("status"))?,
            priority: parse_opt_json(arguments.get("priority"))?,
            labels: parse_opt_json(arguments.get("labels"))?,
            steps: parse_opt_json(arguments.get("steps"))?,
        };
        let result = server
            .task_sessions
            .execute(task_caller(lease), action)
            .await?;
        Ok(ToolReply::json(result))
    }

    async fn tool_task_update(
        &self,
        lease: &ActiveMcpLease,
        arguments: &Value,
    ) -> Result<ToolReply, String> {
        let server = self
            .server
            .upgrade()
            .ok_or_else(|| "app-server is shutting down".to_owned())?;
        let task = arguments["task"]
            .as_str()
            .or_else(|| arguments["id"].as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "`task` (or `id`) is required".to_owned())?
            .to_owned();
        let action = TaskAgentAction::Update {
            scope: parse_opt_json(arguments.get("scope"))?,
            project_path: arguments["project_path"].as_str().map(str::to_owned),
            task,
            title: arguments["title"].as_str().map(str::to_owned),
            description: arguments["description"].as_str().map(str::to_owned),
            status: parse_opt_json(arguments.get("status"))?,
            priority: parse_opt_json(arguments.get("priority"))?,
            labels: parse_opt_json(arguments.get("labels"))?,
            steps: parse_opt_json(arguments.get("steps"))?,
        };
        let result = server
            .task_sessions
            .execute(task_caller(lease), action)
            .await?;
        Ok(ToolReply::json(result))
    }

    async fn tool_bot(
        &self,
        lease: &ActiveMcpLease,
        name: &str,
        arguments: &Value,
    ) -> Result<ToolReply, String> {
        let server = self
            .server
            .upgrade()
            .ok_or_else(|| "app-server is shutting down".to_owned())?;
        let action = match name {
            "bot_session_list" => BotSessionAction::List,
            "bot_session_read" => BotSessionAction::Read {
                session_id: req_str(arguments, "session_id")?,
                limit: arguments["limit"].as_u64().map(|n| n as usize),
            },
            "bot_session_send" => BotSessionAction::Send {
                session_id: req_str(arguments, "session_id")?,
                message: req_str(arguments, "message")?,
            },
            "bot_session_stop" => BotSessionAction::Stop {
                session_id: req_str(arguments, "session_id")?,
            },
            "bot_worktree_list" => BotSessionAction::WorktreeList(
                serde_json::from_value(arguments.clone()).map_err(|e| e.to_string())?,
            ),
            "bot_worktree_start" => BotSessionAction::WorktreeStart(
                serde_json::from_value(arguments.clone()).map_err(|e| e.to_string())?,
            ),
            "bot_worktree_send" => BotSessionAction::WorktreeSend(
                serde_json::from_value(arguments.clone()).map_err(|e| e.to_string())?,
            ),
            "bot_worktree_stop" => BotSessionAction::WorktreeStop(
                serde_json::from_value(arguments.clone()).map_err(|e| e.to_string())?,
            ),
            other => {
                let (kind, ..) = group_cli::specs()
                    .into_iter()
                    .find(|(_, name, ..)| *name == other)
                    .ok_or_else(|| format!("Unknown bot tool '{other}'"))?;
                group_cli::tool_action(kind, arguments).map_err(|e| e.to_string())?
            }
        };
        let read_history = matches!(
            action,
            BotSessionAction::Group(crate::bot::GroupAction::Read(_))
        );
        let result = server
            .bot_sessions
            .execute(&lease.thread_id.0, action)
            .await?;
        if read_history {
            return Ok(ToolReply::ok(
                result["history"].as_str().unwrap_or_default().to_owned(),
                Some(result),
            ));
        }
        Ok(ToolReply::json(result))
    }

    fn tool_subagent_list(&self, lease: &ActiveMcpLease) -> Result<ToolReply, String> {
        let map = lock(&self.subagents);
        let Some(parent) = map.get(&lease.thread_id) else {
            return Ok(ToolReply::ok(
                "No subagents in this session.".into(),
                Some(json!({ "agents": [] })),
            ));
        };
        let mut latest_by_id: Vec<&AgentTask> = Vec::new();
        let mut seen = HashSet::new();
        for record in parent.records.iter().rev() {
            for task in record.tasks.iter().rev() {
                if !task.id.is_empty() && seen.insert(task.id.as_str()) {
                    latest_by_id.push(task);
                }
            }
        }
        latest_by_id.reverse();
        let lines: Vec<String> = latest_by_id
            .iter()
            .map(|t| format_summary_line(t))
            .collect();
        let agents: Vec<Value> = latest_by_id
            .iter()
            .map(|t| {
                json!({
                    "agent_id": t.id,
                    "name": t.name,
                    "runtime": t.runtime.as_deref().unwrap_or(DEFAULT_RUNTIME),
                    "state": t.state,
                    "model": t.model,
                    "turns": t.turns,
                    "usage": t.usage,
                    "task": t.task,
                })
            })
            .collect();
        let text = if lines.is_empty() {
            "No subagents in this session.".into()
        } else {
            lines.join("\n")
        };
        Ok(ToolReply::ok(text, Some(json!({ "agents": agents }))))
    }

    fn tool_subagent_result(
        &self,
        lease: &ActiveMcpLease,
        arguments: &Value,
    ) -> Result<ToolReply, String> {
        let id = arguments["id"]
            .as_str()
            .or_else(|| arguments["result_id"].as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "`id` or `result_id` is required".to_owned())?;
        let map = lock(&self.subagents);
        let Some(parent) = map.get(&lease.thread_id) else {
            return Err(format!("Unknown subagent '{id}'"));
        };
        let (_, _, task) = parent
            .find_latest_task(id)
            .ok_or_else(|| format!("Unknown subagent '{id}'"))?;
        let text = if task.output.is_empty() {
            format!(
                "Subagent {} ({:?}){}",
                task.id,
                task.state,
                task.diagnostic
                    .as_deref()
                    .map(|d| format!(": {d}"))
                    .unwrap_or_default()
            )
        } else {
            task.output.clone()
        };
        Ok(ToolReply::ok(
            text,
            Some(json!({
                "agent_id": task.id,
                "name": task.name,
                "runtime": task.runtime.as_deref().unwrap_or(DEFAULT_RUNTIME),
                "state": task.state,
                "output": task.output,
                "diagnostic": task.diagnostic,
                "turns": task.turns,
                "usage": task.usage,
                "model": task.model,
            })),
        ))
    }

    fn stop_subagent_sync(&self, thread_id: &ThreadId, id_or_name: &str) -> Result<String, String> {
        let query = id_or_name.trim();
        if query.is_empty() {
            return Err("`id` is required".into());
        }
        let target_id = {
            let mut map = lock(&self.subagents);
            let Some(parent) = map.get_mut(thread_id) else {
                return Err(format!("Unknown subagent '{query}'"));
            };
            let Some((ri, ti, task)) = parent.find_latest_task(query) else {
                return Err(format!("Unknown subagent '{query}'"));
            };
            let agent_id = task.id.clone();
            if let Some(active) = parent.active.remove(&agent_id) {
                active.cancel.cancel();
            }
            if let Some(t) = parent.records[ri].tasks.get_mut(ti)
                && t.state.active()
            {
                t.state = AgentState::Cancelled;
            }
            agent_id
        };
        self.withdraw_child_approvals(thread_id, &target_id);
        self.emit_subagents_view(thread_id);
        Ok(target_id)
    }

    async fn tool_subagent_stop(
        &self,
        lease: &ActiveMcpLease,
        arguments: &Value,
    ) -> Result<ToolReply, String> {
        let id = req_str(arguments, "id")?;
        let stopped_id = self.stop_subagent_sync(&lease.thread_id, &id)?;
        Ok(ToolReply::ok(
            format!("Stopped subagent {stopped_id}."),
            Some(json!({ "agent_id": stopped_id, "state": "cancelled" })),
        ))
    }

    async fn tool_subagent(
        self: &Arc<Self>,
        lease: &ActiveMcpLease,
        arguments: &Value,
    ) -> Result<ToolReply, String> {
        let parsed = parse_mcp_dispatch_args(arguments)?;
        if parsed.tasks.len() > MAX_PARALLEL_TASKS {
            let mut msg = format!("At most {MAX_PARALLEL_TASKS} parallel tasks are allowed");
            if let Some(summary) = lock(&self.subagents)
                .get(&lease.thread_id)
                .and_then(ParentSubagents::format_children_summary)
            {
                msg.push_str("\n\n");
                msg.push_str(&summary);
            }
            return Err(msg);
        }
        let server = self
            .server
            .upgrade()
            .ok_or_else(|| "app-server is shutting down".to_owned())?;
        let parent_mode = self.parent_permission_mode(&lease.thread_id);

        // Validate external runtimes up-front.
        for item in &parsed.tasks {
            if let Some(rt) = item.runtime.as_deref()
                && rt != DEFAULT_RUNTIME
            {
                let driver = server
                    .runtimes
                    .driver(rt)
                    .ok_or_else(|| format!("Unknown runtime '{rt}'"))?;
                let probe = driver.probe(server.runtimes.launch()).await;
                if !probe.available {
                    let reason = probe.reason.unwrap_or_else(|| "probe failed".into());
                    return Err(format!("Runtime '{rt}' is unavailable: {reason}"));
                }
            }
        }

        let started_at = now_ms_i64();
        let dispatch_id = format!("mcp-dispatch-{started_at}");
        let mut launch_specs = Vec::with_capacity(parsed.tasks.len());
        let (record, concurrency_hint, slots) = {
            let mut map = lock(&self.subagents);
            let parent = map.entry(lease.thread_id.clone()).or_default();
            for item in &parsed.tasks {
                if let Some(name) = item.name.as_deref()
                    && let Some(existing) = parent.find_active_by_name(name)
                {
                    let mut msg = format!(
                        "Subagent name '{name}' is already in use by active subagent {}",
                        existing.id
                    );
                    if let Some(summary) = parent.format_children_summary() {
                        msg.push_str("\n\n");
                        msg.push_str(&summary);
                    }
                    return Err(msg);
                }
            }
            let concurrency_hint = (parent.active.len() + parsed.tasks.len()
                > MAX_CONCURRENT_TASKS)
                .then(|| parent.format_children_summary())
                .flatten();
            let mut agent_tasks = Vec::with_capacity(parsed.tasks.len());
            for item in parsed.tasks {
                let agent_id = parent.allocate_id(&self.home, &lease.thread_id.0);
                let child_cwd = resolve_child_cwd(&lease.cwd, item.cwd.as_deref())?;
                let effective_mode =
                    clamp_child_permission_mode(Some(&parent_mode), item.mode.as_deref());
                let runtime_label = item.runtime.clone().filter(|r| r != DEFAULT_RUNTIME);
                let cancel = CancellationToken::new();
                let (steer_tx, steer_rx) = mpsc::unbounded_channel();
                let (done_tx, done_rx) = watch::channel(false);
                parent.active.insert(
                    agent_id.clone(),
                    ActiveExtChild {
                        cancel: cancel.clone(),
                        steer: steer_tx,
                    },
                );
                agent_tasks.push(AgentTask {
                    id: agent_id.clone(),
                    name: item.name.clone(),
                    runtime: runtime_label.clone(),
                    background: item.background,
                    fork: false,
                    started_at,
                    agent: item.agent.unwrap_or_else(|| "default".into()),
                    task: item.task.clone(),
                    state: AgentState::Waiting,
                    output: String::new(),
                    thinking: String::new(),
                    diagnostic: None,
                    output_path: None,
                    thinking_path: None,
                    usage: TokenUsage::default(),
                    turns: 0,
                    model: item.model.clone().unwrap_or_default(),
                });
                launch_specs.push(ChildLaunchSpec {
                    thread_id: lease.thread_id.clone(),
                    dispatch_id: dispatch_id.clone(),
                    agent_id,
                    cwd: child_cwd,
                    runtime: runtime_label,
                    model: item.model,
                    thinking: item.thinking,
                    runtime_options: item.runtime_options,
                    effective_mode,
                    task: item.task,
                    resumed: false,
                    cancel,
                    steer_rx: Some(steer_rx),
                    done_tx,
                    done_rx,
                });
            }
            let record = AgentDispatch {
                id: dispatch_id.clone(),
                session_id: lease.thread_id.0.clone(),
                mode: parsed.mode.to_owned(),
                background: parsed.all_background,
                started_at,
                tasks: agent_tasks,
            };
            parent.records.push(record.clone());
            (record, concurrency_hint, parent.slots.clone())
        };
        self.emit_subagents_view(&lease.thread_id);

        let mut done_waiters = Vec::new();
        for spec in launch_specs {
            done_waiters.push(spec.done_rx.clone());
            let hub = self.clone();
            let slots = slots.clone();
            tokio::spawn(async move {
                hub.run_child_task(spec, slots).await;
            });
        }

        if parsed.all_background {
            let ids: Vec<String> = record.tasks.iter().map(|t| t.id.clone()).collect();
            let mut text = format!(
                "Subagent(s) launched in the background: {}. Use `subagent_result` or `subagent_list` to inspect results.",
                ids.join(", ")
            );
            if let Some(hint) = concurrency_hint {
                text.push_str("\n\n");
                text.push_str(&format!(
                    "Concurrency limit ({MAX_CONCURRENT_TASKS}) reached; new subagents are queued behind active slots.\n{hint}"
                ));
            }
            return Ok(ToolReply::ok(
                text,
                Some(json!({
                    "status": "async_launched",
                    "dispatch_id": record.id,
                    "agents": record.tasks,
                })),
            ));
        }

        for mut rx in done_waiters {
            while !*rx.borrow_and_update() {
                if rx.changed().await.is_err() {
                    break;
                }
            }
        }
        let settled = {
            let map = lock(&self.subagents);
            map.get(&lease.thread_id)
                .and_then(|p| p.records.iter().find(|r| r.id == dispatch_id).cloned())
                .unwrap_or(record)
        };
        let text = settled
            .tasks
            .iter()
            .map(|t| {
                if t.output.is_empty() {
                    format!(
                        "### [{}] {:?}{}",
                        t.id,
                        t.state,
                        t.diagnostic
                            .as_deref()
                            .map(|d| format!("\n{d}"))
                            .unwrap_or_default()
                    )
                } else {
                    format!("{}\n\n[agent_id: {}]", t.output, t.id)
                }
            })
            .collect::<Vec<_>>()
            .join("\n\n");
        let is_error = settled
            .tasks
            .iter()
            .any(|t| matches!(t.state, AgentState::Failed | AgentState::Cancelled));
        Ok(ToolReply {
            text,
            structured: Some(json!({
                "dispatch_id": settled.id,
                "agents": settled.tasks,
            })),
            is_error,
        })
    }

    async fn tool_subagent_send(
        self: &Arc<Self>,
        lease: &ActiveMcpLease,
        arguments: &Value,
    ) -> Result<ToolReply, String> {
        let to = req_str(arguments, "to")?;
        let message = req_str(arguments, "message")?;
        let background = arguments["background"].as_bool().unwrap_or(true);
        let (agent_id, status, output) = self
            .send_subagent(
                &lease.thread_id,
                &lease.cwd,
                &to,
                &message,
                background,
                true,
            )
            .await?;
        let text = match output {
            Some(body) if !body.is_empty() => format!("{body}\n\n[agent_id: {agent_id}]"),
            _ => format!("Subagent {agent_id}: {status}."),
        };
        Ok(ToolReply::ok(
            text,
            Some(json!({ "agent_id": agent_id, "status": status })),
        ))
    }

    async fn send_subagent(
        self: &Arc<Self>,
        thread_id: &ThreadId,
        parent_cwd: &Path,
        to: &str,
        message: &str,
        background: bool,
        _wake_parent: bool,
    ) -> Result<(String, String, Option<String>), String> {
        let query = to.trim();
        if query.is_empty() {
            return Err("`to` must not be empty".into());
        }
        if message.trim().is_empty() {
            return Err("`message` must not be empty".into());
        }
        let parent_mode = self.parent_permission_mode(thread_id);
        let (resume_spec, slots) = {
            let mut map = lock(&self.subagents);
            let Some(parent) = map.get_mut(thread_id) else {
                return Err(format!("Unknown subagent '{query}'"));
            };
            let Some((_, _, task)) = parent.find_latest_task(query) else {
                return Err(format!("Unknown subagent '{query}'"));
            };
            let prev = task.clone();
            if let Some(active) = parent.active.get(&prev.id)
                && active.steer.send(message.to_owned()).is_ok()
            {
                return Ok((prev.id, "queued".into(), None));
            }
            let started_at = now_ms_i64();
            let dispatch_id = format!("mcp-send-{}-{started_at}", prev.id);
            let cancel = CancellationToken::new();
            let (steer_tx, steer_rx) = mpsc::unbounded_channel();
            let (done_tx, done_rx) = watch::channel(false);
            parent.active.insert(
                prev.id.clone(),
                ActiveExtChild {
                    cancel: cancel.clone(),
                    steer: steer_tx,
                },
            );
            let mut resumed_task = prev.clone();
            resumed_task.background = background;
            resumed_task.started_at = started_at;
            resumed_task.task = message.to_owned();
            resumed_task.state = AgentState::Waiting;
            resumed_task.output.clear();
            resumed_task.thinking.clear();
            resumed_task.diagnostic = None;
            parent.records.push(AgentDispatch {
                id: dispatch_id.clone(),
                session_id: thread_id.0.clone(),
                mode: "single".into(),
                background,
                started_at,
                tasks: vec![resumed_task],
            });
            let effective_mode = clamp_child_permission_mode(Some(&parent_mode), None);
            let spec = ChildLaunchSpec {
                thread_id: thread_id.clone(),
                dispatch_id,
                agent_id: prev.id,
                cwd: parent_cwd.to_path_buf(),
                runtime: prev.runtime,
                model: (!prev.model.is_empty()).then_some(prev.model),
                thinking: None,
                runtime_options: None,
                effective_mode,
                task: message.to_owned(),
                resumed: true,
                cancel,
                steer_rx: Some(steer_rx),
                done_tx,
                done_rx,
            };
            (spec, parent.slots.clone())
        };
        let agent_id = resume_spec.agent_id.clone();
        let dispatch_id = resume_spec.dispatch_id.clone();
        let mut done_rx = resume_spec.done_rx.clone();
        self.emit_subagents_view(thread_id);
        let hub = self.clone();
        tokio::spawn(async move {
            hub.run_child_task(resume_spec, slots).await;
        });
        if background {
            return Ok((agent_id, "resumed".into(), None));
        }
        while !*done_rx.borrow_and_update() {
            if done_rx.changed().await.is_err() {
                break;
            }
        }
        let output = {
            let map = lock(&self.subagents);
            map.get(thread_id)
                .and_then(|p| p.records.iter().find(|r| r.id == dispatch_id))
                .and_then(|r| r.tasks.first())
                .map(|t| t.output.clone())
        };
        Ok((agent_id, "completed".into(), output))
    }

    async fn run_child_task(self: Arc<Self>, mut spec: ChildLaunchSpec, slots: Arc<Semaphore>) {
        let permit = tokio::select! {
            biased;
            () = spec.cancel.cancelled() => {
                self.finish_child_task(&spec.thread_id, &spec.dispatch_id, &spec.agent_id, AgentState::Cancelled, None);
                let _ = spec.done_tx.send(true);
                return;
            }
            acquired = slots.acquire_owned() => match acquired {
                Ok(p) => p,
                Err(_) => {
                    self.finish_child_task(&spec.thread_id, &spec.dispatch_id, &spec.agent_id, AgentState::Failed, Some("semaphore closed".into()));
                    let _ = spec.done_tx.send(true);
                    return;
                }
            }
        };
        self.update_child_task(&spec.thread_id, &spec.dispatch_id, &spec.agent_id, |t| {
            t.state = AgentState::Running;
        });
        let outcome = self.execute_child_session(&mut spec).await;
        drop(permit);
        match outcome {
            Ok(state) => {
                self.finish_child_task(
                    &spec.thread_id,
                    &spec.dispatch_id,
                    &spec.agent_id,
                    state,
                    None,
                );
            }
            Err(err) => {
                let state = if spec.cancel.is_cancelled() {
                    AgentState::Cancelled
                } else {
                    AgentState::Failed
                };
                self.finish_child_task(
                    &spec.thread_id,
                    &spec.dispatch_id,
                    &spec.agent_id,
                    state,
                    Some(err),
                );
            }
        }
        let _ = spec.done_tx.send(true);
    }

    async fn execute_child_session(
        &self,
        spec: &mut ChildLaunchSpec,
    ) -> Result<AgentState, String> {
        let Some(server) = self.server.upgrade() else {
            return Err("app-server shutting down".into());
        };
        let store_path = child_session_path(&self.home, &spec.thread_id.0, &spec.agent_id)
            .map_err(|e| e.0)?
            .ok_or_else(|| "invalid child session path".to_owned())?;
        if let Some(parent_dir) = store_path.parent() {
            tiechui_config::private::create_dir_all(parent_dir).map_err(|e| e.to_string())?;
        }
        let child_shutdown = CancellationToken::new();
        let (handle, child_thread_id) = match spec.runtime.as_deref() {
            Some(rt) => {
                let driver = server
                    .runtimes
                    .driver(rt)
                    .ok_or_else(|| format!("Unknown runtime '{rt}'"))?;
                let capabilities = driver.capabilities();
                let backend = driver.backend(server.runtimes.launch())?;
                let mut config = tiechui_runtime::SessionConfig::new(
                    self.home.clone(),
                    ExternalOpen::Subagent {
                        path: store_path,
                        cwd: spec.cwd.clone(),
                    },
                );
                config.mode = Some(spec.effective_mode.clone());
                if !spec.resumed {
                    config.model = spec.model.clone();
                    config.runtime_options = spec.runtime_options.clone();
                }
                let opened = tiechui_runtime::open_session(
                    rt,
                    capabilities,
                    backend,
                    config,
                    child_shutdown.clone(),
                )
                .await?;
                (opened.handle, ThreadId(opened.id))
            }
            None => {
                let _ = tiechui_session::SessionStore::open_or_create(
                    &store_path,
                    &spec.cwd,
                    &child_shutdown,
                )
                .map_err(|e| e.to_string())?;
                let mut options = crate::exec::Options {
                    home: Some(self.home.clone()),
                    cwd: Some(spec.cwd.clone()),
                    model: spec.model.clone(),
                    mode: Some(spec.effective_mode.clone()),
                    ..Default::default()
                };
                if let Some(th) = spec.thinking {
                    options.thinking = Some(format!("{th:?}").to_ascii_lowercase());
                }
                let mut warnings = Vec::new();
                let prepared = crate::exec::prepare(
                    &options,
                    child_shutdown.clone(),
                    true,
                    crate::exec::Open::Path(store_path),
                    SessionEpoch(0),
                    &server.schedules,
                    &mut warnings,
                )
                .await
                .map_err(|(_, msg)| msg)?;
                (prepared.handle, ThreadId(prepared.id))
            }
        };

        let mut events = handle.events;
        let submissions = handle.submissions;
        let mut steer_rx = spec.steer_rx.take();
        let mut initial_prompt = Some(spec.task.clone());
        let mut final_state = AgentState::Completed;
        let mut pending_tasks: Vec<JoinHandle<()>> = Vec::new();
        let mut sub_seq: u64 = 1;

        loop {
            tokio::select! {
                biased;
                () = spec.cancel.cancelled() => {
                    final_state = AgentState::Cancelled;
                    child_shutdown.cancel();
                    break;
                }
                Some(steer_msg) = async {
                    match steer_rx.as_mut() {
                        Some(rx) => rx.recv().await,
                        None => std::future::pending().await,
                    }
                }, if initial_prompt.is_none() => {
                    sub_seq += 1;
                    let _ = submissions
                        .send(Box::new(Submission {
                            id: SubmissionId(format!("ext-child-steer-{sub_seq}")),
                            thread_id: child_thread_id.clone(),
                            epoch: SessionEpoch(0),
                            op: Op::UserInput {
                                content: vec![InputContent::Text { text: steer_msg }],
                                delivery: InputDelivery::Steer,
                                client_id: None,
                            },
                        }))
                        .await;
                }
                recv = events.recv() => {
                    let event = match recv {
                        Ok(ev) => ev,
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    };
                    match event.event {
                        EventKind::ThreadStarted { .. } => {
                            if let Some(prompt) = initial_prompt.take() {
                                let _ = submissions
                                    .send(Box::new(Submission {
                                        id: SubmissionId("ext-child-init".into()),
                                        thread_id: child_thread_id.clone(),
                                        epoch: SessionEpoch(0),
                                        op: Op::UserInput {
                                            content: vec![InputContent::Text { text: prompt }],
                                            delivery: InputDelivery::FollowUp,
                                            client_id: None,
                                        },
                                    }))
                                    .await;
                            }
                        }
                        EventKind::SessionUpdated { model, .. } => {
                            let label = if model.provider.is_empty() {
                                model.id
                            } else {
                                format!("{}/{}", model.provider, model.id)
                            };
                            self.update_child_task(&spec.thread_id, &spec.dispatch_id, &spec.agent_id, |t| {
                                if !label.is_empty() {
                                    t.model = label;
                                }
                            });
                        }
                        EventKind::ItemDelta { delta, .. } => {
                            self.update_child_task(&spec.thread_id, &spec.dispatch_id, &spec.agent_id, |t| {
                                if t.output.len() < PREVIEW_BYTES {
                                    t.output.push_str(&delta);
                                }
                            });
                        }
                        EventKind::ItemCompleted { item: Item::Known(KnownItem::AssistantMessage { text, .. }), .. } => {
                            self.update_child_task(&spec.thread_id, &spec.dispatch_id, &spec.agent_id, |t| {
                                t.output = truncate_preview(&text);
                            });
                        }
                        EventKind::ItemCompleted { item: Item::Known(KnownItem::Thinking { text, .. }), .. } => {
                            self.update_child_task(&spec.thread_id, &spec.dispatch_id, &spec.agent_id, |t| {
                                t.thinking = truncate_preview(&text);
                            });
                        }
                        EventKind::TokenUsageUpdated { last, .. } => {
                            self.update_child_task(&spec.thread_id, &spec.dispatch_id, &spec.agent_id, |t| {
                                t.usage.accumulate(last);
                            });
                        }
                        EventKind::ApprovalRequested { approval_id: child_approval_id, turn_id, request } => {
                            if let Some((_parent_id, rx)) =
                                self.register_pending_approval(&spec.thread_id, &spec.agent_id, request)
                            {
                                let subs = submissions.clone();
                                let ctid = child_thread_id.clone();
                                let cancel = child_shutdown.clone();
                                pending_tasks.push(tokio::spawn(async move {
                                    let decision = tokio::select! {
                                        biased;
                                        () = cancel.cancelled() => ApprovalDecision::Cancel,
                                        ans = rx => ans.unwrap_or(ApprovalDecision::Cancel),
                                    };
                                    let _ = subs
                                        .send(Box::new(Submission {
                                            id: SubmissionId(format!("ext-child-appr-{}", child_approval_id.0)),
                                            thread_id: ctid,
                                            epoch: SessionEpoch(0),
                                            op: Op::ApprovalResponse {
                                                approval_id: child_approval_id,
                                                turn_id,
                                                decision,
                                            },
                                        }))
                                        .await;
                                }));
                            }
                        }
                        EventKind::TurnCompleted { turn } => {
                            self.update_child_task(&spec.thread_id, &spec.dispatch_id, &spec.agent_id, |t| {
                                t.turns = t.turns.saturating_add(1);
                                if let Some(err) = &turn.error {
                                    t.diagnostic = Some(err.clone());
                                }
                            });
                            final_state = match turn.status {
                                tiechui_protocol::TurnStatus::Completed => AgentState::Completed,
                                tiechui_protocol::TurnStatus::Interrupted => AgentState::Cancelled,
                                tiechui_protocol::TurnStatus::Failed => AgentState::Failed,
                                tiechui_protocol::TurnStatus::InProgress => AgentState::Completed,
                            };
                            if let Some(next_msg) = steer_rx.as_mut().and_then(|rx| rx.try_recv().ok()) {
                                sub_seq += 1;
                                let _ = submissions
                                    .send(Box::new(Submission {
                                        id: SubmissionId(format!("ext-child-follow-{sub_seq}")),
                                        thread_id: child_thread_id.clone(),
                                        epoch: SessionEpoch(0),
                                        op: Op::UserInput {
                                            content: vec![InputContent::Text { text: next_msg }],
                                            delivery: InputDelivery::FollowUp,
                                            client_id: None,
                                        },
                                    }))
                                    .await;
                                continue;
                            }
                            child_shutdown.cancel();
                            break;
                        }
                        EventKind::Error { message } => {
                            self.update_child_task(&spec.thread_id, &spec.dispatch_id, &spec.agent_id, |t| {
                                t.diagnostic = Some(message);
                            });
                        }
                        _ => {}
                    }
                }
            }
        }
        for t in pending_tasks {
            t.abort();
        }
        let _ = tokio::time::timeout(Duration::from_secs(5), handle.task).await;
        Ok(final_state)
    }

    fn update_child_task(
        &self,
        thread_id: &ThreadId,
        dispatch_id: &str,
        agent_id: &str,
        f: impl FnOnce(&mut AgentTask),
    ) {
        let updated = {
            let mut map = lock(&self.subagents);
            let Some(parent) = map.get_mut(thread_id) else {
                return;
            };
            let mut changed = false;
            if let Some(rec) = parent.records.iter_mut().find(|r| r.id == dispatch_id)
                && let Some(task) = rec.tasks.iter_mut().find(|t| t.id == agent_id)
            {
                f(task);
                changed = true;
            }
            changed
        };
        if updated {
            self.emit_subagents_view(thread_id);
        }
    }

    fn finish_child_task(
        &self,
        thread_id: &ThreadId,
        dispatch_id: &str,
        agent_id: &str,
        state: AgentState,
        diagnostic: Option<String>,
    ) {
        {
            let mut map = lock(&self.subagents);
            if let Some(parent) = map.get_mut(thread_id) {
                parent.active.remove(agent_id);
                if let Some(rec) = parent.records.iter_mut().find(|r| r.id == dispatch_id)
                    && let Some(task) = rec.tasks.iter_mut().find(|t| t.id == agent_id)
                {
                    if task.state.active() {
                        task.state = state;
                    }
                    if let Some(diag) = diagnostic {
                        task.diagnostic = Some(diag);
                    }
                }
            }
        }
        self.withdraw_child_approvals(thread_id, agent_id);
        self.emit_subagents_view(thread_id);
    }
}

struct ChildLaunchSpec {
    thread_id: ThreadId,
    dispatch_id: String,
    agent_id: String,
    cwd: PathBuf,
    runtime: Option<String>,
    model: Option<String>,
    thinking: Option<ThinkingLevel>,
    runtime_options: Option<RuntimeOptions>,
    effective_mode: String,
    task: String,
    resumed: bool,
    cancel: CancellationToken,
    steer_rx: Option<mpsc::UnboundedReceiver<String>>,
    done_tx: watch::Sender<bool>,
    done_rx: watch::Receiver<bool>,
}

struct ToolReply {
    text: String,
    structured: Option<Value>,
    is_error: bool,
}

impl ToolReply {
    fn ok(text: String, structured: Option<Value>) -> Self {
        Self {
            text,
            structured,
            is_error: false,
        }
    }

    fn json(value: Value) -> Self {
        let text = serde_json::to_string_pretty(&value).unwrap_or_else(|_| value.to_string());
        Self {
            text,
            structured: Some(value),
            is_error: false,
        }
    }
}

struct ParsedDispatchItem {
    agent: Option<String>,
    name: Option<String>,
    runtime: Option<String>,
    background: bool,
    task: String,
    cwd: Option<String>,
    model: Option<String>,
    thinking: Option<ThinkingLevel>,
    runtime_options: Option<RuntimeOptions>,
    mode: Option<String>,
}

struct ParsedDispatch {
    mode: &'static str,
    all_background: bool,
    tasks: Vec<ParsedDispatchItem>,
}

#[derive(Deserialize)]
struct RawMcpTask {
    agent: Option<String>,
    name: Option<String>,
    runtime: Option<String>,
    background: Option<bool>,
    task: String,
    cwd: Option<String>,
    model: Option<String>,
    thinking: Option<String>,
    runtime_options: Option<RuntimeOptions>,
    mode: Option<String>,
}

fn parse_thinking(raw: Option<&str>) -> Result<Option<ThinkingLevel>, String> {
    match raw.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        None | Some("" | "inherit") => Ok(None),
        Some("off") => Ok(Some(ThinkingLevel::Off)),
        Some("minimal") => Ok(Some(ThinkingLevel::Minimal)),
        Some("low") => Ok(Some(ThinkingLevel::Low)),
        Some("medium") => Ok(Some(ThinkingLevel::Medium)),
        Some("high") => Ok(Some(ThinkingLevel::High)),
        Some("xhigh") => Ok(Some(ThinkingLevel::Xhigh)),
        Some("max") => Ok(Some(ThinkingLevel::Max)),
        Some(other) => Err(format!("invalid thinking level '{other}'")),
    }
}

fn parse_mcp_dispatch_args(args: &Value) -> Result<ParsedDispatch, String> {
    let top_bg = args["background"].as_bool();
    let (mode, raw_list): (&'static str, Vec<RawMcpTask>) = if let Some(arr) = args.get("tasks") {
        let parsed: Vec<RawMcpTask> =
            serde_json::from_value(arr.clone()).map_err(|e| e.to_string())?;
        ("parallel", parsed)
    } else if let Some(arr) = args.get("chain") {
        let parsed: Vec<RawMcpTask> =
            serde_json::from_value(arr.clone()).map_err(|e| e.to_string())?;
        ("chain", parsed)
    } else {
        let parsed: RawMcpTask = serde_json::from_value(args.clone()).map_err(|e| e.to_string())?;
        ("single", vec![parsed])
    };
    if raw_list.is_empty() {
        return Err("Tasks must not be empty".into());
    }
    let mut tasks = Vec::with_capacity(raw_list.len());
    for raw in raw_list {
        if raw.task.trim().is_empty() {
            return Err("Task text must not be empty".into());
        }
        let background = raw.background.or(top_bg).unwrap_or(true);
        let thinking = parse_thinking(raw.thinking.as_deref())?;
        let runtime = raw
            .runtime
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        let external = runtime.as_deref().is_some_and(|rt| rt != DEFAULT_RUNTIME);
        if external && thinking.is_some() {
            return Err("external agents use runtime_options".into());
        }
        if !external && raw.runtime_options.is_some() {
            return Err("native agents use thinking".into());
        }
        tasks.push(ParsedDispatchItem {
            agent: raw
                .agent
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty()),
            name: raw
                .name
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty()),
            runtime,
            background,
            task: raw.task,
            cwd: raw.cwd,
            model: raw
                .model
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty()),
            thinking,
            runtime_options: raw.runtime_options,
            mode: raw.mode,
        });
    }
    let all_background = tasks.iter().all(|t| t.background);
    Ok(ParsedDispatch {
        mode,
        all_background,
        tasks,
    })
}

fn resolve_child_cwd(parent_cwd: &Path, child: Option<&str>) -> Result<PathBuf, String> {
    let boundary = fs::canonicalize(parent_cwd).map_err(|e| e.to_string())?;
    let candidate = parent_cwd.join(child.unwrap_or("."));
    let resolved = fs::canonicalize(&candidate).map_err(|e| e.to_string())?;
    if !resolved.starts_with(&boundary) || !resolved.is_dir() {
        return Err("Child cwd must remain inside the parent workspace".into());
    }
    Ok(resolved)
}

fn truncate_preview(text: &str) -> String {
    if text.len() <= PREVIEW_BYTES {
        return text.to_owned();
    }
    let mut end = PREVIEW_BYTES;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}

fn task_caller(lease: &ActiveMcpLease) -> TaskCaller {
    TaskCaller {
        session_id: lease.thread_id.0.clone(),
        cwd: lease.cwd.clone(),
        runtime: lease.runtime.clone(),
    }
}

fn req_str(args: &Value, key: &str) -> Result<String, String> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| format!("`{key}` is required"))
}

fn parse_opt_json<T: serde::de::DeserializeOwned>(
    raw: Option<&Value>,
) -> Result<Option<T>, String> {
    match raw {
        None | Some(Value::Null) => Ok(None),
        Some(v) => serde_json::from_value(v.clone())
            .map(Some)
            .map_err(|e| e.to_string()),
    }
}

fn external_records_path(home: &Path, thread_id: &str) -> Option<PathBuf> {
    if thread_id.is_empty()
        || thread_id.contains(['/', '\\', '\0'])
        || thread_id == "."
        || thread_id == ".."
    {
        return None;
    }
    Some(
        home.join("state/subagents/external-records")
            .join(format!("{thread_id}.json")),
    )
}

fn save_external_records(
    home: &Path,
    thread_id: &str,
    records: &[AgentDispatch],
) -> Result<(), String> {
    let Some(target) = external_records_path(home, thread_id) else {
        return Err("invalid thread_id".into());
    };
    if let Some(parent) = target.parent() {
        tiechui_config::private::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let tmp = target.with_extension(format!("tmp.{}", std::process::id()));
    let bytes = serde_json::to_vec(records).map_err(|e| e.to_string())?;
    fs::write(&tmp, &bytes).map_err(|e| e.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
    }
    fs::rename(&tmp, &target).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        e.to_string()
    })
}

fn load_external_records(home: &Path, thread_id: &str) -> Vec<AgentDispatch> {
    let Some(path) = external_records_path(home, thread_id) else {
        return Vec::new();
    };
    let Ok(bytes) = fs::read(path) else {
        return Vec::new();
    };
    serde_json::from_slice(&bytes).unwrap_or_default()
}

fn core_tool_defs() -> Vec<Value> {
    let plan = crate::plan::plan_tool_spec();
    let runtime_options = RuntimeOptions::tool_schema();
    vec![
        json!({
            "name": "subagent",
            "description": "Delegate isolated tasks to a child agent (`chui`, `codex`, `claude`, or `agy`). Runs in background by default; pass `background: false` to wait.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "task": { "type": "string" },
                    "tasks": { "type": "array", "items": { "type": "object", "required": ["task"], "properties": { "task": { "type": "string" }, "name": { "type": "string" }, "runtime": { "type": "string" }, "model": { "type": "string" }, "runtime_options": runtime_options, "cwd": { "type": "string" }, "background": { "type": "boolean" }, "mode": { "type": "string" } } } },
                    "name": { "type": "string" },
                    "runtime": { "type": "string" },
                    "model": { "type": "string" },
                    "thinking": { "type": "string" },
                    "runtime_options": runtime_options,
                    "cwd": { "type": "string" },
                    "background": { "type": "boolean" },
                    "mode": { "type": "string" }
                }
            }
        }),
        json!({
            "name": "subagent_send",
            "description": "Send a follow-up message to a running subagent or resume a settled one by `agent_id` or `name`.",
            "inputSchema": {
                "type": "object",
                "required": ["to", "message"],
                "properties": {
                    "to": { "type": "string" },
                    "message": { "type": "string" },
                    "background": { "type": "boolean" }
                }
            }
        }),
        json!({
            "name": "subagent_result",
            "description": "Read the latest status and output of a subagent by `id` (`agent_id` or `name`) or `result_id`.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "string" },
                    "result_id": { "type": "string" }
                }
            }
        }),
        json!({
            "name": "subagent_stop",
            "description": "Stop an active subagent by `id` (`agent_id` or `name`).",
            "inputSchema": {
                "type": "object",
                "required": ["id"],
                "properties": { "id": { "type": "string" } }
            }
        }),
        json!({
            "name": "subagent_list",
            "description": "List all subagents in the current session with runtime, state, model, and usage.",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": plan.name,
            "description": plan.description,
            "inputSchema": plan.input_schema
        }),
        json!({
            "name": "task_list",
            "description": "List tasks in the current workspace, bot, or group scope.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "scope": { "type": "string", "enum": ["project", "bot", "group"] },
                    "project_path": { "type": "string" },
                    "status": { "type": "string" }
                }
            }
        }),
        json!({
            "name": "task_get",
            "description": "Get details of a single task by id or title.",
            "inputSchema": {
                "type": "object",
                "required": ["task"],
                "properties": {
                    "task": { "type": "string" },
                    "scope": { "type": "string", "enum": ["project", "bot", "group"] },
                    "project_path": { "type": "string" }
                }
            }
        }),
        json!({
            "name": "task_add",
            "description": "Create a new task in the current workspace or bot scope.",
            "inputSchema": {
                "type": "object",
                "required": ["title"],
                "properties": {
                    "title": { "type": "string" },
                    "description": { "type": "string" },
                    "status": { "type": "string" },
                    "priority": { "type": "string" },
                    "labels": { "type": "array", "items": { "type": "string" } },
                    "scope": { "type": "string", "enum": ["project", "bot", "group"] },
                    "project_path": { "type": "string" }
                }
            }
        }),
        json!({
            "name": "task_update",
            "description": "Update fields of an existing task.",
            "inputSchema": {
                "type": "object",
                "required": ["task"],
                "properties": {
                    "task": { "type": "string" },
                    "title": { "type": "string" },
                    "description": { "type": "string" },
                    "status": { "type": "string" },
                    "priority": { "type": "string" },
                    "labels": { "type": "array", "items": { "type": "string" } },
                    "scope": { "type": "string", "enum": ["project", "bot", "group"] },
                    "project_path": { "type": "string" }
                }
            }
        }),
        json!({
            "name": "tool_search",
            "description": "Search and unlock deferred Tiechui tools (such as bot session and worktree tools) by keyword.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string" }
                }
            }
        }),
    ]
}

fn deferred_tool_defs() -> Vec<Value> {
    let mut tools = vec![
        json!({
            "name": "bot_session_list",
            "description": "List active and recent sessions across Tiechui bots.",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "bot_session_read",
            "description": "Read recent turns from another bot session.",
            "inputSchema": {
                "type": "object",
                "required": ["session_id"],
                "properties": {
                    "session_id": { "type": "string" },
                    "limit": { "type": "integer" }
                }
            }
        }),
        json!({
            "name": "bot_session_send",
            "description": "Send a message to another bot session.",
            "inputSchema": {
                "type": "object",
                "required": ["session_id", "message"],
                "properties": {
                    "session_id": { "type": "string" },
                    "message": { "type": "string" }
                }
            }
        }),
        json!({
            "name": "bot_session_stop",
            "description": "Stop another running bot session.",
            "inputSchema": {
                "type": "object",
                "required": ["session_id"],
                "properties": { "session_id": { "type": "string" } }
            }
        }),
        json!({
            "name": "bot_worktree_list",
            "description": "List bot-managed git worktrees.",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "bot_worktree_start",
            "description": "Start a new bot worktree task.",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "bot_worktree_send",
            "description": "Send a message to a running bot worktree session.",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "bot_worktree_stop",
            "description": "Stop a running bot worktree session.",
            "inputSchema": { "type": "object", "properties": {} }
        }),
    ];
    tools.extend(group_cli::specs().into_iter().map(|(_, name, description, schema)| {
        json!({ "name": name, "description": description, "inputSchema": schema })
    }));
    tools
}

fn list_tools_for_lease(lease: &ActiveMcpLease) -> Vec<Value> {
    let mut tools = core_tool_defs();
    if let Some(writer) = &lease.write_visual {
        let spec = writer.spec();
        tools.push(json!({
            "name": spec.name,
            "description": spec.description,
            "inputSchema": spec.input_schema,
        }));
    }
    for def in deferred_tool_defs() {
        let name = def["name"].as_str().unwrap_or("");
        if !lease.allow_worktree && name.starts_with("bot_worktree_") {
            continue;
        }
        if lease.is_bot || lease.unlocked_tools.contains(name) {
            tools.push(def);
        }
    }
    tools
}

async fn handle_mcp_get(State(hub): State<Arc<BuiltinMcpHub>>, headers: HeaderMap) -> Response {
    if hub.authenticate(&headers).is_none() {
        return unauthorized_response();
    }
    StatusCode::METHOD_NOT_ALLOWED.into_response()
}

async fn handle_mcp_delete(State(hub): State<Arc<BuiltinMcpHub>>, headers: HeaderMap) -> Response {
    if hub.authenticate(&headers).is_none() {
        return unauthorized_response();
    }
    StatusCode::NO_CONTENT.into_response()
}

async fn handle_mcp_post(
    State(hub): State<Arc<BuiltinMcpHub>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let Some(lease) = hub.authenticate(&headers) else {
        return unauthorized_response();
    };
    let payload: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(err) => {
            return json_response(
                StatusCode::BAD_REQUEST,
                &lease.thread_id.0,
                json!({
                    "jsonrpc": "2.0",
                    "id": null,
                    "error": { "code": -32700, "message": format!("Parse error: {err}") }
                }),
            );
        }
    };
    if let Some(batch) = payload.as_array() {
        let mut responses = Vec::new();
        for item in batch {
            if let Some(resp) = handle_rpc_item(&hub, &lease, item).await {
                responses.push(resp);
            }
        }
        if responses.is_empty() {
            return accepted_response(&lease.thread_id.0);
        }
        return json_response(StatusCode::OK, &lease.thread_id.0, Value::Array(responses));
    }
    match handle_rpc_item(&hub, &lease, &payload).await {
        Some(resp) => json_response(StatusCode::OK, &lease.thread_id.0, resp),
        None => accepted_response(&lease.thread_id.0),
    }
}

async fn handle_rpc_item(
    hub: &Arc<BuiltinMcpHub>,
    lease: &ActiveMcpLease,
    item: &Value,
) -> Option<Value> {
    let method = item.get("method").and_then(Value::as_str).unwrap_or("");
    let id = item.get("id")?;
    if method.starts_with("notifications/") {
        return None;
    }
    let params = item.get("params").cloned().unwrap_or_else(|| json!({}));
    let reply = match method {
        "initialize" => {
            let version = params["protocolVersion"]
                .as_str()
                .filter(|v| !v.is_empty())
                .unwrap_or(DEFAULT_MCP_PROTOCOL_VERSION);
            Ok(json!({
                "protocolVersion": version,
                "capabilities": {
                    "tools": { "listChanged": true }
                },
                "serverInfo": {
                    "name": MCP_SERVER_NAME,
                    "version": env!("CARGO_PKG_VERSION")
                }
            }))
        }
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({ "tools": list_tools_for_lease(lease) })),
        "tools/call" => {
            let tool_name = params["name"].as_str().unwrap_or("");
            let args = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            match hub.call_tool(lease, tool_name, args).await {
                Ok(reply) => {
                    let mut out = json!({
                        "content": [{ "type": "text", "text": reply.text }],
                        "isError": reply.is_error,
                    });
                    if let Some(structured) = reply.structured {
                        out["structuredContent"] = structured;
                    }
                    Ok(out)
                }
                Err(err) => Ok(json!({
                    "content": [{ "type": "text", "text": err }],
                    "isError": true,
                })),
            }
        }
        other => Err((-32601, format!("Method not found: {other}"))),
    };
    Some(match reply {
        Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
        Err((code, message)) => json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": code, "message": message }
        }),
    })
}

fn unauthorized_response() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        )],
        r#"{"error":"unauthorized"}"#,
    )
        .into_response()
}

fn accepted_response(session_id: &str) -> Response {
    let mut resp = StatusCode::ACCEPTED.into_response();
    if let Ok(val) = HeaderValue::from_str(session_id) {
        resp.headers_mut().insert("mcp-session-id", val);
    }
    resp
}

fn json_response(status: StatusCode, session_id: &str, body: Value) -> Response {
    let text = body.to_string();
    let mut resp = (
        status,
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        )],
        text,
    )
        .into_response();
    if let Ok(val) = HeaderValue::from_str(session_id) {
        resp.headers_mut().insert("mcp-session-id", val);
    }
    resp
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::app_server::Server;

    pub(in crate::app_server) async fn mcp_post(
        url: &str,
        token: Option<&str>,
        body: Value,
    ) -> (StatusCode, Value) {
        let client = reqwest::Client::new();
        let mut req = client.post(url).json(&body);
        if let Some(tok) = token {
            req = req.header(header::AUTHORIZATION, format!("Bearer {tok}"));
        }
        let resp = req.send().await.expect("http response");
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        let json = serde_json::from_str(&text).unwrap_or_else(|_| json!({ "raw": text }));
        (status, json)
    }

    #[tokio::test]
    async fn builtin_mcp_auth_lifecycle_tool_gateway_and_set_plan() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("project");
        fs::create_dir_all(&cwd).unwrap();
        let server = Server::new(dir.path().to_path_buf());
        let (cfg, lease) = server
            .builtin_mcp
            .issue_lease("thr-mcp-1", &cwd, "codex", None, mpsc::channel(1).0)
            .expect("issue lease");

        // Reject missing and wrong bearer tokens.
        let (status_no_auth, _) = mcp_post(
            &cfg.url,
            None,
            json!({"jsonrpc": "2.0", "id": 1, "method": "ping"}),
        )
        .await;
        assert_eq!(status_no_auth, StatusCode::UNAUTHORIZED);

        let (status_bad_auth, _) = mcp_post(
            &cfg.url,
            Some("wrong-token"),
            json!({"jsonrpc": "2.0", "id": 1, "method": "ping"}),
        )
        .await;
        assert_eq!(status_bad_auth, StatusCode::UNAUTHORIZED);

        // Initialize handshake succeeds with valid token.
        let (status_init, init_resp) = mcp_post(
            &cfg.url,
            Some(&cfg.bearer_token),
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": { "protocolVersion": "2025-03-26" }
            }),
        )
        .await;
        assert_eq!(status_init, StatusCode::OK);
        assert_eq!(init_resp["result"]["serverInfo"]["name"], "tiechui");

        // Tool Gateway (#7): non-bot session lists core tools and defers bot_* tools.
        let (_, list_before) = mcp_post(
            &cfg.url,
            Some(&cfg.bearer_token),
            json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
        )
        .await;
        let names_before: Vec<&str> = list_before["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["name"].as_str())
            .collect();
        assert!(names_before.contains(&"subagent"));
        assert!(names_before.contains(&"set_plan"));
        let plan_schema = &list_before["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool["name"] == "set_plan")
            .unwrap()["inputSchema"]["properties"]["steps"]["items"]["properties"];
        assert_eq!(
            plan_schema["status"]["enum"],
            json!(["pending", "in_progress", "completed", "skipped", "failed"])
        );
        assert_eq!(plan_schema["active_form"]["type"], "string");
        assert!(names_before.contains(&"task_list"));
        assert!(!names_before.contains(&"task_delete"));
        assert!(names_before.contains(&"tool_search"));
        assert!(!names_before.contains(&"bot_session_list"));

        // tool_search unlocks deferred bot_* tools for this lease.
        let (_, search_resp) = mcp_post(
            &cfg.url,
            Some(&cfg.bearer_token),
            json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": { "name": "tool_search", "arguments": { "query": "bot_session" } }
            }),
        )
        .await;
        assert_eq!(search_resp["result"]["isError"], false);
        let (_, list_after) = mcp_post(
            &cfg.url,
            Some(&cfg.bearer_token),
            json!({"jsonrpc": "2.0", "id": 4, "method": "tools/list"}),
        )
        .await;
        let names_after: Vec<&str> = list_after["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["name"].as_str())
            .collect();
        assert!(names_after.contains(&"bot_session_list"));

        // Revoking lease immediately invalidates the bearer token.
        lease.revoke();
        let (status_revoked, _) = mcp_post(
            &cfg.url,
            Some(&cfg.bearer_token),
            json!({"jsonrpc": "2.0", "id": 6, "method": "ping"}),
        )
        .await;
        assert_eq!(status_revoked, StatusCode::UNAUTHORIZED);

        server.shutdown_all().await;
    }

    #[tokio::test]
    async fn builtin_mcp_subagent_conflict_returns_active_and_settled_summary() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("project");
        fs::create_dir_all(&cwd).unwrap();
        let server = Server::new(dir.path().to_path_buf());
        let (cfg, _lease) = server
            .builtin_mcp
            .issue_lease("thr-mcp-2", &cwd, "codex", None, mpsc::channel(1).0)
            .expect("issue lease");
        {
            let mut map = lock(&server.builtin_mcp.subagents);
            let parent = map.entry(ThreadId("thr-mcp-2".into())).or_default();
            parent.records.push(AgentDispatch {
                id: "d1".into(),
                session_id: "thr-mcp-2".into(),
                mode: "parallel".into(),
                background: true,
                started_at: 1,
                tasks: vec![
                    AgentTask {
                        id: "ag1".into(),
                        name: Some("auditor".into()),
                        runtime: Some("claude".into()),
                        background: true,
                        fork: false,
                        started_at: 1,
                        agent: "default".into(),
                        task: "Audit auth".into(),
                        state: AgentState::Running,
                        output: String::new(),
                        thinking: String::new(),
                        diagnostic: None,
                        output_path: None,
                        thinking_path: None,
                        usage: TokenUsage::default(),
                        turns: 1,
                        model: "claude-sonnet".into(),
                    },
                    AgentTask {
                        id: "ag2".into(),
                        name: Some("reviewer".into()),
                        runtime: Some("codex".into()),
                        background: true,
                        fork: false,
                        started_at: 1,
                        agent: "default".into(),
                        task: "Review tests".into(),
                        state: AgentState::Completed,
                        output: "Looks good".into(),
                        thinking: String::new(),
                        diagnostic: None,
                        output_path: None,
                        thinking_path: None,
                        usage: TokenUsage::default(),
                        turns: 2,
                        model: "gpt-5".into(),
                    },
                ],
            });
        }
        let (_, resp) = mcp_post(
            &cfg.url,
            Some(&cfg.bearer_token),
            json!({
                "jsonrpc": "2.0",
                "id": 10,
                "method": "tools/call",
                "params": {
                    "name": "subagent",
                    "arguments": { "name": "auditor", "task": "Duplicate" }
                }
            }),
        )
        .await;
        assert_eq!(resp["result"]["isError"], true);
        let text = resp["result"]["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("already in use"), "{text}");
        assert!(text.contains("ag1"), "{text}");
        assert!(text.contains("ag2"), "{text}");
        assert!(text.contains("Reusable settled"), "{text}");
        assert!(text.contains("subagent_send"), "{text}");

        server.shutdown_all().await;
    }

    #[cfg(feature = "workspace")]
    #[tokio::test]
    async fn builtin_mcp_task_tools_allow_updates_but_reject_deletion() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("project");
        fs::create_dir_all(&cwd).unwrap();
        let server = Server::new(dir.path().to_path_buf());
        let (cfg, _lease) = server
            .builtin_mcp
            .issue_lease("thr-mcp-tasks", &cwd, "codex", None, mpsc::channel(1).0)
            .expect("issue lease");

        let call = async |name: &str, arguments: Value| {
            let (status, reply) = mcp_post(
                &cfg.url,
                Some(&cfg.bearer_token),
                json!({
                    "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                    "params": { "name": name, "arguments": arguments }
                }),
            )
            .await;
            assert_eq!(status, StatusCode::OK);
            reply["result"].clone()
        };
        let search = call("tool_search", json!({"query": "task_delete"})).await;
        assert_eq!(search["isError"], false);
        assert_eq!(search["structuredContent"]["tools"], json!([]));
        assert_eq!(search["structuredContent"]["unlocked"], json!([]));

        let added = call(
            "task_add",
            json!({"title": "Verify builtin MCP task", "priority": "high"}),
        )
        .await;
        assert_eq!(added["isError"], false, "{added}");
        let id = added["structuredContent"]["id"].as_str().unwrap();
        let listed = call("task_list", json!({})).await;
        assert_eq!(listed["isError"], false, "{listed}");
        assert!(listed["content"][0]["text"].as_str().unwrap().contains(id));

        let updated = call("task_update", json!({"task": id, "status": "done"})).await;
        assert_eq!(updated["isError"], false, "{updated}");
        assert_eq!(updated["structuredContent"]["status"], "done");

        let denied = call("task_delete", json!({"id": id, "project_path": cwd})).await;
        assert_eq!(denied["isError"], true, "{denied}");
        assert_eq!(
            denied["content"][0]["text"],
            "Unknown MCP tool 'task_delete'"
        );
        let task = call("task_get", json!({"task": id})).await;
        assert_eq!(task["isError"], false, "{task}");
        assert_eq!(task["structuredContent"], updated["structuredContent"]);

        server.shutdown_all().await;
    }

    #[tokio::test]
    async fn builtin_mcp_subagent_list_result_stop_and_approval_routing() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("project");
        fs::create_dir_all(&cwd).unwrap();
        let server = Server::new(dir.path().to_path_buf());
        let tid = ThreadId("thr-mcp-3".into());
        let (cfg, _lease) = server
            .builtin_mcp
            .issue_lease(&tid.0, &cwd, "codex", None, mpsc::channel(1).0)
            .expect("issue lease");

        let cancel = CancellationToken::new();
        let (steer_tx, mut steer_rx) = mpsc::unbounded_channel();
        {
            let mut map = lock(&server.builtin_mcp.subagents);
            let parent = map.entry(tid.clone()).or_default();
            parent.active.insert(
                "ag1".into(),
                ActiveExtChild {
                    cancel: cancel.clone(),
                    steer: steer_tx,
                },
            );
            parent.records.push(AgentDispatch {
                id: "d1".into(),
                session_id: tid.0.clone(),
                mode: "single".into(),
                background: true,
                started_at: 1,
                tasks: vec![AgentTask {
                    id: "ag1".into(),
                    name: Some("helper".into()),
                    runtime: Some("claude".into()),
                    background: true,
                    fork: false,
                    started_at: 1,
                    agent: "default".into(),
                    task: "Run checks".into(),
                    state: AgentState::Running,
                    output: "partial output".into(),
                    thinking: String::new(),
                    diagnostic: None,
                    output_path: None,
                    thinking_path: None,
                    usage: TokenUsage::default(),
                    turns: 1,
                    model: "claude-sonnet".into(),
                }],
            });
        }

        // Direct user follow-up queues into active child without waking parent.
        let (sent_id, status) = server
            .builtin_mcp
            .direct_send(&tid, cwd.clone(), "helper", "Also check lint", false)
            .await
            .expect("direct send");
        assert_eq!(sent_id, "ag1");
        assert_eq!(status, "queued");
        assert_eq!(steer_rx.try_recv().unwrap(), "Also check lint");

        // Shared approval routing answers and resolves the pending child approval.
        let (approval_id, rx) = server
            .builtin_mcp
            .register_pending_approval(
                &tid,
                "ag1",
                ApprovalRequest::Permission {
                    actor: None,
                    call_id: "c1".into(),
                    tool: "bash".into(),
                    arguments: json!({"command": "cargo test"}),
                    surface: "command".into(),
                    values: vec!["cargo test".into()],
                    matched_pattern: None,
                    origin: "claude".into(),
                    session_patterns: vec!["cargo test".into()],
                    preview: None,
                    reason: None,
                },
            )
            .expect("registered approval");
        assert!(server.builtin_mcp.try_answer_approval(
            &tid,
            &approval_id,
            ApprovalDecision::AllowOnce
        ));
        assert_eq!(rx.await.unwrap(), ApprovalDecision::AllowOnce);

        // subagent_list & subagent_result & subagent_stop via HTTP MCP.
        let (_, listed) = mcp_post(
            &cfg.url,
            Some(&cfg.bearer_token),
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": { "name": "subagent_list", "arguments": {} }
            }),
        )
        .await;
        assert_eq!(listed["result"]["isError"], false);
        assert!(
            listed["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("ag1")
        );

        let (_, res) = mcp_post(
            &cfg.url,
            Some(&cfg.bearer_token),
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": { "name": "subagent_result", "arguments": { "id": "helper" } }
            }),
        )
        .await;
        assert_eq!(res["result"]["content"][0]["text"], "partial output");

        let (_, stopped) = mcp_post(
            &cfg.url,
            Some(&cfg.bearer_token),
            json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": { "name": "subagent_stop", "arguments": { "id": "helper" } }
            }),
        )
        .await;
        assert_eq!(stopped["result"]["isError"], false);
        assert!(cancel.is_cancelled());

        server.shutdown_all().await;
    }
}
