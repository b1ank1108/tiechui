#[cfg(feature = "workspace")]
use std::collections::{HashMap, HashSet, VecDeque};
#[cfg(feature = "workspace")]
use std::path::{Path, PathBuf};
use std::sync::Arc;
#[cfg(feature = "workspace")]
use std::sync::atomic::{AtomicU64, Ordering};
#[cfg(feature = "workspace")]
use std::sync::{Mutex, Weak};

use serde_json::Value;
#[cfg(feature = "workspace")]
use tiechui_protocol::app::{
    BOT_GROUP_AUDIENCE_CHANGED_CODE, BOT_GROUP_MAX_SEATS, BOT_GROUP_MENTION_INVALID_CODE,
    BOT_GROUP_MIN_RESIDENT_SEATS, BotGroupAudiencePreview, BotGroupAudienceStatus, BotGroupAuthor,
    BotGroupCreateParams, BotGroupCreateThreadParams, BotGroupCreateThreadResult,
    BotGroupDeleteParams, BotGroupDeleteThreadParams, BotGroupEvent, BotGroupEventKind,
    BotGroupHandoffSource, BotGroupLatest, BotGroupListParams, BotGroupMember, BotGroupMemberLive,
    BotGroupMentionSpan, BotGroupMessage, BotGroupModelOverride, BotGroupPreviewAudienceParams,
    BotGroupReadParams, BotGroupReadResult, BotGroupRecord, BotGroupReleasedSeat,
    BotGroupRenameThreadParams, BotGroupSendParams, BotGroupSendResult, BotGroupSetModelParams,
    BotGroupStopParams, BotGroupThread, BotGroupTurn, BotGroupTurnStatus, BotGroupUpdateParams,
    BotGroupWaitingMember, BotGroupsChanged, BotRecord, LiveState, validate_bot_group_name_str,
    validate_max_running_seats,
};
#[cfg(feature = "workspace")]
use tiechui_protocol::rpc;
#[cfg(feature = "workspace")]
use tiechui_protocol::{
    InputContent, InputDelivery, Item, KnownItem, Op, RuntimeOptions, ThinkingLevel, ThreadId,
    Turn, TurnId, TurnStatus,
};
#[cfg(feature = "workspace")]
use tiechui_session::SessionStore;
#[cfg(feature = "workspace")]
use tiechui_workspace::{
    BotError, BotErrorKind, BotGroupNamedMember, BotGroupRegistry, BotGroupRequestContext,
    BotResult, MemberTurnPromptInput, append_group_message_snapshot, assign_group_turn_seq,
    bot_group_message_body, build_member_turn_prompt, compute_group_ref_spans,
    compute_message_mention_spans, compute_turn_mention_spans, ensure_unique_group_name,
    freeze_member_turns_in_room, is_silent_reply, next_group_seq, read_group_room_messages,
    read_group_room_page, resolve_group_refs, resolve_reply_handoffs, resolve_updated_reply_mode,
    resolve_user_audience,
};
#[cfg(feature = "workspace")]
use tokio::task::JoinHandle;
#[cfg(feature = "workspace")]
use tokio_util::sync::CancellationToken;

#[cfg(feature = "workspace")]
use super::{
    Live, blocking, failure, internal, invalid, lock, move_session_to_trash, parse, value,
};
use super::{Reply, Server};

#[cfg(feature = "workspace")]
const DEFAULT_PAGE_LIMIT: usize = 50;
#[cfg(feature = "workspace")]
const LATEST_PREVIEW_MAX_CHARS: usize = 120;
#[cfg(feature = "workspace")]
const AUTO_THREAD_TITLE_MAX_CHARS: usize = 40;
#[cfg(feature = "workspace")]
mod room;
#[cfg(feature = "workspace")]
pub(super) use room::{WorktreeWake, group_action, link_worktree, open_seat, worktree_wake};

#[cfg(feature = "workspace")]
#[derive(Clone)]
pub(super) struct SeatProfile {
    name: String,
    avatar: Option<String>,
    pub(super) runtime: String,
    pub(super) model: Option<String>,
    pub(super) thinking: Option<ThinkingLevel>,
    pub(super) permission_mode: Option<String>,
    pub(super) runtime_options: Option<RuntimeOptions>,
    pub(super) cwd: PathBuf,
    paused: bool,
}

#[cfg(feature = "workspace")]
impl From<&BotRecord> for SeatProfile {
    fn from(bot: &BotRecord) -> Self {
        Self {
            name: bot.name.clone(),
            avatar: bot.avatar.clone(),
            runtime: bot.runtime.clone(),
            model: bot.model.clone(),
            thinking: bot.thinking,
            permission_mode: bot.permission_mode.clone(),
            runtime_options: bot.runtime_options.clone(),
            cwd: bot.path.clone(),
            paused: bot.paused,
        }
    }
}

#[cfg(feature = "workspace")]
impl SeatProfile {
    fn with_model_override(mut self, selection: Option<&BotGroupModelOverride>) -> Self {
        if let Some(selection) = selection {
            tiechui_workspace::BotRegistry::switch_runtime_defaults(
                &mut self.runtime,
                &mut self.model,
                &mut self.thinking,
                &mut self.runtime_options,
                selection.runtime.clone(),
            );
            self.model.clone_from(&selection.model);
        }
        self
    }

    fn resolve(member: &BotGroupMember, bots: &[BotRecord]) -> Option<Self> {
        if let Some(seat) = &member.derived {
            return Some(Self {
                name: seat.name.clone(),
                avatar: seat.avatar.clone(),
                runtime: seat.runtime.clone(),
                model: seat.model.clone(),
                thinking: seat.thinking,
                permission_mode: seat.permission_mode.clone(),
                runtime_options: None,
                cwd: seat.cwd.clone(),
                paused: false,
            });
        }
        bots.iter().find(|b| b.id == member.seat_id).map(Self::from)
    }
}

#[cfg(feature = "workspace")]
type SeatProfiles = HashMap<String, SeatProfile>;

#[cfg(feature = "workspace")]
fn room_profiles(members: &[BotGroupMember], bots: &[BotRecord]) -> SeatProfiles {
    members
        .iter()
        .filter_map(|m| Some((m.seat_id.clone(), SeatProfile::resolve(m, bots)?)))
        .collect()
}

#[cfg(feature = "workspace")]
fn named_members(members: &[BotGroupMember], profiles: &SeatProfiles) -> Vec<BotGroupNamedMember> {
    members
        .iter()
        .filter_map(|m| {
            Some(BotGroupNamedMember {
                seat_id: m.seat_id.clone(),
                name: profiles.get(&m.seat_id)?.name.clone(),
            })
        })
        .collect()
}

pub(super) fn handles(method: &str) -> bool {
    matches!(
        method,
        "bots/groups/list"
            | "bots/groups/create"
            | "bots/groups/read"
            | "bots/groups/preview_audience"
            | "bots/groups/update"
            | "bots/groups/set_model"
            | "bots/groups/create_thread"
            | "bots/groups/delete_thread"
            | "bots/groups/rename_thread"
            | "bots/groups/send"
            | "bots/groups/open_seat"
            | "bots/groups/keep_seat"
            | "bots/groups/release_seat"
            | "bots/groups/stop"
            | "bots/groups/continue"
            | "bots/groups/retry_turn"
            | "bots/groups/delete"
    )
}

#[cfg(feature = "workspace")]
async fn dispatch_group_crud(server: &Arc<Server>, method: &str, params: Value) -> Option<Reply> {
    match method {
        "bots/groups/list" => Some(list(server, params).await),
        "bots/groups/create" => Some(create(server, params).await),
        "bots/groups/read" => Some(read(server, params).await),
        "bots/groups/preview_audience" => Some(preview_audience(server, params).await),
        "bots/groups/update" => Some(update(server, params).await),
        "bots/groups/set_model" => Some(set_model(server, params).await),
        "bots/groups/delete" => Some(delete_group(server, params).await),
        _ => None,
    }
}

#[cfg(feature = "workspace")]
async fn dispatch_room(server: &Arc<Server>, method: &str, params: Value) -> Reply {
    match method {
        "bots/groups/create_thread" => create_thread(server, params).await,
        "bots/groups/delete_thread" => delete_thread(server, params).await,
        "bots/groups/rename_thread" => rename_thread(server, params).await,
        "bots/groups/send" => send(server, params).await,
        "bots/groups/stop" => room::stop(server, params).await,
        "bots/groups/continue" => room::continue_root(server, params).await,
        "bots/groups/retry_turn" => room::retry_turn(server, params).await,
        _ => Err(failure(-32601, format!("unknown method {method}"))),
    }
}

pub(super) async fn handle(server: &Arc<Server>, method: &str, params: Value) -> Reply {
    #[cfg(not(feature = "workspace"))]
    {
        let _ = (server, method, params);
        Err(super::internal("workspace feature is disabled"))
    }
    #[cfg(feature = "workspace")]
    {
        if let Some(reply) = dispatch_group_crud(server, method, params.clone()).await {
            return reply;
        }
        match method {
            "bots/groups/open_seat" => open_seat(server, parse(params)?, None).await,
            "bots/groups/keep_seat" => room::keep_seat(server, parse(params)?).await,
            "bots/groups/release_seat" => room::release_seat(server, parse(params)?).await,
            _ => dispatch_room(server, method, params).await,
        }
    }
}

#[cfg(feature = "workspace")]
#[derive(Clone)]
struct QueuedTurnJob {
    group_id: String,
    thread_id: Option<String>,
    message_id: String,
    operation_id: String,
    turn_snapshot_seq: u64,
    seat_id: String,
    session_id: ThreadId,
    root_seq: u64,
    request_id: Option<String>,
    retry_stop_gen: Option<u64>,
}

#[cfg(feature = "workspace")]
#[derive(Default)]
struct GroupQueue {
    limit: usize,
    pending: VecDeque<QueuedTurnJob>,
    workers: HashMap<ThreadId, JoinHandle<()>>,
    // Finish submitting one turn before opening the next so a warm session cannot overtake a cold one.
    starting: Option<ThreadId>,
}

#[cfg(feature = "workspace")]
impl GroupQueue {
    fn next_job(&mut self) -> Option<QueuedTurnJob> {
        if self.starting.is_some() || self.workers.len() >= self.limit {
            return None;
        }
        let index = self
            .pending
            .iter()
            .position(|job| !self.workers.contains_key(&job.session_id))?;
        self.pending.remove(index)
    }

    fn finish(&mut self, session_id: &ThreadId) {
        self.workers.remove(session_id);
        if self.starting.as_ref() == Some(session_id) {
            self.starting = None;
        }
    }
}

#[cfg(feature = "workspace")]
type StopGenKey = (String, Option<String>, String);

#[cfg(feature = "workspace")]
pub(super) struct BotGroupEngine {
    server: Weak<Server>,
    group_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    queues: Mutex<HashMap<String, GroupQueue>>,
    active: Mutex<HashMap<ThreadId, room::ActiveTurn>>,
    opening_sessions: Mutex<HashSet<ThreadId>>,
    stop_generations: Mutex<HashMap<StopGenKey, u64>>,
    next_id: AtomicU64,
    shutdown: CancellationToken,
}

#[cfg(feature = "workspace")]
pub(super) struct SeatSessions {
    engine: Arc<BotGroupEngine>,
    pending: Mutex<Vec<(ThreadId, PathBuf)>>,
}

