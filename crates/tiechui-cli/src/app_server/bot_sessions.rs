use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};

use serde_json::Value;
use tiechui_model::{Content, Role};
use tiechui_protocol::app::{BotRecord, LiveState};
use tiechui_protocol::{
    ApprovalId, ApprovalRequest, DEFAULT_RUNTIME, Event, EventKind, InputContent, Item, KnownItem,
    Op, SubagentItem, ThreadId, Turn, TurnId, TurnStatus,
};
use tiechui_runtime::PermissionRank;
use tiechui_session::{EntryKind, SessionStore, Summary};
use tokio::net::TcpStream;
use tokio_util::sync::CancellationToken;

use super::{Live, Server, lock};
use crate::bot::{
    BOT_CREDENTIAL_VERSION, BotCredentialHandle, BotLoopbackRequest, BotSessionAction,
    BotSessionBinding, BotSessionCredential, BotSessionHost, BotSessionListItem,
    BotSessionListResult, BotSessionReadResult, BotSessionSendResult, BotSessionStepView,
    BotSessionStopResult, BotSessionTurnView,
};
use crate::loopback::{
    self, LOOPBACK_IO_TIMEOUT, LeaseGuard, LeaseOwner, LoopbackServer, constant_time_eq,
    generate_secret_token, read_request_line, remove_file_quietly, write_credential_atomic,
    write_loopback_response,
};

const DEFAULT_READ_LIMIT: usize = 10;
const MAX_READ_LIMIT: usize = 50;
const MAX_PERSISTED_LIST: usize = 50;
const SUMMARY_CHARS: usize = 160;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum BotContextChange {
    Settings,
    Soul,
    Memory,
}

#[derive(Default)]
struct BotContextTrack {
    rev: u64,
    history: Vec<(u64, BotContextChange)>,
}

#[derive(Default)]
struct BotHotSyncState {
    bots: HashMap<String, BotContextTrack>,
    session_revs: HashMap<ThreadId, u64>,
}

#[cfg(feature = "workspace")]
#[derive(Clone)]
struct MemoryTurnGuard {
    bot_id: String,
    bot_dir: PathBuf,
    baseline_facts: Vec<String>,
    forgotten_facts: Vec<String>,
}

struct ActiveCredential {
    lease_id: u64,
    token: String,
    session_id: String,
    cwd: PathBuf,
    file_path: PathBuf,
}

impl LeaseOwner for BotSessionHub {
    fn release_lease(&self, thread_id: &ThreadId, lease_id: u64) -> bool {
        let (removed, should_delete) =
            loopback::release_active_lease(&self.active, thread_id, lease_id, |c| c.lease_id);
        if removed {
            self.unregister_session_context(thread_id);
        }
        should_delete
    }
}

impl BotCredentialHandle for LeaseGuard<BotSessionHub> {
    fn revoke(&self) {
        LeaseGuard::revoke(self);
    }
}

pub(super) struct BotSessionHub {
    home: PathBuf,
    server: Weak<Server>,
    self_weak: Weak<Self>,
    loopback: LoopbackServer,
    active: Mutex<HashMap<ThreadId, ActiveCredential>>,
    next_lease: AtomicU64,
    hot_sync: Mutex<BotHotSyncState>,
    #[cfg(feature = "workspace")]
    memory_turns: Mutex<HashMap<ThreadId, MemoryTurnGuard>>,
}

impl BotSessionHub {
    pub(super) fn new(home: PathBuf, server: Weak<Server>) -> Arc<Self> {
        Arc::new_cyclic(|self_weak| Self {
            home,
            server,
            self_weak: self_weak.clone(),
            loopback: LoopbackServer::default(),
            active: Mutex::default(),
            next_lease: AtomicU64::new(1),
            hot_sync: Mutex::default(),
            #[cfg(feature = "workspace")]
            memory_turns: Mutex::default(),
        })
    }

    pub(super) fn shutdown(&self) {
        self.loopback.shutdown();
        let drained: Vec<ActiveCredential> =
            lock(&self.active).drain().map(|(_, cred)| cred).collect();
        for cred in drained {
            remove_file_quietly(&cred.file_path);
        }
        lock(&self.hot_sync).session_revs.clear();
        #[cfg(feature = "workspace")]
        lock(&self.memory_turns).clear();
    }

    pub(super) fn mark_context_dirty(&self, bot_id: &str, change: BotContextChange) {
        let mut state = lock(&self.hot_sync);
        let track = state.bots.entry(bot_id.to_owned()).or_default();
        track.rev = track.rev.saturating_add(1);
        let rev = track.rev;
        track.history.push((rev, change));
        if track.history.len() > 64 {
            let excess = track.history.len() - 64;
            track.history.drain(..excess);
        }
    }

    pub(super) fn register_session_context_for_bot(&self, thread_id: &ThreadId, bot_id: &str) {
        let mut state = lock(&self.hot_sync);
        let current = state.bots.get(bot_id).map_or(0, |track| track.rev);
        state
            .session_revs
            .entry(thread_id.clone())
            .or_insert(current);
    }

    pub(super) fn register_session_context(&self, thread_id: &ThreadId, cwd: &Path) {
        if let Some(bot) = resolve_bot(&self.home, cwd) {
            self.register_session_context_for_bot(thread_id, &bot.id);
        }
    }

    pub(super) fn unregister_session_context(&self, thread_id: &ThreadId) {
        lock(&self.hot_sync).session_revs.remove(thread_id);
        #[cfg(feature = "workspace")]
        lock(&self.memory_turns).remove(thread_id);
    }

    fn take_pending_context_changes(
        &self,
        thread_id: &ThreadId,
        bot_id: &str,
    ) -> Option<(bool, bool, bool)> {
        let mut state = lock(&self.hot_sync);
        let (latest_rev, changes) = {
            let track = state.bots.get(bot_id)?;
            let synced = state.session_revs.get(thread_id).copied().unwrap_or(0);
            if synced >= track.rev {
                return None;
            }
            let mut settings = false;
            let mut soul = false;
            let mut memory = false;
            let oldest_tracked = track.history.first().map_or(track.rev, |(r, _)| *r);
            if synced + 1 < oldest_tracked {
                settings = true;
                soul = true;
                memory = true;
            } else {
                for &(rev, kind) in &track.history {
                    if rev > synced {
                        match kind {
                            BotContextChange::Settings => settings = true,
                            BotContextChange::Soul => soul = true,
                            BotContextChange::Memory => memory = true,
                        }
                    }
                }
            }
            (track.rev, (settings, soul, memory))
        };
        state.session_revs.insert(thread_id.clone(), latest_rev);
        Some(changes)
    }

    #[cfg(feature = "workspace")]
    pub(super) fn take_context_update_for_bot(
        &self,
        thread_id: &ThreadId,
        bot: &BotRecord,
    ) -> Option<String> {
        let (settings, soul_dirty, memory_dirty) =
            self.take_pending_context_changes(thread_id, &bot.id)?;
        let soul = soul_dirty
            .then(|| fs::read_to_string(bot.path.join("SOUL.md")).ok())
            .flatten()
            .filter(|s| !s.trim().is_empty());
        let memory_raw = memory_dirty
            .then(|| fs::read_to_string(bot.path.join("MEMORY.md")).ok())
            .flatten();
        let memory_sliced = memory_raw.as_deref().and_then(|full| {
            let (excerpt, rem) = tiechui_workspace::slice_memory_lines(full);
            excerpt.map(|ex| (ex, rem))
        });
        let memory_ref = memory_sliced.as_ref().map(|(ex, rem)| (ex.as_str(), *rem));
        if !settings && soul.is_none() && memory_ref.is_none() {
            return None;
        }
        Some(tiechui_workspace::render_hot_sync_fragment(
            bot,
            settings,
            soul.as_deref(),
            memory_ref,
        ))
    }

    #[cfg(feature = "workspace")]
    pub(super) fn take_context_update_for_cwd(
        &self,
        thread_id: &ThreadId,
        cwd: &Path,
    ) -> Option<String> {
        let bot = resolve_bot(&self.home, cwd)?;
        self.take_context_update_for_bot(thread_id, &bot)
    }

    #[cfg(feature = "workspace")]
    pub(super) fn begin_memory_turn(&self, thread_id: &ThreadId, cwd: &Path) {
        let Some(bot) = resolve_bot(&self.home, cwd) else {
            return;
        };
        let baseline_facts = tiechui_workspace::snapshot_bot_memory_facts(&bot.path);
        lock(&self.memory_turns).insert(
            thread_id.clone(),
            MemoryTurnGuard {
                bot_id: bot.id,
                bot_dir: bot.path,
                baseline_facts,
                forgotten_facts: Vec::new(),
            },
        );
    }

