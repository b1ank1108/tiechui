#[cfg(feature = "workspace")]
use std::collections::{HashMap, HashSet};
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
    BOT_GROUP_AUDIENCE_CHANGED_CODE, BOT_GROUP_MAX_MEMBERS, BOT_GROUP_MENTION_INVALID_CODE,
    BOT_GROUP_MIN_MEMBERS, BotGroupAudiencePreview, BotGroupAudienceStatus, BotGroupAuthor,
    BotGroupCreateParams, BotGroupCreateThreadParams, BotGroupCreateThreadResult,
    BotGroupDeleteParams, BotGroupDeleteThreadParams, BotGroupEvent, BotGroupEventKind,
    BotGroupHandoffSource, BotGroupItemEvent, BotGroupLatest, BotGroupListParams, BotGroupMember,
    BotGroupMemberLive, BotGroupMentionSpan, BotGroupMessage, BotGroupPreviewAudienceParams,
    BotGroupReadParams, BotGroupReadResult, BotGroupRecord, BotGroupRenameThreadParams,
    BotGroupSendParams, BotGroupSendResult, BotGroupStopParams, BotGroupThread, BotGroupTurn,
    BotGroupTurnStatus, BotGroupUpdateParams, BotGroupWaitingMember, BotGroupsChanged, BotRecord,
    LiveState, validate_bot_group_name_str,
};
use tiechui_protocol::rpc;
#[cfg(feature = "workspace")]
use tiechui_protocol::{
    InputContent, InputDelivery, Item, KnownItem, Op, SubmissionId, ThreadId, Turn, TurnId,
    TurnStatus,
};
#[cfg(feature = "workspace")]
use tiechui_session::SessionStore;
#[cfg(feature = "workspace")]
use tiechui_workspace::{
    BotError, BotErrorKind, BotGroupNamedMember, BotGroupRegistry, BotResult,
    MemberTurnPromptInput, append_group_message_snapshot, bot_group_message_body,
    build_member_turn_prompt, compute_message_mention_spans, compute_turn_mention_spans,
    ensure_unique_group_name, freeze_member_turns_in_room, is_silent_reply,
    read_group_room_messages, read_group_room_page, resolve_reply_handoffs,
    resolve_updated_reply_mode, resolve_user_audience,
};
#[cfg(feature = "workspace")]
use tokio::sync::mpsc;
#[cfg(feature = "workspace")]
use tokio::task::JoinHandle;
#[cfg(feature = "workspace")]
use tokio_util::sync::CancellationToken;

#[cfg(feature = "workspace")]
use super::{Live, failure, internal, invalid, lock, parse, value};
use super::{Reply, Server};

#[cfg(feature = "workspace")]
const DEFAULT_PAGE_LIMIT: usize = 50;
#[cfg(feature = "workspace")]
const LATEST_PREVIEW_MAX_CHARS: usize = 120;
#[cfg(feature = "workspace")]
const AUTO_THREAD_TITLE_MAX_CHARS: usize = 40;
#[cfg(feature = "workspace")]
const MAX_HANDOFF_CHAIN_PER_ROOT: usize = 16;

pub(super) fn handles(method: &str) -> bool {
    matches!(
        method,
        "bots/groups/list"
            | "bots/groups/create"
            | "bots/groups/read"
            | "bots/groups/preview_audience"
            | "bots/groups/update"
            | "bots/groups/create_thread"
            | "bots/groups/delete_thread"
            | "bots/groups/rename_thread"
            | "bots/groups/send"
            | "bots/groups/stop"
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
        "bots/groups/delete" => Some(delete_group(server, params).await),
        _ => None,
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
            "bots/groups/create_thread" => create_thread(server, params).await,
            "bots/groups/delete_thread" => delete_thread(server, params).await,
            "bots/groups/rename_thread" => rename_thread(server, params).await,
            "bots/groups/send" => send(server, params).await,
            "bots/groups/stop" => stop(server, params).await,
            _ => Err(failure(-32601, format!("unknown method {method}"))),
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
    bot_id: String,
    session_id: ThreadId,
    mention_offset: Option<usize>,
}

#[cfg(feature = "workspace")]
struct WorkerSlot {
    tx: mpsc::UnboundedSender<QueuedTurnJob>,
    handle: JoinHandle<()>,
}

#[cfg(feature = "workspace")]
pub(super) struct BotGroupEngine {
    server: Weak<Server>,
    group_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    workers: Mutex<HashMap<ThreadId, WorkerSlot>>,
    inflight_sessions: Mutex<HashMap<ThreadId, usize>>,
    next_id: AtomicU64,
    shutdown: CancellationToken,
}

#[cfg(feature = "workspace")]
impl BotGroupEngine {
    pub(super) fn new(server: Weak<Server>) -> Arc<Self> {
        Arc::new(Self {
            server,
            group_locks: Mutex::default(),
            workers: Mutex::default(),
            inflight_sessions: Mutex::default(),
            next_id: AtomicU64::new(1),
            shutdown: CancellationToken::new(),
        })
    }

    pub(super) async fn shutdown(&self) {
        self.shutdown.cancel();
        let handles: Vec<JoinHandle<()>> = lock(&self.workers)
            .drain()
            .map(|(_, slot)| slot.handle)
            .collect();
        for handle in handles {
            handle.abort();
            let _ = handle.await;
        }
    }

    fn group_mutex(&self, group_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        lock(&self.group_locks)
            .entry(group_id.to_owned())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    fn mint_id(&self, prefix: &str) -> String {
        let seq = self.next_id.fetch_add(1, Ordering::Relaxed);
        format!("{prefix}-{}-{seq}", tiechui_session::now_ms())
    }

    fn enqueue_job(self: &Arc<Self>, job: QueuedTurnJob) {
        if self.shutdown.is_cancelled() {
            return;
        }
        *lock(&self.inflight_sessions)
            .entry(job.session_id.clone())
            .or_insert(0) += 1;
        let mut workers = lock(&self.workers);
        if let Some(slot) = workers.get(&job.session_id)
            && !slot.handle.is_finished()
            && slot.tx.send(job.clone()).is_ok()
        {
            return;
        }
        let Some(server) = self.server.upgrade() else {
            self.dec_inflight(&job.session_id);
            return;
        };
        let Some(rt) = server.runtime_handle() else {
            self.dec_inflight(&job.session_id);
            return;
        };
        let (tx, rx) = mpsc::unbounded_channel();
        let _ = tx.send(job.clone());
        let engine = self.clone();
        let session_id = job.session_id.clone();
        let handle = rt.spawn(async move {
            run_member_worker(engine, session_id, rx).await;
        });
        workers.insert(job.session_id, WorkerSlot { tx, handle });
    }

    fn dec_inflight(&self, session_id: &ThreadId) {
        let mut guard = lock(&self.inflight_sessions);
        if let Some(count) = guard.get_mut(session_id) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                guard.remove(session_id);
            }
        }
    }

    fn has_inflight(&self, session_id: &ThreadId) -> bool {
        lock(&self.inflight_sessions)
            .get(session_id)
            .copied()
            .unwrap_or(0)
            > 0
    }
}

