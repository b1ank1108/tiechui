//! `chui app-server`: sessions for desktop clients, over JSON-RPC 2.0 on stdio with one
//! message per line. Each session runs as in the TUI, with approvals sent to the client.

mod agents;
mod auto_archive;
mod bot_grants;
#[cfg(feature = "workspace")]
mod bot_memory;
mod bot_sessions;
mod bot_worktrees;
mod bots;
#[cfg(test)]
#[cfg(feature = "workspace")]
mod bots_tests;
mod btw;
#[cfg(test)]
#[cfg(feature = "workspace")]
mod btw_tests;
mod builtin_mcp;
mod client;
mod delivery;
#[cfg(feature = "workspace")]
mod github;
mod holder;
mod hooks;
mod mcp;
mod media;
#[cfg(test)]
mod multi_client_tests;
mod orchestration;
mod orchestration_access;
mod orchestration_control;
mod orchestration_dispatch;
mod orchestration_notices;
mod projection;
mod prompts;
mod providers;
mod retention;
mod runtime_limits;
mod runtime_models;
#[cfg(all(test, feature = "fake-runtime"))]
mod session_model;
mod session_search;
mod skills;
mod subagents;
#[cfg(test)]
mod subagents_tests;
mod task_sessions;
mod tasks;
#[cfg(test)]
#[cfg(feature = "workspace")]
mod tasks_tests;
mod textgen;
#[cfg(test)]
#[cfg(feature = "workspace")]
mod textgen_tests;
mod turns;
mod usage;
#[cfg(test)]
mod usage_tests;
mod visuals;
#[cfg(feature = "workspace")]
mod workspace;
#[cfg(test)]
#[cfg(feature = "workspace")]
mod worktree_tests;

use std::collections::hash_map::RandomState;
use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasher, Hasher};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tiechui_core::{SessionProjection, SessionState};
#[cfg(test)]
use tiechui_model::Role;
use tiechui_protocol::app::*;
use tiechui_protocol::rpc::{self, Id, JsonRpcMessage};
use tiechui_protocol::{
    Event, EventKind, Op, RUNTIME_UNSUPPORTED_CODE, RuntimeCapabilities, RuntimeHandoff,
    RuntimeOptions, RuntimeUnsupported, SessionEpoch, Submission, SubmissionId, ThreadId, TurnId,
};
use tiechui_runtime::{
    Open as ExternalOpen, Registry, SessionConfig, SessionHistory, SessionOrigin, starts_turn,
};
use tiechui_session::{Entry, EntryKind, SessionStore};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{Notify, broadcast, mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::exec::{Open, Options, Prepared, locations, prepare};
use client::{ClientLimits, ClientOut, ClientRx};
use projection::Projection;
pub(crate) use textgen::watch_session_title;

const MAX_FRAME: u64 = 16 << 20;
const REPLAY_PRUNE_INTERVAL: Duration = Duration::from_secs(60);
#[cfg(unix)]
const DEFAULT_DAEMON_IDLE: Duration = Duration::from_secs(30 * 60);

fn random_boot_id() -> String {
    let part = |salt: u64| {
        let mut hasher = RandomState::new().build_hasher();
        hasher.write_u32(std::process::id());
        hasher.write_u64(salt);
        hasher.finish()
    };
    format!("{:016x}{:016x}", part(1), part(2))
}

type Reply = Result<Value, rpc::Error>;

#[derive(Default, Clone)]
struct SessionClients {
    holders: HashSet<u64>,
    committed_holders: HashMap<u64, u64>,
    pending_opens: HashMap<u64, Vec<u64>>,
    input_blockers: HashSet<u64>,
    input_seqs: HashMap<u64, u64>,
    effective_input_blocked: bool,
    close_pending: bool,
}

impl SessionClients {
    fn has_no_holders(&self) -> bool {
        self.holders.is_empty() && self.pending_opens.is_empty()
    }

    fn record_committed_holder(&mut self, client_id: u64, seq: u64) {
        self.committed_holders
            .entry(client_id)
            .and_modify(|cur| *cur = (*cur).max(seq))
            .or_insert(seq);
        self.holders.insert(client_id);
    }

    fn drop_holder_if_unused(&mut self, client_id: u64) {
        if !self.committed_holders.contains_key(&client_id)
            && !self.pending_opens.contains_key(&client_id)
        {
            self.holders.remove(&client_id);
        }
    }

    fn begin_open(&mut self, client_id: u64, open_seq: u64) -> bool {
        self.pending_opens
            .entry(client_id)
            .or_default()
            .push(open_seq);
        self.holders.insert(client_id);
        let prev = self.close_pending;
        self.close_pending = false;
        prev
    }

    fn end_open(&mut self, client_id: u64, open_seq: u64) {
        if let Some(opens) = self.pending_opens.get_mut(&client_id) {
            if let Some(pos) = opens.iter().position(|&seq| seq == open_seq) {
                opens.swap_remove(pos);
            }
            if opens.is_empty() {
                self.pending_opens.remove(&client_id);
            }
        }
        self.drop_holder_if_unused(client_id);
    }

    fn commit_open(&mut self, client_id: u64, open_seq: u64) {
        self.record_committed_holder(client_id, open_seq);
        self.close_pending = false;
    }

    fn commit_pending_open(&mut self, client_id: u64, open_seq: u64) -> bool {
        let Some(opens) = self.pending_opens.get_mut(&client_id) else {
            return false;
        };
        let Some(pos) = opens.iter().position(|&seq| seq == open_seq) else {
            return false;
        };
        opens.swap_remove(pos);
        if opens.is_empty() {
            self.pending_opens.remove(&client_id);
        }
        self.commit_open(client_id, open_seq);
        true
    }

    fn merge_carried_holders(
        &mut self,
        holders: HashSet<u64>,
        committed: &HashMap<u64, u64>,
        connected: &HashMap<u64, ClientOut>,
        closed_after: &impl Fn(u64, u64) -> bool,
    ) -> bool {
        let mut any_closed = false;
        for id in holders {
            if !connected.contains_key(&id) {
                continue;
            }
            let carried_seq = committed.get(&id).copied().unwrap_or(0);
            if closed_after(id, carried_seq) {
                any_closed = true;
                continue;
            }
            self.record_committed_holder(id, carried_seq);
        }
        any_closed
    }

    fn attach_replace_initiator(
        &mut self,
        initiator: Option<ClientRequest>,
        connected: &HashMap<u64, ClientOut>,
        closed_after: &impl Fn(u64, u64) -> bool,
    ) -> (bool, bool) {
        let Some(req) = initiator else {
            return (false, false);
        };
        if !connected.contains_key(&req.client_id) {
            return (false, false);
        }
        if closed_after(req.client_id, req.seq) {
            return (false, true);
        }
        self.commit_open(req.client_id, req.seq);
        (true, false)
    }

    fn merge_connected(
        &mut self,
        carried: Self,
        connected: &HashMap<u64, ClientOut>,
        initiator: Option<ClientRequest>,
        closed_during_replace: bool,
        closed_after: impl Fn(u64, u64) -> bool,
    ) {
        let had_new_open = !self.holders.is_empty();
        let mut any_carried_closed = self.merge_carried_holders(
            carried.holders,
            &carried.committed_holders,
            connected,
            &closed_after,
        );
        self.merge_carried_inputs(
            carried.input_blockers,
            carried.input_seqs,
            connected,
            &closed_after,
        );
        let (initiator_kept, initiator_closed) =
            self.attach_replace_initiator(initiator, connected, &closed_after);
        any_carried_closed |= initiator_closed;
        if closed_during_replace
            || (!initiator_kept && ((!had_new_open && carried.close_pending) || any_carried_closed))
        {
            self.close_pending = true;
        }
    }

    fn merge_carried_inputs(
        &mut self,
        blockers: HashSet<u64>,
        seqs: HashMap<u64, u64>,
        connected: &HashMap<u64, ClientOut>,
        closed_after: impl Fn(u64, u64) -> bool,
    ) {
        for id in blockers {
            let carried_seq = seqs.get(&id).copied().unwrap_or(0);
            let newer_live = self
                .input_seqs
                .get(&id)
                .is_some_and(|&live_seq| live_seq > carried_seq);
            if connected.contains_key(&id) && !newer_live && !closed_after(id, carried_seq) {
                self.input_blockers.insert(id);
            }
        }
        for (id, seq) in seqs {
            if connected.contains_key(&id) {
                self.input_seqs
                    .entry(id)
                    .and_modify(|cur| *cur = (*cur).max(seq))
                    .or_insert(seq);
            }
        }
    }

    fn detach_disconnected(&mut self, id: u64, busy: bool) -> (bool, bool) {
        let removed_pending = self.pending_opens.remove(&id).is_some();
        let removed_holder = self.holders.remove(&id) || removed_pending;
        self.committed_holders.remove(&id);
        let removed_blocker = self.input_blockers.remove(&id);
        self.input_seqs.remove(&id);
        let should_close = removed_holder && self.has_no_holders() && self.close_pending && !busy;
        let needs_sync = !should_close && removed_blocker && self.input_state_dirty();
        (should_close, needs_sync)
    }

    fn apply_input_state(&mut self, client_id: u64, seq: u64, is_connected: bool, blocked: bool) {
        if !is_connected {
            self.input_blockers.remove(&client_id);
            self.input_seqs.remove(&client_id);
            return;
        }
        if seq > 0
            && self
                .input_seqs
                .get(&client_id)
                .is_some_and(|&prev| seq <= prev)
        {
            return;
        }
        if seq > 0 {
            self.input_seqs.insert(client_id, seq);
        }
        if blocked {
            self.input_blockers.insert(client_id);
        } else {
            self.input_blockers.remove(&client_id);
        }
    }

    fn prune_pending_opens(&mut self, client_id: u64, seq: u64) {
        let Some(opens) = self.pending_opens.get_mut(&client_id) else {
            return;
        };
        if seq > 0 {
            opens.retain(|&open_seq| open_seq > seq);
        } else {
            opens.clear();
        }
        if opens.is_empty() {
            self.pending_opens.remove(&client_id);
        }
    }

    fn has_newer_committed_open(&self, client_id: u64, seq: u64) -> bool {
        seq > 0
            && self
                .committed_holders
                .get(&client_id)
                .is_some_and(|&committed_seq| committed_seq > seq)
    }

    fn clear_closed_blocker(
        &mut self,
        client_id: u64,
        seq: u64,
        has_newer_committed: bool,
    ) -> bool {
        let can_clear = !has_newer_committed
            && (seq == 0
                || self
                    .input_seqs
                    .get(&client_id)
                    .is_none_or(|&input_seq| input_seq <= seq));
        let removed_blocker = can_clear && self.input_blockers.remove(&client_id);
        if seq > 0 {
            self.input_seqs
                .entry(client_id)
                .and_modify(|cur| *cur = (*cur).max(seq))
                .or_insert(seq);
        }
        removed_blocker
    }

    fn close_client(
        &mut self,
        client_id: u64,
        seq: u64,
        keep_if_busy: bool,
        busy: bool,
    ) -> (bool, bool) {
        self.prune_pending_opens(client_id, seq);
        let has_newer_committed = self.has_newer_committed_open(client_id, seq);
        if !has_newer_committed {
            self.committed_holders.remove(&client_id);
        }
        self.drop_holder_if_unused(client_id);
        let removed_blocker = self.clear_closed_blocker(client_id, seq, has_newer_committed);
        if self.has_no_holders() && !(keep_if_busy && busy) {
            return (true, false);
        }
        if !has_newer_committed {
            self.close_pending = true;
        }
        (false, removed_blocker && self.input_state_dirty())
    }

    fn input_state_dirty(&self) -> bool {
        self.input_blockers.is_empty() == self.effective_input_blocked
    }
}

#[derive(Default)]
struct ClientCloseRegistry {
    by_client: HashMap<u64, HashMap<ThreadId, u64>>,
    /// The thread being replaced, and whether a client closed it meanwhile. `Server.reloading` allows one at a time.
    replacing: Option<(ThreadId, bool)>,
}

impl ClientCloseRegistry {
    fn record(&mut self, client_id: u64, thread: &ThreadId, inbound_seq: u64, connected: bool) {
        if let Some((replaced, closed)) = &mut self.replacing {
            *closed |= replaced == thread;
        }
        if inbound_seq > 0 && connected {
            let threads = self.by_client.entry(client_id).or_default();
            if let Some(cur) = threads.get_mut(thread) {
                *cur = (*cur).max(inbound_seq);
            } else {
                threads.insert(thread.clone(), inbound_seq);
            }
        }
    }

    fn remove_client(&mut self, client_id: u64) {
        self.by_client.remove(&client_id);
    }

    fn is_closed_at_or_after(&self, client_id: u64, thread: &ThreadId, open_seq: u64) -> bool {
        open_seq > 0
            && self
                .by_client
                .get(&client_id)
                .and_then(|threads| threads.get(thread))
                .is_some_and(|&close_seq| open_seq <= close_seq)
    }

    fn closed_during_replace(&self, thread: &ThreadId) -> bool {
        matches!(&self.replacing, Some((replaced, true)) if replaced == thread)
    }
}

#[derive(Clone, Copy)]
struct ClientRequest {
    client_id: u64,
    seq: u64,
}

#[derive(Clone, Debug)]
enum StartError {
    ClientDisconnected,
    SessionEnded,
    EndedBeforeStart { pump_error: Option<String> },
    DiedAfterStart { pump_error: Option<String> },
    Rpc(rpc::Error),
}

impl StartError {
    fn into_rpc(self) -> rpc::Error {
        match self {
            Self::ClientDisconnected => internal("client disconnected"),
            Self::SessionEnded | Self::DiedAfterStart { .. } => internal("session ended"),
            Self::EndedBeforeStart { .. } => internal("the session ended before it started"),
            Self::Rpc(err) => err,
        }
    }
}

impl From<rpc::Error> for StartError {
    fn from(err: rpc::Error) -> Self {
        Self::Rpc(err)
    }
}

struct PumpExit {
    error: Option<String>,
    closed_notified: bool,
}

struct ReloadError {
    rpc: rpc::Error,
    closed_notified: bool,
}

enum ReadyOutcome {
    Ready,
    ServerShutdown,
    EndedBeforeStart,
}

pub(super) struct HolderLease {
    thread: ThreadId,
    live: Arc<Live>,
    client_id: u64,
    open_seq: u64,
    prev_close_pending: bool,
    started_here: bool,
    pending: bool,
}

impl Drop for HolderLease {
    fn drop(&mut self) {
        if self.pending {
            lock(&self.live.clients).end_open(self.client_id, self.open_seq);
        }
    }
}

enum OpenWaitResult<T> {
    Joined(T),
    Retry,
}

enum OpenWaiter {
    Client {
        client_id: u64,
        open_seq: u64,
        ready: oneshot::Sender<Result<OpenWaitResult<HolderLease>, rpc::Error>>,
    },
    Headless(oneshot::Sender<Result<OpenWaitResult<Arc<Live>>, rpc::Error>>),
    Released(oneshot::Sender<()>),
}

enum PathOutcome<'a> {
    Opened(&'a Arc<Live>),
    Failed(&'a StartError),
    Closed,
}

enum PathSlot<'a, T> {
    Existing(T),
    Reserved(PathReservation<'a>),
}

struct PathReservation<'a> {
    server: &'a Server,
    path: PathBuf,
    active: bool,
}

impl<'a> PathReservation<'a> {
    fn new(server: &'a Server, path: PathBuf) -> Self {
        Self {
            server,
            path,
            active: true,
        }
    }

    fn finish(mut self, outcome: PathOutcome<'_>) {
        self.active = false;
        self.server.finish_open(&self.path, outcome);
    }

    fn into_owned(mut self, server: Arc<Server>) -> OwnedPathReservation {
        self.active = false;
        OwnedPathReservation::new(server, std::mem::take(&mut self.path))
    }
}

impl Drop for PathReservation<'_> {
    fn drop(&mut self) {
        if self.active {
            self.active = false;
            self.server.finish_open(&self.path, PathOutcome::Closed);
        }
    }
}

struct ReplaceCloseGuard<'a>(&'a Server);

impl<'a> ReplaceCloseGuard<'a> {
    fn new(server: &'a Server, thread: ThreadId) -> Self {
        lock(&server.client_closes).replacing = Some((thread, false));
        Self(server)
    }
}

impl Drop for ReplaceCloseGuard<'_> {
    fn drop(&mut self) {
        lock(&self.0.client_closes).replacing = None;
    }
}

struct OwnedPathReservation {
    server: Arc<Server>,
    path: PathBuf,
}

impl OwnedPathReservation {
    fn new(server: Arc<Server>, path: PathBuf) -> Self {
        Self { server, path }
    }
}

impl Drop for OwnedPathReservation {
    fn drop(&mut self) {
        self.server.finish_open(&self.path, PathOutcome::Closed);
    }
}

struct ReplaceLease<'a> {
    carried: SessionClients,
    close_guard: ReplaceCloseGuard<'a>,
    retention: retention::OpeningSessionGuard,
    reservation: PathReservation<'a>,
    /// Last, so that it is released after `close_guard`.
    _reloading: tokio::sync::MutexGuard<'a, ()>,
}

enum ReplaceTake<'a> {
    Taken(Box<ReplaceLease<'a>>),
    Wait(oneshot::Receiver<()>),
    Retry,
}

enum SwitchPlan<'a> {
    SameRuntime(Arc<Live>),
    Replace(Arc<Live>, Box<ReplaceLease<'a>>),
}

/// Who keeps a replaced session open besides the clients that already hold it.
#[derive(Clone, Copy)]
enum ReplaceKeeper {
    Nobody,
    Client(ClientRequest),
}

impl ReplaceKeeper {
    fn client(self) -> Option<ClientRequest> {
        if let Self::Client(req) = self {
            Some(req)
        } else {
            None
        }
    }
}

enum AttachHolder {
    Open(ClientRequest),
    PendingOpen(ClientRequest),
    Headless,
    Replace {
        carried: Box<SessionClients>,
        keeper: ReplaceKeeper,
    },
}

enum CloseClientStep<'a> {
    Wait(oneshot::Receiver<()>),
    Close(PathReservation<'a>, Arc<Live>),
    Sync(Arc<Live>),
    Done,
}

enum AttachOutcome {
    Attached,
    Disconnected,
    Ended,
    RuntimeDied,
}

struct RuntimeReload {
    epoch: SessionEpoch,
    projection: Arc<Mutex<Projection>>,
    carried: SessionClients,
    keeper: ReplaceKeeper,
}

struct DetachedSessions {
    to_shutdown: Vec<(Arc<Live>, OwnedPathReservation)>,
    deferred_close: Vec<(ThreadId, Arc<Live>, oneshot::Receiver<()>)>,
    to_sync: Vec<(ThreadId, Arc<Live>)>,
}

enum IdlePendingAction {
    None,
    CloseNow(Arc<Live>, OwnedPathReservation),
    WaitReleased(oneshot::Receiver<()>),
}

struct RpcInFlightGuard {
    server: Arc<Server>,
    client_id: u64,
    rpc_id: Id,
}

impl Drop for RpcInFlightGuard {
    fn drop(&mut self) {
        lock(&self.server.cancels).end_rpc(self.client_id, &self.rpc_id);
    }
}

struct Live {
    thread_id: ThreadId,
    visuals: Option<tiechui_session::SessionVisuals>,
    path: PathBuf,
    cwd: PathBuf,
    origin: Option<tiechui_session::SessionOrigin>,
    is_handoff: bool,
    runtime: String,
    external_id: Option<String>,
    history: Option<SessionHistory>,
    capabilities: RuntimeCapabilities,
    submissions: mpsc::Sender<Box<Submission>>,
    inbox: tiechui_core::SessionInbox,
    shutdown: CancellationToken,
    state: Arc<SessionState>,
    projection: Arc<Mutex<Projection>>,
    applied: Arc<Notify>,
    /// The epoch of the latest `ThreadStarted`.
    started: watch::Receiver<Option<SessionEpoch>>,
    pump: Mutex<Option<JoinHandle<()>>>,
    pump_exit: Mutex<Option<PumpExit>>,
    /// The configuration changed since the session started.
    stale: AtomicBool,
    clients: Mutex<SessionClients>,
    input_sync: tokio::sync::Mutex<()>,
    end_snapshots: Option<tiechui_runtime::SnapshotWaiter>,
    background_work: Option<tiechui_runtime::BackgroundWork>,
    bot_lease: Mutex<Option<Arc<dyn crate::bot::BotCredentialHandle>>>,
    task_lease: Mutex<Option<Arc<dyn crate::task_cli::TaskCredentialHandle>>>,
    mcp_lease: Mutex<Option<Arc<builtin_mcp::BuiltinMcpLease>>>,
    mcp_hot: Option<crate::prepare::McpHotReload>,
    subagents: Option<tiechui_module_subagents::SubagentsHandle>,
}

impl Live {
    fn permission_mode(&self) -> String {
        lock(&self.projection)
            .extension_data(tiechui_protocol::PERMISSION_MODE_EVENT)
            .and_then(Value::as_str)
            .unwrap_or("rules")
            .to_owned()
    }

    fn held_by(&self, client_id: u64) -> bool {
        !self.shutdown.is_cancelled() && lock(&self.clients).holders.contains(&client_id)
    }

    fn clients_for_reload(
        &self,
        initiator: Option<ClientRequest>,
    ) -> Result<SessionClients, rpc::Error> {
        let clients = lock(&self.clients);
        // Reload and runtime switches reattach their initiator by thread ID.
        if self.visuals.is_some()
            && initiator.is_some_and(|req| !clients.committed_holders.contains_key(&req.client_id))
        {
            return Err(invalid("session is not open on this connection"));
        }
        Ok(SessionClients {
            holders: clients.committed_holders.keys().copied().collect(),
            committed_holders: clients.committed_holders.clone(),
            pending_opens: HashMap::new(),
            input_blockers: clients.input_blockers.clone(),
            input_seqs: clients.input_seqs.clone(),
            effective_input_blocked: false,
            close_pending: clients.close_pending,
        })
    }

    fn has_background_work(&self) -> bool {
        self.background_work
            .as_ref()
            .is_some_and(tiechui_runtime::BackgroundWork::is_busy)
    }

    fn has_in_flight_end_snapshots(&self) -> bool {
        self.end_snapshots
            .as_ref()
            .is_some_and(tiechui_runtime::SnapshotWaiter::is_busy)
    }

    fn check_history_idle(&self) -> Result<(), rpc::Error> {
        if self.history.is_some() {
            check_switch_safety(self, SwitchTarget::Runtime).map_err(invalid)?;
        }
        Ok(())
    }

    async fn wait_for_end_snapshots(&self) {
        if let Some(waiter) = &self.end_snapshots {
            waiter.wait().await;
        }
    }

    fn revoke_bot_credential(&self) {
        if let Some(lease) = lock(&self.bot_lease).take() {
            lease.revoke();
        }
        if let Some(lease) = lock(&self.task_lease).take() {
            lease.revoke();
        }
        if let Some(lease) = lock(&self.mcp_lease).take() {
            lease.revoke();
        }
    }
}

#[cfg(test)]
impl Live {
    fn native_for_test(
        path: PathBuf,
        cwd: PathBuf,
        submissions: mpsc::Sender<Box<Submission>>,
        projection: Arc<Mutex<Projection>>,
        started: watch::Receiver<Option<SessionEpoch>>,
    ) -> Arc<Self> {
        Self::native_with_state_for_test(
            path,
            cwd,
            submissions,
            SessionState::empty(),
            projection,
            started,
        )
    }

    fn native_with_state_for_test(
        path: PathBuf,
        cwd: PathBuf,
        submissions: mpsc::Sender<Box<Submission>>,
        state: Arc<SessionState>,
        projection: Arc<Mutex<Projection>>,
        started: watch::Receiver<Option<SessionEpoch>>,
    ) -> Arc<Self> {
        let thread_id = lock(&projection)
            .snapshot()
            .first()
            .map(|e| e.thread_id.clone())
            .unwrap_or_else(|| ThreadId("t-test".into()));
        Arc::new(Self {
            thread_id,
            visuals: None,
            path,
            cwd,
            origin: None,
            is_handoff: false,
            runtime: tiechui_protocol::DEFAULT_RUNTIME.into(),
            external_id: None,
            history: None,
            capabilities: RuntimeCapabilities::native(),
            submissions,
            inbox: tiechui_core::SessionInbox::empty(),
            shutdown: CancellationToken::new(),
            state,
            projection,
            applied: Arc::new(Notify::new()),
            started,
            pump: Mutex::new(None),
            pump_exit: Mutex::new(None),
            stale: AtomicBool::new(false),
            clients: Mutex::default(),
            input_sync: tokio::sync::Mutex::new(()),
            end_snapshots: None,
            background_work: None,
            bot_lease: Mutex::new(None),
            task_lease: Mutex::new(None),
            mcp_lease: Mutex::new(None),
            mcp_hot: None,
            subagents: None,
        })
    }
}

struct Attached {
    handle: tiechui_core::SessionHandle,
    visuals: Option<tiechui_session::SessionVisuals>,
    id: String,
    cwd: PathBuf,
    path: PathBuf,
    origin: Option<tiechui_session::SessionOrigin>,
    runtime: String,
    external_id: Option<String>,
    history: Option<SessionHistory>,
    capabilities: RuntimeCapabilities,
    end_snapshots: Option<tiechui_runtime::SnapshotWaiter>,
    background_work: Option<tiechui_runtime::BackgroundWork>,
    bot_lease: Option<Arc<dyn crate::bot::BotCredentialHandle>>,
    task_lease: Option<Arc<dyn crate::task_cli::TaskCredentialHandle>>,
    mcp_lease: Option<Arc<builtin_mcp::BuiltinMcpLease>>,
    mcp_hot: Option<crate::prepare::McpHotReload>,
    subagents: Option<tiechui_module_subagents::SubagentsHandle>,
}

#[derive(Default)]
pub(in crate::app_server) struct SessionConfigParams {
    pub(in crate::app_server) model: Option<String>,
    pub(in crate::app_server) thinking: Option<tiechui_protocol::ThinkingLevel>,
    pub(in crate::app_server) runtime_options: Option<RuntimeOptions>,
    pub(in crate::app_server) mode: Option<String>,
}

struct Server {
    boot_id: String,
    next_session_instance: AtomicU64,
    home: PathBuf,
    usage: Arc<crate::usage::UsageService>,
    rt: Option<tokio::runtime::Handle>,
    runtimes: Arc<Registry>,
    runtime_models: runtime_models::RuntimeModelCache,
    runtime_limits: runtime_limits::RuntimeLimitsStore,
    client_limits: ClientLimits,
    clients: Arc<Mutex<HashMap<u64, ClientOut>>>,
    client_closes: Mutex<ClientCloseRegistry>,
    next_client: AtomicU64,
    sessions: Arc<Mutex<HashMap<ThreadId, Arc<Live>>>>,
    opening: Mutex<HashMap<PathBuf, Vec<OpenWaiter>>>,
    reloading: tokio::sync::Mutex<()>,
    mcp_lock: tokio::sync::Mutex<()>,
    config_gen: AtomicU64,
    claude_idle_compaction: watch::Sender<bool>,
    schedules: tiechui_module_loop::Schedules,
    next_submission: AtomicU64,
    /// Wakes the archiving of inactive sessions early.
    sweep: Notify,
    worktree_sweep: Notify,
    activity: Arc<Notify>,
    activity_seq: Arc<AtomicU64>,
    shutdown: CancellationToken,
    cancels: Mutex<textgen::CancelRegistry>,
    title_tasks: Mutex<Vec<JoinHandle<()>>>,
    retention_lock: tokio::sync::Mutex<()>,
    retention_coordinator: Arc<retention::LiveCoordinator>,
    retention_task: Mutex<Option<JoinHandle<()>>>,
    bot_sessions: Arc<bot_sessions::BotSessionHub>,
    task_sessions: Arc<task_sessions::TaskSessionHub>,
    orchestration: Arc<orchestration::SessionOrchestrationHub>,
    builtin_mcp: Arc<builtin_mcp::BuiltinMcpHub>,
    #[cfg(feature = "workspace")]
    bots_lock: tokio::sync::Mutex<()>,
    #[cfg(feature = "workspace")]
    bot_memory_sweep: Arc<Notify>,
    #[cfg(feature = "workspace")]
    bot_memory_in_flight: Mutex<HashSet<String>>,
    #[cfg(feature = "workspace")]
    bot_memory_last_attempt: Mutex<HashMap<String, u64>>,
    #[cfg(feature = "workspace")]
    bot_memory_task: Mutex<Option<JoinHandle<()>>>,
    #[cfg(feature = "workspace")]
    cleanup_lock: tokio::sync::Mutex<()>,
    #[cfg(feature = "workspace")]
    cleanup_gen: AtomicU64,
    #[cfg(feature = "workspace")]
    cleanup_status: Mutex<Option<tiechui_protocol::workspace::WorktreeCleanupStatus>>,
    #[cfg(feature = "workspace")]
    cleanup_task: Mutex<Option<JoinHandle<()>>>,
    #[cfg(feature = "workspace")]
    workspace: Arc<tiechui_workspace::Workspace>,
    #[cfg(feature = "workspace")]
    checkout_gate: tokio::sync::RwLock<()>,
}

pub(crate) async fn run(args: &clap::ArgMatches) -> i32 {
    if let Some(raw) = args.get_one::<String>("connect") {
        return connect_socket(&expand_socket_path(raw)).await;
    }
    if let Some(raw) = args.get_one::<String>("socket") {
        return serve_socket(&expand_socket_path(raw)).await;
    }
    serve_stdio().await
}

fn expand_socket_path(raw: &str) -> PathBuf {
    if let Some(rest) = raw.strip_prefix("~/")
        && let Some(home) = tiechui_config::user_home()
    {
        return home.join(rest);
    }
    PathBuf::from(raw)
}

async fn write_client_lines<W: AsyncWrite + Unpin>(
    server: Arc<Server>,
    client_id: u64,
    mut lines: ClientRx,
    mut writer: W,
) {
    while let Some(mut line) = lines.recv().await {
        line.push('\n');
        let failed = tokio::select! {
            biased;
            () = lines.cancelled() => true,
            res = async {
                writer.write_all(line.as_bytes()).await?;
                writer.flush().await
            } => res.is_err(),
        };
        if failed {
            lines.abort();
            server.remove_client(client_id);
            break;
        }
    }
    let _ = writer.shutdown().await;
}

async fn serve_stdio() -> i32 {
    let home = match locations(&Options::default()) {
        Ok((_, _, _, home)) => home,
        Err((code, message)) => {
            eprintln!("chui: {message}");
            return code;
        }
    };
    let server = Server::new(home);
    let (client_id, out, lines) = server.add_client();
    let writer = tokio::spawn(write_client_lines(
        server.clone(),
        client_id,
        lines,
        tokio::io::stdout(),
    ));
    let archiving = tokio::spawn(server.clone().archive_inactive());
    let code = read_client_lines(&server, client_id, &out, tokio::io::stdin()).await;
    server.remove_client(client_id);
    drop(out);
    server.shutdown_all().await;
    archiving.abort();
    writer.abort();
    code
}

async fn read_client_lines<R: AsyncRead + Unpin>(
    server: &Arc<Server>,
    client_id: u64,
    out: &ClientOut,
    reader: R,
) -> i32 {
    let mut reader = BufReader::new(reader);
    let mut line = Vec::new();
    loop {
        line.clear();
        let mut limited = (&mut reader).take(MAX_FRAME + 1);
        let read = tokio::select! {
            biased;
            () = out.cancelled() => break 1,
            res = limited.read_until(b'\n', &mut line) => res,
        };
        match read {
            Ok(0) => break 0,
            Ok(_) if line.len() as u64 > MAX_FRAME => {
                eprintln!("chui app-server: a message exceeds 16 MiB");
                break 1;
            }
            Ok(_) => {
                if !server.receive_line(client_id, out, &line).await {
                    break 1;
                }
            }
            Err(error) => {
                eprintln!("chui app-server: {error}");
                break 1;
            }
        }
    }
}

#[cfg(not(unix))]
async fn connect_socket(path: &Path) -> i32 {
    eprintln!(
        "chui app-server: {}: Unix domain sockets are not supported on this platform",
        path.display()
    );
    1
}

#[cfg(not(unix))]
async fn serve_socket(path: &Path) -> i32 {
    eprintln!(
        "chui app-server: {}: Unix domain sockets are not supported on this platform",
        path.display()
    );
    1
}

#[cfg(unix)]
async fn connect_socket(path: &Path) -> i32 {
    let stream = match tokio::net::UnixStream::connect(path).await {
        Ok(stream) => stream,
        Err(error) => {
            eprintln!("chui app-server: {}: {error}", path.display());
            return 1;
        }
    };
    let (mut sock_read, mut sock_write) = stream.into_split();
    let stdin_failed = Arc::new(AtomicBool::new(false));
    let stdin_failed_writer = stdin_failed.clone();
    let to_sock = tokio::spawn(async move {
        let mut stdin = tokio::io::stdin();
        let mut buf = [0u8; 16384];
        loop {
            match stdin.read(&mut buf).await {
                Ok(0) => break,
                Ok(n) => {
                    if sock_write.write_all(&buf[..n]).await.is_err()
                        || sock_write.flush().await.is_err()
                    {
                        break;
                    }
                }
                Err(error) => {
                    eprintln!("chui app-server: {error}");
                    stdin_failed_writer.store(true, Ordering::Relaxed);
                    break;
                }
            }
        }
        let _ = sock_write.shutdown().await;
    });

    let mut stdout = tokio::io::stdout();
    let mut buf = [0u8; 16384];
    let mut code = 0;
    loop {
        match sock_read.read(&mut buf).await {
            Ok(0) => break,
            Ok(n) => {
                if stdout.write_all(&buf[..n]).await.is_err() || stdout.flush().await.is_err() {
                    break;
                }
            }
            Err(error) => {
                eprintln!("chui app-server: {}: {error}", path.display());
                code = 1;
                break;
            }
        }
    }
    to_sock.abort();
    if code == 0 && stdin_failed.load(Ordering::Relaxed) {
        1
    } else {
        code
    }
}

