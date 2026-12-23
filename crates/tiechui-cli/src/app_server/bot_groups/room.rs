use super::*;
use crate::bot::{
    GroupAction,
    group_cli::{RoomPost, RoomSeat},
};
use serde_json::json;
use tiechui_protocol::TaskGroupOrigin;
use tiechui_protocol::app::{
    BotGroupBudgetState as BudgetState, BotGroupContinueParams, BotGroupContinueResult,
    BotGroupIntent as Intent, BotGroupNotice as Notice, BotGroupOpenSeatKind,
    BotGroupOpenSeatParams, BotGroupRequestStatus as Status, BotGroupRequestStop as RequestStop,
    BotGroupRequestView as RequestView, BotGroupRetryTurnParams, BotGroupRetryTurnResult,
    BotGroupWorktreeEvent,
};
mod seats;
pub(in crate::app_server) use seats::open_seat;
pub(super) use seats::{keep_seat, release_seat};

const WAKE_LIMIT: u32 = 16;
const NOT_IN_TURN: &str = "只能在群聊成员的回合中使用";

fn preview_result(text: &str) -> String {
    const LIMIT: usize = 4000;
    const MARKER: &str = "…（已截断）";
    if text.chars().nth(LIMIT).is_none() {
        return text.to_owned();
    }
    let mut preview: String = text.chars().take(LIMIT - MARKER.chars().count()).collect();
    preview.push_str(MARKER);
    preview
}

pub(super) fn request_context(
    server: &Server,
    request: &BotGroupMessage,
) -> BotGroupRequestContext {
    let active = request.worktree_session_ids.iter().any(|sid| {
        server.live(sid).is_ok_and(|live| {
            let proj = lock(&live.projection);
            proj.busy() || proj.state() == LiveState::Waiting
        })
    });
    if active {
        BotGroupRequestContext::ActiveWorktree
    } else {
        BotGroupRequestContext::Turn
    }
}

impl QueuedTurnJob {
    pub(super) fn member_in<'a>(
        &self,
        members: &'a [BotGroupMember],
    ) -> Option<&'a BotGroupMember> {
        members
            .iter()
            .find(|m| m.seat_id == self.seat_id && m.session_id == self.session_id)
    }

    pub(super) fn from_turn(row: &BotGroupMessage, turn: &BotGroupTurn) -> Self {
        let request_id = match &row.notice {
            Some(Notice::Worktree { request_id, .. }) => request_id.clone(),
            _ => (row.intent == Some(Intent::Handoff)).then(|| row.id.clone()),
        };
        Self {
            group_id: row.group_id.clone(),
            thread_id: row.thread_id.clone(),
            message_id: row.id.clone(),
            operation_id: turn.operation_id.clone(),
            turn_snapshot_seq: turn.snapshot_event_seq,
            seat_id: turn.seat_id.clone(),
            session_id: turn.session_id.clone(),
            root_seq: row.root_seq.unwrap_or(row.seq),
            request_id,
            retry_stop_gen: None,
        }
    }
}

#[derive(Default)]
struct Changes {
    snapshots: Vec<BotGroupMessage>,
    jobs: Vec<QueuedTurnJob>,
    interrupt: Vec<ThreadId>,
    opened_sessions: Option<Arc<SeatSessions>>,
    release: Option<(String, ThreadId)>,
}

pub(super) struct ActiveTurn {
    job: QueuedTurnJob,
    before_turn_ids: HashSet<TurnId>,
    deferred: Vec<seats::Opening>,
}

impl ActiveTurn {
    pub(super) fn new(job: QueuedTurnJob, before_turn_ids: HashSet<TurnId>) -> Self {
        Self {
            job,
            before_turn_ids,
            deferred: Vec::new(),
        }
    }
}

impl BotGroupEngine {
    fn active_job(&self, session_id: &ThreadId) -> Option<QueuedTurnJob> {
        lock(&self.active)
            .get(session_id)
            .map(|turn| turn.job.clone())
    }

    pub(super) fn active_before_turn_ids(&self, turn: &BotGroupTurn) -> Option<HashSet<TurnId>> {
        lock(&self.active)
            .get(&turn.session_id)
            .filter(|active| {
                active.job.operation_id == turn.operation_id
                    && active.job.turn_snapshot_seq == turn.snapshot_event_seq
            })
            .map(|active| active.before_turn_ids.clone())
    }
}

struct RoomEdit<'a> {
    server: &'a Server,
    group: &'a mut BotGroupRecord,
    thread: Option<&'a str>,
    members: Vec<BotGroupMember>,
    profiles: SeatProfiles,
    rows: Vec<BotGroupMessage>,
    changes: Changes,
}

enum ActionResult {
    Reply(Value),
    OpenSeat(BotGroupOpenSeatParams),
}

impl<'a> RoomEdit<'a> {
    fn load(
        server: &'a Server,
        group: &'a mut BotGroupRecord,
        thread: Option<&'a str>,
        bots: &[BotRecord],
    ) -> BotResult<Self> {
        let members = room_members_slice(group, thread)?.to_vec();
        let rows =
            read_group_room_messages(&group.path, thread, |row| request_context(server, row))?;
        let profiles = room_profiles(&members, bots);
        Ok(Self {
            server,
            group,
            thread,
            members,
            rows,
            profiles,
            changes: Changes::default(),
        })
    }

    fn persist_snapshots(mut self, bump_revision: bool) -> BotResult<Changes> {
        BotGroupRegistry::append_room_snapshots(
            &self.group.path,
            self.thread,
            &self.changes.snapshots,
        )?;
        if let Some((seat_id, _)) = &self.changes.release {
            let cancel = CancellationToken::new();
            let frozen = freeze_member_turns_in_room(
                &self.group.path,
                self.thread,
                seat_id,
                |turn| snapshot_frozen_turn_from_session(self.server, turn, &cancel),
                &mut self.group.event_seq,
            )?;
            self.changes
                .snapshots
                .retain(|row| !frozen.iter().any(|m| m.id == row.id));
            self.changes.snapshots.extend(frozen);
            if !bump_revision {
                self.group.revision = self.group.revision.saturating_add(1);
            }
        }
        Ok(self.changes)
    }
}