#[cfg(feature = "workspace")]
impl SeatSessions {
    async fn open<T>(server: &Server, open: impl AsyncFnOnce(Arc<Self>) -> T) -> T {
        let sessions = Arc::new(Self {
            engine: server.bot_groups.clone(),
            pending: Mutex::default(),
        });
        let result = open(sessions.clone()).await;
        let uncommitted: Vec<_> = lock(&sessions.pending)
            .iter()
            .map(|(id, _)| id.clone())
            .collect();
        for id in uncommitted {
            server.force_close(&id).await;
        }
        result
    }

    pub(super) fn create(
        &self,
        create: impl FnOnce() -> Result<SessionStore, tiechui_session::SessionError>,
    ) -> Result<SessionStore, tiechui_session::SessionError> {
        // SessionStore creates the file before returning its generated ID.
        let mut opening = lock(&self.engine.opening_sessions);
        let store = create()?;
        let id = ThreadId(store.header().id.clone());
        opening.insert(id.clone());
        lock(&self.pending).push((id, store.path().to_owned()));
        Ok(store)
    }

    fn release_reservations(&self) {
        let sessions = std::mem::take(&mut *lock(&self.pending));
        if sessions.is_empty() {
            return;
        }
        let mut opening = lock(&self.engine.opening_sessions);
        for (id, _) in sessions {
            opening.remove(&id);
        }
    }
}

#[cfg(feature = "workspace")]
impl Drop for SeatSessions {
    fn drop(&mut self) {
        for (_, path) in lock(&self.pending).iter() {
            if let Err(err) = std::fs::remove_file(path)
                && err.kind() != std::io::ErrorKind::NotFound
            {
                eprintln!(
                    "chui: failed to discard seat session {}: {err}",
                    path.display()
                );
            }
            if let Err(err) = tiechui_session::save_meta(path, &Default::default()) {
                eprintln!("chui: failed to discard seat metadata: {err}");
            }
        }
        self.release_reservations();
    }
}

#[cfg(feature = "workspace")]
impl BotGroupEngine {
    pub(super) fn new(server: Weak<Server>) -> Arc<Self> {
        Arc::new(Self {
            server,
            group_locks: Mutex::default(),
            queues: Mutex::default(),
            active: Mutex::default(),
            opening_sessions: Mutex::default(),
            stop_generations: Mutex::default(),
            next_id: AtomicU64::new(1),
            shutdown: CancellationToken::new(),
        })
    }

    pub(super) async fn shutdown(&self) {
        self.shutdown.cancel();
        let handles: Vec<JoinHandle<()>> = lock(&self.queues)
            .drain()
            .flat_map(|(_, queue)| queue.workers.into_values())
            .collect();
        for handle in handles {
            handle.abort();
            let _ = handle.await;
        }
    }

    pub(super) fn group_mutex(&self, group_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        lock(&self.group_locks)
            .entry(group_id.to_owned())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    fn mint_id(&self, prefix: &str) -> String {
        let seq = self.next_id.fetch_add(1, Ordering::Relaxed);
        format!("{prefix}-{}-{seq}", tiechui_session::now_ms())
    }

    pub(super) fn group_session_ids(&self, home: &Path) -> HashSet<ThreadId> {
        // Read reservations first so a concurrent commit to group.json cannot escape both snapshots.
        let opening = lock(&self.opening_sessions).clone();
        let mut ids = BotGroupRegistry::new(home.to_path_buf())
            .all_group_session_ids()
            .unwrap_or_default();
        ids.extend(opening);
        ids
    }

    pub(super) fn is_derived_seat_session(&self, home: &Path, session_id: &ThreadId) -> bool {
        // Read reservations first so a concurrent commit to group.json cannot escape both checks.
        if lock(&self.opening_sessions).contains(session_id) {
            return true;
        }
        tiechui_workspace::is_derived_seat_session(home, session_id).unwrap_or(false)
    }

    fn schedule(&self, group: &BotGroupRecord, jobs: Vec<QueuedTurnJob>, interrupted: &[ThreadId]) {
        self.update_queue(&group.id, |queue| {
            queue.limit = group.max_running_seats;
            if !interrupted.is_empty() {
                queue
                    .pending
                    .retain(|j| !interrupted.contains(&j.session_id));
            }
            queue.pending.extend(jobs);
        });
    }

    async fn stop_sessions(&self, group_id: &str, sessions: &[ThreadId]) {
        if sessions.is_empty() {
            return;
        }
        let mut aborted = Vec::new();
        self.update_queue(group_id, |queue| {
            queue.pending.retain(|j| !sessions.contains(&j.session_id));
            if queue
                .starting
                .as_ref()
                .is_some_and(|id| sessions.contains(id))
            {
                queue.starting = None;
            }
            for id in sessions {
                if let Some(handle) = queue.workers.remove(id) {
                    handle.abort();
                    aborted.push(handle);
                }
            }
        });
        for handle in aborted {
            let _ = handle.await;
        }
        let mut active = lock(&self.active);
        for id in sessions {
            active.remove(id);
        }
    }

    fn update_queue(&self, group_id: &str, edit: impl FnOnce(&mut GroupQueue)) {
        let mut queues = lock(&self.queues);
        if self.shutdown.is_cancelled() {
            return;
        }
        let queue = queues.entry(group_id.to_owned()).or_default();
        edit(queue);
        if queue.pending.is_empty() && queue.workers.is_empty() {
            queues.remove(group_id);
            return;
        }
        if let Some(server) = self.server.upgrade()
            && let Some(runtime) = server.runtime_handle()
            && let Some(job) = queue.next_job()
        {
            let sid = job.session_id.clone();
            queue.starting = Some(sid.clone());
            let task = runtime.spawn(run_member_job(server, job));
            queue.workers.insert(sid, task);
        }
    }

    pub(super) fn has_inflight(&self, session_id: &ThreadId) -> bool {
        lock(&self.queues).values().any(|queue| {
            queue.workers.contains_key(session_id)
                || queue
                    .pending
                    .iter()
                    .any(|job| &job.session_id == session_id)
        })
    }

    fn mark_queued(&self, group_id: &str, messages: &mut [BotGroupMessage]) {
        let queues = lock(&self.queues);
        let Some(queue) = queues.get(group_id) else {
            return;
        };
        let mut seats: HashSet<_> = queue.workers.keys().collect();
        let limited: HashSet<_> = queue
            .pending
            .iter()
            .filter_map(|job| {
                if seats.len() < queue.limit {
                    seats.insert(&job.session_id);
                    None
                } else {
                    Some(&job.operation_id)
                }
            })
            .collect();
        for turn in messages.iter_mut().flat_map(|m| &mut m.turns) {
            if turn.status == BotGroupTurnStatus::Queued && limited.contains(&turn.operation_id) {
                turn.queue_reason = Some("并发已满".into());
            }
        }
    }

    fn stop_generation(&self, group_id: &str, thread_id: Option<&str>, seat_id: &str) -> u64 {
        lock(&self.stop_generations)
            .get(&(
                group_id.to_owned(),
                thread_id.map(str::to_owned),
                seat_id.to_owned(),
            ))
            .copied()
            .unwrap_or(0)
    }

    fn bump_stop_generations(&self, group_id: &str, thread_id: Option<&str>, seat_ids: &[String]) {
        let mut gens = lock(&self.stop_generations);
        for seat_id in seat_ids {
            let key = (
                group_id.to_owned(),
                thread_id.map(str::to_owned),
                seat_id.clone(),
            );
            let entry = gens.entry(key).or_insert(0);
            *entry = entry.saturating_add(1);
        }
    }

    fn clear_group_stop_generations(&self, group_id: &str) {
        lock(&self.stop_generations).retain(|(gid, _, _), _| gid != group_id);
    }

    fn clear_thread_stop_generations(&self, group_id: &str, thread_id: &str) {
        lock(&self.stop_generations)
            .retain(|(gid, tid, _), _| !(gid == group_id && tid.as_deref() == Some(thread_id)));
    }
}

#[cfg(feature = "workspace")]
fn map_bot_err(error: BotError) -> rpc::Error {
    match error.kind {
        BotErrorKind::InvalidInput | BotErrorKind::Conflict => invalid(error.message),
        BotErrorKind::Internal => internal(error.message),
    }
}

#[cfg(feature = "workspace")]
async fn run_group_op<T: Send + 'static>(
    server: &Server,
    work: impl FnOnce(&BotGroupRegistry, &tiechui_workspace::BotRegistry) -> BotResult<T>
    + Send
    + 'static,
) -> Result<T, rpc::Error> {
    let ws = server.workspace.clone();
    tokio::task::spawn_blocking(move || work(ws.bot_groups()?, ws.bots()?))
        .await
        .map_err(internal)?
        .map_err(map_bot_err)
}

#[cfg(feature = "workspace")]
fn enrich_group_live_state(server: &Server, group: &mut BotGroupRecord, bots: &[BotRecord]) {
    let sessions = lock(&server.sessions);
    let active = lock(&server.bot_groups.active);
    let mut waiting = Vec::new();
    let mut member_live = Vec::new();
    let main_status = compute_room_live_state(
        &active,
        &sessions,
        bots,
        None,
        &group.members,
        &mut waiting,
        &mut member_live,
    );
    let mut overall = main_status;
    for thread in &mut group.threads {
        let t_status = compute_room_live_state(
            &active,
            &sessions,
            bots,
            Some(thread.id.as_str()),
            &thread.members,
            &mut waiting,
            &mut member_live,
        );
        thread.live_status = t_status;
        overall = merge_live_priority(overall, t_status);
    }
    group.live_status = overall;
    group.waiting_members = waiting;
    group.member_live = member_live;
}

#[cfg(feature = "workspace")]
fn compute_room_live_state(
    active: &HashMap<ThreadId, room::ActiveTurn>,
    sessions: &HashMap<ThreadId, Arc<Live>>,
    bots: &[BotRecord],
    thread_id: Option<&str>,
    members: &[BotGroupMember],
    waiting_out: &mut Vec<BotGroupWaitingMember>,
    member_live: &mut Vec<BotGroupMemberLive>,
) -> Option<LiveState> {
    let mut agg: Option<LiveState> = None;
    for member in members {
        let live_state = sessions
            .get(&member.session_id)
            .filter(|live| !live.shutdown.is_cancelled())
            .map(|live| lock(&live.projection).state());
        let effective = match live_state {
            Some(LiveState::Waiting) => {
                let seat = SeatProfile::resolve(member, bots);
                waiting_out.push(BotGroupWaitingMember {
                    thread_id: thread_id.map(str::to_owned),
                    seat_id: member.seat_id.clone(),
                    seat_name: seat
                        .as_ref()
                        .map_or_else(|| member.seat_id.clone(), |s| s.name.clone()),
                    avatar: seat.and_then(|s| s.avatar),
                    session_id: member.session_id.clone(),
                    session_path: member.session_path.clone(),
                });
                Some(LiveState::Waiting)
            }
            Some(LiveState::Running) => Some(LiveState::Running),
            _ if active.contains_key(&member.session_id) => Some(LiveState::Running),
            other => other,
        };
        if let Some(status) = effective {
            member_live.push(BotGroupMemberLive {
                thread_id: thread_id.map(str::to_owned),
                seat_id: member.seat_id.clone(),
                status,
            });
        }
        agg = merge_live_priority(agg, effective);
    }
    agg
}