#[cfg(unix)]
async fn serve_socket(path: &Path) -> i32 {
    use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt};

    let home = match locations(&Options::default()) {
        Ok((_, _, _, home)) => home,
        Err((code, message)) => {
            eprintln!("chui: {message}");
            return code;
        }
    };
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
        && !parent.exists()
        && let Err(error) = std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)
    {
        eprintln!("chui app-server: {}: {error}", parent.display());
        return 1;
    }

    if tokio::net::UnixStream::connect(path).await.is_ok() {
        return 0;
    }
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        if !meta.file_type().is_socket() {
            eprintln!(
                "chui app-server: {}: file exists and is not a socket",
                path.display()
            );
            return 1;
        }
        if let Err(error) = std::fs::remove_file(path)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            eprintln!("chui app-server: {}: {error}", path.display());
            return 1;
        }
    }

    let listener = match tokio::net::UnixListener::bind(path) {
        Ok(listener) => listener,
        Err(error) if error.kind() == std::io::ErrorKind::AddrInUse => {
            tokio::time::sleep(Duration::from_millis(25)).await;
            if tokio::net::UnixStream::connect(path).await.is_ok() {
                return 0;
            }
            eprintln!("chui app-server: {}: {error}", path.display());
            return 1;
        }
        Err(error) => {
            eprintln!("chui app-server: {}: {error}", path.display());
            return 1;
        }
    };
    if let Err(error) = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)) {
        let _ = std::fs::remove_file(path);
        eprintln!("chui app-server: {}: {error}", path.display());
        return 1;
    }
    let bound_id = std::fs::symlink_metadata(path)
        .ok()
        .map(|meta| (meta.dev(), meta.ino()));

    let idle_timeout = std::env::var("CHUI_DAEMON_IDLE_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .map_or(DEFAULT_DAEMON_IDLE, Duration::from_millis);
    let server = Server::new(home);
    let archiving = tokio::spawn(server.clone().archive_inactive());
    let mut sigterm =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
    let mut idle_state: Option<(u64, tokio::time::Instant)> = None;

    loop {
        let notified = server.activity.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();

        let seq_now = server.activity_seq.load(Ordering::Acquire);
        if server.is_idle() {
            match idle_state {
                Some((armed_seq, _)) if armed_seq == seq_now => {}
                _ => {
                    idle_state = Some((seq_now, tokio::time::Instant::now() + idle_timeout));
                }
            }
        } else {
            idle_state = None;
        }

        tokio::select! {
            accepted = listener.accept() => {
                match accepted {
                    Ok((stream, _)) => {
                        idle_state = None;
                        let (client_id, out, lines) = server.add_client();
                        let (read_half, write_half) = stream.into_split();
                        let writer = tokio::spawn(write_client_lines(
                            server.clone(),
                            client_id,
                            lines,
                            write_half,
                        ));
                        let server_reader = server.clone();
                        tokio::spawn(async move {
                            let _ =
                                read_client_lines(&server_reader, client_id, &out, read_half).await;
                            server_reader.remove_client(client_id);
                            drop(out);
                            let _ = writer.await;
                            server_reader.touch();
                        });
                    }
                    Err(error) => {
                        eprintln!("chui app-server: accept: {error}");
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                }
            }
            () = &mut notified => {}
            () = async {
                match idle_state {
                    Some((_, deadline)) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending::<()>().await,
                }
            } => {
                if server.is_idle()
                    && idle_state.is_some_and(|(armed_seq, _)| {
                        armed_seq == server.activity_seq.load(Ordering::Acquire)
                    })
                {
                    break;
                }
            }
            _ = tokio::signal::ctrl_c() => break,
            _ = async {
                match sigterm.as_mut() {
                    Some(sig) => {
                        let _ = sig.recv().await;
                    }
                    None => std::future::pending::<()>().await,
                }
            } => break,
        }
    }

    if let Some(expected) = bound_id
        && let Ok(meta) = std::fs::symlink_metadata(path)
        && (meta.dev(), meta.ino()) == expected
    {
        let _ = std::fs::remove_file(path);
    }
    server.shutdown_all().await;
    archiving.abort();
    0
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

fn failure(code: i64, message: impl ToString) -> rpc::Error {
    rpc::Error {
        code,
        message: message.to_string(),
        data: None,
    }
}

fn unsupported(runtime: &str, feature: &str) -> rpc::Error {
    rpc::Error {
        code: RUNTIME_UNSUPPORTED_CODE,
        message: format!("runtime {runtime} does not support {feature}"),
        data: serde_json::to_value(RuntimeUnsupported {
            runtime: runtime.to_owned(),
            feature: feature.to_owned(),
        })
        .ok(),
    }
}

fn server_capabilities() -> Vec<String> {
    if cfg!(feature = "workspace") {
        vec!["workspace".into()]
    } else {
        vec![]
    }
}

fn protocol_incompatible(info: ProtocolIncompatible) -> rpc::Error {
    let message = match info.reason {
        ProtocolIncompatibleReason::ClientTooOld => format!(
            "client protocol version {} is older than server minimum compatible version {}",
            info.client_protocol_version, info.server_min_compatible_version
        ),
        ProtocolIncompatibleReason::ServerTooOld => format!(
            "server protocol version {} is older than client minimum compatible version {}",
            info.server_protocol_version, info.client_min_compatible_version
        ),
    };
    rpc::Error {
        code: PROTOCOL_INCOMPATIBLE_CODE,
        message,
        data: serde_json::to_value(info).ok(),
    }
}

fn invalid(message: impl ToString) -> rpc::Error {
    failure(-32602, message)
}

fn internal(message: impl ToString) -> rpc::Error {
    failure(-32000, message)
}

fn parse<T: DeserializeOwned>(params: Value) -> Result<T, rpc::Error> {
    serde_json::from_value(params).map_err(invalid)
}

fn value(result: impl Serialize) -> Reply {
    serde_json::to_value(result).map_err(internal)
}

fn notification_line(method: &str, params: impl Serialize) -> String {
    json!({ "jsonrpc": "2.0", "method": method, "params": params }).to_string()
}

fn enqueue_reply(out: &ClientOut, id: Id, reply: Reply) -> bool {
    let message = match reply {
        Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
        Err(error) => json!({ "jsonrpc": "2.0", "id": id, "error": error }),
    };
    out.try_send(message.to_string())
}

fn session_event_notification_line(seq: u64, event_json: &str) -> String {
    format!(
        r#"{{"jsonrpc":"2.0","method":"session/event","params":{{"seq":{seq},"event":{event_json}}}}}"#
    )
}

#[derive(Serialize)]
struct SnapshotEnvelope<'a> {
    thread_id: &'a ThreadId,
    inline_visuals: bool,
    path: String,
    cwd: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    worktree: Option<SessionWorktree>,
    seq: u64,
    mode: ResumeMode,
    resume_token: String,
    runtime: &'a str,
    capabilities: RuntimeCapabilities,
    #[serde(skip_serializing_if = "Option::is_none")]
    runtime_options: Option<&'a RuntimeOptions>,
    items_revision: u64,
}

fn build_delta_reply_line(
    id: &Id,
    live: &Live,
    projection: &Projection,
    worktree: Option<SessionWorktree>,
    seq: u64,
    delta_events: &[String],
) -> Result<String, rpc::Error> {
    let header = SnapshotEnvelope {
        thread_id: &live.thread_id,
        inline_visuals: live.visuals.is_some(),
        path: live.path.display().to_string(),
        cwd: live.cwd.display().to_string(),
        worktree,
        seq,
        mode: ResumeMode::Delta,
        resume_token: projection.resume_token(),
        runtime: &live.runtime,
        capabilities: live.capabilities,
        runtime_options: projection.runtime_options(),
        items_revision: projection.items_revision,
    };
    let id_json = serde_json::to_string(id).map_err(internal)?;
    let header_json = serde_json::to_string(&header).map_err(internal)?;
    let prefix = header_json
        .strip_suffix('}')
        .ok_or_else(|| internal("invalid snapshot envelope json"))?;
    let events_bytes: usize = delta_events.iter().map(|s| s.len() + 1).sum();
    let mut line = String::with_capacity(prefix.len() + id_json.len() + events_bytes + 48);
    line.push_str(r#"{"jsonrpc":"2.0","id":"#);
    line.push_str(&id_json);
    line.push_str(r#","result":"#);
    line.push_str(prefix);
    line.push_str(r#","events":["#);
    for (idx, ev) in delta_events.iter().enumerate() {
        if idx > 0 {
            line.push(',');
        }
        line.push_str(ev);
    }
    line.push_str("]}}");
    Ok(line)
}

fn build_snapshot_reply(
    live: &Live,
    projection: &mut Projection,
    worktree: Option<SessionWorktree>,
    options: projection::SnapshotOptions,
) -> Reply {
    let events = projection.snapshot_with_options(options);
    let Some(first) = events.first() else {
        return Err(internal("session has not started"));
    };
    value(Snapshot {
        thread_id: first.thread_id.clone(),
        inline_visuals: live.visuals.is_some(),
        path: live.path.display().to_string(),
        cwd: live.cwd.display().to_string(),
        worktree,
        seq: projection.seq,
        events,
        mode: Some(ResumeMode::Full),
        resume_token: Some(projection.resume_token()),
        runtime: Some(live.runtime.clone()),
        capabilities: Some(live.capabilities),
        runtime_options: projection.runtime_options().cloned(),
        items_revision: Some(projection.items_revision),
    })
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce(&CancellationToken) -> Result<T, String> + Send + 'static,
) -> Result<T, rpc::Error> {
    tokio::task::spawn_blocking(move || work(&CancellationToken::new()))
        .await
        .map_err(internal)?
        .map_err(internal)
}

fn validate_option_capabilities(
    runtime: &str,
    caps: RuntimeCapabilities,
    thinking: Option<tiechui_protocol::ThinkingLevel>,
    options: Option<&RuntimeOptions>,
) -> Result<(), rpc::Error> {
    if thinking.is_some() && !caps.thinking {
        return Err(unsupported(runtime, "set_thinking"));
    }
    if options.is_some() && !caps.runtime_options {
        return Err(unsupported(runtime, "set_runtime_options"));
    }
    Ok(())
}

async fn wait_projection(
    live: &Live,
    mut ready: impl FnMut(&Projection) -> bool,
) -> Result<(), rpc::Error> {
    loop {
        let notified = live.applied.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if ready(&lock(&live.projection)) {
            return Ok(());
        }
        if live.shutdown.is_cancelled() {
            return Err(internal("session ended"));
        }
        tokio::select! {
            biased;
            _ = live.shutdown.cancelled() => return Err(internal("session ended")),
            () = &mut notified => {}
        }
    }
}

async fn wait_background_work_idle(rx: &mut Option<watch::Receiver<bool>>) {
    let Some(rx) = rx.as_mut() else {
        std::future::pending::<()>().await;
        return;
    };
    loop {
        if rx.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
        if !*rx.borrow_and_update() {
            return;
        }
    }
}

async fn shutdown_live(live: Arc<Live>) {
    live.revoke_bot_credential();
    live.shutdown.cancel();
    live.applied.notify_waiters();
    let pump = lock(&live.pump).take();
    if let Some(pump) = pump {
        let _ = pump.await;
    }
}

impl Server {
    fn new(home: PathBuf) -> Arc<Self> {
        Self::with_limits(home, ClientLimits::default())
    }

    fn with_limits(home: PathBuf, client_limits: ClientLimits) -> Arc<Self> {
        let usage = Arc::new(crate::usage::UsageService::new(
            crate::usage::UsageScanPaths::from_home(home.clone()),
        ));
        let runtimes = Arc::new(Registry::builtin(tiechui_runtime::Launch::from_env()));
        Self::with_limits_and_usage(home, client_limits, usage, runtimes)
    }

    #[cfg(test)]
    fn with_usage(home: PathBuf, usage: Arc<crate::usage::UsageService>) -> Arc<Self> {
        let runtimes = Arc::new(Registry::builtin(tiechui_runtime::Launch::from_env()));
        Self::with_limits_and_usage(home, ClientLimits::default(), usage, runtimes)
    }

    #[cfg(test)]
    pub(super) fn with_runtimes(home: PathBuf, runtimes: Arc<Registry>) -> Arc<Self> {
        let usage = Arc::new(crate::usage::UsageService::new(
            crate::usage::UsageScanPaths::from_home(home.clone()),
        ));
        Self::with_limits_and_usage(home, ClientLimits::default(), usage, runtimes)
    }

    fn with_limits_and_usage(
        home: PathBuf,
        client_limits: ClientLimits,
        usage: Arc<crate::usage::UsageService>,
        runtimes: Arc<Registry>,
    ) -> Arc<Self> {
        let rt = tokio::runtime::Handle::try_current().ok();
        let clients = Arc::new(Mutex::new(HashMap::<u64, ClientOut>::new()));
        let activity = Arc::new(Notify::new());
        let activity_seq = Arc::new(AtomicU64::new(0));
        let claude_idle_compaction = crate::setup::user_config(&home.join("config.toml"))
            .is_ok_and(|config| config.claude.idle_compaction);
        let server = Arc::new_cyclic(|weak: &std::sync::Weak<Self>| {
            let bot_sessions = bot_sessions::BotSessionHub::new(home.clone(), weak.clone());
            let task_sessions = task_sessions::TaskSessionHub::new(home.clone(), weak.clone());
            let orchestration = orchestration::SessionOrchestrationHub::new(weak.clone());
            let builtin_mcp = builtin_mcp::BuiltinMcpHub::new(home.clone(), weak.clone());
            #[cfg(feature = "workspace")]
            let workspace = {
                let ws_server = weak.clone();
                let ws_activity = activity.clone();
                let ws_seq = activity_seq.clone();
                workspace::new(
                    home.clone(),
                    Arc::new(move |method, params| {
                        let line = notification_line(method, params);
                        if let Some(server) = ws_server.upgrade() {
                            server.broadcast_line(&line);
                        }
                        if matches!(method, "terminal/output" | "terminal/exit") {
                            ws_seq.fetch_add(1, Ordering::Release);
                            ws_activity.notify_one();
                        }
                    }),
                )
            };
            let sessions = Arc::new(Mutex::default());
            let retention_coordinator = Arc::new(retention::LiveCoordinator::new(sessions.clone()));
            Self {
                boot_id: random_boot_id(),
                next_session_instance: AtomicU64::new(1),
                runtimes: runtimes.clone(),
                runtime_models: runtime_models::RuntimeModelCache::default(),
                runtime_limits: runtime_limits::RuntimeLimitsStore::default(),
                home,
                usage,
                rt,
                client_limits,
                clients,
                client_closes: Mutex::default(),
                next_client: AtomicU64::new(1),
                sessions,
                opening: Mutex::default(),
                reloading: tokio::sync::Mutex::new(()),
                mcp_lock: tokio::sync::Mutex::new(()),
                config_gen: AtomicU64::new(0),
                claude_idle_compaction: watch::channel(claude_idle_compaction).0,
                schedules: Default::default(),
                next_submission: AtomicU64::new(1),
                sweep: Notify::new(),
                worktree_sweep: Notify::new(),
                activity,
                activity_seq,
                shutdown: CancellationToken::new(),
                cancels: Mutex::default(),
                title_tasks: Mutex::default(),
                retention_lock: tokio::sync::Mutex::new(()),
                retention_coordinator,
                retention_task: Mutex::default(),
                bot_sessions,
                task_sessions,
                orchestration,
                builtin_mcp,
                #[cfg(feature = "workspace")]
                bots_lock: tokio::sync::Mutex::new(()),
                #[cfg(feature = "workspace")]
                bot_memory_sweep: Arc::new(Notify::new()),
                #[cfg(feature = "workspace")]
                bot_memory_in_flight: Mutex::default(),
                #[cfg(feature = "workspace")]
                bot_memory_last_attempt: Mutex::default(),
                #[cfg(feature = "workspace")]
                bot_memory_task: Mutex::default(),
                #[cfg(feature = "workspace")]
                cleanup_lock: tokio::sync::Mutex::new(()),
                #[cfg(feature = "workspace")]
                cleanup_gen: AtomicU64::new(0),
                #[cfg(feature = "workspace")]
                cleanup_status: Mutex::default(),
                #[cfg(feature = "workspace")]
                cleanup_task: Mutex::default(),
                #[cfg(feature = "workspace")]
                workspace,
                #[cfg(feature = "workspace")]
                checkout_gate: tokio::sync::RwLock::new(()),
            }
        });
        #[cfg(feature = "workspace")]
        init_startup_bot_grants(&server.home);
        server.spawn_retention_sweep();
        server.spawn_replay_prune();
        #[cfg(feature = "workspace")]
        server.spawn_worktree_cleanup();
        #[cfg(feature = "workspace")]
        bot_memory::spawn_sweep(&server);
        server
    }

    fn spawn_replay_prune(self: &Arc<Self>) {
        let Some(rt) = self.runtime_handle() else {
            return;
        };
        let weak = Arc::downgrade(self);
        let shutdown = self.shutdown.clone();
        rt.spawn(async move {
            let mut ticker = tokio::time::interval(REPLAY_PRUNE_INTERVAL);
            ticker.tick().await;
            loop {
                tokio::select! {
                    () = shutdown.cancelled() => break,
                    _ = ticker.tick() => {
                        let Some(server) = weak.upgrade() else {
                            break;
                        };
                        let now = Instant::now();
                        let lives: Vec<Arc<Live>> =
                            lock(&server.sessions).values().cloned().collect();
                        for live in lives {
                            lock(&live.projection).prune_expired_replay(now);
                        }
                    }
                }
            }
        });
    }

    fn touch(&self) {
        self.activity_seq.fetch_add(1, Ordering::Release);
        self.activity.notify_one();
    }

    fn add_client(&self) -> (u64, ClientOut, ClientRx) {
        self.add_client_with_limits(self.client_limits)
    }

    fn add_client_with_limits(&self, limits: ClientLimits) -> (u64, ClientOut, ClientRx) {
        let id = self.next_client.fetch_add(1, Ordering::Relaxed);
        let (out, lines) = client::channel(limits);
        lock(&self.clients).insert(id, out.clone());
        self.touch();
        (id, out, lines)
    }

    fn runtime_handle(&self) -> Option<tokio::runtime::Handle> {
        self.rt
            .clone()
            .or_else(|| tokio::runtime::Handle::try_current().ok())
    }

    fn remove_client(self: &Arc<Self>, id: u64) {
        let removed = lock(&self.clients).remove(&id);
        if removed.is_none() {
            return;
        }
        drop(removed);
        lock(&self.client_closes).remove_client(id);
        lock(&self.cancels).remove_client(id);
        #[cfg(feature = "workspace")]
        self.workspace.remove_client(id);
        let DetachedSessions {
            to_shutdown,
            deferred_close,
            to_sync,
        } = self.detach_client_sessions(id);
        if let Some(rt) = self.runtime_handle() {
            for (live, reservation) in to_shutdown {
                self.orchestration.notices.recheck_origin(&live);
                rt.spawn(async move {
                    shutdown_live(live).await;
                    drop(reservation);
                });
            }
            for (thread, live, rx) in deferred_close {
                let server = self.clone();
                rt.spawn(async move {
                    let _ = rx.await;
                    server.close_deferred_detached(thread, live).await;
                });
            }
            for (thread, live) in to_sync {
                let server = self.clone();
                rt.spawn(async move {
                    let _ = server.sync_input_state(&thread, &live).await;
                });
            }
        }
        self.touch();
    }

    fn detach_client_sessions(self: &Arc<Self>, id: u64) -> DetachedSessions {
        let mut opening = lock(&self.opening);
        let mut sessions = lock(&self.sessions);
        let mut close_threads = Vec::new();
        let mut to_sync = Vec::new();
        for (thread, live) in sessions.iter() {
            let busy = self.is_close_blocked(thread, live, &sessions);
            let (should_close, needs_sync) = lock(&live.clients).detach_disconnected(id, busy);
            if should_close {
                close_threads.push((thread.clone(), live.clone()));
            } else if needs_sync {
                to_sync.push((thread.clone(), live.clone()));
            }
        }
        let mut to_shutdown = Vec::with_capacity(close_threads.len());
        let mut deferred_close = Vec::new();
        for (thread, live) in close_threads {
            let path = live.path.clone();
            match self.take_session_reserved(&mut opening, &mut sessions, &thread, path) {
                Err(rx) => deferred_close.push((thread, live, rx)),
                Ok(Some((reservation, removed))) => {
                    removed.revoke_bot_credential();
                    removed.shutdown.cancel();
                    removed.applied.notify_waiters();
                    to_shutdown.push((removed, reservation.into_owned(self.clone())));
                }
                Ok(None) => {}
            }
        }
        DetachedSessions {
            to_shutdown,
            deferred_close,
            to_sync,
        }
    }

    fn try_take_deferred_detached(
        &self,
        thread: &ThreadId,
        live: &Arc<Live>,
    ) -> Result<Option<(PathReservation<'_>, Arc<Live>)>, oneshot::Receiver<()>> {
        let mut opening = lock(&self.opening);
        let mut sessions = lock(&self.sessions);
        let still_idle_pending = sessions
            .get(thread)
            .is_some_and(|cur| Arc::ptr_eq(cur, live))
            && !live.shutdown.is_cancelled()
            && !self.is_close_blocked(thread, live, &sessions)
            && {
                let clients = lock(&live.clients);
                clients.has_no_holders() && clients.close_pending
            };
        if !still_idle_pending {
            return Ok(None);
        }
        self.take_session_reserved(&mut opening, &mut sessions, thread, live.path.clone())
    }

    async fn close_deferred_detached(&self, thread: ThreadId, live: Arc<Live>) {
        loop {
            match self.try_take_deferred_detached(&thread, &live) {
                Err(rx) => {
                    let _ = rx.await;
                }
                Ok(Some((_reservation, removed))) => {
                    shutdown_live(removed.clone()).await;
                    self.orchestration.notices.recheck_origin(&removed);
                    return;
                }
                Ok(None) => return,
            }
        }
    }

    fn enqueue_broadcast(&self, line: &str) -> Vec<u64> {
        let clients = lock(&self.clients);
        clients
            .iter()
            .filter_map(|(&id, out)| (!out.try_send(line.to_owned())).then_some(id))
            .collect()
    }

    fn remove_clients(self: &Arc<Self>, dropped: Vec<u64>) {
        for id in dropped {
            self.remove_client(id);
        }
    }

    fn broadcast_line(self: &Arc<Self>, line: &str) {
        let dropped = self.enqueue_broadcast(line);
        self.remove_clients(dropped);
    }

    fn respond(self: &Arc<Self>, client_id: u64, out: &ClientOut, id: Id, reply: Reply) {
        if !enqueue_reply(out, id, reply) {
            self.remove_client(client_id);
        }
    }

    fn busy_sessions(&self) -> usize {
        lock(&self.sessions)
            .values()
            .filter(|live| is_session_busy_or_waiting(live))
            .count()
    }

    fn alive_terminals(&self) -> usize {
        #[cfg(feature = "workspace")]
        {
            self.workspace.alive_terminals()
        }
        #[cfg(not(feature = "workspace"))]
        {
            0
        }
    }

    fn daemon_status(&self) -> DaemonStatus {
        let connected_clients = lock(&self.clients).len();
        let busy_sessions = self.busy_sessions();
        let alive_terminals = self.alive_terminals();
        DaemonStatus {
            pid: std::process::id(),
            server_version: env!("CARGO_PKG_VERSION").into(),
            protocol_version: APP_PROTOCOL_VERSION,
            connected_clients,
            busy_sessions,
            alive_terminals,
        }
    }

    #[cfg(unix)]
    fn is_idle(&self) -> bool {
        let has_clients = !lock(&self.clients).is_empty();
        !has_clients && self.busy_sessions() == 0 && self.alive_terminals() == 0
    }

    async fn drain_title_tasks(&self) {
        loop {
            let batch: Vec<_> = std::mem::take(&mut *lock(&self.title_tasks));
            if batch.is_empty() {
                break;
            }
            for handle in batch {
                let _ = handle.await;
            }
        }
    }

    async fn shutdown_all(&self) {
        self.shutdown.cancel();
        let retention = lock(&self.retention_task).take();
        if let Some(handle) = retention {
            let _ = handle.await;
        }
        #[cfg(feature = "workspace")]
        {
            let cleanup = lock(&self.cleanup_task).take();
            if let Some(handle) = cleanup {
                let _ = handle.await;
            }
            let memory_sweep = lock(&self.bot_memory_task).take();
            if let Some(handle) = memory_sweep {
                let _ = handle.await;
            }
        }
        loop {
            let open: Vec<_> = lock(&self.sessions).keys().cloned().collect();
            if open.is_empty() {
                break;
            }
            for thread in open {
                self.force_close(&thread).await;
            }
        }
        self.drain_opening_reservations().await;
        self.bot_sessions.shutdown();
        self.task_sessions.shutdown();
        self.builtin_mcp.shutdown();
        self.drain_title_tasks().await;
        #[cfg(feature = "workspace")]
        self.workspace.close();
    }

    async fn drain_opening_reservations(&self) {
        loop {
            let waiter = {
                let mut opening = lock(&self.opening);
                opening.values_mut().next().map(push_released_waiter)
            };
            match waiter {
                Some(rx) => {
                    let _ = rx.await;
                }
                None => return,
            }
        }
    }

    fn notify(self: &Arc<Self>, method: &str, params: impl Serialize) {
        let line = notification_line(method, params);
        self.broadcast_line(&line);
    }

    async fn receive_line(self: &Arc<Self>, client_id: u64, out: &ClientOut, line: &[u8]) -> bool {
        self.touch();
        let Some(request) = self.parse_incoming_request(client_id, out, line) else {
            return !out.is_disconnected();
        };
        let permit = tokio::select! {
            biased;
            () = out.cancelled() => return false,
            acquired = out.inflight().clone().acquire_owned() => match acquired {
                Ok(permit) => permit,
                Err(_) => return false,
            },
        };
        self.spawn_request(client_id, out, request, Some(permit));
        !out.is_disconnected()
    }

    #[cfg(test)]
    fn receive(self: &Arc<Self>, client_id: u64, out: &ClientOut, line: &[u8]) {
        self.touch();
        if let Some(request) = self.parse_incoming_request(client_id, out, line) {
            let permit = out.inflight().clone().try_acquire_owned().ok();
            self.spawn_request(client_id, out, request, permit);
        }
    }

    fn parse_incoming_request(
        self: &Arc<Self>,
        client_id: u64,
        out: &ClientOut,
        line: &[u8],
    ) -> Option<rpc::Request> {
        match serde_json::from_slice::<JsonRpcMessage>(line) {
            Ok(JsonRpcMessage::Request(request)) => Some(request),
            Ok(JsonRpcMessage::Notification(note)) if note.method == "$/cancelRequest" => {
                textgen::maybe_cancel_notification(self, client_id, note.params.map(|p| json!(p)));
                None
            }
            Ok(_) => None,
            Err(error) => {
                self.respond(client_id, out, Id::Null, Err(failure(-32700, error)));
                None
            }
        }
    }

    fn spawn_request(
        self: &Arc<Self>,
        client_id: u64,
        out: &ClientOut,
        request: rpc::Request,
        permit: Option<tokio::sync::OwnedSemaphorePermit>,
    ) {
        let inbound_seq = out.next_inbound_seq();
        lock(&self.cancels).begin_rpc(client_id, &request.id);
        let server = self.clone();
        let out = out.clone();
        let params = request.params.map_or(Value::Null, |params| json!(params));
        tokio::spawn(async move {
            let _permit = permit;
            let cancel_guard = RpcInFlightGuard {
                server: server.clone(),
                client_id,
                rpc_id: request.id.clone(),
            };
            server
                .dispatch(
                    client_id,
                    inbound_seq,
                    &out,
                    request.id,
                    &request.method,
                    params,
                )
                .await;
            drop(cancel_guard);
            server.touch();
        });
    }

    async fn dispatch(
        self: &Arc<Self>,
        client_id: u64,
        inbound_seq: u64,
        out: &ClientOut,
        id: Id,
        method: &str,
        params: Value,
    ) {
        if let Err(error) = self.gate(method, &params) {
            self.respond(client_id, out, id, Err(error));
            return;
        }
        if method == "session/open" {
            let parsed: SessionOpenParams = match parse(params) {
                Ok(p) => p,
                Err(error) => {
                    self.respond(client_id, out, id, Err(error));
                    return;
                }
            };
            let resume = parsed.resume_token.clone().zip(parsed.since_seq);
            let options = projection::SnapshotOptions {
                defer_outputs: parsed.defer_outputs,
                defer_images: parsed.defer_images,
            };
            let opened = self
                .open_session_snapshot_seq(client_id, inbound_seq, parsed)
                .await;
            self.respond_opened_snapshot(client_id, out, id, opened, resume, options)
                .await;
            return;
        }
        if matches!(
            method,
            "session/fork" | "session/reload" | "session/snapshot"
        ) {
            let (opened, options) = self
                .open_snapshot(client_id, inbound_seq, method, params)
                .await;
            self.respond_opened_snapshot(client_id, out, id, opened, None, options)
                .await;
            return;
        }
        #[cfg(feature = "workspace")]
        if method == "terminal/attach" {
            workspace::respond_terminal_attach(self, client_id, out, id, params);
            return;
        }
        let reply = self
            .dispatch_routed(client_id, inbound_seq, &id, method, params)
            .await;
        self.respond(client_id, out, id, reply);
    }

    async fn dispatch_routed(
        self: &Arc<Self>,
        client_id: u64,
        inbound_seq: u64,
        id: &Id,
        method: &str,
        params: Value,
    ) -> Reply {
        match method {
            "initialize" => self.initialize(params),
            "daemon/status" => value(self.daemon_status()),
            "trust" => self.trust(params).await,
            _ if method.starts_with("runtimes/") => self.dispatch_runtimes(method, params).await,
            _ if method.starts_with("session/") || turns::handles(method) => {
                self.dispatch_session(client_id, inbound_seq, id, method, params)
                    .await
            }
            _ => self.dispatch_module(client_id, id, method, params).await,
        }
    }

    async fn dispatch_runtimes(self: &Arc<Self>, method: &str, params: Value) -> Reply {
        match method {
            "runtimes/list" => value(self.runtimes.list().await),
            "runtimes/models" => self.runtime_models(params).await,
            "runtimes/limits" => self.runtime_limits(params).await,
            _ => Err(failure(-32601, format!("unknown method {method}"))),
        }
    }

    async fn respond_opened_snapshot(
        self: &Arc<Self>,
        client_id: u64,
        out: &ClientOut,
        id: Id,
        opened: Result<(Arc<Live>, bool), rpc::Error>,
        resume: Option<(String, u64)>,
        options: projection::SnapshotOptions,
    ) {
        match opened {
            Ok((live, changed)) => {
                self.prewarm_deferred_payloads(&live, options).await;
                if self.snapshot(client_id, out, id, &live, resume, options) && changed {
                    self.notify("sessions/changed", Value::Null);
                }
            }
            Err(error) => self.respond(client_id, out, id, Err(error)),
        }
    }

    async fn prewarm_deferred_payloads(&self, live: &Live, options: projection::SnapshotOptions) {
        if !options.defer_outputs && !options.defer_images {
            return;
        }
        let batch = lock(&live.projection).collect_uncached_deferred_payloads(options);
        if batch.is_empty() {
            return;
        }
        if let Ok(computed) = tokio::task::spawn_blocking(move || batch.compute()).await {
            lock(&live.projection).install_deferred_payloads(computed);
        }
    }

    #[cfg(test)]
    fn attach_holder(&self, live: &Live, client_id: u64) {
        let connected = lock(&self.clients);
        if !connected.contains_key(&client_id) {
            return;
        }
        let mut clients = lock(&live.clients);
        clients.holders.insert(client_id);
        clients.committed_holders.entry(client_id).or_insert(0);
        clients.close_pending = false;
    }

    #[cfg(test)]
    async fn open_session_snapshot(
        self: &Arc<Self>,
        client_id: u64,
        params: SessionOpenParams,
    ) -> Result<(Arc<Live>, bool), rpc::Error> {
        let inbound_seq = lock(&self.clients)
            .get(&client_id)
            .map_or(0, ClientOut::next_inbound_seq);
        self.open_session_snapshot_seq(client_id, inbound_seq, params)
            .await
    }

    async fn open_session_snapshot_seq(
        self: &Arc<Self>,
        client_id: u64,
        inbound_seq: u64,
        params: SessionOpenParams,
    ) -> Result<(Arc<Live>, bool), rpc::Error> {
        let config = SessionConfigParams {
            model: params.model,
            thinking: params.thinking,
            runtime_options: params.runtime_options,
            mode: params.mode,
        };
        let req = ClientRequest {
            client_id,
            seq: inbound_seq,
        };
        let lease = match (params.path, params.cwd) {
            (Some(path), None) => self.open_existing(req, path.into(), config).await?,
            (None, Some(cwd)) => {
                let (thread, live) = self
                    .start_new(
                        requested_runtime(params.runtime.as_deref()),
                        cwd.into(),
                        config,
                        params.inline_visuals,
                        None,
                        AttachHolder::Open(req),
                    )
                    .await?;
                HolderLease {
                    thread,
                    live,
                    client_id,
                    open_seq: inbound_seq,
                    prev_close_pending: false,
                    started_here: true,
                    pending: false,
                }
            }
            _ => return Err(invalid("give exactly one of path and cwd")),
        };
        let live = self.finalize_holder_lease(client_id, lease).await?;
        Ok((live, false))
    }

    async fn open_snapshot(
        self: &Arc<Self>,
        client_id: u64,
        inbound_seq: u64,
        method: &str,
        params: Value,
    ) -> (
        Result<(Arc<Live>, bool), rpc::Error>,
        projection::SnapshotOptions,
    ) {
        match method {
            "session/snapshot" | "session/reload" => {
                let p: ThreadParams = match parse(params) {
                    Ok(p) => p,
                    Err(err) => return (Err(err), Default::default()),
                };
                let opts = projection::SnapshotOptions {
                    defer_outputs: p.defer_outputs,
                    defer_images: p.defer_images,
                };
                let live = if method == "session/reload" {
                    self.reload_for(
                        &p.thread_id,
                        Some(ClientRequest {
                            client_id,
                            seq: inbound_seq,
                        }),
                    )
                    .await
                } else {
                    self.live(&p.thread_id)
                };
                (live.map(|live| (live, false)), opts)
            }
            _ => {
                let opened = match self.fork(client_id, inbound_seq, params).await {
                    Ok(lease) => self
                        .finalize_holder_lease(client_id, lease)
                        .await
                        .map(|live| (live, false)),
                    Err(err) => Err(err),
                };
                (opened, Default::default())
            }
        }
    }

    async fn dispatch_session(
        self: &Arc<Self>,
        client_id: u64,
        inbound_seq: u64,
        rpc_id: &Id,
        method: &str,
        params: Value,
    ) -> Reply {
        if turns::handles(method) {
            return self.turn(method, params).await;
        }
        match method {
            "session/list" => self.list(params).await,
            "session/submit" => {
                let p: SubmitParams = parse(params)?;
                self.gate_submit(&p)?;
                self.submit_from_client(client_id, inbound_seq, &p.thread_id, p.op)
                    .await
                    .and_then(value)
            }
            "session/branch" => self.branch(client_id, inbound_seq, params).await,
            "session/rewind" => self.session_rewind(client_id, inbound_seq, params).await,
            "session/visual_read" => visuals::read(self, client_id, parse(params)?).await,
            "session/read_tool_output" => {
                let p: ReadToolOutputParams = parse(params)?;
                let live = self.live(&p.thread_id)?;
                let found = lock(&live.projection).find_tool_output(&p.call_id);
                let (output, is_error) = found
                    .ok_or_else(|| invalid(format!("tool output {} not found", p.call_id.0)))?;
                let call_id = p.call_id;
                let result = tokio::task::spawn_blocking(move || {
                    projection::build_read_tool_output_result(call_id, output, is_error)
                })
                .await
                .map_err(internal)?;
                value(result)
            }
            "session/read_image" => {
                let p: ReadImageParams = parse(params)?;
                let live = self.live(&p.thread_id)?;
                let found = lock(&live.projection).find_image(&p.item_id, p.index);
                let (mime_type, data) = found.ok_or_else(|| {
                    invalid(format!("image {}[{}] not found", p.item_id.0, p.index))
                })?;
                let (item_id, index) = (p.item_id, p.index);
                let result = tokio::task::spawn_blocking(move || {
                    projection::build_read_image_result(item_id, index, mime_type, data)
                })
                .await
                .map_err(internal)?;
                value(result)
            }
            "session/close" => {
                let p: SessionCloseParams = parse(params)?;
                self.close_for_client(
                    client_id,
                    inbound_seq,
                    &p.thread_id,
                    p.keep_running.unwrap_or(false),
                )
                .await;
                Ok(Value::Null)
            }
            _ => {
                self.dispatch_session_meta(client_id, rpc_id, method, params)
                    .await
            }
        }
    }

    async fn dispatch_session_meta(
        self: &Arc<Self>,
        client_id: u64,
        rpc_id: &Id,
        method: &str,
        params: Value,
    ) -> Reply {
        match method {
            "session/search" => session_search::search(self, client_id, rpc_id, params).await,
            "session/cancel_search" => textgen::cancel_search(self, params),
            "session/rename" => self.rename(params).await,
            "session/archive" => self.archive(params).await,
            "session/mark" => self.mark(params).await,
            "session/trash" => self.trash(params).await,
            "session/check_holder" => holder::check(self, params).await,
            _ => Err(failure(-32601, format!("unknown method {method}"))),
        }
    }

    async fn dispatch_module(
        self: &Arc<Self>,
        client_id: u64,
        id: &Id,
        method: &str,
        params: Value,
    ) -> Reply {
        if providers::handles(method) {
            return self.dispatch_providers(method, params).await;
        }
        if usage::handles(method) {
            return usage::handle(self, method, params).await;
        }
        if btw::handles(method) {
            return btw::handle(self, method, params).await;
        }
        if bots::handles(method) {
            return bots::handle(self, method, params).await;
        }
        if bot_worktrees::handles(method) {
            return bot_worktrees::handle(self, method, params).await;
        }
        if tasks::handles(method) {
            return tasks::handle(self, method, params).await;
        }
        if subagents::handles(method) {
            return subagents::handle(self, method, params).await;
        }
        if mcp::handles(method) {
            return self.dispatch_mcp(method, params).await;
        }
        #[cfg(feature = "workspace")]
        if workspace::handles(method) {
            return workspace::dispatch(self, client_id, id, method, params).await;
        }
        let _ = (client_id, id);
        self.dispatch_extensions(method, params).await
    }

    async fn dispatch_mcp(self: &Arc<Self>, method: &str, params: Value) -> Reply {
        let notify = |authorize| self.notify("mcp/authorize", authorize);
        if matches!(method, "mcp/save" | "mcp/delete") {
            let guard = self.mcp_lock.lock().await;
            let saved = params["server"]["name"]
                .as_str()
                .filter(|_| method == "mcp/save")
                .map(str::to_owned);
            let reply = mcp::handle(&self.home, method, params, notify).await;
            if reply.is_ok() {
                let wait_targets = self.hot_apply_mcp_locked(saved.as_deref()).await;
                drop(guard);
                for (mcp, shutdown) in wait_targets {
                    if mcp.has_starting() {
                        let _ = tokio::time::timeout(
                            Duration::from_secs(2),
                            mcp.wait_for_startup(shutdown),
                        )
                        .await;
                    }
                }
            }
            return reply;
        }
        let reply = mcp::handle(&self.home, method, params, notify).await;
        if reply.is_ok() && mcp::edits(method) {
            self.refresh();
        }
        reply
    }

    async fn hot_apply_mcp_locked(
        self: &Arc<Self>,
        saved: Option<&str>,
    ) -> Vec<(tiechui_module_mcp::McpModule, CancellationToken)> {
        let open: Vec<_> = lock(&self.sessions)
            .iter()
            .map(|(thread, live)| (thread.clone(), live.clone()))
            .collect();
        let mut fallback = Vec::new();
        let mut wait_targets = Vec::new();
        for (thread, live) in open {
            let Some(hot) = live.mcp_hot.clone() else {
                fallback.push((thread, live));
                continue;
            };
            let home = self.home.clone();
            let cwd = hot.cwd.clone();
            let cancel = live.shutdown.clone();
            let loaded = tokio::task::spawn_blocking(move || {
                let paths = tiechui_config::ConfigPaths::for_home(&home, &cwd)?;
                let trust_target = crate::trust::effective_cwd(&home, &cwd);
                let project_trusted = tiechui_config::TrustStore::new(&home)
                    .get(&trust_target, &cancel)?
                    == Some(true);
                let loaded = tiechui_config::load_with_mandatory_modules(
                    &paths,
                    project_trusted,
                    &toml::Table::new(),
                    &["permissions"],
                )?;
                Ok::<_, tiechui_config::ConfigError>((paths.project, project_trusted, loaded))
            })
            .await;
            let Ok(Ok((project, project_trusted, loaded))) = loaded else {
                fallback.push((thread, live));
                continue;
            };
            if loaded.config.modules.get("mcp") == Some(&false) {
                fallback.push((thread, live));
                continue;
            }
            hot.mcp.reconcile_config(
                &loaded.config,
                &hot.cwd,
                project.as_deref(),
                project_trusted,
                hot.elicitation.clone(),
                saved,
            );
            wait_targets.push((hot.mcp, live.shutdown.clone()));
        }
        if !fallback.is_empty() {
            self.config_gen.fetch_add(1, Ordering::SeqCst);
            for (thread, live) in fallback {
                live.stale.store(true, Ordering::SeqCst);
                self.settle(&thread, &live);
            }
        }
        wait_targets
    }

    async fn dispatch_extensions(self: &Arc<Self>, method: &str, params: Value) -> Reply {
        if agents::handles(method) {
            return agents::handle(&self.home, method, params).await;
        }
        let (reply, edited) = if hooks::handles(method) {
            (
                hooks::handle(&self.home, method, params).await,
                method != "hooks/list",
            )
        } else if prompts::handles(method) {
            (
                prompts::handle(&self.home, method, params).await,
                method != "prompts/list",
            )
        } else if skills::handles(method) {
            (
                skills::handle(&self.home, method, params).await,
                method == "skills/enable",
            )
        } else {
            return Err(failure(-32601, format!("unknown method {method}")));
        };
        if reply.is_ok() && edited {
            self.refresh();
        }
        reply
    }

    fn gate_submit(&self, params: &SubmitParams) -> Result<(), rpc::Error> {
        let Ok(live) = self.live(&params.thread_id) else {
            return Ok(());
        };
        match live.capabilities.unsupported_op(&params.op) {
            Some(feature) => Err(unsupported(&live.runtime, feature)),
            None if matches!(params.op, Op::Branch { .. }) => live.check_history_idle(),
            None => Ok(()),
        }
    }

    fn gate(&self, method: &str, params: &Value) -> Result<(), rpc::Error> {
        let history = matches!(method, "session/branch" | "session/fork" | "session/rewind");
        if !history && !method.starts_with("btw/") {
            return Ok(());
        }
        let Some(thread) = params.get("thread_id").and_then(Value::as_str) else {
            return Ok(());
        };
        let Ok(live) = self.live(&ThreadId(thread.to_owned())) else {
            return Ok(());
        };
        match live.capabilities.unsupported_method(method) {
            Some(feature) => Err(unsupported(&live.runtime, feature)),
            None if history => live.check_history_idle(),
            None => Ok(()),
        }
    }

    fn initialize(&self, params: Value) -> Reply {
        self.initialize_with_window(params, APP_PROTOCOL_VERSION, APP_MIN_COMPATIBLE_VERSION)
    }

    fn initialize_with_window(
        &self,
        params: Value,
        server_protocol_version: u32,
        server_min_compatible_version: u32,
    ) -> Reply {
        let params: InitializeParams = parse(params)?;
        let client_min = params
            .min_compatible_version
            .unwrap_or(params.protocol_version);
        if client_min > params.protocol_version {
            return Err(invalid(format!(
                "min_compatible_version ({client_min}) exceeds protocol_version ({})",
                params.protocol_version
            )));
        }
        if let Err(reason) = check_protocol_compatibility(
            params.protocol_version,
            client_min,
            server_protocol_version,
            server_min_compatible_version,
        ) {
            return Err(protocol_incompatible(ProtocolIncompatible {
                reason,
                client_protocol_version: params.protocol_version,
                client_min_compatible_version: client_min,
                server_protocol_version,
                server_min_compatible_version,
                server_version: env!("CARGO_PKG_VERSION").into(),
            }));
        }
        if !self.home.exists() {
            tiechui_config::private::create_dir_all(&self.home).map_err(internal)?;
        }
        value(InitializeResult {
            protocol_version: server_protocol_version,
            min_compatible_version: server_min_compatible_version,
            server_version: env!("CARGO_PKG_VERSION").into(),
            home: self.home.display().to_string(),
            capabilities: server_capabilities(),
        })
    }

    fn live(&self, thread: &ThreadId) -> Result<Arc<Live>, rpc::Error> {
        lock(&self.sessions)
            .get(thread)
            .filter(|live| !live.shutdown.is_cancelled())
            .cloned()
            .ok_or_else(|| invalid(format!("session {} is not open", thread.0)))
    }

    pub(super) fn live_permission_mode(&self, thread: &ThreadId) -> Option<String> {
        Some(self.live(thread).ok()?.permission_mode())
    }

    fn live_with_epoch(&self, thread: &ThreadId) -> Result<(Arc<Live>, SessionEpoch), rpc::Error> {
        let sessions = lock(&self.sessions);
        let live = sessions
            .get(thread)
            .filter(|live| !live.shutdown.is_cancelled())
            .cloned()
            .ok_or_else(|| invalid(format!("session {} is not open", thread.0)))?;
        let epoch = lock(&live.projection).epoch();
        Ok((live, epoch))
    }

    fn by_path(&self, path: &Path) -> Option<(ThreadId, Arc<Live>)> {
        lock(&self.sessions)
            .iter()
            .find(|(_, live)| live.path == path && !live.shutdown.is_cancelled())
            .map(|(thread, live)| (thread.clone(), live.clone()))
    }

    fn acquire_existing_by_path(
        &self,
        path: &Path,
        req: ClientRequest,
    ) -> Result<Option<HolderLease>, rpc::Error> {
        let sessions = lock(&self.sessions);
        let Some((thread, live)) = sessions
            .iter()
            .find(|(_, live)| live.path == path && !live.shutdown.is_cancelled())
            .map(|(thread, live)| (thread.clone(), live.clone()))
        else {
            return Ok(None);
        };
        let connected = lock(&self.clients);
        if !connected.contains_key(&req.client_id) {
            return Err(internal("client disconnected"));
        }
        if lock(&self.client_closes).is_closed_at_or_after(req.client_id, &thread, req.seq) {
            return Err(internal("session ended"));
        }
        let prev_close_pending = lock(&live.clients).begin_open(req.client_id, req.seq);
        Ok(Some(HolderLease {
            thread,
            live,
            client_id: req.client_id,
            open_seq: req.seq,
            prev_close_pending,
            started_here: false,
            pending: true,
        }))
    }

    fn try_commit_holder_lease(
        &self,
        client_id: u64,
        lease: &mut HolderLease,
    ) -> Result<bool, rpc::Error> {
        let sessions = lock(&self.sessions);
        let active = !lease.live.shutdown.is_cancelled()
            && sessions
                .get(&lease.thread)
                .is_some_and(|cur| Arc::ptr_eq(cur, &lease.live));
        if !active {
            end_pending_lease(client_id, lease);
            return Err(internal("session ended"));
        }
        let connected = lock(&self.clients);
        if !connected.contains_key(&client_id) {
            return Ok(false);
        }
        if lock(&self.client_closes).is_closed_at_or_after(client_id, &lease.thread, lease.open_seq)
        {
            end_pending_lease(client_id, lease);
            return Err(internal("session ended"));
        }
        let committed = if lease.pending {
            lock(&lease.live.clients).commit_pending_open(client_id, lease.open_seq)
        } else {
            lock(&lease.live.clients).commit_open(client_id, lease.open_seq);
            true
        };
        lease.pending = false;
        if committed {
            Ok(true)
        } else {
            Err(internal("session ended"))
        }
    }

    async fn finalize_holder_lease(
        self: &Arc<Self>,
        client_id: u64,
        mut lease: HolderLease,
    ) -> Result<Arc<Live>, rpc::Error> {
        match self.try_commit_holder_lease(client_id, &mut lease) {
            Ok(true) => Ok(lease.live.clone()),
            Ok(false) => {
                self.rollback_holder_lease(client_id, lease).await;
                Err(internal("client disconnected"))
            }
            Err(error) => Err(error),
        }
    }

    async fn rollback_holder_lease(self: &Arc<Self>, client_id: u64, mut lease: HolderLease) {
        let notify_bg = lease.prev_close_pending && !lease.started_here;
        loop {
            let step = self.try_detach_failed_lease(client_id, &mut lease);
            match step {
                Err(rx) => {
                    let _ = rx.await;
                }
                Ok(Some((_reservation, live))) => {
                    if let Some(waiter) = &live.end_snapshots {
                        waiter.wait().await;
                    }
                    shutdown_live(live.clone()).await;
                    self.orchestration.notices.recheck_origin(&live);
                    if notify_bg {
                        self.notify_background_closed(lease.thread.clone());
                    }
                    return;
                }
                Ok(None) => return,
            }
        }
    }

    fn detach_failed_lease_clients(
        &self,
        client_id: u64,
        lease: &mut HolderLease,
        sessions: &HashMap<ThreadId, Arc<Live>>,
    ) -> bool {
        let busy = self.is_close_blocked(&lease.thread, &lease.live, sessions);
        let mut clients = lock(&lease.live.clients);
        if lease.pending {
            clients.end_open(client_id, lease.open_seq);
            lease.pending = false;
        }
        if (lease.prev_close_pending || lease.started_here) && clients.committed_holders.is_empty()
        {
            clients.close_pending = true;
        }
        clients.has_no_holders() && (lease.started_here || (clients.close_pending && !busy))
    }

    fn try_detach_failed_lease(
        &self,
        client_id: u64,
        lease: &mut HolderLease,
    ) -> Result<Option<(PathReservation<'_>, Arc<Live>)>, oneshot::Receiver<()>> {
        let mut opening = lock(&self.opening);
        let mut sessions = lock(&self.sessions);
        let active = sessions
            .get(&lease.thread)
            .is_some_and(|cur| Arc::ptr_eq(cur, &lease.live));
        if !active {
            if lease.pending {
                lock(&lease.live.clients).end_open(client_id, lease.open_seq);
                lease.pending = false;
            }
            return Ok(None);
        }
        let path = lease.live.path.clone();
        if let Some(rx) = wait_if_path_reserved(&mut opening, &path) {
            return Err(rx);
        }
        if !self.detach_failed_lease_clients(client_id, lease, &sessions) {
            return Ok(None);
        }
        Ok(self.reserve_removed_session(&mut opening, &mut sessions, &lease.thread, path))
    }

    fn session_worktree_info(&self, cwd: &Path) -> Option<SessionWorktree> {
        #[cfg(feature = "workspace")]
        {
            tiechui_workspace::session_worktree(&self.home, cwd)
        }
        #[cfg(not(feature = "workspace"))]
        {
            let _ = cwd;
            None
        }
    }

    /// Responds while holding the projection, so later events follow the snapshot or delta.
    fn snapshot(
        self: &Arc<Self>,
        client_id: u64,
        out: &ClientOut,
        id: Id,
        live: &Arc<Live>,
        resume: Option<(String, u64)>,
        options: projection::SnapshotOptions,
    ) -> bool {
        let worktree = self.session_worktree_info(&live.cwd);
        let (active, sent) = {
            let sessions = lock(&self.sessions);
            let active = !live.shutdown.is_cancelled()
                && sessions.values().any(|open| Arc::ptr_eq(open, live));
            if !active {
                drop(sessions);
                (
                    false,
                    enqueue_reply(out, id, Err(invalid("session is not open"))),
                )
            } else {
                let mut projection = lock(&live.projection);
                drop(sessions);
                let delta = resume.and_then(|(token, since_seq)| {
                    projection.delta_since(&token, since_seq, Instant::now())
                });
                let sent = match delta {
                    Some((seq, events)) => {
                        match build_delta_reply_line(&id, live, &projection, worktree, seq, &events)
                        {
                            Ok(line) => out.try_send(line),
                            Err(err) => enqueue_reply(out, id, Err(err)),
                        }
                    }
                    None => {
                        let reply = build_snapshot_reply(live, &mut projection, worktree, options);
                        enqueue_reply(out, id, reply)
                    }
                };
                (true, sent)
            }
        };
        if !sent {
            self.remove_client(client_id);
        }
        active
    }

    async fn list(&self, params: Value) -> Reply {
        let params: SessionListParams = parse(params)?;
        #[cfg(feature = "workspace")]
        if let Some(bot) = tiechui_workspace::bot_for_cwd(&self.home, Path::new(&params.cwd)) {
            return bots::list_bot_sessions(self, &bot, params.archived).await;
        }
        let home = self.home.clone();
        let cwd = PathBuf::from(&params.cwd);
        let live_entries: Vec<(ThreadId, PathBuf, PathBuf, LiveState, String)> =
            lock(&self.sessions)
                .iter()
                .filter(|(_, live)| !live.shutdown.is_cancelled())
                .map(|(tid, live)| {
                    (
                        tid.clone(),
                        live.path.clone(),
                        live.cwd.clone(),
                        lock(&live.projection).state(),
                        live.runtime.clone(),
                    )
                })
                .collect();
        let listed = blocking(move |cancel| {
            let cwds = project_session_cwds(&home, &cwd);
            let live_map: HashMap<ThreadId, (LiveState, String)> = live_entries
                .iter()
                .map(|(tid, _, _, st, rt)| (tid.clone(), (*st, rt.clone())))
                .collect();
            let (summaries, _) = tiechui_session::summaries_in_without_text(&home, &cwds, cancel)
                .map_err(|e| e.to_string())?;
            let mut seen = HashSet::new();
            let mut out: Vec<SessionSummary> = summaries
                .into_iter()
                .filter(|s| is_non_bot_session_cwd(&home, &s.header.cwd))
                .filter(|s| params.archived || s.meta.archived_at.is_none())
                .map(|s| summary_from_persisted(&home, s, &live_map, &mut seen))
                .collect();
            #[cfg(feature = "workspace")]
            append_unspoken_bot_worktree_sessions(
                &UnspokenWorktreeCtx {
                    home: &home,
                    cwds: &cwds,
                    seen: &seen,
                    include_archived: params.archived,
                    cancel,
                },
                &live_entries,
                &mut out,
            );
            fill_session_origins(&home, &mut out, cancel);
            out.sort_by_key(|s| std::cmp::Reverse(s.modified));
            Ok(out)
        })
        .await?;
        value(listed)
    }

    async fn start_new(
        self: &Arc<Self>,
        runtime: Option<&str>,
        cwd: PathBuf,
        config: SessionConfigParams,
        inline_visuals: bool,
        origin: Option<tiechui_session::SessionOrigin>,
        holder: AttachHolder,
    ) -> Result<(ThreadId, Arc<Live>), rpc::Error> {
        match runtime {
            Some(runtime) => self
                .start_external(
                    runtime,
                    ExternalOpen::New {
                        cwd,
                        inline_visuals,
                        origin,
                    },
                    config,
                    SessionEpoch(0),
                    None,
                    holder,
                )
                .await
                .map(|(thread, live, _)| (thread, live))
                .map_err(StartError::into_rpc),
            None => {
                validate_option_capabilities(
                    tiechui_protocol::DEFAULT_RUNTIME,
                    RuntimeCapabilities::native(),
                    config.thinking,
                    config.runtime_options.as_ref(),
                )?;
                let options = chui_options(config.model, config.thinking, config.mode);
                self.start(
                    options,
                    Open::New {
                        cwd,
                        inline_visuals,
                        origin,
                    },
                    SessionEpoch(0),
                    None,
                    holder,
                )
                .await
                .map_err(StartError::into_rpc)
            }
        }
    }

    pub(super) fn arm_headless_idle_close(self: &Arc<Self>, thread: &ThreadId, live: &Arc<Live>) {
        let armed = {
            let mut clients = lock(&live.clients);
            if clients.has_no_holders() {
                clients.close_pending = true;
                true
            } else {
                false
            }
        };
        if armed {
            self.try_close_idle_pending(thread, live);
        }
    }

    pub(super) async fn open_existing_headless(
        self: &Arc<Self>,
        path: PathBuf,
    ) -> Result<Arc<Live>, rpc::Error> {
        let path = canonical_session_path(&path);
        let reservation = match self
            .join_or_reserve_open(
                &path,
                || Ok(self.by_path(&path).map(|(_, live)| live)),
                OpenWaiter::Headless,
            )
            .await?
        {
            PathSlot::Existing(live) => return Ok(live),
            PathSlot::Reserved(reservation) => reservation,
        };
        let started = self
            .start(
                Options::default(),
                Open::Path(path),
                SessionEpoch(0),
                None,
                AttachHolder::Headless,
            )
            .await;
        match &started {
            Ok((_, live)) => reservation.finish(PathOutcome::Opened(live)),
            Err(error) => reservation.finish(PathOutcome::Failed(error)),
        }
        started.map(|(_, live)| live).map_err(StartError::into_rpc)
    }

    fn reserve_removed_session(
        &self,
        opening: &mut HashMap<PathBuf, Vec<OpenWaiter>>,
        sessions: &mut HashMap<ThreadId, Arc<Live>>,
        thread: &ThreadId,
        path: PathBuf,
    ) -> Option<(PathReservation<'_>, Arc<Live>)> {
        let removed = sessions.remove(thread)?;
        opening.insert(path.clone(), Vec::new());
        Some((PathReservation::new(self, path), removed))
    }

    fn take_session_reserved(
        &self,
        opening: &mut HashMap<PathBuf, Vec<OpenWaiter>>,
        sessions: &mut HashMap<ThreadId, Arc<Live>>,
        thread: &ThreadId,
        path: PathBuf,
    ) -> Result<Option<(PathReservation<'_>, Arc<Live>)>, oneshot::Receiver<()>> {
        if let Some(rx) = wait_if_path_reserved(opening, &path) {
            return Err(rx);
        }
        Ok(self.reserve_removed_session(opening, sessions, thread, path))
    }

    fn try_take_for_replace<'a>(
        &'a self,
        guard: tokio::sync::MutexGuard<'a, ()>,
        thread: &ThreadId,
        live: &Arc<Live>,
        initiator: Option<ClientRequest>,
    ) -> Result<ReplaceTake<'a>, rpc::Error> {
        let retention = self.retention_coordinator.begin_open(live.path.clone());
        let mut opening = lock(&self.opening);
        let mut sessions = lock(&self.sessions);
        let Some(cur) = sessions.get(thread) else {
            return Err(invalid("session is not open"));
        };
        if !Arc::ptr_eq(cur, live) || live.shutdown.is_cancelled() {
            return Ok(ReplaceTake::Retry);
        }
        let path = live.path.clone();
        if let Some(rx) = wait_if_path_reserved(&mut opening, &path) {
            return Ok(ReplaceTake::Wait(rx));
        }
        let carried = live.clients_for_reload(initiator)?;
        let close_guard = ReplaceCloseGuard::new(self, thread.clone());
        let Some((reservation, _)) =
            self.reserve_removed_session(&mut opening, &mut sessions, thread, path)
        else {
            return Err(invalid("session is not open"));
        };
        Ok(ReplaceTake::Taken(Box::new(ReplaceLease {
            carried,
            close_guard,
            retention,
            reservation,
            _reloading: guard,
        })))
    }

    async fn join_or_reserve_open<'a, T>(
        &'a self,
        path: &Path,
        mut existing: impl FnMut() -> Result<Option<T>, rpc::Error>,
        mut waiter: impl FnMut(oneshot::Sender<Result<OpenWaitResult<T>, rpc::Error>>) -> OpenWaiter,
    ) -> Result<PathSlot<'a, T>, rpc::Error> {
        loop {
            let receiver = {
                let mut opening = lock(&self.opening);
                if self.shutdown.is_cancelled() {
                    return Err(internal("session ended"));
                }
                if let Some(live) = existing()? {
                    return Ok(PathSlot::Existing(live));
                }
                if let Some(waiters) = opening.get_mut(path) {
                    let (ready, receiver) = oneshot::channel();
                    waiters.push(waiter(ready));
                    receiver
                } else {
                    opening.insert(path.to_owned(), Vec::new());
                    return Ok(PathSlot::Reserved(PathReservation::new(
                        self,
                        path.to_owned(),
                    )));
                }
            };
            let next = tokio::select! {
                biased;
                () = self.shutdown.cancelled() => return Err(internal("session ended")),
                res = receiver => res,
            };
            match next {
                Ok(Ok(OpenWaitResult::Joined(value))) => return Ok(PathSlot::Existing(value)),
                Ok(Ok(OpenWaitResult::Retry)) | Err(_) => continue,
                Ok(Err(error)) => return Err(error),
            }
        }
    }

    fn finish_open(&self, path: &Path, outcome: PathOutcome<'_>) {
        let mut opening = lock(&self.opening);
        let Some(waiters) = opening.remove(path) else {
            return;
        };
        match outcome {
            PathOutcome::Opened(live) => {
                self.attach_open_waiters(waiters, live);
            }
            PathOutcome::Failed(error) => {
                drop(opening);
                wake_closed_or_failed_waiters(waiters, Some(error));
            }
            PathOutcome::Closed => {
                drop(opening);
                wake_closed_or_failed_waiters(waiters, None);
            }
        }
    }

    fn attach_client_waiter(
        &self,
        live: &Live,
        req: ClientRequest,
        ready: oneshot::Sender<Result<OpenWaitResult<HolderLease>, rpc::Error>>,
    ) {
        if ready.is_closed() {
            return;
        }
        let reply = match self.acquire_existing_by_path(&live.path, req) {
            Ok(Some(lease)) => Ok(OpenWaitResult::Joined(lease)),
            Ok(None) => Ok(OpenWaitResult::Retry),
            Err(err) => Err(err),
        };
        let _ = ready.send(reply);
    }

    fn attach_open_waiters(&self, waiters: Vec<OpenWaiter>, live: &Arc<Live>) {
        for waiter in waiters {
            match waiter {
                OpenWaiter::Client {
                    client_id,
                    open_seq,
                    ready,
                } => {
                    self.attach_client_waiter(
                        live,
                        ClientRequest {
                            client_id,
                            seq: open_seq,
                        },
                        ready,
                    );
                }
                OpenWaiter::Headless(ready) => {
                    let reply = self
                        .by_path(&live.path)
                        .map_or(OpenWaitResult::Retry, |(_, cur)| {
                            OpenWaitResult::Joined(cur)
                        });
                    let _ = ready.send(Ok(reply));
                }
                OpenWaiter::Released(ready) => {
                    let _ = ready.send(());
                }
            }
        }
    }

    async fn acquire_open_lease(
        self: &Arc<Self>,
        req: ClientRequest,
        path: PathBuf,
        mode: Option<String>,
    ) -> Result<HolderLease, rpc::Error> {
        let reservation = match self
            .join_or_reserve_open(
                &path,
                || self.acquire_existing_by_path(&path, req),
                |ready| OpenWaiter::Client {
                    client_id: req.client_id,
                    open_seq: req.seq,
                    ready,
                },
            )
            .await?
        {
            PathSlot::Existing(lease) => return Ok(lease),
            PathSlot::Reserved(reservation) => reservation,
        };
        let started = self
            .start(
                Options {
                    mode,
                    ..Default::default()
                },
                Open::Path(path),
                SessionEpoch(0),
                None,
                AttachHolder::PendingOpen(req),
            )
            .await;
        match &started {
            Ok((_, live)) => reservation.finish(PathOutcome::Opened(live)),
            Err(error) => reservation.finish(PathOutcome::Failed(error)),
        }
        let (thread, live) = started.map_err(StartError::into_rpc)?;
        Ok(HolderLease {
            thread,
            live,
            client_id: req.client_id,
            open_seq: req.seq,
            prev_close_pending: false,
            started_here: true,
            pending: true,
        })
    }

    async fn open_existing(
        self: &Arc<Self>,
        req: ClientRequest,
        path: PathBuf,
        config: SessionConfigParams,
    ) -> Result<HolderLease, rpc::Error> {
        let path = canonical_session_path(&path);
        let lease = self.acquire_open_lease(req, path, config.mode).await?;
        // A resumed session keeps its own model unless the client asks otherwise.
        if let Err(error) = self
            .apply_reopen_overrides(
                &lease.thread,
                &lease.live,
                config.model,
                config.thinking,
                config.runtime_options,
            )
            .await
        {
            self.rollback_holder_lease(req.client_id, lease).await;
            return Err(error);
        }
        Ok(lease)
    }

    async fn apply_reopen_overrides(
        &self,
        thread: &ThreadId,
        live: &Arc<Live>,
        model: Option<String>,
        thinking: Option<tiechui_protocol::ThinkingLevel>,
        runtime_options: Option<RuntimeOptions>,
    ) -> Result<(), rpc::Error> {
        validate_option_capabilities(
            &live.runtime,
            live.capabilities,
            thinking,
            runtime_options.as_ref(),
        )?;
        if let Some(model) = model
            && live.capabilities.model
        {
            let model = crate::exec::parse_model(&model).map_err(|(_, m)| invalid(m))?;
            self.apply_reopen_setting(
                thread,
                live,
                Op::SetModel {
                    provider: model.provider,
                    model: model.model.0,
                },
            )
            .await?;
        }
        if let Some(level) = thinking {
            self.submit(thread, Op::SetThinking { level }).await?;
        }
        if let Some(options) = runtime_options {
            self.apply_reopen_setting(thread, live, Op::SetRuntimeOptions { options })
                .await?;
        }
        Ok(())
    }

    async fn apply_reopen_setting(
        &self,
        thread: &ThreadId,
        live: &Arc<Live>,
        op: Op,
    ) -> Result<(), rpc::Error> {
        if live.runtime == tiechui_protocol::DEFAULT_RUNTIME {
            return self.submit(thread, op).await.map(|_| ());
        }
        self.apply_tracked_setting(thread, live, op).await
    }

    async fn apply_tracked_setting(
        &self,
        thread: &ThreadId,
        live: &Arc<Live>,
        op: Op,
    ) -> Result<(), rpc::Error> {
        let epoch = lock(&live.projection).epoch();
        let id = self.submit_tracked(thread, live, Some(epoch), op).await?;
        let target = live.state.watermark();
        let applied = wait_projection(live, |p| p.submission_ready(&id, 1, target)).await;
        let error = lock(&live.projection).untrack_submission(&id);
        applied?;
        error.map_or(Ok(()), |message| Err(invalid(message)))
    }

    /// Opens a session and waits for its thread to start.
    async fn start(
        self: &Arc<Self>,
        mut options: Options,
        open: Open,
        epoch: SessionEpoch,
        projection: Option<Arc<Mutex<Projection>>>,
        holder: AttachHolder,
    ) -> Result<(ThreadId, Arc<Live>), StartError> {
        if self.shutdown.is_cancelled() {
            return Err(StartError::SessionEnded);
        }
        let _opening_guard = match &open {
            Open::Path(path) => Some(self.retention_coordinator.begin_open(path.clone())),
            _ => None,
        };
        if let Open::Path(path) = &open {
            let external_rt = tokio::select! {
                biased;
                () = self.shutdown.cancelled() => return Err(StartError::SessionEnded),
                res = stored_external_runtime(path) => res?,
            };
            if let Some(runtime) = external_rt {
                let params = SessionConfigParams {
                    mode: options.mode,
                    ..Default::default()
                };
                return self
                    .start_external(
                        &runtime,
                        ExternalOpen::Path(path.clone()),
                        params,
                        epoch,
                        projection,
                        holder,
                    )
                    .await
                    .map(|(thread, live, _)| (thread, live));
            }
        }
        options.home.get_or_insert_with(|| self.home.clone());
        options.bot_host = Some(crate::bot::BotHostRef(self.bot_sessions.clone()));
        options.task_host = Some(crate::task_cli::TaskHostRef(self.task_sessions.clone()));
        options.session_host = Some(crate::session_tools::SessionHostRef(
            self.orchestration.clone(),
        ));
        options.runtimes = Some(crate::exec::RuntimeRegistryRef(self.runtimes.clone()));
        let shutdown = CancellationToken::new();
        let abandoned = shutdown.clone().drop_guard();
        let mut warnings = Vec::new();
        let prepared = tokio::select! {
            biased;
            () = self.shutdown.cancelled() => return Err(StartError::SessionEnded),
            prepared = prepare(
                &options,
                shutdown.clone(),
                true,
                open,
                epoch,
                &self.schedules,
                &mut warnings,
            ) => prepared,
        };
        for warning in warnings {
            eprintln!("{warning}");
        }
        let Prepared {
            handle,
            visuals,
            id,
            cwd,
            path,
            origin,
            bot_lease,
            mcp_hot,
            subagents,
            ..
        } = prepared.map_err(|(_, message)| StartError::Rpc(internal(message)))?;
        let session = Attached {
            handle,
            visuals,
            id,
            cwd,
            path,
            origin,
            runtime: tiechui_protocol::DEFAULT_RUNTIME.into(),
            external_id: None,
            history: None,
            capabilities: RuntimeCapabilities::native(),
            end_snapshots: None,
            background_work: None,
            bot_lease,
            task_lease: None,
            mcp_lease: None,
            mcp_hot,
            subagents,
        };
        let started = self
            .attach(session, shutdown, epoch, projection, holder)
            .await?;
        abandoned.disarm();
        Ok(started)
    }

    fn configure_external_bot_env(
        &self,
        config: &mut SessionConfig,
    ) -> Arc<Mutex<Option<Arc<dyn crate::bot::BotCredentialHandle>>>> {
        let slot = Arc::new(Mutex::new(None));
        let hub = self.bot_sessions.clone();
        let slot_ref = slot.clone();
        config.push_env_hook(tiechui_runtime::EnvHook::new(move |id, cwd| {
            use crate::bot::BotSessionHost as _;
            let Some(binding) = hub.issue_session_file(id, cwd)? else {
                return Ok(Vec::new());
            };
            let path = binding.file_path.display().to_string();
            *lock(&slot_ref) = Some(binding.lease);
            Ok(vec![(tiechui_runtime::BOT_SESSION_FILE_ENV.into(), path)])
        }));
        slot
    }

    fn configure_external_task_env(
        &self,
        config: &mut SessionConfig,
        runtime: &str,
    ) -> Arc<Mutex<Option<Arc<dyn crate::task_cli::TaskCredentialHandle>>>> {
        let slot = Arc::new(Mutex::new(None));
        let hub = self.task_sessions.clone();
        let slot_ref = slot.clone();
        let runtime_id = runtime.to_owned();
        config.push_env_hook(tiechui_runtime::EnvHook::new(move |id, cwd| {
            use crate::task_cli::TaskSessionHost as _;
            let binding = hub.issue_session_file(id, cwd, &runtime_id)?;
            let cred_path = binding.file_path.display().to_string();
            let chui_exe = binding.chui_exe.display().to_string();
            *lock(&slot_ref) = Some(binding.lease);
            Ok(vec![
                (tiechui_runtime::TASK_CREDENTIAL_ENV.into(), cred_path),
                (tiechui_runtime::TASK_CHUI_ENV.into(), chui_exe),
            ])
        }));
        slot
    }

    fn configure_external_limits(self: &Arc<Self>, config: &mut SessionConfig) {
        let weak = Arc::downgrade(self);
        config.limits_hook = Some(tiechui_runtime::LimitsHook::new(move |runtime, windows| {
            if let Some(server) = weak.upgrade() {
                server.report_runtime_limits(runtime, windows);
            }
        }));
    }

    fn report_runtime_limits(
        self: &Arc<Self>,
        runtime: &str,
        windows: Vec<tiechui_protocol::RuntimeLimitWindow>,
    ) {
        if let Some(updated) = self.runtime_limits.report(runtime, windows) {
            self.notify(runtime_limits::RUNTIME_LIMITS_CHANGED, updated);
        }
    }

    fn configure_external_mcp(
        &self,
        config: &mut SessionConfig,
        runtime: &str,
        origin: Option<tiechui_session::SessionOrigin>,
    ) -> Arc<Mutex<Option<Arc<builtin_mcp::BuiltinMcpLease>>>> {
        let slot = Arc::new(Mutex::new(None));
        let hub = self.builtin_mcp.clone();
        let slot_ref = slot.clone();
        let runtime_id = runtime.to_owned();
        config.mcp_hook = Some(tiechui_runtime::McpHook::new(
            move |id, cwd, visuals, plans| {
                let (cfg, lease) =
                    hub.issue_lease(id, cwd, &runtime_id, origin.as_ref(), visuals, plans)?;
                *lock(&slot_ref) = Some(lease);
                Ok(Some(cfg))
            },
        ));
        slot
    }

    fn claude_idle_compaction_policy(&self) -> tiechui_runtime::IdleCompactionPolicy {
        let mcp = self.builtin_mcp.clone();
        let orch = self.orchestration.clone();
        let path = self.home.join("config.toml");
        tiechui_runtime::IdleCompactionPolicy {
            enabled: self.claude_idle_compaction.subscribe(),
            check_host: Arc::new(move |thread| match crate::setup::user_config(&path) {
                Err(_) => Some(tiechui_protocol::IdleCompactionSkip::ConfigUnavailable),
                Ok(config) if !config.claude.idle_compaction => {
                    Some(tiechui_protocol::IdleCompactionSkip::Disabled)
                }
                Ok(_) => mcp.compaction_blocker(thread).or_else(|| {
                    orch.access
                        .has_pending(thread)
                        .then_some(tiechui_protocol::IdleCompactionSkip::PendingApproval)
                }),
            }),
        }
    }

    async fn prepare_external_config(
        &self,
        runtime: &str,
        open: ExternalOpen,
        params: SessionConfigParams,
        epoch: SessionEpoch,
    ) -> Result<(SessionConfig, Option<tiechui_session::SessionOrigin>), StartError> {
        let home = self.home.clone();
        let trust_open = open.clone();
        let cancel = self.shutdown.clone();
        let (project_trust, origin) = tokio::select! {
            biased;
            () = self.shutdown.cancelled() => return Err(StartError::SessionEnded),
            res = tokio::task::spawn_blocking(move || {
                let (cwd, origin) = match &trust_open {
                    ExternalOpen::New { cwd, origin, .. } => (cwd.clone(), origin.clone()),
                    ExternalOpen::Subagent { cwd, .. } => (cwd.clone(), None),
                    ExternalOpen::Path(path) | ExternalOpen::From { path, .. } => {
                        let header = tiechui_session::read_header(path)
                            .map_err(|e| e.to_string())?;
                        (header.cwd, header.origin)
                    }
                };
                let trust = crate::trust::project_trust(&home, &cwd, &cancel)?;
                Ok::<_, String>((trust, origin))
            }) => res
                .map_err(|e| StartError::Rpc(internal(e)))?
                .map_err(|e| StartError::Rpc(internal(e)))?,
        };
        let mut config = SessionConfig::new(self.home.clone(), open);
        config.project_trust = project_trust;
        if runtime == "claude" {
            config.idle_compaction = Some(self.claude_idle_compaction_policy());
        }
        config.epoch = epoch;
        config.model = params.model;
        config.runtime_options = params.runtime_options;
        config.mode = params.mode;
        Ok((config, origin))
    }

    async fn start_external(
        self: &Arc<Self>,
        runtime: &str,
        open: ExternalOpen,
        params: SessionConfigParams,
        epoch: SessionEpoch,
        projection: Option<Arc<Mutex<Projection>>>,
        holder: AttachHolder,
    ) -> Result<(ThreadId, Arc<Live>, Option<RuntimeHandoff>), StartError> {
        if self.shutdown.is_cancelled() {
            return Err(StartError::SessionEnded);
        }
        let _opening_guard = match &open {
            ExternalOpen::Path(path) | ExternalOpen::From { path, .. } => {
                Some(self.retention_coordinator.begin_open(path.clone()))
            }
            ExternalOpen::New { .. } | ExternalOpen::Subagent { .. } => None,
        };
        let driver = self
            .runtimes
            .driver(runtime)
            .ok_or_else(|| invalid(format!("unknown runtime {runtime}")))?
            .clone();
        let capabilities = driver.capabilities();
        validate_option_capabilities(
            runtime,
            capabilities,
            params.thinking,
            params.runtime_options.as_ref(),
        )?;
        let backend = driver
            .backend(self.runtimes.launch())
            .map_err(|e| StartError::Rpc(internal(e)))?;
        let shutdown = CancellationToken::new();
        let abandoned = shutdown.clone().drop_guard();
        let (mut config, origin) = self
            .prepare_external_config(runtime, open, params, epoch)
            .await?;
        let bot_lease_slot = self.configure_external_bot_env(&mut config);
        let task_lease_slot = self.configure_external_task_env(&mut config, runtime);
        let mcp_lease_slot = self.configure_external_mcp(&mut config, runtime, origin.clone());
        self.configure_external_limits(&mut config);
        let opened = tokio::select! {
            biased;
            () = self.shutdown.cancelled() => return Err(StartError::SessionEnded),
            opened = tiechui_runtime::open_session(
                runtime,
                capabilities,
                backend,
                config,
                shutdown.clone(),
            ) => opened.map_err(|e| StartError::Rpc(internal(e)))?,
        };
        let session = Attached {
            handle: opened.handle,
            visuals: opened.visuals,
            id: opened.id,
            cwd: opened.cwd,
            path: opened.path,
            origin,
            runtime: runtime.to_owned(),
            external_id: Some(opened.external_id),
            history: Some(opened.history),
            capabilities,
            end_snapshots: Some(opened.end_snapshots),
            background_work: Some(opened.background_work),
            bot_lease: lock(&bot_lease_slot).take(),
            task_lease: lock(&task_lease_slot).take(),
            mcp_lease: lock(&mcp_lease_slot).take(),
            mcp_hot: None,
            subagents: None,
        };
        let (thread, live) = self
            .attach(session, shutdown, epoch, projection, holder)
            .await?;
        abandoned.disarm();
        Ok((thread, live, opened.initial_handoff))
    }

    fn attach_replace_clients(
        &self,
        thread: &ThreadId,
        live: &Arc<Live>,
        carried: SessionClients,
        keeper: ReplaceKeeper,
        sessions: &HashMap<ThreadId, Arc<Live>>,
    ) -> AttachOutcome {
        let busy = self.is_close_blocked(thread, live, sessions);
        let connected = lock(&self.clients);
        let closes = lock(&self.client_closes);
        let mut clients = lock(&live.clients);
        clients.merge_connected(
            carried,
            &connected,
            keeper.client(),
            closes.closed_during_replace(thread),
            |cid, seq| closes.is_closed_at_or_after(cid, thread, seq),
        );
        if clients.close_pending && clients.has_no_holders() && !busy {
            AttachOutcome::Ended
        } else {
            AttachOutcome::Attached
        }
    }

    fn is_live_registered(&self, thread: &ThreadId, live: &Arc<Live>) -> bool {
        lock(&self.sessions)
            .get(thread)
            .is_some_and(|cur| Arc::ptr_eq(cur, live))
            && !live.shutdown.is_cancelled()
    }

    fn attach_client_open(
        &self,
        thread: &ThreadId,
        live: &Live,
        req: ClientRequest,
        pending: bool,
    ) -> AttachOutcome {
        if !lock(&self.clients).contains_key(&req.client_id) {
            return AttachOutcome::Disconnected;
        }
        if lock(&self.client_closes).is_closed_at_or_after(req.client_id, thread, req.seq) {
            return AttachOutcome::Ended;
        }
        if pending {
            lock(&live.clients).begin_open(req.client_id, req.seq);
        } else {
            lock(&live.clients).commit_open(req.client_id, req.seq);
        }
        AttachOutcome::Attached
    }

    fn register_attached_session(
        &self,
        thread: &ThreadId,
        live: &Arc<Live>,
        holder: AttachHolder,
    ) -> AttachOutcome {
        let mut sessions = lock(&self.sessions);
        if self.shutdown.is_cancelled() || live.shutdown.is_cancelled() {
            return AttachOutcome::Ended;
        }
        let pump_dead = lock(&live.pump_exit).is_some()
            || lock(&live.pump)
                .as_ref()
                .is_some_and(tokio::task::JoinHandle::is_finished);
        if pump_dead {
            return AttachOutcome::RuntimeDied;
        }
        let outcome = match holder {
            AttachHolder::Open(req) => self.attach_client_open(thread, live, req, false),
            AttachHolder::PendingOpen(req) => self.attach_client_open(thread, live, req, true),
            AttachHolder::Headless => AttachOutcome::Attached,
            AttachHolder::Replace { carried, keeper } => {
                self.attach_replace_clients(thread, live, *carried, keeper, &sessions)
            }
        };
        if matches!(outcome, AttachOutcome::Attached) {
            sessions.insert(thread.clone(), live.clone());
        }
        outcome
    }

    fn spawn_attached_live(
        self: &Arc<Self>,
        session: Attached,
        shutdown: CancellationToken,
        epoch: SessionEpoch,
        projection: Option<Arc<Mutex<Projection>>>,
    ) -> (ThreadId, Arc<Live>, watch::Receiver<Option<SessionEpoch>>) {
        let Attached {
            handle,
            visuals,
            id,
            cwd,
            path,
            origin,
            runtime,
            external_id,
            history,
            capabilities,
            end_snapshots,
            background_work,
            bot_lease,
            task_lease,
            mcp_lease,
            mcp_hot,
            subagents,
        } = session;
        let path = canonical_session_path(&path);
        let thread = ThreadId(id);
        let projection = match projection {
            Some(existing) => {
                lock(&existing).invalidate_resume();
                existing
            }
            None => Arc::new(Mutex::new(Projection::with_resume_identity(
                self.boot_id.clone(),
                self.next_session_instance.fetch_add(1, Ordering::Relaxed),
            ))),
        };
        lock(&projection).set_epoch(epoch);
        let (ready, started) = watch::channel(None);
        let bot_id = self.bot_sessions.register_session_context(&thread, &cwd);
        let is_handoff = matches!(
            crate::session_tools::CallerKind::from_identity(origin.as_ref(), bot_id),
            crate::session_tools::CallerKind::Handoff { .. }
        );
        let live = Arc::new(Live {
            thread_id: thread.clone(),
            visuals,
            path,
            cwd,
            origin,
            is_handoff,
            runtime,
            external_id,
            history,
            capabilities,
            submissions: handle.submissions,
            inbox: handle.inbox,
            shutdown,
            state: handle.state,
            projection,
            applied: Arc::new(Notify::new()),
            started: started.clone(),
            pump: Mutex::new(None),
            pump_exit: Mutex::new(None),
            stale: AtomicBool::new(false),
            clients: Mutex::default(),
            input_sync: tokio::sync::Mutex::new(()),
            end_snapshots,
            background_work,
            bot_lease: Mutex::new(bot_lease),
            task_lease: Mutex::new(task_lease),
            mcp_lease: Mutex::new(mcp_lease),
            mcp_hot,
            subagents,
        });
        let pump = tokio::spawn(self.clone().pump(
            thread.clone(),
            handle.events,
            handle.task,
            live.clone(),
            ready,
        ));
        *lock(&live.pump) = Some(pump);
        (thread, live, started)
    }

    async fn cleanup_dead_start(
        self: &Arc<Self>,
        thread: ThreadId,
        live: Arc<Live>,
        replacing: bool,
    ) -> Option<String> {
        shutdown_live(live.clone()).await;
        let pump_error = lock(&live.pump_exit)
            .as_ref()
            .and_then(|exit| exit.error.clone());
        if !replacing {
            self.notify_session_closed_if_absent(thread, pump_error.clone());
        }
        pump_error
    }

    async fn attach(
        self: &Arc<Self>,
        session: Attached,
        shutdown: CancellationToken,
        epoch: SessionEpoch,
        projection: Option<Arc<Mutex<Projection>>>,
        holder: AttachHolder,
    ) -> Result<(ThreadId, Arc<Live>), StartError> {
        let (thread, live, mut started) =
            self.spawn_attached_live(session, shutdown, epoch, projection);
        let ready_outcome = tokio::select! {
            biased;
            () = self.shutdown.cancelled() => ReadyOutcome::ServerShutdown,
            res = started.wait_for(Option::is_some) => match res {
                Ok(_) => ReadyOutcome::Ready,
                Err(_) => ReadyOutcome::EndedBeforeStart,
            },
        };
        let replacing = matches!(holder, AttachHolder::Replace { .. });
        match ready_outcome {
            ReadyOutcome::Ready => {}
            ReadyOutcome::ServerShutdown => {
                shutdown_live(live).await;
                return Err(StartError::SessionEnded);
            }
            ReadyOutcome::EndedBeforeStart => {
                let pump_error = self.cleanup_dead_start(thread, live, replacing).await;
                return Err(StartError::EndedBeforeStart { pump_error });
            }
        }
        match self.register_attached_session(&thread, &live, holder) {
            AttachOutcome::Attached => {}
            AttachOutcome::Disconnected => {
                shutdown_live(live).await;
                return Err(StartError::ClientDisconnected);
            }
            AttachOutcome::Ended => {
                if replacing {
                    orchestration_notices::check_target(self, &thread, &live, None);
                }
                shutdown_live(live).await;
                return Err(StartError::SessionEnded);
            }
            AttachOutcome::RuntimeDied => {
                let pump_error = self.cleanup_dead_start(thread, live, replacing).await;
                return Err(StartError::DiedAfterStart { pump_error });
            }
        }
        self.builtin_mcp.hydrate_session(&thread).await;
        Ok((thread, live))
    }

    async fn pump(
        self: Arc<Self>,
        thread: ThreadId,
        mut events: broadcast::Receiver<Event>,
        task: JoinHandle<Result<(), String>>,
        live: Arc<Live>,
        ready: watch::Sender<Option<SessionEpoch>>,
    ) {
        #[cfg(feature = "workspace")]
        let mut github = github::Tracker::new(&self, &live);
        let mut bg_work_rx = live
            .background_work
            .as_ref()
            .map(tiechui_runtime::BackgroundWork::subscribe);
        loop {
            #[cfg(feature = "workspace")]
            let next = tokio::select! {
                event = events.recv() => event,
                result = github.next() => {
                    github.received(result).await;
                    continue;
                }
                () = wait_background_work_idle(&mut bg_work_rx) => {
                    self.try_close_idle_pending(&thread, &live);
                    continue;
                }
            };
            #[cfg(not(feature = "workspace"))]
            let next = tokio::select! {
                event = events.recv() => event,
                () = wait_background_work_idle(&mut bg_work_rx) => {
                    self.try_close_idle_pending(&thread, &live);
                    continue;
                }
            };
            match next {
                Ok(event) => {
                    #[cfg(feature = "workspace")]
                    github.observe(&event.event).await;
                    #[cfg(feature = "workspace")]
                    self.before_forward_bot_event(&thread, &live, &event.event)
                        .await;
                    self.forward_event(&thread, &live.projection, &ready, event);
                    live.applied.notify_waiters();
                }
                Err(broadcast::error::RecvError::Lagged(count)) => {
                    eprintln!("chui app-server: {}: {count} events were dropped", thread.0);
                    let (core, next_rx) = live.state.resync();
                    self.apply_resync(&thread, &live, &ready, core, count);
                    match next_rx {
                        Some(rx) => events = rx,
                        None => break,
                    }
                }
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
        let error = match task.await {
            Ok(Ok(())) => None,
            Ok(Err(error)) => Some(error),
            Err(error) => Some(error.to_string()),
        };
        self.finish_pump_exit(thread, &live, error);
    }

    fn finish_pump_exit(
        self: &Arc<Self>,
        thread: ThreadId,
        live: &Arc<Live>,
        error: Option<String>,
    ) {
        let outcome = if error.is_some() {
            tiechui_protocol::NotificationOutcome::Failed
        } else {
            tiechui_protocol::NotificationOutcome::Stopped
        };
        live.revoke_bot_credential();
        self.bot_sessions.unregister_session_context(&thread);
        let dropped = {
            let mut sessions = lock(&self.sessions);
            let same = sessions
                .get(&thread)
                .is_some_and(|cur| Arc::ptr_eq(cur, live));
            let dropped = if !live.shutdown.is_cancelled() && same {
                sessions.remove(&thread);
                let line = notification_line(
                    "session/closed",
                    SessionClosed {
                        thread_id: thread.clone(),
                        error: error.clone(),
                    },
                );
                Some(self.enqueue_broadcast(&line))
            } else {
                None
            };
            *lock(&live.pump_exit) = Some(PumpExit {
                error,
                closed_notified: dropped.is_some(),
            });
            dropped
        };
        if let Some(dropped) = dropped {
            self.remove_clients(dropped);
        }
        if !live.shutdown.is_cancelled() {
            self.orchestration
                .withdraw_access(&thread, Some(&live.projection));
            orchestration_notices::on_session_terminated(self, &thread, live, outcome);
            self.orchestration.notices.recheck_origin(live);
        }
        live.applied.notify_waiters();
        self.touch();
    }

    #[cfg(feature = "workspace")]
    async fn before_forward_bot_event(
        self: &Arc<Self>,
        thread: &ThreadId,
        live: &Arc<Live>,
        event: &EventKind,
    ) {
        match event {
            EventKind::TurnStarted { turn } if !bot_memory::is_consolidation_summary_turn(turn) => {
                let hub = self.bot_sessions.clone();
                let tid = thread.clone();
                let cwd = live.cwd.clone();
                let _ =
                    tokio::task::spawn_blocking(move || hub.begin_memory_turn(&tid, &cwd)).await;
            }
            EventKind::TurnCompleted { turn }
                if !bot_memory::is_consolidation_summary_turn(turn) =>
            {
                let hub = self.bot_sessions.clone();
                let tid = thread.clone();
                let _ = tokio::task::spawn_blocking(move || hub.finish_memory_turn(&tid)).await;
                if live.origin.is_none() {
                    bots::maybe_complete_first_run(self, thread, &live.cwd, turn).await;
                }
            }
            _ => {}
        }
    }

    fn apply_resync(
        self: &Arc<Self>,
        thread: &ThreadId,
        live: &Arc<Live>,
        ready: &watch::Sender<Option<SessionEpoch>>,
        core: SessionProjection,
        dropped: u64,
    ) {
        let dropped_clients = {
            let mut projection = lock(&live.projection);
            let (seq, epoch) = projection.rebuild_from(core);
            let line = notification_line(
                "session/resync",
                SessionResync {
                    thread_id: thread.clone(),
                    seq,
                    dropped,
                },
            );
            let dropped_clients = self.enqueue_broadcast(&line);
            if epoch.is_some() {
                ready.send_replace(epoch);
            }
            dropped_clients
        };
        self.remove_clients(dropped_clients);
        self.orchestration
            .access
            .reemit_for_projection(self, thread, &live.projection);
        live.applied.notify_waiters();
        self.touch();
        self.finish_forwarded_event(thread, live, true, true);
    }

    pub(super) fn emit_synthetic_event_if(
        self: &Arc<Self>,
        thread: &ThreadId,
        projection: &Mutex<Projection>,
        event_kind: EventKind,
        should_emit: impl FnOnce(&Projection) -> bool,
    ) {
        let dropped_clients = {
            let mut proj = lock(projection);
            if !should_emit(&proj) {
                return;
            }
            let event = Event {
                submission_id: None,
                thread_id: thread.clone(),
                epoch: proj.epoch(),
                event: event_kind,
            };
            let (seq, event_json) = proj.apply_with_replay(&event, Instant::now());
            let line = session_event_notification_line(seq, &event_json);
            self.enqueue_broadcast(&line)
        };
        self.remove_clients(dropped_clients);
        self.touch();
    }

    pub(super) fn emit_synthetic_event(self: &Arc<Self>, thread: &ThreadId, event_kind: EventKind) {
        let Some(live) = self.live(thread).ok() else {
            return;
        };
        let may_idle = may_become_idle_event(&event_kind);
        self.emit_synthetic_event_if(thread, &live.projection, event_kind, |_| true);
        live.applied.notify_waiters();
        if may_idle {
            self.finish_forwarded_event(thread, &live, false, true);
        }
    }

    fn forward_event(
        self: &Arc<Self>,
        thread: &ThreadId,
        projection: &Mutex<Projection>,
        ready: &watch::Sender<Option<SessionEpoch>>,
        event: Event,
    ) {
        let is_thread_started = matches!(&event.event, EventKind::ThreadStarted { .. });
        let settled = is_settled_event(&event.event);
        let may_idle = may_become_idle_event(&event.event);
        #[cfg(feature = "workspace")]
        let worktree_hook = matches!(
            &event.event,
            EventKind::TurnStarted { .. }
                | EventKind::TurnCompleted { .. }
                | EventKind::ApprovalRequested { .. }
                | EventKind::ApprovalResolved { .. }
        );
        #[cfg(not(feature = "workspace"))]
        let worktree_hook = false;
        let active_live = (may_idle || worktree_hook)
            .then(|| self.live(thread).ok())
            .flatten();
        #[cfg(feature = "workspace")]
        let hook_event = worktree_hook.then(|| event.event.clone());
        #[cfg(feature = "workspace")]
        let wake_bot_memory = should_wake_bot_memory(may_idle, &event.event);
        let (dropped_clients, title_texts) = {
            let mut projection = lock(projection);
            let title_texts = projection.take_initial_title_trigger(&event);
            let (seq, event_json) = projection.apply_with_replay(&event, Instant::now());
            let epoch = projection.take_ready(&event);
            let line = session_event_notification_line(seq, &event_json);
            let dropped_clients = self.enqueue_broadcast(&line);
            if epoch.is_some() {
                ready.send_replace(epoch);
            }
            (dropped_clients, title_texts)
        };
        self.remove_clients(dropped_clients);
        if is_thread_started {
            self.orchestration
                .access
                .reemit_for_projection(self, thread, projection);
        }
        if settled && let (Some(texts), Some(live)) = (title_texts, &active_live) {
            textgen::spawn_session_title(
                self.clone(),
                live.path.clone(),
                texts,
                self.shutdown.child_token(),
            );
        }
        #[cfg(feature = "workspace")]
        if let (Some(ev), Some(live)) = (hook_event, &active_live) {
            bot_worktrees::on_session_event(self, live, &ev);
        }
        self.touch();
        if let Some(live) = active_live {
            self.finish_forwarded_event(thread, &live, settled, may_idle);
        }
        #[cfg(feature = "workspace")]
        maybe_wake_bot_memory(self, wake_bot_memory);
    }

    fn finish_forwarded_event(
        self: &Arc<Self>,
        thread: &ThreadId,
        live: &Arc<Live>,
        settled: bool,
        may_idle: bool,
    ) {
        if may_idle {
            orchestration_notices::check_target(self, thread, live, None);
            self.orchestration.notices.recheck_origin(live);
            if self.try_close_idle_pending(thread, live) {
                return;
            }
        }
        if settled {
            self.settle(thread, live);
        }
    }

    fn take_idle_pending_session(
        self: &Arc<Self>,
        thread: &ThreadId,
        live: &Arc<Live>,
    ) -> IdlePendingAction {
        let mut opening = lock(&self.opening);
        let mut sessions = lock(&self.sessions);
        let same = sessions
            .get(thread)
            .is_some_and(|cur| Arc::ptr_eq(cur, live));
        if !same || live.shutdown.is_cancelled() || self.is_close_blocked(thread, live, &sessions) {
            return IdlePendingAction::None;
        }
        let should_close = {
            let clients = lock(&live.clients);
            clients.has_no_holders() && clients.close_pending
        };
        if !should_close {
            return IdlePendingAction::None;
        }
        let path = live.path.clone();
        match self.take_session_reserved(&mut opening, &mut sessions, thread, path) {
            Err(rx) => IdlePendingAction::WaitReleased(rx),
            Ok(None) => IdlePendingAction::None,
            Ok(Some((reservation, removed))) => {
                if !removed.has_in_flight_end_snapshots() {
                    removed.revoke_bot_credential();
                    removed.shutdown.cancel();
                    removed.applied.notify_waiters();
                }
                IdlePendingAction::CloseNow(removed, reservation.into_owned(self.clone()))
            }
        }
    }

    fn notify_session_closed_if_absent(
        self: &Arc<Self>,
        thread_id: ThreadId,
        error: Option<String>,
    ) {
        if self.shutdown.is_cancelled() {
            return;
        }
        let dropped = {
            let sessions = lock(&self.sessions);
            if sessions.contains_key(&thread_id) {
                None
            } else {
                let line = notification_line("session/closed", SessionClosed { thread_id, error });
                Some(self.enqueue_broadcast(&line))
            }
        };
        if let Some(dropped) = dropped {
            self.remove_clients(dropped);
        }
        self.touch();
    }

    fn notify_background_closed(self: &Arc<Self>, thread_id: ThreadId) {
        self.notify_session_closed_if_absent(thread_id, None);
        self.notify("sessions/changed", Value::Null);
    }

    pub(super) fn try_close_idle_pending(
        self: &Arc<Self>,
        thread: &ThreadId,
        live: &Arc<Live>,
    ) -> bool {
        match self.take_idle_pending_session(thread, live) {
            IdlePendingAction::None => false,
            IdlePendingAction::WaitReleased(rx) => {
                if let Some(rt) = self.runtime_handle() {
                    let server = self.clone();
                    let thread_id = thread.clone();
                    let live = live.clone();
                    rt.spawn(async move {
                        let _ = rx.await;
                        server.try_close_idle_pending(&thread_id, &live);
                    });
                }
                false
            }
            IdlePendingAction::CloseNow(live, reservation) => {
                let thread_id = thread.clone();
                self.orchestration.notices.recheck_origin(&live);
                if let Some(rt) = self.runtime_handle() {
                    let server = self.clone();
                    rt.spawn(async move {
                        live.wait_for_end_snapshots().await;
                        shutdown_live(live).await;
                        server.notify_background_closed(thread_id);
                        drop(reservation);
                    });
                } else {
                    live.revoke_bot_credential();
                    live.shutdown.cancel();
                    live.applied.notify_waiters();
                    self.notify_background_closed(thread_id);
                    drop(reservation);
                }
                true
            }
        }
    }

    fn next_submission_id(&self) -> SubmissionId {
        let seq = self.next_submission.fetch_add(1, Ordering::Relaxed);
        SubmissionId(format!("app-{}-{seq}", self.boot_id))
    }

    async fn submit_from_client(
        self: &Arc<Self>,
        client_id: u64,
        inbound_seq: u64,
        thread: &ThreadId,
        op: Op,
    ) -> Result<SubmitResult, rpc::Error> {
        if let Op::InputState { blocked } = op {
            return self
                .set_client_input_state(client_id, inbound_seq, thread, blocked)
                .await;
        }
        if let Op::SwitchRuntime {
            runtime,
            model,
            thinking,
            runtime_options,
        } = op
        {
            let config = SessionConfigParams {
                model,
                thinking,
                runtime_options,
                mode: None,
            };
            return self
                .switch_runtime(
                    Some(ClientRequest {
                        client_id,
                        seq: inbound_seq,
                    }),
                    ReplaceKeeper::Nobody,
                    thread,
                    runtime,
                    config,
                )
                .await
                .map(|(result, _)| result);
        }
        if let Op::Branch { ref entry_id } = op {
            let live = self.live(thread)?;
            if live.history.is_some() {
                return self
                    .branch_to(
                        ClientRequest {
                            client_id,
                            seq: inbound_seq,
                        },
                        &live,
                        entry_id.clone(),
                    )
                    .await;
            }
        }
        self.submit(thread, op).await
    }

    pub(super) async fn load_runtime_models(
        &self,
        runtime: &str,
        refresh: bool,
    ) -> Result<tiechui_protocol::app::RuntimeModelsResult, rpc::Error> {
        if runtime == tiechui_protocol::DEFAULT_RUNTIME {
            let home = self.home.clone();
            return blocking(move |_| runtime_models::native_models(&home)).await;
        }
        let driver = self
            .runtimes
            .driver(runtime)
            .ok_or_else(|| invalid(format!("unknown runtime {runtime}")))?
            .clone();
        self.runtime_models
            .get(
                driver,
                self.runtimes.launch().clone(),
                refresh,
                self.shutdown.clone(),
            )
            .await
            .map_err(internal)
    }

    async fn runtime_models(&self, params: Value) -> Reply {
        let params: RuntimeModelsParams = parse(params)?;
        let runtime = params.runtime.trim();
        if runtime.is_empty() {
            return Err(invalid("runtime must not be empty"));
        }
        self.load_runtime_models(runtime, params.refresh)
            .await
            .and_then(value)
    }

    async fn runtime_limits(self: &Arc<Self>, params: Value) -> Reply {
        let params: tiechui_protocol::RuntimeLimitsParams = parse(params)?;
        let runtime = params.runtime.trim();
        if runtime.is_empty() {
            return Err(invalid("runtime must not be empty"));
        }
        let driver = self.limits_driver(runtime)?;
        if params.refresh
            && let Some(driver) = driver
            && let Some(updated) = self.refresh_runtime_limits(runtime, driver).await?
        {
            return value(updated);
        }
        value(self.runtime_limits.get(runtime))
    }

    fn limits_driver(
        &self,
        runtime: &str,
    ) -> Result<Option<Arc<dyn tiechui_runtime::Driver>>, rpc::Error> {
        if runtime == tiechui_protocol::DEFAULT_RUNTIME {
            return Ok(None);
        }
        self.runtimes
            .driver(runtime)
            .cloned()
            .map(Some)
            .ok_or_else(|| invalid(format!("unknown runtime {runtime}")))
    }

    async fn refresh_runtime_limits(
        self: &Arc<Self>,
        runtime: &str,
        driver: Arc<dyn tiechui_runtime::Driver>,
    ) -> Result<Option<tiechui_protocol::RuntimeLimits>, rpc::Error> {
        let queried = runtime_limits::query_driver(
            driver,
            self.runtimes.launch().clone(),
            self.shutdown.clone(),
        )
        .await
        .map_err(internal)?;
        let Some(windows) = queried else {
            return Ok(None);
        };
        let (updated, changed) = self.runtime_limits.replace(runtime, windows);
        if changed {
            self.notify(runtime_limits::RUNTIME_LIMITS_CHANGED, updated.clone());
        }
        Ok(Some(updated))
    }

    async fn validate_switch_target(
        &self,
        target: &str,
        config: &SessionConfigParams,
    ) -> Result<(), rpc::Error> {
        let caps = self.require_handoff(target)?;
        validate_option_capabilities(
            target,
            caps,
            config.thinking,
            config.runtime_options.as_ref(),
        )?;
        if target == tiechui_protocol::DEFAULT_RUNTIME
            && let Some(model) = &config.model
        {
            self.validate_native_model(model).await?;
        }
        Ok(())
    }

    async fn validate_native_model(&self, model: &str) -> Result<(), rpc::Error> {
        let (provider, id) = model
            .split_once('/')
            .filter(|(provider, id)| !provider.is_empty() && !id.is_empty())
            .ok_or_else(|| invalid("expected <provider>/<id>"))?;
        let home = self.home.clone();
        let provider = provider.to_owned();
        let id = id.to_owned();
        let raw = model.to_owned();
        tokio::task::spawn_blocking(move || {
            let providers = tiechui_config::load_providers(&home.join("providers.toml"))
                .map_err(|e| internal(e.to_string()))?;
            let Some(provider_cfg) = providers.get(&provider) else {
                return Err(invalid(format!("unknown provider {provider}")));
            };
            if !provider_cfg
                .models
                .iter()
                .any(|candidate| candidate.id == id && candidate.context_window > 0)
            {
                return Err(invalid(format!("unknown model {raw}")));
            }
            Ok(())
        })
        .await
        .map_err(internal)?
    }

    async fn prepare_runtime_switch(&self, live: &Live, target: &str) -> Result<(), rpc::Error> {
        self.check_runtime_available(target).await?;
        live.wait_for_end_snapshots().await;
        check_runtime_switch_safety(live)
    }

    async fn acquire_switch_plan<'a>(
        &'a self,
        initiator: Option<ClientRequest>,
        thread: &ThreadId,
        target: &str,
    ) -> Result<SwitchPlan<'a>, rpc::Error> {
        loop {
            let guard = self.reloading.lock().await;
            let live = self.live(thread)?;
            ensure_switch_runtime_ready(&live)?;
            if target == live.runtime {
                drop(guard);
                return Ok(SwitchPlan::SameRuntime(live));
            }
            self.prepare_runtime_switch(&live, target).await?;
            match self.try_take_for_replace(guard, thread, &live, initiator)? {
                ReplaceTake::Taken(lease) => return Ok(SwitchPlan::Replace(live, lease)),
                ReplaceTake::Wait(rx) => {
                    let _ = rx.await;
                }
                ReplaceTake::Retry => continue,
            }
        }
    }

    async fn switch_runtime(
        self: &Arc<Self>,
        initiator: Option<ClientRequest>,
        keeper: ReplaceKeeper,
        thread: &ThreadId,
        target: String,
        config: SessionConfigParams,
    ) -> Result<(SubmitResult, Option<RuntimeHandoff>), rpc::Error> {
        let target = normalize_switch_target(&target);
        self.validate_switch_target(&target, &config).await?;
        let handoff = match self.acquire_switch_plan(initiator, thread, &target).await? {
            SwitchPlan::SameRuntime(live) => {
                self.apply_same_runtime_switch(thread, &live, config)
                    .await?;
                None
            }
            SwitchPlan::Replace(live, lease) => {
                let origin = SessionOrigin::Switch {
                    from_runtime: live.runtime.clone(),
                    from_thread_id: live.external_id.clone(),
                };
                self.replace_runtime(&live, &target, config, origin, keeper, *lease)
                    .await?
            }
        };
        Ok((
            SubmitResult {
                submission_id: self.next_submission_id(),
            },
            handoff,
        ))
    }

    async fn apply_same_runtime_switch(
        &self,
        thread: &ThreadId,
        live: &Arc<Live>,
        config: SessionConfigParams,
    ) -> Result<(), rpc::Error> {
        if let Some(model) = config.model
            && live.capabilities.model
        {
            let (provider, model_id) = parse_switch_model(&live.runtime, &model)?;
            self.apply_tracked_setting(
                thread,
                live,
                Op::SetModel {
                    provider,
                    model: model_id,
                },
            )
            .await?;
        }
        if let Some(level) = config.thinking {
            self.apply_tracked_setting(thread, live, Op::SetThinking { level })
                .await?;
        }
        if let Some(options) = config.runtime_options {
            self.apply_tracked_setting(thread, live, Op::SetRuntimeOptions { options })
                .await?;
        }
        Ok(())
    }

    fn require_handoff(&self, runtime: &str) -> Result<RuntimeCapabilities, rpc::Error> {
        let caps = self
            .runtimes
            .capabilities(runtime)
            .ok_or_else(|| invalid(format!("unknown runtime {runtime}")))?;
        if !caps.handoff {
            return Err(unsupported(runtime, "switch_runtime"));
        }
        Ok(caps)
    }

    async fn check_runtime_available(&self, target: &str) -> Result<(), rpc::Error> {
        if target != tiechui_protocol::DEFAULT_RUNTIME {
            let driver = self
                .runtimes
                .driver(target)
                .ok_or_else(|| invalid(format!("unknown runtime {target}")))?
                .clone();
            let probe = tokio::select! {
                biased;
                () = self.shutdown.cancelled() => return Err(internal("session ended")),
                probe = driver.probe(self.runtimes.launch()) => probe,
            };
            if !probe.available {
                return Err(internal(
                    probe
                        .reason
                        .unwrap_or_else(|| format!("runtime {target} is not available")),
                ));
            }
        }

        Ok(())
    }

    /// Starts the previous runtime again; tells the clients when that fails too.
    async fn restore_after_switch_failure(
        self: &Arc<Self>,
        thread: &ThreadId,
        path: PathBuf,
        restore: RuntimeReload,
        reservation: PathReservation<'_>,
        switch_error: Option<String>,
    ) {
        let restored = self
            .start(
                Options::default(),
                Open::Path(path),
                restore.epoch,
                Some(restore.projection),
                AttachHolder::Replace {
                    carried: Box::new(restore.carried),
                    keeper: restore.keeper,
                },
            )
            .await;
        let reason = match restored {
            Ok((_, live)) => {
                if self.is_live_registered(thread, &live) {
                    if lock(&live.clients).input_state_dirty() {
                        let _ = self.sync_input_state(thread, &live).await;
                    }
                    reservation.finish(PathOutcome::Opened(&live));
                    orchestration_notices::recheck_session(self, thread);
                }
                return;
            }
            Err(StartError::SessionEnded | StartError::ClientDisconnected) => return,
            Err(StartError::DiedAfterStart { pump_error }) => pump_error,
            Err(StartError::EndedBeforeStart { .. } | StartError::Rpc(_)) => switch_error,
        };
        self.notify_session_closed_if_absent(thread.clone(), reason);
    }

    async fn replace_runtime(
        self: &Arc<Self>,
        live: &Arc<Live>,
        target: &str,
        config: SessionConfigParams,
        origin: SessionOrigin,
        keeper: ReplaceKeeper,
        lease: ReplaceLease<'_>,
    ) -> Result<Option<RuntimeHandoff>, rpc::Error> {
        let ReplaceLease {
            _reloading: guard,
            carried,
            close_guard,
            retention: _switch_guard,
            reservation,
        } = lease;
        let thread = &live.thread_id;
        let path = live.path.clone();
        let projection = live.projection.clone();
        let epoch = SessionEpoch(lock(&projection).epoch().0 + 1);
        shutdown_live(live.clone()).await;

        let reload = RuntimeReload {
            epoch,
            projection: projection.clone(),
            carried: carried.clone(),
            keeper,
        };
        let started = self
            .start_switched_runtime(&path, target, config, origin, reload)
            .await;

        let (_, reloaded, handoff) = match started {
            Ok(started) => started,
            Err(error) => {
                let switch_error = match &error {
                    StartError::SessionEnded | StartError::ClientDisconnected => {
                        return Err(error.into_rpc());
                    }
                    StartError::DiedAfterStart { pump_error } => {
                        self.notify_session_closed_if_absent(thread.clone(), pump_error.clone());
                        return Err(error.into_rpc());
                    }
                    StartError::EndedBeforeStart { pump_error } => pump_error.clone(),
                    StartError::Rpc(rpc) => Some(rpc.message.clone()),
                };
                let restore = RuntimeReload {
                    epoch: SessionEpoch(epoch.0 + 1),
                    projection,
                    carried,
                    keeper,
                };
                self.restore_after_switch_failure(thread, path, restore, reservation, switch_error)
                    .await;
                return Err(error.into_rpc());
            }
        };

        drop(_switch_guard);
        if !self.is_live_registered(thread, &reloaded) {
            return Err(internal("session ended"));
        }
        if lock(&reloaded.clients).input_state_dirty() {
            let _ = self.sync_input_state(thread, &reloaded).await;
        }
        let seq = lock(&reloaded.projection).seq;
        self.notify(
            "session/resync",
            SessionResync {
                thread_id: thread.clone(),
                seq,
                dropped: 0,
            },
        );
        self.notify("sessions/changed", Value::Null);
        reservation.finish(PathOutcome::Opened(&reloaded));
        drop(close_guard);
        drop(guard);
        orchestration_notices::recheck_session(self, thread);
        Ok(handoff)
    }

    async fn start_switched_runtime(
        self: &Arc<Self>,
        path: &Path,
        target: &str,
        config: SessionConfigParams,
        origin: SessionOrigin,
        reload: RuntimeReload,
    ) -> Result<(ThreadId, Arc<Live>, Option<RuntimeHandoff>), StartError> {
        if target == tiechui_protocol::DEFAULT_RUNTIME
            && let SessionOrigin::Switch {
                from_runtime,
                from_thread_id,
            } = origin
        {
            return self
                .start_native_switch(path, config, from_runtime, from_thread_id, reload)
                .await;
        }
        let (epoch, projection, holder) = unpack_reload(reload);
        self.start_external(
            target,
            ExternalOpen::From {
                path: path.to_path_buf(),
                origin,
            },
            config,
            epoch,
            projection,
            holder,
        )
        .await
    }

    async fn start_native_switch(
        self: &Arc<Self>,
        path: &Path,
        config: SessionConfigParams,
        from_runtime: String,
        from_thread_id: Option<String>,
        reload: RuntimeReload,
    ) -> Result<(ThreadId, Arc<Live>, Option<RuntimeHandoff>), StartError> {
        if self.shutdown.is_cancelled() {
            return Err(StartError::SessionEnded);
        }
        let (epoch, projection, holder) = unpack_reload(reload);
        let override_model = config.model.clone();
        let override_thinking = config.thinking;
        let path_buf = path.to_path_buf();
        let from_rt = from_runtime.clone();
        let handoff = tokio::select! {
            biased;
            () = self.shutdown.cancelled() => return Err(StartError::SessionEnded),
            res = blocking(move |cancel| {
                let mut store = SessionStore::open(&path_buf, cancel).map_err(|e| e.to_string())?;
                let handoff = tiechui_runtime::handoff::build_handoff(
                    &store,
                    &from_rt,
                    from_thread_id.as_deref(),
                    tiechui_protocol::DEFAULT_RUNTIME,
                    None,
                    true,
                );
                persist_runtime_switch(
                    &mut store,
                    &from_rt,
                    tiechui_protocol::DEFAULT_RUNTIME,
                    handoff.as_ref(),
                    cancel,
                )
                .map_err(|e| e.to_string())?;
                Ok(handoff)
            }) => res?,
        };
        let options = chui_options(config.model, None, config.mode);
        let started = self
            .start(
                options,
                Open::Path(path.to_path_buf()),
                epoch,
                projection,
                holder,
            )
            .await;
        let (thread, live) = match started {
            Ok(pair) => pair,
            Err(error) => {
                rollback_runtime_switch(path, &from_runtime).await;
                return Err(error);
            }
        };
        if let Err(error) = self
            .apply_native_switch_overrides(&thread, &live, override_model, override_thinking)
            .await
        {
            self.force_close_reserved(&thread).await;
            rollback_runtime_switch(path, &from_runtime).await;
            return Err(StartError::Rpc(error));
        }
        Ok((thread, live, handoff))
    }

    async fn apply_native_switch_overrides(
        &self,
        thread: &ThreadId,
        live: &Arc<Live>,
        model: Option<String>,
        thinking: Option<tiechui_protocol::ThinkingLevel>,
    ) -> Result<(), rpc::Error> {
        if let Some(model) = model {
            let parsed = crate::exec::parse_model(&model).map_err(|(_, m)| invalid(m))?;
            self.apply_tracked_setting(
                thread,
                live,
                Op::SetModel {
                    provider: parsed.provider,
                    model: parsed.model.0,
                },
            )
            .await?;
        }
        if let Some(level) = thinking {
            self.apply_tracked_setting(thread, live, Op::SetThinking { level })
                .await?;
        }
        Ok(())
    }

    async fn set_client_input_state(
        &self,
        client_id: u64,
        inbound_seq: u64,
        thread: &ThreadId,
        blocked: bool,
    ) -> Result<SubmitResult, rpc::Error> {
        let live = self.live(thread)?;
        {
            let connected = lock(&self.clients);
            let is_connected = connected.contains_key(&client_id);
            lock(&live.clients).apply_input_state(client_id, inbound_seq, is_connected, blocked);
        }
        let id = match self.sync_input_state(thread, &live).await? {
            Some(id) => id,
            None => self.next_submission_id(),
        };
        Ok(SubmitResult { submission_id: id })
    }

    async fn sync_input_state(
        &self,
        thread: &ThreadId,
        live: &Arc<Live>,
    ) -> Result<Option<SubmissionId>, rpc::Error> {
        let _guard = live.input_sync.lock().await;
        let mut last = None;
        loop {
            let desired = {
                let clients = lock(&live.clients);
                let desired = !clients.input_blockers.is_empty();
                if desired == clients.effective_input_blocked {
                    return Ok(last);
                }
                desired
            };
            let id = self
                .send_submission(thread, live, Op::InputState { blocked: desired }, false)
                .await?;
            lock(&live.clients).effective_input_blocked = desired;
            last = Some(id);
        }
    }

    fn try_intercept_submit(
        &self,
        thread: &ThreadId,
        op: &Op,
    ) -> Result<Option<SubmitResult>, rpc::Error> {
        if let Op::ApprovalResponse {
            approval_id,
            decision,
            ..
        } = op
        {
            let handled =
                self.builtin_mcp
                    .try_answer_approval(thread, approval_id, decision.clone())
                    || self
                        .orchestration
                        .try_answer_access(thread, approval_id, decision)?;
            if handled {
                return Ok(Some(SubmitResult {
                    submission_id: self.next_submission_id(),
                }));
            }
        }
        if let Op::CommandInput { name, data } = op
            && name == "subagents"
            && self.builtin_mcp.try_stop_from_command(thread, data)
        {
            return Ok(Some(SubmitResult {
                submission_id: self.next_submission_id(),
            }));
        }
        Ok(None)
    }

    async fn submit(&self, thread: &ThreadId, op: Op) -> Result<SubmitResult, rpc::Error> {
        if let Some(result) = self.try_intercept_submit(thread, &op)? {
            return Ok(result);
        }
        let (live, expected_epoch) = self.live_with_epoch(thread)?;
        let is_interrupt = matches!(op, Op::Interrupt { .. } | Op::InterruptIdle);
        #[cfg(feature = "workspace")]
        let op = self.prepare_bot_submission(thread, &live, op).await?;
        let res = self
            .submit_with_normalizer(thread, live, expected_epoch, op, media::normalize_op)
            .await;
        if is_interrupt {
            self.orchestration.withdraw_access(thread, None);
        }
        res
    }

    #[cfg(feature = "workspace")]
    async fn prepare_bot_submission(
        &self,
        thread: &ThreadId,
        live: &Arc<Live>,
        op: Op,
    ) -> Result<Op, rpc::Error> {
        let Op::UserInput {
            mut content,
            delivery,
            client_id,
        } = op
        else {
            return Ok(op);
        };
        let home = self.home.clone();
        let cwd = live.cwd.clone();
        let is_bot_session = tokio::task::spawn_blocking(move || {
            tiechui_workspace::bot_for_cwd(&home, &cwd).is_some()
        })
        .await
        .unwrap_or(false);
        if !is_bot_session {
            return Ok(Op::UserInput {
                content,
                delivery,
                client_id,
            });
        }
        bots::require_bots_enabled(self)?;
        if live.runtime != tiechui_protocol::DEFAULT_RUNTIME {
            let hub = self.bot_sessions.clone();
            let tid = thread.clone();
            let cwd = live.cwd.clone();
            if let Ok(Some(update_xml)) =
                tokio::task::spawn_blocking(move || hub.take_context_update_for_cwd(&tid, &cwd))
                    .await
            {
                content.insert(0, tiechui_protocol::InputContent::Text { text: update_xml });
            }
        }
        Ok(Op::UserInput {
            content,
            delivery,
            client_id,
        })
    }

    async fn submit_with_normalizer<F, Fut>(
        &self,
        thread: &ThreadId,
        live: Arc<Live>,
        expected_epoch: SessionEpoch,
        op: Op,
        normalize: F,
    ) -> Result<SubmitResult, rpc::Error>
    where
        F: FnOnce(Op, CancellationToken) -> Fut,
        Fut: std::future::Future<Output = Result<Op, rpc::Error>>,
    {
        let op = normalize(op, live.shutdown.child_token()).await?;
        let (id, _) = self
            .send_submission_at_epoch(thread, &live, Some(expected_epoch), op, false)
            .await?;
        Ok(SubmitResult { submission_id: id })
    }

    pub(super) async fn submit_with_receipt(
        &self,
        live: &Arc<Live>,
        expected_epoch: SessionEpoch,
        op: Op,
        track: bool,
    ) -> Result<(SubmissionId, Option<tiechui_core::SubmissionReceipt>), rpc::Error> {
        #[cfg(feature = "workspace")]
        let op = self
            .prepare_bot_submission(&live.thread_id, live, op)
            .await?;
        let op = media::normalize_op(op, live.shutdown.child_token()).await?;
        self.send_submission_at_epoch(&live.thread_id, live, Some(expected_epoch), op, track)
            .await
    }

    async fn submit_tracked(
        &self,
        thread: &ThreadId,
        live: &Arc<Live>,
        expected_epoch: Option<SessionEpoch>,
        op: Op,
    ) -> Result<SubmissionId, rpc::Error> {
        self.send_submission_at_epoch(thread, live, expected_epoch, op, true)
            .await
            .map(|(id, _)| id)
    }

    async fn send_submission(
        &self,
        thread: &ThreadId,
        live: &Arc<Live>,
        op: Op,
        track: bool,
    ) -> Result<SubmissionId, rpc::Error> {
        self.send_submission_at_epoch(thread, live, None, op, track)
            .await
            .map(|(id, _)| id)
    }

    async fn send_submission_at_epoch(
        &self,
        thread: &ThreadId,
        live: &Arc<Live>,
        expected_epoch: Option<SessionEpoch>,
        op: Op,
        track: bool,
    ) -> Result<(SubmissionId, Option<tiechui_core::SubmissionReceipt>), rpc::Error> {
        let id = self.next_submission_id();
        #[cfg(feature = "workspace")]
        let starts_turn = matches!(op, Op::UserInput { .. } | Op::Retry | Op::RunCommand { .. });
        #[cfg(feature = "workspace")]
        let _checkout_gate = if starts_turn {
            Some(self.checkout_gate.read().await)
        } else {
            None
        };
        let (epoch, receipt) = if let Some(expected) = expected_epoch {
            let sessions = lock(&self.sessions);
            let same_live = sessions
                .get(thread)
                .is_some_and(|active| Arc::ptr_eq(active, live) && !active.shutdown.is_cancelled());
            if !same_live {
                return Err(if live.shutdown.is_cancelled() {
                    internal("session ended")
                } else {
                    invalid("session changed while processing request")
                });
            }
            let mut proj = lock(&live.projection);
            if proj.epoch() != expected {
                return Err(invalid("session epoch changed while processing request"));
            }
            let receipt = live.state.register_receipt(id.clone());
            if track {
                proj.track_submission(id.clone());
            }
            (expected, receipt)
        } else {
            let mut proj = lock(&live.projection);
            let receipt = track
                .then(|| live.state.register_receipt(id.clone()))
                .flatten();
            if track {
                proj.track_submission(id.clone());
            }
            (proj.epoch(), receipt)
        };
        if live
            .submissions
            .send(Box::new(Submission {
                id: id.clone(),
                thread_id: thread.clone(),
                epoch,
                op,
            }))
            .await
            .is_err()
        {
            if track {
                lock(&live.projection).untrack_submission(&id);
            }
            return Err(internal("session ended"));
        }
        #[cfg(feature = "workspace")]
        drop(_checkout_gate);
        let mut receipt_outcome = None;
        if let Some(receipt) = receipt {
            let outcome = tokio::select! {
                biased;
                res = receipt.recv() => res,
                _ = live.shutdown.cancelled() => tiechui_core::SubmissionReceipt::Closed,
            };
            receipt_outcome = Some(outcome);
            match outcome {
                tiechui_core::SubmissionReceipt::Accepted => {}
                tiechui_core::SubmissionReceipt::QueueApplied
                | tiechui_core::SubmissionReceipt::QueueRejected(_) => {
                    let watermark = live.state.watermark();
                    wait_projection(live, |projection| projection.applied_through(watermark))
                        .await?;
                    if let tiechui_core::SubmissionReceipt::QueueRejected(error) = outcome {
                        return Err(rpc::Error {
                            code: QUEUE_ERROR_CODE,
                            message: error.to_string(),
                            data: Some(json!(error)),
                        });
                    }
                }
                tiechui_core::SubmissionReceipt::EpochMismatch => {
                    if track {
                        lock(&live.projection).untrack_submission(&id);
                    }
                    return Err(invalid("session epoch changed while processing request"));
                }
                tiechui_core::SubmissionReceipt::Rejected(message) => {
                    if track {
                        lock(&live.projection).untrack_submission(&id);
                        return Err(invalid(message));
                    }
                }
                tiechui_core::SubmissionReceipt::Closed => {
                    if track {
                        lock(&live.projection).untrack_submission(&id);
                    }
                    return Err(internal("session ended"));
                }
            }
        }
        Ok((id, receipt_outcome))
    }

    fn record_client_close_locked(&self, client_id: u64, thread: &ThreadId, inbound_seq: u64) {
        let connected = lock(&self.clients).contains_key(&client_id);
        lock(&self.client_closes).record(client_id, thread, inbound_seq, connected);
    }

    fn try_close_for_client(
        &self,
        client_id: u64,
        inbound_seq: u64,
        thread: &ThreadId,
        keep_running: bool,
    ) -> CloseClientStep<'_> {
        let mut opening = lock(&self.opening);
        let mut sessions = lock(&self.sessions);
        self.record_client_close_locked(client_id, thread, inbound_seq);
        let Some(live) = sessions.get(thread).cloned() else {
            return CloseClientStep::Done;
        };
        let path = live.path.clone();
        if let Some(rx) = wait_if_path_reserved(&mut opening, &path) {
            return CloseClientStep::Wait(rx);
        }
        let busy = keep_running && self.is_close_blocked(thread, &live, &sessions);
        let (should_close, needs_sync) =
            lock(&live.clients).close_client(client_id, inbound_seq, keep_running, busy);
        if should_close {
            match self.reserve_removed_session(&mut opening, &mut sessions, thread, path) {
                Some((reservation, removed)) => CloseClientStep::Close(reservation, removed),
                None => CloseClientStep::Done,
            }
        } else if needs_sync {
            CloseClientStep::Sync(live)
        } else {
            CloseClientStep::Done
        }
    }

    async fn close_for_client(
        self: &Arc<Self>,
        client_id: u64,
        inbound_seq: u64,
        thread: &ThreadId,
        keep_running: bool,
    ) {
        loop {
            match self.try_close_for_client(client_id, inbound_seq, thread, keep_running) {
                CloseClientStep::Wait(rx) => {
                    let _ = rx.await;
                }
                CloseClientStep::Close(_reservation, live) => {
                    if let Some(waiter) = &live.end_snapshots {
                        waiter.wait().await;
                    }
                    self.orchestration
                        .withdraw_access(thread, Some(&live.projection));
                    shutdown_live(live.clone()).await;
                    orchestration_notices::on_session_terminated(
                        self,
                        thread,
                        &live,
                        tiechui_protocol::NotificationOutcome::Stopped,
                    );
                    self.orchestration.notices.recheck_origin(&live);
                    return;
                }
                CloseClientStep::Sync(live) => {
                    let _ = self.sync_input_state(thread, &live).await;
                    return;
                }
                CloseClientStep::Done => return,
            }
        }
    }

    fn try_force_close(
        &self,
        thread: &ThreadId,
    ) -> Result<Option<(PathReservation<'_>, Arc<Live>)>, oneshot::Receiver<()>> {
        let mut opening = lock(&self.opening);
        let mut sessions = lock(&self.sessions);
        let Some(live) = sessions.get(thread).cloned() else {
            return Ok(None);
        };
        self.take_session_reserved(&mut opening, &mut sessions, thread, live.path.clone())
    }

    async fn force_close(&self, thread: &ThreadId) {
        loop {
            match self.try_force_close(thread) {
                Err(rx) => {
                    let _ = rx.await;
                }
                Ok(Some((_reservation, live))) => {
                    self.orchestration
                        .withdraw_access(thread, Some(&live.projection));
                    shutdown_live(live.clone()).await;
                    self.orchestration.notices.recheck_origin(&live);
                    return;
                }
                Ok(None) => return,
            }
        }
    }

    async fn force_close_reserved(&self, thread: &ThreadId) {
        let Some(live) = lock(&self.sessions).remove(thread) else {
            return;
        };
        self.orchestration
            .withdraw_access(thread, Some(&live.projection));
        shutdown_live(live.clone()).await;
        self.orchestration.notices.recheck_origin(&live);
    }

    /// Starts the session again from its file, so configuration and modules reload.
    async fn reload_for(
        self: &Arc<Self>,
        thread: &ThreadId,
        initiator: Option<ClientRequest>,
    ) -> Result<Arc<Live>, rpc::Error> {
        self.reload_inner(thread, initiator, Options::default())
            .await
    }

    async fn acquire_reload_lease(
        &self,
        thread: &ThreadId,
        initiator: Option<ClientRequest>,
    ) -> Result<(Arc<Live>, ReplaceLease<'_>), rpc::Error> {
        loop {
            let guard = self.reloading.lock().await;
            let live = self.live(thread)?;
            live.wait_for_end_snapshots().await;
            match self.try_take_for_replace(guard, thread, &live, initiator)? {
                ReplaceTake::Taken(lease) => return Ok((live, *lease)),
                ReplaceTake::Wait(rx) => {
                    let _ = rx.await;
                }
                ReplaceTake::Retry => continue,
            }
        }
    }

    async fn reload_inner(
        self: &Arc<Self>,
        thread: &ThreadId,
        initiator: Option<ClientRequest>,
        options: Options,
    ) -> Result<Arc<Live>, rpc::Error> {
        let keeper = initiator.map_or(ReplaceKeeper::Nobody, ReplaceKeeper::Client);
        self.reload_inner_raw(thread, keeper, options)
            .await
            .map_err(|err| err.rpc)
    }

    fn handle_reload_start_error(
        self: &Arc<Self>,
        thread: &ThreadId,
        err: StartError,
    ) -> ReloadError {
        let reason = match &err {
            StartError::SessionEnded | StartError::ClientDisconnected => None,
            StartError::DiedAfterStart { pump_error }
            | StartError::EndedBeforeStart { pump_error } => Some(pump_error.clone()),
            StartError::Rpc(error) => Some(Some(error.message.clone())),
        };
        let closed_notified = reason.is_some();
        if let Some(reason) = reason {
            self.orchestration.withdraw_access(thread, None);
            self.notify_session_closed_if_absent(thread.clone(), reason);
        }
        ReloadError {
            rpc: err.into_rpc(),
            closed_notified,
        }
    }

    async fn reload_inner_raw(
        self: &Arc<Self>,
        thread: &ThreadId,
        keeper: ReplaceKeeper,
        options: Options,
    ) -> Result<Arc<Live>, ReloadError> {
        let initiator = keeper.client();
        let (live, lease) = self
            .acquire_reload_lease(thread, initiator)
            .await
            .map_err(|rpc| ReloadError {
                rpc,
                closed_notified: false,
            })?;
        let ReplaceLease {
            _reloading: guard,
            carried,
            close_guard,
            retention: _reload_guard,
            reservation,
        } = lease;
        let generation = self.config_gen.load(Ordering::SeqCst);
        let epoch = SessionEpoch(lock(&live.projection).epoch().0 + 1);
        shutdown_live(live.clone()).await;
        let reloaded = match self
            .start(
                options,
                Open::Path(live.path.clone()),
                epoch,
                Some(live.projection.clone()),
                AttachHolder::Replace {
                    carried: Box::new(carried),
                    keeper,
                },
            )
            .await
        {
            Ok((_, reloaded)) => reloaded,
            Err(err) => return Err(self.handle_reload_start_error(thread, err)),
        };
        drop(_reload_guard);
        if !self.is_live_registered(thread, &reloaded) {
            let closed_notified = lock(&reloaded.pump_exit)
                .as_ref()
                .is_some_and(|exit| exit.closed_notified);
            return Err(ReloadError {
                rpc: internal("session ended"),
                closed_notified,
            });
        }
        if lock(&reloaded.clients).input_state_dirty() {
            let _ = self.sync_input_state(thread, &reloaded).await;
        }
        if self.config_gen.load(Ordering::SeqCst) != generation {
            reloaded.stale.store(true, Ordering::SeqCst);
            self.settle(thread, &reloaded);
        }
        reservation.finish(PathOutcome::Opened(&reloaded));
        drop(close_guard);
        drop(guard);
        orchestration_notices::recheck_session(self, thread);
        if initiator.is_some_and(|req| !lock(&self.clients).contains_key(&req.client_id)) {
            return Err(ReloadError {
                rpc: internal("client disconnected"),
                closed_notified: false,
            });
        }
        Ok(reloaded)
    }

    #[cfg(test)]
    fn merge_reloaded_clients(
        &self,
        thread: &ThreadId,
        reloaded: &Arc<Live>,
        carried: SessionClients,
        initiator: Option<u64>,
    ) -> (bool, bool) {
        let mut sessions = lock(&self.sessions);
        if !sessions
            .get(thread)
            .is_some_and(|cur| Arc::ptr_eq(cur, reloaded))
        {
            return (true, false);
        }
        let keeper = initiator.map_or(ReplaceKeeper::Nobody, |client_id| {
            ReplaceKeeper::Client(ClientRequest { client_id, seq: 0 })
        });
        if matches!(
            self.attach_replace_clients(thread, reloaded, carried, keeper, &sessions),
            AttachOutcome::Ended
        ) {
            sessions.remove(thread);
            reloaded.revoke_bot_credential();
            reloaded.shutdown.cancel();
            reloaded.applied.notify_waiters();
            return (true, false);
        }
        (false, lock(&reloaded.clients).input_state_dirty())
    }

    async fn dispatch_providers(self: &Arc<Self>, method: &str, params: Value) -> Reply {
        let archiving = params["key"] == "sessions.archive_after_days";
        let worktree_cleanup = method == "config/update" && worktree_cleanup_key(&params);
        let runtime_config = method == "config/update" && runtime_config_key(&params);
        let idle_compaction =
            method == "config/update" && params["key"] == "claude.idle_compaction";
        #[cfg(feature = "workspace")]
        let bot_config_key = (method == "config/update")
            .then(|| params["key"].as_str().map(str::to_owned))
            .flatten();
        let reply = providers::handle(&self.home, method, params).await;
        if reply.is_ok() {
            if idle_compaction || method == "providers/reload" {
                let path = self.home.join("config.toml");
                let enabled = blocking(move |_| crate::setup::user_config(&path))
                    .await?
                    .claude
                    .idle_compaction;
                self.claude_idle_compaction
                    .send_if_modified(|old| std::mem::replace(old, enabled) != enabled);
            }
            if method == "providers/reload" {
                self.await_idle_refresh().await;
            } else if providers::edits(method) || runtime_config {
                self.refresh();
            }
            if archiving {
                self.sweep.notify_one();
            }
            if worktree_cleanup {
                self.invalidate_and_wake_worktree_cleanup();
            }
            #[cfg(feature = "workspace")]
            self.after_bot_provider_or_config_edit(method, bot_config_key.as_deref())
                .await;
        }
        reply
    }

    #[cfg(feature = "workspace")]
    async fn after_bot_provider_or_config_edit(self: &Arc<Self>, method: &str, key: Option<&str>) {
        if key == Some("bots.enabled") {
            let _ = bots::broadcast_bots_changed(self).await;
        }
        let wake = providers::edits(method)
            || method == "providers/reload"
            || matches!(
                key,
                Some(
                    "bots.enabled"
                        | "bots.memory.idle_secs"
                        | "bots.memory.cooldown_secs"
                        | "lightweight_model"
                        | "model"
                )
            );
        if wake {
            bot_memory::wake_sweep(self);
        }
    }

    fn mark_open_sessions_stale(&self) -> Vec<(ThreadId, Arc<Live>)> {
        self.config_gen.fetch_add(1, Ordering::SeqCst);
        let open: Vec<_> = lock(&self.sessions)
            .iter()
            .map(|(thread, live)| (thread.clone(), live.clone()))
            .collect();
        for (_, live) in &open {
            live.stale.store(true, Ordering::SeqCst);
        }
        open
    }

    /// Marks each open session stale so it reloads the changed configuration.
    fn refresh(self: &Arc<Self>) {
        for (thread, live) in self.mark_open_sessions_stale() {
            self.settle(&thread, &live);
        }
    }

    async fn await_idle_refresh(self: &Arc<Self>) {
        for (thread, live) in self.mark_open_sessions_stale() {
            if !is_reload_busy(&live) && live.stale.swap(false, Ordering::SeqCst) {
                self.reload_or_close(thread).await;
            }
        }
    }

    async fn reload_or_close(self: &Arc<Self>, thread: ThreadId) {
        if let Err(error) = self
            .reload_inner_raw(&thread, ReplaceKeeper::Nobody, Options::default())
            .await
            && !error.closed_notified
        {
            self.notify_session_closed_if_absent(thread, Some(error.rpc.message));
        }
    }

    /// Reloads a stale session, unless that would cut off a turn, an approval, a compaction
    /// or queued input; it is tried again as each ends.
    fn settle(self: &Arc<Self>, thread: &ThreadId, live: &Live) {
        if is_reload_busy(live) || !live.stale.swap(false, Ordering::SeqCst) {
            return;
        }
        let server = self.clone();
        let thread = thread.clone();
        tokio::spawn(async move {
            server.reload_or_close(thread).await;
        });
    }

    async fn lock_history(
        &self,
        live: &Arc<Live>,
    ) -> Result<tokio::sync::MutexGuard<'_, ()>, rpc::Error> {
        let guard = self.reloading.lock().await;
        if !Arc::ptr_eq(&self.live(&live.thread_id)?, live) {
            return Err(invalid("session changed while processing request"));
        }
        live.check_history_idle()?;
        Ok(guard)
    }

    /// Copies the branch through the named turn into a new session and opens it.
    async fn fork(
        self: &Arc<Self>,
        client_id: u64,
        inbound_seq: u64,
        params: Value,
    ) -> Result<HolderLease, rpc::Error> {
        let params: TurnParams = parse(params)?;
        let live = self.live(&params.thread_id)?;
        let req = ClientRequest {
            client_id,
            seq: inbound_seq,
        };
        let (thread, live) = self.fork_session(&live, req, params.item_id).await?;
        Ok(HolderLease {
            thread,
            live,
            client_id,
            open_seq: inbound_seq,
            prev_close_pending: false,
            started_here: true,
            pending: false,
        })
    }

    async fn fork_session(
        self: &Arc<Self>,
        live: &Arc<Live>,
        req: ClientRequest,
        item_id: String,
    ) -> Result<(ThreadId, Arc<Live>), rpc::Error> {
        let (store, end, origin) = self.fork_source(live, item_id).await?;
        let home = self.home.clone();
        let (forked, inherited) = blocking(move |cancel| {
            let fork = store.fork(&end, cancel).map_err(|e| e.to_string())?;
            let inherited = turns::inherit_fork_rewind(&home, &fork, cancel);
            Ok((fork.path().to_owned(), inherited))
        })
        .await?;
        self.start_fork(
            AttachHolder::Open(req),
            &live.runtime,
            forked,
            origin,
            inherited,
        )
        .await
    }

    async fn fork_source(
        &self,
        live: &Arc<Live>,
        item: String,
    ) -> Result<(SessionStore, String, Option<SessionOrigin>), rpc::Error> {
        live.wait_for_end_snapshots().await;
        let path = live.path.clone();
        let external = live.history.is_some();
        let (store, turn, end) = blocking(move |cancel| {
            let store = SessionStore::open_read_only(&path, cancel).map_err(|e| e.to_string())?;
            let (turn, end) = turn_end(&store, &item, external)?;
            Ok((store, turn, end))
        })
        .await?;
        let origin = match &live.history {
            Some(history) => {
                let _guard = self.lock_history(live).await?;
                Some(history.fork(turn, end.clone()).await.map_err(internal)?)
            }
            None => None,
        };
        Ok((store, end, origin))
    }

    async fn start_fork(
        self: &Arc<Self>,
        holder: AttachHolder,
        runtime: &str,
        forked: PathBuf,
        origin: Option<SessionOrigin>,
        inherited: Result<(), String>,
    ) -> Result<(ThreadId, Arc<Live>), rpc::Error> {
        let external = origin.is_some();
        let mut started = match (inherited, origin) {
            (Err(error), _) => Err(internal(error)),
            (Ok(()), Some(origin)) => self
                .start_external(
                    runtime,
                    ExternalOpen::From {
                        path: forked.clone(),
                        origin,
                    },
                    SessionConfigParams::default(),
                    SessionEpoch(0),
                    None,
                    holder,
                )
                .await
                .map(|(thread, live, _)| (thread, live))
                .map_err(StartError::into_rpc),
            (Ok(()), None) => self
                .start(
                    Options::default(),
                    Open::Path(forked.clone()),
                    SessionEpoch(0),
                    None,
                    holder,
                )
                .await
                .map_err(StartError::into_rpc),
        };
        if external
            && let Err(error) = &mut started
            && let Err(cleanup) = tokio::fs::remove_file(&forked).await
        {
            error.message = format!(
                "{}; failed to remove incomplete fork {}: {cleanup}",
                error.message,
                forked.display()
            );
        }
        started
    }

    /// Moves the session to just before the named turn and answers once the replay has been
    /// sent, so the next input carries the new epoch and replaces the turn.
    async fn branch(self: &Arc<Self>, client_id: u64, inbound_seq: u64, params: Value) -> Reply {
        let params: TurnParams = parse(params)?;
        let live = self.live(&params.thread_id)?;
        let path = live.path.clone();
        let item = params.item_id.clone();
        let target = blocking(move |cancel| {
            let store = SessionStore::open_read_only(&path, cancel).map_err(|e| e.to_string())?;
            let entry = user_entry(&store, &item)?;
            Ok(entry
                .parent_id
                .clone()
                .unwrap_or_else(|| store.header().id.clone()))
        })
        .await?;
        value(
            self.branch_to(
                ClientRequest {
                    client_id,
                    seq: inbound_seq,
                },
                &live,
                target,
            )
            .await?,
        )
    }

    async fn acquire_branch_replace_lease<'a>(
        &'a self,
        mut guard: tokio::sync::MutexGuard<'a, ()>,
        live: &Arc<Live>,
        req: ClientRequest,
    ) -> Result<ReplaceLease<'a>, rpc::Error> {
        loop {
            match self.try_take_for_replace(guard, &live.thread_id, live, Some(req))? {
                ReplaceTake::Taken(lease) => return Ok(*lease),
                ReplaceTake::Wait(rx) => {
                    let _ = rx.await;
                    guard = self.reloading.lock().await;
                }
                ReplaceTake::Retry => return Err(internal("session ended")),
            }
        }
    }

    async fn branch_external_history(
        self: &Arc<Self>,
        req: ClientRequest,
        live: &Arc<Live>,
        history: &SessionHistory,
        entry_id: String,
    ) -> Result<SubmitResult, rpc::Error> {
        live.wait_for_end_snapshots().await;
        let guard = self.lock_history(live).await?;
        let submission_id = self.next_submission_id();
        if let Some(origin) = history
            .branch(entry_id, submission_id.clone())
            .await
            .map_err(internal)?
        {
            let lease = self.acquire_branch_replace_lease(guard, live, req).await?;
            self.replace_runtime(
                live,
                &live.runtime,
                SessionConfigParams::default(),
                origin,
                ReplaceKeeper::Nobody,
                lease,
            )
            .await?;
        } else {
            let watermark = live.state.watermark();
            wait_projection(live, |projection| projection.applied_through(watermark)).await?;
        }
        Ok(SubmitResult { submission_id })
    }

    async fn branch_to(
        self: &Arc<Self>,
        req: ClientRequest,
        live: &Arc<Live>,
        entry_id: String,
    ) -> Result<SubmitResult, rpc::Error> {
        if let Some(history) = &live.history {
            return self
                .branch_external_history(req, live, history, entry_id)
                .await;
        }
        let before = lock(&live.projection).epoch();
        let submitted = self
            .submit(&live.thread_id, Op::Branch { entry_id })
            .await?;
        live.started
            .clone()
            .wait_for(|epoch| epoch.is_some_and(|epoch| epoch.0 > before.0))
            .await
            .map_err(|_| internal("session ended"))?;
        Ok(submitted)
    }

    /// Archives sessions whose last message is older than `sessions.archive_after_days`, at start,
    /// daily and when the setting changes, notifying `session/archived` for each.
    async fn archive_inactive(self: Arc<Self>) {
        loop {
            let home = self.home.clone();
            let open: Vec<_> = lock(&self.sessions)
                .values()
                .map(|live| live.path.clone())
                .collect();
            let pending_ids = self.orchestration.notices.pending_recipient_ids();
            match blocking(move |cancel| {
                auto_archive::archive_before(&home, &open, &pending_ids, cancel)
            })
            .await
            {
                Ok(archived) => {
                    for path in archived {
                        self.notify(
                            "session/archived",
                            ArchiveParams {
                                path: path.display().to_string(),
                                archived: true,
                            },
                        );
                    }
                }
                Err(error) => eprintln!("chui app-server: archiving: {}", error.message),
            }
            tokio::select! {
                () = tokio::time::sleep(Duration::from_secs(24 * 60 * 60)) => {}
                () = self.sweep.notified() => {}
            }
        }
    }

    async fn rename(self: &Arc<Self>, params: Value) -> Reply {
        let params: RenameParams = parse(params)?;
        let reply = update_meta(params.path, move |meta| meta.title = params.title).await?;
        self.notify("sessions/changed", Value::Null);
        Ok(reply)
    }

    async fn archive(self: &Arc<Self>, params: Value) -> Reply {
        let params: ArchiveParams = parse(params)?;
        let now = tiechui_session::now_ms();
        let reply = update_meta(params.path, move |meta| {
            if params.archived {
                meta.archived_at = Some(now);
                meta.restored_at = None;
            } else if meta.archived_at.take().is_some() {
                meta.restored_at = Some(now);
            }
        })
        .await?;
        self.notify("sessions/changed", Value::Null);
        Ok(reply)
    }

    async fn mark(&self, params: Value) -> Reply {
        let params: MarkParams = parse(params)?;
        update_meta(params.path, move |meta| {
            if let Some(pinned) = params.pinned {
                meta.pinned = pinned;
            }
            if let Some(unread) = params.unread {
                meta.unread = unread;
            }
        })
        .await
    }

    async fn trash(self: &Arc<Self>, params: Value) -> Reply {
        let params: TrashParams = parse(params)?;
        let path = PathBuf::from(&params.path);
        let entry = trashed_entry_path(&path);
        let policy = params.worktree_policy.unwrap_or_default();
        #[cfg(feature = "workspace")]
        let plan = self.prepare_session_trash(&path, &entry, policy).await?;
        #[cfg(feature = "workspace")]
        if let Some(entry) = plan.confirm_dirty {
            return value(TrashResult {
                path: params.path,
                trashed: false,
                needs_worktree_confirm: true,
                worktree: Some(entry),
                worktree_removed: false,
            });
        }
        let live_target = self.by_path(&entry);
        let deleted_id = match &live_target {
            Some((thread, _)) => Some(thread.clone()),
            None => self.tracked_closed_thread_id(&path).await,
        };
        if let Some((thread, _)) = &live_target {
            self.force_close(thread).await;
        }
        #[cfg(feature = "workspace")]
        let (moved, worktree, worktree_removed) = self.execute_session_trash(path, plan).await?;
        #[cfg(not(feature = "workspace"))]
        let (moved, worktree, worktree_removed) = {
            let _ = policy;
            let home = self.home.clone();
            let moved = blocking(move |cancel| move_session_to_trash(&home, &path, cancel)).await?;
            (moved, None, false)
        };
        orchestration_notices::on_user_delete(
            self,
            deleted_id.as_ref(),
            live_target.as_ref().map(|(_, live)| live.as_ref()),
        );
        let reply = value(TrashResult {
            path: moved.display().to_string(),
            trashed: true,
            needs_worktree_confirm: false,
            worktree,
            worktree_removed,
        })?;
        self.notify("sessions/changed", Value::Null);
        Ok(reply)
    }

    async fn tracked_closed_thread_id(&self, path: &Path) -> Option<ThreadId> {
        if !self.orchestration.notices.has_tracked() {
            return None;
        }
        let path = path.to_path_buf();
        tokio::task::spawn_blocking(move || tiechui_session::read_header(&path).ok())
            .await
            .ok()
            .flatten()
            .map(|header| ThreadId(header.id))
    }

    #[cfg(feature = "workspace")]
    async fn prepare_session_trash(
        &self,
        path: &Path,
        entry: &Path,
        policy: TrashWorktreePolicy,
    ) -> Result<workspace::TrashPlan, rpc::Error> {
        let home = self.home.clone();
        let path = path.to_path_buf();
        let live_info = self
            .by_path(entry)
            .map(|(thread, live)| (thread.0, live.cwd.clone()));
        let live_sessions = self.live_session_cwds();
        blocking(move |cancel| {
            workspace::plan_session_trash(&home, &path, live_info, policy, &live_sessions, cancel)
        })
        .await
    }

    #[cfg(feature = "workspace")]
    async fn execute_session_trash(
        &self,
        path: PathBuf,
        plan: workspace::TrashPlan,
    ) -> Result<
        (
            PathBuf,
            Option<tiechui_protocol::workspace::WorktreeEntry>,
            bool,
        ),
        rpc::Error,
    > {
        let home = self.home.clone();
        let remove_target = plan.remove_force.and_then(|force| {
            plan.worktree
                .as_ref()
                .map(|w| (PathBuf::from(&w.path), force))
        });
        let (moved, removed) = blocking(move |cancel| {
            let moved = move_session_to_trash(&home, &path, cancel)?;
            let removed = match remove_target {
                Some((wt_path, force)) => {
                    workspace::remove_trashed_worktree(&home, &wt_path, force)?
                }
                None => false,
            };
            let _ = tiechui_workspace::prune_orphan_worktree_records(&home);
            Ok((moved, removed))
        })
        .await?;
        if removed {
            self.prune_worktree_cleanup_cache();
        } else if plan.worktree.as_ref().is_some_and(|w| w.dirty) {
            self.invalidate_and_wake_worktree_cleanup();
        }
        Ok((moved, plan.worktree, removed))
    }

    fn invalidate_and_wake_worktree_cleanup(&self) {
        #[cfg(feature = "workspace")]
        {
            self.cleanup_gen.fetch_add(1, Ordering::AcqRel);
            *lock(&self.cleanup_status) = None;
        }
        self.worktree_sweep.notify_one();
    }

    #[cfg(feature = "workspace")]
    pub(super) fn prune_worktree_cleanup_cache(&self) {
        let mut guard = lock(&self.cleanup_status);
        if let Some(status) = guard.as_mut() {
            tiechui_workspace::prune_cleanup_status(&self.home, status);
        }
    }

    fn spawn_retention_sweep(self: &Arc<Self>) {
        if let Some(rt) = self.runtime_handle() {
            let server = self.clone();
            *lock(&self.retention_task) = Some(rt.spawn(server.retention_loop()));
        }
    }

    async fn retention_loop(self: Arc<Self>) {
        loop {
            if let Err(error) = self.run_retention_sweep().await {
                eprintln!("chui app-server: retention sweep: {}", error.message);
            }
            tokio::select! {
                () = self.shutdown.cancelled() => break,
                () = tokio::time::sleep(retention::SWEEP_INTERVAL) => {}
            }
        }
    }

    pub(super) async fn run_retention_sweep(
        &self,
    ) -> Result<tiechui_module_subagents::PruneReport, rpc::Error> {
        let _guard = self.retention_lock.lock().await;
        if self.shutdown.is_cancelled() {
            return Ok(tiechui_module_subagents::PruneReport::default());
        }
        let home = self.home.clone();
        let cancel = self.shutdown.clone();
        let coordinator = self.retention_coordinator.clone();
        tokio::task::spawn_blocking(move || {
            retention::sweep_with_coordinator(&home, &coordinator, &cancel)
        })
        .await
        .map_err(internal)?
        .map_err(internal)
    }

    #[cfg(feature = "workspace")]
    fn spawn_worktree_cleanup(self: &Arc<Self>) {
        if let Some(rt) = self.runtime_handle() {
            let server = self.clone();
            *lock(&self.cleanup_task) = Some(rt.spawn(server.clean_worktrees_loop()));
        }
    }

    #[cfg(feature = "workspace")]
    async fn clean_worktrees_loop(self: Arc<Self>) {
        let mut force = false;
        loop {
            if let Err(error) = self.run_worktree_cleanup_inner(force, false).await {
                eprintln!("chui app-server: worktree cleanup: {}", error.message);
            }
            tokio::select! {
                () = self.shutdown.cancelled() => break,
                () = tokio::time::sleep(Duration::from_secs(60 * 60)) => force = true,
                () = self.worktree_sweep.notified() => force = false,
            }
        }
    }

    #[cfg(feature = "workspace")]
    pub(super) async fn run_worktree_cleanup(
        &self,
        force: bool,
    ) -> Result<tiechui_protocol::workspace::WorktreeCleanupStatus, rpc::Error> {
        self.run_worktree_cleanup_inner(force, true).await
    }

    #[cfg(feature = "workspace")]
    async fn run_worktree_cleanup_inner(
        &self,
        force: bool,
        retry_on_stale: bool,
    ) -> Result<tiechui_protocol::workspace::WorktreeCleanupStatus, rpc::Error> {
        let _guard = self.cleanup_lock.lock().await;
        loop {
            let gen_before = self.cleanup_gen.load(Ordering::Acquire);
            if !force && let Some(cached) = lock(&self.cleanup_status).clone() {
                return Ok(cached);
            }
            let home = self.home.clone();
            let live = self.live_worktree_sessions();
            let status = blocking(move |_| workspace::sweep_worktrees(&home, &live)).await?;
            if self.cleanup_gen.load(Ordering::Acquire) == gen_before {
                *lock(&self.cleanup_status) = Some(status.clone());
                return Ok(status);
            }
            if !retry_on_stale {
                return Ok(status);
            }
        }
    }

    #[cfg(feature = "workspace")]
    pub(super) async fn worktree_cleanup_status(
        &self,
    ) -> Result<tiechui_protocol::workspace::WorktreeCleanupStatus, rpc::Error> {
        let mut status = self.run_worktree_cleanup(false).await?;
        let gen_now = self.cleanup_gen.load(Ordering::Acquire);
        tiechui_workspace::prune_cleanup_status(&self.home, &mut status);
        if self.cleanup_gen.load(Ordering::Acquire) == gen_now {
            *lock(&self.cleanup_status) = Some(status.clone());
        }
        Ok(status)
    }

    #[cfg(feature = "workspace")]
    fn live_worktree_sessions(&self) -> Vec<tiechui_workspace::LiveWorktreeSession> {
        lock(&self.sessions)
            .iter()
            .map(|(thread, live)| tiechui_workspace::LiveWorktreeSession {
                session_id: thread.0.clone(),
                cwd: live.cwd.clone(),
                path: Some(live.path.clone()),
                title: None,
            })
            .collect()
    }

    async fn turn(&self, method: &str, params: Value) -> Reply {
        if method == "turns/changes" {
            let params: TurnsChangesParams = parse(params)?;
            let live = self.live(&params.thread_id)?;
            if let Some(waiter) = &live.end_snapshots {
                waiter.wait().await;
            }
            let path = live.path.clone();
            let home = self.home.clone();
            return blocking(move |cancel| {
                turns::handle_batch(&home, &path, &params.item_ids, cancel)
            })
            .await;
        }
        let params: TurnParams = parse(params)?;
        let live = self.live(&params.thread_id)?;
        if turns::waits_for_end_snapshot(method)
            && let Some(waiter) = &live.end_snapshots
        {
            waiter.wait().await;
        }
        let path = live.path.clone();
        let home = self.home.clone();
        let method = method.to_owned();
        let live_sessions = self.live_session_cwds();
        blocking(move |cancel| {
            turns::handle(
                &home,
                &path,
                &method,
                &params.item_id,
                &live_sessions,
                cancel,
            )
        })
        .await
    }

    async fn session_rewind(
        self: &Arc<Self>,
        client_id: u64,
        inbound_seq: u64,
        params: Value,
    ) -> Reply {
        let params: SessionRewindParams = parse(params)?;
        let live = self.live(&params.thread_id)?;
        live.wait_for_end_snapshots().await;
        let path = live.path.clone();
        let home = self.home.clone();
        let item_id = params.item_id.clone();
        let mode = params.mode;
        let live_sessions = self.live_session_cwds();
        let prepared = blocking(move |cancel| {
            turns::prepare_session_rewind(&home, &path, &item_id, mode, &live_sessions, cancel)
        })
        .await?;
        let (at, discarded, snapshot_tree) = match prepared {
            turns::PreparedRewind::PatchConflicts {
                conflicts,
                commands,
            } => {
                return value(SessionRewindResult {
                    mode,
                    submission_id: None,
                    conflicts,
                    commands,
                });
            }
            turns::PreparedRewind::Proceed {
                at,
                discarded,
                snapshot_tree,
            } => (at, discarded, snapshot_tree),
        };
        let submitted = self
            .branch_to(
                ClientRequest {
                    client_id,
                    seq: inbound_seq,
                },
                &live,
                at.branch_target.clone(),
            )
            .await?;
        let commands = at.rewind_commands.clone();
        let conflicts = blocking(move |cancel| {
            turns::apply_session_rewind_files(
                mode,
                &at,
                &discarded,
                snapshot_tree.as_deref(),
                cancel,
            )
        })
        .await?;
        value(SessionRewindResult {
            mode,
            submission_id: Some(submitted.submission_id),
            conflicts,
            commands,
        })
    }

    fn live_session_cwds(&self) -> turns::LiveSessionList {
        #[cfg(feature = "workspace")]
        {
            lock(&self.sessions)
                .iter()
                .map(|(thread, live)| tiechui_workspace::LiveSessionCwd {
                    session_id: thread.0.clone(),
                    cwd: live.cwd.clone(),
                    path: Some(live.path.clone()),
                })
                .collect()
        }
        #[cfg(not(feature = "workspace"))]
        {
            Vec::new()
        }
    }

    fn is_close_blocked(
        &self,
        thread: &ThreadId,
        live: &Live,
        sessions: &HashMap<ThreadId, Arc<Live>>,
    ) -> bool {
        is_session_busy_or_waiting(live)
            || orchestration_notices::is_handoff_waiting_with_sessions(self, thread, live, sessions)
    }

    async fn trust(&self, params: Value) -> Reply {
        let params: TrustParams = parse(params)?;
        let home = self.home.clone();
        let allowed = blocking(move |cancel| {
            let cwd = PathBuf::from(&params.cwd)
                .canonicalize()
                .map_err(|e| format!("{}: {e}", params.cwd))?;
            let trust_cwd = crate::trust::effective_cwd(&home, &cwd);
            let store = crate::trust::store(&home);
            if let Some(allow) = params.allow {
                store
                    .set(&trust_cwd, Some(allow), cancel)
                    .map_err(|e| e.to_string())?;
            }
            store.get(&trust_cwd, cancel).map_err(|e| e.to_string())
        })
        .await?;
        value(TrustResult { allowed })
    }
}