async fn edit_room_snapshots<T: Send + 'static>(
    server: &Arc<Server>,
    group_id: String,
    thread_id: Option<String>,
    _guard: tokio::sync::OwnedMutexGuard<()>,
    bump_revision: bool,
    edit: impl FnOnce(&mut RoomEdit<'_>) -> BotResult<T> + Send + 'static,
) -> Result<(BotGroupRecord, T, Vec<BotGroupMessage>), rpc::Error> {
    let srv = server.clone();
    let tid = thread_id.clone();
    let (mut updated, out, changes, bots) = run_group_op(server, move |groups, bots| {
        let all = bots.list_cached()?;
        let (updated, (out, changes)) = groups.mutate_single_when(
            &group_id,
            None,
            bump_revision,
            |group| {
                let mut room = RoomEdit::load(&srv, group, tid.as_deref(), &all)?;
                let out = edit(&mut room)?;
                Ok((out, room.persist_snapshots(bump_revision)?))
            },
            |(_, changes)| changes.should_persist(bump_revision),
        )?;
        if let Some(sessions) = &changes.opened_sessions {
            sessions.release_reservations();
        }
        Ok((updated, out, changes, all))
    })
    .await?;
    let emitted = changes
        .apply_committed(server, &mut updated, thread_id, &bots, bump_revision)
        .await?;
    Ok((updated, out, emitted))
}

impl Changes {
    fn group_changed(&self, bump_revision: bool) -> bool {
        bump_revision || self.release.is_some()
    }

    fn should_persist(&self, bump_revision: bool) -> bool {
        self.group_changed(bump_revision) || !self.snapshots.is_empty()
    }

    async fn apply_committed(
        self,
        server: &Arc<Server>,
        group: &mut BotGroupRecord,
        thread_id: Option<String>,
        bots: &[BotRecord],
        bump_revision: bool,
    ) -> Result<Vec<BotGroupMessage>, rpc::Error> {
        if !self.should_persist(bump_revision) {
            return Ok(Vec::new());
        }
        let group_changed = self.group_changed(bump_revision);
        if !self.jobs.is_empty() || !self.interrupt.is_empty() {
            server
                .bot_groups
                .schedule(group, self.jobs, &self.interrupt);
        }
        interrupt_live_sessions(server, self.interrupt).await;
        if let Some((seat_id, session_id)) = self.release {
            server.force_close(&session_id).await;
            lock(&server.bot_groups.stop_generations).remove(&(
                group.id.clone(),
                thread_id.clone(),
                seat_id,
            ));
        }
        enrich_group_live_state(server, group, bots);
        let mut emitted = Vec::with_capacity(self.snapshots.len());
        for msg in self.snapshots {
            emitted.push(emit_message_upserted(
                server,
                thread_id.as_deref(),
                group.clone(),
                msg,
                bots,
            ));
        }
        if group_changed {
            emit_group_event(
                server,
                &group.id,
                thread_id.as_deref(),
                BotGroupEventKind::GroupUpdated {
                    group: Box::new(group.clone()),
                },
            );
        }
        broadcast_groups_changed(server).await?;
        Ok(emitted)
    }
}

async fn edit_room<T: Send + 'static>(
    server: &Arc<Server>,
    group_id: String,
    thread_id: Option<String>,
    bump_revision: bool,
    edit: impl FnOnce(&mut RoomEdit<'_>) -> BotResult<T> + Send + 'static,
) -> Result<(BotGroupRecord, T), rpc::Error> {
    let guard = server.bot_groups.group_mutex(&group_id).lock_owned().await;
    let (group, out, _) =
        edit_room_snapshots(server, group_id, thread_id, guard, bump_revision, edit).await?;
    Ok((group, out))
}