#[cfg(feature = "workspace")]
fn merge_live_priority(a: Option<LiveState>, b: Option<LiveState>) -> Option<LiveState> {
    fn rank(state: LiveState) -> u8 {
        match state {
            LiveState::Waiting => 4,
            LiveState::Running => 3,
            LiveState::Failed => 2,
            LiveState::Idle => 1,
        }
    }
    match (a, b) {
        (Some(x), Some(y)) => {
            if rank(y) > rank(x) {
                Some(y)
            } else {
                Some(x)
            }
        }
        (Some(x), None) => Some(x),
        (None, Some(y)) => Some(y),
        (None, None) => None,
    }
}

#[cfg(feature = "workspace")]
async fn load_enriched_groups(server: &Server) -> Result<Vec<BotGroupRecord>, rpc::Error> {
    let (mut groups, bots) =
        run_group_op(server, |groups, bots| Ok((groups.list()?, bots.list()?))).await?;
    for group in &mut groups {
        enrich_group_live_state(server, group, &bots);
    }
    Ok(groups)
}

#[cfg(feature = "workspace")]
async fn load_enriched_groups_cached(server: &Server) -> Result<Vec<BotGroupRecord>, rpc::Error> {
    let (mut groups, bots) = run_group_op(server, |groups, bots| {
        Ok((groups.list_cached()?, bots.list_cached()?))
    })
    .await?;
    for group in &mut groups {
        enrich_group_live_state(server, group, &bots);
    }
    Ok(groups)
}

#[cfg(feature = "workspace")]
async fn broadcast_groups_changed(server: &Arc<Server>) -> Result<Vec<BotGroupRecord>, rpc::Error> {
    let groups = load_enriched_groups_cached(server).await?;
    server.notify(
        "bots/groups_changed",
        BotGroupsChanged {
            groups: groups.clone(),
        },
    );
    Ok(groups)
}

#[cfg(feature = "workspace")]
fn emit_group_event(
    server: &Arc<Server>,
    group_id: &str,
    thread_id: Option<&str>,
    event: BotGroupEventKind,
) {
    server.notify(
        "bots/group_event",
        BotGroupEvent {
            group_id: group_id.to_owned(),
            thread_id: thread_id.map(str::to_owned),
            event,
        },
    );
}

#[cfg(feature = "workspace")]
fn build_mention_roster_for_message(
    group: &BotGroupRecord,
    thread_id: Option<&str>,
    all_bots: &[BotRecord],
    msg: &BotGroupMessage,
) -> Vec<BotGroupNamedMember> {
    let members = room_members_slice(group, thread_id).unwrap_or(&group.members);
    let mut seen: HashSet<(String, String)> = HashSet::with_capacity(members.len());
    let mut named: Vec<BotGroupNamedMember> = Vec::with_capacity(members.len());
    let mut push_member = |seat_id: &str, name: &str| {
        if !name.is_empty() && seen.insert((seat_id.to_owned(), name.to_lowercase())) {
            named.push(BotGroupNamedMember {
                seat_id: seat_id.to_owned(),
                name: name.to_owned(),
            });
        }
    };
    for member in members {
        if let Some(seat) = SeatProfile::resolve(member, all_bots)
            && !seat.paused
        {
            push_member(&member.seat_id, &seat.name);
        }
    }
    add_message_speakers(
        msg,
        all_bots,
        room_released_seats(group, thread_id),
        push_member,
    );
    named
}

#[cfg(feature = "workspace")]
fn add_message_speakers(
    msg: &BotGroupMessage,
    all_bots: &[BotRecord],
    released: &[BotGroupReleasedSeat],
    mut push_member: impl FnMut(&str, &str),
) {
    if let BotGroupAuthor::Seat {
        seat_id, seat_name, ..
    } = &msg.author
    {
        push_member(seat_id, seat_name);
    }
    if let Some(handoff) = &msg.handoff_from {
        push_member(&handoff.seat_id, &handoff.seat_name);
        push_member(&handoff.target_seat_id, &handoff.target_seat_name);
    }
    for turn in &msg.turns {
        push_member(&turn.seat_id, &turn.seat_name);
        for target_id in &turn.handed_off {
            if let Some(bot) = all_bots.iter().find(|b| &b.id == target_id) {
                push_member(&bot.id, &bot.name);
            } else if let Some(seat) = released.iter().find(|s| &s.seat_id == target_id) {
                push_member(target_id, &seat.seat_name);
            }
        }
    }
}

#[cfg(feature = "workspace")]
pub(super) fn enrich_message_mentions(
    group: &BotGroupRecord,
    thread_id: Option<&str>,
    all_bots: &[BotRecord],
    msg: &mut BotGroupMessage,
) {
    let roster = build_mention_roster_for_message(group, thread_id, all_bots, msg);
    let woken_ids: HashSet<&str> = msg.turns.iter().map(|t| t.seat_id.as_str()).collect();
    let mut msg_spans = compute_message_mention_spans(msg, &roster);
    msg_spans.retain(|span| match span {
        BotGroupMentionSpan::All { .. } => {
            matches!(msg.author, BotGroupAuthor::User) && !woken_ids.is_empty()
        }
        BotGroupMentionSpan::Member { seat_id, .. } => woken_ids.contains(seat_id.as_str()),
    });
    msg.mention_spans = msg_spans;
    for turn in &mut msg.turns {
        let handed_off: HashSet<&str> = turn.handed_off.iter().map(String::as_str).collect();
        if handed_off.is_empty() {
            turn.mention_spans.clear();
            continue;
        }
        let mut turn_spans = compute_turn_mention_spans(turn, &roster);
        turn_spans.retain(|span| match span {
            BotGroupMentionSpan::Member { seat_id, .. } => handed_off.contains(seat_id.as_str()),
            BotGroupMentionSpan::All { .. } => false,
        });
        turn.mention_spans = turn_spans;
    }
}

#[cfg(feature = "workspace")]
fn emit_message_upserted(
    server: &Arc<Server>,
    thread_id: Option<&str>,
    group: BotGroupRecord,
    mut message: BotGroupMessage,
    all_bots: &[BotRecord],
) -> BotGroupMessage {
    compute_group_ref_spans(&mut message);
    server
        .bot_groups
        .mark_queued(&group.id, std::slice::from_mut(&mut message));
    enrich_message_mentions(&group, thread_id, all_bots, &mut message);
    let group_id = group.id.clone();
    emit_group_event(
        server,
        &group_id,
        thread_id,
        BotGroupEventKind::MessageUpserted {
            group: Box::new(group),
            message: Box::new(message.clone()),
        },
    );
    message
}

#[cfg(feature = "workspace")]
async fn list(server: &Server, params: Value) -> Reply {
    if !params.is_null() {
        let _: BotGroupListParams = parse(params)?;
    }
    let groups = load_enriched_groups(server).await?;
    value(groups)
}

#[cfg(feature = "workspace")]
fn validate_room_capacity(count: usize) -> BotResult<()> {
    if count > BOT_GROUP_MAX_SEATS {
        return Err(BotError::invalid(format!(
            "房间最多支持 {BOT_GROUP_MAX_SEATS} 个席位"
        )));
    }
    Ok(())
}

#[cfg(feature = "workspace")]
fn validate_requested_member_ids(
    resident_seat_ids: &[String],
    bots: &[BotRecord],
) -> BotResult<Vec<BotRecord>> {
    if resident_seat_ids.len() < BOT_GROUP_MIN_RESIDENT_SEATS {
        return Err(BotError::invalid(format!(
            "群聊至少需要 {BOT_GROUP_MIN_RESIDENT_SEATS} 名成员"
        )));
    }
    validate_room_capacity(resident_seat_ids.len())?;
    let by_id: HashMap<&str, &BotRecord> = bots.iter().map(|b| (b.id.as_str(), b)).collect();
    let mut seen = HashSet::with_capacity(resident_seat_ids.len());
    let mut resolved = Vec::with_capacity(resident_seat_ids.len());
    for seat_id in resident_seat_ids {
        let trimmed = seat_id.trim();
        if !seen.insert(trimmed) {
            return Err(BotError::invalid(format!("重复的群成员 {trimmed}")));
        }
        let bot = by_id
            .get(trimmed)
            .copied()
            .ok_or_else(|| BotError::invalid(format!("Bot {trimmed} 不存在")))?;
        resolved.push(bot.clone());
    }
    Ok(resolved)
}

#[cfg(feature = "workspace")]
fn create_resident(
    home: &Path,
    bot: &BotRecord,
    selection: Option<&BotGroupModelOverride>,
    title: &str,
    cancel: &CancellationToken,
) -> BotResult<BotGroupMember> {
    let seat = SeatProfile::from(bot).with_model_override(selection);
    let (session_id, session_path) =
        super::bots::create_bot_member_session(home, &seat, title, None, cancel)
            .map_err(BotError::internal)?;
    Ok(BotGroupMember {
        derived: None,
        seat_id: bot.id.clone(),
        session_id,
        session_path,
        stopped_through_seq: 0,
        cursor_event_seq: 0,
    })
}

#[cfg(feature = "workspace")]
async fn create(server: &Arc<Server>, params: Value) -> Reply {
    super::bots::require_bots_enabled(server)?;
    let params: BotGroupCreateParams = parse(params)?;
    let _guard = server.bots_lock.lock().await;
    let home = server.home.clone();
    let (mut created, bots) = run_group_op(server, move |groups, bots| {
        let clean_name = validate_bot_group_name_str(&params.name).map_err(BotError::invalid)?;
        let all_bots = bots.list()?;
        let selected = validate_requested_member_ids(&params.resident_seat_ids, &all_bots)?;
        let cancel = CancellationToken::new();
        let title = format!("群聊：{clean_name}");
        let members = selected
            .iter()
            .map(|bot| create_resident(&home, bot, None, &title, &cancel))
            .collect::<BotResult<_>>()?;
        let group = groups.create(
            &clean_name,
            members,
            params.reply_mode,
            params.sidebar_order,
        )?;
        Ok((group, all_bots))
    })
    .await?;
    enrich_group_live_state(server, &mut created, &bots);
    let _ = broadcast_groups_changed(server).await?;
    value(created)
}

#[cfg(feature = "workspace")]
async fn read(server: &Arc<Server>, params: Value) -> Reply {
    let params: BotGroupReadParams = parse(params)?;
    let group_mutex = server.bot_groups.group_mutex(&params.group_id);
    let _group_guard = group_mutex.lock().await;
    let group_id = params.group_id.clone();
    let thread_id = params.thread_id.clone();
    let before_seq = params.before_seq;
    let limit = params.limit.map_or(DEFAULT_PAGE_LIMIT, |n| n as usize);
    let srv = server.clone();
    let (mut group, bots, mut messages, has_earlier) = run_group_op(server, move |groups, bots| {
        let group = groups.get(&group_id)?;
        if let Some(tid) = thread_id.as_deref()
            && !group.threads.iter().any(|t| t.id == tid)
        {
            return Err(BotError::invalid(format!("群子话题 {tid} 不存在")));
        }
        let (messages, has_earlier) = read_group_room_page(
            &group.path,
            thread_id.as_deref(),
            before_seq,
            limit,
            |row| room::request_context(&srv, row),
        )?;
        Ok((group, bots.list_cached()?, messages, has_earlier))
    })
    .await?;
    enrich_group_live_state(server, &mut group, &bots);
    server.bot_groups.mark_queued(&group.id, &mut messages);
    for msg in &mut messages {
        enrich_message_mentions(&group, params.thread_id.as_deref(), &bots, msg);
    }
    value(BotGroupReadResult {
        group,
        messages,
        has_earlier,
    })
}