enum SwitchTarget {
    Runtime,
    #[cfg(feature = "workspace")]
    Branch,
}

fn is_reload_busy(live: &Live) -> bool {
    live.inbox.has_pending()
        || lock(&live.projection).busy()
        || live.state.read_projection(SessionProjection::busy)
}

fn is_session_busy_or_waiting(live: &Live) -> bool {
    if live.has_background_work() || live.inbox.has_pending() {
        return true;
    }
    let core_busy = |core: &SessionProjection| {
        core.busy()
            || projection::has_active_subagent(core)
            || projection::has_pending_subagent_notifications(core)
    };
    core_busy(lock(&live.projection).core()) || live.state.read_projection(core_busy)
}

fn check_switch_safety(live: &Live, target: SwitchTarget) -> Result<(), &'static str> {
    let inbox_pending = live.inbox.has_pending();
    let projection = lock(&live.projection);
    let (core_approval, core_state, core_side_busy, core_busy) =
        live.state.read_projection(|core| {
            (
                core.has_pending_approval(),
                core.state(),
                core.side_busy(),
                core.busy(),
            )
        });
    if projection.has_pending_approval() || core_approval {
        return Err("存在待决审批");
    }
    if projection.state() == LiveState::Running || core_state == LiveState::Running {
        return Err("回合运行中");
    }
    if projection.has_active_subagent() || live.has_background_work() {
        return Err("后台子代理仍在运行");
    }
    if inbox_pending {
        return Err("当前会话忙");
    }
    if matches!(target, SwitchTarget::Runtime) {
        if projection.side_busy() || core_side_busy {
            return Err("旁路对话运行中");
        }
        return (!(projection.busy() || core_busy))
            .then_some(())
            .ok_or("当前会话忙");
    }
    Ok(())
}

