//! Built-in local Streamable HTTP MCP server (`127.0.0.1:0/mcp`) for external runtimes.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::Router;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tiechui_module_api::Tool;
use tiechui_module_subagents::child_session_path;
use tiechui_protocol::{
    AgentDispatch, AgentState, AgentTask, ApprovalDecision, ApprovalId, ApprovalRequest,
    DEFAULT_RUNTIME, EventKind, InputContent, InputDelivery, Item, KnownItem, Op, RuntimeOptions,
    SUBAGENTS_EVENT, SessionEpoch, SubagentsView, Submission, SubmissionId, ThinkingLevel,
    ThreadId, TokenUsage,
};
use tiechui_runtime::{
    BuiltinMcpConfig, McpPlanRequest, Open as ExternalOpen, clamp_child_permission_mode,
};
use tokio::net::TcpListener;
use tokio::sync::{Semaphore, mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use super::{Server, lock};
use crate::bot::{BotSessionAction, BotSessionHost as _};
use crate::loopback::{constant_time_eq, generate_secret_token};
use crate::session_tools::{CallerKind, DISPATCHED_REFUSAL, SessionCaller, SessionToolHost as _};
use crate::task_cli::{TaskAgentAction, TaskCaller, TaskSessionHost as _};
use crate::visuals::WriteVisual;

const MCP_SERVER_NAME: &str = "tiechui";
const DEFAULT_MCP_PROTOCOL_VERSION: &str = "2025-03-26";
const MAX_PARALLEL_TASKS: usize = 8;
const MAX_CONCURRENT_TASKS: usize = 8;
const PREVIEW_BYTES: usize = 50 * 1024;
const STREAM_BROADCAST_INTERVAL: Duration = Duration::from_millis(100);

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
    session_caller: CallerKind,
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

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct ChildMeta {
    cwd: PathBuf,
    permission_mode: String,
}

#[derive(Clone, Default, Serialize, Deserialize)]
struct PersistedExternalRecords {
    records: Vec<AgentDispatch>,
    #[serde(default)]
    child_meta: HashMap<String, ChildMeta>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum StoredExternalState {
    Structured(PersistedExternalRecords),
    Legacy(Vec<AgentDispatch>),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum EmitUrgency {
    Throttled,
    Immediate,
}

struct DiskFlushWait {
    target_seq: u64,
    rx: watch::Receiver<u64>,
}

impl DiskFlushWait {
    async fn wait(mut self) {
        while *self.rx.borrow_and_update() < self.target_seq {
            if self.rx.changed().await.is_err() {
                break;
            }
        }
    }
}

struct ViewPublishPlan {
    view: SubagentsView,
    wait: Option<DiskFlushWait>,
    sync_snapshot: Option<PersistedExternalRecords>,
}

struct ParentSubagents {
    records: Vec<AgentDispatch>,
    child_meta: HashMap<String, ChildMeta>,
    next_seq: u64,
    active: HashMap<String, ActiveExtChild>,
    pending_approvals: HashMap<ApprovalId, PendingExtApproval>,
    slots: Arc<Semaphore>,
    view_dirty: bool,
    last_broadcast: Option<Instant>,
    flush_gen: u64,
    flush_task: Option<JoinHandle<()>>,
    disk_dirty: bool,
    disk_flushing: bool,
    disk_seq: u64,
    disk_flushed: watch::Sender<u64>,
}

impl Default for ParentSubagents {
    fn default() -> Self {
        Self {
            records: Vec::new(),
            child_meta: HashMap::new(),
            next_seq: 0,
            active: HashMap::new(),
            pending_approvals: HashMap::new(),
            slots: Arc::new(Semaphore::new(MAX_CONCURRENT_TASKS)),
            view_dirty: false,
            last_broadcast: None,
            flush_gen: 0,
            flush_task: None,
            disk_dirty: false,
            disk_flushing: false,
            disk_seq: 0,
            disk_flushed: watch::channel(0).0,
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

    fn persisted_snapshot(&self) -> PersistedExternalRecords {
        PersistedExternalRecords {
            records: self.records.clone(),
            child_meta: self.child_meta.clone(),
        }
    }

    fn allocate_id(&mut self) -> String {
        loop {
            self.next_seq += 1;
            let id = format!("ag{}", self.next_seq);
            let exists_in_records = self
                .records
                .iter()
                .any(|r| r.tasks.iter().any(|t| t.id == id));
            if !exists_in_records {
                return id;
            }
        }
    }

    fn converge_dangling_tasks(&mut self) -> bool {
        let mut converged = false;
        for record in &mut self.records {
            for task in &mut record.tasks {
                if let Some(num) = parse_agent_seq(&task.id) {
                    self.next_seq = self.next_seq.max(num);
                }
                if task.state.active() && !self.active.contains_key(&task.id) {
                    task.state = AgentState::Cancelled;
                    if task.diagnostic.is_none() {
                        task.diagnostic = Some("Interrupted before record settlement".into());
                    }
                    converged = true;
                }
            }
        }
        converged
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

#[cfg(test)]
type TestChildOpener = Arc<
    dyn Fn(
            &ChildLaunchSpec,
            PathBuf,
            CancellationToken,
        ) -> Result<(tiechui_core::SessionHandle, ThreadId), String>
        + Send
        + Sync,
>;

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
    next_dispatch: AtomicU64,
    #[cfg(test)]
    test_child_opener: Mutex<Option<TestChildOpener>>,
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
            next_dispatch: AtomicU64::new(1),
            #[cfg(test)]
            test_child_opener: Mutex::new(None),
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
            if let Some(task) = parent.flush_task.take() {
                task.abort();
            }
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
        has_origin: bool,
        visuals: Option<&tiechui_session::SessionVisuals>,
        plans: mpsc::Sender<McpPlanRequest>,
    ) -> Result<(BuiltinMcpConfig, Arc<BuiltinMcpLease>), String> {
        let addr = self.ensure_endpoint()?;
        let lease_id = self.next_lease.fetch_add(1, Ordering::Relaxed);
        let token = generate_secret_token(lease_id)?;
        let tid = ThreadId(thread_id.to_owned());
        #[cfg(feature = "workspace")]
        let bot_id = tiechui_workspace::bot_for_cwd(&self.home, cwd).map(|bot| bot.id);
        #[cfg(not(feature = "workspace"))]
        let bot_id: Option<String> = None;
        let is_bot = bot_id.is_some();
        let session_caller = CallerKind::from_identity(has_origin, bot_id);
        lock(&self.leases).insert(
            tid.clone(),
            ActiveMcpLease {
                lease_id,
                token: token.clone(),
                thread_id: tid.clone(),
                cwd: cwd.to_path_buf(),
                runtime: runtime.to_owned(),
                is_bot,
                session_caller,
                unlocked_tools: HashSet::new(),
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
        let released = {
            let mut leases = lock(&self.leases);
            if leases
                .get(thread_id)
                .is_some_and(|l| l.lease_id == lease_id)
            {
                leases.remove(thread_id);
                true
            } else {
                false
            }
        };
        if !released {
            return;
        }
        let mut subagents = lock(&self.subagents);
        if let Some(mut parent) = subagents.remove(thread_id) {
            if let Some(task) = parent.flush_task.take() {
                task.abort();
            }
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

    #[cfg(test)]
    pub(super) fn lease_token(&self, thread_id: &ThreadId) -> Option<String> {
        lock(&self.leases)
            .get(thread_id)
            .map(|lease| lease.token.clone())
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

    pub(super) async fn hydrate_session(&self, thread_id: &ThreadId) {
        let Some(server) = self.server.upgrade() else {
            return;
        };
        let home = self.home.clone();
        let tid = thread_id.0.clone();
        let Ok((loaded, max_disk_seq)) = tokio::task::spawn_blocking(move || {
            let state = load_external_records(&home, &tid);
            let disk_seq = max_disk_agent_seq(&home, &tid);
            (state, disk_seq)
        })
        .await
        else {
            return;
        };
        let Some((view, disk_wait)) = self.merge_hydrated_state(thread_id, loaded, max_disk_seq)
        else {
            return;
        };
        server.emit_synthetic_event(
            thread_id,
            EventKind::Extension {
                name: SUBAGENTS_EVENT.into(),
                data: json!(view),
            },
        );
        if let Some(wait) = disk_wait {
            wait.wait().await;
        }
    }

    fn merge_hydrated_state(
        &self,
        thread_id: &ThreadId,
        loaded: PersistedExternalRecords,
        max_disk_seq: u64,
    ) -> Option<(SubagentsView, Option<DiskFlushWait>)> {
        let mut map = lock(&self.subagents);
        if loaded.records.is_empty() && !map.contains_key(thread_id) {
            return None;
        }
        let parent = map.entry(thread_id.clone()).or_default();
        parent.next_seq = parent.next_seq.max(max_disk_seq);
        if parent.records.is_empty() && !loaded.records.is_empty() {
            parent.records = loaded.records;
        }
        for (agent_id, meta) in loaded.child_meta {
            parent.child_meta.entry(agent_id).or_insert(meta);
        }
        let converged = parent.converge_dangling_tasks();
        if parent.records.is_empty() {
            if parent.active.is_empty() && parent.pending_approvals.is_empty() {
                map.remove(thread_id);
            }
            return None;
        }
        let wait = converged
            .then(|| self.schedule_disk_flush(thread_id, parent).0)
            .flatten();
        Some((parent.view(), wait))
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
            let parent = map.get_mut(thread_id)?;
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

    fn retract_pending_approval(&self, thread_id: &ThreadId, approval_id: &ApprovalId) {
        let removed = {
            let mut map = lock(&self.subagents);
            map.get_mut(thread_id)
                .and_then(|parent| parent.pending_approvals.remove(approval_id))
                .is_some()
        };
        if removed && let Some(server) = self.server.upgrade() {
            server.emit_synthetic_event(
                thread_id,
                EventKind::ApprovalResolved {
                    approval_id: approval_id.clone(),
                },
            );
        }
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

    fn schedule_disk_flush(
        &self,
        thread_id: &ThreadId,
        parent: &mut ParentSubagents,
    ) -> (Option<DiskFlushWait>, Option<PersistedExternalRecords>) {
        parent.disk_seq = parent.disk_seq.wrapping_add(1);
        let target_seq = parent.disk_seq;
        if let (Some(hub), Ok(handle)) = (
            self.self_weak.upgrade(),
            tokio::runtime::Handle::try_current(),
        ) {
            parent.disk_dirty = true;
            let rx = parent.disk_flushed.subscribe();
            if !parent.disk_flushing {
                parent.disk_flushing = true;
                let tid = thread_id.clone();
                handle.spawn(async move {
                    hub.run_disk_writer(tid).await;
                });
            }
            (Some(DiskFlushWait { target_seq, rx }), None)
        } else {
            let snapshot = parent.persisted_snapshot();
            parent.disk_dirty = false;
            parent.disk_flushed.send_replace(target_seq);
            (None, Some(snapshot))
        }
    }

    async fn run_disk_writer(self: Arc<Self>, thread_id: ThreadId) {
        loop {
            let next = {
                let mut map = lock(&self.subagents);
                let Some(parent) = map.get_mut(&thread_id) else {
                    return;
                };
                if !parent.disk_dirty {
                    parent.disk_flushing = false;
                    return;
                }
                parent.disk_dirty = false;
                (
                    parent.disk_seq,
                    parent.persisted_snapshot(),
                    parent.disk_flushed.clone(),
                )
            };
            let (seq, snapshot, flushed_tx) = next;
            let home = self.home.clone();
            let tid = thread_id.0.clone();
            match tokio::task::spawn_blocking(move || save_external_records(&home, &tid, &snapshot))
                .await
            {
                Ok(Ok(())) => {}
                Ok(Err(err)) => eprintln!(
                    "chui app-server: failed to persist external subagent records for {}: {err}",
                    thread_id.0
                ),
                Err(err) => eprintln!(
                    "chui app-server: external subagent record writer panicked for {}: {err}",
                    thread_id.0
                ),
            }
            flushed_tx.send_replace(seq);
        }
    }

    fn plan_view_publish(
        &self,
        thread_id: &ThreadId,
        parent: &mut ParentSubagents,
        urgency: EmitUrgency,
    ) -> Option<ViewPublishPlan> {
        if urgency == EmitUrgency::Throttled
            && let Some(delay) = parent
                .last_broadcast
                .and_then(|last| STREAM_BROADCAST_INTERVAL.checked_sub(last.elapsed()))
        {
            parent.view_dirty = true;
            if parent.flush_task.is_none()
                && let (Some(hub), Ok(handle)) = (
                    self.self_weak.upgrade(),
                    tokio::runtime::Handle::try_current(),
                )
            {
                parent.flush_gen = parent.flush_gen.wrapping_add(1);
                let generation = parent.flush_gen;
                let tid = thread_id.clone();
                parent.flush_task = Some(handle.spawn(async move {
                    tokio::time::sleep(delay).await;
                    hub.flush_throttled_view(&tid, generation);
                }));
            }
            return None;
        }
        if let Some(task) = parent.flush_task.take() {
            task.abort();
        }
        parent.flush_gen = parent.flush_gen.wrapping_add(1);
        parent.view_dirty = false;
        parent.last_broadcast = Some(Instant::now());
        let view = parent.view();
        let (wait, sync_snapshot) = self.schedule_disk_flush(thread_id, parent);
        Some(ViewPublishPlan {
            view,
            wait,
            sync_snapshot,
        })
    }

    fn execute_view_publish(
        &self,
        thread_id: &ThreadId,
        plan: Option<ViewPublishPlan>,
    ) -> Option<DiskFlushWait> {
        let plan = plan?;
        if let Some(snapshot) = plan.sync_snapshot
            && let Err(err) = save_external_records(&self.home, &thread_id.0, &snapshot)
        {
            eprintln!(
                "chui app-server: failed to persist external subagent records for {}: {err}",
                thread_id.0
            );
        }
        if let Some(server) = self.server.upgrade() {
            server.emit_synthetic_event(
                thread_id,
                EventKind::Extension {
                    name: SUBAGENTS_EVENT.into(),
                    data: json!(plan.view),
                },
            );
        }
        plan.wait
    }

    fn flush_throttled_view(&self, thread_id: &ThreadId, generation: u64) {
        let plan = {
            let mut map = lock(&self.subagents);
            let Some(parent) = map.get_mut(thread_id) else {
                return;
            };
            if parent.flush_gen != generation {
                return;
            }
            parent.flush_task = None;
            if !parent.view_dirty {
                return;
            }
            self.plan_view_publish(thread_id, parent, EmitUrgency::Immediate)
        };
        let _ = self.execute_view_publish(thread_id, plan);
    }

    fn emit_subagents_view(
        &self,
        thread_id: &ThreadId,
        urgency: EmitUrgency,
    ) -> Option<DiskFlushWait> {
        let plan = {
            let mut map = lock(&self.subagents);
            let parent = map.get_mut(thread_id)?;
            self.plan_view_publish(thread_id, parent, urgency)
        };
        self.execute_view_publish(thread_id, plan)
    }

    async fn emit_subagents_view_and_flush(&self, thread_id: &ThreadId) {
        if let Some(wait) = self.emit_subagents_view(thread_id, EmitUrgency::Immediate) {
            wait.wait().await;
        }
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
            other => self.call_prefixed_tool(lease, other, &arguments).await,
        }
    }

    async fn call_prefixed_tool(
        &self,
        lease: &ActiveMcpLease,
        name: &str,
        arguments: &Value,
    ) -> Result<ToolReply, String> {
        if crate::session_tools::is_session_tool_name(name) {
            return self.tool_session(lease, name, arguments).await;
        }
        if name.starts_with("bot_") {
            return self.tool_bot(lease, name, arguments).await;
        }
        Err(format!("Unknown MCP tool '{name}'"))
    }

    async fn tool_session(
        &self,
        lease: &ActiveMcpLease,
        name: &str,
        arguments: &Value,
    ) -> Result<ToolReply, String> {
        if crate::session_tools::is_hidden_for(lease.session_caller.access(), name) {
            return Err(DISPATCHED_REFUSAL.to_owned());
        }
        let Some(action) = crate::session_tools::parse_action(name, arguments)? else {
            return Err(format!("Unknown MCP tool '{name}'"));
        };
        let server = self
            .server
            .upgrade()
            .ok_or_else(|| "app-server is shutting down".to_owned())?;
        let caller = SessionCaller {
            session_id: lease.thread_id.0.clone(),
            cwd: lease.cwd.clone(),
            kind: lease.session_caller.clone(),
        };
        let text = server.orchestration.execute(caller, action).await?;
        Ok(ToolReply::ok(text, None))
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
        let action = parse_bot_tool_action(name, arguments)?;
        let result = server
            .bot_sessions
            .execute(&lease.thread_id.0, action)
            .await?;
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

    fn stop_subagent_inner(
        &self,
        thread_id: &ThreadId,
        id_or_name: &str,
    ) -> Result<(String, Option<DiskFlushWait>), String> {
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
        let wait = self.emit_subagents_view(thread_id, EmitUrgency::Immediate);
        Ok((target_id, wait))
    }

    fn stop_subagent_sync(&self, thread_id: &ThreadId, id_or_name: &str) -> Result<String, String> {
        self.stop_subagent_inner(thread_id, id_or_name)
            .map(|(id, _)| id)
    }

    async fn tool_subagent_stop(
        &self,
        lease: &ActiveMcpLease,
        arguments: &Value,
    ) -> Result<ToolReply, String> {
        let id = req_str(arguments, "id")?;
        let (stopped_id, wait) = self.stop_subagent_inner(&lease.thread_id, &id)?;
        if let Some(wait) = wait {
            wait.wait().await;
        }
        Ok(ToolReply::ok(
            format!("Stopped subagent {stopped_id}."),
            Some(json!({ "agent_id": stopped_id, "state": "cancelled" })),
        ))
    }

    fn next_dispatch_id(&self, prefix: &str, started_at: i64) -> String {
        let seq = self.next_dispatch.fetch_add(1, Ordering::Relaxed);
        format!("{prefix}-{started_at}-{seq}")
    }

    fn register_batch_dispatch(
        &self,
        lease: &ActiveMcpLease,
        parsed: ParsedDispatch,
        resolved_cwds: Vec<PathBuf>,
        max_disk_seq: u64,
        parent_mode: &str,
    ) -> Result<RegisteredBatch, String> {
        let started_at = now_ms_i64();
        let dispatch_id = self.next_dispatch_id("mcp-dispatch", started_at);
        let mut map = lock(&self.subagents);
        if let Some(existing_parent) = map.get(&lease.thread_id) {
            ensure_no_active_name_conflicts(existing_parent, &parsed.tasks)?;
        }
        let parent = map.entry(lease.thread_id.clone()).or_default();
        parent.next_seq = parent.next_seq.max(max_disk_seq);
        let needed_slots = if parsed.mode == "chain" {
            1
        } else {
            parsed.tasks.len()
        };
        let concurrency_hint = (parent.active.len() + needed_slots > MAX_CONCURRENT_TASKS)
            .then(|| parent.format_children_summary())
            .flatten();
        let mut agent_tasks = Vec::with_capacity(parsed.tasks.len());
        let mut launch_specs = Vec::with_capacity(parsed.tasks.len());
        for (item, child_cwd) in parsed.tasks.into_iter().zip(resolved_cwds) {
            let agent_id = parent.allocate_id();
            let effective_mode =
                clamp_child_permission_mode(Some(parent_mode), item.mode.as_deref());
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
            parent.child_meta.insert(
                agent_id.clone(),
                ChildMeta {
                    cwd: child_cwd.clone(),
                    permission_mode: effective_mode.clone(),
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
            id: dispatch_id,
            session_id: lease.thread_id.0.clone(),
            mode: parsed.mode.to_owned(),
            background: parsed.all_background,
            started_at,
            tasks: agent_tasks,
        };
        parent.records.push(record.clone());
        Ok(RegisteredBatch {
            mode: parsed.mode,
            all_background: parsed.all_background,
            record,
            launch_specs,
            concurrency_hint,
            slots: parent.slots.clone(),
        })
    }

    async fn resolve_dispatch_disk_inputs(
        &self,
        lease: &ActiveMcpLease,
        tasks: &[ParsedDispatchItem],
    ) -> Result<(Vec<PathBuf>, u64), String> {
        let parent_cwd = lease.cwd.clone();
        let raw_cwds: Vec<Option<String>> = tasks.iter().map(|t| t.cwd.clone()).collect();
        let home = self.home.clone();
        let tid = lease.thread_id.0.clone();
        tokio::task::spawn_blocking(move || {
            let cwds = resolve_batch_cwds(&parent_cwd, &raw_cwds)?;
            let disk_seq = max_disk_agent_seq(&home, &tid);
            Ok::<_, String>((cwds, disk_seq))
        })
        .await
        .map_err(|e| format!("prepare child dispatch failed: {e}"))?
    }

    async fn validate_dispatch_preconditions(
        &self,
        lease: &ActiveMcpLease,
        parsed: &ParsedDispatch,
    ) -> Result<String, String> {
        if parsed.mode == "parallel" && parsed.tasks.len() > MAX_PARALLEL_TASKS {
            return Err(self.parallel_limit_error(&lease.thread_id));
        }
        validate_batch_unique_names(&parsed.tasks)?;
        let server = self
            .server
            .upgrade()
            .ok_or_else(|| "app-server is shutting down".to_owned())?;
        let parent_mode = server
            .live_permission_mode(&lease.thread_id)
            .unwrap_or_else(|| "rules".into());
        validate_batch_runtimes(&server.runtimes, &parsed.tasks).await?;
        Ok(parent_mode)
    }

    async fn tool_subagent(
        self: &Arc<Self>,
        lease: &ActiveMcpLease,
        arguments: &Value,
    ) -> Result<ToolReply, String> {
        let parsed = parse_mcp_dispatch_args(arguments)?;
        let parent_mode = self.validate_dispatch_preconditions(lease, &parsed).await?;
        let (resolved_cwds, max_disk_seq) = self
            .resolve_dispatch_disk_inputs(lease, &parsed.tasks)
            .await?;
        let batch =
            self.register_batch_dispatch(lease, parsed, resolved_cwds, max_disk_seq, &parent_mode)?;
        let dispatch_id = batch.record.id.clone();
        self.emit_subagents_view_and_flush(&lease.thread_id).await;

        let done_waiters = self.spawn_batch_tasks(batch.mode, batch.launch_specs, batch.slots);
        if batch.all_background {
            return Ok(format_background_reply(
                batch.record,
                batch.concurrency_hint,
            ));
        }

        wait_all_done(done_waiters).await;
        let settled = self.settled_dispatch(&lease.thread_id, &dispatch_id, batch.record);
        Ok(format_settled_reply(settled))
    }

    fn settled_dispatch(
        &self,
        thread_id: &ThreadId,
        dispatch_id: &str,
        fallback: AgentDispatch,
    ) -> AgentDispatch {
        lock(&self.subagents)
            .get(thread_id)
            .and_then(|p| p.records.iter().find(|r| r.id == dispatch_id).cloned())
            .unwrap_or(fallback)
    }

    fn parallel_limit_error(&self, thread_id: &ThreadId) -> String {
        let mut msg = format!("At most {MAX_PARALLEL_TASKS} parallel tasks are allowed");
        if let Some(summary) = lock(&self.subagents)
            .get(thread_id)
            .and_then(ParentSubagents::format_children_summary)
        {
            msg.push_str("\n\n");
            msg.push_str(&summary);
        }
        msg
    }

    fn spawn_batch_tasks(
        self: &Arc<Self>,
        mode: &str,
        launch_specs: Vec<ChildLaunchSpec>,
        slots: Arc<Semaphore>,
    ) -> Vec<watch::Receiver<bool>> {
        let done_waiters: Vec<watch::Receiver<bool>> =
            launch_specs.iter().map(|s| s.done_rx.clone()).collect();
        if mode == "chain" {
            let hub = self.clone();
            tokio::spawn(async move {
                hub.run_chain_tasks(launch_specs, slots).await;
            });
        } else {
            for spec in launch_specs {
                let hub = self.clone();
                let slots = slots.clone();
                tokio::spawn(async move {
                    let _ = hub.run_child_task(spec, slots).await;
                });
            }
        }
        done_waiters
    }

    async fn run_chain_tasks(self: Arc<Self>, specs: Vec<ChildLaunchSpec>, slots: Arc<Semaphore>) {
        let mut previous = String::new();
        let mut iter = specs.into_iter();
        while let Some(mut spec) = iter.next() {
            spec.task = spec.task.replace("{previous}", &previous);
            let (state, output) = self.clone().run_child_task(spec, slots.clone()).await;
            if state == AgentState::Completed {
                previous = output;
            } else {
                self.settle_unstarted_chain_tasks(iter).await;
                break;
            }
        }
    }

    async fn settle_unstarted_chain_tasks(
        &self,
        remaining: impl IntoIterator<Item = ChildLaunchSpec>,
    ) {
        let specs: Vec<ChildLaunchSpec> = remaining.into_iter().collect();
        let Some(thread_id) = specs.first().map(|s| s.thread_id.clone()) else {
            return;
        };
        {
            let mut map = lock(&self.subagents);
            if let Some(parent) = map.get_mut(&thread_id) {
                for spec in &specs {
                    parent.active.remove(&spec.agent_id);
                    if let Some(rec) = parent.records.iter_mut().find(|r| r.id == spec.dispatch_id)
                        && let Some(task) = rec.tasks.iter_mut().find(|t| t.id == spec.agent_id)
                        && task.state.active()
                    {
                        task.state = if spec.cancel.is_cancelled() {
                            AgentState::Cancelled
                        } else {
                            AgentState::Skipped
                        };
                    }
                }
            }
        }
        self.emit_subagents_view_and_flush(&thread_id).await;
        for spec in specs {
            let _ = spec.done_tx.send(true);
        }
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

    fn prepare_resume_spec(
        &self,
        thread_id: &ThreadId,
        parent_cwd: &Path,
        parent_mode: &str,
        query: &str,
        message: &str,
        background: bool,
    ) -> Result<SendPreparation, String> {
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
            return Ok(SendPreparation::Steered(prev.id));
        }
        let started_at = now_ms_i64();
        let dispatch_id = self.next_dispatch_id(&format!("mcp-send-{}", prev.id), started_at);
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
        let saved_meta = parent.child_meta.get(&prev.id).cloned();
        let effective_mode = clamp_child_permission_mode(
            Some(parent_mode),
            saved_meta.as_ref().map(|m| m.permission_mode.as_str()),
        );
        let child_cwd = saved_meta
            .map(|m| m.cwd)
            .unwrap_or_else(|| parent_cwd.to_path_buf());
        parent.child_meta.insert(
            prev.id.clone(),
            ChildMeta {
                cwd: child_cwd.clone(),
                permission_mode: effective_mode.clone(),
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
        let spec = ChildLaunchSpec {
            thread_id: thread_id.clone(),
            dispatch_id,
            agent_id: prev.id,
            cwd: child_cwd,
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
        Ok(SendPreparation::Resumed(
            Box::new(spec),
            parent.slots.clone(),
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
        let parent_mode = self
            .server
            .upgrade()
            .and_then(|server| server.live_permission_mode(thread_id))
            .unwrap_or_else(|| "rules".into());
        let (resume_spec, slots) = match self.prepare_resume_spec(
            thread_id,
            parent_cwd,
            &parent_mode,
            query,
            message,
            background,
        )? {
            SendPreparation::Steered(agent_id) => return Ok((agent_id, "queued".into(), None)),
            SendPreparation::Resumed(spec, slots) => (*spec, slots),
        };
        let agent_id = resume_spec.agent_id.clone();
        let dispatch_id = resume_spec.dispatch_id.clone();
        let mut done_rx = resume_spec.done_rx.clone();
        self.emit_subagents_view_and_flush(thread_id).await;
        let hub = self.clone();
        tokio::spawn(async move {
            let _ = hub.run_child_task(resume_spec, slots).await;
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

    async fn run_child_task(
        self: Arc<Self>,
        mut spec: ChildLaunchSpec,
        slots: Arc<Semaphore>,
    ) -> (AgentState, String) {
        let permit = tokio::select! {
            biased;
            () = spec.cancel.cancelled() => {
                self.finish_child_task(&spec.thread_id, &spec.dispatch_id, &spec.agent_id, AgentState::Cancelled, None).await;
                let _ = spec.done_tx.send(true);
                return (AgentState::Cancelled, String::new());
            }
            acquired = slots.acquire_owned() => match acquired {
                Ok(p) => p,
                Err(_) => {
                    self.finish_child_task(&spec.thread_id, &spec.dispatch_id, &spec.agent_id, AgentState::Failed, Some("semaphore closed".into())).await;
                    let _ = spec.done_tx.send(true);
                    return (AgentState::Failed, String::new());
                }
            }
        };
        let started_at = now_ms_i64();
        let prompt = spec.task.clone();
        self.update_child_task(
            &spec.thread_id,
            &spec.dispatch_id,
            &spec.agent_id,
            EmitUrgency::Immediate,
            |t| {
                t.state = AgentState::Running;
                t.started_at = started_at;
                t.task = prompt;
            },
        );
        let outcome = self.execute_child_session(&mut spec).await;
        drop(permit);
        let (final_state, final_output) = match outcome {
            Ok((state, output)) => {
                self.finish_child_task(
                    &spec.thread_id,
                    &spec.dispatch_id,
                    &spec.agent_id,
                    state,
                    None,
                )
                .await;
                (state, output)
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
                )
                .await;
                (state, String::new())
            }
        };
        let _ = spec.done_tx.send(true);
        (final_state, final_output)
    }

    async fn open_child_session(
        &self,
        server: &Arc<Server>,
        spec: &ChildLaunchSpec,
        store_path: PathBuf,
        child_shutdown: &CancellationToken,
    ) -> Result<(tiechui_core::SessionHandle, ThreadId), String> {
        prepare_child_store_async(
            &store_path,
            &spec.cwd,
            spec.runtime.is_none(),
            child_shutdown,
        )
        .await?;
        #[cfg(test)]
        if let Some(opener) = lock(&self.test_child_opener).clone() {
            return opener(spec, store_path, child_shutdown.clone());
        }
        match spec.runtime.as_deref() {
            Some(rt) => {
                self.open_external_child_session(server, rt, spec, store_path, child_shutdown)
                    .await
            }
            None => {
                self.open_native_child_session(server, spec, store_path, child_shutdown)
                    .await
            }
        }
    }

    async fn open_external_child_session(
        &self,
        server: &Arc<Server>,
        rt: &str,
        spec: &ChildLaunchSpec,
        store_path: PathBuf,
        child_shutdown: &CancellationToken,
    ) -> Result<(tiechui_core::SessionHandle, ThreadId), String> {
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
        config.project_trust = crate::trust::resolve_project_trust(
            self.home.clone(),
            spec.cwd.clone(),
            child_shutdown.clone(),
        )
        .await?;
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
        Ok((opened.handle, ThreadId(opened.id)))
    }

    async fn open_native_child_session(
        &self,
        server: &Arc<Server>,
        spec: &ChildLaunchSpec,
        store_path: PathBuf,
        child_shutdown: &CancellationToken,
    ) -> Result<(tiechui_core::SessionHandle, ThreadId), String> {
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
        Ok((prepared.handle, ThreadId(prepared.id)))
    }

    fn handle_child_approval_request(
        &self,
        ctx: &mut ChildSessionLoop,
        spec: &ChildLaunchSpec,
        child_approval_id: ApprovalId,
        turn_id: Option<tiechui_protocol::TurnId>,
        request: ApprovalRequest,
    ) {
        if let Some((old_parent_id, old_task)) = ctx.child_approvals.remove(&child_approval_id) {
            old_task.abort();
            self.retract_pending_approval(&spec.thread_id, &old_parent_id);
        }
        let Some((parent_id, rx)) =
            self.register_pending_approval(&spec.thread_id, &spec.agent_id, request)
        else {
            return;
        };
        let subs = ctx.submissions.clone();
        let ctid = ctx.child_thread_id.clone();
        let cancel = ctx.child_shutdown.clone();
        let child_id = child_approval_id.clone();
        let task = tokio::spawn(async move {
            let decision = tokio::select! {
                biased;
                () = cancel.cancelled() => ApprovalDecision::Cancel,
                ans = rx => ans.unwrap_or(ApprovalDecision::Cancel),
            };
            let _ = subs
                .send(Box::new(Submission {
                    id: SubmissionId(format!("ext-child-appr-{}", child_id.0)),
                    thread_id: ctid,
                    epoch: SessionEpoch(0),
                    op: Op::ApprovalResponse {
                        approval_id: child_id,
                        turn_id,
                        decision,
                    },
                }))
                .await;
        });
        ctx.child_approvals
            .insert(child_approval_id, (parent_id, task));
    }

    fn apply_child_stream_update(&self, spec: &ChildLaunchSpec, update: StreamUpdate) {
        if matches!(update, StreamUpdate::None) {
            return;
        }
        self.update_child_task(
            &spec.thread_id,
            &spec.dispatch_id,
            &spec.agent_id,
            EmitUrgency::Throttled,
            |t| apply_stream_update(t, update),
        );
    }

    async fn execute_child_session(
        &self,
        spec: &mut ChildLaunchSpec,
    ) -> Result<(AgentState, String), String> {
        let Some(server) = self.server.upgrade() else {
            return Err("app-server shutting down".into());
        };
        let store_path = child_session_path(&self.home, &spec.thread_id.0, &spec.agent_id)
            .map_err(|e| e.0)?
            .ok_or_else(|| "invalid child session path".to_owned())?;
        let child_shutdown = CancellationToken::new();
        let (handle, child_thread_id) = self
            .open_child_session(&server, spec, store_path, &child_shutdown)
            .await?;

        let mut events = handle.events;
        let mut ctx = ChildSessionLoop {
            child_thread_id,
            submissions: handle.submissions,
            child_shutdown,
            steer_rx: spec.steer_rx.take(),
            initial_prompt: Some(spec.task.clone()),
            child_approvals: HashMap::new(),
            stream_state: ChildStreamState::default(),
            sub_seq: 1,
        };
        let final_state = self.run_child_event_loop(spec, &mut events, &mut ctx).await;
        self.drain_child_approvals(&spec.thread_id, &mut ctx.child_approvals);
        let _ = tokio::time::timeout(Duration::from_secs(5), handle.task).await;
        Ok((final_state, ctx.stream_state.full_output))
    }

    async fn run_child_event_loop(
        &self,
        spec: &ChildLaunchSpec,
        events: &mut tokio::sync::broadcast::Receiver<tiechui_protocol::Event>,
        ctx: &mut ChildSessionLoop,
    ) -> AgentState {
        loop {
            tokio::select! {
                biased;
                () = spec.cancel.cancelled() => {
                    ctx.child_shutdown.cancel();
                    return AgentState::Cancelled;
                }
                Some(steer_msg) = next_steer_message(&mut ctx.steer_rx), if ctx.initial_prompt.is_none() => {
                    ctx.sub_seq += 1;
                    send_child_input(&ctx.submissions, &ctx.child_thread_id, format!("ext-child-steer-{}", ctx.sub_seq), steer_msg, InputDelivery::Steer).await;
                }
                recv = events.recv() => {
                    let Some(event) = next_broadcast_event(recv) else {
                        return AgentState::Completed;
                    };
                    if let Some(event) = event
                        && let Some(done_state) = self.process_child_event(spec, ctx, event.event).await
                    {
                        ctx.child_shutdown.cancel();
                        return done_state;
                    }
                }
            }
        }
    }

    fn drain_child_approvals(
        &self,
        thread_id: &ThreadId,
        child_approvals: &mut HashMap<ApprovalId, (ApprovalId, JoinHandle<()>)>,
    ) {
        for (_, (parent_id, task)) in child_approvals.drain() {
            task.abort();
            self.retract_pending_approval(thread_id, &parent_id);
        }
    }

    async fn process_child_event(
        &self,
        spec: &ChildLaunchSpec,
        ctx: &mut ChildSessionLoop,
        event: EventKind,
    ) -> Option<AgentState> {
        match event {
            EventKind::ThreadStarted { .. } => {
                if let Some(prompt) = ctx.initial_prompt.take() {
                    send_child_input(
                        &ctx.submissions,
                        &ctx.child_thread_id,
                        "ext-child-init".into(),
                        prompt,
                        InputDelivery::FollowUp,
                    )
                    .await;
                }
            }
            EventKind::ApprovalRequested {
                approval_id,
                turn_id,
                request,
            } => {
                self.handle_child_approval_request(ctx, spec, approval_id, turn_id, request);
            }
            EventKind::ApprovalResolved { approval_id } => {
                if let Some((parent_id, task)) = ctx.child_approvals.remove(&approval_id) {
                    task.abort();
                    self.retract_pending_approval(&spec.thread_id, &parent_id);
                }
            }
            EventKind::TurnCompleted { turn } => {
                return self.handle_child_turn_completed(spec, ctx, turn).await;
            }
            other => self.process_child_stream_or_meta(spec, &mut ctx.stream_state, other),
        }
        None
    }

    fn process_child_stream_or_meta(
        &self,
        spec: &ChildLaunchSpec,
        stream_state: &mut ChildStreamState,
        event: EventKind,
    ) {
        match event {
            EventKind::SessionUpdated { model, .. } => {
                let label = format_model_label(&model);
                if !label.is_empty() {
                    self.update_child_task(
                        &spec.thread_id,
                        &spec.dispatch_id,
                        &spec.agent_id,
                        EmitUrgency::Throttled,
                        |t| t.model = label,
                    );
                }
            }
            EventKind::ItemStarted { item, .. } => {
                self.apply_child_stream_update(spec, stream_state.on_item_started(&item));
            }
            EventKind::ItemDelta { item_id, delta, .. } => {
                self.apply_child_stream_update(
                    spec,
                    stream_state.on_item_delta(&item_id.0, &delta),
                );
            }
            EventKind::ItemCompleted { item, .. } => {
                self.apply_child_stream_update(spec, stream_state.on_item_completed(&item));
            }
            EventKind::TokenUsageUpdated { last, .. } => {
                self.update_child_task(
                    &spec.thread_id,
                    &spec.dispatch_id,
                    &spec.agent_id,
                    EmitUrgency::Throttled,
                    |t| t.usage.accumulate(last),
                );
            }
            EventKind::Error { message } => {
                self.update_child_task(
                    &spec.thread_id,
                    &spec.dispatch_id,
                    &spec.agent_id,
                    EmitUrgency::Immediate,
                    |t| t.diagnostic = Some(message),
                );
            }
            _ => {}
        }
    }

    async fn handle_child_turn_completed(
        &self,
        spec: &ChildLaunchSpec,
        ctx: &mut ChildSessionLoop,
        turn: tiechui_protocol::Turn,
    ) -> Option<AgentState> {
        let next_msg = ctx.steer_rx.as_mut().and_then(|rx| rx.try_recv().ok());
        let urgency = if next_msg.is_some() {
            EmitUrgency::Immediate
        } else {
            EmitUrgency::Throttled
        };
        self.update_child_task(
            &spec.thread_id,
            &spec.dispatch_id,
            &spec.agent_id,
            urgency,
            |t| {
                t.turns = t.turns.saturating_add(1);
                if let Some(err) = &turn.error {
                    t.diagnostic = Some(err.clone());
                }
            },
        );
        if let Some(next_msg) = next_msg {
            ctx.sub_seq += 1;
            send_child_input(
                &ctx.submissions,
                &ctx.child_thread_id,
                format!("ext-child-follow-{}", ctx.sub_seq),
                next_msg,
                InputDelivery::FollowUp,
            )
            .await;
            return None;
        }
        Some(turn_status_to_agent_state(turn.status))
    }

    fn update_child_task(
        &self,
        thread_id: &ThreadId,
        dispatch_id: &str,
        agent_id: &str,
        urgency: EmitUrgency,
        f: impl FnOnce(&mut AgentTask),
    ) {
        let plan = {
            let mut map = lock(&self.subagents);
            let Some(parent) = map.get_mut(thread_id) else {
                return;
            };
            let Some(rec) = parent.records.iter_mut().find(|r| r.id == dispatch_id) else {
                return;
            };
            let Some(task) = rec.tasks.iter_mut().find(|t| t.id == agent_id) else {
                return;
            };
            f(task);
            self.plan_view_publish(thread_id, parent, urgency)
        };
        let _ = self.execute_view_publish(thread_id, plan);
    }

    async fn finish_child_task(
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
        self.emit_subagents_view_and_flush(thread_id).await;
    }
}

struct ChildSessionLoop {
    child_thread_id: ThreadId,
    submissions: mpsc::Sender<Box<Submission>>,
    child_shutdown: CancellationToken,
    steer_rx: Option<mpsc::UnboundedReceiver<String>>,
    initial_prompt: Option<String>,
    child_approvals: HashMap<ApprovalId, (ApprovalId, JoinHandle<()>)>,
    stream_state: ChildStreamState,
    sub_seq: u64,
}

async fn prepare_child_store_async(
    store_path: &Path,
    cwd: &Path,
    ensure_native_store: bool,
    child_shutdown: &CancellationToken,
) -> Result<(), String> {
    let dir_to_create = store_path.parent().map(Path::to_path_buf);
    let store_path_bg = store_path.to_path_buf();
    let cwd_bg = cwd.to_path_buf();
    let shutdown_bg = child_shutdown.clone();
    tokio::task::spawn_blocking(move || -> Result<(), String> {
        if let Some(parent_dir) = dir_to_create {
            tiechui_config::private::create_dir_all(&parent_dir).map_err(|e| e.to_string())?;
        }
        if ensure_native_store {
            let _ = tiechui_session::SessionStore::open_or_create(
                &store_path_bg,
                &cwd_bg,
                &shutdown_bg,
            )
            .map_err(|e| e.to_string())?;
        }
        Ok(())
    })
    .await
    .map_err(|e| format!("prepare child session store failed: {e}"))?
}

fn next_broadcast_event(
    recv: Result<tiechui_protocol::Event, tokio::sync::broadcast::error::RecvError>,
) -> Option<Option<tiechui_protocol::Event>> {
    match recv {
        Ok(ev) => Some(Some(ev)),
        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => Some(None),
        Err(tokio::sync::broadcast::error::RecvError::Closed) => None,
    }
}

struct RegisteredBatch {
    mode: &'static str,
    all_background: bool,
    record: AgentDispatch,
    launch_specs: Vec<ChildLaunchSpec>,
    concurrency_hint: Option<String>,
    slots: Arc<Semaphore>,
}

enum SendPreparation {
    Steered(String),
    Resumed(Box<ChildLaunchSpec>, Arc<Semaphore>),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ChildItemKind {
    Assistant,
    Thinking,
}

#[derive(Default)]
struct ChildStreamState {
    item_kinds: HashMap<String, ChildItemKind>,
    assistant_pending_replace: bool,
    thinking_pending_replace: bool,
    full_output: String,
}

enum StreamUpdate {
    None,
    ReplaceOutput(String),
    AppendOutput(String),
    ReplaceThinking(String),
    AppendThinking(String),
}

impl ChildStreamState {
    fn on_item_started(&mut self, item: &Item) -> StreamUpdate {
        match item {
            Item::Known(KnownItem::AssistantMessage { id, text }) => {
                self.item_kinds
                    .insert(id.0.clone(), ChildItemKind::Assistant);
                if text.is_empty() {
                    self.assistant_pending_replace = true;
                    StreamUpdate::None
                } else {
                    self.assistant_pending_replace = false;
                    self.full_output = text.clone();
                    StreamUpdate::ReplaceOutput(truncate_preview(text))
                }
            }
            Item::Known(KnownItem::Thinking { id, text }) => {
                self.item_kinds
                    .insert(id.0.clone(), ChildItemKind::Thinking);
                if text.is_empty() {
                    self.thinking_pending_replace = true;
                    StreamUpdate::None
                } else {
                    self.thinking_pending_replace = false;
                    StreamUpdate::ReplaceThinking(truncate_preview(text))
                }
            }
            _ => StreamUpdate::None,
        }
    }

    fn on_item_delta(&mut self, item_id: &str, delta: &str) -> StreamUpdate {
        if delta.is_empty() {
            return StreamUpdate::None;
        }
        match self.item_kinds.get(item_id).copied() {
            Some(ChildItemKind::Assistant) => {
                if self.assistant_pending_replace {
                    self.assistant_pending_replace = false;
                    self.full_output = delta.to_owned();
                    StreamUpdate::ReplaceOutput(truncate_preview(delta))
                } else {
                    self.full_output.push_str(delta);
                    StreamUpdate::AppendOutput(delta.to_owned())
                }
            }
            Some(ChildItemKind::Thinking) => {
                if self.thinking_pending_replace {
                    self.thinking_pending_replace = false;
                    StreamUpdate::ReplaceThinking(truncate_preview(delta))
                } else {
                    StreamUpdate::AppendThinking(delta.to_owned())
                }
            }
            None => StreamUpdate::None,
        }
    }

    fn on_item_completed(&mut self, item: &Item) -> StreamUpdate {
        match item {
            Item::Known(KnownItem::AssistantMessage { id, text }) => {
                self.item_kinds
                    .insert(id.0.clone(), ChildItemKind::Assistant);
                self.assistant_pending_replace = false;
                self.full_output = text.clone();
                StreamUpdate::ReplaceOutput(truncate_preview(text))
            }
            Item::Known(KnownItem::Thinking { id, text }) => {
                self.item_kinds
                    .insert(id.0.clone(), ChildItemKind::Thinking);
                self.thinking_pending_replace = false;
                StreamUpdate::ReplaceThinking(truncate_preview(text))
            }
            _ => StreamUpdate::None,
        }
    }
}

fn apply_stream_update(task: &mut AgentTask, update: StreamUpdate) {
    match update {
        StreamUpdate::None => {}
        StreamUpdate::ReplaceOutput(text) => task.output = text,
        StreamUpdate::AppendOutput(delta) => append_preview(&mut task.output, &delta),
        StreamUpdate::ReplaceThinking(text) => task.thinking = text,
        StreamUpdate::AppendThinking(delta) => append_preview(&mut task.thinking, &delta),
    }
}

async fn next_steer_message(
    steer_rx: &mut Option<mpsc::UnboundedReceiver<String>>,
) -> Option<String> {
    match steer_rx.as_mut() {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

async fn send_child_input(
    submissions: &mpsc::Sender<Box<Submission>>,
    child_thread_id: &ThreadId,
    submission_id: String,
    text: String,
    delivery: InputDelivery,
) {
    let _ = submissions
        .send(Box::new(Submission {
            id: SubmissionId(submission_id),
            thread_id: child_thread_id.clone(),
            epoch: SessionEpoch(0),
            op: Op::UserInput {
                content: vec![InputContent::Text { text }],
                delivery,
                client_id: None,
            },
        }))
        .await;
}

pub(super) fn format_model_label(model: &tiechui_protocol::ModelInfo) -> String {
    if model.provider.is_empty() {
        model.id.clone()
    } else {
        format!("{}/{}", model.provider, model.id)
    }
}

fn turn_status_to_agent_state(status: tiechui_protocol::TurnStatus) -> AgentState {
    match status {
        tiechui_protocol::TurnStatus::Completed | tiechui_protocol::TurnStatus::InProgress => {
            AgentState::Completed
        }
        tiechui_protocol::TurnStatus::Interrupted => AgentState::Cancelled,
        tiechui_protocol::TurnStatus::Failed => AgentState::Failed,
    }
}

fn ensure_no_active_name_conflicts(
    parent: &ParentSubagents,
    tasks: &[ParsedDispatchItem],
) -> Result<(), String> {
    for item in tasks {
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
    Ok(())
}

fn validate_batch_unique_names(tasks: &[ParsedDispatchItem]) -> Result<(), String> {
    let mut seen = HashSet::new();
    for item in tasks {
        if let Some(name) = item.name.as_deref()
            && !seen.insert(name)
        {
            return Err(format!("Duplicate subagent name '{name}' in batch"));
        }
    }
    Ok(())
}

async fn validate_batch_runtimes(
    runtimes: &tiechui_runtime::Registry,
    tasks: &[ParsedDispatchItem],
) -> Result<(), String> {
    let mut probed = HashSet::new();
    for item in tasks {
        let Some(rt) = item.runtime.as_deref().filter(|rt| *rt != DEFAULT_RUNTIME) else {
            continue;
        };
        if !probed.insert(rt) {
            continue;
        }
        let driver = runtimes
            .driver(rt)
            .ok_or_else(|| format!("Unknown runtime '{rt}'"))?;
        let probe = driver.probe(runtimes.launch()).await;
        if !probe.available {
            let reason = probe.reason.unwrap_or_else(|| "probe failed".into());
            return Err(format!("Runtime '{rt}' is unavailable: {reason}"));
        }
    }
    Ok(())
}

async fn wait_all_done(done_waiters: Vec<watch::Receiver<bool>>) {
    for mut rx in done_waiters {
        while !*rx.borrow_and_update() {
            if rx.changed().await.is_err() {
                break;
            }
        }
    }
}

fn format_background_reply(record: AgentDispatch, concurrency_hint: Option<String>) -> ToolReply {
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
    ToolReply::ok(
        text,
        Some(json!({
            "status": "async_launched",
            "dispatch_id": record.id,
            "agents": record.tasks,
        })),
    )
}

fn format_settled_reply(settled: AgentDispatch) -> ToolReply {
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
    ToolReply {
        text,
        structured: Some(json!({
            "dispatch_id": settled.id,
            "agents": settled.tasks,
        })),
        is_error,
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

fn parse_mcp_task_item(
    raw: RawMcpTask,
    top_bg: Option<bool>,
) -> Result<ParsedDispatchItem, String> {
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
    Ok(ParsedDispatchItem {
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
    })
}

fn extract_raw_dispatch_list(args: &Value) -> Result<(&'static str, Vec<RawMcpTask>), String> {
    let mode_count = usize::from(args.get("task").is_some())
        + usize::from(args.get("tasks").is_some())
        + usize::from(args.get("chain").is_some());
    if mode_count > 1 {
        return Err("Use exactly one of `task`, `tasks`, or `chain`".into());
    }
    if let Some(arr) = args.get("tasks") {
        let parsed: Vec<RawMcpTask> =
            serde_json::from_value(arr.clone()).map_err(|e| e.to_string())?;
        return Ok(("parallel", parsed));
    }
    if let Some(arr) = args.get("chain") {
        let parsed: Vec<RawMcpTask> =
            serde_json::from_value(arr.clone()).map_err(|e| e.to_string())?;
        return Ok(("chain", parsed));
    }
    let parsed: RawMcpTask = serde_json::from_value(args.clone()).map_err(|e| e.to_string())?;
    Ok(("single", vec![parsed]))
}

fn parse_mcp_dispatch_args(args: &Value) -> Result<ParsedDispatch, String> {
    let top_bg = args["background"].as_bool();
    let (mode, raw_list) = extract_raw_dispatch_list(args)?;
    if raw_list.is_empty() {
        return Err("Tasks must not be empty".into());
    }
    let mut tasks = Vec::with_capacity(raw_list.len());
    for raw in raw_list {
        tasks.push(parse_mcp_task_item(raw, top_bg)?);
    }
    let all_background = tasks.iter().all(|t| t.background);
    Ok(ParsedDispatch {
        mode,
        all_background,
        tasks,
    })
}

fn resolve_batch_cwds(
    parent_cwd: &Path,
    child_cwds: &[Option<String>],
) -> Result<Vec<PathBuf>, String> {
    let boundary = fs::canonicalize(parent_cwd).map_err(|e| e.to_string())?;
    let mut resolved = Vec::with_capacity(child_cwds.len());
    for child in child_cwds {
        let candidate = parent_cwd.join(child.as_deref().unwrap_or("."));
        let canonical = fs::canonicalize(&candidate).map_err(|e| e.to_string())?;
        if !canonical.starts_with(&boundary) || !canonical.is_dir() {
            return Err("Child cwd must remain inside the parent workspace".into());
        }
        resolved.push(canonical);
    }
    Ok(resolved)
}

fn parse_agent_seq(id: &str) -> Option<u64> {
    id.strip_prefix("ag").and_then(|s| s.parse::<u64>().ok())
}

fn max_disk_agent_seq(home: &Path, thread_id: &str) -> u64 {
    let Some(sample) = child_session_path(home, thread_id, "ag1").ok().flatten() else {
        return 0;
    };
    let Some(dir) = sample.parent() else {
        return 0;
    };
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    let mut max_seq = 0u64;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(stem) = name.to_str().and_then(|s| s.strip_suffix(".jsonl")) else {
            continue;
        };
        if let Some(num) = parse_agent_seq(stem) {
            max_seq = max_seq.max(num);
        }
    }
    max_seq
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

fn append_preview(buf: &mut String, delta: &str) {
    let remaining = PREVIEW_BYTES.saturating_sub(buf.len());
    if remaining == 0 || delta.is_empty() {
        return;
    }
    if delta.len() <= remaining {
        buf.push_str(delta);
        return;
    }
    let mut end = remaining;
    while end > 0 && !delta.is_char_boundary(end) {
        end -= 1;
    }
    buf.push_str(&delta[..end]);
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

fn parse_json_arg<T: serde::de::DeserializeOwned>(arguments: &Value) -> Result<T, String> {
    serde_json::from_value(arguments.clone()).map_err(|e| e.to_string())
}

fn parse_bot_session_action(
    name: &str,
    arguments: &Value,
) -> Result<Option<BotSessionAction>, String> {
    Ok(Some(match name {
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
        _ => return Ok(None),
    }))
}

fn parse_bot_worktree_action(
    name: &str,
    arguments: &Value,
) -> Result<Option<BotSessionAction>, String> {
    Ok(Some(match name {
        "bot_worktree_list" => BotSessionAction::WorktreeList(parse_json_arg(arguments)?),
        "bot_worktree_start" => BotSessionAction::WorktreeStart(parse_json_arg(arguments)?),
        "bot_worktree_send" => BotSessionAction::WorktreeSend(parse_json_arg(arguments)?),
        "bot_worktree_stop" => BotSessionAction::WorktreeStop(parse_json_arg(arguments)?),
        _ => return Ok(None),
    }))
}

fn parse_bot_tool_action(name: &str, arguments: &Value) -> Result<BotSessionAction, String> {
    if let Some(action) = parse_bot_session_action(name, arguments)? {
        return Ok(action);
    }
    if let Some(action) = parse_bot_worktree_action(name, arguments)? {
        return Ok(action);
    }
    Err(format!("Unknown bot tool '{name}'"))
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
    state: &PersistedExternalRecords,
) -> Result<(), String> {
    let Some(target) = external_records_path(home, thread_id) else {
        return Err("invalid thread_id".into());
    };
    if let Some(parent) = target.parent() {
        tiechui_config::private::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let bytes = serde_json::to_vec(state).map_err(|e| e.to_string())?;
    tiechui_config::private::write_atomic(&target, &bytes).map_err(|e| e.to_string())
}

fn load_external_records(home: &Path, thread_id: &str) -> PersistedExternalRecords {
    let Some(path) = external_records_path(home, thread_id) else {
        return PersistedExternalRecords::default();
    };
    let Ok(bytes) = fs::read(path) else {
        return PersistedExternalRecords::default();
    };
    match serde_json::from_slice::<StoredExternalState>(&bytes) {
        Ok(StoredExternalState::Structured(state)) => state,
        Ok(StoredExternalState::Legacy(records)) => PersistedExternalRecords {
            records,
            child_meta: HashMap::new(),
        },
        Err(_) => PersistedExternalRecords::default(),
    }
}

fn core_tool_defs() -> Vec<Value> {
    let plan = crate::plan::plan_tool_spec();
    let runtime_options = RuntimeOptions::tool_schema();
    let task_item = json!({
        "type": "object",
        "required": ["task"],
        "properties": {
            "task": { "type": "string" },
            "name": { "type": "string" },
            "runtime": { "type": "string" },
            "model": { "type": "string" },
            "runtime_options": runtime_options,
            "cwd": { "type": "string" },
            "background": { "type": "boolean" },
            "mode": { "type": "string" }
        }
    });
    vec![
        json!({
            "name": "subagent",
            "description": "Delegate isolated tasks to a child agent (`chui`, `codex`, `claude`, or `agy`). Supports `task`, parallel `tasks`, or sequential `chain` (with `{previous}` substitution). Runs in background by default; pass `background: false` to wait.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "task": { "type": "string" },
                    "tasks": { "type": "array", "items": task_item },
                    "chain": { "type": "array", "items": task_item },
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
            "description": "List tasks in the current workspace or bot scope.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "scope": { "type": "string", "enum": ["project", "bot"] },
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
                    "scope": { "type": "string", "enum": ["project", "bot"] },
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
                    "scope": { "type": "string", "enum": ["project", "bot"] },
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
                    "scope": { "type": "string", "enum": ["project", "bot"] },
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
    vec![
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
    ]
}

fn list_tools_for_lease(lease: &ActiveMcpLease) -> Vec<Value> {
    let mut tools = core_tool_defs();
    tools.extend(crate::session_tools::mcp_tool_defs(
        lease.session_caller.access(),
    ));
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
        if !lease.is_bot && name.starts_with("bot_worktree_") {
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
    use tiechui_protocol::PERMISSION_MODE_EVENT;

    use super::*;
    use crate::app_server::Server;

    pub(in crate::app_server) async fn mcp_dispatch(
        hub: &Arc<BuiltinMcpHub>,
        token: Option<&str>,
        body: Value,
    ) -> (StatusCode, Value) {
        let mut headers = HeaderMap::new();
        if let Some(tok) = token {
            headers.insert(
                header::AUTHORIZATION,
                HeaderValue::from_str(&format!("Bearer {tok}")).unwrap(),
            );
        }
        let resp = handle_mcp_post(
            State(Arc::clone(hub)),
            headers,
            axum::body::Bytes::from(body.to_string()),
        )
        .await;
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let json = serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| json!({ "raw": String::from_utf8_lossy(&bytes) }));
        (status, json)
    }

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
            .issue_lease("thr-mcp-1", &cwd, "codex", false, None, mpsc::channel(1).0)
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
        assert!(!names_before.iter().any(|name| name.starts_with("room_")));

        let (_, room_search) = mcp_post(
            &cfg.url,
            Some(&cfg.bearer_token),
            json!({
                "jsonrpc": "2.0",
                "id": 25,
                "method": "tools/call",
                "params": { "name": "tool_search", "arguments": { "query": "room" } }
            }),
        )
        .await;
        assert_eq!(
            room_search["result"]["structuredContent"]["unlocked"],
            json!([])
        );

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
            .issue_lease("thr-mcp-2", &cwd, "codex", false, None, mpsc::channel(1).0)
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
            .issue_lease(
                "thr-mcp-tasks",
                &cwd,
                "codex",
                false,
                None,
                mpsc::channel(1).0,
            )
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
            .issue_lease(&tid.0, &cwd, "codex", false, None, mpsc::channel(1).0)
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

    struct CountingDriver {
        id: &'static str,
        probes: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl tiechui_runtime::Driver for CountingDriver {
        fn id(&self) -> &'static str {
            self.id
        }

        fn label(&self) -> &'static str {
            self.id
        }

        fn capabilities(&self) -> tiechui_protocol::RuntimeCapabilities {
            tiechui_protocol::RuntimeCapabilities::minimal()
        }

        fn gated_ops(&self) -> &'static [&'static str] {
            &[]
        }

        fn probe<'life0, 'life1, 'async_trait>(
            &'life0 self,
            _launch: &'life1 tiechui_runtime::Launch,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = tiechui_runtime::Probe> + Send + 'async_trait>,
        >
        where
            'life0: 'async_trait,
            'life1: 'async_trait,
            Self: 'async_trait,
        {
            self.probes.fetch_add(1, Ordering::SeqCst);
            Box::pin(async {
                tiechui_runtime::Probe {
                    available: true,
                    version: Some("1.0.0-test".into()),
                    path: None,
                    reason: None,
                }
            })
        }

        fn list_models<'life0, 'life1, 'async_trait>(
            &'life0 self,
            _launch: &'life1 tiechui_runtime::Launch,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = Result<tiechui_runtime::ModelCatalogue, String>>
                    + Send
                    + 'async_trait,
            >,
        >
        where
            'life0: 'async_trait,
            'life1: 'async_trait,
            Self: 'async_trait,
        {
            Box::pin(async { Ok(tiechui_runtime::ModelCatalogue::default()) })
        }

        fn backend(
            &self,
            _launch: &tiechui_runtime::Launch,
        ) -> Result<Box<dyn tiechui_runtime::Backend>, String> {
            Err("handled by test_child_opener".into())
        }
    }

    struct MockMcpHarness {
        _dir: tempfile::TempDir,
        home: PathBuf,
        cwd: PathBuf,
        tid: ThreadId,
        probes: Arc<std::sync::atomic::AtomicUsize>,
        server: Arc<Server>,
        live: Arc<super::super::Live>,
        cfg: BuiltinMcpConfig,
        _lease: Arc<BuiltinMcpLease>,
    }

    impl MockMcpHarness {
        fn new(thread_id: &str, mode: &str) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let home = dir.path().join("home");
            let cwd = dir.path().join("project");
            fs::create_dir_all(&cwd).unwrap();
            let probes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let server = server_with_mock_driver(home.clone(), probes.clone());
            let live = register_live_parent(&server, thread_id, &cwd, mode);
            let (cfg, lease) = server
                .builtin_mcp
                .issue_lease(thread_id, &cwd, "codex", false, None, mpsc::channel(1).0)
                .expect("lease");
            Self {
                _dir: dir,
                home,
                cwd,
                tid: ThreadId(thread_id.to_owned()),
                probes,
                server,
                live,
                cfg,
                _lease: lease,
            }
        }

        fn set_opener(&self, opener: TestChildOpener) {
            *lock(&self.server.builtin_mcp.test_child_opener) = Some(opener);
        }

        fn install_instant_completer(&self) {
            self.set_opener(instant_completer());
        }

        async fn call(&self, name: &str, arguments: Value) -> Value {
            call_mcp_tool(&self.cfg, name, arguments).await
        }
    }

    fn server_with_mock_driver(
        home: PathBuf,
        probes: Arc<std::sync::atomic::AtomicUsize>,
    ) -> Arc<Server> {
        let driver = Arc::new(CountingDriver {
            id: "mock-ext",
            probes,
        });
        let registry =
            tiechui_runtime::Registry::new(vec![driver], tiechui_runtime::Launch::default())
                .expect("registry");
        Server::with_runtimes(home, Arc::new(registry))
    }

    fn instant_completer() -> TestChildOpener {
        Arc::new(|spec, _path, _cancel| {
            Ok(spawn_scripted_child(
                &spec.agent_id,
                |ctid, ev_tx, mut sub_rx| async move {
                    let _ = recv_prompt(&mut sub_rx).await;
                    send_turn_done(&ev_tx, &ctid, tiechui_protocol::TurnStatus::Completed, None);
                },
            ))
        })
    }

    fn send_turn_done(
        ev_tx: &tokio::sync::broadcast::Sender<tiechui_protocol::Event>,
        ctid: &ThreadId,
        status: tiechui_protocol::TurnStatus,
        error: Option<String>,
    ) {
        let _ = ev_tx.send(child_event(
            ctid,
            EventKind::TurnCompleted {
                turn: tiechui_protocol::Turn {
                    id: tiechui_protocol::TurnId("t1".into()),
                    status,
                    items: Vec::new(),
                    started_at: 0,
                    ended_at: None,
                    error,
                    model: None,
                },
            },
        ));
    }

    fn send_assistant_stream(
        ev_tx: &tokio::sync::broadcast::Sender<tiechui_protocol::Event>,
        ctid: &ThreadId,
        chunks: &[&str],
    ) {
        let turn_id = tiechui_protocol::TurnId("t1".into());
        let msg_id = tiechui_protocol::ItemId("m1".into());
        let _ = ev_tx.send(child_event(
            ctid,
            EventKind::ItemStarted {
                turn_id: turn_id.clone(),
                item: Item::Known(KnownItem::AssistantMessage {
                    id: msg_id.clone(),
                    text: String::new(),
                }),
            },
        ));
        for chunk in chunks {
            let _ = ev_tx.send(child_event(
                ctid,
                EventKind::ItemDelta {
                    turn_id: turn_id.clone(),
                    item_id: msg_id.clone(),
                    delta: (*chunk).to_owned(),
                },
            ));
        }
    }

    async fn wait_projection_until(
        live: &Arc<super::super::Live>,
        mut pred: impl FnMut(&super::super::Projection) -> bool,
        label: &str,
    ) {
        tokio::time::timeout(Duration::from_secs(3), async {
            while !pred(&lock(&live.projection)) {
                live.applied.notified().await;
            }
        })
        .await
        .expect(label);
    }

    fn register_live_parent(
        server: &Arc<Server>,
        thread_id: &str,
        cwd: &Path,
        permission_mode: &str,
    ) -> Arc<super::super::Live> {
        let tid = ThreadId(thread_id.to_owned());
        let mut proj = super::super::Projection::with_resume_identity("boot".into(), 1);
        proj.apply_with_replay(
            &child_event(
                &tid,
                EventKind::ThreadStarted {
                    thread: tiechui_protocol::Thread {
                        id: tid.clone(),
                        epoch: SessionEpoch(0),
                        turns: Vec::new(),
                    },
                    replay: false,
                },
            ),
            Instant::now(),
        );
        proj.apply_with_replay(
            &child_event(
                &tid,
                EventKind::Extension {
                    name: PERMISSION_MODE_EVENT.into(),
                    data: json!(permission_mode),
                },
            ),
            Instant::now(),
        );
        let projection = Arc::new(Mutex::new(proj));
        let (sub_tx, _sub_rx) = mpsc::channel(8);
        let (_started_tx, started_rx) = watch::channel(Some(SessionEpoch(0)));
        let live = super::super::Live::native_for_test(
            cwd.join(format!("{thread_id}.jsonl")),
            cwd.to_path_buf(),
            sub_tx,
            projection,
            started_rx,
        );
        lock(&server.sessions).insert(tid, live.clone());
        live
    }

    fn spawn_scripted_child<F, Fut>(
        child_id: &str,
        script: F,
    ) -> (tiechui_core::SessionHandle, ThreadId)
    where
        F: FnOnce(
                ThreadId,
                tokio::sync::broadcast::Sender<tiechui_protocol::Event>,
                mpsc::Receiver<Box<Submission>>,
            ) -> Fut
            + Send
            + 'static,
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        let ctid = ThreadId(child_id.to_owned());
        let (sub_tx, sub_rx) = mpsc::channel(16);
        let (ev_tx, ev_rx) = tokio::sync::broadcast::channel(512);
        let task_ctid = ctid.clone();
        let task_ev_tx = ev_tx.clone();
        let task = tokio::spawn(async move {
            let _ = task_ev_tx.send(child_event(
                &task_ctid,
                EventKind::ThreadStarted {
                    thread: tiechui_protocol::Thread {
                        id: task_ctid.clone(),
                        epoch: SessionEpoch(0),
                        turns: Vec::new(),
                    },
                    replay: false,
                },
            ));
            script(task_ctid, task_ev_tx, sub_rx).await;
            Ok(())
        });
        (
            tiechui_core::SessionHandle {
                submissions: sub_tx,
                events: ev_rx,
                state: tiechui_core::SessionState::empty(),
                inbox: tiechui_core::SessionInbox::empty(),
                task,
            },
            ctid,
        )
    }

    fn child_event(thread_id: &ThreadId, event: EventKind) -> tiechui_protocol::Event {
        tiechui_protocol::Event {
            submission_id: None,
            thread_id: thread_id.clone(),
            epoch: SessionEpoch(0),
            event,
        }
    }

    async fn recv_prompt(sub_rx: &mut mpsc::Receiver<Box<Submission>>) -> String {
        while let Some(sub) = sub_rx.recv().await {
            if let Op::UserInput { content, .. } = sub.op {
                return content
                    .into_iter()
                    .filter_map(|c| match c {
                        InputContent::Text { text } => Some(text),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
            }
        }
        String::new()
    }

    async fn call_mcp_tool(cfg: &BuiltinMcpConfig, name: &str, arguments: Value) -> Value {
        let req = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": name, "arguments": arguments }
        });
        let (status, reply) = mcp_post(&cfg.url, Some(&cfg.bearer_token), req).await;
        assert_eq!(status, StatusCode::OK);
        reply["result"].clone()
    }

    #[tokio::test]
    async fn send_subagent_restores_persisted_permission_mode_and_cwd_across_restart() {
        let h = MockMcpHarness::new("thr-perm", "yolo");
        let child_sub = h.cwd.join("restricted");
        fs::create_dir_all(&child_sub).unwrap();
        let canonical_sub = fs::canonicalize(&child_sub).unwrap();

        let observed: Arc<Mutex<Vec<(PathBuf, String, bool)>>> = Arc::default();
        let make_opener = |obs: Arc<Mutex<Vec<(PathBuf, String, bool)>>>| -> TestChildOpener {
            Arc::new(move |spec, _path, _cancel| {
                lock(&obs).push((spec.cwd.clone(), spec.effective_mode.clone(), spec.resumed));
                Ok(spawn_scripted_child(
                    &spec.agent_id,
                    |ctid, ev_tx, mut sub_rx| async move {
                        let prompt = recv_prompt(&mut sub_rx).await;
                        let _ = ev_tx.send(child_event(
                            &ctid,
                            EventKind::ItemCompleted {
                                turn_id: tiechui_protocol::TurnId("t1".into()),
                                item: Item::Known(KnownItem::AssistantMessage {
                                    id: tiechui_protocol::ItemId("m1".into()),
                                    text: format!("ack:{prompt}"),
                                }),
                            },
                        ));
                        send_turn_done(
                            &ev_tx,
                            &ctid,
                            tiechui_protocol::TurnStatus::Completed,
                            None,
                        );
                    },
                ))
            })
        };

        h.set_opener(make_opener(observed.clone()));
        let dispatched = h
            .call(
                "subagent",
                json!({
                    "name": "sandboxed",
                    "runtime": "mock-ext",
                    "mode": "rules",
                    "cwd": "restricted",
                    "task": "first",
                    "background": false
                }),
            )
            .await;
        assert_eq!(dispatched["isError"], false, "{dispatched}");

        let sent = h
            .call(
                "subagent_send",
                json!({ "to": "sandboxed", "message": "second", "background": false }),
            )
            .await;
        assert_eq!(sent["isError"], false, "{sent}");
        h.server.shutdown_all().await;

        let server2 = server_with_mock_driver(h.home.clone(), h.probes.clone());
        *lock(&server2.builtin_mcp.test_child_opener) = Some(make_opener(observed.clone()));
        register_live_parent(&server2, &h.tid.0, &h.cwd, "yolo");
        let (cfg2, _lease2) = server2
            .builtin_mcp
            .issue_lease(&h.tid.0, &h.cwd, "codex", false, None, mpsc::channel(1).0)
            .expect("lease2");
        server2.builtin_mcp.hydrate_session(&h.tid).await;

        let resumed_after_restart = call_mcp_tool(
            &cfg2,
            "subagent_send",
            json!({ "to": "sandboxed", "message": "third", "background": false }),
        )
        .await;
        assert_eq!(
            resumed_after_restart["isError"], false,
            "{resumed_after_restart}"
        );

        let auto_child = call_mcp_tool(
            &cfg2,
            "subagent",
            json!({
                "name": "auto-worker",
                "runtime": "mock-ext",
                "mode": "auto",
                "cwd": "restricted",
                "task": "first-auto",
                "background": false
            }),
        )
        .await;
        assert_eq!(auto_child["isError"], false, "{auto_child}");
        server2.emit_synthetic_event(
            &h.tid,
            EventKind::Extension {
                name: PERMISSION_MODE_EVENT.into(),
                data: json!("rules"),
            },
        );
        let clamped = call_mcp_tool(
            &cfg2,
            "subagent_send",
            json!({ "to": "auto-worker", "message": "after-downgrade", "background": false }),
        )
        .await;
        assert_eq!(clamped["isError"], false, "{clamped}");

        assert_eq!(
            *lock(&observed),
            vec![
                (canonical_sub.clone(), "rules".into(), false),
                (canonical_sub.clone(), "rules".into(), true),
                (canonical_sub.clone(), "rules".into(), true),
                (canonical_sub.clone(), "auto".into(), false),
                (canonical_sub, "rules".into(), true),
            ]
        );
        server2.shutdown_all().await;
    }

    #[tokio::test]
    async fn hydrate_session_converges_dangling_records_and_unblocks_switches_and_redispatch() {
        let h = MockMcpHarness::new("thr-hydrate", "rules");
        h.install_instant_completer();

        let make_task = |id: &str, name: &str, state: AgentState| AgentTask {
            id: id.into(),
            name: Some(name.into()),
            runtime: Some("mock-ext".into()),
            background: true,
            fork: false,
            started_at: 1,
            agent: "default".into(),
            task: name.into(),
            state,
            output: String::new(),
            thinking: String::new(),
            diagnostic: None,
            output_path: None,
            thinking_path: None,
            usage: TokenUsage::default(),
            turns: 0,
            model: String::new(),
        };
        let persisted = PersistedExternalRecords {
            records: vec![AgentDispatch {
                id: "mcp-dispatch-1-1".into(),
                session_id: h.tid.0.clone(),
                mode: "parallel".into(),
                background: true,
                started_at: 1,
                tasks: vec![
                    make_task("ag1", "worker-run", AgentState::Running),
                    make_task("ag2", "worker-wait", AgentState::Waiting),
                    make_task("ag3", "worker-done", AgentState::Completed),
                ],
            }],
            child_meta: HashMap::new(),
        };
        save_external_records(&h.home, &h.tid.0, &persisted).unwrap();

        h.server.builtin_mcp.hydrate_session(&h.tid).await;

        assert!(!lock(&h.live.projection).has_active_subagent());
        assert!(
            super::super::check_switch_safety(&h.live, super::super::SwitchTarget::Runtime).is_ok()
        );
        #[cfg(feature = "workspace")]
        assert!(
            super::super::check_switch_safety(&h.live, super::super::SwitchTarget::Branch).is_ok()
        );

        let reloaded = load_external_records(&h.home, &h.tid.0);
        let states: Vec<AgentState> = reloaded.records[0].tasks.iter().map(|t| t.state).collect();
        assert_eq!(
            states,
            vec![
                AgentState::Cancelled,
                AgentState::Cancelled,
                AgentState::Completed
            ]
        );
        assert!(reloaded.records[0].tasks[0].diagnostic.is_some());

        let redispatch = h
            .call(
                "subagent",
                json!({
                    "name": "worker-run",
                    "runtime": "mock-ext",
                    "task": "fresh run",
                    "background": false
                }),
            )
            .await;
        assert_eq!(redispatch["isError"], false, "{redispatch}");

        let legacy_tid = ThreadId("thr-legacy-hydrate".into());
        let legacy_path = external_records_path(&h.home, &legacy_tid.0).unwrap();
        fs::write(
            &legacy_path,
            serde_json::to_vec(&persisted.records).unwrap(),
        )
        .unwrap();
        let legacy_live = register_live_parent(&h.server, &legacy_tid.0, &h.cwd, "rules");
        h.server.builtin_mcp.hydrate_session(&legacy_tid).await;
        assert!(!lock(&legacy_live.projection).has_active_subagent());
        let legacy_reloaded = load_external_records(&h.home, &legacy_tid.0);
        assert_eq!(
            legacy_reloaded.records[0].tasks[0].state,
            AgentState::Cancelled
        );

        h.server.shutdown_all().await;
    }

    #[tokio::test]
    async fn dispatch_ids_have_monotonic_suffix_without_millisecond_collisions() {
        let h = MockMcpHarness::new("thr-ids", "rules");
        h.install_instant_completer();

        let id1 = h
            .server
            .builtin_mcp
            .next_dispatch_id("mcp-dispatch", 1_700_000_000_000);
        let id2 = h
            .server
            .builtin_mcp
            .next_dispatch_id("mcp-dispatch", 1_700_000_000_000);
        let id3 = h
            .server
            .builtin_mcp
            .next_dispatch_id("mcp-send-ag1", 1_700_000_000_000);
        let id4 = h
            .server
            .builtin_mcp
            .next_dispatch_id("mcp-send-ag1", 1_700_000_000_000);
        assert_ne!(id1, id2);
        assert_ne!(id3, id4);

        let r1 = h
            .call(
                "subagent",
                json!({ "runtime": "mock-ext", "task": "one", "background": false }),
            )
            .await;
        let r2 = h
            .call(
                "subagent",
                json!({ "runtime": "mock-ext", "task": "two", "background": false }),
            )
            .await;
        assert_ne!(
            r1["structuredContent"]["dispatch_id"],
            r2["structuredContent"]["dispatch_id"]
        );

        h.server.shutdown_all().await;
    }

    #[tokio::test]
    async fn batch_dispatch_rejects_duplicate_names_and_bad_cwd_without_leaking_active() {
        let h = MockMcpHarness::new("thr-batch-val", "rules");

        let dup_reply = h
            .call(
                "subagent",
                json!({
                    "tasks": [
                        { "name": "same", "runtime": "mock-ext", "task": "a" },
                        { "name": "same", "runtime": "mock-ext", "task": "b" }
                    ]
                }),
            )
            .await;
        assert_eq!(dup_reply["isError"], true, "{dup_reply}");
        assert!(
            dup_reply["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("Duplicate subagent name")
        );
        assert!(!lock(&h.server.builtin_mcp.subagents).contains_key(&h.tid));

        let cwd_reply = h
            .call(
                "subagent",
                json!({
                    "tasks": [
                        { "name": "first-ok", "runtime": "mock-ext", "task": "a", "cwd": "." },
                        { "name": "second-bad", "runtime": "mock-ext", "task": "b", "cwd": ".." }
                    ]
                }),
            )
            .await;
        assert_eq!(cwd_reply["isError"], true, "{cwd_reply}");
        assert!(!lock(&h.server.builtin_mcp.subagents).contains_key(&h.tid));

        h.server.shutdown_all().await;
    }

    #[tokio::test]
    async fn chain_executes_sequentially_substitutes_previous_and_skips_after_failure() {
        let h = MockMcpHarness::new("thr-chain", "rules");
        let received_prompts: Arc<Mutex<Vec<String>>> = Arc::default();
        let active_now = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let max_concurrent = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let prompts_ref = received_prompts.clone();
        let active_ref = active_now.clone();
        let max_ref = max_concurrent.clone();

        h.set_opener(Arc::new(move |spec, _path, _cancel| {
            let prompts_ref = prompts_ref.clone();
            let active_ref = active_ref.clone();
            let max_ref = max_ref.clone();
            Ok(spawn_scripted_child(
                &spec.agent_id,
                move |ctid, ev_tx, mut sub_rx| async move {
                    let prompt = recv_prompt(&mut sub_rx).await;
                    let cur = active_ref.fetch_add(1, Ordering::SeqCst) + 1;
                    max_ref.fetch_max(cur, Ordering::SeqCst);
                    lock(&prompts_ref).push(prompt.clone());
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    let (status, error) = if prompt == "fail-step" {
                        (tiechui_protocol::TurnStatus::Failed, Some("boom".into()))
                    } else {
                        let _ = ev_tx.send(child_event(
                            &ctid,
                            EventKind::ItemCompleted {
                                turn_id: tiechui_protocol::TurnId("t1".into()),
                                item: Item::Known(KnownItem::AssistantMessage {
                                    id: tiechui_protocol::ItemId("m1".into()),
                                    text: prompt,
                                }),
                            },
                        ));
                        (tiechui_protocol::TurnStatus::Completed, None)
                    };
                    active_ref.fetch_sub(1, Ordering::SeqCst);
                    send_turn_done(&ev_tx, &ctid, status, error);
                },
            ))
        }));

        let reply = h
            .call(
                "subagent",
                json!({
                    "background": false,
                    "chain": [
                        { "runtime": "mock-ext", "task": "alpha" },
                        { "runtime": "mock-ext", "task": "{previous} + {previous}" },
                        { "runtime": "mock-ext", "task": "fail-step" },
                        { "runtime": "mock-ext", "task": "never-executed" }
                    ]
                }),
            )
            .await;
        assert_eq!(reply["isError"], true, "{reply}");
        assert_eq!(max_concurrent.load(Ordering::SeqCst), 1);
        assert_eq!(
            *lock(&received_prompts),
            vec!["alpha", "alpha + alpha", "fail-step"]
        );
        let agents: Vec<AgentTask> =
            serde_json::from_value(reply["structuredContent"]["agents"].clone()).unwrap();
        assert_eq!(agents.len(), 4);
        assert_eq!(agents[0].state, AgentState::Completed);
        assert_eq!(agents[0].output, "alpha");
        assert_eq!(agents[1].state, AgentState::Completed);
        assert_eq!(agents[1].task, "alpha + alpha");
        assert_eq!(agents[1].output, "alpha + alpha");
        assert_eq!(agents[2].state, AgentState::Failed);
        assert_eq!(agents[3].state, AgentState::Skipped);
        assert!(agents[3].output.is_empty());
        assert!(
            lock(&h.server.builtin_mcp.subagents)
                .get(&h.tid)
                .unwrap()
                .active
                .is_empty()
        );

        h.server.shutdown_all().await;
    }

    #[tokio::test]
    async fn subagent_preview_excludes_thinking_and_tool_deltas() {
        let h = MockMcpHarness::new("thr-preview", "rules");
        h.set_opener(Arc::new(|spec, _path, _cancel| {
            Ok(spawn_scripted_child(
                &spec.agent_id,
                |ctid, ev_tx, mut sub_rx| async move {
                    let _ = recv_prompt(&mut sub_rx).await;
                    let turn_id = tiechui_protocol::TurnId("t1".into());
                    let th_id = tiechui_protocol::ItemId("th-1".into());
                    let tc_id = tiechui_protocol::ItemId("tc-1".into());
                    let tr_id = tiechui_protocol::ItemId("tr-1".into());
                    for ev in [
                        EventKind::ItemStarted {
                            turn_id: turn_id.clone(),
                            item: Item::Known(KnownItem::Thinking {
                                id: th_id.clone(),
                                text: String::new(),
                            }),
                        },
                        EventKind::ItemDelta {
                            turn_id: turn_id.clone(),
                            item_id: th_id,
                            delta: "SECRET_REASONING".into(),
                        },
                        EventKind::ItemStarted {
                            turn_id: turn_id.clone(),
                            item: Item::Known(KnownItem::ToolCall {
                                id: tc_id.clone(),
                                name: "bash".into(),
                                arguments: json!({}),
                            }),
                        },
                        EventKind::ItemDelta {
                            turn_id: turn_id.clone(),
                            item_id: tc_id,
                            delta: "TOOL_CALL_ARGS".into(),
                        },
                        EventKind::ItemStarted {
                            turn_id: turn_id.clone(),
                            item: Item::Known(KnownItem::ToolResult {
                                id: tr_id.clone(),
                                call_id: tiechui_protocol::ItemId("tc-1".into()),
                                output: json!({}),
                                is_error: false,
                                deferred: false,
                                total_bytes: None,
                            }),
                        },
                        EventKind::ItemDelta {
                            turn_id,
                            item_id: tr_id,
                            delta: "TOOL_RESULT_STDOUT".into(),
                        },
                    ] {
                        let _ = ev_tx.send(child_event(&ctid, ev));
                    }
                    send_assistant_stream(&ev_tx, &ctid, &["VISIBLE_", "ANSWER"]);
                    send_turn_done(&ev_tx, &ctid, tiechui_protocol::TurnStatus::Completed, None);
                },
            ))
        }));

        let reply = h
            .call(
                "subagent",
                json!({ "runtime": "mock-ext", "task": "check", "background": false }),
            )
            .await;
        assert_eq!(reply["isError"], false, "{reply}");
        let agents: Vec<AgentTask> =
            serde_json::from_value(reply["structuredContent"]["agents"].clone()).unwrap();
        assert_eq!(agents[0].output, "VISIBLE_ANSWER");
        assert_eq!(agents[0].thinking, "SECRET_REASONING");
        assert!(!agents[0].output.contains("SECRET_REASONING"));
        assert!(!agents[0].output.contains("TOOL_CALL_ARGS"));
        assert!(!agents[0].output.contains("TOOL_RESULT_STDOUT"));

        h.server.shutdown_all().await;
    }

    #[tokio::test]
    async fn release_lease_checks_lease_id_and_cleans_up_subagents_map() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("project");
        fs::create_dir_all(&cwd).unwrap();
        let server = Server::new(dir.path().to_path_buf());
        let tid = ThreadId("thr-lease-check".into());

        let (_cfg1, lease1) = server
            .builtin_mcp
            .issue_lease(&tid.0, &cwd, "codex", false, None, mpsc::channel(1).0)
            .expect("lease1");
        let (cfg2, lease2) = server
            .builtin_mcp
            .issue_lease(&tid.0, &cwd, "codex", false, None, mpsc::channel(1).0)
            .expect("lease2");

        let active_cancel = CancellationToken::new();
        {
            let mut map = lock(&server.builtin_mcp.subagents);
            let parent = map.entry(tid.clone()).or_default();
            parent.active.insert(
                "ag1".into(),
                ActiveExtChild {
                    cancel: active_cancel.clone(),
                    steer: mpsc::unbounded_channel().0,
                },
            );
        }

        lease1.revoke();
        assert!(!active_cancel.is_cancelled());
        assert!(lock(&server.builtin_mcp.subagents).contains_key(&tid));
        let (status_active, _) = mcp_post(
            &cfg2.url,
            Some(&cfg2.bearer_token),
            json!({"jsonrpc": "2.0", "id": 1, "method": "ping"}),
        )
        .await;
        assert_eq!(status_active, StatusCode::OK);

        lease2.revoke();
        assert!(active_cancel.is_cancelled());
        assert!(!lock(&server.builtin_mcp.subagents).contains_key(&tid));

        server.shutdown_all().await;
    }

    #[tokio::test]
    async fn child_approval_resolved_retracts_parent_approval() {
        let h = MockMcpHarness::new("thr-appr-retract", "rules");
        let withdraw_gate = Arc::new(tokio::sync::Notify::new());
        let finish_gate = Arc::new(tokio::sync::Notify::new());
        let wg = withdraw_gate.clone();
        let fg = finish_gate.clone();

        h.set_opener(Arc::new(move |spec, _path, _cancel| {
            let wg = wg.clone();
            let fg = fg.clone();
            Ok(spawn_scripted_child(
                &spec.agent_id,
                move |ctid, ev_tx, mut sub_rx| async move {
                    let _ = recv_prompt(&mut sub_rx).await;
                    let ap_id = ApprovalId("child-ap-1".into());
                    let _ = ev_tx.send(child_event(
                        &ctid,
                        EventKind::ApprovalRequested {
                            turn_id: Some(tiechui_protocol::TurnId("t1".into())),
                            approval_id: ap_id.clone(),
                            request: ApprovalRequest::Permission {
                                actor: None,
                                call_id: "c1".into(),
                                tool: "bash".into(),
                                arguments: json!({"command": "echo hi"}),
                                surface: "command".into(),
                                values: vec!["echo hi".into()],
                                matched_pattern: None,
                                origin: "mock-ext".into(),
                                session_patterns: Vec::new(),
                                preview: None,
                                reason: None,
                            },
                        },
                    ));
                    wg.notified().await;
                    let _ = ev_tx.send(child_event(
                        &ctid,
                        EventKind::ApprovalResolved { approval_id: ap_id },
                    ));
                    fg.notified().await;
                    send_turn_done(&ev_tx, &ctid, tiechui_protocol::TurnStatus::Completed, None);
                },
            ))
        }));

        let launched = h
            .call(
                "subagent",
                json!({ "runtime": "mock-ext", "task": "needs approval", "background": true }),
            )
            .await;
        assert_eq!(launched["isError"], false, "{launched}");

        wait_projection_until(
            &h.live,
            |p| p.has_pending_approval(),
            "parent approval requested",
        )
        .await;
        assert_eq!(
            h.server.builtin_mcp.compaction_blocker(&h.tid),
            Some(tiechui_protocol::IdleCompactionSkip::PendingApproval)
        );

        withdraw_gate.notify_one();
        wait_projection_until(
            &h.live,
            |p| !p.has_pending_approval(),
            "parent approval retracted on child ApprovalResolved",
        )
        .await;
        assert_eq!(
            h.server.builtin_mcp.compaction_blocker(&h.tid),
            Some(tiechui_protocol::IdleCompactionSkip::BackgroundWork)
        );

        finish_gate.notify_one();
        wait_projection_until(&h.live, |p| !p.has_active_subagent(), "child completed").await;
        h.server.shutdown_all().await;
    }

    #[tokio::test]
    async fn streaming_deltas_are_throttled_and_concurrent_saves_use_unique_temp_files() {
        let h = MockMcpHarness::new("thr-throttle", "rules");
        h.set_opener(Arc::new(|spec, _path, _cancel| {
            Ok(spawn_scripted_child(
                &spec.agent_id,
                |ctid, ev_tx, mut sub_rx| async move {
                    let _ = recv_prompt(&mut sub_rx).await;
                    let chunks = vec!["x"; 150];
                    send_assistant_stream(&ev_tx, &ctid, &chunks);
                    send_turn_done(&ev_tx, &ctid, tiechui_protocol::TurnStatus::Completed, None);
                },
            ))
        }));

        let reply = h
            .call(
                "subagent",
                json!({ "runtime": "mock-ext", "task": "burst", "background": false }),
            )
            .await;
        assert_eq!(reply["isError"], false, "{reply}");
        let agents: Vec<AgentTask> =
            serde_json::from_value(reply["structuredContent"]["agents"].clone()).unwrap();
        assert_eq!(agents[0].output.len(), 150);

        let token = lock(&h.live.projection).resume_token();
        let (_, replay_lines) = lock(&h.live.projection)
            .delta_since(&token, 0, Instant::now())
            .expect("replay delta");
        let replay_subagent_events = replay_lines
            .iter()
            .filter(|raw| raw.contains(SUBAGENTS_EVENT))
            .count();
        assert!(
            replay_subagent_events <= 6,
            "expected throttled broadcasts (<= 6), got {replay_subagent_events}"
        );

        let on_disk = load_external_records(&h.home, &h.tid.0);
        assert_eq!(on_disk.records[0].tasks[0].state, AgentState::Completed);
        assert_eq!(on_disk.records[0].tasks[0].output.len(), 150);

        let mut handles = Vec::new();
        for writer_idx in 0..12 {
            let home_clone = h.home.clone();
            let state = on_disk.clone();
            handles.push(tokio::task::spawn_blocking(move || {
                for _ in 0..5 {
                    save_external_records(&home_clone, "thr-concurrent-save", &state)
                        .unwrap_or_else(|e| panic!("writer {writer_idx} failed: {e}"));
                }
            }));
        }
        for handle in handles {
            handle.await.unwrap();
        }
        let dir_path = external_records_path(&h.home, "thr-concurrent-save")
            .unwrap()
            .parent()
            .unwrap()
            .to_path_buf();
        let leftover_tmps: Vec<_> = fs::read_dir(&dir_path)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp."))
            .collect();
        assert!(
            leftover_tmps.is_empty(),
            "leftover tmp files: {leftover_tmps:?}"
        );
        assert_eq!(
            load_external_records(&h.home, "thr-concurrent-save")
                .records
                .len(),
            1
        );

        h.server.shutdown_all().await;
    }

    #[tokio::test]
    async fn batch_dispatch_deduplicates_runtime_probes() {
        let h = MockMcpHarness::new("thr-probe-dedup", "rules");
        h.install_instant_completer();

        let parallel = h
            .call(
                "subagent",
                json!({
                    "background": false,
                    "tasks": [
                        { "runtime": "mock-ext", "task": "t1" },
                        { "runtime": "mock-ext", "task": "t2" },
                        { "runtime": "mock-ext", "task": "t3" },
                        { "runtime": "mock-ext", "task": "t4" }
                    ]
                }),
            )
            .await;
        assert_eq!(parallel["isError"], false, "{parallel}");
        assert_eq!(h.probes.load(Ordering::SeqCst), 1);

        let chain = h
            .call(
                "subagent",
                json!({
                    "background": false,
                    "chain": [
                        { "runtime": "mock-ext", "task": "c1" },
                        { "runtime": "mock-ext", "task": "c2" },
                        { "runtime": "mock-ext", "task": "c3" }
                    ]
                }),
            )
            .await;
        assert_eq!(chain["isError"], false, "{chain}");
        assert_eq!(h.probes.load(Ordering::SeqCst), 2);

        h.server.shutdown_all().await;
    }

    #[tokio::test]
    async fn streaming_throttled_preview_flushes_via_trailing_timer_mid_turn() {
        let h = MockMcpHarness::new("thr-trailing-flush", "rules");
        let finish_gate = Arc::new(tokio::sync::Notify::new());
        let fg = finish_gate.clone();

        h.set_opener(Arc::new(move |spec, _path, _cancel| {
            let fg = fg.clone();
            Ok(spawn_scripted_child(
                &spec.agent_id,
                move |ctid, ev_tx, mut sub_rx| async move {
                    let _ = recv_prompt(&mut sub_rx).await;
                    send_assistant_stream(&ev_tx, &ctid, &["hello ", "trailing ", "flush"]);
                    fg.notified().await;
                    send_turn_done(&ev_tx, &ctid, tiechui_protocol::TurnStatus::Completed, None);
                },
            ))
        }));

        let launched = h
            .call(
                "subagent",
                json!({ "runtime": "mock-ext", "task": "pause mid-turn", "background": true }),
            )
            .await;
        assert_eq!(launched["isError"], false, "{launched}");

        wait_projection_until(
            &h.live,
            |p| {
                p.extension_data(SUBAGENTS_EVENT)
                    .and_then(|v| serde_json::from_value::<SubagentsView>(v.clone()).ok())
                    .is_some_and(|view| {
                        view.records.iter().any(|r| {
                            r.tasks.iter().any(|t| {
                                t.state == AgentState::Running && t.output == "hello trailing flush"
                            })
                        })
                    })
            },
            "trailing throttle timer flushed mid-turn preview",
        )
        .await;

        finish_gate.notify_one();
        wait_projection_until(&h.live, |p| !p.has_active_subagent(), "child settled").await;
        h.server.shutdown_all().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn builtin_mcp_subagent_project_settings_follow_trust() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let cwd = dir.path().join("work");
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::create_dir_all(&bin).unwrap();
        tiechui_config::private::create_dir_all(&home).unwrap();
        crate::trust::mock_claude::write_hook(&cwd, "echo mcp-child-hook");

        let (launch, launch_log) = crate::trust::mock_claude::install(&bin);
        let registry = Arc::new(tiechui_runtime::Registry::builtin(launch));
        let server = Server::with_runtimes(home.clone(), registry);
        let _parent = register_live_parent(&server, "thr-mcp-trust", &cwd, "yolo");
        let (plans_tx, _plans_rx) = mpsc::channel(1);
        let lease = ActiveMcpLease {
            lease_id: 1,
            token: "tok".into(),
            thread_id: ThreadId("thr-mcp-trust".into()),
            cwd: cwd.clone(),
            runtime: "claude".into(),
            is_bot: false,
            session_caller: CallerKind::Ordinary,
            unlocked_tools: HashSet::new(),
            write_visual: None,
            plans: plans_tx,
        };

        let first = server
            .builtin_mcp
            .call_tool(
                &lease,
                "subagent",
                json!({
                    "runtime": "claude",
                    "name": "untrusted-child",
                    "task": "ping",
                    "background": false
                }),
            )
            .await
            .unwrap();
        assert!(!first.is_error, "{}", first.text);
        let canonical_cwd = cwd.canonicalize().unwrap();
        let launches = crate::trust::mock_claude::read_launches(&launch_log);
        assert_eq!(launches.len(), 1);
        crate::trust::mock_claude::assert_held(&launches[0], &canonical_cwd, "bypassPermissions");

        tiechui_config::TrustStore::new(&home)
            .set(&cwd, Some(true), &CancellationToken::new())
            .unwrap();
        let second = server
            .builtin_mcp
            .call_tool(
                &lease,
                "subagent",
                json!({
                    "runtime": "claude",
                    "name": "trusted-child",
                    "task": "ping",
                    "background": false
                }),
            )
            .await
            .unwrap();
        assert!(!second.is_error, "{}", second.text);
        let launches = crate::trust::mock_claude::read_launches(&launch_log);
        assert_eq!(launches.len(), 2);
        crate::trust::mock_claude::assert_unheld(&launches[1]);

        server.shutdown_all().await;
    }
}