#[cfg(feature = "workspace")]
async fn preview_audience(server: &Server, params: Value) -> Reply {
    let params: BotGroupPreviewAudienceParams = parse(params)?;
    let preview = run_group_op(server, move |groups, bots| {
        let group = groups.get_cached(&params.group_id)?;
        let members = room_members_slice(&group, params.thread_id.as_deref())?;
        let bots = bots.list_cached()?;
        let profiles = room_profiles(members, &bots);
        Ok(room_audience(&params.text, &group, members, &profiles))
    })
    .await?;
    value(preview)
}

#[cfg(feature = "workspace")]
fn find_turn_in_session(
    server: &Server,
    turn: &BotGroupTurn,
    cancel: &CancellationToken,
    matches: impl Fn(&Turn) -> bool,
) -> Option<Turn> {
    if let Ok(live) = server.live(&turn.session_id) {
        let events = lock(&live.projection).snapshot();
        if let Some(found) = super::bot_sessions::fold_snapshot_turns(&events)
            .into_iter()
            .find(&matches)
        {
            return Some(found);
        }
    }
    let store = SessionStore::open_read_only(Path::new(&turn.session_path), cancel).ok()?;
    tiechui_runtime::turns(&store).into_iter().find(matches)
}

#[cfg(feature = "workspace")]
fn snapshot_frozen_turn_from_session(
    server: &Server,
    turn: &BotGroupTurn,
    cancel: &CancellationToken,
) -> Option<Turn> {
    if let Some(target_turn_id) = turn.session_turn_id.as_ref() {
        return find_turn_in_session(server, turn, cancel, |t| &t.id == target_turn_id);
    }
    let before_turn_ids = server.bot_groups.active_before_turn_ids(turn)?;
    find_turn_in_session(server, turn, cancel, |t| !before_turn_ids.contains(&t.id))
}

#[cfg(feature = "workspace")]
struct MembershipDiffResult {
    closed_sessions: Vec<ThreadId>,
    upserted_messages: Vec<(Option<String>, BotGroupMessage)>,
}

#[cfg(feature = "workspace")]
fn reconcile_room_members(
    home: &Path,
    room_title: &str,
    existing_members: &mut Vec<BotGroupMember>,
    former_session_ids: &mut Vec<ThreadId>,
    target_bots: &[BotRecord],
    closed_sessions: &mut Vec<ThreadId>,
    cancel: &CancellationToken,
) -> BotResult<Vec<String>> {
    let target_ids: HashSet<&str> = target_bots.iter().map(|b| b.id.as_str()).collect();
    let mut removed_seat_ids = Vec::new();
    let mut old_by_bot: HashMap<String, BotGroupMember> = HashMap::new();
    let mut derived = Vec::new();
    for member in existing_members.drain(..) {
        if member.derived.is_some() {
            derived.push(member);
        } else if target_ids.contains(member.seat_id.as_str()) {
            old_by_bot.insert(member.seat_id.clone(), member);
        } else {
            if !former_session_ids.contains(&member.session_id) {
                former_session_ids.push(member.session_id.clone());
            }
            closed_sessions.push(member.session_id);
            removed_seat_ids.push(member.seat_id);
        }
    }
    let mut rebuilt = Vec::with_capacity(target_bots.len() + derived.len());
    for bot in target_bots {
        if let Some(existing) = old_by_bot.remove(&bot.id) {
            rebuilt.push(existing);
        } else {
            rebuilt.push(create_resident(home, bot, None, room_title, cancel)?);
        }
    }
    rebuilt.extend(derived);
    *existing_members = rebuilt;
    Ok(removed_seat_ids)
}

#[cfg(feature = "workspace")]
fn apply_group_metadata_fields(
    group: &mut BotGroupRecord,
    existing_groups: &[BotGroupRecord],
    params: &BotGroupUpdateParams,
) -> BotResult<()> {
    if let Some(raw_name) = &params.name {
        let clean = validate_bot_group_name_str(raw_name).map_err(BotError::invalid)?;
        ensure_unique_group_name(existing_groups, &clean, Some(&group.id))?;
        group.name = clean;
    }
    if let Some(order) = params.sidebar_order {
        group.sidebar_order = order;
    }
    if let Some(limit) = params.max_running_seats {
        validate_max_running_seats(limit).map_err(BotError::invalid)?;
        group.max_running_seats = limit;
    }
    Ok(())
}

#[cfg(feature = "workspace")]
struct ReconcileFreezeCtx<'a> {
    server: &'a Server,
    group_path: &'a Path,
    selected_bots: &'a [BotRecord],
    cancel: &'a CancellationToken,
}

#[cfg(feature = "workspace")]
fn reconcile_and_freeze_room(
    ctx: &ReconcileFreezeCtx<'_>,
    room_title: &str,
    thread_id: Option<&str>,
    members: &mut Vec<BotGroupMember>,
    former_session_ids: &mut Vec<ThreadId>,
    event_seq: &mut u64,
    diff: &mut MembershipDiffResult,
) -> BotResult<()> {
    let removed_ids = reconcile_room_members(
        &ctx.server.home,
        room_title,
        members,
        former_session_ids,
        ctx.selected_bots,
        &mut diff.closed_sessions,
        ctx.cancel,
    )?;
    for seat_id in &removed_ids {
        let msgs = freeze_member_turns_in_room(
            ctx.group_path,
            thread_id,
            seat_id,
            |t| snapshot_frozen_turn_from_session(ctx.server, t, ctx.cancel),
            event_seq,
        )?;
        diff.upserted_messages
            .extend(msgs.into_iter().map(|m| (thread_id.map(str::to_owned), m)));
    }
    Ok(())
}

#[cfg(feature = "workspace")]
fn apply_group_membership_update(
    server: &Server,
    group: &mut BotGroupRecord,
    resident_seat_ids: &[String],
    all_bots: &[BotRecord],
) -> BotResult<MembershipDiffResult> {
    let selected = validate_requested_member_ids(resident_seat_ids, all_bots)?;
    let rooms = std::iter::once((None, &group.members)).chain(
        group
            .threads
            .iter()
            .map(|t| (Some(t.id.as_str()), &t.members)),
    );
    for (thread, members) in rooms {
        let derived = members.iter().filter(|m| m.derived.is_some()).count();
        let reserved = server.bot_groups.reserved_seats(&group.id, thread);
        validate_room_capacity(selected.len() + derived + reserved.len())?;
    }
    let cancel = CancellationToken::new();
    let mut diff = MembershipDiffResult {
        closed_sessions: Vec::new(),
        upserted_messages: Vec::new(),
    };
    let group_path = group.path.clone();
    let group_name = group.name.clone();
    let ctx = ReconcileFreezeCtx {
        server,
        group_path: &group_path,
        selected_bots: &selected,
        cancel: &cancel,
    };
    let main_title = format!("群聊：{group_name}");
    reconcile_and_freeze_room(
        &ctx,
        &main_title,
        None,
        &mut group.members,
        &mut group.former_session_ids,
        &mut group.event_seq,
        &mut diff,
    )?;
    for thread in &mut group.threads {
        let t_title = format!(
            "群聊：{group_name} / {}",
            thread.title.as_deref().unwrap_or("子话题")
        );
        reconcile_and_freeze_room(
            &ctx,
            &t_title,
            Some(&thread.id),
            &mut thread.members,
            &mut thread.former_session_ids,
            &mut group.event_seq,
            &mut diff,
        )?;
    }
    Ok(diff)
}

#[cfg(feature = "workspace")]
fn apply_group_update_fields(
    server: &Server,
    group: &mut BotGroupRecord,
    existing_groups: &[BotGroupRecord],
    all_bots: &[BotRecord],
    params: &BotGroupUpdateParams,
) -> BotResult<MembershipDiffResult> {
    apply_group_metadata_fields(group, existing_groups, params)?;
    let diff = match &params.resident_seat_ids {
        Some(ids) => apply_group_membership_update(server, group, ids, all_bots)?,
        None => MembershipDiffResult {
            closed_sessions: Vec::new(),
            upserted_messages: Vec::new(),
        },
    };
    group.reply_mode =
        resolve_updated_reply_mode(&group.reply_mode, params.reply_mode.clone(), &group.members)?;
    Ok(diff)
}

#[cfg(feature = "workspace")]
async fn update(server: &Arc<Server>, params: Value) -> Reply {
    let params: BotGroupUpdateParams = parse(params)?;
    let group_mutex = server.bot_groups.group_mutex(&params.group_id);
    let _group_guard = group_mutex.lock().await;
    let server_ref = server.clone();
    let group_id = params.group_id.clone();
    let expected_rev = params.revision;
    let ((mut updated, diff), all_bots) = run_group_op(server, move |groups, bots| {
        let all_bots = bots.list()?;
        let res = groups.mutate(&group_id, expected_rev, true, |group, existing| {
            apply_group_update_fields(&server_ref, group, existing, &all_bots, &params)
        })?;
        Ok((res, all_bots))
    })
    .await?;
    server
        .bot_groups
        .schedule(&updated, Vec::new(), &diff.closed_sessions);
    for session_id in diff.closed_sessions {
        server.force_close(&session_id).await;
    }
    enrich_group_live_state(server, &mut updated, &all_bots);
    for (tid, msg) in diff.upserted_messages {
        emit_message_upserted(server, tid.as_deref(), updated.clone(), msg, &all_bots);
    }
    publish_group_update(server, updated).await
}

#[cfg(feature = "workspace")]
fn validated_model_override(
    server: &Server,
    runtime: Option<String>,
    model: Option<String>,
) -> Result<Option<BotGroupModelOverride>, rpc::Error> {
    let Some(runtime) = runtime else {
        return if model.is_some() {
            Err(invalid("指定模型时必须提供 Runtime"))
        } else {
            Ok(None)
        };
    };
    super::bots::validate_session_defaults(server, &runtime, model.as_deref(), None, None)?;
    Ok(Some(BotGroupModelOverride { runtime, model }))
}

#[cfg(feature = "workspace")]
async fn set_model(server: &Arc<Server>, params: Value) -> Reply {
    super::bots::require_bots_enabled(server)?;
    let p: BotGroupSetModelParams = parse(params)?;
    let selection = validated_model_override(server, p.runtime, p.model)?;
    let mutex = server.bot_groups.group_mutex(&p.group_id);
    let _guard = mutex.lock().await;
    let (mut updated, bots) = run_group_op(server, move |groups, bots| {
        let all_bots = bots.list()?;
        let (updated, ()) = groups.mutate(&p.group_id, None, true, |group, _| {
            if !group.has_seat(&p.seat_id) {
                return Err(BotError::invalid("该席位不在当前群聊中"));
            }
            if let Some(selection) = selection {
                group.model_overrides.insert(p.seat_id, selection);
            } else {
                group.model_overrides.remove(&p.seat_id);
            }
            Ok(())
        })?;
        Ok((updated, all_bots))
    })
    .await?;
    enrich_group_live_state(server, &mut updated, &bots);
    publish_group_update(server, updated).await
}

#[cfg(feature = "workspace")]
async fn publish_group_update(server: &Arc<Server>, updated: BotGroupRecord) -> Reply {
    emit_group_event(
        server,
        &updated.id,
        None,
        BotGroupEventKind::GroupUpdated {
            group: Box::new(updated.clone()),
        },
    );
    let _ = broadcast_groups_changed(server).await?;
    value(updated)
}

#[cfg(feature = "workspace")]
fn resident_ids(group: &BotGroupRecord) -> impl Iterator<Item = &String> {
    group
        .members
        .iter()
        .filter(|m| m.derived.is_none())
        .map(|m| &m.seat_id)
}