impl RoomEdit<'_> {
    fn save(&mut self, index: usize) {
        let row = &mut self.rows[index];
        if let Some(snapshot) = self.changes.snapshots.iter_mut().find(|s| s.id == row.id) {
            *snapshot = row.clone();
            return;
        }
        self.group.event_seq += 1;
        row.event_seq = self.group.event_seq;
        self.changes.snapshots.push(row.clone());
    }

    fn append(&mut self, row: BotGroupMessage) {
        let index = self.rows.len();
        self.rows.push(row);
        self.save(index);
    }

    fn author(&self, id: &str, name: &str) -> BotGroupAuthor {
        BotGroupAuthor::Seat {
            seat_id: id.to_owned(),
            seat_name: name.to_owned(),
            avatar: self.profiles.get(id).and_then(|s| s.avatar.clone()),
        }
    }

    fn member(&self, seat_id: &str) -> Option<&BotGroupMember> {
        self.members.iter().find(|m| m.seat_id == seat_id)
    }

    fn available(&self, seat_id: &str, root: u64) -> bool {
        self.member(seat_id)
            .is_some_and(|m| m.stopped_through_seq < root)
            && self.profiles.get(seat_id).is_some_and(|s| !s.paused)
    }

    fn row(&self, root: Option<u64>, text: String) -> BotResult<BotGroupMessage> {
        Ok(BotGroupMessage {
            id: self.server.bot_groups.mint_id("gm"),
            seq: next_group_seq(&self.rows)?,
            group_id: self.group.id.clone(),
            thread_id: self.thread.map(str::to_owned),
            author: BotGroupAuthor::System,
            content: vec![InputContent::Text { text: text.clone() }],
            text,
            refs: vec![],
            intent: None,
            to: None,
            ref_spans: vec![],
            request_view: None,
            created_at: tiechui_session::now_ms(),
            root_seq: root,
            root_message_id: root
                .and_then(|seq| self.rows.iter().find(|r| r.seq == seq))
                .map(|r| r.id.clone()),
            event_seq: 0,
            turns: vec![],
            notice: None,
            request_stop: None,
            worktree_session_ids: vec![],
            handoff_from: None,
            mention_spans: vec![],
        })
    }

    fn budget(&self, root: u64) -> (bool, bool) {
        let mut limit = WAKE_LIMIT as usize;
        let mut used = 0;
        let mut paused = false;
        for row in self.rows.iter().filter(|m| {
            m.root_seq == Some(root) || (m.seq == root && m.intent == Some(Intent::Handoff))
        }) {
            used += row
                .turns
                .iter()
                .filter(|t| t.status != BotGroupTurnStatus::Held)
                .count();
            if let Some(Notice::BudgetPaused { state, .. }) = &row.notice {
                match state {
                    BudgetState::Continued => limit += WAKE_LIMIT as usize,
                    BudgetState::Paused => paused = true,
                    BudgetState::Stopped => {}
                }
            }
        }
        (used >= limit, paused)
    }

    fn wake(&mut self, target: &str, mut row: BotGroupMessage) -> BotResult<()> {
        let member = self
            .member(target)
            .ok_or_else(|| BotError::invalid("对方不在本房间"))?;
        let seat = self
            .profiles
            .get(target)
            .filter(|b| !b.paused)
            .ok_or_else(|| BotError::invalid("群聊成员不存在或已暂停"))?;
        let root = row.root_seq;
        let (held, paused) = root.map_or((false, false), |seq| self.budget(seq));
        let mut turn = build_queued_turn(
            &self.server.bot_groups,
            self.group,
            member,
            seat,
            self.group.event_seq + 1,
        );
        if held {
            turn.status = BotGroupTurnStatus::Held;
        } else {
            self.changes
                .jobs
                .push(QueuedTurnJob::from_turn(&row, &turn));
        }
        row.turns.push(turn);
        self.append(row);
        if held && !paused {
            let mut pause = self.row(
                root,
                format!("这条消息的自动接力已达 {WAKE_LIMIT} 次，已暂停"),
            )?;
            pause.notice = Some(Notice::BudgetPaused {
                limit: WAKE_LIMIT,
                state: BudgetState::Paused,
            });
            self.append(pause);
        }
        Ok(())
    }

    fn resume(&mut self, root_id: &str) -> BotResult<u32> {
        let mut count = 0;
        for index in 0..self.rows.len() {
            let row = &mut self.rows[index];
            if row.root_message_id.as_deref() != Some(root_id) {
                continue;
            }
            let mut touched = false;
            if let Some(Notice::BudgetPaused { state, .. }) = &mut row.notice
                && *state == BudgetState::Paused
            {
                *state = BudgetState::Continued;
                touched = true;
            }
            for turn in &row.turns {
                if turn.status == BotGroupTurnStatus::Held {
                    self.changes.jobs.push(QueuedTurnJob::from_turn(row, turn));
                    count += 1;
                    touched = true;
                }
            }
            if touched {
                for turn in &mut row.turns {
                    if turn.status == BotGroupTurnStatus::Held {
                        turn.status = BotGroupTurnStatus::Queued;
                    }
                }
                self.save(index);
            }
        }
        if count == 0 {
            return Err(BotError::invalid("没有等待继续的接力"));
        }
        Ok(count)
    }

    fn locate_retry_target(
        &self,
        operation_id: &str,
    ) -> BotResult<(usize, usize, BotGroupMember, SeatProfile)> {
        let (row_index, turn_index) = self
            .rows
            .iter()
            .enumerate()
            .find_map(|(ri, row)| {
                row.turns
                    .iter()
                    .position(|t| t.operation_id == operation_id)
                    .map(|ti| (ri, ti))
            })
            .ok_or_else(|| BotError::invalid("未找到要重试的回复"))?;
        let turn = &self.rows[row_index].turns[turn_index];
        if turn.revoked {
            return Err(BotError::invalid("该成员已移出群聊，无法重试"));
        }
        if !matches!(
            turn.status,
            BotGroupTurnStatus::Failed | BotGroupTurnStatus::Interrupted
        ) {
            return Err(BotError::invalid("只能重试失败或已中断的回复"));
        }
        let member = self
            .member(&turn.seat_id)
            .cloned()
            .ok_or_else(|| BotError::invalid("该 Bot 已不在当前群聊中，无法重试"))?;
        let seat = self
            .profiles
            .get(turn.seat_id.as_str())
            .cloned()
            .ok_or_else(|| BotError::invalid("该 Bot 不存在，无法重试"))?;
        if seat.paused {
            return Err(BotError::invalid("该 Bot 已暂停，请先恢复后再重试"));
        }
        Ok((row_index, turn_index, member, seat))
    }

    fn unblock_seat_for_retry(&mut self, row_index: usize, seat_id: &str) -> BotResult<()> {
        let row = &self.rows[row_index];
        let max_stopped = row.root_seq.unwrap_or(row.seq).saturating_sub(1);
        let members = room_membership_mut(self.group, self.thread)?.members;
        if let Some(member) = members.iter_mut().find(|m| m.seat_id == seat_id) {
            member.stopped_through_seq = member.stopped_through_seq.min(max_stopped);
        }
        self.members = room_members_slice(self.group, self.thread)?.to_vec();
        Ok(())
    }

    fn retry_turn(
        &mut self,
        operation_id: &str,
        selection: Option<BotGroupModelOverride>,
    ) -> BotResult<()> {
        let (row_index, turn_index, member, seat) = self.locate_retry_target(operation_id)?;
        let seat_id = member.seat_id.clone();
        if let Some(selection) = selection {
            self.group
                .model_overrides
                .insert(seat_id.clone(), selection);
        }
        let seat = seat.with_model_override(self.group.model_overrides.get(&seat_id));
        self.unblock_seat_for_retry(row_index, &seat_id)?;

        let next_event_seq = self.group.event_seq.saturating_add(1);
        let retry_stop_gen =
            self.server
                .bot_groups
                .stop_generation(&self.group.id, self.thread, &seat_id);
        let row = &mut self.rows[row_index];
        reset_turn_for_retry(&mut row.turns[turn_index], seat, member, next_event_seq);
        row.request_stop = None;
        let mut job = QueuedTurnJob::from_turn(row, &row.turns[turn_index]);
        job.retry_stop_gen = Some(retry_stop_gen);
        self.changes.jobs.push(job);
        self.save(row_index);
        self.reconcile_requests(None)
    }
}

fn reset_turn_for_retry(
    turn: &mut BotGroupTurn,
    seat: SeatProfile,
    member: BotGroupMember,
    snapshot_event_seq: u64,
) {
    set_turn_seat(turn, seat);
    turn.session_id = member.session_id;
    turn.session_path = member.session_path;
    turn.session_turn_id = None;
    turn.submission_id = None;
    turn.handoff = None;
    turn.reply = None;
    turn.error = None;
    turn.handed_off.clear();
    turn.completed_event_seq = None;
    turn.completed_at = None;
    turn.frozen_turn = None;
    turn.mention_spans.clear();
    turn.status = BotGroupTurnStatus::Queued;
    turn.snapshot_event_seq = snapshot_event_seq;
}

pub(super) async fn continue_root(server: &Arc<Server>, params: Value) -> Reply {
    super::super::bots::require_bots_enabled(server)?;
    let p: BotGroupContinueParams = parse(params)?;
    let (group, resumed) = edit_room(server, p.group_id, p.thread_id, false, move |room| {
        room.resume(&p.root_message_id)
    })
    .await?;
    value(BotGroupContinueResult { group, resumed })
}