fn persist_runtime_switch(
    store: &mut SessionStore,
    from: &str,
    to: &str,
    handoff: Option<&RuntimeHandoff>,
    cancel: &CancellationToken,
) -> Result<(), tiechui_session::SessionError> {
    store.append(tiechui_session::runtime_switch_entry(from, to), cancel)?;
    if let Some(handoff) = handoff {
        store.append(tiechui_runtime::handoff_entry(handoff), cancel)?;
    }
    tiechui_session::update_meta(store.path(), |meta| meta.runtime = Some(to.to_owned()))
}

async fn stored_external_runtime(path: &Path) -> Result<Option<String>, rpc::Error> {
    let path = path.to_owned();
    let runtime = blocking(move |cancel| {
        SessionStore::open_read_only(&path, cancel)
            .map(|store| tiechui_session::stored_runtime(&store))
            .map_err(|e| e.to_string())
    })
    .await?;
    Ok(runtime.filter(|runtime| runtime != tiechui_protocol::DEFAULT_RUNTIME))
}

#[cfg(feature = "workspace")]
fn should_wake_bot_memory(may_idle: bool, kind: &EventKind) -> bool {
    may_idle
        && !matches!(
            kind,
            EventKind::TurnStarted { turn } | EventKind::TurnCompleted { turn }
                if bot_memory::is_consolidation_summary_turn(turn)
        )
}