#[cfg(feature = "workspace")]
pub(super) async fn on_bot_deleting(server: &Arc<Server>, bot_id: &str) -> Result<(), rpc::Error> {
    let groups = run_group_op(server, |groups, _| groups.list()).await?;
    let affected: Vec<BotGroupRecord> = groups
        .into_iter()
        .filter(|g| resident_ids(g).any(|id| id == bot_id))
        .collect();
    for group in &affected {
        if resident_ids(group).count() <= BOT_GROUP_MIN_RESIDENT_SEATS {
            return Err(invalid(format!(
                "该 Bot 仍在 2 人群聊「{}」中，请先删除群聊或补充其他成员",
                group.name
            )));
        }
    }
    for group in affected {
        let remaining: Vec<String> = resident_ids(&group)
            .filter(|id| *id != bot_id)
            .cloned()
            .collect();
        let req = serde_json::to_value(BotGroupUpdateParams {
            group_id: group.id,
            resident_seat_ids: Some(remaining),
            ..Default::default()
        })
        .map_err(internal)?;
        let _ = update(server, req).await?;
    }
    Ok(())
}

#[cfg(feature = "workspace")]
async fn create_thread(server: &Arc<Server>, params: Value) -> Reply {
    super::bots::require_bots_enabled(server)?;
    let params: BotGroupCreateThreadParams = parse(params)?;
    let group_mutex = server.bot_groups.group_mutex(&params.group_id);
    let _group_guard = group_mutex.lock().await;
    let home = server.home.clone();
    let thread_id = server.bot_groups.mint_id("gt");
    let clean_title = params
        .title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let group_id = params.group_id.clone();
    let ((mut updated, created_thread), all_bots) = run_group_op(server, move |groups, bots| {
        let all_bots = bots.list()?;
        let res = groups.mutate(&group_id, None, true, |group, _| {
            let member_ids: Vec<String> = resident_ids(group).cloned().collect();
            let selected = validate_requested_member_ids(&member_ids, &all_bots)?;
            let cancel = CancellationToken::new();
            let room_title = format!(
                "群聊：{} / {}",
                group.name,
                clean_title.as_deref().unwrap_or("子话题")
            );
            let members = selected
                .iter()
                .map(|bot| {
                    let selection = group.model_overrides.get(&bot.id);
                    create_resident(&home, bot, selection, &room_title, &cancel)
                })
                .collect::<BotResult<_>>()?;
            let now = tiechui_session::now_ms();
            let thread = BotGroupThread {
                id: thread_id,
                title: clean_title,
                members,
                released_seats: Vec::new(),
                former_session_ids: Vec::new(),
                latest: None,
                live_status: None,
                created_at: now,
                updated_at: now,
            };
            group.threads.push(thread.clone());
            Ok(thread)
        })?;
        Ok((res, all_bots))
    })
    .await?;
    enrich_group_live_state(server, &mut updated, &all_bots);
    emit_group_event(
        server,
        &updated.id,
        Some(&created_thread.id),
        BotGroupEventKind::GroupUpdated {
            group: Box::new(updated.clone()),
        },
    );
    let _ = broadcast_groups_changed(server).await?;
    value(BotGroupCreateThreadResult {
        group: updated,
        thread: created_thread,
    })
}

#[cfg(feature = "workspace")]
struct RemovedThreadSessions {
    session_ids: Vec<ThreadId>,
    member_paths: Vec<PathBuf>,
    former_ids: Vec<ThreadId>,
}

#[cfg(feature = "workspace")]
fn collect_removed_thread_sessions(
    group: &BotGroupRecord,
    removed: BotGroupThread,
) -> RemovedThreadSessions {
    let mut retained: HashSet<ThreadId> = HashSet::new();
    for member in &group.members {
        retained.insert(member.session_id.clone());
    }
    retained.extend(group.former_session_ids.iter().cloned());
    for thread in &group.threads {
        for member in &thread.members {
            retained.insert(member.session_id.clone());
        }
        retained.extend(thread.former_session_ids.iter().cloned());
    }

    let mut seen = HashSet::new();
    let mut session_ids = Vec::new();
    let mut member_paths = Vec::new();
    for member in removed.members {
        if retained.contains(&member.session_id) {
            continue;
        }
        if seen.insert(member.session_id.clone()) {
            session_ids.push(member.session_id);
        }
        member_paths.push(PathBuf::from(member.session_path));
    }
    let mut former_ids = Vec::new();
    for id in removed.former_session_ids {
        if retained.contains(&id) {
            continue;
        }
        if seen.insert(id.clone()) {
            session_ids.push(id.clone());
            former_ids.push(id);
        }
    }
    RemovedThreadSessions {
        session_ids,
        member_paths,
        former_ids,
    }
}

#[cfg(feature = "workspace")]
fn find_session_paths_by_id(home: &Path, ids: &[ThreadId]) -> Vec<PathBuf> {
    let valid_names: Vec<String> = ids
        .iter()
        .filter(|id| crate::loopback::validate_session_filename_id(&id.0).is_ok())
        .map(|id| format!("{}.jsonl", id.0))
        .collect();
    if valid_names.is_empty() {
        return Vec::new();
    }
    let sessions_root = home.join("sessions");
    let Ok(entries) = std::fs::read_dir(&sessions_root) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for entry in entries.flatten() {
        let dir = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&dir) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_dir() {
            continue;
        }
        for name in &valid_names {
            let candidate = dir.join(name);
            if std::fs::symlink_metadata(&candidate).is_ok() {
                found.push(candidate);
            }
        }
    }
    found
}

#[cfg(feature = "workspace")]
fn remove_session_visuals_dir(home: &Path, session_path: &Path) -> Result<(), String> {
    if session_path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
        return Ok(());
    }
    let sessions_root = home.join("sessions");
    let canonical_root =
        std::fs::canonicalize(&sessions_root).unwrap_or_else(|_| sessions_root.clone());
    let Some(group_dir) = session_path.parent() else {
        return Ok(());
    };
    let matches_root = group_dir
        .parent()
        .is_some_and(|parent| parent == sessions_root || parent == canonical_root);
    if !matches_root {
        return Ok(());
    }
    let visuals_root = session_path.with_extension("");
    match std::fs::symlink_metadata(&visuals_root) {
        Ok(meta) if !meta.file_type().is_symlink() && meta.is_dir() => {
            std::fs::remove_dir_all(&visuals_root)
                .map_err(|e| format!("{}: {e}", visuals_root.display()))
        }
        Ok(_) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(format!("{}: {err}", visuals_root.display())),
    }
}

#[cfg(feature = "workspace")]
async fn trash_removed_thread_sessions(
    home: PathBuf,
    known_paths: Vec<PathBuf>,
    unresolved_ids: Vec<ThreadId>,
) -> Result<(), rpc::Error> {
    blocking(move |cancel| {
        let mut paths = known_paths;
        paths.extend(find_session_paths_by_id(&home, &unresolved_ids));
        let mut seen = HashSet::new();
        let mut first_error: Option<String> = None;
        for path in paths {
            if !seen.insert(path.clone()) {
                continue;
            }
            let result: Result<(), String> = match std::fs::symlink_metadata(&path) {
                Ok(_) => {
                    move_session_to_trash(&home, &path, cancel)?;
                    remove_session_visuals_dir(&home, &path)
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    let meta = path.with_extension("meta.json");
                    if std::fs::symlink_metadata(&meta)
                        .is_ok_and(|m| !m.file_type().is_symlink() && m.is_file())
                    {
                        let _ = std::fs::remove_file(&meta);
                    }
                    remove_session_visuals_dir(&home, &path)
                }
                Err(err) => Err(format!("{}: {err}", path.display())),
            };
            if let Err(err) = result {
                eprintln!(
                    "chui app-server: failed to delete group thread session {}: {err}",
                    path.display()
                );
                if first_error.is_none() {
                    first_error = Some(err);
                }
            }
        }
        match first_error {
            Some(err) => Err(err),
            None => Ok(()),
        }
    })
    .await
}

#[cfg(feature = "workspace")]
async fn delete_thread(server: &Arc<Server>, params: Value) -> Reply {
    let params: BotGroupDeleteThreadParams = parse(params)?;
    let group_mutex = server.bot_groups.group_mutex(&params.group_id);
    let _group_guard = group_mutex.lock().await;
    let group_id = params.group_id.clone();
    let thread_id = params.thread_id.clone();
    let thread_id_emit = params.thread_id.clone();
    let ((mut updated, removed), all_bots) = run_group_op(server, move |groups, bots| {
        let all_bots = bots.list()?;
        let (updated, removed) = groups.mutate(&group_id, None, true, |group, _| {
            let pos = group
                .threads
                .iter()
                .position(|t| t.id == thread_id)
                .ok_or_else(|| BotError::invalid(format!("群子话题 {thread_id} 不存在")))?;
            let removed = group.threads.remove(pos);
            Ok(collect_removed_thread_sessions(group, removed))
        })?;
        groups.remove_thread_log(&updated.path, &params.thread_id)?;
        Ok(((updated, removed), all_bots))
    })
    .await?;
    server
        .bot_groups
        .stop_sessions(&updated.id, &removed.session_ids)
        .await;
    let mut known_paths = removed.member_paths;
    let mut unresolved_ids = Vec::new();
    for id in removed.former_ids {
        if let Ok(live) = server.live(&id) {
            known_paths.push(live.path.clone());
        } else {
            unresolved_ids.push(id);
        }
    }
    for session_id in &removed.session_ids {
        server.force_close(session_id).await;
    }
    let trash_result =
        trash_removed_thread_sessions(server.home.clone(), known_paths, unresolved_ids).await;
    server
        .bot_groups
        .clear_thread_stop_generations(&params.group_id, &thread_id_emit);
    enrich_group_live_state(server, &mut updated, &all_bots);
    emit_group_event(
        server,
        &updated.id,
        Some(&thread_id_emit),
        BotGroupEventKind::GroupUpdated {
            group: Box::new(updated.clone()),
        },
    );
    let _ = broadcast_groups_changed(server).await?;
    server.notify("sessions/changed", Value::Null);
    trash_result?;
    value(updated)
}

#[cfg(feature = "workspace")]
async fn rename_thread(server: &Arc<Server>, params: Value) -> Reply {
    let params: BotGroupRenameThreadParams = parse(params)?;
    let group_mutex = server.bot_groups.group_mutex(&params.group_id);
    let _group_guard = group_mutex.lock().await;
    let group_id = params.group_id.clone();
    let thread_id = params.thread_id.clone();
    let next_title = params
        .title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let (mut updated, all_bots) = run_group_op(server, move |groups, bots| {
        let all_bots = bots.list()?;
        let (updated, ()) = groups.mutate(&group_id, None, true, |group, _| {
            let thread = group
                .threads
                .iter_mut()
                .find(|t| t.id == thread_id)
                .ok_or_else(|| BotError::invalid(format!("群子话题 {thread_id} 不存在")))?;
            thread.title = next_title;
            thread.updated_at = tiechui_session::now_ms().max(thread.updated_at);
            Ok(())
        })?;
        Ok((updated, all_bots))
    })
    .await?;
    enrich_group_live_state(server, &mut updated, &all_bots);
    emit_group_event(
        server,
        &updated.id,
        Some(&params.thread_id),
        BotGroupEventKind::GroupUpdated {
            group: Box::new(updated.clone()),
        },
    );
    let _ = broadcast_groups_changed(server).await?;
    value(updated)
}