pub(super) async fn retry_turn(server: &Arc<Server>, params: Value) -> Reply {
    super::super::bots::require_bots_enabled(server)?;
    let p: BotGroupRetryTurnParams = parse(params)?;
    let selection = validated_model_override(server, p.runtime, p.model)?;
    let op_id = p.operation_id.clone();
    let guard = server
        .bot_groups
        .group_mutex(&p.group_id)
        .lock_owned()
        .await;
    let (group, (), emitted) = edit_room_snapshots(
        server,
        p.group_id,
        p.thread_id,
        guard,
        selection.is_some(),
        move |room| room.retry_turn(&p.operation_id, selection),
    )
    .await?;
    let message = emitted
        .into_iter()
        .find(|m| m.turns.iter().any(|t| t.operation_id == op_id))
        .ok_or_else(|| internal("重试后未生成消息快照"))?;
    let turn = message
        .turns
        .iter()
        .find(|t| t.operation_id == op_id)
        .cloned()
        .ok_or_else(|| internal("重试后未找到目标回合"))?;
    value(BotGroupRetryTurnResult {
        group,
        message,
        turn,
    })
}

pub(in crate::app_server) async fn link_worktree(
    server: &Arc<Server>,
    caller: &str,
    worker: &ThreadId,
) -> Result<(), String> {
    let Some(job) = server.bot_groups.active_job(&ThreadId(caller.to_owned())) else {
        return Ok(());
    };
    let Some(id) = job.request_id else {
        return Ok(());
    };
    let worker = worker.clone();
    edit_room(server, job.group_id, job.thread_id, false, move |room| {
        if let Some(i) = room.rows.iter().position(|m| {
            m.id == id
                && m.intent == Some(Intent::Handoff)
                && m.request_view
                    .as_ref()
                    .is_some_and(|r| r.status == Status::Open)
        }) {
            room.rows[i].worktree_session_ids.push(worker);
            room.save(i);
        }
        Ok(())
    })
    .await
    .map(|_| ())
    .map_err(|err| err.message)
}

pub(in crate::app_server) struct WorktreeWake {
    pub worker: ThreadId,
    pub branch: String,
    pub status: &'static str,
    pub summary: Option<String>,
    pub text: String,
}

fn build_worktree_notice(
    target: &str,
    seat_name: &str,
    wake: &WorktreeWake,
    request_id: Option<String>,
) -> Notice {
    Notice::Worktree {
        seat_id: target.to_owned(),
        seat_name: seat_name.to_owned(),
        worker_session_id: wake.worker.clone(),
        branch: wake.branch.clone(),
        status: wake.status.into(),
        request_id,
        event: if wake.summary.is_some() {
            BotGroupWorktreeEvent::Completed
        } else {
            BotGroupWorktreeEvent::Waiting
        },
    }
}

struct WorktreeLinkedRequest {
    root: Option<u64>,
    request_id: Option<String>,
    refs: Vec<u64>,
    stopped: bool,
}

impl RoomEdit<'_> {
    fn detach_worktree_request(
        &mut self,
        target: &str,
        worker: &ThreadId,
        completed: bool,
    ) -> WorktreeLinkedRequest {
        let linked = self.rows.iter().position(|m| {
            m.to.as_deref() == Some(target) && m.worktree_session_ids.contains(worker)
        });
        if let Some(i) = linked
            && completed
        {
            self.rows[i]
                .worktree_session_ids
                .retain(|sid| sid != worker);
            self.save(i);
        }
        let Some(request) = linked.map(|i| &self.rows[i]) else {
            return WorktreeLinkedRequest {
                root: None,
                request_id: None,
                refs: Vec::new(),
                stopped: false,
            };
        };
        WorktreeLinkedRequest {
            root: request.root_seq,
            request_id: Some(request.id.clone()),
            refs: vec![request.seq],
            stopped: request.request_stop.is_some(),
        }
    }

    fn can_wake_for_worktree(&self, target: &str, root: Option<u64>) -> bool {
        self.available(target, root.unwrap_or(u64::MAX))
            && super::super::bots::bots_enabled_for_home(&self.server.home)
    }

    fn record_stopped_worktree_summary(
        &mut self,
        target: &str,
        seat_name: &str,
        linked: WorktreeLinkedRequest,
        notice: Notice,
        status: &str,
        summary: String,
    ) -> BotResult<()> {
        let mut row = self.row(linked.root, summary)?;
        row.author = self.author(target, seat_name);
        row.intent = Some(if status == "completed" {
            Intent::Done
        } else {
            Intent::Blocked
        });
        row.refs = linked.refs;
        row.notice = Some(notice);
        self.append(row);
        self.reconcile_requests(None)
    }

    fn deliver_worktree_notice(
        &mut self,
        target: &str,
        seat_name: &str,
        linked: WorktreeLinkedRequest,
        notice: Notice,
        wake: WorktreeWake,
    ) -> BotResult<()> {
        if linked.stopped {
            if let Some(summary) = wake.summary {
                self.record_stopped_worktree_summary(
                    target,
                    seat_name,
                    linked,
                    notice,
                    wake.status,
                    summary,
                )?;
            }
            return Ok(());
        }
        let mut row = self.row(linked.root, wake.text)?;
        row.refs = linked.refs;
        row.notice = Some(notice);
        self.wake(target, row)?;
        self.reconcile_requests(None)
    }

    fn apply_worktree_wake(&mut self, target: &str, wake: WorktreeWake) -> BotResult<bool> {
        if self.member(target).is_none() {
            return Ok(false);
        }
        let linked = self.detach_worktree_request(target, &wake.worker, wake.summary.is_some());
        if !linked.stopped && !self.can_wake_for_worktree(target, linked.root) {
            return Ok(true);
        }
        let Some(seat_name) = self.profiles.get(target).map(|bot| bot.name.clone()) else {
            return Ok(false);
        };
        let notice = build_worktree_notice(target, &seat_name, &wake, linked.request_id.clone());
        self.deliver_worktree_notice(target, &seat_name, linked, notice, wake)?;
        Ok(true)
    }
}