#[cfg(feature = "workspace")]
fn maybe_wake_bot_memory(server: &Server, wake: bool) {
    if wake {
        bot_memory::wake_sweep(server);
    }
}

fn is_settled_event(kind: &EventKind) -> bool {
    matches!(
        kind,
        EventKind::TurnCompleted { .. } | EventKind::CompactionEnded { .. }
    ) || projection::is_btw_settled(kind)
}

fn may_become_idle_event(kind: &EventKind) -> bool {
    is_settled_event(kind)
        || matches!(
            kind,
            EventKind::ApprovalResolved { .. } | EventKind::QueueUpdated { .. }
        )
        || matches!(
            kind,
            EventKind::Extension { name, .. } if name == tiechui_protocol::SUBAGENTS_EVENT
        )
}

fn trash_session_identity(path: &Path, cancel: &CancellationToken) -> Option<(String, PathBuf)> {
    #[cfg(feature = "workspace")]
    {
        turns::session_identity(path, cancel)
    }
    #[cfg(not(feature = "workspace"))]
    {
        if cancel.is_cancelled() {
            return None;
        }
        let header = tiechui_session::read_header(path).ok()?;
        Some((header.id, header.cwd))
    }
}

fn is_symlink_path(path: &Path) -> Result<bool, String> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => Ok(meta.file_type().is_symlink()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(format!("{}: {err}", path.display())),
    }
}

