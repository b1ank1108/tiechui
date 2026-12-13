use super::*;
use crate::bot::{GroupAction, ReportStatus};
use serde_json::json;
use tiechui_protocol::app::{
    BotGroupBudgetState as BudgetState, BotGroupContinueParams, BotGroupContinueResult,
    BotGroupNotice as Notice, BotGroupPeerRequest as Request, BotGroupPeerRequestKind as Kind,
    BotGroupPeerRequestStatus as Status, BotGroupRetryTurnParams, BotGroupRetryTurnResult,
    BotGroupWorktreeEvent,
};
use tiechui_protocol::bot_items::BotItemGroupOrigin;
use tiechui_workspace::BotItemSessionOrigin;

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

fn has_active_worker(server: &Server, request: &Request) -> bool {
    request.worktree_session_ids.iter().any(|sid| {
        server.live(sid).is_ok_and(|live| {
            let proj = lock(&live.projection);
            proj.busy() || proj.state() == LiveState::Waiting
        })
    })
}

impl QueuedTurnJob {
    pub(super) fn from_turn(row: &BotGroupMessage, turn: &BotGroupTurn) -> Self {
        let request_id = match &row.notice {
            Some(Notice::Worktree { request_id, .. }) => request_id.clone(),
            _ => row.peer_request.as_ref().map(|r| r.id.clone()),
        };
        Self {
            group_id: row.group_id.clone(),
            thread_id: row.thread_id.clone(),
            message_id: row.id.clone(),
            operation_id: turn.operation_id.clone(),
            turn_snapshot_seq: turn.snapshot_event_seq,
            bot_id: turn.bot_id.clone(),
            session_id: turn.session_id.clone(),
            mention_offset: row.handoff_from.as_ref().and_then(|h| h.mention_offset),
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
}

struct RoomEdit<'a> {
    server: &'a Server,
    group: &'a mut BotGroupRecord,
    thread: Option<&'a str>,
    members: Vec<BotGroupMember>,
    bots: HashMap<&'a str, &'a BotRecord>,
    rows: Vec<BotGroupMessage>,
    changes: Changes,
}

async fn edit_room_snapshots<T: Send + 'static>(
    server: &Arc<Server>,
    group_id: String,
    thread_id: Option<String>,
    stop: bool,
    edit: impl FnOnce(&mut RoomEdit<'_>) -> BotResult<T> + Send + 'static,
) -> Result<(BotGroupRecord, T, Vec<BotGroupMessage>), rpc::Error> {
    let mutex = server.bot_groups.group_mutex(&group_id);
    let _guard = mutex.lock().await;
    let srv = server.clone();
    let tid = thread_id.clone();
    let ((mut updated, (out, changes)), bots) = run_group_op(server, move |groups, bots| {
        let all = bots.list()?;
        let result = groups.mutate_when(
            &group_id,
            None,
            stop,
            |group, _| {
                let thread = tid.as_deref();
                let members = room_members_slice(group, thread)?.to_vec();
                let rows = read_group_room_messages(&group.path, thread)?;
                let mut room = RoomEdit {
                    server: &srv,
                    group,
                    thread,
                    members,
                    rows,
                    bots: all.iter().map(|b| (b.id.as_str(), b)).collect(),
                    changes: Changes::default(),
                };
                let out = edit(&mut room)?;
                for row in &room.changes.snapshots {
                    append_group_message_snapshot(&room.group.path, thread, row)?;
                }
                Ok((out, room.changes))
            },
            |(_, changes)| stop || !changes.snapshots.is_empty(),
        )?;
        Ok((result, all))
    })
    .await?;
    interrupt_live_sessions(server, changes.interrupt).await;
    for job in changes.jobs {
        server.bot_groups.enqueue_job(job);
    }
    enrich_group_live_state(server, &mut updated, &bots);
    let mut emitted = Vec::with_capacity(changes.snapshots.len());
    for msg in changes.snapshots {
        emitted.push(emit_message_upserted(
            server,
            thread_id.as_deref(),
            updated.clone(),
            msg,
            &bots,
        ));
    }
    if stop {
        emit_group_event(
            server,
            &updated.id,
            thread_id.as_deref(),
            BotGroupEventKind::GroupUpdated {
                group: Box::new(updated.clone()),
            },
        );
    }
    let _ = broadcast_groups_changed(server).await?;
    Ok((updated, out, emitted))
}

async fn edit_room<T: Send + 'static>(
    server: &Arc<Server>,
    group_id: String,
    thread_id: Option<String>,
    stop: bool,
    edit: impl FnOnce(&mut RoomEdit<'_>) -> BotResult<T> + Send + 'static,
) -> Result<(BotGroupRecord, T), rpc::Error> {
    let (group, out, _) = edit_room_snapshots(server, group_id, thread_id, stop, edit).await?;
    Ok((group, out))
}

enum Wake {
    Item(BotGroupItemEvent),
    Relay {
        source: BotGroupHandoffSource,
        operation_id: String,
    },
    Request(Request),
    Notice(Notice),
}

impl RoomEdit<'_> {
    fn save(&mut self, index: usize) {
        self.group.event_seq += 1;
        let row = &mut self.rows[index];
        row.event_seq = self.group.event_seq;
        self.changes.snapshots.push(row.clone());
    }