#[cfg(feature = "workspace")]
fn extract_input_text(content: &[InputContent]) -> (String, bool) {
    let mut parts = Vec::new();
    let mut has_image = false;
    for part in content {
        match part {
            InputContent::Text { text } if !text.trim().is_empty() => parts.push(text.as_str()),
            InputContent::Image { .. } => has_image = true,
            _ => {}
        }
    }
    (parts.join("\n"), has_image)
}

#[cfg(feature = "workspace")]
fn summarize_latest_text(text: &str, has_image: bool) -> String {
    let body = bot_group_message_body(text);
    let one_line = body
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    if one_line.is_empty() {
        return if body.len() != text.len() {
            "[粘贴文本]".into()
        } else if has_image {
            "[图片]".into()
        } else {
            String::new()
        };
    }
    let chars: Vec<char> = one_line.chars().collect();
    if chars.len() > LATEST_PREVIEW_MAX_CHARS {
        let head: String = chars[..LATEST_PREVIEW_MAX_CHARS].iter().collect();
        format!("{head}…")
    } else {
        one_line.to_owned()
    }
}

#[cfg(feature = "workspace")]
fn room_members_slice<'a>(
    group: &'a BotGroupRecord,
    thread_id: Option<&str>,
) -> BotResult<&'a [BotGroupMember]> {
    let Some(tid) = thread_id else {
        return Ok(&group.members);
    };
    group
        .threads
        .iter()
        .find(|t| t.id == tid)
        .map(|t| t.members.as_slice())
        .ok_or_else(|| BotError::invalid(format!("群子话题 {tid} 不存在")))
}

#[cfg(feature = "workspace")]
fn room_released_seats<'a>(
    group: &'a BotGroupRecord,
    thread_id: Option<&str>,
) -> &'a [BotGroupReleasedSeat] {
    match thread_id {
        None => &group.released_seats,
        Some(id) => group
            .threads
            .iter()
            .find(|t| t.id == id)
            .map_or(&[], |t| t.released_seats.as_slice()),
    }
}

#[cfg(feature = "workspace")]
struct RoomMembership<'a> {
    members: &'a mut Vec<BotGroupMember>,
    former: &'a mut Vec<ThreadId>,
    released: &'a mut Vec<BotGroupReleasedSeat>,
}

#[cfg(feature = "workspace")]
fn room_membership_mut<'a>(
    group: &'a mut BotGroupRecord,
    thread_id: Option<&str>,
) -> BotResult<RoomMembership<'a>> {
    let Some(tid) = thread_id else {
        return Ok(RoomMembership {
            members: &mut group.members,
            former: &mut group.former_session_ids,
            released: &mut group.released_seats,
        });
    };
    group
        .threads
        .iter_mut()
        .find(|t| t.id == tid)
        .map(|t| RoomMembership {
            members: &mut t.members,
            former: &mut t.former_session_ids,
            released: &mut t.released_seats,
        })
        .ok_or_else(|| BotError::invalid(format!("群子话题 {tid} 不存在")))
}

#[cfg(feature = "workspace")]
fn set_turn_seat(turn: &mut BotGroupTurn, seat: SeatProfile) {
    turn.seat_name = seat.name;
    turn.avatar = seat.avatar;
    turn.runtime = seat.runtime;
    turn.model = seat.model;
}

#[cfg(feature = "workspace")]
fn build_queued_turn(
    engine: &BotGroupEngine,
    group: &BotGroupRecord,
    member: &BotGroupMember,
    seat: &SeatProfile,
    snapshot_seq: u64,
) -> BotGroupTurn {
    let seat = seat
        .clone()
        .with_model_override(group.model_overrides.get(&member.seat_id));
    BotGroupTurn {
        operation_id: engine.mint_id("op"),
        seat_id: member.seat_id.clone(),
        seat_name: seat.name,
        avatar: seat.avatar,
        runtime: seat.runtime,
        model: seat.model,
        session_id: member.session_id.clone(),
        session_path: member.session_path.clone(),
        session_turn_id: None,
        submission_id: None,
        status: BotGroupTurnStatus::Queued,
        queue_reason: None,
        seq: None,
        refs: Vec::new(),
        ref_spans: Vec::new(),
        reply: None,
        error: None,
        handed_off: Vec::new(),
        revoked: false,
        snapshot_event_seq: snapshot_seq,
        completed_event_seq: None,
        completed_at: None,
        frozen_turn: None,
        mention_spans: Vec::new(),
        handoff: None,
    }
}

#[cfg(feature = "workspace")]
fn room_audience(
    text: &str,
    group: &BotGroupRecord,
    members: &[BotGroupMember],
    profiles: &SeatProfiles,
) -> BotGroupAudiencePreview {
    let named = named_members(members, profiles);
    resolve_user_audience(text, &group.reply_mode, &named, |id| profiles[id].paused)
}

#[cfg(feature = "workspace")]
fn validate_audience(
    preview: &BotGroupAudiencePreview,
    expected_wake: Option<&[String]>,
) -> Result<(), rpc::Error> {
    let (code, message) = if preview.status == BotGroupAudienceStatus::Invalid {
        (BOT_GROUP_MENTION_INVALID_CODE, "BOT_GROUP_MENTION_INVALID")
    } else if let Some(expected) = expected_wake
        && expected.iter().collect::<HashSet<_>>() != preview.wake.iter().collect::<HashSet<_>>()
    {
        (
            BOT_GROUP_AUDIENCE_CHANGED_CODE,
            "BOT_GROUP_AUDIENCE_CHANGED",
        )
    } else {
        return Ok(());
    };
    Err(rpc::Error {
        code,
        message: message.into(),
        data: Some(value(preview)?),
    })
}

#[cfg(feature = "workspace")]
enum GroupSend {
    Appended(BotGroupMessage, Vec<QueuedTurnJob>),
    Replay(BotGroupMessage),
    Rejected(rpc::Error),
}

#[cfg(feature = "workspace")]
fn prepare_send_in_group(
    server: &Server,
    group: &mut BotGroupRecord,
    all_bots: &[BotRecord],
    params: BotGroupSendParams,
) -> BotResult<GroupSend> {
    let thread_id = params.thread_id.as_deref();
    let existing = read_group_room_messages(&group.path, thread_id, |row| {
        room::request_context(server, row)
    })?;
    if let Some(msg_id) = params.message_id.as_deref()
        && let Some(found) = existing.iter().find(|m| m.id == msg_id)
    {
        return Ok(GroupSend::Replay(found.clone()));
    }
    if let Err(err) = super::bots::require_bots_enabled(server) {
        return Ok(GroupSend::Rejected(err));
    }
    let (text, has_image) = extract_input_text(&params.content);
    if text.trim().is_empty() && !has_image {
        return Err(BotError::invalid("群聊消息不能为空"));
    }
    let members = room_members_slice(group, thread_id)?.to_vec();
    let profiles = room_profiles(&members, all_bots);
    let audience = room_audience(&text, group, &members, &profiles);
    if let Err(err) = validate_audience(&audience, params.expected_wake.as_deref()) {
        return Ok(GroupSend::Rejected(err));
    }
    let wake = audience.wake;
    let content = match super::media::normalize_blocking(params.content, &server.shutdown) {
        Ok(content) => content,
        Err(err) => return Ok(GroupSend::Rejected(err)),
    };
    let engine = &server.bot_groups;
    let next_seq = next_group_seq(&existing)?;
    group.event_seq = group.event_seq.saturating_add(1);
    let msg_event_seq = group.event_seq;
    let msg_id = params
        .message_id
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| engine.mint_id("gm"));

    let mut turns = Vec::with_capacity(wake.len());
    for target_seat_id in wake {
        let member = members
            .iter()
            .find(|m| m.seat_id == target_seat_id)
            .ok_or_else(|| BotError::invalid("群聊成员已移出"))?;
        let seat = profiles
            .get(target_seat_id.as_str())
            .filter(|seat| !seat.paused)
            .ok_or_else(|| BotError::invalid("群聊成员不存在或已暂停"))?;
        let turn = build_queued_turn(engine, group, member, seat, msg_event_seq);
        turns.push(turn);
    }

    let now = tiechui_session::now_ms();
    let message = BotGroupMessage {
        id: msg_id,
        group_id: group.id.clone(),
        thread_id: params.thread_id.clone(),
        seq: next_seq,
        event_seq: msg_event_seq,
        author: BotGroupAuthor::User,
        content,
        text: text.clone(),
        refs: resolve_group_refs(&existing, &text, &[]),
        intent: None,
        to: None,
        ref_spans: Vec::new(),
        request_view: None,
        created_at: now,
        root_message_id: None,
        root_seq: None,
        handoff_from: None,
        notice: None,
        request_stop: None,
        worktree_session_ids: vec![],
        turns,
        mention_spans: Vec::new(),
    };
    append_group_message_snapshot(&group.path, thread_id, &message)?;
    update_room_latest_and_title(group, thread_id, None, &text, has_image, now);
    let jobs = message
        .turns
        .iter()
        .map(|t| QueuedTurnJob::from_turn(&message, t))
        .collect();
    Ok(GroupSend::Appended(message, jobs))
}

#[cfg(feature = "workspace")]
fn update_room_latest_and_title(
    group: &mut BotGroupRecord,
    thread_id: Option<&str>,
    author_name: Option<String>,
    text: &str,
    has_image: bool,
    at: u64,
) {
    let preview = summarize_latest_text(text, has_image);
    let latest = BotGroupLatest {
        author_name,
        text: preview.clone(),
        at,
    };
    group.latest = Some(latest.clone());
    if let Some(tid) = thread_id
        && let Some(thread) = group.threads.iter_mut().find(|t| t.id == tid)
    {
        if thread.title.is_none() && !preview.is_empty() && preview != "[图片]" {
            let title_chars: Vec<char> = preview.chars().collect();
            let auto_title: String = title_chars
                .iter()
                .take(AUTO_THREAD_TITLE_MAX_CHARS)
                .collect();
            thread.title = Some(auto_title);
        }
        thread.latest = Some(latest);
        thread.updated_at = at.max(thread.updated_at);
    }
}

#[cfg(feature = "workspace")]
async fn send(server: &Arc<Server>, params: Value) -> Reply {
    let params = parse(params)?;
    value(enqueue_root_message(server, params).await?)
}

#[cfg(feature = "workspace")]
fn has_wake_member(
    groups: &BotGroupRegistry,
    group_id: &str,
    thread_id: Option<&str>,
    seat_id: &str,
) -> BotResult<bool> {
    let groups = groups.list()?;
    Ok(groups
        .iter()
        .find(|group| group.id == group_id)
        .and_then(|group| room_members_slice(group, thread_id).ok())
        .is_some_and(|members| members.iter().any(|member| member.seat_id == seat_id)))
}