#[cfg(feature = "workspace")]
fn init_startup_bot_grants(home: &Path) {
    if std::fs::symlink_metadata(home.join("bots")).is_err() {
        return;
    }
    if let Err(error) = tiechui_workspace::init_bot_grants(home) {
        eprintln!("chui app-server: bot grants: {}", error.message);
    }
}

#[cfg(feature = "workspace")]
fn cleanup_session_grants(home: &Path, path: &Path, session_identity: &Option<(String, PathBuf)>) {
    if let Some((session_id, _)) = session_identity
        && let Err(error) = tiechui_workspace::delete_session_grants(home, session_id)
    {
        eprintln!(
            "chui app-server: failed to clean up bot grants for {}: {}",
            path.display(),
            error.message
        );
    }
}

fn move_session_to_trash(
    home: &Path,
    path: &Path,
    cancel: &CancellationToken,
) -> Result<PathBuf, String> {
    if is_symlink_path(path)? {
        return tiechui_session::trash(home, path).map_err(|e| e.to_string());
    }
    let rewind = turns::storage_of(home, path, cancel);
    let session_identity = trash_session_identity(path, cancel);
    let ptc_cleanup = match &session_identity {
        Some((session_id, _)) => {
            tiechui_module_ptc::prepare_session_store_cleanup(home, session_id, path, cancel)
                .map_err(|e| e.to_string())?
        }
        None => None,
    };
    #[cfg(feature = "workspace")]
    let checkpoint_target = session_identity.as_ref().and_then(|(session_id, cwd)| {
        let repo_root = if cwd.is_dir() {
            Some(cwd.clone())
        } else {
            tiechui_workspace::worktree_project_root(home, cwd)
        };
        repo_root.map(|root| (session_id.clone(), root))
    });
    let moved = tiechui_session::trash(home, path).map_err(|e| e.to_string())?;
    if let Some(rewind) = rewind {
        #[expect(
            clippy::disallowed_methods,
            reason = "moving rewind sidecar file to trash"
        )]
        std::fs::rename(&rewind, moved.with_extension("rewind"))
            .map_err(|e| format!("{}: {e}", rewind.display()))?;
    }
    if let Some(cleanup) = ptc_cleanup
        && let Err(error) = cleanup.commit()
    {
        eprintln!(
            "chui app-server: failed to clean up PTC store for {}: {error}",
            path.display()
        );
    }
    #[cfg(feature = "workspace")]
    cleanup_session_grants(home, path, &session_identity);
    #[cfg(feature = "workspace")]
    if let Some((session_id, repo_root)) = checkpoint_target {
        let env = workspace::git_env(home);
        let _ = tiechui_workspace::delete_session_checkpoint_refs(&repo_root, &session_id, &env);
    }
    Ok(moved)
}

fn worktree_cleanup_key(params: &Value) -> bool {
    matches!(
        params["key"].as_str(),
        Some("worktrees.auto_clean_idle_days" | "worktrees.auto_clean_on_session_delete")
    )
}

fn runtime_config_key(params: &Value) -> bool {
    const KEYS: [&str; 6] = [
        "lightweight_model",
        "permissions.classifier_model",
        "network.proxy",
        "network.no_proxy",
        "network.ca_cert",
        "ask.auto_continue_after_sec",
    ];
    params["key"]
        .as_str()
        .is_some_and(|key| KEYS.contains(&key))
}

async fn update_meta(
    path: String,
    change: impl FnOnce(&mut tiechui_session::Meta) + Send + 'static,
) -> Reply {
    blocking(move |_| {
        tiechui_session::update_meta(Path::new(&path), change).map_err(|e| e.to_string())
    })
    .await?;
    Ok(Value::Null)
}

/// The user message entry behind a turn's user message item: live items carry the entry
/// id, replayed ones append the content index.
fn user_entry<'a>(store: &'a SessionStore, item: &str) -> Result<&'a Entry, String> {
    let found = |id: &str| {
        store
            .path_to_root(id)
            .ok()
            .and_then(|path| path.last().copied())
    };
    let entry = found(item)
        .or_else(|| item.rsplit_once('-').and_then(|(id, _)| found(id)))
        .ok_or_else(|| format!("unknown message {item}"))?;
    if !starts_turn(entry) {
        return Err(format!("{item} is not a user message"));
    }
    Ok(entry)
}

/// The last entry of the turn the item opens, on the current branch.
fn turn_end(store: &SessionStore, item: &str, external: bool) -> Result<(TurnId, String), String> {
    let start = user_entry(store, item)?.id.clone();
    let branch = store
        .path_to_root(store.current_leaf().unwrap_or(&store.header().id))
        .map_err(|e| e.to_string())?;
    let index = branch
        .iter()
        .position(|entry| entry.id == start)
        .ok_or_else(|| format!("{item} is not on the current branch"))?;
    let end = branch[index + 1..]
        .iter()
        .take_while(|entry| !starts_turn(entry))
        .take_while(|entry| {
            !external || !matches!(
                &entry.kind, EntryKind::Custom { kind, .. }
                    if kind == tiechui_runtime::THREAD_ENTRY || kind == tiechui_session::RUNTIME_SWITCH_ENTRY
            )
        })
        .last()
        .unwrap_or(&branch[index]);
    Ok((TurnId(start), end.id.clone()))
}

fn requested_runtime(runtime: Option<&str>) -> Option<&str> {
    runtime.filter(|runtime| *runtime != tiechui_protocol::DEFAULT_RUNTIME)
}

fn canonical_session_path(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// The directory entry that `session/trash` moves: a symlink, not the session it points to.
fn trashed_entry_path(path: &Path) -> PathBuf {
    match (path.parent(), path.file_name()) {
        (Some(dir), Some(name)) => canonical_session_path(dir).join(name),
        _ => path.to_path_buf(),
    }
}

fn push_released_waiter(waiters: &mut Vec<OpenWaiter>) -> oneshot::Receiver<()> {
    let (tx, rx) = oneshot::channel();
    waiters.push(OpenWaiter::Released(tx));
    rx
}

fn wait_if_path_reserved(
    opening: &mut HashMap<PathBuf, Vec<OpenWaiter>>,
    path: &Path,
) -> Option<oneshot::Receiver<()>> {
    opening.get_mut(path).map(push_released_waiter)
}

fn end_pending_lease(client_id: u64, lease: &mut HolderLease) {
    if lease.pending {
        lock(&lease.live.clients).end_open(client_id, lease.open_seq);
        lease.pending = false;
    }
}

fn check_runtime_switch_safety(live: &Live) -> Result<(), rpc::Error> {
    check_switch_safety(live, SwitchTarget::Runtime)
        .map_err(|reason| invalid(format!("{reason}，无法切换运行时")))
}

fn ensure_switch_runtime_ready(live: &Live) -> Result<(), rpc::Error> {
    if !live.capabilities.handoff {
        return Err(unsupported(&live.runtime, "switch_runtime"));
    }
    check_runtime_switch_safety(live)
}

fn waiter_failure<T>(error: Option<&rpc::Error>) -> Result<OpenWaitResult<T>, rpc::Error> {
    match error {
        Some(err) => Err(err.clone()),
        None => Ok(OpenWaitResult::Retry),
    }
}

fn wake_closed_or_failed_waiters(waiters: Vec<OpenWaiter>, error: Option<&StartError>) {
    let peer_error = match error {
        None | Some(StartError::ClientDisconnected) | Some(StartError::SessionEnded) => None,
        Some(other) => Some(other.clone().into_rpc()),
    };
    for waiter in waiters {
        match waiter {
            OpenWaiter::Client { ready, .. } => {
                let _ = ready.send(waiter_failure(peer_error.as_ref()));
            }
            OpenWaiter::Headless(ready) => {
                let _ = ready.send(waiter_failure(peer_error.as_ref()));
            }
            OpenWaiter::Released(ready) => {
                let _ = ready.send(());
            }
        }
    }
}

fn unpack_reload(
    reload: RuntimeReload,
) -> (SessionEpoch, Option<Arc<Mutex<Projection>>>, AttachHolder) {
    (
        reload.epoch,
        Some(reload.projection),
        AttachHolder::Replace {
            carried: Box::new(reload.carried),
            keeper: reload.keeper,
        },
    )
}

fn normalize_switch_target(target: &str) -> String {
    let trimmed = target.trim();
    if trimmed.is_empty() {
        tiechui_protocol::DEFAULT_RUNTIME.to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn parse_switch_model(runtime: &str, raw: &str) -> Result<(String, String), rpc::Error> {
    if runtime != tiechui_protocol::DEFAULT_RUNTIME && !raw.contains('/') {
        return Ok((runtime.to_owned(), raw.to_owned()));
    }
    let parsed = crate::exec::parse_model(raw).map_err(|(_, m)| invalid(m))?;
    Ok((parsed.provider, parsed.model.0))
}

async fn rollback_runtime_switch(path: &Path, from_runtime: &str) {
    let path_buf = path.to_path_buf();
    let from_runtime = from_runtime.to_owned();
    let _ = blocking(move |cancel| {
        let mut store = SessionStore::open(&path_buf, cancel).map_err(|e| e.to_string())?;
        persist_runtime_switch(
            &mut store,
            tiechui_protocol::DEFAULT_RUNTIME,
            &from_runtime,
            None,
            cancel,
        )
        .map_err(|e| e.to_string())
    })
    .await;
}

fn chui_options(
    model: Option<String>,
    thinking: Option<tiechui_protocol::ThinkingLevel>,
    mode: Option<String>,
) -> Options {
    Options {
        model,
        thinking: thinking.map(|level| json!(level).as_str().unwrap_or_default().to_owned()),
        mode,
        ..Default::default()
    }
}

pub(super) fn project_session_cwds(home: &Path, cwd: &Path) -> Vec<PathBuf> {
    #[cfg(feature = "workspace")]
    {
        let mut cwds = vec![cwd.to_path_buf()];
        cwds.extend(
            tiechui_workspace::project_worktree_paths(home, cwd)
                .into_iter()
                .filter(|p| !tiechui_workspace::is_under_bots_root(home, p)),
        );
        cwds
    }
    #[cfg(not(feature = "workspace"))]
    {
        let _ = home;
        vec![cwd.to_path_buf()]
    }
}

pub(crate) fn is_non_bot_session_cwd(home: &Path, cwd: &Path) -> bool {
    #[cfg(feature = "workspace")]
    {
        !tiechui_workspace::is_under_bots_root(home, cwd)
    }
    #[cfg(not(feature = "workspace"))]
    {
        let _ = (home, cwd);
        true
    }
}

struct SummaryParts {
    thread_id: ThreadId,
    runtime: Option<String>,
    live: Option<LiveState>,
    path: String,
    cwd: String,
    worktree: Option<tiechui_protocol::app::SessionWorktree>,
    created_at: u64,
    modified: u64,
    first_message: String,
    title: Option<String>,
    archived_at: Option<u64>,
    parent: Option<String>,
    marks: SessionMarks,
    origin: Option<SessionOriginView>,
}

fn build_session_summary(parts: SummaryParts) -> SessionSummary {
    let runtime = parts
        .runtime
        .unwrap_or_else(|| tiechui_protocol::DEFAULT_RUNTIME.into());
    SessionSummary {
        capabilities: Some(tiechui_runtime::capabilities_of(&runtime)),
        runtime: Some(runtime),
        live: parts.live,
        thread_id: parts.thread_id,
        path: parts.path,
        cwd: parts.cwd,
        worktree: parts.worktree,
        created_at: parts.created_at,
        modified: parts.modified,
        first_message: parts.first_message,
        title: parts.title,
        archived_at: parts.archived_at,
        parent: parts.parent,
        marks: Some(parts.marks),
        origin: parts.origin,
    }
}

#[derive(Clone, Default)]
struct ResolvedOrigin {
    title: Option<String>,
    archived: bool,
}

pub(super) fn raw_origin_view(
    origin: Option<tiechui_session::SessionOrigin>,
) -> Option<SessionOriginView> {
    origin.map(|origin| SessionOriginView {
        session_id: ThreadId(origin.session_id),
        bot_id: origin.bot_id,
        title: None,
        archived: false,
    })
}

fn origin_display_title(title: Option<&str>, first_message: &str) -> Option<String> {
    title
        .filter(|value| !value.trim().is_empty())
        .or_else(|| (!first_message.trim().is_empty()).then_some(first_message))
        .map(str::to_owned)
}

fn is_plain_session_id(id: &str) -> bool {
    !id.is_empty()
        && id != "."
        && id != ".."
        && !id.contains('/')
        && !id.contains('\\')
        && !id.contains('\0')
}

fn session_subdirs<'a>(home: &Path, cached: &'a mut Option<Vec<PathBuf>>) -> &'a [PathBuf] {
    cached.get_or_insert_with(|| {
        let Ok(entries) = std::fs::read_dir(home.join("sessions")) else {
            return Vec::new();
        };
        let mut dirs: Vec<PathBuf> = entries
            .flatten()
            .filter(|entry| entry.file_type().is_ok_and(|ft| ft.is_dir()))
            .map(|entry| entry.path())
            .collect();
        dirs.sort();
        dirs
    })
}

fn resolve_origin_from_file(
    path: &Path,
    expected_id: &str,
    cancel: &CancellationToken,
) -> Option<ResolvedOrigin> {
    let header = tiechui_session::read_header(path).ok()?;
    if header.id != expected_id {
        return None;
    }
    let meta = tiechui_session::meta(path).ok().unwrap_or_default();
    let archived = meta.archived_at.is_some();
    let title = origin_display_title(meta.title.as_deref(), "").or_else(|| {
        tiechui_session::summary_without_text(path, cancel)
            .ok()
            .flatten()
            .and_then(|summary| origin_display_title(None, &summary.first_message))
    });
    Some(ResolvedOrigin { title, archived })
}

fn resolve_origin_on_disk(
    home: &Path,
    dirs: &mut Option<Vec<PathBuf>>,
    session_id: &str,
    cancel: &CancellationToken,
) -> ResolvedOrigin {
    if cancel.is_cancelled() || !is_plain_session_id(session_id) {
        return ResolvedOrigin::default();
    }
    let file_name = format!("{session_id}.jsonl");
    for dir in session_subdirs(home, dirs) {
        if cancel.is_cancelled() {
            return ResolvedOrigin::default();
        }
        let candidate = dir.join(&file_name);
        if std::fs::symlink_metadata(&candidate).is_ok_and(|meta| meta.is_file())
            && let Some(resolved) = resolve_origin_from_file(&candidate, session_id, cancel)
        {
            return resolved;
        }
    }
    ResolvedOrigin::default()
}

fn apply_session_origins(
    out: &mut [SessionSummary],
    mut lookup: impl FnMut(&str) -> ResolvedOrigin,
) {
    if !out.iter().any(|item| item.origin.is_some()) {
        return;
    }
    let mut cache: HashMap<String, ResolvedOrigin> = out
        .iter()
        .map(|item| {
            (
                item.thread_id.0.clone(),
                ResolvedOrigin {
                    title: origin_display_title(item.title.as_deref(), &item.first_message),
                    archived: item.archived_at.is_some(),
                },
            )
        })
        .collect();
    for item in out.iter_mut() {
        let Some(origin) = item.origin.as_mut() else {
            continue;
        };
        let resolved = cache
            .entry(origin.session_id.0.clone())
            .or_insert_with(|| lookup(&origin.session_id.0))
            .clone();
        origin.title = resolved.title;
        origin.archived = resolved.archived;
    }
}

pub(super) fn fill_session_origins(
    home: &Path,
    out: &mut [SessionSummary],
    cancel: &CancellationToken,
) {
    let mut dirs = None;
    apply_session_origins(out, |session_id| {
        resolve_origin_on_disk(home, &mut dirs, session_id, cancel)
    });
}

fn summary_from_persisted(
    home: &Path,
    s: tiechui_session::Summary,
    live_map: &HashMap<ThreadId, (LiveState, String)>,
    seen: &mut HashSet<ThreadId>,
) -> SessionSummary {
    #[cfg(feature = "workspace")]
    let worktree = tiechui_workspace::session_worktree(home, &s.header.cwd);
    #[cfg(not(feature = "workspace"))]
    let worktree = {
        let _ = home;
        None
    };
    let persisted_runtime = s.effective_runtime().map(str::to_owned);
    let thread_id = ThreadId(s.header.id);
    let live_info = live_map.get(&thread_id);
    let live = live_info.map(|(state, _)| *state);
    let runtime = live_info.map(|(_, rt)| rt.clone()).or(persisted_runtime);
    seen.insert(thread_id.clone());
    build_session_summary(SummaryParts {
        thread_id,
        runtime,
        live,
        path: s.path.display().to_string(),
        cwd: s.header.cwd.display().to_string(),
        worktree,
        created_at: s.header.created_at,
        modified: s.modified,
        first_message: s.first_message,
        title: s.meta.title,
        archived_at: s.meta.archived_at,
        parent: s.header.parent_session.map(|p| p.display().to_string()),
        marks: SessionMarks {
            pinned: s.meta.pinned,
            unread: s.meta.unread,
        },
        origin: raw_origin_view(s.header.origin),
    })
}

#[cfg(feature = "workspace")]
struct UnspokenWorktreeCtx<'a> {
    home: &'a Path,
    cwds: &'a [PathBuf],
    seen: &'a HashSet<ThreadId>,
    include_archived: bool,
    cancel: &'a CancellationToken,
}

#[cfg(feature = "workspace")]
fn matches_exact_cwd_list(target: &Path, cwds: &[PathBuf]) -> bool {
    cwds.iter().any(|c| {
        tiechui_workspace::is_path_within(target, c) && tiechui_workspace::is_path_within(c, target)
    })
}

#[cfg(feature = "workspace")]
fn unspoken_bot_worktree_summary(
    ctx: &UnspokenWorktreeCtx<'_>,
    entry: &(ThreadId, PathBuf, PathBuf, LiveState, String),
) -> Option<SessionSummary> {
    let (tid, path, live_cwd, state, live_runtime) = entry;
    if ctx.seen.contains(tid)
        || tiechui_workspace::is_under_bots_root(ctx.home, live_cwd)
        || !matches_exact_cwd_list(live_cwd, ctx.cwds)
    {
        return None;
    }
    let worktree = tiechui_workspace::session_worktree(ctx.home, live_cwd)?;
    worktree.owner_bot_id.as_deref()?;
    let store = SessionStore::open_read_only(path, ctx.cancel).ok()?;
    let meta = tiechui_session::meta(path).ok().unwrap_or_default();
    if !ctx.include_archived && meta.archived_at.is_some() {
        return None;
    }
    let header = store.header();
    Some(build_session_summary(SummaryParts {
        thread_id: tid.clone(),
        runtime: Some(live_runtime.clone()),
        live: Some(*state),
        path: path.display().to_string(),
        cwd: header.cwd.display().to_string(),
        worktree: Some(worktree),
        created_at: header.created_at,
        modified: header.created_at,
        first_message: String::new(),
        title: meta.title,
        archived_at: meta.archived_at,
        parent: header
            .parent_session
            .as_ref()
            .map(|p| p.display().to_string()),
        marks: SessionMarks {
            pinned: meta.pinned,
            unread: meta.unread,
        },
        origin: raw_origin_view(header.origin.clone()),
    }))
}