    fn member(&self, bot_id: &str) -> Option<&BotGroupMember> {
        self.members.iter().find(|m| m.bot_id == bot_id)
    }

    fn available(&self, bot_id: &str, root: u64) -> bool {
        self.member(bot_id)
            .is_some_and(|m| m.stopped_through_seq < root)
            && self.bots.get(bot_id).is_some_and(|b| !b.paused)
    }

    fn row(&self, root: Option<u64>, text: String) -> BotGroupMessage {
        BotGroupMessage {
            id: self.server.bot_groups.mint_id("gm"),
            seq: self.rows.last().map_or(1, |m| m.seq + 1),
            group_id: self.group.id.clone(),
            thread_id: self.thread.map(str::to_owned),
            author: BotGroupAuthor::System,
            content: vec![InputContent::Text { text: text.clone() }],
            text,
            created_at: tiechui_session::now_ms(),
            root_seq: root,
            root_message_id: root
                .and_then(|seq| self.rows.iter().find(|r| r.seq == seq))
                .map(|r| r.id.clone()),
            event_seq: 0,
            turns: vec![],
            item_event: None,
            notice: None,
            peer_request: None,
            handoff_from: None,
            mention_spans: vec![],
        }
    }

    fn budget(&self, root: u64) -> (bool, bool) {
        let mut limit = WAKE_LIMIT as usize;
        let mut used = 0;
        let mut paused = false;
        for row in self.rows.iter().filter(|m| m.root_seq == Some(root)) {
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

    fn wake(
        &mut self,
        target: &str,
        root: Option<u64>,
        text: String,
        wake: Wake,
    ) -> BotResult<usize> {
        let member = self
            .member(target)
            .ok_or_else(|| BotError::invalid("对方不在本房间"))?;
        let bot = self
            .bots
            .get(target)
            .filter(|b| !b.paused)
            .ok_or_else(|| BotError::invalid("群聊成员不存在或已暂停"))?;
        let mut row = self.row(root, text);
        let author = |id: &str, name: &str| BotGroupAuthor::Bot {
            bot_id: id.to_owned(),
            bot_name: name.to_owned(),
            avatar: self.bots.get(id).and_then(|b| b.avatar.clone()),
        };
        match wake {
            Wake::Item(event) => {
                row.author = BotGroupAuthor::User;
                row.item_event = Some(event);
            }
            Wake::Relay {
                source,
                operation_id,
            } => {
                row.id = format!("handoff:{operation_id}:{target}");
                row.author = author(&source.bot_id, &source.bot_name);
                row.handoff_from = Some(source);
            }
            Wake::Request(r) => {
                row.id = r.id.clone();
                row.author = author(&r.from_bot_id, &r.from_bot_name);
                row.peer_request = Some(r);
            }
            Wake::Notice(notice) => row.notice = Some(notice),
        }
        let (held, paused) = root.map_or((false, false), |seq| self.budget(seq));
        let mut turn = build_queued_turn(
            &self.server.bot_groups,
            member,
            bot,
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
        if row.item_event.is_some() {
            update_room_latest_and_title(
                self.group,
                self.thread,
                None,
                &row.text,
                false,
                row.created_at,
            );
        }
        let index = self.rows.len();
        self.rows.push(row);
        self.save(index);
        if held && !paused {
            let mut pause = self.row(
                root,
                format!("这条消息的自动接力已达 {WAKE_LIMIT} 次，已暂停"),
            );
            pause.notice = Some(Notice::BudgetPaused {
                limit: WAKE_LIMIT,
                state: BudgetState::Paused,
            });
            self.rows.push(pause);
            self.save(index + 1);
        }
        Ok(index)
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

    fn retry_turn(&mut self, operation_id: &str) -> BotResult<()> {
        let Some((row_index, turn_index)) = self.rows.iter().enumerate().find_map(|(ri, row)| {
            row.turns
                .iter()
                .position(|t| t.operation_id == operation_id)
                .map(|ti| (ri, ti))
        }) else {
            return Err(BotError::invalid("未找到要重试的回复"));
        };
        let (revoked, status, bot_id) = {
            let turn = &self.rows[row_index].turns[turn_index];
            (turn.revoked, turn.status, turn.bot_id.clone())
        };
        if revoked {
            return Err(BotError::invalid("该成员已移出群聊，无法重试"));
        }
        if !matches!(
            status,
            BotGroupTurnStatus::Failed | BotGroupTurnStatus::Interrupted
        ) {
            return Err(BotError::invalid("只能重试失败或已中断的回复"));
        }
        let member = self
            .member(&bot_id)
            .cloned()
            .ok_or_else(|| BotError::invalid("该 Bot 已不在当前群聊中，无法重试"))?;
        let bot = self
            .bots
            .get(bot_id.as_str())
            .copied()
            .ok_or_else(|| BotError::invalid("该 Bot 不存在，无法重试"))?;
        if bot.paused {
            return Err(BotError::invalid("该 Bot 已暂停，请先恢复后再重试"));
        }

        let next_event_seq = self.group.event_seq.saturating_add(1);
        let retry_stop_gen =
            self.server
                .bot_groups
                .stop_generation(&self.group.id, self.thread, &bot_id);
        let row = &mut self.rows[row_index];
        {
            let turn = &mut row.turns[turn_index];
            turn.bot_name = bot.name.clone();
            turn.avatar = bot.avatar.clone();
            turn.runtime = bot.runtime.clone();
            turn.model = bot.model.clone();
            turn.session_id = member.session_id.clone();
            turn.session_path = member.session_path.clone();
            turn.session_turn_id = None;
            turn.submission_id = None;
            turn.reply = None;
            turn.error = None;
            turn.handed_off.clear();
            turn.completed_event_seq = None;
            turn.completed_at = None;
            turn.frozen_turn = None;
            turn.mention_spans.clear();
            turn.status = BotGroupTurnStatus::Queued;
            turn.snapshot_event_seq = next_event_seq;
        }
        if let Some(req) = &mut row.peer_request
            && req.to_bot_id == bot_id
            && matches!(
                req.status,
                Status::Blocked | Status::Canceled | Status::Unanswered
            )
        {
            req.status = Status::Open;
            req.result = None;
            req.late = false;
            req.delivered_in = None;
            req.updated_at = tiechui_session::now_ms();
        }
        let mut job = QueuedTurnJob::from_turn(row, &row.turns[turn_index]);
        job.retry_stop_gen = Some(retry_stop_gen);
        self.changes.jobs.push(job);
        self.save(row_index);
        Ok(())
    }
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
    let op_id = p.operation_id.clone();
    let (group, (), emitted) =
        edit_room_snapshots(server, p.group_id, p.thread_id, false, move |room| {
            room.retry_turn(&p.operation_id)
        })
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

pub(in crate::app_server) async fn enqueue_member_wake(
    server: &Arc<Server>,
    group_id: String,
    thread_id: Option<String>,
    event: BotGroupItemEvent,
    text: &str,
) -> Result<Option<BotGroupSendResult>, rpc::Error> {
    super::super::bots::require_bots_enabled(server)?;
    let target = event.bot_id.clone();
    let bot_id = target.clone();
    let text = text.to_owned();
    let result = edit_room(
        server,
        group_id.clone(),
        thread_id.clone(),
        false,
        move |room| {
            let i = room.wake(&target, None, text, Wake::Item(event))?;
            Ok(room.rows[i].clone())
        },
    )
    .await;
    match result {
        Ok((group, message)) => Ok(Some(BotGroupSendResult { group, message })),
        Err(err) => {
            if run_group_op(server, move |groups, _| {
                has_wake_member(groups, &group_id, thread_id.as_deref(), &bot_id)
            })
            .await?
            {
                Err(err)
            } else {
                Ok(None)
            }
        }
    }
}

enum RequestUpdate {
    Report(ReportStatus, String),
    Finish(BotGroupTurnStatus, Option<String>),
    Stop { whole_room: bool },
    Link(ThreadId),
    Delivered(String),
    Late(String),
}

pub(in crate::app_server) async fn link_worktree(
    server: &Arc<Server>,
    caller: &str,
    worker: &ThreadId,
) -> Result<(), String> {
    let Some(job) = lock(&server.bot_groups.active)
        .get(&ThreadId(caller.to_owned()))
        .cloned()
    else {
        return Ok(());
    };
    let Some(id) = job.request_id else {
        return Ok(());
    };
    let worker = worker.clone();
    edit_room(server, job.group_id, job.thread_id, false, move |room| {
        if let Some(i) = room.rows.iter().position(|m| {
            m.id == id
                && m.peer_request
                    .as_ref()
                    .is_some_and(|r| r.kind == Kind::Handoff && r.status == Status::Open)
        }) {
            room.change_request(i, RequestUpdate::Link(worker))?;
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

pub(in crate::app_server) async fn worktree_wake(
    server: &Arc<Server>,
    origin: BotItemGroupOrigin,
    bot_id: String,
    wake: WorktreeWake,
) -> Result<bool, String> {
    let target = bot_id.clone();
    let result = edit_room(
        server,
        origin.group_id.clone(),
        origin.thread_id.clone(),
        false,
        move |room| {
            if room.member(&target).is_none() {
                return Ok(false);
            }
            let linked = room.rows.iter().enumerate().find_map(|(i, m)| {
                let r = m.peer_request.as_ref()?;
                (r.to_bot_id == target
                    && matches!(r.status, Status::Open | Status::Canceled)
                    && r.worktree_session_ids.contains(&wake.worker))
                .then(|| (i, r.status, m.root_seq, r.id.clone()))
            });
            let (root, request_id) = match linked {
                Some((i, Status::Canceled, _, _)) => {
                    if let Some(summary) = wake.summary {
                        room.change_request(i, RequestUpdate::Late(summary))?;
                    }
                    return Ok(true);
                }
                Some((_, _, root, id)) => (root, Some(id)),
                None => (None, None),
            };
            if !room.available(&target, root.unwrap_or(u64::MAX))
                || !super::super::bots::bots_enabled_for_home(&room.server.home)
            {
                return Ok(true);
            }
            let notice = Notice::Worktree {
                bot_id: target.clone(),
                bot_name: room.bots[target.as_str()].name.clone(),
                worker_session_id: wake.worker,
                branch: wake.branch,
                status: wake.status.into(),
                request_id,
                event: if wake.summary.is_some() {
                    BotGroupWorktreeEvent::Completed
                } else {
                    BotGroupWorktreeEvent::Waiting
                },
            };
            room.wake(&target, root, wake.text, Wake::Notice(notice))?;
            Ok(true)
        },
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
                    &bot_id,
                )
            })
            .await
            .map_err(|e| e.message)?;
            if present { Err(err.message) } else { Ok(false) }
        }
    }
}

impl RoomEdit<'_> {
    fn change_request(&mut self, index: usize, update: RequestUpdate) -> BotResult<Status> {
        let root = self.rows[index].root_seq.unwrap_or(self.rows[index].seq);
        let request = self.rows[index]
            .peer_request
            .as_mut()
            .ok_or_else(|| BotError::invalid("请求不存在"))?;
        let before = request.status;
        let answered = if request.kind == Kind::Ask {
            Status::Answered
        } else {
            Status::Done
        };
        match update {
            RequestUpdate::Link(worker) => request.worktree_session_ids.push(worker),
            RequestUpdate::Delivered(row) => request.delivered_in = Some(row),
            RequestUpdate::Late(result) => {
                request.result = Some(result);
                request.late = true;
            }
            RequestUpdate::Report(status, result) => {
                match before {
                    Status::Canceled => request.late = true,
                    Status::Open => {
                        request.status = match status {
                            ReportStatus::Blocked => Status::Blocked,
                            ReportStatus::Done => answered,
                        }
                    }
                    _ => return Err(BotError::invalid("请求已结束")),
                }
                request.result = Some(result);
            }
            RequestUpdate::Stop { whole_room } => {
                if whole_room {
                    request.status = Status::Canceled;
                } else {
                    request.status = Status::Blocked;
                    request.result = Some("已被用户停止".into());
                }
            }
            RequestUpdate::Finish(status, result) => {
                if before == Status::Canceled {
                    if result.is_none() {
                        return Ok(before);
                    }
                    request.result = result;
                    request.late = true;
                } else if before != Status::Open {
                    return Ok(before);
                } else if status == BotGroupTurnStatus::Failed {
                    request.status = Status::Blocked;
                    request.result = result;
                } else if !matches!(
                    status,
                    BotGroupTurnStatus::Silent | BotGroupTurnStatus::Completed
                ) || (request.kind == Kind::Handoff
                    && has_active_worker(self.server, request))
                {
                    return Ok(before);
                } else if request.kind == Kind::Ask && status == BotGroupTurnStatus::Silent {
                    request.status = Status::Unanswered;
                } else {
                    request.status = answered;
                    request.result = Some(result.unwrap_or_else(|| "（无文本回复）".into()));
                }
            }
        }
        request.updated_at = tiechui_session::now_ms();
        let status = request.status;
        let from = request.from_bot_id.clone();
        self.save(index);
        if before == Status::Open && !matches!(status, Status::Open | Status::Canceled) {
            self.deliver_results(root, &from)?;
        }
        Ok(status)
    }

    fn deliver_results(&mut self, root: u64, from: &str) -> BotResult<()> {
        if !self.available(from, root)
            || lock(&self.server.bot_groups.active).values().any(|j| {
                j.group_id == self.group.id
                    && j.thread_id.as_deref() == self.thread
                    && j.root_seq == root
                    && j.bot_id == from
            })
        {
            return Ok(());
        }
        let mut pending = Vec::new();
        for (index, row) in self.rows.iter().enumerate() {
            if row.root_seq.unwrap_or(row.seq) != root {
                continue;
            }
            if row.turns.iter().any(|t| {
                t.bot_id == from
                    && matches!(
                        t.status,
                        BotGroupTurnStatus::Running | BotGroupTurnStatus::Waiting
                    )
            }) {
                return Ok(());
            }
            if let Some(r) = &row.peer_request
                && r.from_bot_id == from
                && r.delivered_in.is_none()
                && r.status != Status::Canceled
            {
                if r.status == Status::Open {
                    return Ok(());
                }
                pending.push((index, r));
            }
        }
        if pending.is_empty() {
            return Ok(());
        }
        let root_text = self
            .rows
            .iter()
            .find(|m| m.seq == root)
            .map(|m| m.text.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("（仅包含图片附件）");
        let mut text = format!("原始用户消息（#{root}）：\n{root_text}\n本轮请求的结果已到齐：");
        let mut ids = Vec::new();
        let mut indexes = Vec::new();
        for (i, r) in pending {
            let kind = match r.kind {
                Kind::Ask => "提问",
                Kind::Handoff => "交办",
            };
            let label = match r.status {
                Status::Answered => "已回答",
                Status::Done => "已完成",
                Status::Blocked => "受阻",
                Status::Unanswered => "未作答",
                Status::Canceled | Status::Open => unreachable!(),
            };
            let result = preview_result(r.result.as_deref().unwrap_or("（无文本回复）"))
                .replace(['\r', '\n'], " ");
            text.push_str(&format!(
                "\n- {kind} · {} · {label}：{result}",
                r.to_bot_name
            ));
            ids.push(r.id.clone());
            indexes.push(i);
        }
        text.push_str("\n请根据以上结果继续处理，并向用户汇总。");
        let notice = Notice::PeerResults {
            bot_id: from.to_owned(),
            bot_name: self.bots[from].name.clone(),
            request_ids: ids,
        };
        let wake = self.wake(from, Some(root), text, Wake::Notice(notice))?;
        for i in indexes {
            self.change_request(i, RequestUpdate::Delivered(self.rows[wake].id.clone()))?;
        }
        Ok(())
    }

    fn peer_action(&mut self, job: &QueuedTurnJob, action: GroupAction) -> BotResult<Value> {
        if self
            .member(&job.bot_id)
            .is_none_or(|m| m.session_id != job.session_id)
            || lock(&self.server.bot_groups.active)
                .get(&job.session_id)
                .is_none_or(|j| j.operation_id != job.operation_id)
        {
            return Err(BotError::invalid(NOT_IN_TURN));
        }
        let (id, status) = match action {
            GroupAction::Request { kind, to, text } => {
                if text.trim().is_empty() {
                    return Err(BotError::invalid("问题或任务不能为空"));
                }
                if is_job_stopped_in_room(&self.server.bot_groups, &self.members, job)
                    || self.bots.get(job.bot_id.as_str()).is_none_or(|b| b.paused)
                {
                    return Err(BotError::invalid(NOT_IN_TURN));
                }
                let to = to.trim();
                let target = self
                    .members
                    .iter()
                    .filter_map(|m| self.bots.get(m.bot_id.as_str()).copied())
                    .find(|b| b.id == to || b.name == to)
                    .ok_or_else(|| BotError::invalid("对方不在本房间"))?;
                if target.id == job.bot_id {
                    return Err(BotError::invalid("不能向自己提问或交办"));
                }
                if !self.available(&target.id, job.root_seq) {
                    return Err(BotError::invalid("群聊成员已暂停或已被停止"));
                }
                let id = self.server.bot_groups.mint_id("rq");
                let request = Request {
                    id: id.clone(),
                    kind,
                    from_bot_id: job.bot_id.clone(),
                    from_bot_name: self.bots[job.bot_id.as_str()].name.clone(),
                    to_bot_id: target.id.clone(),
                    to_bot_name: target.name.clone(),
                    status: Status::Open,
                    result: None,
                    late: false,
                    worktree_session_ids: vec![],
                    delivered_in: None,
                    updated_at: tiechui_session::now_ms(),
                };
                self.wake(&target.id, Some(job.root_seq), text, Wake::Request(request))?;
                (id, Status::Open)
            }
            GroupAction::Report {
                request_id,
                status,
                result,
            } => {
                if result.trim().is_empty() {
                    return Err(BotError::invalid("回报结果不能为空"));
                }
                let i = self
                    .rows
                    .iter()
                    .position(|m| {
                        m.id == request_id
                            && m.peer_request
                                .as_ref()
                                .is_some_and(|r| r.to_bot_id == job.bot_id)
                    })
                    .ok_or_else(|| BotError::invalid("只能回报交给你的请求"))?;
                let status = self.change_request(i, RequestUpdate::Report(status, result))?;
                (request_id, status)
            }
        };
        Ok(json!({"request_id":id,"status":status}))
    }

    fn stop(&mut self, filter: Option<&str>) -> BotResult<()> {
        let cutoff = self.rows.last().map_or(0, |m| m.seq);
        let (interrupt, stopped_bots) = advance_stopped_seq_for_members(
            room_members_mut(self.group, self.thread)?,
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
            let mut touched = interrupt_queued_turns_in_message(m, filter);
            if filter.is_none()
                && let Some(Notice::BudgetPaused { state, .. }) = &mut m.notice
                && *state == BudgetState::Paused
            {
                *state = BudgetState::Stopped;
                touched = true;
            }
            if m.peer_request.as_ref().is_some_and(|r| {
                r.status == Status::Open && filter.is_none_or(|target| target == r.to_bot_id)
            }) {
                self.change_request(
                    index,
                    RequestUpdate::Stop {
                        whole_room: filter.is_none(),
                    },
                )?;
            } else if touched {
                self.save(index);
            }
        }
        Ok(())
    }

    fn finish_request(
        &mut self,
        job: &QueuedTurnJob,
        status: BotGroupTurnStatus,
        result: Option<String>,
    ) -> BotResult<()> {
        if let Some(id) = &job.request_id
            && let Some(i) = self.rows.iter().position(|m| &m.id == id)
        {
            self.change_request(i, RequestUpdate::Finish(status, result))?;
        }
        self.deliver_results(job.root_seq, &job.bot_id)
    }
}

pub(super) async fn stop(server: &Arc<Server>, params: Value) -> Reply {
    let p: BotGroupStopParams = parse(params)?;
    let (group, ()) = edit_room(server, p.group_id, p.thread_id, true, move |room| {
        room.stop(p.bot_id.as_deref())
    })
    .await?;
    value(group)
}

pub(in crate::app_server) async fn peer_action(
    server: &Arc<Server>,
    caller: &str,
    bot: &BotRecord,
    action: GroupAction,
) -> Result<Value, String> {
    let sid = ThreadId(caller.to_owned());
    let job = lock(&server.bot_groups.active)
        .get(&sid)
        .cloned()
        .ok_or(NOT_IN_TURN)?;
    let ws = server.workspace.clone();
    let bot_id = bot.id.clone();
    let origin = tokio::task::spawn_blocking(move || {
        ws.bot_items()?
            .group_origin_for_session(&bot_id, Some(&sid))
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.message)?;
    let BotItemSessionOrigin::Group(origin) = origin else {
        return Err(NOT_IN_TURN.into());
    };
    if job.group_id != origin.group_id || job.thread_id != origin.thread_id {
        return Err(NOT_IN_TURN.into());
    }
    edit_room(
        server,
        origin.group_id,
        origin.thread_id,
        false,
        move |room| room.peer_action(&job, action),
    )
    .await
    .map(|(_, out)| out)
    .map_err(|e| e.message)
}

impl RoomEdit<'_> {
    fn finish(&mut self, job: &QueuedTurnJob, turn: Turn, snapshot_seq: u64) -> BotResult<()> {
        let Some(i) = self.rows.iter().position(|m| m.id == job.message_id) else {
            return Ok(());
        };
        let reply = extract_assistant_reply_text(&turn);
        let stopped = is_job_stopped_in_room(&self.server.bot_groups, &self.members, job);
        let outcome = classify_finished_turn(&turn, &reply);
        let status = if stopped {
            BotGroupTurnStatus::Interrupted
        } else {
            outcome
        };
        let result = match outcome {
            BotGroupTurnStatus::Completed => Some(reply.clone()),
            BotGroupTurnStatus::Failed => turn.error.clone(),
            _ => None,
        };
        let handoffs = resolve_allowed_handoffs(
            status == BotGroupTurnStatus::Completed,
            &reply,
            &job.bot_id,
            job.root_seq,
            &self.members,
            &self.bots,
        );
        let Some(name) = apply_finished_turn_to_message(
            &mut self.rows[i],
            &job.operation_id,
            job.turn_snapshot_seq,
            turn,
            status,
            &reply,
            handoffs.iter().map(|h| h.bot_id.clone()).collect(),
            self.group.event_seq + 1,
        ) else {
            return Ok(());
        };
        self.save(i);
        let row = &self.rows[i];
        let show_latest = row.peer_request.is_none() && row.notice.is_none();
        sync_member_cursor_and_room_latest(
            self.group,
            job,
            status,
            snapshot_seq,
            &name,
            show_latest.then_some(reply.as_str()),
        )?;
        self.finish_request(job, outcome, result)?;
        for target in handoffs {
            let bot = self.bots[target.bot_id.as_str()];
            let source = BotGroupHandoffSource {
                bot_id: job.bot_id.clone(),
                bot_name: name.clone(),
                target_bot_id: bot.id.clone(),
                target_bot_name: bot.name.clone(),
                mention_offset: Some(target.mention_byte_offset),
            };
            self.wake(
                &bot.id,
                Some(job.root_seq),
                format!("{name} 点名 {}", bot.name),
                Wake::Relay {
                    source,
                    operation_id: job.operation_id.clone(),
                },
            )?;
        }
        Ok(())
    }
}

pub(super) async fn finish_turn(
    server: &Arc<Server>,
    job: &QueuedTurnJob,
    turn: Turn,
    snapshot_seq: u64,
) {
    let job = job.clone();
    if let Err(err) = edit_room(
        server,
        job.group_id.clone(),
        job.thread_id.clone(),
        false,
        move |room| room.finish(&job, turn, snapshot_seq),
    )
    .await
    {
        eprintln!("chui: failed to finish group turn: {}", err.message);
    }
}

pub(super) async fn end_job(
    server: &Arc<Server>,
    job: &QueuedTurnJob,
    status: BotGroupTurnStatus,
    error: Option<String>,
) {
    let job = job.clone();
    let _ = edit_room(
        server,
        job.group_id.clone(),
        job.thread_id.clone(),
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
            if turn.snapshot_event_seq != job.turn_snapshot_seq {
                return Ok(());
            }
            if turn.status != status || turn.completed_at.is_none() {
                turn.status = status;
                turn.error = error.clone();
                turn.completed_at = Some(tiechui_session::now_ms());
                room.save(i);
            }
            room.finish_request(&job, status, error)
        },
    )
    .await;
}