pub(in crate::app_server) async fn worktree_wake(
    server: &Arc<Server>,
    origin: TaskGroupOrigin,
    seat_id: String,
    wake: WorktreeWake,
) -> Result<bool, String> {
    let target = seat_id.clone();
    let result = edit_room(
        server,
        origin.group_id.clone(),
        origin.thread_id.clone(),
        false,
        move |room| room.apply_worktree_wake(&target, wake),
    )
    .await;
    match result {
        Ok((_, delivered)) => Ok(delivered),
        Err(err) => {
            let present = run_group_op(server, move |groups, _| {
                has_wake_member(
                    groups,
                    &origin.group_id,
                    origin.thread_id.as_deref(),
                    &seat_id,
                )
            })
            .await
            .map_err(|e| e.message)?;
            if present { Err(err.message) } else { Ok(false) }
        }
    }
}

fn result_recipient(row: &BotGroupMessage) -> Option<(u64, String)> {
    let BotGroupAuthor::Seat { seat_id, .. } = &row.author else {
        return None;
    };
    let view = row.request_view.as_ref()?;
    (!view.late && !matches!(view.status, Status::Open | Status::Canceled))
        .then(|| (row.root_seq.unwrap_or(row.seq), seat_id.clone()))
}

impl RoomEdit<'_> {
    fn project_requests(&mut self) -> HashMap<u64, u64> {
        tiechui_workspace::compute_group_request_views(&mut self.rows, |row| {
            request_context(self.server, row)
        })
    }

    fn reconcile_requests(&mut self, finished: Option<&QueuedTurnJob>) -> BotResult<()> {
        let previous: Vec<_> = self
            .rows
            .iter_mut()
            .map(|m| m.request_view.take())
            .collect();
        let mut result_refs = self.project_requests();
        let mut recipients = HashSet::new();
        if let Some(job) = finished {
            if self.should_release(&job.seat_id, &result_refs) {
                self.release_seat(&job.seat_id)?;
                result_refs = self.project_requests();
            } else {
                recipients.insert((job.root_seq, job.seat_id.clone()));
            }
        }
        for (i, before) in previous.into_iter().enumerate() {
            let row = &self.rows[i];
            if row.request_view == before {
                continue;
            }
            if let Some(recipient) = result_recipient(row) {
                recipients.insert(recipient);
            }
            self.save(i);
        }
        for (root, seat_id) in recipients {
            self.deliver_results(root, &seat_id, &result_refs)?;
        }
        Ok(())
    }

    fn has_active_turn_for_root(&self, root: u64, seat_id: &str) -> bool {
        lock(&self.server.bot_groups.active).values().any(|active| {
            let j = &active.job;
            j.group_id == self.group.id
                && j.thread_id.as_deref() == self.thread
                && j.root_seq == root
                && j.seat_id == seat_id
        })
    }

    fn collect_pending_peer_results(&self, root: u64, from: &str) -> Option<Vec<usize>> {
        let mut delivered = HashMap::new();
        let mut pending = Vec::new();
        for (index, row) in self.rows.iter().enumerate().rev() {
            if row.root_seq.unwrap_or(row.seq) != root {
                continue;
            }
            if row_has_live_turn(row, from) {
                return None;
            }
            record_delivered_peer_results(&mut delivered, row, from);
            let Some(view) = &row.request_view else {
                continue;
            };
            if !is_undelivered_request(row, view, from, &delivered) {
                continue;
            }
            if view.status == Status::Open {
                return None;
            }
            pending.push(index);
        }
        pending.reverse();
        Some(pending)
    }

    fn build_peer_results_payload(
        &self,
        pending: &[usize],
        result_refs: &HashMap<u64, u64>,
    ) -> (String, Vec<String>, Vec<u64>) {
        let mut text = String::from("本轮请求的结果已到齐：");
        let mut request_ids = Vec::with_capacity(pending.len());
        let mut refs = Vec::with_capacity(pending.len());
        for &index in pending {
            let request = &self.rows[index];
            let Some(view) = request.request_view.as_ref() else {
                continue;
            };
            text.push_str(&format_peer_results_line(request, view));
            request_ids.push(request.id.clone());
            let seq = result_refs[&request.seq];
            if !refs.contains(&seq) {
                refs.push(seq);
            }
        }
        (text, request_ids, refs)
    }

    fn deliver_results(
        &mut self,
        root: u64,
        from: &str,
        result_refs: &HashMap<u64, u64>,
    ) -> BotResult<()> {
        if !self.available(from, root) || self.has_active_turn_for_root(root, from) {
            return Ok(());
        }
        let Some(pending) = self.collect_pending_peer_results(root, from) else {
            return Ok(());
        };
        if pending.is_empty() {
            return Ok(());
        }
        let (text, request_ids, refs) = self.build_peer_results_payload(&pending, result_refs);
        let mut row = self.row(Some(root), text)?;
        row.refs = refs;
        row.notice = Some(Notice::PeerResults {
            seat_id: from.to_owned(),
            seat_name: self.profiles[from].name.clone(),
            request_ids,
        });
        self.wake(from, row)
    }

    fn require_active_member(&self, job: &QueuedTurnJob) -> BotResult<()> {
        if job.member_in(&self.members).is_none()
            || lock(&self.server.bot_groups.active)
                .get(&job.session_id)
                .is_none_or(|active| {
                    active.job.operation_id != job.operation_id
                        || active.job.turn_snapshot_seq != job.turn_snapshot_seq
                })
            || self
                .profiles
                .get(job.seat_id.as_str())
                .is_none_or(|bot| bot.paused)
        {
            return Err(BotError::invalid(NOT_IN_TURN));
        }
        Ok(())
    }

    fn group_action(
        &mut self,
        job: &QueuedTurnJob,
        action: GroupAction,
    ) -> BotResult<ActionResult> {
        self.require_active_member(job)?;
        if is_job_stopped_in_room(&self.server.bot_groups, &self.members, job)
            && !matches!(
                &action,
                GroupAction::Post(RoomPost {
                    intent: Some(Intent::Done | Intent::Blocked),
                    ..
                })
            )
        {
            return Err(BotError::invalid(NOT_IN_TURN));
        }
        match action {
            GroupAction::Read(query) => {
                let history = tiechui_workspace::read_group_history(&self.rows, query)?;
                Ok(ActionResult::Reply(json!({"history":history})))
            }
            GroupAction::Post(post) => self.post(job, post).map(ActionResult::Reply),
            GroupAction::Seat(seat) => Ok(ActionResult::OpenSeat(BotGroupOpenSeatParams {
                group_id: job.group_id.clone(),
                thread_id: job.thread_id.clone(),
                kind: self.resolve_seat_request(seat)?,
            })),
        }
    }

    fn resolve_seat_request(&self, seat: RoomSeat) -> BotResult<BotGroupOpenSeatKind> {
        Ok(match seat {
            RoomSeat::Fork { from, brief } => BotGroupOpenSeatKind::Fork {
                from_seat_id: self.resolve_seat(&from)?,
                brief,
            },
            RoomSeat::Batch { from, briefs } => BotGroupOpenSeatKind::Batch {
                from_seat_id: self.resolve_seat(&from)?,
                briefs,
            },
            RoomSeat::Cold {
                name,
                brief,
                runtime,
                model,
                permission_mode,
            } => BotGroupOpenSeatKind::Cold {
                name,
                brief,
                runtime,
                model,
                permission_mode,
            },
        })
    }

    fn post(&mut self, job: &QueuedTurnJob, post: RoomPost) -> BotResult<Value> {
        if post.text.trim().is_empty() {
            return Err(BotError::invalid("消息正文不能为空"));
        }
        let is_request = matches!(post.intent, Some(Intent::Ask | Intent::Handoff));
        if is_request != post.to.is_some() {
            return Err(BotError::invalid("只有提问和交办需要指定目标成员 to"));
        }
        let (row, reported) = self.member_post(job, post.text, post.intent, &post.refs)?;
        let index = self.rows.len();
        if let Some(to) = post.to {
            self.post_request(&job.seat_id, &to, job.root_seq, row)?;
        } else {
            self.append(row);
        }
        self.reconcile_requests(None)?;
        let posted = &self.rows[index];
        let mut result = json!({"id": posted.id, "seq": posted.seq});
        if let Some(view) = &self.rows[reported.unwrap_or(index)].request_view {
            result["status"] = json!(view.status);
        }
        Ok(result)
    }

    fn member_post(
        &self,
        job: &QueuedTurnJob,
        text: String,
        intent: Option<Intent>,
        explicit_refs: &[u64],
    ) -> BotResult<(BotGroupMessage, Option<usize>)> {
        let mut refs = resolve_group_refs(&self.rows, &text, explicit_refs);
        let (root, reported) = if matches!(intent, Some(Intent::Done | Intent::Blocked)) {
            let index = self.reported_request(&job.seat_id, &refs)?;
            let request = &self.rows[index];
            (request.root_seq.unwrap_or(request.seq), Some(index))
        } else {
            if let Some(trigger) = self.rows.iter().find(|m| m.id == job.message_id)
                && !refs.contains(&trigger.seq)
            {
                refs.insert(0, trigger.seq);
            }
            (job.root_seq, None)
        };
        let mut row = self.row(Some(root), text)?;
        row.author = self.author(&job.seat_id, &self.profiles[&job.seat_id].name);
        row.intent = intent;
        row.refs = refs;
        Ok((row, reported))
    }

    fn reported_request(&self, seat_id: &str, refs: &[u64]) -> BotResult<usize> {
        let mut reported = None;
        for (i, row) in self
            .rows
            .iter()
            .enumerate()
            .filter(|(_, m)| refs.contains(&m.seq))
        {
            let Some(view) = &row.request_view else {
                continue;
            };
            if row.to.as_deref() != Some(seat_id) {
                return Err(BotError::invalid("只能回报交给你的请求"));
            }
            if view.status != Status::Open && row.request_stop.is_none() {
                return Err(BotError::invalid("请求已结束"));
            }
            reported.get_or_insert(i);
        }
        reported.ok_or_else(|| BotError::invalid("只能回报交给你的请求，请用 refs 引用提问或交办"))
    }

    fn resolve_seat(&self, selector: &str) -> BotResult<String> {
        let selector = selector.trim();
        self.members
            .iter()
            .find(|m| {
                m.seat_id == selector
                    || self
                        .profiles
                        .get(&m.seat_id)
                        .is_some_and(|s| s.name == selector)
            })
            .map(|m| m.seat_id.clone())
            .ok_or_else(|| BotError::invalid("对方不在本房间"))
    }

    fn post_request(
        &mut self,
        seat_id: &str,
        to: &str,
        root: u64,
        mut row: BotGroupMessage,
    ) -> BotResult<()> {
        let target = self.resolve_seat(to)?;
        if target == seat_id {
            return Err(BotError::invalid("不能向自己提问或交办"));
        }
        if !self.available(&target, root) {
            return Err(BotError::invalid("群聊成员已暂停或已被停止"));
        }
        row.to = Some(target.clone());
        self.wake(&target, row)
    }

    fn stop(&mut self, filter: Option<&str>) -> BotResult<()> {
        let cutoff = next_group_seq(&self.rows)? - 1;
        let (interrupt, stopped_bots) = advance_stopped_seq_for_members(
            room_membership_mut(self.group, self.thread)?.members,
            filter,
            cutoff,
        );
        self.changes.interrupt = interrupt;
        self.server
            .bot_groups
            .bump_stop_generations(&self.group.id, self.thread, &stopped_bots);
        self.members = room_members_slice(self.group, self.thread)?.to_vec();
        for index in 0..self.rows.len() {
            let m = &mut self.rows[index];
            if m.root_seq.unwrap_or(m.seq) > cutoff {
                continue;
            }
            let mut touched = interrupt_pending_turns(m, filter);
            if filter.is_none()
                && let Some(Notice::BudgetPaused { state, .. }) = &mut m.notice
                && *state == BudgetState::Paused
            {
                *state = BudgetState::Stopped;
                touched = true;
            }
            if m.request_view
                .as_ref()
                .is_some_and(|view| view.status == Status::Open)
                && filter.is_none_or(|target| m.to.as_deref() == Some(target))
            {
                m.request_stop = Some(if filter.is_none() {
                    RequestStop::Room {
                        through_seq: cutoff,
                    }
                } else {
                    RequestStop::Member {
                        through_seq: cutoff,
                    }
                });
                touched = true;
            }
            if touched {
                self.save(index);
            }
        }
        Ok(())
    }
}