#[cfg(feature = "workspace")]
fn append_unspoken_bot_worktree_sessions(
    ctx: &UnspokenWorktreeCtx<'_>,
    live_entries: &[(ThreadId, PathBuf, PathBuf, LiveState, String)],
    out: &mut Vec<SessionSummary>,
) {
    for entry in live_entries {
        if let Some(summary) = unspoken_bot_worktree_summary(ctx, entry) {
            out.push(summary);
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use tiechui_protocol::{Turn, TurnId, TurnStatus};

    pub(in crate::app_server) struct TestClient {
        server: Arc<Server>,
        client_id: u64,
        out: ClientOut,
        lines: ClientRx,
        buffered: Vec<Value>,
        next_id: i64,
    }

    impl TestClient {
        pub(in crate::app_server) fn new(server: Arc<Server>) -> Self {
            let (client_id, out, lines) = server.add_client();
            Self {
                server,
                client_id,
                out,
                lines,
                buffered: Vec::new(),
                next_id: 0,
            }
        }

        #[cfg(feature = "workspace")]
        pub(in crate::app_server) fn server_clone(&self) -> Arc<Server> {
            self.server.clone()
        }

        pub(in crate::app_server) fn client_id(&self) -> u64 {
            self.client_id
        }

        pub(in crate::app_server) async fn call(
            &mut self,
            method: &str,
            params: Value,
        ) -> Result<Value, Value> {
            self.next_id += 1;
            let req_id = self.next_id;
            let inbound_seq = self.out.next_inbound_seq();
            self.server
                .dispatch(
                    self.client_id,
                    inbound_seq,
                    &self.out,
                    Id::Number(req_id),
                    method,
                    params,
                )
                .await;
            self.wait_reply(req_id).await
        }

        pub(in crate::app_server) async fn call_ok<T: DeserializeOwned>(
            &mut self,
            method: &str,
            params: Value,
        ) -> T {
            let value = self
                .call(method, params)
                .await
                .unwrap_or_else(|error| panic!("unexpected rpc error on {method}: {error}"));
            serde_json::from_value(value).unwrap()
        }

        #[cfg(feature = "workspace")]
        pub(in crate::app_server) fn send_async(&mut self, method: &str, params: Value) -> i64 {
            self.next_id += 1;
            let req_id = self.next_id;
            let raw = json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "method": method,
                "params": params
            })
            .to_string();
            self.server
                .receive(self.client_id, &self.out, raw.as_bytes());
            req_id
        }

        #[cfg(feature = "workspace")]
        pub(in crate::app_server) fn send_notification(&self, method: &str, params: Value) {
            let raw = json!({
                "jsonrpc": "2.0",
                "method": method,
                "params": params
            })
            .to_string();
            self.server
                .receive(self.client_id, &self.out, raw.as_bytes());
        }

        pub(in crate::app_server) async fn wait_reply(
            &mut self,
            req_id: i64,
        ) -> Result<Value, Value> {
            loop {
                let raw = self.lines.recv().await.expect("missing rpc reply");
                let msg: Value = serde_json::from_str(&raw).unwrap();
                if msg.get("id") != Some(&json!(req_id)) {
                    self.buffered.push(msg);
                    continue;
                }
                return match msg.get("error") {
                    Some(error) => Err(error.clone()),
                    None => Ok(msg["result"].clone()),
                };
            }
        }

        pub(in crate::app_server) async fn wait_matching<T>(
            &mut self,
            label: &str,
            mut pred: impl FnMut(&Value) -> Option<T>,
        ) -> T {
            tokio::time::timeout(Duration::from_secs(10), async {
                let mut idx = 0;
                loop {
                    while idx < self.buffered.len() {
                        if let Some(found) = pred(&self.buffered[idx]) {
                            self.buffered.remove(idx);
                            return found;
                        }
                        idx += 1;
                    }
                    let raw = self.lines.recv().await.expect("expected notification");
                    self.buffered.push(serde_json::from_str(&raw).unwrap());
                }
            })
            .await
            .unwrap_or_else(|_| panic!("timed out waiting for {label}"))
        }

        pub(in crate::app_server) async fn next_event(
            &mut self,
            thread_id: &ThreadId,
        ) -> EventKind {
            self.wait_matching("session/event", |msg| {
                if msg.get("method") != Some(&json!("session/event")) {
                    return None;
                }
                let ev: SessionEvent = serde_json::from_value(msg["params"].clone()).unwrap();
                (&ev.event.thread_id == thread_id).then_some(ev.event.event)
            })
            .await
        }

        #[cfg(feature = "workspace")]
        pub(in crate::app_server) async fn wait_turn_completed(
            &mut self,
            thread_id: &ThreadId,
        ) -> Vec<EventKind> {
            let mut seen = Vec::new();
            loop {
                let kind = self.next_event(thread_id).await;
                let done = matches!(
                    &kind,
                    EventKind::TurnCompleted { turn } if turn.status == TurnStatus::Completed
                );
                seen.push(kind);
                if done {
                    return seen;
                }
            }
        }

        #[cfg(feature = "workspace")]
        pub(in crate::app_server) async fn wait_sessions_changed(&mut self) {
            self.wait_matching("sessions/changed", |msg| {
                (msg.get("method") == Some(&json!("sessions/changed"))).then_some(())
            })
            .await;
        }

        #[cfg(feature = "workspace")]
        pub(in crate::app_server) async fn wait_reloaded(&mut self, thread_id: &ThreadId) {
            self.wait_matching("session reload", |msg| {
                if msg.get("method") != Some(&json!("session/event")) {
                    return None;
                }
                let ev: SessionEvent = serde_json::from_value(msg["params"].clone()).unwrap();
                (&ev.event.thread_id == thread_id
                    && ev.event.epoch.0 >= 1
                    && matches!(ev.event.event, EventKind::ThreadStarted { .. }))
                .then_some(())
            })
            .await;
        }

        pub(in crate::app_server) fn drain_notices(&mut self) {
            self.buffered.clear();
            while self.lines.try_recv().is_some() {}
        }

        pub(in crate::app_server) fn buffered_has_method(&mut self, method: &str) -> bool {
            while let Some(raw) = self.lines.try_recv() {
                self.buffered.push(serde_json::from_str(&raw).unwrap());
            }
            self.buffered
                .iter()
                .any(|msg| msg.get("method") == Some(&json!(method)))
        }

        pub(in crate::app_server) fn buffered_has_closed(&mut self, thread: &ThreadId) -> bool {
            while let Some(raw) = self.lines.try_recv() {
                self.buffered.push(serde_json::from_str(&raw).unwrap());
            }
            self.buffered.iter().any(|msg| {
                msg.get("method") == Some(&json!("session/closed"))
                    && serde_json::from_value::<SessionClosed>(msg["params"].clone())
                        .is_ok_and(|closed| &closed.thread_id == thread)
            })
        }

        #[cfg(feature = "fake-runtime")]
        pub(in crate::app_server) fn take_closed_errors(
            &mut self,
            thread: &ThreadId,
        ) -> Vec<Option<String>> {
            while let Some(raw) = self.lines.try_recv() {
                self.buffered.push(serde_json::from_str(&raw).unwrap());
            }
            let (closed, rest): (Vec<_>, Vec<_>) = self.buffered.drain(..).partition(|msg| {
                msg.get("method") == Some(&json!("session/closed"))
                    && msg["params"]["thread_id"] == json!(thread)
            });
            self.buffered = rest;
            closed
                .into_iter()
                .map(|msg| msg["params"]["error"].as_str().map(str::to_owned))
                .collect()
        }

        #[cfg(feature = "workspace")]
        pub(in crate::app_server) async fn drain_title_tasks(&self) {
            self.server.drain_title_tasks().await;
        }

        pub(in crate::app_server) fn disconnect(self) {
            self.server.remove_client(self.client_id);
        }

        pub(in crate::app_server) async fn close(self) {
            self.server.remove_client(self.client_id);
            self.server.shutdown_all().await;
        }
    }

    pub(in crate::app_server) fn sse_chat(content: &str) -> String {
        format!(
            "data: {}\n\ndata: [DONE]\n\n",
            json!({
                "choices": [{
                    "index": 0,
                    "delta": { "content": content },
                    "finish_reason": "stop"
                }]
            })
        )
    }

    pub(in crate::app_server) fn isolated_home_child(
        marker: &str,
        test_name: &str,
    ) -> Option<PathBuf> {
        isolated_home_child_with(marker, test_name, |_, _| {})
    }

    pub(in crate::app_server) fn isolated_home_child_with(
        marker: &str,
        test_name: &str,
        configure: impl FnOnce(&mut std::process::Command, &Path),
    ) -> Option<PathBuf> {
        if let Some(home) = std::env::var_os(marker) {
            return Some(PathBuf::from(home));
        }
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
        cmd.args(["--exact", test_name, "--nocapture"]);
        cmd.envs([
            (marker, home.as_os_str()),
            ("TIECHUI_HOME", home.as_os_str()),
            ("HOME", dir.path().as_os_str()),
        ]);
        configure(&mut cmd, &home);
        let out = cmd.output().unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success() && stdout.contains("1 passed"),
            "child {test_name} failed:\n{stdout}\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
        None
    }

    fn live_with(capabilities: RuntimeCapabilities) -> Arc<Live> {
        let (submissions, _) = mpsc::channel(1);
        let (_, started) = watch::channel(None);
        Arc::new(Live {
            thread_id: ThreadId("t-stub".into()),
            visuals: None,
            path: PathBuf::new(),
            cwd: PathBuf::new(),
            origin: None,
            is_handoff: false,
            runtime: "stub".into(),
            external_id: None,
            history: None,
            capabilities,
            submissions,
            inbox: tiechui_core::SessionInbox::empty(),
            shutdown: CancellationToken::new(),
            state: SessionState::empty(),
            projection: Default::default(),
            applied: Arc::new(Notify::new()),
            started,
            pump: Mutex::new(None),
            pump_exit: Mutex::new(None),
            stale: AtomicBool::new(false),
            clients: Mutex::default(),
            input_sync: tokio::sync::Mutex::new(()),
            end_snapshots: None,
            background_work: None,
            bot_lease: Mutex::new(None),
            task_lease: Mutex::new(None),
            mcp_lease: Mutex::new(None),
            mcp_hot: None,
            subagents: None,
        })
    }

    #[tokio::test]
    async fn run_command_is_gated_by_permissions_for_that_name_and_by_commands_otherwise() {
        let home = tempfile::tempdir().unwrap();
        let server = Server::new(home.path().to_owned());
        let commands_only = RuntimeCapabilities {
            commands: true,
            ..RuntimeCapabilities::minimal()
        };
        let permissions_only = RuntimeCapabilities {
            permissions: true,
            ..RuntimeCapabilities::minimal()
        };
        lock(&server.sessions).insert(ThreadId("commands".into()), live_with(commands_only));
        lock(&server.sessions).insert(ThreadId("permissions".into()), live_with(permissions_only));
        let run = |thread: &str, name: &str| {
            let params = SubmitParams {
                thread_id: ThreadId(thread.into()),
                op: Op::RunCommand {
                    name: name.into(),
                    arguments: "auto".into(),
                },
            };
            server.gate_submit(&params)
        };

        let error = run("commands", "permissions").unwrap_err();
        assert_eq!(error.code, RUNTIME_UNSUPPORTED_CODE);
        assert_eq!(
            error.data,
            Some(json!({"runtime": "stub", "feature": "permissions"}))
        );
        assert!(run("commands", "review").is_ok());

        assert!(run("permissions", "permissions").is_ok());
        let error = run("permissions", "review").unwrap_err();
        assert_eq!(error.code, RUNTIME_UNSUPPORTED_CODE);
        assert_eq!(
            error.data,
            Some(json!({"runtime": "stub", "feature": "run_command"}))
        );
    }

    #[tokio::test]
    async fn initialize_negotiates_protocol_window_and_reports_capabilities() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let server = Server::new(home.clone());
        let mut client = TestClient::new(server.clone());
        let expected_caps = server_capabilities();

        let legacy: InitializeResult = client
            .call_ok("initialize", json!({ "protocol_version": 1 }))
            .await;
        assert_eq!(legacy.protocol_version, APP_PROTOCOL_VERSION);
        assert_eq!(legacy.min_compatible_version, APP_MIN_COMPATIBLE_VERSION);
        assert_eq!(legacy.server_version, env!("CARGO_PKG_VERSION"));
        assert_eq!(legacy.home, home.display().to_string());
        assert_eq!(legacy.capabilities, expected_caps);

        let in_window: InitializeResult = client
            .call_ok(
                "initialize",
                json!({
                    "protocol_version": 2,
                    "min_compatible_version": 1,
                    "client_name": "tiechui-desktop",
                    "capabilities": ["workspace", "unknown-future-cap"],
                }),
            )
            .await;
        assert_eq!(in_window.protocol_version, APP_PROTOCOL_VERSION);
        assert_eq!(in_window.min_compatible_version, APP_MIN_COMPATIBLE_VERSION);
        assert_eq!(in_window.capabilities, expected_caps);

        for params in [
            json!({ "protocol_version": 0 }),
            json!({ "protocol_version": 0, "min_compatible_version": 0 }),
        ] {
            let err = client.call("initialize", params).await.unwrap_err();
            assert_eq!(err["code"], PROTOCOL_INCOMPATIBLE_CODE);
            let data: ProtocolIncompatible = serde_json::from_value(err["data"].clone()).unwrap();
            assert_eq!(data.reason, ProtocolIncompatibleReason::ClientTooOld);
            assert_eq!(data.client_protocol_version, 0);
            assert_eq!(data.client_min_compatible_version, 0);
            assert_eq!(data.server_protocol_version, APP_PROTOCOL_VERSION);
            assert_eq!(
                data.server_min_compatible_version,
                APP_MIN_COMPATIBLE_VERSION
            );
            assert_eq!(data.server_version, env!("CARGO_PKG_VERSION"));
        }

        for params in [
            json!({ "protocol_version": 2 }),
            json!({ "protocol_version": 2, "min_compatible_version": 2 }),
        ] {
            let err = client.call("initialize", params).await.unwrap_err();
            assert_eq!(err["code"], PROTOCOL_INCOMPATIBLE_CODE);
            let data: ProtocolIncompatible = serde_json::from_value(err["data"].clone()).unwrap();
            assert_eq!(data.reason, ProtocolIncompatibleReason::ServerTooOld);
            assert_eq!(data.client_protocol_version, 2);
            assert_eq!(data.client_min_compatible_version, 2);
            assert_eq!(data.server_protocol_version, APP_PROTOCOL_VERSION);
            assert_eq!(
                data.server_min_compatible_version,
                APP_MIN_COMPATIBLE_VERSION
            );
        }

        let inverted = client
            .call(
                "initialize",
                json!({ "protocol_version": 1, "min_compatible_version": 2 }),
            )
            .await
            .unwrap_err();
        assert_eq!(inverted["code"], -32602);

        let multi_legacy: InitializeResult = serde_json::from_value(
            server
                .initialize_with_window(json!({ "protocol_version": 2 }), 3, 2)
                .unwrap(),
        )
        .unwrap();
        assert_eq!(multi_legacy.protocol_version, 3);
        assert_eq!(multi_legacy.min_compatible_version, 2);

        for params in [
            json!({ "protocol_version": 2, "min_compatible_version": 1 }),
            json!({ "protocol_version": 4, "min_compatible_version": 3 }),
        ] {
            let ok: InitializeResult =
                serde_json::from_value(server.initialize_with_window(params, 3, 2).unwrap())
                    .unwrap();
            assert_eq!(ok.protocol_version, 3);
            assert_eq!(ok.min_compatible_version, 2);
        }

        let multi_client_old = server
            .initialize_with_window(
                json!({ "protocol_version": 1, "min_compatible_version": 1 }),
                3,
                2,
            )
            .unwrap_err();
        assert_eq!(multi_client_old.code, PROTOCOL_INCOMPATIBLE_CODE);
        let data: ProtocolIncompatible =
            serde_json::from_value(multi_client_old.data.unwrap()).unwrap();
        assert_eq!(data.reason, ProtocolIncompatibleReason::ClientTooOld);
        assert_eq!(data.server_protocol_version, 3);
        assert_eq!(data.server_min_compatible_version, 2);

        let multi_server_old = server
            .initialize_with_window(
                json!({ "protocol_version": 5, "min_compatible_version": 4 }),
                3,
                2,
            )
            .unwrap_err();
        assert_eq!(multi_server_old.code, PROTOCOL_INCOMPATIBLE_CODE);
        let data: ProtocolIncompatible =
            serde_json::from_value(multi_server_old.data.unwrap()).unwrap();
        assert_eq!(data.reason, ProtocolIncompatibleReason::ServerTooOld);
        assert_eq!(data.server_protocol_version, 3);
        assert_eq!(data.server_min_compatible_version, 2);

        client.close().await;
    }

    #[tokio::test]
    async fn initialize_creates_missing_home_privately_for_global_instructions_without_creating_missing_project_roots()
     {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("nested").join("profile");
        assert!(!home.exists());

        let server = Server::new(home.clone());
        let mut client = TestClient::new(server);

        let incompatible = client
            .call("initialize", json!({ "protocol_version": 0 }))
            .await
            .unwrap_err();
        assert_eq!(incompatible["code"], PROTOCOL_INCOMPATIBLE_CODE);
        assert!(!home.exists());

        let init: InitializeResult = client
            .call_ok("initialize", json!({ "protocol_version": 1 }))
            .await;
        assert_eq!(init.home, home.display().to_string());
        assert!(home.is_dir());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::symlink_metadata(&home)
                .unwrap()
                .permissions()
                .mode()
                & 0o7777;
            assert_eq!(
                mode,
                0o700,
                "expected 0700 on {}, got {mode:04o}",
                home.display()
            );
        }

        #[cfg(feature = "workspace")]
        {
            let written: tiechui_protocol::workspace::WriteResult = client
                .call_ok(
                    "fs/write",
                    json!({
                        "root": home,
                        "path": "AGENTS.md",
                        "text": "# Global instructions\n",
                    }),
                )
                .await;
            assert!(!written.hash.is_empty());
            assert_eq!(
                std::fs::read_to_string(home.join("AGENTS.md")).unwrap(),
                "# Global instructions\n"
            );

            let missing_project = dir.path().join("missing-project");
            let err = client
                .call(
                    "fs/write",
                    json!({
                        "root": missing_project,
                        "path": "README.md",
                        "text": "hello\n",
                    }),
                )
                .await
                .unwrap_err();
            assert_eq!(err["code"], -32000);
            assert!(!missing_project.exists());
        }

        client.close().await;
    }

    #[tokio::test]
    async fn daemon_status_counts_clients_busy_sessions_and_terminals() {
        let dir = tempfile::tempdir().unwrap();
        let server = Server::new(dir.path().join("home"));
        let mut client = TestClient::new(server.clone());

        let initial: DaemonStatus = client.call_ok("daemon/status", json!({})).await;
        assert_eq!(initial.pid, std::process::id());
        assert_eq!(initial.server_version, env!("CARGO_PKG_VERSION"));
        assert_eq!(initial.protocol_version, APP_PROTOCOL_VERSION);
        assert_eq!(initial.connected_clients, 1);
        assert_eq!(initial.busy_sessions, 0);
        assert_eq!(initial.alive_terminals, 0);

        let (c2, _out2, _lines2) = server.add_client();
        assert_eq!(
            client
                .call_ok::<DaemonStatus>("daemon/status", json!({}))
                .await
                .connected_clients,
            2
        );

        let projection = Arc::new(Mutex::new(Projection::default()));
        let (submissions, _rx) = mpsc::channel(1);
        let (_ready_tx, started) = watch::channel(Some(SessionEpoch(1)));
        let thread = ThreadId("t-unit".into());
        lock(&server.sessions).insert(
            thread.clone(),
            Live::native_for_test(
                dir.path().join("session.jsonl"),
                dir.path().to_path_buf(),
                submissions,
                projection.clone(),
                started,
            ),
        );
        assert_eq!(
            client
                .call_ok::<DaemonStatus>("daemon/status", json!({}))
                .await
                .busy_sessions,
            0
        );

        lock(&projection).apply(&Event {
            submission_id: None,
            thread_id: thread.clone(),
            epoch: SessionEpoch(1),
            event: EventKind::TurnStarted {
                turn: Turn {
                    id: TurnId("turn-1".into()),
                    status: TurnStatus::InProgress,
                    items: vec![],
                    started_at: 1,
                    ended_at: None,
                    error: None,
                    failure: None,
                    model: None,
                },
            },
        });
        assert_eq!(
            client
                .call_ok::<DaemonStatus>("daemon/status", json!({}))
                .await
                .busy_sessions,
            1
        );

        lock(&projection).apply(&Event {
            submission_id: None,
            thread_id: thread.clone(),
            epoch: SessionEpoch(1),
            event: EventKind::TurnCompleted {
                turn: Turn {
                    id: TurnId("turn-1".into()),
                    status: TurnStatus::Completed,
                    items: vec![],
                    started_at: 1,
                    ended_at: Some(2),
                    error: None,
                    failure: None,
                    model: None,
                },
            },
        });
        assert_eq!(
            client
                .call_ok::<DaemonStatus>("daemon/status", json!({}))
                .await
                .busy_sessions,
            0
        );

        #[cfg(feature = "workspace")]
        {
            server
                .workspace
                .create_terminal(tiechui_protocol::workspace::TerminalCreateParams {
                    id: "unit-term".into(),
                    cwd: dir.path().display().to_string(),
                    cols: 80,
                    rows: 24,
                    env: None,
                })
                .unwrap();
            assert_eq!(
                client
                    .call_ok::<DaemonStatus>("daemon/status", json!({}))
                    .await
                    .alive_terminals,
                1
            );
            server.workspace.kill_terminal("unit-term");
            assert_eq!(
                client
                    .call_ok::<DaemonStatus>("daemon/status", json!({}))
                    .await
                    .alive_terminals,
                0
            );
        }

        server.remove_client(c2);
        assert_eq!(
            client
                .call_ok::<DaemonStatus>("daemon/status", json!({}))
                .await
                .connected_clients,
            1
        );
        client.close().await;
    }

    #[tokio::test]
    async fn providers_presets_returns_matched_entries_without_marking_sessions_stale() {
        let dir = tempfile::tempdir().unwrap();
        let server = Server::new(dir.path().join("home"));
        let mut client = TestClient::new(server.clone());

        let (submissions, _rx) = mpsc::channel(1);
        let (_ready_tx, started) = watch::channel(Some(SessionEpoch(1)));
        let live = Live::native_for_test(
            dir.path().join("session.jsonl"),
            dir.path().to_path_buf(),
            submissions,
            Arc::new(Mutex::new(Projection::default())),
            started,
        );
        lock(&server.sessions).insert(ThreadId("t-presets".into()), live.clone());

        let matched: Vec<ModelEntry> = client
            .call_ok(
                "providers/presets",
                json!({
                    "ids": [
                        "gpt-5.4",
                        "unknown-model",
                        "anthropic/claude-sonnet-4.5",
                        "GLM-5.3-Flash",
                        "kimi-k2-0905-preview"
                    ]
                }),
            )
            .await;

        let returned_ids: Vec<&str> = matched.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(
            returned_ids,
            vec![
                "gpt-5.4",
                "anthropic/claude-sonnet-4.5",
                "GLM-5.3-Flash",
                "kimi-k2-0905-preview"
            ]
        );
        assert_eq!(matched[0].context_window, 1_050_000);
        assert!(matched[0].images);
        assert_eq!(matched[1].context_window, 200_000);
        assert!(matched[2].images);
        assert!(!matched[3].images);
        assert!(!live.stale.load(Ordering::Relaxed));

        let empty: Vec<ModelEntry> = client
            .call_ok("providers/presets", json!({ "ids": ["not-in-presets"] }))
            .await;
        assert!(empty.is_empty());

        client.close().await;
    }

    #[tokio::test]
    async fn providers_presets_round_trip_through_save_model_and_list() {
        let dir = tempfile::tempdir().unwrap();
        let mut client = TestClient::new(Server::new(dir.path().join("home")));

        let _: Value = client
            .call_ok(
                "providers/save",
                json!({
                    "name": "gateway",
                    "wire": "openai-completions",
                    "base_url": "http://127.0.0.1:9",
                    "api_key": "sk-test"
                }),
            )
            .await;

        let ids = vec![
            "claude-opus-5",
            "claude-sonnet-4-5",
            "gpt-5.4",
            "gpt-4o",
            "gemini-3-flash",
            "gemini-2.5-pro",
            "deepseek-v4-pro",
            "qwen3.8-max",
            "glm-5.3-flash",
            "kimi-k3",
        ];
        let presets: Vec<ModelEntry> = client
            .call_ok("providers/presets", json!({ "ids": ids }))
            .await;
        assert_eq!(presets.len(), 10);

        for model in &presets {
            let _: Value = client
                .call_ok(
                    "providers/save_model",
                    json!({
                        "provider": "gateway",
                        "previous": null,
                        "model": model
                    }),
                )
                .await;
        }

        let listed: Vec<ProviderEntry> = client.call_ok("providers/list", json!({})).await;
        assert_eq!(listed[0].models, presets);

        client.close().await;
    }

    #[tokio::test]
    async fn config_get_and_update_manage_lightweight_and_classifier_models() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let mut client = TestClient::new(Server::new(home.clone()));

        let _: Value = client
            .call_ok(
                "providers/save",
                json!({
                    "name": "fixture",
                    "wire": "openai-completions",
                    "base_url": "http://127.0.0.1:9",
                    "api_key": "sk-test"
                }),
            )
            .await;
        for id in ["main", "fast", "openrouter/judge"] {
            let _: Value = client
                .call_ok(
                    "providers/save_model",
                    json!({
                        "provider": "fixture",
                        "previous": null,
                        "model": {
                            "id": id,
                            "context_window": 200_000,
                            "max_output": 8_192,
                            "levels": ["off"],
                            "mapping": {},
                            "images": false
                        }
                    }),
                )
                .await;
        }
        let _: Value = client
            .call_ok(
                "config/update",
                json!({ "key": "model", "value": "fixture/main" }),
            )
            .await;

        let raw_get: Value = client.call_ok("config/get", json!({})).await;
        assert!(raw_get.get("lightweight_model").is_none());
        assert!(raw_get.get("classifier_model").is_none());
        let initial: ConfigValues = serde_json::from_value(raw_get).unwrap();
        assert_eq!(initial.lightweight_model, None);
        assert_eq!(initial.classifier_model, None);

        let _: Value = client
            .call_ok(
                "config/update",
                json!({ "key": "lightweight_model", "value": "fixture/fast" }),
            )
            .await;
        let _: Value = client
            .call_ok(
                "config/update",
                json!({
                    "key": "permissions.classifier_model",
                    "value": "fixture/openrouter/judge"
                }),
            )
            .await;

        let updated: ConfigValues = client.call_ok("config/get", json!({})).await;
        assert_eq!(updated.lightweight_model.as_deref(), Some("fixture/fast"));
        assert_eq!(
            updated.classifier_model.as_deref(),
            Some("fixture/openrouter/judge")
        );

        let config_path = home.join("config.toml");
        let saved_toml = std::fs::read_to_string(&config_path).unwrap();
        assert!(saved_toml.contains("lightweight_model = \"fixture/fast\""));
        assert!(saved_toml.contains("classifier_model = \"fixture/openrouter/judge\""));

        for key in ["lightweight_model", "permissions.classifier_model"] {
            for bad in [
                json!("fixture/missing"),
                json!("unknown/fast"),
                json!("no-provider"),
                json!("fixture/"),
                json!("/fast"),
                json!(42),
                json!(true),
                json!(["fixture/fast"]),
            ] {
                assert!(
                    client
                        .call("config/update", json!({ "key": key, "value": bad }))
                        .await
                        .is_err(),
                    "expected error for {key} = {bad}"
                );
            }
        }
        assert_eq!(std::fs::read_to_string(&config_path).unwrap(), saved_toml);

        for id in ["fast", "openrouter/judge"] {
            let _: Value = client
                .call_ok(
                    "providers/delete_model",
                    json!({ "provider": "fixture", "id": id }),
                )
                .await;
        }
        for key in ["lightweight_model", "permissions.classifier_model"] {
            let _: Value = client
                .call_ok("config/update", json!({ "key": key, "value": null }))
                .await;
        }

        let cleared_raw: Value = client.call_ok("config/get", json!({})).await;
        assert!(cleared_raw.get("lightweight_model").is_none());
        assert!(cleared_raw.get("classifier_model").is_none());
        let cleared: ConfigValues = serde_json::from_value(cleared_raw).unwrap();
        assert_eq!(cleared.lightweight_model, None);
        assert_eq!(cleared.classifier_model, None);

        let cleared_toml = std::fs::read_to_string(&config_path).unwrap();
        assert!(
            !cleared_toml.contains("lightweight_model"),
            "{cleared_toml}"
        );
        assert!(!cleared_toml.contains("classifier_model"), "{cleared_toml}");

        client.close().await;
    }

    #[cfg(feature = "workspace")]
    #[tokio::test]
    async fn terminal_shells_and_terminal_shell_config_apply_to_next_terminal_without_restart() {
        use tiechui_protocol::workspace::{TerminalAttached, TerminalShellsResult};

        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let work = dir.path().join("work");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&work).unwrap();
        let server = Server::new(home.clone());
        let mut client = TestClient::new(server.clone());

        let (submissions, _rx) = mpsc::channel(1);
        let (_ready_tx, started) = watch::channel(Some(SessionEpoch(1)));
        let live = Live::native_for_test(
            dir.path().join("session.jsonl"),
            work.clone(),
            submissions,
            Arc::new(Mutex::new(Projection::default())),
            started,
        );
        lock(&server.sessions).insert(ThreadId("t-open".into()), live.clone());

        let discovered: TerminalShellsResult = client.call_ok("terminal/shells", json!({})).await;
        assert!(!discovered.shells.is_empty());
        assert!(
            discovered
                .shells
                .iter()
                .any(|s| s.id == discovered.default_shell)
        );

        let initial_raw: Value = client.call_ok("config/get", json!({})).await;
        assert!(initial_raw.get("terminal_shell").is_none());

        let target_shell = if cfg!(windows) { "cmd" } else { "sh" };
        let _: Value = client
            .call_ok(
                "config/update",
                json!({ "key": "terminal.shell", "value": target_shell }),
            )
            .await;
        assert!(!live.stale.load(Ordering::Relaxed));

        let updated: ConfigValues = client.call_ok("config/get", json!({})).await;
        assert_eq!(updated.terminal_shell.as_deref(), Some(target_shell));

        let _: Value = client
            .call_ok(
                "terminal/create",
                json!({
                    "id": "term-configured",
                    "cwd": work,
                    "cols": 80,
                    "rows": 24
                }),
            )
            .await;
        let attached: TerminalAttached = client
            .call_ok("terminal/attach", json!({ "id": "term-configured" }))
            .await;
        assert_eq!(attached.shell.as_deref(), Some(target_shell));
        let _: Value = client
            .call_ok("terminal/kill", json!({ "id": "term-configured" }))
            .await;

        for bad in [json!(42), json!(true), json!(["sh"])] {
            assert!(
                client
                    .call(
                        "config/update",
                        json!({ "key": "terminal.shell", "value": bad })
                    )
                    .await
                    .is_err()
            );
        }

        let _: Value = client
            .call_ok(
                "config/update",
                json!({ "key": "terminal.shell", "value": "" }),
            )
            .await;
        let after_empty: Value = client.call_ok("config/get", json!({})).await;
        assert!(after_empty.get("terminal_shell").is_none());

        let _: Value = client
            .call_ok(
                "config/update",
                json!({ "key": "terminal.shell", "value": target_shell }),
            )
            .await;
        let _: Value = client
            .call_ok(
                "config/update",
                json!({ "key": "terminal.shell", "value": null }),
            )
            .await;
        let after_null: ConfigValues = client.call_ok("config/get", json!({})).await;
        assert_eq!(after_null.terminal_shell, None);

        client.close().await;
    }

    #[tokio::test]
    async fn providers_reload_updates_open_session_models_without_reopening() {
        let Some(home) = isolated_home_child(
            "TIECHUI_TEST_PROVIDERS_RELOAD_HOME",
            "app_server::tests::providers_reload_updates_open_session_models_without_reopening",
        ) else {
            return;
        };
        run_providers_reload_case(home).await;
    }

    async fn run_providers_reload_case(home: PathBuf) {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let work = home.parent().unwrap().join("work");
        std::fs::create_dir_all(&work).unwrap();

        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(200).set_body_raw(sse_chat("synced-ok"), "text/event-stream"),
            )
            .expect(1)
            .mount(&mock)
            .await;

        std::fs::write(home.join("config.toml"), "model = \"alpha/m1\"\n").unwrap();
        let providers_path = home.join("providers.toml");
        std::fs::write(
            &providers_path,
            format!(
                "[alpha]\nwire = \"openai-completions\"\nbase_url = \"{}\"\napi_key = \"sk-alpha\"\nmodels = [{{ id = \"m1\", context_window = 128000, max_output = 4096 }}]\n",
                mock.uri()
            ),
        )
        .unwrap();

        let mut client = TestClient::new(Server::new(home));
        let opened: Snapshot = client.call_ok("session/open", json!({ "cwd": work })).await;
        let thread_id = opened.thread_id;
        client.drain_notices();

        std::fs::write(
            &providers_path,
            format!(
                "[alpha]\nwire = \"openai-completions\"\nbase_url = \"{uri}\"\napi_key = \"sk-alpha\"\nmodels = [\n  {{ id = \"m1\", context_window = 128000, max_output = 4096 }},\n  {{ id = \"m2\", context_window = 200000, max_output = 8192 }},\n]\n\n[beta]\nwire = \"openai-completions\"\nbase_url = \"{uri}\"\napi_key = \"sk-beta\"\nmodels = [{{ id = \"m3\", context_window = 256000, max_output = 16384 }}]\n",
                uri = mock.uri()
            ),
        )
        .unwrap();

        let reload_res: Value = client.call_ok("providers/reload", json!({})).await;
        assert_eq!(reload_res, Value::Null);

        let listed: Vec<ProviderEntry> = client.call_ok("providers/list", json!({})).await;
        assert_eq!(listed.len(), 2);

        let updated_models = wait_for_reloaded_models(&mut client, &thread_id).await;
        assert_eq!(updated_models, vec!["alpha/m1", "alpha/m2", "beta/m3"]);

        verify_post_reload_turn(&mut client, &thread_id).await;
        mock.verify().await;

        std::fs::write(&providers_path, "[broken\n").unwrap();
        assert!(client.call("providers/reload", json!({})).await.is_err());

        client.close().await;
    }

    async fn wait_for_reloaded_models(
        client: &mut TestClient,
        thread_id: &ThreadId,
    ) -> Vec<String> {
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let EventKind::ModelsUpdated { models } = client.next_event(thread_id).await {
                    let refs: Vec<String> = models
                        .iter()
                        .map(|m| format!("{}/{}", m.provider, m.id))
                        .collect();
                    if refs.contains(&"beta/m3".to_string()) {
                        return refs;
                    }
                }
            }
        })
        .await
        .expect("timed out waiting for models_updated")
    }

    async fn verify_post_reload_turn(client: &mut TestClient, thread_id: &ThreadId) {
        let _: Value = client
            .call_ok(
                "session/submit",
                json!({
                    "thread_id": thread_id,
                    "op": { "kind": "set_model", "provider": "beta", "model": "beta/m3" }
                }),
            )
            .await;
        let _: Value = client
            .call_ok(
                "session/submit",
                json!({
                    "thread_id": thread_id,
                    "op": {
                        "kind": "user_input",
                        "delivery": "steer",
                        "content": [{ "kind": "text", "text": "ping" }]
                    }
                }),
            )
            .await;
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let EventKind::TurnCompleted { turn } = client.next_event(thread_id).await {
                    assert_eq!(turn.status, TurnStatus::Completed);
                    break;
                }
            }
        })
        .await
        .expect("turn did not complete on newly reloaded provider");
    }

    #[tokio::test]
    async fn turns_changes_batch_matches_single_and_invalidates_on_undo_and_append() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let work = dir.path().join("work");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&work).unwrap();
        let cancel = CancellationToken::new();

        let mut store = SessionStore::create(&home, &work, &cancel).unwrap();
        let thread = ThreadId(store.header().id.clone());
        let rewind =
            tiechui_module_rewind::store::Store::new(&home.join("state/rewind"), &work, &thread.0)
                .unwrap();

        let mut item_ids = Vec::new();
        for idx in 0..3 {
            let entry = store
                .append(
                    EntryKind::Message {
                        message: tiechui_model::Message {
                            role: Role::User,
                            content: vec![tiechui_model::Content::Text {
                                text: format!("turn {idx}"),
                                opaque: None,
                            }],
                            opaque: None,
                        },
                        usage: None,
                        model: None,
                        stop_reason: None,
                        reasoning: None,
                        details: None,
                    },
                    &cancel,
                )
                .unwrap();
            let id = entry.id.clone();
            let rel = format!("f{idx}.txt");
            let full = work.join(&rel);
            std::fs::write(&full, format!("before-{idx}\n")).unwrap();
            rewind.before(&id, &rel, &cancel).unwrap();
            std::fs::write(&full, format!("after-{idx}\n")).unwrap();
            rewind.after(&rel, &cancel).unwrap();
            item_ids.push(id);
        }
        let session_path = store.path().to_owned();
        drop(store);

        let server = Server::new(home.clone());
        let (submissions, _rx) = mpsc::channel(1);
        let (_ready_tx, started) = watch::channel(Some(SessionEpoch(1)));
        lock(&server.sessions).insert(
            thread.clone(),
            Live::native_for_test(
                session_path.clone(),
                work.clone(),
                submissions,
                Arc::new(Mutex::new(Projection::default())),
                started,
            ),
        );
        let mut client = TestClient::new(server.clone());

        let empty: TurnsChangesResult = client
            .call_ok(
                "turns/changes",
                json!({ "thread_id": thread, "item_ids": [] }),
            )
            .await;
        assert!(empty.turns.is_empty());

        let replayed = format!("{}-0", item_ids[1]);
        let query = vec![
            item_ids[0].clone(),
            replayed.clone(),
            item_ids[0].clone(),
            "missing-item".into(),
            item_ids[2].clone(),
        ];
        let batch: TurnsChangesResult = client
            .call_ok(
                "turns/changes",
                json!({ "thread_id": thread, "item_ids": query }),
            )
            .await;
        assert_eq!(batch.turns.len(), 3);
        assert!(!batch.turns.contains_key("missing-item"));
        for (idx, key) in [
            (0, item_ids[0].as_str()),
            (1, replayed.as_str()),
            (2, item_ids[2].as_str()),
        ] {
            let single: TurnChanges = client
                .call_ok(
                    "turn/changes",
                    json!({ "thread_id": thread, "item_id": key }),
                )
                .await;
            assert_eq!(batch.turns[key], single);
            assert!(!single.reverted);
            assert_eq!(single.changes.len(), 1);
            assert_eq!(single.changes[0].path, format!("f{idx}.txt"));
            assert_eq!(
                single.changes[0].before.as_deref(),
                Some(format!("before-{idx}\n").as_str())
            );
            assert_eq!(
                single.changes[0].after.as_deref(),
                Some(format!("after-{idx}\n").as_str())
            );
        }

        let undone: TurnChanges = client
            .call_ok(
                "turn/undo",
                json!({ "thread_id": thread, "item_id": item_ids[1] }),
            )
            .await;
        assert!(undone.reverted);
        let after_undo: TurnChanges = client
            .call_ok(
                "turn/changes",
                json!({ "thread_id": thread, "item_id": item_ids[1] }),
            )
            .await;
        assert!(after_undo.reverted);
        let batch_after_undo: TurnsChangesResult = client
            .call_ok(
                "turns/changes",
                json!({ "thread_id": thread, "item_ids": item_ids }),
            )
            .await;
        assert!(batch_after_undo.turns[&item_ids[1]].reverted);
        assert!(!batch_after_undo.turns[&item_ids[0]].reverted);

        let mut reopened = SessionStore::open(&session_path, &cancel).unwrap();
        let extra = reopened
            .append(
                EntryKind::Message {
                    message: tiechui_model::Message {
                        role: Role::User,
                        content: vec![tiechui_model::Content::Text {
                            text: "turn 3".into(),
                            opaque: None,
                        }],
                        opaque: None,
                    },
                    usage: None,
                    model: None,
                    stop_reason: None,
                    reasoning: None,
                    details: None,
                },
                &cancel,
            )
            .unwrap()
            .id
            .clone();
        drop(reopened);

        let extra_changes: TurnChanges = client
            .call_ok(
                "turn/changes",
                json!({ "thread_id": thread, "item_id": extra }),
            )
            .await;
        assert!(extra_changes.changes.is_empty());
        assert!(!extra_changes.reverted);

        client.close().await;
    }

    fn create_session_file(
        home: &Path,
        work: &Path,
        cancel: &CancellationToken,
    ) -> (String, PathBuf) {
        let session = SessionStore::create(home, work, cancel).unwrap();
        (session.header().id.clone(), session.path().to_path_buf())
    }

    fn write_owned_ptc_store(
        home: &Path,
        session_id: &str,
        session_path: &Path,
        value: i64,
    ) -> PathBuf {
        use std::io::Write;
        let state_dir = home.join("state");
        let ptc_root = state_dir.join("ptc");
        let session_dir = ptc_root.join(session_id);
        tiechui_config::private::create_dir_all(&state_dir).unwrap();
        tiechui_config::private::create_dir_all(&ptc_root).unwrap();
        tiechui_config::private::create_dir_all(&session_dir).unwrap();
        let canonical = std::fs::canonicalize(session_path).unwrap();
        let owner = serde_json::json!({ "op": "owner", "path": canonical.to_str().unwrap() });
        let entry = serde_json::json!({ "op": "set", "key": "k", "value": value });
        let body = format!("{owner}\n{entry}\n");
        let mut file =
            tiechui_config::private::open_lock(&session_dir.join("store.jsonl")).unwrap();
        file.write_all(body.as_bytes()).unwrap();
        session_dir
    }

    fn trash_test_dirs() -> (tempfile::TempDir, PathBuf, PathBuf, CancellationToken) {
        let cancel = CancellationToken::new();
        let root = tempfile::tempdir().unwrap();
        let (home, work) = (root.path().join("home"), root.path().join("work"));
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&work).unwrap();
        (root, home, work, cancel)
    }

    #[test]
    fn move_session_to_trash_removes_ptc_store_and_tolerates_missing_store() {
        let (_root, home, work, cancel) = trash_test_dirs();
        let (with_ptc_id, with_ptc_path) = create_session_file(&home, &work, &cancel);
        let (sibling_id, sibling_path) = create_session_file(&home, &work, &cancel);
        let (_, without_ptc_path) = create_session_file(&home, &work, &cancel);

        let with_ptc_dir = write_owned_ptc_store(&home, &with_ptc_id, &with_ptc_path, 1);
        let sibling_dir = write_owned_ptc_store(&home, &sibling_id, &sibling_path, 2);
        std::fs::write(with_ptc_dir.join(".store.tmp.1234.5"), "partial").unwrap();

        let moved = move_session_to_trash(&home, &with_ptc_path, &cancel).unwrap();
        assert!(moved.is_file());
        assert!(!with_ptc_dir.exists());
        assert!(sibling_dir.join("store.jsonl").is_file());

        let moved_without = move_session_to_trash(&home, &without_ptc_path, &cancel).unwrap();
        assert!(moved_without.is_file());
        assert!(sibling_dir.join("store.jsonl").is_file());
    }

    #[test]
    fn move_session_to_trash_preserves_original_ptc_store_when_trashing_duplicate_id_copy() {
        let (_root, home, work, cancel) = trash_test_dirs();
        let (session_id, orig_path) = create_session_file(&home, &work, &cancel);
        let copy_path = orig_path.with_file_name("duplicate-copy.jsonl");
        std::fs::copy(&orig_path, &copy_path).unwrap();

        let ptc_dir = write_owned_ptc_store(&home, &session_id, &orig_path, 42);
        std::fs::write(ptc_dir.join(".store.tmp.1234.5"), "stale").unwrap();

        let moved_copy = move_session_to_trash(&home, &copy_path, &cancel).unwrap();
        assert!(moved_copy.is_file());
        assert!(ptc_dir.join("store.jsonl").is_file());
        assert!(ptc_dir.join(".store.tmp.1234.5").is_file());

        let moved_orig = move_session_to_trash(&home, &orig_path, &cancel).unwrap();
        assert!(moved_orig.is_file());
        assert!(!ptc_dir.exists());
    }

    #[test]
    fn move_session_to_trash_fails_without_moving_session_when_ptc_locked_or_dirty() {
        let (_root, home, work, cancel) = trash_test_dirs();
        let (session_id, session_path) = create_session_file(&home, &work, &cancel);
        let ptc_dir = write_owned_ptc_store(&home, &session_id, &session_path, 7);
        let lock_path = home.join("state").join("ptc").join(".lock");

        let held = tiechui_config::private::open_lock(&lock_path).unwrap();
        held.try_lock().unwrap();
        let err = move_session_to_trash(&home, &session_path, &cancel).unwrap_err();
        assert!(err.contains("locked"), "{err}");
        assert!(session_path.is_file());
        assert!(ptc_dir.join("store.jsonl").is_file());
        drop(held);

        let foreign = ptc_dir.join("notes.txt");
        std::fs::write(&foreign, "user data").unwrap();
        let err = move_session_to_trash(&home, &session_path, &cancel).unwrap_err();
        assert!(err.contains("unexpected entry"), "{err}");
        assert!(session_path.is_file());
        assert!(ptc_dir.join("store.jsonl").is_file());
        assert!(foreign.is_file());
    }

    #[cfg(unix)]
    #[test]
    fn move_session_to_trash_preserves_target_and_ptc_store_when_trashing_symlink() {
        use std::os::unix::fs::symlink;
        let (_root, home, work, cancel) = trash_test_dirs();
        let (session_id, orig_path) = create_session_file(&home, &work, &cancel);
        let link_path = orig_path.with_file_name("session-link.jsonl");
        symlink(&orig_path, &link_path).unwrap();

        let ptc_dir = write_owned_ptc_store(&home, &session_id, &orig_path, 99);
        std::fs::write(ptc_dir.join(".store.tmp.1234.5"), "stale").unwrap();

        let moved_link = move_session_to_trash(&home, &link_path, &cancel).unwrap();
        assert!(std::fs::symlink_metadata(&link_path).is_err());
        assert!(
            std::fs::symlink_metadata(&moved_link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(orig_path.is_file());
        assert!(ptc_dir.join("store.jsonl").is_file());
        assert!(ptc_dir.join(".store.tmp.1234.5").is_file());

        let moved_orig = move_session_to_trash(&home, &orig_path, &cancel).unwrap();
        assert!(moved_orig.is_file());
        assert!(!ptc_dir.exists());
    }

    #[test]
    fn move_session_to_trash_succeeds_with_shared_state_dir_and_no_ptc_dir() {
        let (_root, home, work, cancel) = trash_test_dirs();
        let (_, session_path) = create_session_file(&home, &work, &cancel);
        std::fs::create_dir_all(home.join("state").join("rewind")).unwrap();

        let moved = move_session_to_trash(&home, &session_path, &cancel).unwrap();
        assert!(moved.is_file());
        assert!(!home.join("state").join("ptc").exists());
    }

    #[tokio::test]
    async fn submit_rejects_stale_image_when_branch_epoch_or_live_changes_during_normalization() {
        use tiechui_protocol::{InputContent, InputDelivery};
        const PNG_1X1_B64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg==";

        let home = tempfile::tempdir().unwrap();
        let server = Arc::new(Server::new(home.path().to_owned()));
        let thread = ThreadId("t-branch-race".into());

        let (tx, mut rx) = mpsc::channel(4);
        let projection = Arc::new(Mutex::new(Projection::default()));
        lock(&projection).set_epoch(SessionEpoch(1));
        let (_, started) = watch::channel(Some(SessionEpoch(1)));
        let live = Live::native_for_test(
            home.path().join("s.jsonl"),
            home.path().to_path_buf(),
            tx,
            projection.clone(),
            started,
        );
        lock(&server.sessions).insert(thread.clone(), live.clone());

        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let (captured_live, captured_epoch) = server.live_with_epoch(&thread).unwrap();
        assert_eq!(captured_epoch, SessionEpoch(1));

        let server_task = server.clone();
        let thread_task = thread.clone();
        let entered_task = entered.clone();
        let release_task = release.clone();
        let op = Op::UserInput {
            content: vec![InputContent::Image {
                mime_type: "image/png".into(),
                data: PNG_1X1_B64.into(),
            }],
            delivery: InputDelivery::FollowUp,
            client_id: None,
        };
        let handle = tokio::spawn(async move {
            server_task
                .submit_with_normalizer(
                    &thread_task,
                    captured_live,
                    captured_epoch,
                    op,
                    move |op, cancel| async move {
                        entered_task.notify_one();
                        release_task.notified().await;
                        media::normalize_op(op, cancel).await
                    },
                )
                .await
        });

        entered.notified().await;
        // Concurrent branch switch advances epoch while normalization is in flight.
        lock(&projection).set_epoch(SessionEpoch(2));
        release.notify_one();

        let err = handle.await.unwrap().unwrap_err();
        assert_eq!(err.code, -32602);
        assert!(err.message.contains("epoch"), "{}", err.message);
        assert!(rx.try_recv().is_err(), "stale submission must not enqueue");

        // Concurrent reload swaps Live in server.sessions even if the new Live keeps epoch 2.
        let (tx_new, mut rx_new) = mpsc::channel(4);
        let proj_new = Arc::new(Mutex::new(Projection::default()));
        lock(&proj_new).set_epoch(SessionEpoch(2));
        let (_, started_new) = watch::channel(Some(SessionEpoch(2)));
        let live_new = Live::native_for_test(
            home.path().join("s.jsonl"),
            home.path().to_path_buf(),
            tx_new,
            proj_new,
            started_new,
        );

        let entered2 = Arc::new(Notify::new());
        let release2 = Arc::new(Notify::new());
        let (captured_live2, captured_epoch2) = server.live_with_epoch(&thread).unwrap();
        assert_eq!(captured_epoch2, SessionEpoch(2));
        let server_task2 = server.clone();
        let thread_task2 = thread.clone();
        let entered_task2 = entered2.clone();
        let release_task2 = release2.clone();
        let op2 = Op::UserInput {
            content: vec![InputContent::Image {
                mime_type: "image/png".into(),
                data: PNG_1X1_B64.into(),
            }],
            delivery: InputDelivery::FollowUp,
            client_id: None,
        };
        let handle2 = tokio::spawn(async move {
            server_task2
                .submit_with_normalizer(
                    &thread_task2,
                    captured_live2,
                    captured_epoch2,
                    op2,
                    move |op, cancel| async move {
                        entered_task2.notify_one();
                        release_task2.notified().await;
                        media::normalize_op(op, cancel).await
                    },
                )
                .await
        });

        entered2.notified().await;
        lock(&server.sessions).insert(thread.clone(), live_new);
        release2.notify_one();

        let err2 = handle2.await.unwrap().unwrap_err();
        assert!(err2.message.contains("changed"), "{}", err2.message);
        assert!(rx.try_recv().is_err());
        assert!(rx_new.try_recv().is_err());

        // When Live and epoch stay unchanged, submission succeeds at the captured epoch.
        server
            .submit(
                &thread,
                Op::UserInput {
                    content: vec![InputContent::Image {
                        mime_type: "image/png".into(),
                        data: PNG_1X1_B64.into(),
                    }],
                    delivery: InputDelivery::FollowUp,
                    client_id: None,
                },
            )
            .await
            .unwrap();
        let sub = rx_new.try_recv().unwrap();
        assert_eq!(sub.epoch, SessionEpoch(2));
    }

    #[tokio::test]
    async fn submit_returns_epoch_error_when_actor_rejects_stale_epoch_after_precheck() {
        use tiechui_protocol::{InputContent, InputDelivery};
        const PNG_1X1_B64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg==";

        let home = tempfile::tempdir().unwrap();
        let server = Arc::new(Server::new(home.path().to_owned()));
        let thread = ThreadId("t-actor-race".into());

        let (tx, mut rx) = mpsc::channel(4);
        let (bus, _events_rx, state) = tiechui_core::EventBus::new_with_receipts(16);
        let projection = Arc::new(Mutex::new(Projection::default()));
        lock(&projection).set_epoch(SessionEpoch(1));
        let (_, started) = watch::channel(Some(SessionEpoch(1)));
        let live = Live::native_with_state_for_test(
            home.path().join("s.jsonl"),
            home.path().to_path_buf(),
            tx,
            state,
            projection,
            started,
        );
        lock(&server.sessions).insert(thread.clone(), live);

        // Simulate an actor that already advanced its epoch via Branch after app_server's
        // pre-send projection check passed, so it resolves the submission as EpochMismatch.
        let actor = tokio::spawn(async move {
            let sub = rx.recv().await.unwrap();
            assert_eq!(sub.epoch, SessionEpoch(1));
            bus.resolve_receipt(&sub.id, tiechui_core::SubmissionReceipt::EpochMismatch);
        });

        let err = server
            .submit(
                &thread,
                Op::UserInput {
                    content: vec![InputContent::Image {
                        mime_type: "image/png".into(),
                        data: PNG_1X1_B64.into(),
                    }],
                    delivery: InputDelivery::FollowUp,
                    client_id: None,
                },
            )
            .await
            .unwrap_err();
        actor.await.unwrap();
        assert_eq!(err.code, -32602);
        assert!(err.message.contains("epoch"), "{}", err.message);
    }

    #[tokio::test]
    async fn submit_preserves_ready_accepted_receipt_even_when_shutdown_is_cancelled() {
        use tiechui_protocol::{InputContent, InputDelivery};
        const PNG_1X1_B64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg==";

        let home = tempfile::tempdir().unwrap();
        let server = Arc::new(Server::new(home.path().to_owned()));
        let thread = ThreadId("t-accepted-then-shutdown".into());

        let (tx, mut rx) = mpsc::channel(4);
        let (bus, _events_rx, state) = tiechui_core::EventBus::new_with_receipts(16);
        let projection = Arc::new(Mutex::new(Projection::default()));
        lock(&projection).set_epoch(SessionEpoch(1));
        let (_, started) = watch::channel(Some(SessionEpoch(1)));
        let live = Live::native_with_state_for_test(
            home.path().join("s.jsonl"),
            home.path().to_path_buf(),
            tx,
            state,
            projection,
            started,
        );
        let shutdown = live.shutdown.clone();
        lock(&server.sessions).insert(thread.clone(), live);

        let actor = tokio::spawn(async move {
            let sub = rx.recv().await.unwrap();
            // Resolve Accepted and cancel shutdown before yielding so both select! arms are ready.
            bus.resolve_receipt(&sub.id, tiechui_core::SubmissionReceipt::Accepted);
            shutdown.cancel();
        });

        let accepted_id = server
            .submit(
                &thread,
                Op::UserInput {
                    content: vec![InputContent::Image {
                        mime_type: "image/png".into(),
                        data: PNG_1X1_B64.into(),
                    }],
                    delivery: InputDelivery::FollowUp,
                    client_id: None,
                },
            )
            .await
            .expect("ready Accepted receipt must win over concurrent shutdown cancellation");
        actor.await.unwrap();
        assert!(!accepted_id.submission_id.0.is_empty());
    }

    #[tokio::test]
    async fn app_server_session_resume_delta_and_fallback_rules() {
        use tiechui_protocol::{Item, ItemId, KnownItem, Thread, Turn, TurnId, TurnStatus};

        let dir = tempfile::tempdir().unwrap();
        let server = Server::new(dir.path().to_path_buf());
        let mut client = TestClient::new(server.clone());
        let session_path = dir.path().join("resume-session.jsonl");
        let thread = ThreadId("t-resume".into());
        let projection = Arc::new(Mutex::new(Projection::with_resume_identity(
            server.boot_id.clone(),
            server.next_session_instance.fetch_add(1, Ordering::Relaxed),
        )));
        let (ready_tx, started) = watch::channel(Some(SessionEpoch(1)));
        let (tx, _rx) = mpsc::channel(4);

        let make_ev = |kind: EventKind| Event {
            submission_id: None,
            thread_id: thread.clone(),
            epoch: SessionEpoch(1),
            event: kind,
        };
        let delta_ev = |text: &str| {
            make_ev(EventKind::ItemDelta {
                turn_id: TurnId("turn-1".into()),
                item_id: ItemId("a-1".into()),
                delta: text.into(),
            })
        };

        // Seed initial state in projection.
        {
            let mut p = lock(&projection);
            p.apply(&make_ev(EventKind::ThreadStarted {
                thread: Thread {
                    id: thread.clone(),
                    epoch: SessionEpoch(1),
                    turns: vec![],
                },
                replay: false,
            }));
            p.apply(&make_ev(EventKind::TurnStarted {
                turn: Turn {
                    id: TurnId("turn-1".into()),
                    status: TurnStatus::InProgress,
                    items: vec![Item::Known(KnownItem::AssistantMessage {
                        id: ItemId("a-1".into()),
                        text: String::new(),
                    })],
                    started_at: 1,
                    ended_at: None,
                    error: None,
                    failure: None,
                    model: None,
                },
            }));
        }

        let live = Live::native_for_test(
            session_path.clone(),
            dir.path().to_path_buf(),
            tx,
            projection.clone(),
            started,
        );
        lock(&server.sessions).insert(thread.clone(), live.clone());

        // 1. Initial open without cursor returns Full + resume_token.
        let full: Snapshot = client
            .call_ok("session/open", json!({ "path": session_path }))
            .await;
        assert_eq!(full.mode, Some(ResumeMode::Full));
        let token1 = full.resume_token.clone().unwrap();
        assert!(token1.starts_with("s:"));
        assert_eq!(full.seq, 2);

        // 2. Forward two live events while client is disconnected (simulated by new TestClient).
        server.forward_event(&thread, &live.projection, &ready_tx, delta_ev("hello "));
        server.forward_event(&thread, &live.projection, &ready_tx, delta_ev("world"));

        let mut client2 = TestClient::new(server.clone());
        let delta: Snapshot = client2
            .call_ok(
                "session/open",
                json!({
                    "path": session_path,
                    "resume_token": token1,
                    "since_seq": full.seq,
                }),
            )
            .await;
        assert_eq!(delta.mode, Some(ResumeMode::Delta));
        assert_eq!(delta.resume_token.as_deref(), Some(token1.as_str()));
        assert_eq!(delta.seq, 4);
        assert_eq!(delta.events.len(), 2);
        assert!(
            matches!(&delta.events[0].event, EventKind::ItemDelta { delta, .. } if delta == "hello ")
        );
        assert!(
            matches!(&delta.events[1].event, EventKind::ItemDelta { delta, .. } if delta == "world")
        );

        // 3. Zero-delta resume at current seq returns empty events with Delta mode.
        let zero: Snapshot = client2
            .call_ok(
                "session/open",
                json!({
                    "path": session_path,
                    "resume_token": token1,
                    "since_seq": 4,
                }),
            )
            .await;
        assert_eq!(zero.mode, Some(ResumeMode::Delta));
        assert!(zero.events.is_empty());
        assert_eq!(zero.seq, 4);

        // 4. Broadcast lag resync (rebuild_from) rotates resume_token and forces Full.
        let mut rebuilt_core = SessionProjection::default();
        rebuilt_core.apply(&make_ev(EventKind::ThreadStarted {
            thread: Thread {
                id: thread.clone(),
                epoch: SessionEpoch(1),
                turns: vec![],
            },
            replay: false,
        }));
        server.apply_resync(&thread, &live, &ready_tx, rebuilt_core, 3);
        let after_resync: Snapshot = client2
            .call_ok(
                "session/open",
                json!({
                    "path": session_path,
                    "resume_token": token1,
                    "since_seq": 4,
                }),
            )
            .await;
        assert_eq!(after_resync.mode, Some(ResumeMode::Full));
        let token2 = after_resync.resume_token.clone().unwrap();
        assert_ne!(token1, token2);

        // 5. Replay buffer overflow falls back to Full while keeping same token.
        lock(&live.projection).set_replay_limits_for_test(300, Duration::from_secs(60));
        let base_seq = after_resync.seq;
        for i in 0..8 {
            server.forward_event(
                &thread,
                &live.projection,
                &ready_tx,
                delta_ev(&format!("overflow-payload-{i:04}-0123456789")),
            );
        }
        let overflowed: Snapshot = client2
            .call_ok(
                "session/open",
                json!({
                    "path": session_path,
                    "resume_token": token2,
                    "since_seq": base_seq,
                }),
            )
            .await;
        assert_eq!(overflowed.mode, Some(ResumeMode::Full));
        assert_eq!(overflowed.resume_token.as_deref(), Some(token2.as_str()));

        // 6. Recreated live session (new instance_seq) invalidates prior token.
        lock(&server.sessions).remove(&thread);
        let projection2 = Arc::new(Mutex::new(Projection::with_resume_identity(
            server.boot_id.clone(),
            server.next_session_instance.fetch_add(1, Ordering::Relaxed),
        )));
        lock(&projection2).apply(&make_ev(EventKind::ThreadStarted {
            thread: Thread {
                id: thread.clone(),
                epoch: SessionEpoch(1),
                turns: vec![],
            },
            replay: false,
        }));
        let (tx2, _rx2) = mpsc::channel(4);
        let (_ready2, started2) = watch::channel(Some(SessionEpoch(1)));
        let live2 = Live::native_for_test(
            session_path.clone(),
            dir.path().to_path_buf(),
            tx2,
            projection2,
            started2,
        );
        lock(&server.sessions).insert(thread.clone(), live2);
        let reopened: Snapshot = client2
            .call_ok(
                "session/open",
                json!({
                    "path": session_path,
                    "resume_token": token2,
                    "since_seq": overflowed.seq,
                }),
            )
            .await;
        assert_eq!(reopened.mode, Some(ResumeMode::Full));
        assert_ne!(reopened.resume_token.as_deref(), Some(token2.as_str()));

        // 7. New Server instance (daemon restart) has a different boot_id.
        let server2 = Server::new(dir.path().to_path_buf());
        assert_ne!(server.boot_id, server2.boot_id);
        server.shutdown.cancel();
        server2.shutdown.cancel();
    }

    fn seed_session_with_origin(
        home: &Path,
        cwd: &Path,
        first_message: Option<&str>,
        title: Option<&str>,
        archived_at: Option<u64>,
        origin: Option<tiechui_session::SessionOrigin>,
    ) -> (String, PathBuf) {
        let cancel = CancellationToken::new();
        let mut store =
            SessionStore::create_for_runtime(home, cwd, None, false, origin, &cancel).unwrap();
        if let Some(text) = first_message {
            store
                .append(
                    EntryKind::Message {
                        message: tiechui_model::Message {
                            role: Role::User,
                            content: vec![tiechui_model::Content::Text {
                                text: text.into(),
                                opaque: None,
                            }],
                            opaque: None,
                        },
                        usage: None,
                        model: None,
                        stop_reason: None,
                        reasoning: None,
                        details: None,
                    },
                    &cancel,
                )
                .unwrap();
        }
        let id = store.header().id.clone();
        let path = store.path().to_path_buf();
        drop(store);
        if title.is_some() || archived_at.is_some() {
            tiechui_session::update_meta(&path, |meta| {
                meta.title = title.map(str::to_owned);
                meta.archived_at = archived_at;
            })
            .unwrap();
        }
        (id, path)
    }

    #[tokio::test]
    async fn session_origin_list_resolves_titles_archive_deleted_and_cross_project() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let proj_a = dir.path().join("proj-a");
        let proj_b = dir.path().join("proj-b");
        std::fs::create_dir_all(&proj_a).unwrap();
        std::fs::create_dir_all(&proj_b).unwrap();

        let (orig_titled, _) = seed_session_with_origin(
            &home,
            &proj_a,
            Some("fallback message"),
            Some("Explicit Origin"),
            None,
            None,
        );
        let (orig_msg, _) = seed_session_with_origin(
            &home,
            &proj_a,
            Some("First message display title"),
            None,
            None,
            None,
        );
        let (orig_archived, _) = seed_session_with_origin(
            &home,
            &proj_a,
            Some("Archived origin message"),
            None,
            Some(1234),
            None,
        );
        let (orig_other_proj, _) = seed_session_with_origin(
            &home,
            &proj_b,
            Some("other proj prompt"),
            Some("Cross Project Origin"),
            None,
            None,
        );
        let (orig_deleted, deleted_path) = seed_session_with_origin(
            &home,
            &proj_a,
            Some("soon gone"),
            Some("Deleted Origin"),
            None,
            None,
        );
        std::fs::remove_file(&deleted_path).unwrap();

        let (plain_id, _) =
            seed_session_with_origin(&home, &proj_a, Some("plain"), None, None, None);
        let cases = [
            (orig_titled, None, Some("Explicit Origin"), false),
            (orig_msg, None, Some("First message display title"), false),
            (orig_archived, None, Some("Archived origin message"), true),
            (
                orig_other_proj,
                Some("bot-7"),
                Some("Cross Project Origin"),
                false,
            ),
            (orig_deleted, None, None, false),
        ];
        let expected: Vec<(String, SessionOriginView)> = cases
            .into_iter()
            .enumerate()
            .map(|(idx, (orig_id, bot_id, title, archived))| {
                let child_id = seed_session_with_origin(
                    &home,
                    &proj_a,
                    Some(&format!("child-{idx}")),
                    None,
                    None,
                    Some(tiechui_session::SessionOrigin {
                        session_id: orig_id.clone(),
                        bot_id: bot_id.map(str::to_owned),
                    }),
                )
                .0;
                (
                    child_id,
                    SessionOriginView {
                        session_id: ThreadId(orig_id),
                        bot_id: bot_id.map(str::to_owned),
                        title: title.map(str::to_owned),
                        archived,
                    },
                )
            })
            .collect();

        let mut client = TestClient::new(Server::new(home));
        let raw_list: Value = client
            .call_ok("session/list", json!({ "cwd": proj_a, "archived": false }))
            .await;
        let plain_wire = raw_list
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["thread_id"] == plain_id)
            .unwrap();
        assert!(plain_wire.get("origin").is_none());

        let listed: Vec<SessionSummary> = serde_json::from_value(raw_list).unwrap();
        let by_id: HashMap<&str, &SessionSummary> = listed
            .iter()
            .map(|item| (item.thread_id.0.as_str(), item))
            .collect();
        for (child_id, want) in expected {
            assert_eq!(by_id[child_id.as_str()].origin, Some(want));
        }
        client.close().await;
    }

    #[cfg(feature = "workspace")]
    #[tokio::test]
    async fn session_origin_list_populates_bot_sessions_and_unspoken_worktree() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let repo = dir.path().join("repo");
        worktree_tests::init_repo(&repo);

        let server = Server::new(home.clone());
        let mut client = TestClient::new(server.clone());
        let bot: BotRecord = client
            .call_ok("bots/create", json!({ "name": "编排助手" }))
            .await;
        let reset: BotResetHomeResult = client
            .call_ok("bots/reset_home", json!({ "bot_id": bot.id }))
            .await;
        let main_id = reset.session.thread_id;

        let insert_unspoken_live = |id: &str, path: PathBuf, cwd: PathBuf| {
            let (tx, _rx) = mpsc::channel(4);
            let (_ready, started) = watch::channel(Some(SessionEpoch(0)));
            let live = Live::native_for_test(
                path,
                cwd,
                tx,
                Arc::new(Mutex::new(Projection::default())),
                started,
            );
            lock(&server.sessions).insert(ThreadId(id.to_owned()), live);
        };
        let origin = tiechui_session::SessionOrigin {
            session_id: main_id.0.clone(),
            bot_id: Some(bot.id.clone()),
        };
        let (bot_child_id, _) = seed_session_with_origin(
            &home,
            &bot.path,
            Some("subtask in bot"),
            None,
            None,
            Some(origin.clone()),
        );
        let (bot_unspoken_id, bot_unspoken_path) =
            seed_session_with_origin(&home, &bot.path, None, None, None, Some(origin.clone()));
        insert_unspoken_live(&bot_unspoken_id, bot_unspoken_path, bot.path.clone());
        let bot_sessions: Vec<SessionSummary> = client
            .call_ok("session/list", json!({ "cwd": bot.path }))
            .await;
        let expected_bot_origin = SessionOriginView {
            session_id: main_id.clone(),
            bot_id: Some(bot.id.clone()),
            title: Some("主对话".into()),
            archived: false,
        };
        for sid in [&bot_child_id, &bot_unspoken_id] {
            let item = bot_sessions.iter().find(|s| s.thread_id.0 == *sid).unwrap();
            assert_eq!(item.origin.as_ref(), Some(&expected_bot_origin));
        }

        let wt: tiechui_protocol::workspace::WorktreeEntry = client
            .call_ok("worktree/create", json!({ "root": repo }))
            .await;
        tiechui_workspace::adopt_worktree_bot_owner(
            &home,
            Path::new(&wt.path),
            &bot.id,
            Some(main_id.clone()),
        )
        .unwrap();
        let (unspoken_id, unspoken_path) =
            seed_session_with_origin(&home, Path::new(&wt.path), None, None, None, Some(origin));
        insert_unspoken_live(&unspoken_id, unspoken_path, PathBuf::from(&wt.path));

        let proj_sessions: Vec<SessionSummary> =
            client.call_ok("session/list", json!({ "cwd": repo })).await;
        let unspoken = proj_sessions
            .iter()
            .find(|s| s.thread_id.0 == unspoken_id)
            .unwrap();
        assert_eq!(unspoken.origin.as_ref(), Some(&expected_bot_origin));
        client.close().await;
    }

    #[cfg(feature = "fake-runtime")]
    #[tokio::test]
    async fn session_origin_start_new_writes_header_origin_for_native_and_external() {
        let Some((home, work)) = multi_client_tests::fake_lifecycle_harness::fake_home_child(
            "TC_TEST_SESSION_ORIGIN_START_NEW",
            "app_server::tests::session_origin_start_new_writes_header_origin_for_native_and_external",
        ) else {
            return;
        };
        let server = multi_client_tests::fake_lifecycle_harness::server_with_fakes(home.clone());
        let mut client = TestClient::new(server.clone());
        let _: Value = client
            .call_ok(
                "providers/save",
                json!({
                    "name": "fixture",
                    "wire": "openai-completions",
                    "base_url": "http://127.0.0.1:9",
                    "api_key": "sk-test"
                }),
            )
            .await;
        let _: Value = client
            .call_ok(
                "providers/save_model",
                json!({
                    "provider": "fixture",
                    "previous": null,
                    "model": {
                        "id": "main",
                        "context_window": 64_000,
                        "max_output": 4_096,
                        "levels": ["off"],
                        "mapping": {},
                        "images": false
                    }
                }),
            )
            .await;
        let _: Value = client
            .call_ok(
                "config/update",
                json!({ "key": "model", "value": "fixture/main" }),
            )
            .await;

        let cases = [
            (
                None,
                tiechui_session::SessionOrigin {
                    session_id: "parent-native".into(),
                    bot_id: None,
                },
            ),
            (
                Some("fake"),
                tiechui_session::SessionOrigin {
                    session_id: "parent-ext".into(),
                    bot_id: Some("bot-9".into()),
                },
            ),
        ];
        for (runtime, origin) in cases {
            let (_, live) = server
                .start_new(
                    runtime,
                    work.clone(),
                    SessionConfigParams::default(),
                    false,
                    Some(origin.clone()),
                    AttachHolder::Headless,
                )
                .await
                .unwrap();
            assert_eq!(
                tiechui_session::read_header(&live.path).unwrap().origin,
                Some(origin)
            );
        }
        client.close().await;
    }

    #[test]
    fn session_origin_resolver_caches_per_id_and_skips_when_absent() {
        let make = |id: &str, title: Option<&str>, origin_id: Option<&str>| SessionSummary {
            thread_id: ThreadId(id.into()),
            path: format!("/tmp/{id}.jsonl"),
            cwd: "/tmp/work".into(),
            worktree: None,
            created_at: 1,
            modified: 2,
            first_message: format!("msg-{id}"),
            title: title.map(str::to_owned),
            archived_at: None,
            parent: None,
            live: None,
            runtime: Some("chui".into()),
            capabilities: None,
            marks: None,
            origin: origin_id.map(|oid| SessionOriginView {
                session_id: ThreadId(oid.into()),
                bot_id: None,
                title: None,
                archived: false,
            }),
        };

        let mut plain = vec![make("s1", Some("A"), None), make("s2", None, None)];
        apply_session_origins(&mut plain, |_| {
            panic!("lookup must not run when no listed session has an origin")
        });

        let mut mixed = vec![
            make("in-list", Some("Local Parent"), None),
            make("c1", None, Some("in-list")),
            make("c2", None, Some("off-list")),
            make("c3", None, Some("off-list")),
            make("c4", None, Some("gone")),
            make("c5", None, Some("gone")),
        ];
        let mut counts: HashMap<String, usize> = HashMap::new();
        apply_session_origins(&mut mixed, |id| {
            *counts.entry(id.to_owned()).or_default() += 1;
            if id == "off-list" {
                ResolvedOrigin {
                    title: Some("Remote Parent".into()),
                    archived: true,
                }
            } else {
                ResolvedOrigin::default()
            }
        });
        assert_eq!(counts.get("in-list"), None);
        assert_eq!(counts.get("off-list"), Some(&1));
        assert_eq!(counts.get("gone"), Some(&1));
        assert_eq!(
            mixed[1].origin.as_ref().and_then(|o| o.title.as_deref()),
            Some("Local Parent")
        );
        assert_eq!(
            mixed[2].origin.as_ref().and_then(|o| o.title.as_deref()),
            Some("Remote Parent")
        );
        assert!(mixed[3].origin.as_ref().unwrap().archived);
        assert_eq!(
            mixed[4].origin.as_ref().and_then(|o| o.title.as_deref()),
            None
        );
        assert!(!mixed[5].origin.as_ref().unwrap().archived);
    }
}