#[cfg(feature = "workspace")]
fn map_bot_err(error: BotError) -> rpc::Error {
    match error.kind {
        BotErrorKind::InvalidInput | BotErrorKind::Conflict | BotErrorKind::VersionConflict => {
            invalid(error.message)
        }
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
    let bot_by_id: HashMap<&str, &BotRecord> = bots.iter().map(|b| (b.id.as_str(), b)).collect();
    let sessions = lock(&server.sessions);
    let mut waiting = Vec::new();
    let mut member_live = Vec::new();
    let main_status = compute_room_live_state(
        server,
        &sessions,
        &bot_by_id,
        None,
        &group.members,
        &mut waiting,
        &mut member_live,
    );
    let mut overall = main_status;
    for thread in &mut group.threads {
        let t_status = compute_room_live_state(
            server,
            &sessions,
            &bot_by_id,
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
    server: &Server,
    sessions: &HashMap<ThreadId, Arc<Live>>,
    bot_by_id: &HashMap<&str, &BotRecord>,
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
                let bot = bot_by_id.get(member.bot_id.as_str()).copied();
                waiting_out.push(BotGroupWaitingMember {
                    thread_id: thread_id.map(str::to_owned),
                    bot_id: member.bot_id.clone(),
                    bot_name: bot.map_or_else(|| member.bot_id.clone(), |b| b.name.clone()),
                    avatar: bot.and_then(|b| b.avatar.clone()),
                    session_id: member.session_id.clone(),
                    session_path: member.session_path.clone(),
                });
                Some(LiveState::Waiting)
            }
            Some(LiveState::Running) => Some(LiveState::Running),
            _ if server.bot_groups.has_inflight(&member.session_id) => Some(LiveState::Running),
            other => other,
        };
        if let Some(status) = effective {
            member_live.push(BotGroupMemberLive {
                thread_id: thread_id.map(str::to_owned),
                bot_id: member.bot_id.clone(),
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
async fn broadcast_groups_changed(server: &Arc<Server>) -> Result<Vec<BotGroupRecord>, rpc::Error> {
    let groups = load_enriched_groups(server).await?;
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
    let bot_by_id: HashMap<&str, &BotRecord> =
        all_bots.iter().map(|b| (b.id.as_str(), b)).collect();
    let members = room_members_slice(group, thread_id).unwrap_or(&group.members);
    let mut seen: HashSet<(String, String)> = HashSet::with_capacity(members.len());
    let mut named: Vec<BotGroupNamedMember> = Vec::with_capacity(members.len());
    let mut push_member = |bot_id: &str, name: &str| {
        if !name.is_empty() && seen.insert((bot_id.to_owned(), name.to_lowercase())) {
            named.push(BotGroupNamedMember {
                bot_id: bot_id.to_owned(),
                name: name.to_owned(),
            });
        }
    };
    for member in members {
        if let Some(bot) = bot_by_id.get(member.bot_id.as_str())
            && !bot.paused
        {
            push_member(&bot.id, &bot.name);
        }
    }
    if let BotGroupAuthor::Bot {
        bot_id, bot_name, ..
    } = &msg.author
    {
        push_member(bot_id, bot_name);
    }
    if let Some(handoff) = &msg.handoff_from {
        push_member(&handoff.bot_id, &handoff.bot_name);
        push_member(&handoff.target_bot_id, &handoff.target_bot_name);
    }
    for turn in &msg.turns {
        push_member(&turn.bot_id, &turn.bot_name);
        for target_id in &turn.handed_off {
            if let Some(bot) = bot_by_id.get(target_id.as_str()) {
                push_member(&bot.id, &bot.name);
            }
        }
    }
    named
}

#[cfg(feature = "workspace")]
pub(super) fn enrich_message_mentions(
    group: &BotGroupRecord,
    thread_id: Option<&str>,
    all_bots: &[BotRecord],
    msg: &mut BotGroupMessage,
) {
    let roster = build_mention_roster_for_message(group, thread_id, all_bots, msg);
    let woken_ids: HashSet<&str> = msg.turns.iter().map(|t| t.bot_id.as_str()).collect();
    let mut msg_spans = compute_message_mention_spans(msg, &roster);
    msg_spans.retain(|span| match span {
        BotGroupMentionSpan::All { .. } => {
            matches!(msg.author, BotGroupAuthor::User) && !woken_ids.is_empty()
        }
        BotGroupMentionSpan::Member { bot_id, .. } => woken_ids.contains(bot_id.as_str()),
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
            BotGroupMentionSpan::Member { bot_id, .. } => handed_off.contains(bot_id.as_str()),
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
fn validate_requested_member_ids(
    member_bot_ids: &[String],
    bots: &[BotRecord],
) -> BotResult<Vec<BotRecord>> {
    if member_bot_ids.len() < BOT_GROUP_MIN_MEMBERS {
        return Err(BotError::invalid(format!(
            "群聊至少需要 {BOT_GROUP_MIN_MEMBERS} 名成员"
        )));
    }
    if member_bot_ids.len() > BOT_GROUP_MAX_MEMBERS {
        return Err(BotError::invalid(format!(
            "群聊最多支持 {BOT_GROUP_MAX_MEMBERS} 名成员"
        )));
    }
    let by_id: HashMap<&str, &BotRecord> = bots.iter().map(|b| (b.id.as_str(), b)).collect();
    let mut seen = HashSet::with_capacity(member_bot_ids.len());
    let mut resolved = Vec::with_capacity(member_bot_ids.len());
    for bot_id in member_bot_ids {
        let trimmed = bot_id.trim();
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
fn create_room_members_for_bots(
    home: &Path,
    bots: &[BotRecord],
    room_title: &str,
    cancel: &CancellationToken,
) -> BotResult<Vec<BotGroupMember>> {
    let mut members = Vec::with_capacity(bots.len());
    for bot in bots {
        let (session_id, session_path) =
            super::bots::create_bot_member_session(home, bot, room_title, cancel)
                .map_err(BotError::internal)?;
        members.push(BotGroupMember {
            bot_id: bot.id.clone(),
            session_id,
            session_path,
            stopped_through_seq: 0,
            cursor_event_seq: 0,
        });
    }
    Ok(members)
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
        let selected = validate_requested_member_ids(&params.member_bot_ids, &all_bots)?;
        let cancel = CancellationToken::new();
        let title = format!("群聊：{clean_name}");
        let members = create_room_members_for_bots(&home, &selected, &title, &cancel)?;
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
async fn read(server: &Server, params: Value) -> Reply {
    let params: BotGroupReadParams = parse(params)?;
    let group_mutex = server.bot_groups.group_mutex(&params.group_id);
    let _group_guard = group_mutex.lock().await;
    let group_id = params.group_id.clone();
    let thread_id = params.thread_id.clone();
    let before_seq = params.before_seq;
    let limit = params.limit.map_or(DEFAULT_PAGE_LIMIT, |n| n as usize);
    let (mut group, bots, mut messages, has_earlier) = run_group_op(server, move |groups, bots| {
        let group = groups.get(&group_id)?;
        if let Some(tid) = thread_id.as_deref()
            && !group.threads.iter().any(|t| t.id == tid)
        {
            return Err(BotError::invalid(format!("群子话题 {tid} 不存在")));
        }
        let (messages, has_earlier) =
            read_group_room_page(&group.path, thread_id.as_deref(), before_seq, limit)?;
        Ok((group, bots.list()?, messages, has_earlier))
    })
    .await?;
    enrich_group_live_state(server, &mut group, &bots);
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
    let group_mutex = server.bot_groups.group_mutex(&params.group_id);
    let _group_guard = group_mutex.lock().await;
    let preview = run_group_op(server, move |groups, bots| {
        let group = groups.get(&params.group_id)?;
        let members = room_members_slice(&group, params.thread_id.as_deref())?;
        let bots = bots.list()?;
        let bot_by_id = bots.iter().map(|bot| (bot.id.as_str(), bot)).collect();
        Ok(room_audience(&params.text, &group, members, &bot_by_id))
    })
    .await?;
    value(preview)
}

#[cfg(feature = "workspace")]
fn snapshot_frozen_turn_from_session(
    server: &Server,
    turn: &BotGroupTurn,
    cancel: &CancellationToken,
) -> Option<Turn> {
    let target_turn_id = turn.session_turn_id.as_ref()?;
    if let Ok(live) = server.live(&turn.session_id) {
        let events = lock(&live.projection).snapshot();
        if let Some(found) = super::bot_sessions::fold_snapshot_turns(&events)
            .into_iter()
            .find(|t| &t.id == target_turn_id)
        {
            return Some(found);
        }
    }
    let store = SessionStore::open_read_only(Path::new(&turn.session_path), cancel).ok()?;
    tiechui_runtime::turns(&store)
        .into_iter()
        .find(|t| &t.id == target_turn_id)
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
    let mut removed_bot_ids = Vec::new();
    let mut old_by_bot: HashMap<String, BotGroupMember> = HashMap::new();
    for member in existing_members.drain(..) {
        if target_ids.contains(member.bot_id.as_str()) {
            old_by_bot.insert(member.bot_id.clone(), member);
        } else {
            if !former_session_ids.contains(&member.session_id) {
                former_session_ids.push(member.session_id.clone());
            }
            closed_sessions.push(member.session_id);
            removed_bot_ids.push(member.bot_id);
        }
    }
    let mut rebuilt = Vec::with_capacity(target_bots.len());
    for bot in target_bots {
        if let Some(existing) = old_by_bot.remove(&bot.id) {
            rebuilt.push(existing);
        } else {
            let (session_id, session_path) =
                super::bots::create_bot_member_session(home, bot, room_title, cancel)
                    .map_err(BotError::internal)?;
            rebuilt.push(BotGroupMember {
                bot_id: bot.id.clone(),
                session_id,
                session_path,
                stopped_through_seq: 0,
                cursor_event_seq: 0,
            });
        }
    }
    *existing_members = rebuilt;
    Ok(removed_bot_ids)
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
    for bot_id in &removed_ids {
        let msgs = freeze_member_turns_in_room(
            ctx.group_path,
            thread_id,
            bot_id,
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
    member_bot_ids: &[String],
    all_bots: &[BotRecord],
) -> BotResult<MembershipDiffResult> {
    let selected = validate_requested_member_ids(member_bot_ids, all_bots)?;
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
    let diff = match &params.member_bot_ids {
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
    for session_id in diff.closed_sessions {
        server.force_close(&session_id).await;
    }
    enrich_group_live_state(server, &mut updated, &all_bots);
    for (tid, msg) in diff.upserted_messages {
        emit_message_upserted(server, tid.as_deref(), updated.clone(), msg, &all_bots);
    }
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
pub(super) async fn on_bot_deleting(server: &Arc<Server>, bot_id: &str) -> Result<(), rpc::Error> {
    let groups = run_group_op(server, |groups, _| groups.list()).await?;
    let affected: Vec<BotGroupRecord> = groups
        .into_iter()
        .filter(|g| g.members.iter().any(|m| m.bot_id == bot_id))
        .collect();
    for group in &affected {
        if group.members.len() <= BOT_GROUP_MIN_MEMBERS {
            return Err(invalid(format!(
                "该 Bot 仍在 2 人群聊「{}」中，请先删除群聊或补充其他成员",
                group.name
            )));
        }
    }
    for group in affected {
        let remaining: Vec<String> = group
            .members
            .iter()
            .filter(|m| m.bot_id != bot_id)
            .map(|m| m.bot_id.clone())
            .collect();
        let req = serde_json::to_value(BotGroupUpdateParams {
            group_id: group.id,
            revision: None,
            name: None,
            member_bot_ids: Some(remaining),
            reply_mode: None,
            sidebar_order: None,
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
            let member_ids: Vec<String> = group.members.iter().map(|m| m.bot_id.clone()).collect();
            let selected = validate_requested_member_ids(&member_ids, &all_bots)?;
            let cancel = CancellationToken::new();
            let room_title = format!(
                "群聊：{} / {}",
                group.name,
                clean_title.as_deref().unwrap_or("子话题")
            );
            let members = create_room_members_for_bots(&home, &selected, &room_title, &cancel)?;
            let now = tiechui_session::now_ms();
            let thread = BotGroupThread {
                id: thread_id,
                title: clean_title,
                members,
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
async fn delete_thread(server: &Arc<Server>, params: Value) -> Reply {
    let params: BotGroupDeleteThreadParams = parse(params)?;
    let group_mutex = server.bot_groups.group_mutex(&params.group_id);
    let _group_guard = group_mutex.lock().await;
    let group_id = params.group_id.clone();
    let thread_id = params.thread_id.clone();
    let thread_id_emit = params.thread_id.clone();
    let ((mut updated, closed_sessions), all_bots) = run_group_op(server, move |groups, bots| {
        let all_bots = bots.list()?;
        let (updated, removed) = groups.mutate(&group_id, None, true, |group, _| {
            let pos = group
                .threads
                .iter()
                .position(|t| t.id == thread_id)
                .ok_or_else(|| BotError::invalid(format!("群子话题 {thread_id} 不存在")))?;
            let removed = group.threads.remove(pos);
            let mut sessions: Vec<ThreadId> =
                removed.members.into_iter().map(|m| m.session_id).collect();
            sessions.extend(removed.former_session_ids);
            Ok(sessions)
        })?;
        groups.remove_thread_log(&updated.path, &params.thread_id)?;
        Ok(((updated, removed), all_bots))
    })
    .await?;
    for session_id in closed_sessions {
        server.force_close(&session_id).await;
    }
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
fn room_members_mut<'a>(
    group: &'a mut BotGroupRecord,
    thread_id: Option<&str>,
) -> BotResult<&'a mut [BotGroupMember]> {
    let Some(tid) = thread_id else {
        return Ok(&mut group.members);
    };
    group
        .threads
        .iter_mut()
        .find(|t| t.id == tid)
        .map(|t| t.members.as_mut_slice())
        .ok_or_else(|| BotError::invalid(format!("群子话题 {tid} 不存在")))
}

#[cfg(feature = "workspace")]
fn build_queued_turn(
    engine: &BotGroupEngine,
    member: &BotGroupMember,
    bot: &BotRecord,
    snapshot_seq: u64,
) -> BotGroupTurn {
    BotGroupTurn {
        operation_id: engine.mint_id("op"),
        bot_id: bot.id.clone(),
        bot_name: bot.name.clone(),
        avatar: bot.avatar.clone(),
        runtime: bot.runtime.clone(),
        model: bot.model.clone(),
        session_id: member.session_id.clone(),
        session_path: member.session_path.clone(),
        session_turn_id: None,
        submission_id: None,
        status: BotGroupTurnStatus::Queued,
        reply: None,
        error: None,
        handed_off: Vec::new(),
        revoked: false,
        snapshot_event_seq: snapshot_seq,
        completed_event_seq: None,
        frozen_turn: None,
        mention_spans: Vec::new(),
    }
}

#[cfg(feature = "workspace")]
fn room_audience(
    text: &str,
    group: &BotGroupRecord,
    members: &[BotGroupMember],
    bot_by_id: &HashMap<&str, &BotRecord>,
) -> BotGroupAudiencePreview {
    let named: Vec<BotGroupNamedMember> = members
        .iter()
        .filter_map(|m| {
            bot_by_id
                .get(m.bot_id.as_str())
                .map(|b| BotGroupNamedMember {
                    bot_id: b.id.clone(),
                    name: b.name.clone(),
                })
        })
        .collect();
    resolve_user_audience(text, &group.reply_mode, &named, |id| bot_by_id[id].paused)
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
    item_event: Option<BotGroupItemEvent>,
) -> BotResult<GroupSend> {
    let thread_id = params.thread_id.as_deref();
    let existing = read_group_room_messages(&group.path, thread_id)?;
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
    let bot_by_id = all_bots.iter().map(|bot| (bot.id.as_str(), bot)).collect();
    let wake = if let Some(event) = &item_event {
        vec![event.bot_id.clone()]
    } else {
        let audience = room_audience(&text, group, &members, &bot_by_id);
        if let Err(err) = validate_audience(&audience, params.expected_wake.as_deref()) {
            return Ok(GroupSend::Rejected(err));
        }
        audience.wake
    };
    let content = match super::media::normalize_blocking(params.content, &server.shutdown) {
        Ok(content) => content,
        Err(err) => return Ok(GroupSend::Rejected(err)),
    };
    let engine = &server.bot_groups;
    let next_seq = existing.last().map_or(1, |last| last.seq.saturating_add(1));
    group.event_seq = group.event_seq.saturating_add(1);
    let msg_event_seq = group.event_seq;
    let msg_id = params
        .message_id
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| engine.mint_id("gm"));

    let mut turns = Vec::with_capacity(wake.len());
    let mut jobs = Vec::with_capacity(wake.len());
    for target_bot_id in wake {
        let member = members
            .iter()
            .find(|m| m.bot_id == target_bot_id)
            .ok_or_else(|| BotError::invalid("群聊成员已移出"))?;
        let bot = bot_by_id
            .get(target_bot_id.as_str())
            .filter(|bot| !bot.paused)
            .ok_or_else(|| BotError::invalid("群聊成员不存在或已暂停"))?;
        let turn = build_queued_turn(engine, member, bot, msg_event_seq);
        jobs.push(QueuedTurnJob {
            group_id: group.id.clone(),
            thread_id: params.thread_id.clone(),
            message_id: msg_id.clone(),
            operation_id: turn.operation_id.clone(),
            bot_id: bot.id.clone(),
            session_id: member.session_id.clone(),
            mention_offset: None,
        });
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
        created_at: now,
        root_message_id: None,
        root_seq: None,
        handoff_from: None,
        item_event,
        turns,
        mention_spans: Vec::new(),
    };
    append_group_message_snapshot(&group.path, thread_id, &message)?;
    update_room_latest_and_title(group, thread_id, None, &text, has_image, now);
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
    value(enqueue_root_message(server, params, None).await?)
}

#[cfg(feature = "workspace")]
pub(super) async fn enqueue_member_wake(
    server: &Arc<Server>,
    group_id: String,
    thread_id: Option<String>,
    event: BotGroupItemEvent,
    text: &str,
) -> Result<Option<BotGroupSendResult>, rpc::Error> {
    let params = BotGroupSendParams {
        group_id,
        thread_id,
        message_id: None,
        expected_wake: None,
        content: vec![InputContent::Text {
            text: text.to_owned(),
        }],
    };
    enqueue_root_message(server, params, Some(event)).await
}

#[cfg(feature = "workspace")]
fn has_wake_member(
    groups: &BotGroupRegistry,
    group_id: &str,
    thread_id: Option<&str>,
    bot_id: &str,
) -> BotResult<bool> {
    let groups = groups.list()?;
    Ok(groups
        .iter()
        .find(|group| group.id == group_id)
        .and_then(|group| room_members_slice(group, thread_id).ok())
        .is_some_and(|members| members.iter().any(|member| member.bot_id == bot_id)))
}

#[cfg(feature = "workspace")]
async fn enqueue_root_message(
    server: &Arc<Server>,
    params: BotGroupSendParams,
    item_event: Option<BotGroupItemEvent>,
) -> Result<Option<BotGroupSendResult>, rpc::Error> {
    let group_mutex = server.bot_groups.group_mutex(&params.group_id);
    let _group_guard = group_mutex.lock().await;
    let sender = server.clone();
    let group_id = params.group_id.clone();
    let prepared = run_group_op(server, move |groups, bots| {
        let all_bots = bots.list()?;
        let thread_id = params.thread_id.clone();
        let wake_bot = item_event.as_ref().map(|event| event.bot_id.clone());
        let result = groups.mutate_when(
            &group_id,
            None,
            false,
            |group, _| prepare_send_in_group(&sender, group, &all_bots, params, item_event),
            |outcome| matches!(outcome, GroupSend::Appended(..)),
        );
        match result {
            Ok((group, outcome)) => Ok(Some((group, outcome, all_bots, thread_id))),
            Err(err)
                if err.kind == BotErrorKind::InvalidInput
                    && let Some(bot_id) = wake_bot
                    && !has_wake_member(groups, &group_id, thread_id.as_deref(), &bot_id)? =>
            {
                Ok(None)
            }
            Err(err) => Err(err),
        }
    })
    .await?;
    let Some((mut updated, outcome, all_bots, thread_id)) = prepared else {
        return Ok(None);
    };

    let (message, jobs) = match outcome {
        GroupSend::Rejected(err) => return Err(err),
        GroupSend::Replay(mut message) => {
            enrich_group_live_state(server, &mut updated, &all_bots);
            enrich_message_mentions(&updated, thread_id.as_deref(), &all_bots, &mut message);
            return Ok(Some(BotGroupSendResult {
                group: updated,
                message,
            }));
        }
        GroupSend::Appended(message, jobs) => (message, jobs),
    };
    for job in jobs {
        server.bot_groups.enqueue_job(job);
    }
    enrich_group_live_state(server, &mut updated, &all_bots);
    let message = emit_message_upserted(
        server,
        thread_id.as_deref(),
        updated.clone(),
        message,
        &all_bots,
    );
    let _ = broadcast_groups_changed(server).await?;
    Ok(Some(BotGroupSendResult {
        group: updated,
        message,
    }))
}

#[cfg(feature = "workspace")]
fn advance_stopped_seq_for_members(
    members: &mut [BotGroupMember],
    bot_id_filter: Option<&str>,
    cutoff_seq: u64,
) -> Vec<ThreadId> {
    let mut target_sessions = Vec::new();
    for member in members.iter_mut() {
        if bot_id_filter.is_none_or(|target| target == member.bot_id) {
            member.stopped_through_seq = member.stopped_through_seq.max(cutoff_seq);
            target_sessions.push(member.session_id.clone());
        }
    }
    target_sessions
}

#[cfg(feature = "workspace")]
fn interrupt_queued_turns_in_message(
    msg: &mut BotGroupMessage,
    bot_id_filter: Option<&str>,
    cutoff_seq: u64,
) -> bool {
    if msg.root_seq.unwrap_or(msg.seq) > cutoff_seq {
        return false;
    }
    let mut touched = false;
    for turn in &mut msg.turns {
        if bot_id_filter.is_none_or(|target| target == turn.bot_id)
            && turn.status == BotGroupTurnStatus::Queued
        {
            turn.status = BotGroupTurnStatus::Interrupted;
            touched = true;
        }
    }
    touched
}

#[cfg(feature = "workspace")]
fn stop_queued_turns_in_room(
    group: &mut BotGroupRecord,
    thread_id: Option<&str>,
    bot_id_filter: Option<&str>,
    cutoff_seq: u64,
) -> BotResult<(Vec<ThreadId>, Vec<BotGroupMessage>)> {
    let messages = read_group_room_messages(&group.path, thread_id)?;
    let target_sessions = advance_stopped_seq_for_members(
        room_members_mut(group, thread_id)?,
        bot_id_filter,
        cutoff_seq,
    );
    let mut updated_msgs = Vec::new();
    for mut msg in messages {
        if interrupt_queued_turns_in_message(&mut msg, bot_id_filter, cutoff_seq) {
            group.event_seq = group.event_seq.saturating_add(1);
            msg.event_seq = group.event_seq;
            append_group_message_snapshot(&group.path, thread_id, &msg)?;
            updated_msgs.push(msg);
        }
    }
    Ok((target_sessions, updated_msgs))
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
fn emit_stopped_room_events(
    server: &Arc<Server>,
    thread_id: Option<&str>,
    updated: &BotGroupRecord,
    upserted_msgs: Vec<BotGroupMessage>,
    all_bots: &[BotRecord],
) {
    for msg in upserted_msgs {
        emit_message_upserted(server, thread_id, updated.clone(), msg, all_bots);
    }
    emit_group_event(
        server,
        &updated.id,
        thread_id,
        BotGroupEventKind::GroupUpdated {
            group: Box::new(updated.clone()),
        },
    );
}

#[cfg(feature = "workspace")]
async fn stop(server: &Arc<Server>, params: Value) -> Reply {
    let params: BotGroupStopParams = parse(params)?;
    let group_mutex = server.bot_groups.group_mutex(&params.group_id);
    let _group_guard = group_mutex.lock().await;
    let group_id = params.group_id.clone();
    let thread_id = params.thread_id.clone();
    let bot_id_filter = params.bot_id.clone();
    let ((mut updated, (target_sessions, upserted_msgs)), all_bots) =
        run_group_op(server, move |groups, bots| {
            let all_bots = bots.list()?;
            let res = groups.mutate(&group_id, None, true, |group, _| {
                let msgs = read_group_room_messages(&group.path, thread_id.as_deref())?;
                let cutoff = msgs.last().map_or(0, |last| last.seq);
                stop_queued_turns_in_room(
                    group,
                    thread_id.as_deref(),
                    bot_id_filter.as_deref(),
                    cutoff,
                )
            })?;
            Ok((res, all_bots))
        })
        .await?;

    interrupt_live_sessions(server, target_sessions).await;
    enrich_group_live_state(server, &mut updated, &all_bots);
    emit_stopped_room_events(
        server,
        params.thread_id.as_deref(),
        &updated,
        upserted_msgs,
        &all_bots,
    );
    let _ = broadcast_groups_changed(server).await?;
    value(updated)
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
    lock(&server.bot_groups.group_locks).remove(&params.group_id);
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
async fn run_member_worker(
    engine: Arc<BotGroupEngine>,
    session_id: ThreadId,
    mut rx: mpsc::UnboundedReceiver<QueuedTurnJob>,
) {
    while let Some(job) = rx.recv().await {
        if engine.shutdown.is_cancelled() {
            engine.dec_inflight(&session_id);
            break;
        }
        if let Some(server) = engine.server.upgrade() {
            execute_queued_turn(&server, &engine, &job).await;
        }
        engine.dec_inflight(&session_id);
        if let Some(server) = engine.server.upgrade() {
            let _ = broadcast_groups_changed(&server).await;
        }
    }
}

#[cfg(feature = "workspace")]
struct PreparedTurnExecution {
    bot: BotRecord,
    active_session_id: ThreadId,
    session_path: PathBuf,
    rotated_old_session: Option<ThreadId>,
    snapshot_seq: u64,
    eff_root_seq: u64,
    content: Vec<InputContent>,
}

#[cfg(feature = "workspace")]
type AbortedTurnNotice = (BotGroupRecord, BotGroupMessage, Vec<BotRecord>);

#[cfg(feature = "workspace")]
enum PreflightOutcome {
    Ready(Box<PreparedTurnExecution>),
    Aborted(Option<Box<AbortedTurnNotice>>),
}

#[cfg(feature = "workspace")]
fn stored_session_runtime_name(path: &Path) -> Option<String> {
    let cancel = CancellationToken::new();
    let store = SessionStore::open_read_only(path, &cancel).ok()?;
    Some(
        store
            .header()
            .runtime
            .clone()
            .unwrap_or_else(|| tiechui_protocol::DEFAULT_RUNTIME.into()),
    )
}

#[cfg(feature = "workspace")]
fn room_member_slices_mut<'a>(
    group: &'a mut BotGroupRecord,
    thread_id: Option<&str>,
) -> BotResult<(&'a mut Vec<BotGroupMember>, &'a mut Vec<ThreadId>, String)> {
    let Some(tid) = thread_id else {
        let title = format!("群聊：{}", group.name);
        return Ok((&mut group.members, &mut group.former_session_ids, title));
    };
    let group_name = group.name.clone();
    let thread = group
        .threads
        .iter_mut()
        .find(|t| t.id == tid)
        .ok_or_else(|| BotError::invalid(format!("群子话题 {tid} 不存在")))?;
    let title = format!(
        "群聊：{group_name} / {}",
        thread.title.as_deref().unwrap_or("子话题")
    );
    Ok((&mut thread.members, &mut thread.former_session_ids, title))
}

#[cfg(feature = "workspace")]
fn rotate_member_session_if_runtime_changed(
    home: &Path,
    groups: &BotGroupRegistry,
    job: &QueuedTurnJob,
    member: &BotGroupMember,
    bot: &BotRecord,
) -> BotResult<(BotGroupMember, Option<ThreadId>)> {
    if stored_session_runtime_name(Path::new(&member.session_path)).as_deref()
        == Some(bot.runtime.as_str())
    {
        return Ok((member.clone(), None));
    }
    let cancel = CancellationToken::new();
    let (_, out) = groups.mutate(&job.group_id, None, false, |group, _| {
        let group_path = group.path.clone();
        let (members, former_ids, room_title) =
            room_member_slices_mut(group, job.thread_id.as_deref())?;
        let Some(slot) = members
            .iter_mut()
            .find(|m| m.bot_id == job.bot_id && m.session_id == member.session_id)
        else {
            return Ok((member.clone(), None));
        };
        let (new_sid, new_spath) =
            super::bots::create_bot_member_session(home, bot, &room_title, &cancel)
                .map_err(BotError::internal)?;
        let old_sid = slot.session_id.clone();
        if !former_ids.contains(&old_sid) {
            former_ids.push(old_sid.clone());
        }
        slot.session_id = new_sid.clone();
        slot.session_path = new_spath.clone();
        let updated_member = slot.clone();
        sync_rotated_turn_session_on_disk(
            &group_path,
            job,
            bot,
            &new_sid,
            &new_spath,
            &mut group.event_seq,
        )?;
        Ok((updated_member, Some(old_sid)))
    })?;
    Ok(out)
}

#[cfg(feature = "workspace")]
fn sync_rotated_turn_session_on_disk(
    group_path: &Path,
    job: &QueuedTurnJob,
    bot: &BotRecord,
    new_sid: &ThreadId,
    new_spath: &str,
    event_seq: &mut u64,
) -> BotResult<()> {
    let mut msgs = read_group_room_messages(group_path, job.thread_id.as_deref())?;
    let Some(msg) = msgs.iter_mut().find(|m| m.id == job.message_id) else {
        return Ok(());
    };
    let Some(turn) = msg
        .turns
        .iter_mut()
        .find(|t| t.operation_id == job.operation_id)
    else {
        return Ok(());
    };
    turn.session_id = new_sid.clone();
    turn.session_path = new_spath.to_owned();
    turn.runtime = bot.runtime.clone();
    turn.model = bot.model.clone();
    *event_seq = event_seq.saturating_add(1);
    msg.event_seq = *event_seq;
    append_group_message_snapshot(group_path, job.thread_id.as_deref(), msg)
}

#[cfg(feature = "workspace")]
fn build_turn_prompt_content(
    group_now: &BotGroupRecord,
    room_msgs: &[BotGroupMessage],
    trigger_msg: &BotGroupMessage,
    bot: &BotRecord,
    member: &BotGroupMember,
    job: &QueuedTurnJob,
) -> Vec<InputContent> {
    let root_msg = trigger_msg
        .root_message_id
        .as_deref()
        .and_then(|rid| room_msgs.iter().find(|m| m.id == rid))
        .unwrap_or(trigger_msg);
    let naming_turn = find_naming_turn(room_msgs, trigger_msg, job.mention_offset);
    let thread_title = job
        .thread_id
        .as_deref()
        .and_then(|tid| group_now.threads.iter().find(|t| t.id == tid))
        .and_then(|t| t.title.as_deref());
    let prompt = build_member_turn_prompt(&MemberTurnPromptInput {
        group_name: &group_now.name,
        thread_title,
        bot_id: &bot.id,
        bot_name: &bot.name,
        cursor_event_seq: member.cursor_event_seq,
        room_messages: room_msgs,
        trigger_message: trigger_msg,
        root_user_message: root_msg,
        naming_turn,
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
fn abort_preflight_turn(
    groups: &BotGroupRegistry,
    job: &QueuedTurnJob,
    status: BotGroupTurnStatus,
    error: Option<String>,
    all_bots: &[BotRecord],
) -> BotResult<PreflightOutcome> {
    let aborted = mark_turn_terminal_status(groups, job, status, error, all_bots)?;
    Ok(PreflightOutcome::Aborted(aborted.map(Box::new)))
}

#[cfg(feature = "workspace")]
fn preflight_turn_job(
    home: &Path,
    groups: &BotGroupRegistry,
    bots: &tiechui_workspace::BotRegistry,
    job: &QueuedTurnJob,
) -> BotResult<PreflightOutcome> {
    let all_bots = bots.list()?;
    let Ok(group_now) = groups.get(&job.group_id) else {
        return Ok(PreflightOutcome::Aborted(None));
    };
    let room_msgs = read_group_room_messages(&group_now.path, job.thread_id.as_deref())?;
    let Some(trigger_msg) = room_msgs.iter().find(|m| m.id == job.message_id).cloned() else {
        return Ok(PreflightOutcome::Aborted(None));
    };
    let Ok(members) = room_members_slice(&group_now, job.thread_id.as_deref()) else {
        return Ok(PreflightOutcome::Aborted(None));
    };
    let eff_root_seq = trigger_msg.root_seq.unwrap_or(trigger_msg.seq);
    let active_member = members
        .iter()
        .find(|m| m.bot_id == job.bot_id && m.session_id == job.session_id)
        .cloned();
    let Some(member) = active_member.filter(|m| m.stopped_through_seq < eff_root_seq) else {
        return abort_preflight_turn(
            groups,
            job,
            BotGroupTurnStatus::Interrupted,
            None,
            &all_bots,
        );
    };
    let Some(bot) = all_bots.iter().find(|b| b.id == job.bot_id).cloned() else {
        return abort_preflight_turn(
            groups,
            job,
            BotGroupTurnStatus::Failed,
            Some("Bot 已被移除".into()),
            &all_bots,
        );
    };
    let (effective_member, rotated_old_session) =
        rotate_member_session_if_runtime_changed(home, groups, job, &member, &bot)?;
    let content = build_turn_prompt_content(
        &group_now,
        &room_msgs,
        &trigger_msg,
        &bot,
        &effective_member,
        job,
    );
    Ok(PreflightOutcome::Ready(Box::new(PreparedTurnExecution {
        bot,
        active_session_id: effective_member.session_id,
        session_path: PathBuf::from(effective_member.session_path),
        rotated_old_session,
        snapshot_seq: group_now.event_seq,
        eff_root_seq,
        content,
    })))
}

#[cfg(feature = "workspace")]
fn find_naming_turn<'a>(
    room_msgs: &'a [BotGroupMessage],
    trigger_msg: &BotGroupMessage,
    mention_offset: Option<usize>,
) -> Option<(&'a BotGroupTurn, usize)> {
    let handoff = trigger_msg.handoff_from.as_ref()?;
    let offset = mention_offset.unwrap_or(0);
    room_msgs
        .iter()
        .rev()
        .flat_map(|m| m.turns.iter().rev())
        .find(|t| t.bot_id == handoff.bot_id && t.status == BotGroupTurnStatus::Completed)
        .map(|t| (t, offset))
}

#[cfg(feature = "workspace")]
fn mark_turn_terminal_status(
    groups: &BotGroupRegistry,
    job: &QueuedTurnJob,
    status: BotGroupTurnStatus,
    error: Option<String>,
    all_bots: &[BotRecord],
) -> BotResult<Option<(BotGroupRecord, BotGroupMessage, Vec<BotRecord>)>> {
    let (updated, maybe_msg) = groups.mutate(&job.group_id, None, false, |group, _| {
        let mut msgs = read_group_room_messages(&group.path, job.thread_id.as_deref())?;
        let Some(msg) = msgs.iter_mut().find(|m| m.id == job.message_id) else {
            return Ok(None);
        };
        let Some(turn) = msg
            .turns
            .iter_mut()
            .find(|t| t.operation_id == job.operation_id)
        else {
            return Ok(None);
        };
        turn.status = status;
        turn.error = error;
        group.event_seq = group.event_seq.saturating_add(1);
        msg.event_seq = group.event_seq;
        let cloned = msg.clone();
        append_group_message_snapshot(&group.path, job.thread_id.as_deref(), &cloned)?;
        Ok(Some(cloned))
    })?;
    Ok(maybe_msg.map(|m| (updated, m, all_bots.to_vec())))
}

#[cfg(feature = "workspace")]
async fn execute_queued_turn(
    server: &Arc<Server>,
    engine: &Arc<BotGroupEngine>,
    job: &QueuedTurnJob,
) {
    let preflight = {
        let group_mutex = engine.group_mutex(&job.group_id);
        let _guard = group_mutex.lock().await;
        let home = server.home.clone();
        let job_clone = job.clone();
        run_group_op(server, move |groups, bots| {
            preflight_turn_job(&home, groups, bots, &job_clone)
        })
        .await
    };
    let prepared = match preflight {
        Ok(PreflightOutcome::Ready(p)) => *p,
        Ok(PreflightOutcome::Aborted(Some(boxed))) => {
            let (mut grp, msg, bots) = *boxed;
            enrich_group_live_state(server, &mut grp, &bots);
            emit_message_upserted(server, job.thread_id.as_deref(), grp, msg, &bots);
            return;
        }
        _ => return,
    };
    if let Some(old_sid) = &prepared.rotated_old_session {
        server.force_close(old_sid).await;
    }

    let mut active_job = job.clone();
    active_job.session_id = prepared.active_session_id.clone();

    let (thread_id, live) = match server
        .open_bot_group_session(prepared.session_path.clone(), &prepared.bot)
        .await
    {
        Ok(pair) => pair,
        Err(err) => {
            fail_job_turn(server, engine, &active_job, err.message).await;
            return;
        }
    };

    wait_until_session_not_busy(&live, &engine.shutdown).await;
    if is_job_stopped_now(server, &active_job, prepared.eff_root_seq).await {
        abort_interrupted_job(server, engine, &active_job).await;
        return;
    }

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
    let submission_id = match server.send_submission(&thread_id, &live, op, false).await {
        Ok(sub_id) => sub_id,
        Err(err) => {
            fail_job_turn(server, engine, &active_job, err.message).await;
            return;
        }
    };

    update_running_turn_metadata(
        server,
        engine,
        &active_job,
        &prepared.bot,
        submission_id,
        &prepared.session_path,
    )
    .await;
    let obs_ctx = TurnObserverCtx {
        server,
        engine,
        job: &active_job,
        session_id: &thread_id,
        live: &live,
        before_turn_ids: &before_turn_ids,
        snapshot_seq: prepared.snapshot_seq,
        eff_root_seq: prepared.eff_root_seq,
    };
    observe_member_turn_to_completion(&obs_ctx).await;
}

#[cfg(feature = "workspace")]
async fn wait_until_session_not_busy(live: &Live, shutdown: &CancellationToken) {
    loop {
        let notified = live.applied.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if !lock(&live.projection).busy() || live.shutdown.is_cancelled() {
            break;
        }
        tokio::select! {
            () = &mut notified => {}
            () = shutdown.cancelled() => break,
        }
    }
}

#[cfg(feature = "workspace")]
async fn is_job_stopped_now(server: &Server, job: &QueuedTurnJob, eff_root_seq: u64) -> bool {
    let gid = job.group_id.clone();
    let tid = job.thread_id.clone();
    let bid = job.bot_id.clone();
    let sid = job.session_id.clone();
    run_group_op(server, move |groups, _| {
        let Ok(group) = groups.get(&gid) else {
            return Ok(true);
        };
        let Ok(members) = room_members_slice(&group, tid.as_deref()) else {
            return Ok(true);
        };
        let Some(member) = members
            .iter()
            .find(|m| m.bot_id == bid && m.session_id == sid)
        else {
            return Ok(true);
        };
        Ok(member.stopped_through_seq >= eff_root_seq)
    })
    .await
    .unwrap_or(true)
}

#[cfg(feature = "workspace")]
async fn fail_job_turn(
    server: &Arc<Server>,
    engine: &BotGroupEngine,
    job: &QueuedTurnJob,
    err_msg: String,
) {
    let group_mutex = engine.group_mutex(&job.group_id);
    let _guard = group_mutex.lock().await;
    let job_clone = job.clone();
    if let Ok(Some((mut grp, msg, bots))) = run_group_op(server, move |groups, bots| {
        let all_bots = bots.list()?;
        mark_turn_terminal_status(
            groups,
            &job_clone,
            BotGroupTurnStatus::Failed,
            Some(err_msg),
            &all_bots,
        )
    })
    .await
    {
        enrich_group_live_state(server, &mut grp, &bots);
        emit_message_upserted(server, job.thread_id.as_deref(), grp, msg, &bots);
    }
}

#[cfg(feature = "workspace")]
async fn abort_interrupted_job(server: &Arc<Server>, engine: &BotGroupEngine, job: &QueuedTurnJob) {
    let group_mutex = engine.group_mutex(&job.group_id);
    let _guard = group_mutex.lock().await;
    let job_clone = job.clone();
    if let Ok(Some((mut grp, msg, bots))) = run_group_op(server, move |groups, bots| {
        let all_bots = bots.list()?;
        mark_turn_terminal_status(
            groups,
            &job_clone,
            BotGroupTurnStatus::Interrupted,
            None,
            &all_bots,
        )
    })
    .await
    {
        enrich_group_live_state(server, &mut grp, &bots);
        emit_message_upserted(server, job.thread_id.as_deref(), grp, msg, &bots);
    }
}

#[cfg(feature = "workspace")]
async fn update_running_turn_metadata(
    server: &Arc<Server>,
    engine: &BotGroupEngine,
    job: &QueuedTurnJob,
    bot: &BotRecord,
    submission_id: SubmissionId,
    session_path: &Path,
) {
    let group_mutex = engine.group_mutex(&job.group_id);
    let _guard = group_mutex.lock().await;
    let job_clone = job.clone();
    let bot_clone = bot.clone();
    let spath_str = session_path.display().to_string();
    if let Ok((mut grp, Some(msg), bots)) = run_group_op(server, move |groups, bots| {
        let all_bots = bots.list()?;
        let (updated, maybe_msg) =
            groups.mutate(&job_clone.group_id, None, false, |group, _| {
                let mut msgs =
                    read_group_room_messages(&group.path, job_clone.thread_id.as_deref())?;
                let Some(msg) = msgs.iter_mut().find(|m| m.id == job_clone.message_id) else {
                    return Ok(None);
                };
                let Some(turn) = msg
                    .turns
                    .iter_mut()
                    .find(|t| t.operation_id == job_clone.operation_id)
                else {
                    return Ok(None);
                };
                turn.status = BotGroupTurnStatus::Running;
                turn.submission_id = Some(submission_id);
                turn.session_id = job_clone.session_id.clone();
                turn.session_path = spath_str;
                turn.bot_name = bot_clone.name;
                turn.avatar = bot_clone.avatar;
                turn.runtime = bot_clone.runtime;
                turn.model = bot_clone.model;
                group.event_seq = group.event_seq.saturating_add(1);
                msg.event_seq = group.event_seq;
                let cloned = msg.clone();
                append_group_message_snapshot(
                    &group.path,
                    job_clone.thread_id.as_deref(),
                    &cloned,
                )?;
                Ok(Some(cloned))
            })?;
        Ok((updated, maybe_msg, all_bots))
    })
    .await
    {
        enrich_group_live_state(server, &mut grp, &bots);
        emit_message_upserted(server, job.thread_id.as_deref(), grp, msg, &bots);
        let _ = broadcast_groups_changed(server).await;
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
    snapshot_seq: u64,
    eff_root_seq: u64,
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
        sync_in_progress_turn(ctx.server, ctx.engine, ctx.job, &turn_id, desired).await;
    }
    if !state.interrupt_sent && is_job_stopped_now(ctx.server, ctx.job, ctx.eff_root_seq).await {
        state.interrupt_sent = true;
        let _ = ctx
            .server
            .submit(ctx.session_id, Op::Interrupt { turn_id })
            .await;
    }
}

#[cfg(feature = "workspace")]
async fn observe_member_turn_to_completion(ctx: &TurnObserverCtx<'_>) {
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
                finalize_completed_member_turn(
                    ctx.server,
                    ctx.engine,
                    ctx.job,
                    turn,
                    ctx.snapshot_seq,
                    ctx.eff_root_seq,
                )
                .await;
                return;
            }
            handle_in_progress_observed_turn(ctx, &mut state, proj_state, turn.id).await;
        }
        if ctx.live.shutdown.is_cancelled() {
            abort_interrupted_job(ctx.server, ctx.engine, ctx.job).await;
            return;
        }
        tokio::select! {
            () = &mut notified => {}
            () = ctx.engine.shutdown.cancelled() => return,
        }
    }
}

#[cfg(feature = "workspace")]
async fn sync_in_progress_turn(
    server: &Arc<Server>,
    engine: &BotGroupEngine,
    job: &QueuedTurnJob,
    session_turn_id: &TurnId,
    status: BotGroupTurnStatus,
) {
    let group_mutex = engine.group_mutex(&job.group_id);
    let _guard = group_mutex.lock().await;
    let job_clone = job.clone();
    let tid = session_turn_id.clone();
    if let Ok((mut grp, Some(msg), bots)) = run_group_op(server, move |groups, bots| {
        let all_bots = bots.list()?;
        let (updated, maybe_msg) =
            groups.mutate(&job_clone.group_id, None, false, |group, _| {
                let mut msgs =
                    read_group_room_messages(&group.path, job_clone.thread_id.as_deref())?;
                let Some(msg) = msgs.iter_mut().find(|m| m.id == job_clone.message_id) else {
                    return Ok(None);
                };
                let Some(turn) = msg
                    .turns
                    .iter_mut()
                    .find(|t| t.operation_id == job_clone.operation_id)
                else {
                    return Ok(None);
                };
                turn.session_turn_id = Some(tid);
                turn.status = status;
                group.event_seq = group.event_seq.saturating_add(1);
                msg.event_seq = group.event_seq;
                let cloned = msg.clone();
                append_group_message_snapshot(
                    &group.path,
                    job_clone.thread_id.as_deref(),
                    &cloned,
                )?;
                Ok(Some(cloned))
            })?;
        Ok((updated, maybe_msg, all_bots))
    })
    .await
    {
        enrich_group_live_state(server, &mut grp, &bots);
        emit_message_upserted(server, job.thread_id.as_deref(), grp, msg, &bots);
        let _ = broadcast_groups_changed(server).await;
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
struct FinalizedTurnCommit {
    source_message: BotGroupMessage,
    handoff_messages: Vec<BotGroupMessage>,
    handoff_jobs: Vec<QueuedTurnJob>,
}

#[cfg(feature = "workspace")]
fn classify_finished_turn(
    was_stopped: bool,
    finished_turn: &Turn,
    reply_text: &str,
) -> BotGroupTurnStatus {
    if was_stopped || finished_turn.status == TurnStatus::Interrupted {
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
    speaker_bot_id: &str,
    eff_root_seq: u64,
    members_snapshot: &[BotGroupMember],
    bot_by_id: &HashMap<&str, &BotRecord>,
) -> Vec<tiechui_workspace::ReplyHandoffTarget> {
    if !can_handoff {
        return Vec::new();
    }
    let named_members: Vec<BotGroupNamedMember> = members_snapshot
        .iter()
        .filter_map(|m| {
            bot_by_id
                .get(m.bot_id.as_str())
                .map(|b| BotGroupNamedMember {
                    bot_id: b.id.clone(),
                    name: b.name.clone(),
                })
        })
        .collect();
    resolve_reply_handoffs(reply_text, speaker_bot_id, &named_members)
        .into_iter()
        .filter(|target| {
            bot_by_id
                .get(target.bot_id.as_str())
                .is_some_and(|bot| !bot.paused)
                && members_snapshot
                    .iter()
                    .any(|m| m.bot_id == target.bot_id && m.stopped_through_seq < eff_root_seq)
        })
        .collect()
}

#[cfg(feature = "workspace")]
fn apply_finished_turn_to_message(
    msg: &mut BotGroupMessage,
    operation_id: &str,
    finished_turn: Turn,
    final_status: BotGroupTurnStatus,
    reply_text: &str,
    handed_off: Vec<String>,
    completed_seq: u64,
) -> Option<(String, Option<String>)> {
    let turn = msg
        .turns
        .iter_mut()
        .find(|t| t.operation_id == operation_id)?;
    turn.session_turn_id = Some(finished_turn.id.clone());
    turn.status = final_status;
    turn.reply = (final_status == BotGroupTurnStatus::Completed).then(|| reply_text.to_owned());
    turn.error = (final_status == BotGroupTurnStatus::Failed)
        .then(|| finished_turn.error.clone())
        .flatten();
    turn.handed_off = handed_off;
    turn.completed_event_seq = Some(completed_seq);
    turn.frozen_turn = Some(finished_turn);
    msg.event_seq = completed_seq;
    Some((turn.bot_name.clone(), turn.avatar.clone()))
}

#[cfg(feature = "workspace")]
struct HandoffDispatchContext<'a> {
    engine: &'a BotGroupEngine,
    job: &'a QueuedTurnJob,
    speaker_name: &'a str,
    speaker_avatar: &'a Option<String>,
    root_message_id: &'a str,
    eff_root_seq: u64,
    members_snapshot: &'a [BotGroupMember],
    bot_by_id: &'a HashMap<&'a str, &'a BotRecord>,
}

#[cfg(feature = "workspace")]
fn append_handoff_messages(
    ctx: &HandoffDispatchContext<'_>,
    group: &mut BotGroupRecord,
    mut next_seq: u64,
    handoffs: Vec<tiechui_workspace::ReplyHandoffTarget>,
) -> BotResult<(Vec<BotGroupMessage>, Vec<QueuedTurnJob>)> {
    let thread_id = ctx.job.thread_id.as_deref();
    let mut handoff_messages = Vec::with_capacity(handoffs.len());
    let mut handoff_jobs = Vec::with_capacity(handoffs.len());
    for target in handoffs {
        let Some(target_member) = ctx
            .members_snapshot
            .iter()
            .find(|m| m.bot_id == target.bot_id)
        else {
            continue;
        };
        let Some(target_bot) = ctx.bot_by_id.get(target.bot_id.as_str()).copied() else {
            continue;
        };
        group.event_seq = group.event_seq.saturating_add(1);
        let h_event_seq = group.event_seq;
        let h_msg_id = format!("handoff:{}:{}", ctx.job.operation_id, target_bot.id);
        let h_text = format!("{} 点名 {}", ctx.speaker_name, target_bot.name);
        let woken_turn = build_queued_turn(ctx.engine, target_member, target_bot, h_event_seq);
        let woken_op_id = woken_turn.operation_id.clone();
        let h_msg = BotGroupMessage {
            id: h_msg_id.clone(),
            group_id: group.id.clone(),
            thread_id: ctx.job.thread_id.clone(),
            seq: next_seq,
            event_seq: h_event_seq,
            author: BotGroupAuthor::Bot {
                bot_id: ctx.job.bot_id.clone(),
                bot_name: ctx.speaker_name.to_owned(),
                avatar: ctx.speaker_avatar.clone(),
            },
            content: vec![InputContent::Text {
                text: h_text.clone(),
            }],
            text: h_text,
            created_at: tiechui_session::now_ms(),
            root_message_id: Some(ctx.root_message_id.to_owned()),
            root_seq: Some(ctx.eff_root_seq),
            item_event: None,
            handoff_from: Some(BotGroupHandoffSource {
                bot_id: ctx.job.bot_id.clone(),
                bot_name: ctx.speaker_name.to_owned(),
                target_bot_id: target_bot.id.clone(),
                target_bot_name: target_bot.name.clone(),
            }),
            turns: vec![woken_turn],
            mention_spans: Vec::new(),
        };
        append_group_message_snapshot(&group.path, thread_id, &h_msg)?;
        handoff_jobs.push(QueuedTurnJob {
            group_id: group.id.clone(),
            thread_id: ctx.job.thread_id.clone(),
            message_id: h_msg_id,
            operation_id: woken_op_id,
            bot_id: target_bot.id.clone(),
            session_id: target_member.session_id.clone(),
            mention_offset: Some(target.mention_byte_offset),
        });
        handoff_messages.push(h_msg);
        next_seq = next_seq.saturating_add(1);
    }
    Ok((handoff_messages, handoff_jobs))
}

#[cfg(feature = "workspace")]
fn sync_member_cursor_and_room_latest(
    group: &mut BotGroupRecord,
    job: &QueuedTurnJob,
    final_status: BotGroupTurnStatus,
    snapshot_seq: u64,
    speaker_name: &str,
    reply_text: &str,
) -> BotResult<()> {
    let thread_id = job.thread_id.as_deref();
    if matches!(
        final_status,
        BotGroupTurnStatus::Completed | BotGroupTurnStatus::Silent
    ) && let Some(m) = room_members_mut(group, thread_id)?
        .iter_mut()
        .find(|m| m.bot_id == job.bot_id && m.session_id == job.session_id)
    {
        m.cursor_event_seq = m.cursor_event_seq.max(snapshot_seq);
    }
    if final_status == BotGroupTurnStatus::Completed && !reply_text.trim().is_empty() {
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
struct CommitTurnArgs<'a> {
    engine: &'a BotGroupEngine,
    all_bots: &'a [BotRecord],
    job: &'a QueuedTurnJob,
    finished_turn: Turn,
    snapshot_seq: u64,
    eff_root_seq: u64,
}

#[cfg(feature = "workspace")]
fn count_handoffs_for_root(msgs: &[BotGroupMessage], eff_root_seq: u64) -> usize {
    msgs.iter()
        .filter(|m| m.handoff_from.is_some() && m.root_seq == Some(eff_root_seq))
        .count()
}

#[cfg(feature = "workspace")]
fn is_member_stopped_for_root(
    members: &[BotGroupMember],
    job: &QueuedTurnJob,
    eff_root_seq: u64,
) -> bool {
    members
        .iter()
        .find(|m| m.bot_id == job.bot_id && m.session_id == job.session_id)
        .is_none_or(|m| m.stopped_through_seq >= eff_root_seq)
}

#[cfg(feature = "workspace")]
fn commit_finished_turn_and_handoffs(
    group: &mut BotGroupRecord,
    args: CommitTurnArgs<'_>,
) -> BotResult<Option<FinalizedTurnCommit>> {
    let thread_id = args.job.thread_id.as_deref();
    let mut msgs = read_group_room_messages(&group.path, thread_id)?;
    let Some(msg_idx) = msgs.iter().position(|m| m.id == args.job.message_id) else {
        return Ok(None);
    };
    let members_snapshot = room_members_slice(group, thread_id)?.to_vec();
    let was_stopped = is_member_stopped_for_root(&members_snapshot, args.job, args.eff_root_seq);
    let reply_text = extract_assistant_reply_text(&args.finished_turn);
    let final_status = classify_finished_turn(was_stopped, &args.finished_turn, &reply_text);
    group.event_seq = group.event_seq.saturating_add(1);
    let completed_seq = group.event_seq;
    let bot_by_id: HashMap<&str, &BotRecord> =
        args.all_bots.iter().map(|b| (b.id.as_str(), b)).collect();
    let can_handoff = final_status == BotGroupTurnStatus::Completed
        && count_handoffs_for_root(&msgs, args.eff_root_seq) < MAX_HANDOFF_CHAIN_PER_ROOT;
    let handoffs = resolve_allowed_handoffs(
        can_handoff,
        &reply_text,
        &args.job.bot_id,
        args.eff_root_seq,
        &members_snapshot,
        &bot_by_id,
    );
    let root_message_id = msgs[msg_idx]
        .root_message_id
        .clone()
        .unwrap_or_else(|| msgs[msg_idx].id.clone());
    let handed_off_ids: Vec<String> = handoffs.iter().map(|h| h.bot_id.clone()).collect();
    let Some((speaker_name, speaker_avatar)) = apply_finished_turn_to_message(
        &mut msgs[msg_idx],
        &args.job.operation_id,
        args.finished_turn,
        final_status,
        &reply_text,
        handed_off_ids,
        completed_seq,
    ) else {
        return Ok(None);
    };
    let source_message = msgs[msg_idx].clone();
    append_group_message_snapshot(&group.path, thread_id, &source_message)?;
    sync_member_cursor_and_room_latest(
        group,
        args.job,
        final_status,
        args.snapshot_seq,
        &speaker_name,
        &reply_text,
    )?;
    let next_seq = msgs.last().map_or(1, |m| m.seq.saturating_add(1));
    let ctx = HandoffDispatchContext {
        engine: args.engine,
        job: args.job,
        speaker_name: &speaker_name,
        speaker_avatar: &speaker_avatar,
        root_message_id: &root_message_id,
        eff_root_seq: args.eff_root_seq,
        members_snapshot: &members_snapshot,
        bot_by_id: &bot_by_id,
    };
    let (handoff_messages, handoff_jobs) =
        append_handoff_messages(&ctx, group, next_seq, handoffs)?;
    Ok(Some(FinalizedTurnCommit {
        source_message,
        handoff_messages,
        handoff_jobs,
    }))
}

#[cfg(feature = "workspace")]
async fn finalize_completed_member_turn(
    server: &Arc<Server>,
    engine: &Arc<BotGroupEngine>,
    job: &QueuedTurnJob,
    finished_turn: Turn,
    snapshot_seq: u64,
    eff_root_seq: u64,
) {
    let group_mutex = engine.group_mutex(&job.group_id);
    let _guard = group_mutex.lock().await;
    let engine_ref = engine.clone();
    let job_clone = job.clone();
    let committed = run_group_op(server, move |groups, bots| {
        let all_bots = bots.list()?;
        let (updated, maybe_commit) =
            groups.mutate(&job_clone.group_id, None, false, |group, _| {
                commit_finished_turn_and_handoffs(
                    group,
                    CommitTurnArgs {
                        engine: &engine_ref,
                        all_bots: &all_bots,
                        job: &job_clone,
                        finished_turn,
                        snapshot_seq,
                        eff_root_seq,
                    },
                )
            })?;
        Ok((updated, maybe_commit, all_bots))
    })
    .await;

    let Ok((mut grp, Some(commit), bots)) = committed else {
        return;
    };
    for next_job in commit.handoff_jobs {
        engine.enqueue_job(next_job);
    }
    enrich_group_live_state(server, &mut grp, &bots);
    emit_message_upserted(
        server,
        job.thread_id.as_deref(),
        grp.clone(),
        commit.source_message,
        &bots,
    );
    for h_msg in commit.handoff_messages {
        emit_message_upserted(server, job.thread_id.as_deref(), grp.clone(), h_msg, &bots);
    }
    let _ = broadcast_groups_changed(server).await;
}

#[cfg(all(test, feature = "workspace"))]
pub(super) fn rotate_member_session_for_test(
    home: &Path,
    group_id: &str,
    bot_id: &str,
    old_session_id: &ThreadId,
) -> (BotGroupMember, Option<ThreadId>) {
    let groups = BotGroupRegistry::new(home.to_path_buf());
    let bots = tiechui_workspace::BotRegistry::new(home.to_path_buf());
    let group = groups.get(group_id).expect("group exists");
    let member = group
        .members
        .iter()
        .find(|m| m.bot_id == bot_id && &m.session_id == old_session_id)
        .cloned()
        .expect("member exists");
    let bot = bots
        .list()
        .expect("bots list")
        .into_iter()
        .find(|b| b.id == bot_id)
        .expect("bot exists");
    let dummy_job = QueuedTurnJob {
        group_id: group_id.to_owned(),
        thread_id: None,
        message_id: String::new(),
        operation_id: String::new(),
        bot_id: bot_id.to_owned(),
        session_id: old_session_id.clone(),
        mention_offset: None,
    };
    rotate_member_session_if_runtime_changed(home, &groups, &dummy_job, &member, &bot)
        .expect("rotate succeeds")
}