pub(super) async fn stop(server: &Arc<Server>, params: Value) -> Reply {
    let p: BotGroupStopParams = parse(params)?;
    let (group, ()) = edit_room(server, p.group_id, p.thread_id, true, move |room| {
        room.stop(p.seat_id.as_deref())?;
        room.reconcile_requests(None)
    })
    .await?;
    value(group)
}

pub(in crate::app_server) async fn group_action(
    server: &Arc<Server>,
    caller: &str,
    action: GroupAction,
) -> Result<Value, String> {
    let sid = ThreadId(caller.to_owned());
    let job = server.bot_groups.active_job(&sid).ok_or(NOT_IN_TURN)?;
    let (_, result) = edit_room(
        server,
        job.group_id.clone(),
        job.thread_id.clone(),
        false,
        move |room| room.group_action(&job, action),
    )
    .await
    .map_err(|e| e.message)?;
    match result {
        ActionResult::Reply(value) => Ok(value),
        ActionResult::OpenSeat(params) => {
            let opened = open_seat(server, params, Some(&sid))
                .await
                .map_err(|e| e.message)?;
            Ok(json!({"seat_ids":opened["seat_ids"]}))
        }
    }
}

impl RoomEdit<'_> {
    fn record_late_result(
        &mut self,
        job: &QueuedTurnJob,
        seat_name: &str,
        intent: Intent,
        text: String,
    ) -> BotResult<()> {
        let id = job.request_id.as_ref().unwrap_or(&job.message_id);
        if let Some(request) = self
            .rows
            .iter()
            .find(|m| &m.id == id && m.request_stop.is_some())
        {
            let mut row = self.row(Some(job.root_seq), text)?;
            row.author = self.author(&job.seat_id, seat_name);
            row.intent = Some(intent);
            row.refs.push(request.seq);
            self.append(row);
        }
        Ok(())
    }

    fn record_late_turn_outcome(
        &mut self,
        job: &QueuedTurnJob,
        name: &str,
        stopped: bool,
        outcome: BotGroupTurnStatus,
        reply: String,
        late_error: Option<String>,
    ) -> BotResult<()> {
        if stopped && outcome == BotGroupTurnStatus::Completed {
            self.record_late_result(job, name, Intent::Done, reply)?;
        } else if let Some(text) = late_error {
            self.record_late_result(job, name, Intent::Blocked, text)?;
        }
        Ok(())
    }

    fn wake_handoff_targets(
        &mut self,
        job: &QueuedTurnJob,
        name: &str,
        source_seq: Option<u64>,
        handoffs: Vec<tiechui_workspace::ReplyHandoffTarget>,
    ) -> BotResult<()> {
        let Some(source_seq) = source_seq else {
            return Ok(());
        };
        for target in handoffs {
            let seat = &self.profiles[&target.seat_id];
            let mut relay = self.row(Some(job.root_seq), format!("{name} 点名 {}", seat.name))?;
            relay.id = format!("handoff:{}:{}", job.operation_id, target.seat_id);
            relay.author = self.author(&job.seat_id, name);
            relay.refs.push(source_seq);
            relay.handoff_from = Some(BotGroupHandoffSource {
                seat_id: job.seat_id.clone(),
                seat_name: name.to_owned(),
                target_seat_id: target.seat_id.clone(),
                target_seat_name: seat.name.clone(),
                mention_offset: Some(target.mention_byte_offset),
            });
            self.wake(&target.seat_id, relay)?;
        }
        Ok(())
    }

    fn classify_turn_finish(&self, job: &QueuedTurnJob, turn: &Turn) -> TurnFinishOutcome {
        let reply = extract_assistant_reply_text(turn);
        let stopped = is_job_stopped_in_room(&self.server.bot_groups, &self.members, job);
        let outcome = classify_finished_turn(turn, &reply);
        let status = if stopped {
            BotGroupTurnStatus::Interrupted
        } else {
            outcome
        };
        let late_error = (stopped && outcome == BotGroupTurnStatus::Failed)
            .then(|| turn.error.clone())
            .flatten();
        let handoffs = resolve_allowed_handoffs(
            status == BotGroupTurnStatus::Completed,
            &reply,
            &job.seat_id,
            job.root_seq,
            &self.members,
            &self.profiles,
        );
        TurnFinishOutcome {
            reply,
            stopped,
            outcome,
            status,
            late_error,
            handoffs,
        }
    }

    fn sync_finished_row(
        &mut self,
        row_index: usize,
        turn_index: usize,
        job: &QueuedTurnJob,
        status: BotGroupTurnStatus,
        snapshot_seq: u64,
        reply: &str,
    ) -> BotResult<(String, Option<u64>)> {
        assign_group_turn_seq(&mut self.rows, row_index, turn_index)?;
        self.save(row_index);
        let row = &self.rows[row_index];
        let name = row.turns[turn_index].seat_name.clone();
        let source_seq = row.turns[turn_index].seq;
        let show_latest = row.intent.is_none() && row.notice.is_none();
        sync_member_cursor_and_room_latest(
            self.group,
            job,
            status,
            snapshot_seq,
            &name,
            show_latest.then_some(reply),
        )?;
        Ok((name, source_seq))
    }

    fn finish(&mut self, job: &QueuedTurnJob, turn: Turn, snapshot_seq: u64) -> BotResult<()> {
        let Some(i) = self.rows.iter().position(|m| m.id == job.message_id) else {
            return Ok(());
        };
        let finished = self.classify_turn_finish(job, &turn);
        let Some(turn_index) = apply_finished_turn_to_message(
            &mut self.rows[i],
            FinishedTurnPatch {
                operation_id: &job.operation_id,
                turn_snapshot_seq: job.turn_snapshot_seq,
                finished_turn: turn,
                final_status: finished.status,
                reply_text: &finished.reply,
                handed_off: finished
                    .handoffs
                    .iter()
                    .map(|h| h.seat_id.clone())
                    .collect(),
                completed_seq: self.group.event_seq + 1,
            },
        ) else {
            return Ok(());
        };
        let (name, source_seq) = self.sync_finished_row(
            i,
            turn_index,
            job,
            finished.status,
            snapshot_seq,
            &finished.reply,
        )?;
        self.record_late_turn_outcome(
            job,
            &name,
            finished.stopped,
            finished.outcome,
            finished.reply,
            finished.late_error,
        )?;
        self.reconcile_requests(Some(job))?;
        self.wake_handoff_targets(job, &name, source_seq, finished.handoffs)
    }
}