    #[cfg(feature = "workspace")]
    pub(super) fn finish_memory_turn(&self, thread_id: &ThreadId) {
        let Some(guard) = lock(&self.memory_turns).remove(thread_id) else {
            return;
        };
        if let Err(err) = tiechui_workspace::restore_missing_memory_facts(
            &guard.bot_dir,
            &guard.baseline_facts,
            &guard.forgotten_facts,
        ) {
            eprintln!(
                "chui: failed to restore MEMORY.md facts for bot {}: {}",
                guard.bot_id, err.message
            );
        }
    }

    #[cfg(feature = "workspace")]
    pub(super) fn refresh_memory_baseline_for_bot(&self, bot_id: &str, bot_dir: &Path) {
        let snapshot = tiechui_workspace::snapshot_bot_memory_facts(bot_dir);
        let mut turns = lock(&self.memory_turns);
        for guard in turns.values_mut() {
            if guard.bot_id == bot_id {
                guard.baseline_facts = snapshot.clone();
                guard.forgotten_facts.clear();
            }
        }
    }

    #[cfg(feature = "workspace")]
    fn restorable_facts(&self, bot_id: &str) -> Vec<String> {
        lock(&self.memory_turns)
            .values()
            .filter(|guard| guard.bot_id == bot_id)
            .flat_map(|guard| {
                tiechui_workspace::collect_missing_memory_facts(
                    "",
                    &guard.baseline_facts,
                    &guard.forgotten_facts,
                )
            })
            .collect()
    }

    #[cfg(feature = "workspace")]
    pub(super) fn record_forgotten_facts(&self, bot_id: &str, removed: &[String]) {
        if removed.is_empty() {
            return;
        }
        let mut turns = lock(&self.memory_turns);
        for guard in turns.values_mut() {
            if guard.bot_id == bot_id {
                guard.forgotten_facts.extend(removed.iter().cloned());
            }
        }
    }

    fn ensure_endpoint(&self) -> Result<SocketAddr, String> {
        self.loopback
            .ensure_endpoint(self.self_weak.clone(), "bot", serve_connection)
    }

    fn authenticate(&self, candidate: &str) -> Result<String, String> {
        let active = lock(&self.active);
        let mut matched: Option<String> = None;
        for cred in active.values() {
            if constant_time_eq(cred.token.as_bytes(), candidate.as_bytes()) {
                matched = Some(cred.session_id.clone());
            }
        }
        matched.ok_or_else(|| "unauthorized or revoked bot session credential".into())
    }
}

impl Drop for BotSessionHub {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[tiechui_module_api::async_trait]
impl BotSessionHost for BotSessionHub {
    fn issue_session_file(
        &self,
        session_id: &str,
        cwd: &Path,
    ) -> Result<Option<BotSessionBinding>, String> {
        let Some(bot) = resolve_bot(&self.home, cwd) else {
            return Ok(None);
        };
        let endpoint = self.ensure_endpoint()?;
        let lease_id = self.next_lease.fetch_add(1, Ordering::Relaxed);
        let token = generate_secret_token(lease_id)?;
        let cred = BotSessionCredential {
            version: BOT_CREDENTIAL_VERSION,
            endpoint: endpoint.to_string(),
            token: token.clone(),
            session_id: session_id.to_owned(),
            bot_id: bot.id.clone(),
        };
        let run_dir = self.home.join("run");
        let file_path = write_credential_atomic(&run_dir, "bot-session", session_id, &cred)?;
        let thread_id = ThreadId(session_id.to_owned());
        self.register_session_context_for_bot(&thread_id, &bot.id);
        lock(&self.active).insert(
            thread_id.clone(),
            ActiveCredential {
                lease_id,
                token,
                session_id: session_id.to_owned(),
                cwd: cwd.to_path_buf(),
                file_path: file_path.clone(),
            },
        );
        let lease = Arc::new(LeaseGuard::new(
            self.self_weak.clone(),
            thread_id,
            lease_id,
            file_path.clone(),
        ));
        Ok(Some(BotSessionBinding { file_path, lease }))
    }

    async fn execute(
        &self,
        caller_session_id: &str,
        action: BotSessionAction,
    ) -> Result<Value, String> {
        let server = self
            .server
            .upgrade()
            .ok_or_else(|| "app-server is shutting down".to_owned())?;
        let cwd = lock(&self.active)
            .get(&ThreadId(caller_session_id.to_owned()))
            .map(|cred| cred.cwd.clone())
            .ok_or_else(|| format!("bot session {caller_session_id} is not active"))?;
        #[cfg(feature = "workspace")]
        if action_requires_bots_enabled(&action)
            && !super::bots::bots_enabled_for_home(&server.home)
        {
            return Err(super::bots::BOTS_DISABLED_ERR.to_owned());
        }
        server.touch();
        let caller_bot = resolve_bot(&server.home, &cwd).ok_or_else(|| {
            format!("session {caller_session_id} does not belong to a registered Bot")
        })?;
        dispatch_action(&server, caller_session_id, &caller_bot, action).await
    }
}

#[cfg(feature = "workspace")]
fn action_requires_bots_enabled(action: &BotSessionAction) -> bool {
    !matches!(
        action,
        BotSessionAction::List
            | BotSessionAction::Read { .. }
            | BotSessionAction::WorktreeList(_)
            | BotSessionAction::TakeContextUpdate
    )
}

async fn dispatch_action(
    server: &Arc<Server>,
    caller_id: &str,
    caller_bot: &BotRecord,
    action: BotSessionAction,
) -> Result<Value, String> {
    match action {
        BotSessionAction::List => exec_list(server).await,
        BotSessionAction::Read { session_id, limit } => {
            let id = clean_target_id(&session_id)?;
            exec_read(server, &id, limit).await
        }
        BotSessionAction::Send {
            session_id,
            message,
        } => {
            let id = reject_self_target(caller_id, &session_id)?;
            let caller_mode = server.live_permission_mode(&ThreadId(caller_id.to_owned()));
            exec_send(
                server,
                &caller_bot.name,
                caller_mode.as_deref(),
                &id,
                &message,
            )
            .await
        }
        BotSessionAction::Stop { session_id } => {
            let id = reject_self_target(caller_id, &session_id)?;
            exec_stop(server, &id).await
        }
        BotSessionAction::MemoryForget { fact } => {
            exec_memory_forget(server, caller_id, caller_bot, &fact).await
        }
        BotSessionAction::TakeContextUpdate => {
            exec_take_context_update(server, caller_id, caller_bot).await
        }
        other => super::bot_worktrees::dispatch_action(server, caller_id, caller_bot, other).await,
    }
}

async fn exec_memory_forget(
    server: &Arc<Server>,
    caller_id: &str,
    caller_bot: &BotRecord,
    fact: &str,
) -> Result<Value, String> {
    #[cfg(not(feature = "workspace"))]
    {
        let _ = (server, caller_id, caller_bot, fact);
        Err("workspace feature is disabled".into())
    }
    #[cfg(feature = "workspace")]
    {
        let bot_dir = caller_bot.path.clone();
        let bot_id = caller_bot.id.clone();
        let fact_owned = fact.to_owned();
        let baseline_facts = server.bot_sessions.restorable_facts(&bot_id);
        let res = tokio::task::spawn_blocking(move || {
            tiechui_workspace::forget_bot_memory_fact(&bot_dir, &baseline_facts, &fact_owned)
        })
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.message)?;
        if !res.removed.is_empty() {
            server
                .bot_sessions
                .record_forgotten_facts(&bot_id, &res.removed);
            server
                .bot_sessions
                .mark_context_dirty(&bot_id, BotContextChange::Memory);
            let caller_thread = ThreadId(caller_id.to_owned());
            let _ = server
                .bot_sessions
                .take_pending_context_changes(&caller_thread, &bot_id);
        }
        serde_json::to_value(res).map_err(|e| e.to_string())
    }
}

async fn exec_take_context_update(
    server: &Arc<Server>,
    caller_id: &str,
    caller_bot: &BotRecord,
) -> Result<Value, String> {
    #[cfg(not(feature = "workspace"))]
    {
        let _ = (server, caller_id, caller_bot);
        Ok(serde_json::json!({ "context": Value::Null }))
    }
    #[cfg(feature = "workspace")]
    {
        let thread = ThreadId(caller_id.to_owned());
        let bot = caller_bot.clone();
        let hub = server.bot_sessions.clone();
        let ctx =
            tokio::task::spawn_blocking(move || hub.take_context_update_for_bot(&thread, &bot))
                .await
                .map_err(|e| e.to_string())?;
        Ok(serde_json::json!({ "context": ctx }))
    }
}

fn clean_target_id(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("session_id must not be empty".into());
    }
    Ok(trimmed.to_owned())
}

fn reject_self_target(caller_id: &str, raw_target: &str) -> Result<String, String> {
    let target = clean_target_id(raw_target)?;
    if target == caller_id {
        return Err(format!(
            "refusing self-targeted operation on current bot session {target}"
        ));
    }
    Ok(target)
}

async fn serve_connection(hub: Arc<BotSessionHub>, mut stream: TcpStream) {
    let outcome = handle_connection(&hub, &mut stream).await;
    write_loopback_response(&mut stream, outcome).await;
}