#[cfg(feature = "workspace")]
async fn enqueue_root_message(
    server: &Arc<Server>,
    params: BotGroupSendParams,
) -> Result<BotGroupSendResult, rpc::Error> {
    let group_mutex = server.bot_groups.group_mutex(&params.group_id);
    let _group_guard = group_mutex.lock().await;
    let sender = server.clone();
    let group_id = params.group_id.clone();
    let thread_id = params.thread_id.clone();
    let ((mut updated, outcome), all_bots) = run_group_op(server, move |groups, bots| {
        let all_bots = bots.list_cached()?;
        let result = groups.mutate_single_when(
            &group_id,
            None,
            false,
            |group| prepare_send_in_group(&sender, group, &all_bots, params),
            |outcome| matches!(outcome, GroupSend::Appended(..)),
        )?;
        Ok((result, all_bots))
    })
    .await?;
    let (message, jobs) = match outcome {
        GroupSend::Rejected(err) => return Err(err),
        GroupSend::Replay(mut message) => {
            enrich_group_live_state(server, &mut updated, &all_bots);
            server
                .bot_groups
                .mark_queued(&updated.id, std::slice::from_mut(&mut message));
            compute_group_ref_spans(&mut message);
            enrich_message_mentions(&updated, thread_id.as_deref(), &all_bots, &mut message);
            return Ok(BotGroupSendResult {
                group: updated,
                message,
            });
        }
        GroupSend::Appended(message, jobs) => (message, jobs),
    };
    server.bot_groups.schedule(&updated, jobs, &[]);
    enrich_group_live_state(server, &mut updated, &all_bots);
    let message = emit_message_upserted(
        server,
        thread_id.as_deref(),
        updated.clone(),
        message,
        &all_bots,
    );
    let _ = broadcast_groups_changed(server).await?;
    Ok(BotGroupSendResult {
        group: updated,
        message,
    })
}

#[cfg(feature = "workspace")]
fn advance_stopped_seq_for_members(
    members: &mut [BotGroupMember],
    seat_id_filter: Option<&str>,
    cutoff_seq: u64,
) -> (Vec<ThreadId>, Vec<String>) {
    let mut target_sessions = Vec::new();
    let mut stopped_bots = Vec::new();
    for member in members.iter_mut() {
        if seat_id_filter.is_none_or(|target| target == member.seat_id) {
            member.stopped_through_seq = member.stopped_through_seq.max(cutoff_seq);
            target_sessions.push(member.session_id.clone());
            stopped_bots.push(member.seat_id.clone());
        }
    }
    (target_sessions, stopped_bots)
}

#[cfg(feature = "workspace")]
fn interrupt_pending_turns(msg: &mut BotGroupMessage, seat_id_filter: Option<&str>) -> bool {
    let mut touched = false;
    let now = tiechui_session::now_ms();
    for turn in &mut msg.turns {
        if seat_id_filter.is_none_or(|target| target == turn.seat_id)
            && matches!(
                turn.status,
                BotGroupTurnStatus::Queued
                    | BotGroupTurnStatus::Held
                    | BotGroupTurnStatus::Running
                    | BotGroupTurnStatus::Waiting
            )
        {
            turn.status = BotGroupTurnStatus::Interrupted;
            turn.completed_at = Some(now);
            touched = true;
        }
    }
    touched
}

#[cfg(feature = "workspace")]
async fn interrupt_live_sessions(server: &Server, target_sessions: Vec<ThreadId>) {
    for session_id in target_sessions {
        if let Ok(live) = server.live(&session_id)
            && let Some(turn_id) = super::bot_sessions::active_turn_id(&live)
        {
            let _ = server.submit(&session_id, Op::Interrupt { turn_id }).await;
        }
    }
}

#[cfg(feature = "workspace")]
async fn delete_group(server: &Arc<Server>, params: Value) -> Reply {
    let params: BotGroupDeleteParams = parse(params)?;
    let group_mutex = server.bot_groups.group_mutex(&params.group_id);
    let _group_guard = group_mutex.lock().await;
    let group_id = params.group_id.clone();
    let existing = run_group_op(server, move |groups, _| groups.get(&group_id)).await?;
    let mut sessions_to_close: Vec<ThreadId> =
        existing.members.into_iter().map(|m| m.session_id).collect();
    sessions_to_close.extend(existing.former_session_ids);
    for thread in existing.threads {
        sessions_to_close.extend(thread.members.into_iter().map(|m| m.session_id));
        sessions_to_close.extend(thread.former_session_ids);
    }
    for session_id in sessions_to_close {
        server.force_close(&session_id).await;
    }

    let del_id = params.group_id.clone();
    let deleted = run_group_op(server, move |groups, _| groups.delete(&del_id)).await?;
    server
        .bot_groups
        .update_queue(&params.group_id, |queue| queue.pending.clear());
    lock(&server.bot_groups.group_locks).remove(&params.group_id);
    server
        .bot_groups
        .clear_group_stop_generations(&params.group_id);
    emit_group_event(
        server,
        &params.group_id,
        None,
        BotGroupEventKind::GroupDeleted {
            group_id: params.group_id.clone(),
        },
    );
    let _ = broadcast_groups_changed(server).await?;
    value(deleted)
}

#[cfg(feature = "workspace")]
async fn run_member_job(server: Arc<Server>, job: QueuedTurnJob) {
    let engine = &server.bot_groups;
    execute_queued_turn(&server, engine, &job).await;
    engine.update_queue(&job.group_id, |queue| queue.finish(&job.session_id));
    let _ = broadcast_groups_changed(&server).await;
}

#[cfg(feature = "workspace")]
struct PreparedTurnExecution {
    seat: SeatProfile,
    session_path: PathBuf,
    snapshot_seq: u64,
    content: Vec<InputContent>,
}

#[cfg(feature = "workspace")]
enum PreflightOutcome {
    Ready(Box<PreparedTurnExecution>),
    Aborted(Option<(BotGroupTurnStatus, Option<String>)>),
}

#[cfg(feature = "workspace")]
fn room_session_title(group: &BotGroupRecord, thread_id: Option<&str>) -> String {
    match thread_id.and_then(|id| group.threads.iter().find(|t| t.id == id)) {
        Some(thread) => format!(
            "群聊：{} / {}",
            group.name,
            thread.title.as_deref().unwrap_or("子话题")
        ),
        None => format!("群聊：{}", group.name),
    }
}

#[cfg(feature = "workspace")]
fn build_turn_prompt_content(
    group_now: &BotGroupRecord,
    room_msgs: &[BotGroupMessage],
    trigger_msg: &BotGroupMessage,
    seat: &SeatProfile,
    member: &BotGroupMember,
    job: &QueuedTurnJob,
) -> Vec<InputContent> {
    let root_msg = trigger_msg
        .root_message_id
        .as_deref()
        .and_then(|rid| room_msgs.iter().find(|m| m.id == rid))
        .unwrap_or(trigger_msg);
    let thread_title = job
        .thread_id
        .as_deref()
        .and_then(|tid| group_now.threads.iter().find(|t| t.id == tid))
        .and_then(|t| t.title.as_deref());
    let prompt = build_member_turn_prompt(&MemberTurnPromptInput {
        group_name: &group_now.name,
        thread_title,
        seat_id: &member.seat_id,
        seat_name: &seat.name,
        cursor_event_seq: member.cursor_event_seq,
        room_messages: room_msgs,
        trigger_message: trigger_msg,
    });
    let mut content = vec![InputContent::Text { text: prompt }];
    for part in &root_msg.content {
        if matches!(part, InputContent::Image { .. }) {
            content.push(part.clone());
        }
    }
    content
}

#[cfg(feature = "workspace")]
fn preflight_turn_job(
    engine: &BotGroupEngine,
    groups: &BotGroupRegistry,
    bots: &tiechui_workspace::BotRegistry,
    job: &QueuedTurnJob,
) -> BotResult<PreflightOutcome> {
    let all_bots = bots.list()?;
    let Ok(group_now) = groups.get(&job.group_id) else {
        return Ok(PreflightOutcome::Aborted(None));
    };
    let room_msgs = read_group_room_messages(&group_now.path, job.thread_id.as_deref(), |_| {
        BotGroupRequestContext::Turn
    })?;
    let Some(trigger_msg) = room_msgs.iter().find(|m| m.id == job.message_id) else {
        return Ok(PreflightOutcome::Aborted(None));
    };
    if !trigger_msg.turns.iter().any(|t| {
        t.operation_id == job.operation_id && t.snapshot_event_seq == job.turn_snapshot_seq
    }) {
        return Ok(PreflightOutcome::Aborted(None));
    }
    let Ok(members) = room_members_slice(&group_now, job.thread_id.as_deref()) else {
        return Ok(PreflightOutcome::Aborted(None));
    };
    let active_member = job.member_in(members);
    let Some(member) = active_member.filter(|m| !is_member_stopped_for_job(engine, m, job)) else {
        return Ok(PreflightOutcome::Aborted(Some((
            BotGroupTurnStatus::Interrupted,
            None,
        ))));
    };
    let Some(seat) = SeatProfile::resolve(member, &all_bots).filter(|s| !s.paused) else {
        return Ok(PreflightOutcome::Aborted(Some((
            BotGroupTurnStatus::Failed,
            Some("Bot 已被移除或暂停".into()),
        ))));
    };
    let seat = seat.with_model_override(group_now.model_overrides.get(&member.seat_id));
    let content =
        build_turn_prompt_content(&group_now, &room_msgs, trigger_msg, &seat, member, job);
    Ok(PreflightOutcome::Ready(Box::new(PreparedTurnExecution {
        seat,
        session_path: PathBuf::from(&member.session_path),
        snapshot_seq: group_now.event_seq,
        content,
    })))
}

#[cfg(feature = "workspace")]
async fn prepare_queued_turn(
    server: &Arc<Server>,
    engine: &Arc<BotGroupEngine>,
    job: &QueuedTurnJob,
) -> Option<PreparedTurnExecution> {
    let preflight = {
        let group_mutex = engine.group_mutex(&job.group_id);
        let _guard = group_mutex.lock().await;
        let engine_clone = engine.clone();
        let job_clone = job.clone();
        run_group_op(server, move |groups, bots| {
            preflight_turn_job(&engine_clone, groups, bots, &job_clone)
        })
        .await
    };
    match preflight {
        Ok(PreflightOutcome::Ready(p)) => Some(*p),
        Ok(PreflightOutcome::Aborted(Some((status, error)))) => {
            room::end_job(server, job, status, error, None).await;
            None
        }
        _ => None,
    }
}

#[cfg(feature = "workspace")]
async fn lock_queued_turn_for_submission(
    server: &Arc<Server>,
    engine: &BotGroupEngine,
    job: &QueuedTurnJob,
    thread_id: &ThreadId,
    seat: &SeatProfile,
) -> Option<tokio::sync::OwnedMutexGuard<()>> {
    let guard = engine.group_mutex(&job.group_id).lock_owned().await;
    let member = match job_member_now(server, job).await {
        Ok(Some(member)) => member,
        missing => {
            server.force_close(thread_id).await;
            drop(guard);
            if let Err(err) = missing {
                room::end_job(
                    server,
                    job,
                    BotGroupTurnStatus::Failed,
                    Some(err.message),
                    Some(seat.clone()),
                )
                .await;
            }
            return None;
        }
    };
    if is_member_stopped_for_job(engine, &member, job) {
        drop(guard);
        room::end_job(server, job, BotGroupTurnStatus::Interrupted, None, None).await;
        return None;
    }
    if let Some(queue) = lock(&engine.queues).get_mut(&job.group_id)
        && queue.workers.len() > queue.limit
    {
        queue.pending.push_front(job.clone());
        return None;
    }
    Some(guard)
}