struct TurnFinishOutcome {
    reply: String,
    stopped: bool,
    outcome: BotGroupTurnStatus,
    status: BotGroupTurnStatus,
    late_error: Option<String>,
    handoffs: Vec<tiechui_workspace::ReplyHandoffTarget>,
}

fn row_has_live_turn(row: &BotGroupMessage, seat_id: &str) -> bool {
    row.turns.iter().any(|t| {
        t.seat_id == seat_id
            && matches!(
                t.status,
                BotGroupTurnStatus::Running | BotGroupTurnStatus::Waiting
            )
    })
}

fn record_delivered_peer_results<'a>(
    delivered: &mut HashMap<&'a str, u64>,
    row: &'a BotGroupMessage,
    from: &str,
) {
    let Some(Notice::PeerResults {
        seat_id,
        request_ids,
        ..
    }) = &row.notice
    else {
        return;
    };
    if seat_id != from {
        return;
    }
    let event = row
        .turns
        .first()
        .map_or(row.event_seq, |t| t.snapshot_event_seq);
    for id in request_ids {
        delivered.entry(id.as_str()).or_insert(event);
    }
}

fn is_undelivered_request(
    row: &BotGroupMessage,
    view: &RequestView,
    from: &str,
    delivered: &HashMap<&str, u64>,
) -> bool {
    if view.status == Status::Canceled {
        return false;
    }
    if !matches!(&row.author, BotGroupAuthor::Seat { seat_id, .. } if seat_id == from) {
        return false;
    }
    !delivered.get(row.id.as_str()).is_some_and(|&event| {
        row.turns
            .first()
            .is_none_or(|turn| turn.snapshot_event_seq <= event)
    })
}