async fn handle_connection(hub: &BotSessionHub, stream: &mut TcpStream) -> Result<Value, String> {
    let line = tokio::time::timeout(LOOPBACK_IO_TIMEOUT, read_request_line(stream, "bot"))
        .await
        .map_err(|_| "bot loopback request timed out".to_owned())??;
    let req: BotLoopbackRequest =
        serde_json::from_str(&line).map_err(|e| format!("invalid bot request: {e}"))?;
    let caller_id = hub.authenticate(&req.token)?;
    hub.execute(&caller_id, req.action).await
}

#[cfg(feature = "workspace")]
pub(super) fn resolve_bot(home: &Path, cwd: &Path) -> Option<BotRecord> {
    tiechui_workspace::bot_for_cwd(home, cwd)
}

#[cfg(not(feature = "workspace"))]
pub(super) fn resolve_bot(_home: &Path, _cwd: &Path) -> Option<BotRecord> {
    None
}

#[cfg(feature = "workspace")]
fn load_known_bots(server: &Server) -> Vec<BotRecord> {
    server
        .workspace
        .bots()
        .and_then(|b| b.list())
        .unwrap_or_default()
}

#[cfg(not(feature = "workspace"))]
fn load_known_bots(_server: &Server) -> Vec<BotRecord> {
    Vec::new()
}

pub(super) fn bot_id_for_cwd(bots: &[BotRecord], cwd: &Path) -> Option<String> {
    #[cfg(feature = "workspace")]
    {
        bots.iter()
            .find(|bot| tiechui_workspace::is_path_within(cwd, &bot.path))
            .map(|bot| bot.id.clone())
    }
    #[cfg(not(feature = "workspace"))]
    {
        let _ = (bots, cwd);
        None
    }
}

pub(super) struct LiveSessionSnap {
    pub(super) session_id: String,
    pub(super) path: PathBuf,
    pub(super) cwd: PathBuf,
    pub(super) runtime: String,
    pub(super) state: LiveState,
    pub(super) folded: FoldedSnapshot,
}

pub(super) struct FoldedSnapshot {
    pub(super) turns: Vec<Turn>,
    pub(super) in_flight_tools: Vec<String>,
    #[cfg_attr(not(feature = "workspace"), allow(dead_code))]
    pub(super) pending_approvals: Vec<(ApprovalId, String)>,
}

pub(super) fn snapshot_open_sessions(server: &Server) -> Vec<LiveSessionSnap> {
    lock(&server.sessions)
        .iter()
        .map(|(thread_id, live)| snapshot_one_live(thread_id, live))
        .collect()
}

fn snapshot_one_live(thread_id: &ThreadId, live: &Live) -> LiveSessionSnap {
    let (state, events) = {
        let proj = lock(&live.projection);
        (proj.state(), proj.snapshot())
    };
    LiveSessionSnap {
        session_id: thread_id.0.clone(),
        path: live.path.clone(),
        cwd: live.cwd.clone(),
        runtime: live.runtime.clone(),
        state,
        folded: fold_snapshot_events(&events),
    }
}

pub(super) fn active_turn_id(live: &Live) -> Option<TurnId> {
    let events = lock(&live.projection).snapshot();
    active_turn_id_in_events(&events)
}

pub(super) fn active_turn_id_in_events(events: &[Event]) -> Option<TurnId> {
    let mut current = None;
    for ev in events {
        match &ev.event {
            EventKind::ThreadStarted { .. } | EventKind::TurnCompleted { .. } => current = None,
            EventKind::TurnStarted { turn } => current = Some(turn.id.clone()),
            _ => {}
        }
    }
    current
}

pub(super) fn fold_snapshot_events(events: &[Event]) -> FoldedSnapshot {
    let mut state = SnapshotFoldState::default();
    for ev in events {
        state.apply(&ev.event);
    }
    state.finish()
}

#[derive(Default)]
struct SnapshotFoldState {
    completed: Vec<Turn>,
    active: Option<Turn>,
    completed_calls: HashSet<String>,
    pending_approvals: Vec<(ApprovalId, String)>,
}

impl SnapshotFoldState {
    fn apply(&mut self, kind: &EventKind) {
        if self.apply_turn_lifecycle(kind) {
            return;
        }
        self.apply_turn_detail(kind);
    }

    fn apply_turn_lifecycle(&mut self, kind: &EventKind) -> bool {
        match kind {
            EventKind::ThreadStarted { thread, .. } => {
                self.completed = thread.turns.clone();
                self.active = None;
                self.completed_calls.clear();
                self.pending_approvals.clear();
            }
            EventKind::TurnStarted { turn } => {
                self.completed_calls = finished_call_ids(&turn.items);
                self.active = Some(turn.clone());
            }
            EventKind::TurnCompleted { turn } => self.on_turn_completed(turn),
            _ => return false,
        }
        true
    }

    fn apply_turn_detail(&mut self, kind: &EventKind) {
        match kind {
            EventKind::ItemStarted { item, .. } => self.on_item_started(item),
            EventKind::ItemCompleted { item, .. } => self.on_item_completed(item),
            EventKind::ItemDelta { item_id, delta, .. } => {
                if let Some(turn) = self.active.as_mut() {
                    append_item_delta(&mut turn.items, &item_id.0, delta);
                }
            }
            EventKind::ApprovalRequested {
                turn_id,
                approval_id,
                request: ApprovalRequest::Permission { tool, .. },
            } => self.on_approval_requested(turn_id.as_ref(), approval_id, tool),
            EventKind::ApprovalResolved { approval_id } => {
                self.pending_approvals.retain(|(id, _)| id != approval_id);
            }
            _ => {}
        }
    }

    fn on_turn_completed(&mut self, turn: &Turn) {
        let prev = self.active.take();
        let mut finished = turn.clone();
        if finished.items.is_empty()
            && let Some(active) = prev
            && active.id == finished.id
        {
            finished.items = active.items;
        }
        self.completed_calls.clear();
        self.pending_approvals.clear();
        upsert_completed_turn(&mut self.completed, finished);
    }

    fn on_approval_requested(
        &mut self,
        turn_id: Option<&TurnId>,
        approval_id: &ApprovalId,
        tool: &str,
    ) {
        if turn_id.is_some_and(|id| id.0.starts_with("side-")) {
            return;
        }
        if let Some((_, existing)) = self
            .pending_approvals
            .iter_mut()
            .find(|(id, _)| id == approval_id)
        {
            existing.clear();
            existing.push_str(tool);
            return;
        }
        self.pending_approvals
            .push((approval_id.clone(), tool.to_owned()));
    }

    fn on_item_started(&mut self, item: &Item) {
        if matches!(item, Item::Known(KnownItem::ToolResult { .. })) {
            return;
        }
        if let Some(turn) = self.active.as_mut() {
            upsert_turn_item(&mut turn.items, item.clone());
        }
    }

    fn on_item_completed(&mut self, item: &Item) {
        if let Some(call_id) = extract_tool_result_call_id(item) {
            self.completed_calls.insert(call_id);
        }
        if let Some(turn) = self.active.as_mut() {
            upsert_turn_item(&mut turn.items, item.clone());
        }
    }

    fn finish(mut self) -> FoldedSnapshot {
        let in_flight_tools = compute_in_flight_tools(
            self.active.as_ref(),
            &self.completed_calls,
            &self.pending_approvals,
        );
        if let Some(turn) = self.active {
            self.completed.push(turn);
        }
        FoldedSnapshot {
            turns: self.completed,
            in_flight_tools,
            pending_approvals: self.pending_approvals,
        }
    }
}

fn upsert_completed_turn(completed: &mut Vec<Turn>, finished: Turn) {
    if let Some(slot) = completed.iter_mut().find(|cur| cur.id == finished.id) {
        *slot = finished;
        return;
    }
    completed.push(finished);
}

fn upsert_turn_item(items: &mut Vec<Item>, next: Item) {
    let next_id = item_id_str(&next);
    if let Some(id) = next_id
        && let Some(slot) = items.iter_mut().find(|cur| item_id_str(cur) == Some(id))
    {
        *slot = next;
        return;
    }
    items.push(next);
}

fn item_id_str(item: &Item) -> Option<&str> {
    match item {
        Item::Known(KnownItem::UserMessage { id, .. })
        | Item::Known(KnownItem::AssistantMessage { id, .. })
        | Item::Known(KnownItem::Thinking { id, .. })
        | Item::Known(KnownItem::ToolCall { id, .. })
        | Item::Known(KnownItem::ToolResult { id, .. })
        | Item::Known(KnownItem::Compaction { id, .. }) => Some(&id.0),
        Item::Custom { payload, .. } => payload.get("id").and_then(Value::as_str),
    }
}

fn append_item_delta(items: &mut [Item], target_id: &str, delta: &str) {
    for item in items {
        if let Item::Known(KnownItem::AssistantMessage { id, text }) = item
            && id.0 == target_id
        {
            text.push_str(delta);
            return;
        }
    }
}

