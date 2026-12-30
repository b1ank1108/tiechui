use std::collections::HashMap;
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};

use serde_json::Value;
use tiechui_protocol::app::{BotRecord, LiveState};
use tiechui_protocol::{
    DEFAULT_RUNTIME, Event, EventKind, InputContent, Item, KnownItem, SubagentItem, ThreadId, Turn,
    TurnStatus,
};
use tiechui_runtime::PermissionRank;
use tiechui_session::SessionStore;
use tokio::net::TcpStream;
use tokio_util::sync::CancellationToken;

use super::{Live, Server, lock};
use crate::bot::{
    BOT_CREDENTIAL_VERSION, BotCredentialHandle, BotLoopbackRequest, BotSessionAction,
    BotSessionBinding, BotSessionCredential, BotSessionHost,
};
use crate::loopback::{
    self, LOOPBACK_IO_TIMEOUT, LeaseGuard, LeaseOwner, LoopbackServer, constant_time_eq,
    generate_secret_token, read_request_line, remove_file_quietly, write_credential_atomic,
    write_loopback_response,
};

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

    pub(super) fn register_session_context(
        &self,
        thread_id: &ThreadId,
        cwd: &Path,
    ) -> Option<String> {
        let bot = resolve_bot(&self.home, cwd)?;
        self.register_session_context_for_bot(thread_id, &bot.id);
        Some(bot.id)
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
        let result = tiechui_workspace::with_bot_memory_lock(&bot.path, || {
            let baseline_facts = tiechui_workspace::snapshot_bot_memory_facts(&bot.path);
            lock(&self.memory_turns).insert(
                thread_id.clone(),
                MemoryTurnGuard {
                    bot_id: bot.id.clone(),
                    bot_dir: bot.path.clone(),
                    baseline_facts,
                    forgotten_facts: Vec::new(),
                },
            );
            Ok(())
        });
        if let Err(err) = result {
            eprintln!(
                "chui: failed to snapshot MEMORY.md baseline for bot {}: {}",
                bot.id, err.message
            );
        }
    }

    #[cfg(feature = "workspace")]
    pub(super) fn finish_memory_turn(&self, thread_id: &ThreadId) {
        let Some((bot_id, bot_dir)) = lock(&self.memory_turns)
            .get(thread_id)
            .map(|guard| (guard.bot_id.clone(), guard.bot_dir.clone()))
        else {
            return;
        };
        let result = tiechui_workspace::with_bot_memory_lock(&bot_dir, || {
            let Some(guard) = lock(&self.memory_turns).remove(thread_id) else {
                return Ok(());
            };
            tiechui_workspace::restore_missing_memory_facts_locked(
                &guard.bot_dir,
                &guard.baseline_facts,
                &guard.forgotten_facts,
            )
            .map(|_| ())
        });
        if let Err(err) = result {
            lock(&self.memory_turns).remove(thread_id);
            eprintln!(
                "chui: failed to restore MEMORY.md facts for bot {}: {}",
                bot_id, err.message
            );
        }
    }

    #[cfg(feature = "workspace")]
    pub(super) fn refresh_memory_baseline_from_text(&self, bot_id: &str, memory_text: &str) {
        let snapshot = tiechui_workspace::extract_memory_fact_lines(memory_text);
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
    !matches!(action, BotSessionAction::TakeContextUpdate)
}