fn request_status_label(status: Status) -> &'static str {
    match status {
        Status::Answered => "已回答",
        Status::Done => "已完成",
        Status::Blocked => "受阻",
        Status::Unanswered => "未作答",
        Status::Canceled | Status::Open => unreachable!(),
    }
}

fn format_peer_results_line(request: &BotGroupMessage, view: &RequestView) -> String {
    let kind = if request.intent == Some(Intent::Ask) {
        "提问"
    } else {
        "交办"
    };
    let label = request_status_label(view.status);
    let result = preview_result(view.result.as_deref().unwrap_or("（无文本回复）"))
        .replace(['\r', '\n'], " ");
    let name = request
        .turns
        .first()
        .map(|t| t.seat_name.as_str())
        .or(request.to.as_deref())
        .unwrap_or_default();
    format!("\n- {kind} · {name} · {label}：{result}")
}

pub(super) async fn update_in_progress(
    server: &Arc<Server>,
    job: &QueuedTurnJob,
    update: impl FnOnce(&mut BotGroupTurn) + Send + 'static,
) {
    let group_id = job.group_id.clone();
    let thread_id = job.thread_id.clone();
    let job = job.clone();
    if let Err(err) = edit_room(
        server,
        group_id.clone(),
        thread_id.clone(),
        false,
        move |room| {
            let Some(i) = room.rows.iter().position(|m| m.id == job.message_id) else {
                return Ok(());
            };
            if let Some(turn) = room.rows[i].turns.iter_mut().find(|t| {
                t.operation_id == job.operation_id
                    && t.snapshot_event_seq == job.turn_snapshot_seq
                    && t.completed_at.is_none()
            }) {
                update(turn);
                room.save(i);
            }
            Ok(())
        },
    )
    .await
    {
        eprintln!(
            "chui: failed to update in-progress group turn ({group_id}/{}): {}",
            thread_id.as_deref().unwrap_or("main"),
            err.message
        );
    }
}

impl RoomEdit<'_> {
    fn apply_deferred_forks(
        &mut self,
        job: &QueuedTurnJob,
        deferred: Result<Vec<seats::OpenedSeat>, rpc::Error>,
        sessions: Arc<SeatSessions>,
    ) -> BotResult<()> {
        match deferred {
            Ok(opened) if !opened.is_empty() => {
                self.open_seats(Some(job), opened, sessions)?;
            }
            Err(err) => {
                let row = self.row(Some(job.root_seq), format!("分叉失败：{}", err.message))?;
                self.append(row);
            }
            _ => {}
        }
        Ok(())
    }
}

pub(super) async fn finish_turn(
    server: &Arc<Server>,
    job: &QueuedTurnJob,
    live: &Arc<Live>,
    turn: Turn,
    snapshot_seq: u64,
) {
    let guard = server
        .bot_groups
        .group_mutex(&job.group_id)
        .lock_owned()
        .await;
    let active = lock(&server.bot_groups.active).remove(&job.session_id);
    SeatSessions::open(server, async |sessions| {
        let deferred = match active {
            Some(active)
                if !active.deferred.is_empty()
                    && turn.status != TurnStatus::Interrupted
                    && !is_job_stopped_now(server, job).await =>
            {
                seats::fork_seats(server, live, &sessions, active.deferred).await
            }
            _ => Ok(Vec::new()),
        };
        if deferred.is_err() && server.shutdown.is_cancelled() {
            return;
        }
        let job = job.clone();
        if let Err(err) = edit_room_snapshots(
            server,
            job.group_id.clone(),
            job.thread_id.clone(),
            guard,
            deferred.as_ref().is_ok_and(|seats| !seats.is_empty()),
            move |room| {
                room.apply_deferred_forks(&job, deferred, sessions)?;
                room.finish(&job, turn, snapshot_seq)
            },
        )
        .await
        {
            eprintln!("chui: failed to finish group turn: {}", err.message);
        }
    })
    .await;
}

pub(super) async fn end_job(
    server: &Arc<Server>,
    job: &QueuedTurnJob,
    status: BotGroupTurnStatus,
    error: Option<String>,
    attempted_seat: Option<SeatProfile>,
) {
    let group_id = job.group_id.clone();
    let thread_id = job.thread_id.clone();
    let job = job.clone();
    if let Err(err) = edit_room(
        server,
        group_id.clone(),
        thread_id.clone(),
        false,
        move |room| {
            let Some(i) = room.rows.iter().position(|m| m.id == job.message_id) else {
                return Ok(());
            };
            let Some(turn) = room.rows[i]
                .turns
                .iter_mut()
                .find(|t| t.operation_id == job.operation_id)
            else {
                return Ok(());
            };
            if turn.revoked || turn.snapshot_event_seq != job.turn_snapshot_seq {
                return Ok(());
            }
            if turn.completed_at.is_none() {
                if let Some(seat) = attempted_seat {
                    set_turn_seat(turn, seat);
                }
                turn.status = status;
                turn.error = error;
                turn.completed_at = Some(tiechui_session::now_ms());
                room.save(i);
            } else if let Some(text) = error {
                let name = turn.seat_name.clone();
                room.record_late_result(&job, &name, Intent::Blocked, text)?;
            }
            room.reconcile_requests(Some(&job))
        },
    )
    .await
    {
        eprintln!(
            "chui: failed to end group turn ({group_id}/{}): {}",
            thread_id.as_deref().unwrap_or("main"),
            err.message
        );
    }
}