fn compute_in_flight_tools(
    active: Option<&Turn>,
    finished: &HashSet<String>,
    pending_approvals: &[(ApprovalId, String)],
) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(turn) = active {
        for item in &turn.items {
            if let Some((call_id, name)) = extract_tool_call(item)
                && !finished.contains(call_id)
            {
                push_unique(&mut out, name);
            }
        }
    }
    for (_, tool) in pending_approvals {
        push_unique(&mut out, tool);
    }
    out
}

fn finished_call_ids(items: &[Item]) -> HashSet<String> {
    let mut done = HashSet::new();
    for item in items {
        if let Some(call_id) = extract_tool_result_call_id(item) {
            done.insert(call_id);
        }
    }
    done
}

fn extract_tool_call(item: &Item) -> Option<(&str, &str)> {
    match item {
        Item::Known(KnownItem::ToolCall { id, name, .. }) => Some((&id.0, name)),
        _ => None,
    }
}

fn extract_tool_result_call_id(item: &Item) -> Option<String> {
    match item {
        Item::Known(KnownItem::ToolResult { call_id, .. }) => Some(call_id.0.clone()),
        _ => SubagentItem::from_item(item).and_then(|sub| match sub.item {
            KnownItem::ToolResult { call_id, .. } => Some(call_id.0),
            _ => None,
        }),
    }
}

fn push_unique(list: &mut Vec<String>, value: &str) {
    if !list.iter().any(|existing| existing == value) {
        list.push(value.to_owned());
    }
}

pub(super) fn live_state_name(state: LiveState) -> &'static str {
    match state {
        LiveState::Running => "running",
        LiveState::Waiting => "waiting",
        LiveState::Idle => "idle",
        LiveState::Failed => "failed",
    }
}

pub(super) fn turn_status_name(status: TurnStatus) -> &'static str {
    match status {
        TurnStatus::InProgress => "in_progress",
        TurnStatus::Completed => "completed",
        TurnStatus::Interrupted => "interrupted",
        TurnStatus::Failed => "failed",
    }
}

pub(super) fn compact_preview(raw: &str) -> Option<String> {
    let single = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if single.is_empty() {
        return None;
    }
    let mut chars = single.chars();
    let head: String = chars.by_ref().take(SUMMARY_CHARS).collect();
    if chars.next().is_some() {
        Some(format!("{head}..."))
    } else {
        Some(head)
    }
}

pub(super) fn resolve_display_title(title: Option<&str>, fallback: Option<&str>) -> String {
    title
        .and_then(compact_preview)
        .or_else(|| fallback.and_then(compact_preview))
        .unwrap_or_else(|| "(无标题)".into())
}