#[cfg(feature = "workspace")]
async fn execute_queued_turn(
    server: &Arc<Server>,
    engine: &Arc<BotGroupEngine>,
    job: &QueuedTurnJob,
) {
    let Some(prepared) = prepare_queued_turn(server, engine, job).await else {
        return;
    };
    let (thread_id, live, handoff) = match server
        .open_bot_group_session(prepared.session_path, &prepared.seat, &engine.shutdown)
        .await
    {
        Ok(opened) => opened,
        Err(err) => {
            if !server.shutdown.is_cancelled() {
                room::end_job(
                    server,
                    job,
                    BotGroupTurnStatus::Failed,
                    Some(err.message),
                    Some(prepared.seat),
                )
                .await;
            }
            return;
        }
    };
    super::wait_live_not_busy(&live, &engine.shutdown).await;
    if engine.shutdown.is_cancelled() {
        return;
    }
    let Some(guard) =
        lock_queued_turn_for_submission(server, engine, job, &thread_id, &prepared.seat).await
    else {
        return;
    };
    let before_turn_ids: HashSet<TurnId> = {
        let events = lock(&live.projection).snapshot();
        super::bot_sessions::fold_snapshot_turns(&events)
            .into_iter()
            .map(|t| t.id)
            .collect()
    };
    let op = Op::UserInput {
        content: prepared.content,
        delivery: InputDelivery::FollowUp,
        client_id: None,
    };
    lock(&engine.active).insert(
        thread_id.clone(),
        room::ActiveTurn::new(job.clone(), before_turn_ids.clone()),
    );
    let submitted = server.send_submission(&thread_id, &live, op, false).await;
    drop(guard);
    let submission_id = match submitted {
        Ok(sub_id) => sub_id,
        Err(err) => {
            lock(&engine.active).remove(&thread_id);
            room::end_job(
                server,
                job,
                BotGroupTurnStatus::Failed,
                Some(err.message),
                Some(prepared.seat),
            )
            .await;
            return;
        }
    };
    room::update_in_progress(server, job, move |turn| {
        turn.status = BotGroupTurnStatus::Running;
        turn.submission_id = Some(submission_id);
        turn.handoff = handoff;
        set_turn_seat(turn, prepared.seat);
    })
    .await;
    engine.update_queue(&job.group_id, |queue| queue.starting = None);
    let obs_ctx = TurnObserverCtx {
        server,
        engine,
        job,
        session_id: &thread_id,
        live: &live,
        before_turn_ids: &before_turn_ids,
    };
    let finished = observe_member_turn_to_completion(&obs_ctx).await;
    if let Some(turn) = finished {
        room::finish_turn(server, job, &live, turn, prepared.snapshot_seq).await;
    } else {
        lock(&engine.active).remove(&thread_id);
        if !engine.shutdown.is_cancelled() {
            room::end_job(server, job, BotGroupTurnStatus::Interrupted, None, None).await;
        }
    }
}

#[cfg(feature = "workspace")]
async fn job_member_now(
    server: &Server,
    job: &QueuedTurnJob,
) -> Result<Option<BotGroupMember>, rpc::Error> {
    let job = job.clone();
    run_group_op(server, move |groups, _| {
        let group = groups.get(&job.group_id)?;
        let members = room_members_slice(&group, job.thread_id.as_deref())?;
        Ok(job.member_in(members).cloned())
    })
    .await
}

#[cfg(feature = "workspace")]
async fn is_job_stopped_now(server: &Server, job: &QueuedTurnJob) -> bool {
    match job_member_now(server, job).await {
        Ok(Some(member)) => is_member_stopped_for_job(&server.bot_groups, &member, job),
        _ => true,
    }
}

#[cfg(feature = "workspace")]
struct TurnObserverCtx<'a> {
    server: &'a Arc<Server>,
    engine: &'a Arc<BotGroupEngine>,
    job: &'a QueuedTurnJob,
    session_id: &'a ThreadId,
    live: &'a Arc<Live>,
    before_turn_ids: &'a HashSet<TurnId>,
}

#[cfg(feature = "workspace")]
struct TurnObserverState {
    tracked_turn_id: Option<TurnId>,
    last_reported_status: BotGroupTurnStatus,
    interrupt_sent: bool,
}

#[cfg(feature = "workspace")]
fn select_observed_turn(
    live: &Live,
    tracked_turn_id: Option<&TurnId>,
    before_turn_ids: &HashSet<TurnId>,
) -> (LiveState, Option<Turn>) {
    let proj = lock(&live.projection);
    let state = proj.state();
    let turns = super::bot_sessions::fold_snapshot_turns(&proj.snapshot());
    let matched = match tracked_turn_id {
        Some(tid) => turns.into_iter().find(|t| &t.id == tid),
        None => turns.into_iter().find(|t| !before_turn_ids.contains(&t.id)),
    };
    (state, matched)
}

#[cfg(feature = "workspace")]
async fn handle_in_progress_observed_turn(
    ctx: &TurnObserverCtx<'_>,
    state: &mut TurnObserverState,
    proj_state: LiveState,
    turn_id: TurnId,
) {
    let tid_changed = state.tracked_turn_id.as_ref() != Some(&turn_id);
    state.tracked_turn_id = Some(turn_id.clone());
    let desired = if proj_state == LiveState::Waiting {
        BotGroupTurnStatus::Waiting
    } else {
        BotGroupTurnStatus::Running
    };
    if tid_changed || desired != state.last_reported_status {
        state.last_reported_status = desired;
        let id = turn_id.clone();
        room::update_in_progress(ctx.server, ctx.job, move |turn| {
            turn.session_turn_id = Some(id);
            turn.status = desired;
        })
        .await;
    }
    if !state.interrupt_sent && is_job_stopped_now(ctx.server, ctx.job).await {
        state.interrupt_sent = true;
        let _ = ctx
            .server
            .submit(ctx.session_id, Op::Interrupt { turn_id })
            .await;
    }
}

#[cfg(feature = "workspace")]
async fn observe_member_turn_to_completion(ctx: &TurnObserverCtx<'_>) -> Option<Turn> {
    let mut state = TurnObserverState {
        tracked_turn_id: None,
        last_reported_status: BotGroupTurnStatus::Running,
        interrupt_sent: false,
    };

    loop {
        let notified = ctx.live.applied.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();

        let (proj_state, matched_turn) = select_observed_turn(
            ctx.live,
            state.tracked_turn_id.as_ref(),
            ctx.before_turn_ids,
        );
        if let Some(turn) = matched_turn {
            if turn.status != TurnStatus::InProgress {
                return Some(turn);
            }
            handle_in_progress_observed_turn(ctx, &mut state, proj_state, turn.id).await;
        }
        if ctx.live.shutdown.is_cancelled() {
            return None;
        }
        tokio::select! {
            () = &mut notified => {}
            () = ctx.engine.shutdown.cancelled() => return None,
        }
    }
}

#[cfg(feature = "workspace")]
fn extract_assistant_reply_text(turn: &Turn) -> String {
    turn.items
        .iter()
        .filter_map(|item| match item {
            Item::Known(KnownItem::AssistantMessage { text, .. }) if !text.trim().is_empty() => {
                Some(text.as_str())
            }
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

#[cfg(feature = "workspace")]
fn classify_finished_turn(finished_turn: &Turn, reply_text: &str) -> BotGroupTurnStatus {
    if finished_turn.status == TurnStatus::Interrupted {
        BotGroupTurnStatus::Interrupted
    } else if finished_turn.status == TurnStatus::Failed {
        BotGroupTurnStatus::Failed
    } else if is_silent_reply(reply_text) {
        BotGroupTurnStatus::Silent
    } else {
        BotGroupTurnStatus::Completed
    }
}

#[cfg(feature = "workspace")]
fn resolve_allowed_handoffs(
    can_handoff: bool,
    reply_text: &str,
    speaker_seat_id: &str,
    eff_root_seq: u64,
    members_snapshot: &[BotGroupMember],
    profiles: &SeatProfiles,
) -> Vec<tiechui_workspace::ReplyHandoffTarget> {
    if !can_handoff {
        return Vec::new();
    }
    let named = named_members(members_snapshot, profiles);
    resolve_reply_handoffs(reply_text, speaker_seat_id, &named)
        .into_iter()
        .filter(|target| {
            !profiles[&target.seat_id].paused
                && members_snapshot
                    .iter()
                    .any(|m| m.seat_id == target.seat_id && m.stopped_through_seq < eff_root_seq)
        })
        .collect()
}

#[cfg(feature = "workspace")]
struct FinishedTurnPatch<'a> {
    operation_id: &'a str,
    turn_snapshot_seq: u64,
    finished_turn: Turn,
    final_status: BotGroupTurnStatus,
    reply_text: &'a str,
    handed_off: Vec<String>,
    completed_seq: u64,
}

#[cfg(feature = "workspace")]
fn apply_finished_turn_to_message(
    msg: &mut BotGroupMessage,
    patch: FinishedTurnPatch<'_>,
) -> Option<usize> {
    let FinishedTurnPatch {
        operation_id,
        turn_snapshot_seq,
        finished_turn,
        final_status,
        reply_text,
        handed_off,
        completed_seq,
    } = patch;
    let index = msg.turns.iter().position(|t| {
        !t.revoked && t.operation_id == operation_id && t.snapshot_event_seq == turn_snapshot_seq
    })?;
    let turn = &mut msg.turns[index];
    turn.session_turn_id = Some(finished_turn.id.clone());
    turn.status = final_status;
    turn.reply = (final_status == BotGroupTurnStatus::Completed).then(|| reply_text.to_owned());
    turn.error = (final_status == BotGroupTurnStatus::Failed)
        .then(|| finished_turn.error.clone())
        .flatten();
    turn.handed_off = handed_off;
    turn.completed_event_seq = Some(completed_seq);
    turn.completed_at = Some(tiechui_session::now_ms());
    turn.frozen_turn = Some(finished_turn);
    msg.event_seq = completed_seq;
    Some(index)
}

#[cfg(feature = "workspace")]
fn sync_member_cursor_and_room_latest(
    group: &mut BotGroupRecord,
    job: &QueuedTurnJob,
    final_status: BotGroupTurnStatus,
    snapshot_seq: u64,
    speaker_name: &str,
    reply_text: Option<&str>,
) -> BotResult<()> {
    let thread_id = job.thread_id.as_deref();
    if matches!(
        final_status,
        BotGroupTurnStatus::Completed | BotGroupTurnStatus::Silent
    ) && let Some(m) = room_membership_mut(group, thread_id)?
        .members
        .iter_mut()
        .find(|m| m.seat_id == job.seat_id && m.session_id == job.session_id)
    {
        m.cursor_event_seq = m.cursor_event_seq.max(snapshot_seq);
    }
    if final_status == BotGroupTurnStatus::Completed
        && let Some(reply_text) = reply_text.filter(|text| !text.trim().is_empty())
    {
        update_room_latest_and_title(
            group,
            thread_id,
            Some(speaker_name.to_owned()),
            reply_text,
            false,
            tiechui_session::now_ms(),
        );
    }
    Ok(())
}

#[cfg(feature = "workspace")]
fn is_member_stopped_for_job(
    engine: &BotGroupEngine,
    member: &BotGroupMember,
    job: &QueuedTurnJob,
) -> bool {
    if let Some(enqueued_gen) = job.retry_stop_gen {
        engine.stop_generation(&job.group_id, job.thread_id.as_deref(), &job.seat_id) > enqueued_gen
    } else {
        member.stopped_through_seq >= job.root_seq
    }
}

#[cfg(feature = "workspace")]
fn is_job_stopped_in_room(
    engine: &BotGroupEngine,
    members: &[BotGroupMember],
    job: &QueuedTurnJob,
) -> bool {
    job.member_in(members)
        .is_none_or(|m| is_member_stopped_for_job(engine, m, job))
}