async fn dispatch_action(
    server: &Arc<Server>,
    caller_id: &str,
    caller_bot: &BotRecord,
    action: BotSessionAction,
) -> Result<Value, String> {
    match action {
        BotSessionAction::MemoryForget { fact } => {
            exec_memory_forget(server, caller_id, caller_bot, &fact).await
        }
        BotSessionAction::TakeContextUpdate => {
            exec_take_context_update(server, caller_id, caller_bot).await
        }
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
        let hub = Arc::clone(&server.bot_sessions);
        let res = tokio::task::spawn_blocking(move || {
            tiechui_workspace::with_bot_memory_lock(&bot_dir, || {
                let baseline_facts = hub.restorable_facts(&bot_id);
                let res = tiechui_workspace::forget_bot_memory_fact_locked(
                    &bot_dir,
                    &baseline_facts,
                    &fact_owned,
                )?;
                hub.record_forgotten_facts(&bot_id, &res.removed);
                Ok(res)
            })
        })
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.message)?;
        if !res.removed.is_empty() {
            server
                .bot_sessions
                .mark_context_dirty(&caller_bot.id, BotContextChange::Memory);
            let caller_thread = ThreadId(caller_id.to_owned());
            let _ = server
                .bot_sessions
                .take_pending_context_changes(&caller_thread, &caller_bot.id);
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

#[cfg(feature = "workspace")]
pub(super) struct LiveSessionSnap {
    pub(super) session_id: String,
    pub(super) path: PathBuf,
    pub(super) cwd: PathBuf,
    pub(super) state: LiveState,
    pub(super) turns: Vec<Turn>,
}

#[cfg(feature = "workspace")]
pub(super) fn snapshot_open_sessions(server: &Server) -> Vec<LiveSessionSnap> {
    lock(&server.sessions)
        .iter()
        .map(|(thread_id, live)| snapshot_one_live(thread_id, live))
        .collect()
}

#[cfg(feature = "workspace")]
fn snapshot_one_live(thread_id: &ThreadId, live: &Live) -> LiveSessionSnap {
    let (state, events) = {
        let proj = lock(&live.projection);
        (proj.state(), proj.snapshot())
    };
    LiveSessionSnap {
        session_id: thread_id.0.clone(),
        path: live.path.clone(),
        cwd: live.cwd.clone(),
        state,
        turns: fold_snapshot_events(&events),
    }
}

pub(super) fn fold_snapshot_events(events: &[Event]) -> Vec<Turn> {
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
}

impl SnapshotFoldState {
    fn apply(&mut self, kind: &EventKind) {
        match kind {
            EventKind::ThreadStarted { thread, .. } => {
                self.completed = thread.turns.clone();
                self.active = None;
            }
            EventKind::TurnStarted { turn } => {
                self.active = Some(turn.clone());
            }
            EventKind::TurnCompleted { turn } => self.on_turn_completed(turn),
            EventKind::ItemStarted { item, .. } => self.on_item_started(item),
            EventKind::ItemCompleted { item, .. } => {
                if let Some(turn) = self.active.as_mut() {
                    upsert_turn_item(&mut turn.items, item.clone());
                }
            }
            EventKind::ItemDelta { item_id, delta, .. } => {
                if let Some(turn) = self.active.as_mut() {
                    append_item_delta(&mut turn.items, &item_id.0, delta);
                }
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
        upsert_completed_turn(&mut self.completed, finished);
    }

    fn on_item_started(&mut self, item: &Item) {
        if matches!(item, Item::Known(KnownItem::ToolResult { .. })) {
            return;
        }
        if let Some(turn) = self.active.as_mut() {
            upsert_turn_item(&mut turn.items, item.clone());
        }
    }

    fn finish(mut self) -> Vec<Turn> {
        if let Some(turn) = self.active {
            self.completed.push(turn);
        }
        self.completed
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

pub(super) struct SessionStepView {
    pub(super) kind: String,
    pub(super) summary: String,
}

pub(super) fn summarize_item(item: &Item) -> Option<SessionStepView> {
    match item {
        Item::Known(known) => summarize_known_item(known),
        _ => SubagentItem::from_item(item).and_then(|sub| {
            let inner = summarize_known_item(&sub.item)?;
            Some(SessionStepView {
                kind: format!("subagent:{}", inner.kind),
                summary: inner.summary,
            })
        }),
    }
}

fn summarize_known_item(item: &KnownItem) -> Option<SessionStepView> {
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
    Some(SessionStepView {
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

pub(super) fn closed_target_permission_mode_from_store(
    home: &Path,
    store: &SessionStore,
) -> &'static str {
    if let Some(mode) = tiechui_session::stored_permission_mode(store) {
        return mode;
    }
    let is_external = tiechui_session::stored_runtime(store)
        .is_some_and(|rt| !rt.is_empty() && rt != DEFAULT_RUNTIME);
    if is_external {
        "rules"
    } else {
        host_default_permission_mode(home)
    }
}

#[cfg(feature = "workspace")]
pub(super) fn closed_target_permission_mode_at_path(
    home: &Path,
    path: &Path,
    cancel: &CancellationToken,
) -> Result<&'static str, String> {
    let store = SessionStore::open_read_only(path, cancel).map_err(|e| e.to_string())?;
    Ok(closed_target_permission_mode_from_store(home, &store))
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

#[cfg(feature = "workspace")]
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

#[cfg(test)]
mod tests {
    use super::*;
    use tiechui_protocol::{ItemId, SessionEpoch, Thread, TurnId};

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
            failure: None,
            model: None,
        }
    }

    #[test]
    fn fold_snapshot_events_finalizes_streamed_and_completed_turns() {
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
                turn: make_turn("t1", TurnStatus::InProgress, vec![user_1]),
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
        ];

        let after_t1 = fold_snapshot_events(&events);
        assert_eq!(after_t1.len(), 1);
        assert_eq!(after_t1[0].id, TurnId("t1".into()));
        assert_eq!(after_t1[0].status, TurnStatus::Completed);
        assert_eq!(after_t1[0].items.len(), 2);

        events.extend([
            ev(EventKind::TurnStarted {
                turn: make_turn("t2", TurnStatus::InProgress, vec![user_2.clone()]),
            }),
            ev(EventKind::TurnCompleted {
                turn: make_turn("t2", TurnStatus::Completed, vec![user_2, assistant_2]),
            }),
            ev(EventKind::TurnStarted {
                turn: make_turn("t3", TurnStatus::InProgress, vec![]),
            }),
            ev(EventKind::TurnCompleted {
                turn: make_turn("t3", TurnStatus::Interrupted, vec![]),
            }),
        ]);

        let after_t3 = fold_snapshot_events(&events);
        assert_eq!(after_t3.len(), 3);
        assert_eq!(after_t3[1].status, TurnStatus::Completed);
        assert_eq!(after_t3[2].status, TurnStatus::Interrupted);
    }
}

#[cfg(test)]
pub(super) mod bot_permission_tests {
    use std::fs;
    #[cfg(all(unix, feature = "workspace"))]
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    #[cfg(all(unix, feature = "workspace", feature = "fake-runtime"))]
    use serde_json::json;
    #[cfg(all(unix, feature = "workspace"))]
    use tiechui_protocol::PERMISSION_MODE_EVENT;

    #[cfg(all(unix, feature = "workspace"))]
    use super::*;

    #[cfg(all(unix, feature = "workspace"))]
    const FAKE_AGY_MJS: &str =
        include_str!("../../../tiechui-runtime/tests/fixtures/fake-acp-server.mjs");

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
}