pub(super) fn user_content_text(content: &[InputContent]) -> String {
    content
        .iter()
        .filter_map(|part| match part {
            InputContent::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub(super) fn first_user_in_turns(turns: &[Turn]) -> Option<String> {
    turns
        .iter()
        .flat_map(|t| &t.items)
        .find_map(|item| match item {
            Item::Known(KnownItem::UserMessage { content, .. }) => {
                compact_preview(&user_content_text(content))
            }
            _ => None,
        })
}

fn latest_qa_in_turns(turns: &[Turn]) -> (Option<String>, Option<String>) {
    let mut latest_user = None;
    let mut latest_assistant = None;
    for item in turns.iter().rev().flat_map(|t| t.items.iter().rev()) {
        if latest_user.is_none()
            && let Item::Known(KnownItem::UserMessage { content, .. }) = item
        {
            latest_user = compact_preview(&user_content_text(content));
        }
        if latest_assistant.is_none()
            && let Item::Known(KnownItem::AssistantMessage { text, .. }) = item
        {
            latest_assistant = compact_preview(text);
        }
        if latest_user.is_some() && latest_assistant.is_some() {
            break;
        }
    }
    (latest_user, latest_assistant)
}

fn latest_qa_in_store(store: &SessionStore) -> (Option<String>, Option<String>) {
    let mut latest_user = None;
    let mut latest_assistant = None;
    for entry in store.entries().iter().rev() {
        let EntryKind::Message { message, .. } = &entry.kind else {
            continue;
        };
        if latest_user.is_none() && message.role == Role::User {
            latest_user = message_text_preview(&message.content);
        } else if latest_assistant.is_none() && message.role == Role::Assistant {
            latest_assistant = message_text_preview(&message.content);
        }
        if latest_user.is_some() && latest_assistant.is_some() {
            break;
        }
    }
    (latest_user, latest_assistant)
}

fn message_text_preview(parts: &[Content]) -> Option<String> {
    let joined = parts
        .iter()
        .filter_map(|part| match part {
            Content::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    compact_preview(&joined)
}

async fn exec_list(server: &Server) -> Result<Value, String> {
    let home = server.home.clone();
    let live_snaps = snapshot_open_sessions(server);
    let bots = load_known_bots(server);
    let sessions = tokio::task::spawn_blocking(move || {
        build_session_list(&home, live_snaps, &bots, &CancellationToken::new())
    })
    .await
    .map_err(|e| e.to_string())??;
    serde_json::to_value(BotSessionListResult { sessions }).map_err(|e| e.to_string())
}

fn build_session_list(
    home: &Path,
    live_snaps: Vec<LiveSessionSnap>,
    bots: &[BotRecord],
    cancel: &CancellationToken,
) -> Result<Vec<BotSessionListItem>, String> {
    let (mut summaries, _) =
        tiechui_session::summaries_without_text(home, None, cancel).map_err(|e| e.to_string())?;
    summaries.sort_by_key(|s| Reverse(s.modified));
    let summary_by_id: HashMap<String, Summary> = summaries
        .iter()
        .map(|s| (s.header.id.clone(), s.clone()))
        .collect();
    let mut seen = HashSet::new();
    let mut items = Vec::new();
    for snap in live_snaps {
        seen.insert(snap.session_id.clone());
        let sum = summary_by_id.get(&snap.session_id);
        items.push(build_live_list_item(snap, sum, bots));
    }
    append_persisted_list_items(&summaries, &mut seen, bots, cancel, &mut items);
    append_unspoken_bot_chats(home, bots, &mut seen, cancel, &mut items);
    items.sort_by(|a, b| {
        Reverse(a.modified)
            .cmp(&Reverse(b.modified))
            .then_with(|| a.session_id.cmp(&b.session_id))
    });
    Ok(items)
}

fn build_live_list_item(
    snap: LiveSessionSnap,
    persisted: Option<&Summary>,
    bots: &[BotRecord],
) -> BotSessionListItem {
    let disk_meta = persisted
        .map(|s| s.meta.clone())
        .or_else(|| tiechui_session::meta(&snap.path).ok())
        .unwrap_or_default();
    let first_user = first_user_in_turns(&snap.folded.turns)
        .or_else(|| persisted.map(|s| s.first_message.clone()));
    let (latest_user, latest_assistant) = latest_qa_in_turns(&snap.folded.turns);
    let modified = persisted
        .map(|s| s.modified)
        .unwrap_or_else(tiechui_session::now_ms);
    BotSessionListItem {
        session_id: snap.session_id,
        title: resolve_display_title(disk_meta.title.as_deref(), first_user.as_deref()),
        cwd: snap.cwd.display().to_string(),
        bot_id: bot_id_for_cwd(bots, &snap.cwd),
        runtime: snap.runtime,
        state: live_state_name(snap.state).into(),
        modified,
        latest_user,
        latest_assistant,
        in_flight_tools: snap.folded.in_flight_tools,
    }
}

fn append_persisted_list_items(
    summaries: &[Summary],
    seen: &mut HashSet<String>,
    bots: &[BotRecord],
    cancel: &CancellationToken,
    out: &mut Vec<BotSessionListItem>,
) {
    let mut count = 0_usize;
    for sum in summaries {
        if sum.meta.archived_at.is_some() || !seen.insert(sum.header.id.clone()) {
            continue;
        }
        if count >= MAX_PERSISTED_LIST {
            break;
        }
        count += 1;
        out.push(build_persisted_list_item(sum, bots, cancel));
    }
}

fn append_unspoken_bot_chats(
    home: &Path,
    bots: &[BotRecord],
    seen: &mut HashSet<String>,
    cancel: &CancellationToken,
    out: &mut Vec<BotSessionListItem>,
) {
    for bot in bots {
        let Some(chat_id) = &bot.chat_session_id else {
            continue;
        };
        if !seen.insert(chat_id.0.clone()) {
            continue;
        }
        if let Ok(path) = find_session_file_sync(home, &chat_id.0, cancel)
            && let Ok(header) = tiechui_session::read_header(&path)
        {
            let meta = tiechui_session::meta(&path).ok().unwrap_or_default();
            let runtime = header.runtime.unwrap_or_else(|| DEFAULT_RUNTIME.into());
            out.push(BotSessionListItem {
                session_id: header.id,
                title: resolve_display_title(meta.title.as_deref(), None),
                cwd: header.cwd.display().to_string(),
                bot_id: Some(bot.id.clone()),
                runtime,
                state: "persisted".into(),
                modified: header.created_at,
                latest_user: None,
                latest_assistant: None,
                in_flight_tools: Vec::new(),
            });
        }
    }
}

fn build_persisted_list_item(
    sum: &Summary,
    bots: &[BotRecord],
    cancel: &CancellationToken,
) -> BotSessionListItem {
    let (latest_user, latest_assistant) = SessionStore::open_read_only(&sum.path, cancel)
        .ok()
        .map(|store| latest_qa_in_store(&store))
        .unwrap_or_else(|| (compact_preview(&sum.first_message), None));
    let runtime = sum
        .header
        .runtime
        .clone()
        .unwrap_or_else(|| DEFAULT_RUNTIME.into());
    BotSessionListItem {
        session_id: sum.header.id.clone(),
        title: resolve_display_title(sum.meta.title.as_deref(), Some(&sum.first_message)),
        cwd: sum.header.cwd.display().to_string(),
        bot_id: bot_id_for_cwd(bots, &sum.header.cwd),
        runtime,
        state: "persisted".into(),
        modified: sum.modified,
        latest_user,
        latest_assistant,
        in_flight_tools: Vec::new(),
    }
}

async fn exec_read(
    server: &Server,
    session_id: &str,
    limit: Option<usize>,
) -> Result<Value, String> {
    let cap = limit.unwrap_or(DEFAULT_READ_LIMIT).clamp(1, MAX_READ_LIMIT);
    let bots = load_known_bots(server);
    let thread_id = ThreadId(session_id.to_owned());
    if let Ok(live) = server.live(&thread_id) {
        let snap = snapshot_one_live(&thread_id, &live);
        let result = tokio::task::spawn_blocking(move || read_from_live(snap, cap, &bots))
            .await
            .map_err(|e| e.to_string())?;
        return serde_json::to_value(result).map_err(|e| e.to_string());
    }
    let home = server.home.clone();
    let target_id = session_id.to_owned();
    let result = tokio::task::spawn_blocking(move || {
        read_from_disk(&home, &target_id, cap, &bots, &CancellationToken::new())
    })
    .await
    .map_err(|e| e.to_string())??;
    serde_json::to_value(result).map_err(|e| e.to_string())
}

fn read_from_live(snap: LiveSessionSnap, limit: usize, bots: &[BotRecord]) -> BotSessionReadResult {
    let meta = tiechui_session::meta(&snap.path).ok().unwrap_or_default();
    let first_user = first_user_in_turns(&snap.folded.turns);
    let total_turns = snap.folded.turns.len();
    let turns = slice_recent_turns(&snap.folded.turns, limit);
    BotSessionReadResult {
        session_id: snap.session_id,
        title: resolve_display_title(meta.title.as_deref(), first_user.as_deref()),
        cwd: snap.cwd.display().to_string(),
        bot_id: bot_id_for_cwd(bots, &snap.cwd),
        runtime: snap.runtime,
        state: live_state_name(snap.state).into(),
        total_turns,
        turns,
        in_flight_tools: snap.folded.in_flight_tools,
    }
}

fn read_from_disk(
    home: &Path,
    session_id: &str,
    limit: usize,
    bots: &[BotRecord],
    cancel: &CancellationToken,
) -> Result<BotSessionReadResult, String> {
    let path = find_session_file_sync(home, session_id, cancel)?;
    let store = SessionStore::open_read_only(&path, cancel).map_err(|e| e.to_string())?;
    let meta = tiechui_session::meta(&path).ok().unwrap_or_default();
    let all_turns = tiechui_runtime::turns(&store);
    let first_user = first_user_in_turns(&all_turns);
    let total_turns = all_turns.len();
    let turns = slice_recent_turns(&all_turns, limit);
    let header = store.header();
    let runtime = header
        .runtime
        .clone()
        .unwrap_or_else(|| DEFAULT_RUNTIME.into());
    Ok(BotSessionReadResult {
        session_id: header.id.clone(),
        title: resolve_display_title(meta.title.as_deref(), first_user.as_deref()),
        cwd: header.cwd.display().to_string(),
        bot_id: bot_id_for_cwd(bots, &header.cwd),
        runtime,
        state: "persisted".into(),
        total_turns,
        turns,
        in_flight_tools: Vec::new(),
    })
}

fn slice_recent_turns(turns: &[Turn], limit: usize) -> Vec<BotSessionTurnView> {
    let start = turns.len().saturating_sub(limit);
    turns[start..].iter().map(summarize_turn).collect()
}

fn summarize_turn(turn: &Turn) -> BotSessionTurnView {
    let steps = turn.items.iter().filter_map(summarize_item).collect();
    BotSessionTurnView {
        turn_id: turn.id.0.clone(),
        status: turn_status_name(turn.status).into(),
        steps,
        error: turn.error.clone(),
    }
}

pub(super) fn summarize_item(item: &Item) -> Option<BotSessionStepView> {
    match item {
        Item::Known(known) => summarize_known_item(known),
        _ => SubagentItem::from_item(item).and_then(|sub| {
            let inner = summarize_known_item(&sub.item)?;
            Some(BotSessionStepView {
                kind: format!("subagent:{}", inner.kind),
                summary: inner.summary,
            })
        }),
    }
}

fn summarize_known_item(item: &KnownItem) -> Option<BotSessionStepView> {
    let (kind, raw) = match item {
        KnownItem::UserMessage { content, .. } => ("user", user_content_text(content)),
        KnownItem::AssistantMessage { text, .. } => ("assistant", text.clone()),
        KnownItem::ToolCall {
            name, arguments, ..
        } => ("tool_call", format!("{name} {}", compact_json(arguments))),
        KnownItem::ToolResult {
            output, is_error, ..
        } => ("tool_result", summarize_tool_output(output, *is_error)),
        KnownItem::Compaction { summary, .. } => ("compaction", summary.clone()),
        KnownItem::Thinking { .. } => return None,
    };
    Some(BotSessionStepView {
        kind: kind.into(),
        summary: compact_preview(&raw).unwrap_or_default(),
    })
}

fn compact_json(value: &Value) -> String {
    let raw = value.to_string();
    compact_preview(&raw).unwrap_or_default()
}

fn summarize_tool_output(output: &Value, is_error: bool) -> String {
    let prefix = if is_error { "[error] " } else { "" };
    let text = output
        .get("content")
        .and_then(Value::as_array)
        .map(|parts| {
            parts
                .iter()
                .filter_map(|p| p.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join(" ")
        })
        .or_else(|| output.as_str().map(str::to_owned))
        .unwrap_or_default();
    format!("{prefix}{text}")
}

pub(super) fn find_session_file_sync(
    home: &Path,
    session_id: &str,
    cancel: &CancellationToken,
) -> Result<PathBuf, String> {
    let (summaries, _) =
        tiechui_session::summaries_without_text(home, None, cancel).map_err(|e| e.to_string())?;
    if let Some(found) = summaries.into_iter().find(|s| s.header.id == session_id) {
        return Ok(found.path);
    }
    scan_unspoken_session_files(&home.join("sessions"), session_id)
        .ok_or_else(|| format!("session {session_id} was not found"))
}

fn scan_unspoken_session_files(sessions_root: &Path, session_id: &str) -> Option<PathBuf> {
    let dirs = fs::read_dir(sessions_root).ok()?;
    for dir_entry in dirs.flatten() {
        if let Some(found) = scan_session_subdir(&dir_entry.path(), session_id) {
            return Some(found);
        }
    }
    None
}

fn scan_session_subdir(dir: &Path, session_id: &str) -> Option<PathBuf> {
    let files = fs::read_dir(dir).ok()?;
    for entry in files.flatten() {
        let path = entry.path();
        if path.extension().is_some_and(|ext| ext == "jsonl")
            && tiechui_session::read_header(&path)
                .ok()
                .is_some_and(|h| h.id == session_id)
        {
            return Some(path);
        }
    }
    None
}

pub(super) fn host_default_permission_mode(home: &Path) -> &'static str {
    match crate::setup::user_config(&home.join("config.toml"))
        .ok()
        .and_then(|cfg| cfg.permissions.mode)
    {
        Some(tiechui_config::PermissionMode::Auto) => "auto",
        Some(tiechui_config::PermissionMode::Yolo) => "yolo",
        Some(tiechui_config::PermissionMode::Rules) | None => "rules",
    }
}

pub(super) fn closed_target_permission_mode_at_path(
    home: &Path,
    path: &Path,
    cancel: &CancellationToken,
) -> Result<&'static str, String> {
    let store = SessionStore::open_read_only(path, cancel).map_err(|e| e.to_string())?;
    if let Some(mode) = tiechui_session::stored_permission_mode(&store) {
        return Ok(mode);
    }
    let is_external = tiechui_session::stored_runtime(&store)
        .is_some_and(|rt| !rt.is_empty() && rt != DEFAULT_RUNTIME);
    Ok(if is_external {
        "rules"
    } else {
        host_default_permission_mode(home)
    })
}

pub(super) fn check_send_permission_mode(
    target_id: &str,
    caller_mode: Option<&str>,
    target_mode: &str,
) -> Result<(), String> {
    let caller_rank = PermissionRank::parse(caller_mode);
    let target_rank = PermissionRank::parse(Some(target_mode));
    if target_rank > caller_rank {
        return Err(format!(
            "refusing to send to session {target_id} with higher permission mode ({}) from current session ({})",
            target_rank.as_str(),
            caller_rank.as_str(),
        ));
    }
    Ok(())
}

pub(super) async fn ensure_bot_send_permitted(
    server: &Server,
    caller_mode: Option<&str>,
    target_thread: &ThreadId,
) -> Result<(), String> {
    let target_mode = match server.live_permission_mode(target_thread) {
        Some(mode) => mode,
        None => {
            let home = server.home.clone();
            let id = target_thread.0.clone();
            tokio::task::spawn_blocking(move || {
                let cancel = CancellationToken::new();
                let path = find_session_file_sync(&home, &id, &cancel)?;
                closed_target_permission_mode_at_path(&home, &path, &cancel)
            })
            .await
            .map_err(|e| e.to_string())??
            .to_owned()
        }
    };
    check_send_permission_mode(&target_thread.0, caller_mode, &target_mode)
}

async fn exec_send(
    server: &Arc<Server>,
    bot_name: &str,
    caller_mode: Option<&str>,
    target_id: &str,
    raw_message: &str,
) -> Result<Value, String> {
    let trimmed = raw_message.trim();
    if trimmed.is_empty() {
        return Err("message must not be empty".into());
    }
    let target_thread = ThreadId(target_id.to_owned());
    ensure_bot_send_permitted(server, caller_mode, &target_thread).await?;
    let prefixed = format!("[来自 Bot {bot_name}]\n{trimmed}");
    let (live, _) = ensure_target_open(server, &target_thread).await?;
    let report = super::delivery::send_text(server, &live, prefixed.into(), false).await?;
    serde_json::to_value(BotSessionSendResult {
        session_id: target_id.to_owned(),
        delivery: report.delivered.as_str().into(),
        submission_id: report.submission_id.0,
    })
    .map_err(|e| e.to_string())
}

pub(super) async fn ensure_target_open_at_path(
    server: &Arc<Server>,
    target_thread: &ThreadId,
    path: PathBuf,
) -> Result<(Arc<Live>, bool), String> {
    if let Ok(live) = server.live(target_thread) {
        return Ok((live, false));
    }
    let live = server
        .open_existing_headless(path)
        .await
        .map_err(|e| e.message)?;
    server.notify("sessions/changed", Value::Null);
    Ok((live, true))
}

pub(super) async fn ensure_target_open(
    server: &Arc<Server>,
    target_thread: &ThreadId,
) -> Result<(Arc<Live>, bool), String> {
    if let Ok(live) = server.live(target_thread) {
        return Ok((live, false));
    }
    let home = server.home.clone();
    let id = target_thread.0.clone();
    let path = tokio::task::spawn_blocking(move || {
        find_session_file_sync(&home, &id, &CancellationToken::new())
    })
    .await
    .map_err(|e| e.to_string())??;
    ensure_target_open_at_path(server, target_thread, path).await
}

async fn exec_stop(server: &Server, target_id: &str) -> Result<Value, String> {
    let target_thread = ThreadId(target_id.to_owned());
    let live = server
        .live(&target_thread)
        .map_err(|_| format!("session {target_id} is not open or running"))?;
    let turn_id = active_turn_id(&live)
        .ok_or_else(|| format!("session {target_id} has no active turn to interrupt"))?;
    let submitted = server
        .submit(
            &target_thread,
            Op::Interrupt {
                turn_id: turn_id.clone(),
            },
        )
        .await
        .map_err(|e| e.message)?;
    serde_json::to_value(BotSessionStopResult {
        session_id: target_id.to_owned(),
        turn_id: turn_id.0,
        submission_id: submitted.submission_id.0,
    })
    .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tiechui_protocol::{ApprovalId, ItemId, SessionEpoch, Thread};

    fn ev(kind: EventKind) -> Event {
        Event {
            submission_id: None,
            thread_id: ThreadId("sess-1".into()),
            epoch: SessionEpoch(1),
            event: kind,
        }
    }

    fn make_turn(id: &str, status: TurnStatus, items: Vec<Item>) -> Turn {
        Turn {
            id: TurnId(id.into()),
            status,
            items,
            started_at: 1,
            ended_at: (status != TurnStatus::InProgress).then_some(2),
            error: None,
            model: None,
        }
    }

    fn perm_request(tool: &str, call_id: &str) -> ApprovalRequest {
        ApprovalRequest::Permission {
            actor: None,
            call_id: call_id.into(),
            tool: tool.into(),
            arguments: json!({}),
            surface: tool.into(),
            values: vec![],
            matched_pattern: None,
            origin: "direct".into(),
            session_patterns: vec![],
            preview: None,
            reason: None,
        }
    }

    #[test]
    fn fold_and_active_turn_finalize_completed_turns_and_resolved_or_side_approvals() {
        let user_1 = Item::Known(KnownItem::UserMessage {
            message_id: None,
            id: ItemId("u1".into()),
            content: vec![InputContent::Text {
                text: "turn 1".into(),
            }],
            client_id: None,
        });
        let assistant_1_start = Item::Known(KnownItem::AssistantMessage {
            id: ItemId("a1".into()),
            text: String::new(),
        });
        let user_2 = Item::Known(KnownItem::UserMessage {
            message_id: None,
            id: ItemId("u2".into()),
            content: vec![InputContent::Text {
                text: "turn 2".into(),
            }],
            client_id: None,
        });
        let assistant_2 = Item::Known(KnownItem::AssistantMessage {
            id: ItemId("a2".into()),
            text: "done 2".into(),
        });

        let mut events = vec![
            ev(EventKind::ThreadStarted {
                thread: Thread {
                    id: ThreadId("sess-1".into()),
                    epoch: SessionEpoch(1),
                    turns: vec![],
                },
                replay: false,
            }),
            ev(EventKind::TurnStarted {
                turn: make_turn("t1", TurnStatus::InProgress, vec![user_1.clone()]),
            }),
            ev(EventKind::ApprovalRequested {
                turn_id: Some(TurnId("t1".into())),
                approval_id: ApprovalId("ap-1".into()),
                request: perm_request("write", "call-1"),
            }),
            ev(EventKind::ApprovalRequested {
                turn_id: Some(TurnId("t1".into())),
                approval_id: ApprovalId("ap-2".into()),
                request: perm_request("write", "call-2"),
            }),
            ev(EventKind::ApprovalResolved {
                approval_id: ApprovalId("ap-1".into()),
            }),
        ];

        assert_eq!(active_turn_id_in_events(&events), Some(TurnId("t1".into())));
        let mid_fold = fold_snapshot_events(&events);
        assert_eq!(mid_fold.in_flight_tools, vec!["write".to_owned()]);

        events.extend([
            ev(EventKind::ApprovalResolved {
                approval_id: ApprovalId("ap-2".into()),
            }),
            ev(EventKind::ItemStarted {
                turn_id: TurnId("t1".into()),
                item: assistant_1_start,
            }),
            ev(EventKind::ItemDelta {
                turn_id: TurnId("t1".into()),
                item_id: ItemId("a1".into()),
                delta: "done 1".into(),
            }),
            ev(EventKind::TurnCompleted {
                turn: make_turn("t1", TurnStatus::Completed, vec![]),
            }),
            ev(EventKind::ApprovalRequested {
                turn_id: Some(TurnId("side-1".into())),
                approval_id: ApprovalId("ap-side".into()),
                request: perm_request("bash", "command-side-1-call_1"),
            }),
        ]);

        assert_eq!(active_turn_id_in_events(&events), None);
        let after_t1 = fold_snapshot_events(&events);
        assert_eq!(after_t1.turns.len(), 1);
        assert_eq!(after_t1.turns[0].id, TurnId("t1".into()));
        assert_eq!(after_t1.turns[0].status, TurnStatus::Completed);
        assert_eq!(after_t1.turns[0].items.len(), 2);
        assert!(after_t1.in_flight_tools.is_empty());

        events.extend([
            ev(EventKind::TurnStarted {
                turn: make_turn("t2", TurnStatus::InProgress, vec![user_2.clone()]),
            }),
            ev(EventKind::TurnCompleted {
                turn: make_turn("t2", TurnStatus::Completed, vec![user_2, assistant_2]),
            }),
        ]);

        assert_eq!(active_turn_id_in_events(&events), None);
        let after_t2 = fold_snapshot_events(&events);
        assert_eq!(after_t2.turns.len(), 2);
        assert_eq!(after_t2.turns[0].id, TurnId("t1".into()));
        assert_eq!(after_t2.turns[0].status, TurnStatus::Completed);
        assert_eq!(after_t2.turns[1].id, TurnId("t2".into()));
        assert_eq!(after_t2.turns[1].status, TurnStatus::Completed);
        assert!(after_t2.in_flight_tools.is_empty());

        events.extend([
            ev(EventKind::TurnStarted {
                turn: make_turn("t3", TurnStatus::InProgress, vec![]),
            }),
            ev(EventKind::ApprovalRequested {
                turn_id: Some(TurnId("t3".into())),
                approval_id: ApprovalId("ap-3".into()),
                request: perm_request("bash", "call-3"),
            }),
            ev(EventKind::TurnCompleted {
                turn: make_turn("t3", TurnStatus::Interrupted, vec![]),
            }),
        ]);

        assert_eq!(active_turn_id_in_events(&events), None);
        let after_t3 = fold_snapshot_events(&events);
        assert_eq!(after_t3.turns.len(), 3);
        assert_eq!(after_t3.turns[2].status, TurnStatus::Interrupted);
        assert!(after_t3.in_flight_tools.is_empty());
    }
}

#[cfg(test)]
pub(super) mod bot_permission_tests {
    #[cfg(all(unix, feature = "workspace"))]
    use std::os::unix::fs::PermissionsExt;

    #[cfg(all(unix, feature = "workspace"))]
    use serde_json::json;
    #[cfg(all(unix, feature = "workspace"))]
    use tiechui_protocol::{InputDelivery, PERMISSION_MODE_EVENT};

    #[cfg(all(unix, feature = "workspace"))]
    use super::*;

    #[cfg(all(unix, feature = "workspace"))]
    const FAKE_AGY_MJS: &str =
        include_str!("../../../tiechui-runtime/tests/fixtures/fake-acp-server.mjs");

    #[cfg(all(unix, feature = "workspace"))]
    pub(in crate::app_server) fn write_test_home(home: &Path, host_mode: Option<&str>) {
        tiechui_config::private::create_dir_all(home).unwrap();
        let providers = "[alpha]\nwire = \"openai-completions\"\nbase_url = \"http://127.0.0.1:9\"\napi_key = \"sk-test\"\nmodels = [{ id = \"m1\", context_window = 128000, max_output = 4096 }]\n";
        fs::write(home.join("providers.toml"), providers).unwrap();
        let mut config = String::from("model = \"alpha/m1\"\n");
        if let Some(mode) = host_mode {
            config.push_str(&format!("[permissions]\nmode = \"{mode}\"\n"));
        }
        fs::write(home.join("config.toml"), config).unwrap();
    }

    #[cfg(all(unix, feature = "workspace"))]
    pub(in crate::app_server) fn install_fake_agy(dir: &Path, bin: &Path) -> PathBuf {
        let mjs = dir.join("fake-agy.mjs");
        let scenario = dir.join("agy-scenario.json");
        let log = dir.join("agy.log");
        fs::write(&mjs, FAKE_AGY_MJS).unwrap();
        fs::write(
            &scenario,
            r#"{"cliVersion":"1.5.14","turns":[{"echoPrompt":true}]}"#,
        )
        .unwrap();
        let node = tiechui_runtime::resolve_in_path("node", std::env::var_os("PATH").as_deref())
            .expect("node on PATH");
        let wrapper = bin.join("agy");
        fs::write(
            &wrapper,
            format!(
                "#!/bin/sh\nFAKE_AGY_SCENARIO=\"{}\" FAKE_AGY_LOG=\"{}\" exec \"{}\" \"{}\" \"$@\"\n",
                scenario.display(),
                log.display(),
                node.display(),
                mjs.display(),
            ),
        )
        .unwrap();
        fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
        log
    }

    #[cfg(all(unix, feature = "workspace"))]
    pub(in crate::app_server) fn make_bot_record(
        home: &Path,
        id: &str,
        runtime: &str,
    ) -> BotRecord {
        let path = home.join("bots").join(id);
        fs::create_dir_all(&path).unwrap();
        BotRecord {
            id: id.into(),
            name: id.into(),
            slug: id.into(),
            avatar: None,
            runtime: runtime.into(),
            model: (runtime == DEFAULT_RUNTIME).then(|| "alpha/m1".into()),
            thinking: None,
            runtime_options: None,
            permission_mode: Some("yolo".into()),
            paused: false,
            first_run: false,
            chat_session_id: None,
            path,
            sidebar_order: 0,
            created_at: 0,
            updated_at: 0,
        }
    }

    #[cfg(all(unix, feature = "workspace"))]
    pub(in crate::app_server) async fn open_live_with_mode(
        server: &Arc<Server>,
        runtime: Option<&str>,
        cwd: PathBuf,
        mode: &str,
    ) -> (ThreadId, Arc<Live>) {
        let model = runtime.is_none().then(|| "alpha/m1".to_owned());
        let (tid, live) = server
            .start_new(
                runtime,
                cwd,
                super::super::SessionConfigParams {
                    model,
                    mode: Some(mode.into()),
                    ..Default::default()
                },
                false,
                None,
                super::super::AttachHolder::Headless,
            )
            .await
            .unwrap();
        super::super::wait_projection(&live, |p| {
            p.extension_data(PERMISSION_MODE_EVENT)
                .and_then(Value::as_str)
                == Some(mode)
        })
        .await
        .unwrap();
        (tid, live)
    }

    #[cfg(all(unix, feature = "workspace"))]
    pub(in crate::app_server) fn assert_refused_naming_both(
        err: &str,
        caller_mode: &str,
        target_mode: &str,
    ) {
        assert!(
            err.contains(caller_mode) && err.contains(target_mode),
            "expected refusal error naming both {caller_mode} and {target_mode}, got: {err}"
        );
    }

    #[cfg(all(unix, feature = "workspace"))]
    fn send_action(session_id: &ThreadId, message: &str) -> BotSessionAction {
        BotSessionAction::Send {
            session_id: session_id.0.clone(),
            message: message.into(),
        }
    }

    #[cfg(all(unix, feature = "workspace"))]
    async fn assert_closed_send_refused(
        server: &Arc<Server>,
        caller: &ThreadId,
        bot: &BotRecord,
        target: &ThreadId,
        caller_mode: &str,
        target_mode: &str,
    ) {
        let err = dispatch_action(server, &caller.0, bot, send_action(target, "no"))
            .await
            .expect_err("lower-mode bot must not send to higher-mode closed session");
        assert_refused_naming_both(&err, caller_mode, target_mode);
        assert!(
            server.live(target).is_err(),
            "refused closed target must remain closed"
        );
    }

    #[cfg(all(unix, feature = "workspace"))]
    #[tokio::test]
    async fn bot_permission_send_ordinary_session_enforces_mode_ceiling() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let proj = dir.path().join("proj");
        let bin = dir.path().join("bin");
        fs::create_dir_all(&proj).unwrap();
        fs::create_dir_all(&bin).unwrap();
        write_test_home(&home, Some("yolo"));
        let _agy_log = install_fake_agy(dir.path(), &bin);
        let search =
            std::env::join_paths([bin.as_path(), Path::new("/usr/bin"), Path::new("/bin")])
                .unwrap();
        let server = Server::with_runtimes(
            home.clone(),
            Arc::new(tiechui_runtime::Registry::builtin(
                tiechui_runtime::Launch { path: Some(search) },
            )),
        );
        let bot = make_bot_record(&home, "bot-perm", DEFAULT_RUNTIME);
        let (bot_rules, _) = open_live_with_mode(&server, None, bot.path.clone(), "rules").await;
        let (bot_yolo, _) = open_live_with_mode(&server, None, bot.path.clone(), "yolo").await;

        let (open_yolo, open_yolo_live) =
            open_live_with_mode(&server, None, proj.clone(), "yolo").await;
        let (closed_stored_yolo, _) =
            open_live_with_mode(&server, None, proj.clone(), "yolo").await;
        server.force_close(&closed_stored_yolo).await;

        let cancel = CancellationToken::new();
        let default_native_store =
            SessionStore::create_for_runtime(&home, &proj, None, false, None, &cancel).unwrap();
        let closed_default_native = ThreadId(default_native_store.header().id.clone());
        drop(default_native_store);

        let default_ext_store =
            SessionStore::create_for_runtime(&home, &proj, Some("agy"), false, None, &cancel)
                .unwrap();
        let closed_default_ext = ThreadId(default_ext_store.header().id.clone());
        drop(default_ext_store);

        let (open_rules, _) =
            open_live_with_mode(&server, Some("agy"), proj.clone(), "rules").await;
        let (closed_auto, _) =
            open_live_with_mode(&server, Some("agy"), proj.clone(), "auto").await;
        server.force_close(&closed_auto).await;

        let err = dispatch_action(&server, &bot_rules.0, &bot, send_action(&open_yolo, "no"))
            .await
            .expect_err("rules bot must not send to open yolo session");
        assert_refused_naming_both(&err, "rules", "yolo");
        assert!(
            fold_snapshot_events(&lock(&open_yolo_live.projection).snapshot())
                .turns
                .is_empty(),
            "nothing should be submitted to refused open target"
        );

        for closed_higher in [&closed_stored_yolo, &closed_default_native] {
            assert_closed_send_refused(&server, &bot_rules, &bot, closed_higher, "rules", "yolo")
                .await;
        }

        let delivered_ext = dispatch_action(
            &server,
            &bot_rules.0,
            &bot,
            send_action(&closed_default_ext, "ext-ok"),
        )
        .await
        .expect("closed external session without stored mode defaults to rules");
        assert_eq!(delivered_ext["delivery"], json!("sent"));
        assert!(server.live(&closed_default_ext).is_ok());

        let delivered_eq = dispatch_action(
            &server,
            &bot_rules.0,
            &bot,
            send_action(&open_rules, "eq-ok"),
        )
        .await
        .expect("equal mode send must succeed");
        assert_eq!(delivered_eq["delivery"], json!("sent"));

        let delivered_lo = dispatch_action(
            &server,
            &bot_yolo.0,
            &bot,
            send_action(&closed_auto, "lo-ok"),
        )
        .await
        .expect("higher caller sending to lower closed target must succeed");
        assert_eq!(delivered_lo["delivery"], json!("sent"));
        assert!(server.live(&closed_auto).is_ok());

        server.shutdown_all().await;
    }

    #[cfg(all(unix, feature = "workspace", feature = "fake-runtime"))]
    fn install_fake_bin_script(
        dir: &Path,
        bin: &Path,
        name: &str,
        fake_bin: &str,
        script_env: &str,
        log_env: &str,
        steps: &[Value],
    ) -> PathBuf {
        let script = dir.join(format!("{name}.ndjson"));
        let log = dir.join(format!("{name}.log"));
        let body: Vec<String> = steps.iter().map(Value::to_string).collect();
        fs::write(&script, body.join("\n")).unwrap();
        let exe = std::env::current_exe()
            .unwrap()
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join(format!("{fake_bin}{}", std::env::consts::EXE_SUFFIX));
        assert!(
            exe.is_file(),
            "missing {fake_bin} binary at {}",
            exe.display()
        );
        let wrapper = bin.join(name);
        fs::write(
            &wrapper,
            format!(
                "#!/bin/sh\n{script_env}=\"{}\" {log_env}=\"{}\" exec \"{}\" \"$@\"\n",
                script.display(),
                log.display(),
                exe.display(),
            ),
        )
        .unwrap();
        fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
        log
    }

    #[cfg(all(unix, feature = "workspace", feature = "fake-runtime"))]
    pub(in crate::app_server) fn install_fake_codex_script(
        dir: &Path,
        bin: &Path,
        steps: &[Value],
    ) -> PathBuf {
        install_fake_bin_script(
            dir,
            bin,
            "codex",
            "fake-codex",
            "FAKE_CODEX_SCRIPT",
            "FAKE_CODEX_LOG",
            steps,
        )
    }

    #[cfg(all(unix, feature = "workspace", feature = "fake-runtime"))]
    pub(in crate::app_server) fn install_fake_claude_script(
        dir: &Path,
        bin: &Path,
        steps: &[Value],
    ) -> PathBuf {
        install_fake_bin_script(
            dir,
            bin,
            "claude",
            "fake-claude",
            "FAKE_CLAUDE_SCRIPT",
            "FAKE_CLAUDE_LOG",
            steps,
        )
    }

    #[cfg(all(unix, feature = "workspace", feature = "fake-runtime"))]
    pub(in crate::app_server) fn codex_handshake_steps(thread: &str) -> Vec<Value> {
        vec![
            json!({"expect": {"method": "initialize"}}),
            json!({"emit": {"id": "$id", "result": {
                "userAgent": "fake/0.171.0 (test)",
                "codexHome": "/x",
                "platformFamily": "unix",
                "platformOs": "test"
            }}}),
            json!({"expect": {"method": "initialized"}}),
            json!({"expect": {"method": "thread/start"}}),
            json!({"emit": {"id": "$id", "result": {
                "thread": {"id": thread, "turns": []},
                "model": "gpt-fake",
                "modelProvider": "openai",
                "approvalPolicy": "untrusted",
                "sandbox": {"type": "readOnly"},
                "cwd": "/x"
            }}}),
            json!({"expect": {"method": "model/list"}}),
            json!({"emit": {"id": "$id", "result": {"data": [{
                "id": "gpt-fake",
                "model": "gpt-fake",
                "displayName": "GPT-FAKE",
                "description": "",
                "hidden": false,
                "supportedReasoningEfforts": [{"reasoningEffort": "medium", "description": "medium"}],
                "defaultReasoningEffort": "medium",
                "isDefault": true
            }], "nextCursor": null}}}),
            json!({"expect": {"method": "skills/list"}}),
            json!({"emit": {"id": "$id", "result": {"data": []}}}),
            json!({"expect": {"method": "thread/goal/get"}}),
            json!({"emit": {"id": "$id", "result": {"goal": null}}}),
        ]
    }

    #[cfg(all(unix, feature = "workspace", feature = "fake-runtime"))]
    pub(in crate::app_server) fn codex_turn_start(
        thread: &str,
        text: &str,
        turn: &str,
    ) -> Vec<Value> {
        vec![
            json!({"expect": {"method": "turn/start", "params": {
                "threadId": thread, "input": [{"type": "text", "text": text}]
            }}}),
            json!({"emit": {"id": "$id", "result": {"turn": {"id": turn, "items": [], "status": "inProgress"}}}}),
            json!({"emit": {"method": "turn/started", "params": {
                "threadId": thread, "turn": {"id": turn, "items": [], "status": "inProgress"}
            }}}),
        ]
    }

    #[cfg(all(unix, feature = "workspace", feature = "fake-runtime"))]
    pub(in crate::app_server) fn codex_turn_done(thread: &str, turn: &str) -> Value {
        json!({"emit": {"method": "turn/completed", "params": {
            "threadId": thread, "turn": {"id": turn, "items": [], "status": "completed"}
        }}})
    }

    #[cfg(all(unix, feature = "workspace", feature = "fake-runtime"))]
    #[tokio::test]
    async fn session_delivery_bot_send_refused_codex_steer_reports_queued() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let proj = dir.path().join("proj");
        let bin = dir.path().join("bin");
        fs::create_dir_all(&proj).unwrap();
        fs::create_dir_all(&bin).unwrap();
        write_test_home(&home, Some("rules"));

        let mut steps = codex_handshake_steps("thr-refuse");
        steps.extend(codex_turn_start("thr-refuse", "first", "turn-1"));
        steps.extend([
            json!({"expect": {"method": "turn/steer", "params": {
                "threadId": "thr-refuse",
                "expectedTurnId": "turn-1",
                "input": [{"type": "text", "text": "[来自 Bot bot-deliv]\nalso this"}]
            }}}),
            json!({"emit": {"id": "$id", "error": {"code": -32600, "message": "turn is not steerable"}}}),
            codex_turn_done("thr-refuse", "turn-1"),
        ]);
        steps.extend(codex_turn_start(
            "thr-refuse",
            "[来自 Bot bot-deliv]\nalso this",
            "turn-2",
        ));
        steps.push(codex_turn_done("thr-refuse", "turn-2"));
        let _codex_log = install_fake_codex_script(dir.path(), &bin, &steps);
        let search =
            std::env::join_paths([bin.as_path(), Path::new("/usr/bin"), Path::new("/bin")])
                .unwrap();
        let server = Server::with_runtimes(
            home.clone(),
            Arc::new(tiechui_runtime::Registry::builtin(
                tiechui_runtime::Launch { path: Some(search) },
            )),
        );
        let bot = make_bot_record(&home, "bot-deliv", DEFAULT_RUNTIME);
        let (caller, _) = open_live_with_mode(&server, None, bot.path.clone(), "rules").await;
        let (target, target_live) =
            open_live_with_mode(&server, Some("codex"), proj.clone(), "rules").await;

        server
            .submit(
                &target,
                Op::UserInput {
                    content: vec![InputContent::Text {
                        text: "first".into(),
                    }],
                    delivery: InputDelivery::FollowUp,
                    client_id: None,
                },
            )
            .await
            .unwrap();
        super::super::wait_projection(&target_live, |p| p.state() == LiveState::Running)
            .await
            .unwrap();

        let res = dispatch_action(&server, &caller.0, &bot, send_action(&target, "also this"))
            .await
            .unwrap();
        assert_eq!(res["delivery"], json!("queued"));

        super::super::wait_projection(&target_live, |p| {
            fold_snapshot_events(&p.snapshot()).turns.len() == 2 && p.state() == LiveState::Idle
        })
        .await
        .unwrap();
        server.shutdown_all().await;
    }
}
