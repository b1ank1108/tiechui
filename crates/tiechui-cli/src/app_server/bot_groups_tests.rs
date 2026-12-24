use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;

use serde_json::{Value, json};
use tiechui_protocol::app::{
    BOTS_DISABLED_CODE, BotGroupBudgetState, BotGroupCreateThreadResult, BotGroupDeleteResult,
    BotGroupEvent, BotGroupEventKind, BotGroupIntent, BotGroupNotice, BotGroupOpenSeatResult,
    BotGroupReadResult, BotGroupRecord, BotGroupReplyMode, BotGroupRequestStatus,
    BotGroupRequestStop, BotGroupRequestView, BotGroupRetryTurnResult, BotGroupSendResult,
    BotGroupTurnStatus, BotRecord, BotResetHomeResult, LiveState, SessionSummary, Snapshot,
};
use tiechui_protocol::project_tasks::{
    ProjectTask, ProjectTaskCreator, ProjectTasksChanged, TaskGroupOrigin, TaskScope,
};
use tiechui_protocol::{ApprovalDecision, Item, KnownItem, Op};
use wiremock::{
    Mock, MockServer, Request, ResponseTemplate,
    matchers::{body_partial_json, method},
};

use super::tests::{TestClient, isolated_home_child, sse_chat};
use super::worktree_tests::{assert_doctor_ok, setup_mock_server_and_client, sse_tool_calls};

const RED_PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg==";
const BLUE_PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGNgYPj/HwADAgH/5ncLrgAAAABJRU5ErkJggg==";

#[cfg(unix)]
fn set_mode_0600(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
}

#[cfg(not(unix))]
fn set_mode_0600(_path: &Path) {}

#[cfg(unix)]
fn assert_mode(path: &Path, expected: u32) {
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(path).unwrap().permissions().mode() & 0o7777;
    assert_eq!(
        mode,
        expected,
        "unexpected mode {mode:04o} on {}",
        path.display()
    );
}

fn extract_message_content_text(msg: &Value) -> String {
    if let Some(s) = msg["content"].as_str() {
        return s.to_owned();
    }
    msg["content"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|part| part["text"].as_str())
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default()
}

fn request_messages_text(req: &Request) -> String {
    let payload: Value = serde_json::from_slice(&req.body).unwrap();
    payload["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(extract_message_content_text)
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n---\n")
}

fn last_user_message_text(req: &Request) -> String {
    let payload: Value = serde_json::from_slice(&req.body).unwrap();
    payload["messages"]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .find(|m| m["role"] == "user")
        .map(extract_message_content_text)
        .unwrap_or_default()
}

fn extract_quoted_history_block(prompt: &str) -> &str {
    let after_open = prompt
        .split_once("<quoted_room_history>")
        .map_or("", |(_, rest)| rest);
    after_open
        .split_once("</quoted_room_history>")
        .map_or(after_open, |(inside, _)| inside)
}

async fn wait_group_settled(client: &mut TestClient, group_id: &str, thread_id: Option<&str>) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let res: BotGroupReadResult = client
            .call_ok(
                "bots/groups/read",
                json!({
                    "group_id": group_id,
                    "thread_id": thread_id,
                }),
            )
            .await;
        let any_active = res.messages.iter().flat_map(|m| &m.turns).any(|t| {
            matches!(
                t.status,
                BotGroupTurnStatus::Queued
                    | BotGroupTurnStatus::Running
                    | BotGroupTurnStatus::Waiting
            )
        });
        if !any_active && res.group.live_status != Some(LiveState::Running) {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for group {group_id} to settle: {:?}",
            res.messages
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

async fn task_group(client: &mut TestClient) -> (BotRecord, BotGroupRecord) {
    let mut bots = Vec::new();
    for name in ["开发", "测试", "运维"] {
        bots.push(
            client
                .call_ok::<BotRecord>(
                    "bots/create",
                    json!({
                        "name": name, "permission_mode": "rules"
                    }),
                )
                .await,
        );
    }
    let bot = bots[1].clone();
    let group: BotGroupRecord = client
        .call_ok(
            "bots/groups/create",
            json!({
                "name": "发布群", "resident_seat_ids": [bots[0].id, bots[1].id, bots[2].id]
            }),
        )
        .await;
    let sub: BotGroupCreateThreadResult = client
        .call_ok(
            "bots/groups/create_thread",
            json!({"group_id": group.id, "title": "发布检查"}),
        )
        .await;
    (bot, sub.group)
}

#[tokio::test]
async fn bot_groups_unified_task_tools_record_group_origin_across_main_and_thread() {
    let Some(home) = isolated_home_child(
        "TC_GROUP_TASK_ORIGIN_HOME",
        "app_server::bot_groups_tests::bot_groups_unified_task_tools_record_group_origin_across_main_and_thread",
    ) else {
        return;
    };
    let open_proj = home.parent().unwrap().join("group-open-proj");
    std::fs::create_dir_all(&open_proj).unwrap();
    let canonical_proj = open_proj.canonicalize().unwrap().display().to_string();

    let (_mock, mut client) = setup_mock_server_and_client(
        &home,
        vec![
            sse_tool_calls(&[
                ("g-add-main", "task_add", json!({ "title": "主房间群任务" })),
                (
                    "g-add-proj",
                    "task_add",
                    json!({ "project_path": canonical_proj, "title": "群内创建的项目任务" }),
                ),
                (
                    "g-add-personal",
                    "task_add",
                    json!({ "scope": "bot", "title": "成员个人任务" }),
                ),
            ]),
            sse_chat("主房间任务已记录"),
            sse_tool_calls(&[(
                "g-add-thread",
                "task_add",
                json!({ "title": "子话题群任务" }),
            )]),
            sse_chat("子话题任务已记录"),
        ],
    )
    .await;
    let (bot, group) = task_group(&mut client).await;
    let thread = &group.threads[0];
    let _: Value = client
        .call_ok(
            "bots/sync_projects",
            json!({ "projects": [{ "id": "p1", "name": "GroupProj", "path": open_proj }] }),
        )
        .await;

    let _: Value = client
        .call_ok(
            "bots/groups/send",
            json!({
                "group_id": group.id,
                "content": [{"kind": "text", "text": "@测试 记录任务"}]
            }),
        )
        .await;
    wait_group_settled(&mut client, &group.id, None).await;

    let _: Value = client
        .call_ok(
            "bots/groups/send",
            json!({
                "group_id": group.id,
                "thread_id": thread.id,
                "content": [{"kind": "text", "text": "@测试 记录子话题任务"}]
            }),
        )
        .await;
    wait_group_settled(&mut client, &group.id, Some(&thread.id)).await;

    let group_tasks: Vec<ProjectTask> = client
        .call_ok(
            "tasks/list",
            json!({ "scope": { "kind": "bot_group", "group_id": group.id } }),
        )
        .await;
    assert_eq!(group_tasks.len(), 2);
    let main_task = group_tasks
        .iter()
        .find(|t| t.title == "主房间群任务")
        .unwrap();
    assert_eq!(
        main_task.scope,
        TaskScope::BotGroup {
            group_id: group.id.clone()
        }
    );
    assert_eq!(main_task.project_path, None);
    assert_eq!(
        main_task.group_origin,
        Some(TaskGroupOrigin {
            group_id: group.id.clone(),
            thread_id: None,
        })
    );
    assert_eq!(
        main_task.created_by,
        ProjectTaskCreator::Agent {
            session_id: group.members[1].session_id.clone(),
            runtime: tiechui_protocol::DEFAULT_RUNTIME.into(),
            bot_id: Some(bot.id.clone()),
        }
    );
    let thread_task = group_tasks
        .iter()
        .find(|t| t.title == "子话题群任务")
        .unwrap();
    assert_eq!(
        thread_task.group_origin,
        Some(TaskGroupOrigin {
            group_id: group.id.clone(),
            thread_id: Some(thread.id.clone()),
        })
    );

    let proj_tasks: Vec<ProjectTask> = client
        .call_ok("tasks/list", json!({ "project_path": open_proj }))
        .await;
    assert_eq!(proj_tasks.len(), 1);
    assert_eq!(proj_tasks[0].title, "群内创建的项目任务");
    assert_eq!(
        proj_tasks[0].group_origin,
        Some(TaskGroupOrigin {
            group_id: group.id.clone(),
            thread_id: None,
        })
    );
    assert!(proj_tasks[0].linked_sessions.is_empty());

    let bot_tasks: Vec<ProjectTask> = client
        .call_ok(
            "tasks/list",
            json!({ "scope": { "kind": "bot", "bot_id": bot.id } }),
        )
        .await;
    assert_eq!(bot_tasks.len(), 1);
    assert_eq!(bot_tasks[0].title, "成员个人任务");
    assert_eq!(bot_tasks[0].group_origin, None);

    // Verify tasks/changed notifications carry unified scope
    client.drain_notices();
    let _: ProjectTask = client
        .call_ok(
            "tasks/create",
            json!({
                "scope": { "kind": "bot_group", "group_id": group.id },
                "title": "手动补录群任务"
            }),
        )
        .await;
    let changed: ProjectTasksChanged = client
        .wait_matching("tasks/changed", |msg| {
            (msg["method"] == "tasks/changed")
                .then(|| serde_json::from_value(msg["params"].clone()).unwrap())
        })
        .await;
    assert_eq!(
        changed.scope,
        TaskScope::BotGroup {
            group_id: group.id.clone()
        }
    );
    assert_eq!(changed.project_path, None);
    assert_eq!(changed.tasks.len(), 3);

    client.close().await;
}

async fn audience_group(client: &mut TestClient) -> (BotGroupRecord, BotRecord, BotRecord) {
    let dev: BotRecord = client
        .call_ok("bots/create", json!({ "name": "开发" }))
        .await;
    let qa: BotRecord = client
        .call_ok("bots/create", json!({ "name": "测试" }))
        .await;
    let group = client
        .call_ok(
            "bots/groups/create",
            json!({ "name": "评审", "resident_seat_ids": [dev.id, qa.id] }),
        )
        .await;
    (group, dev, qa)
}

#[cfg(feature = "fake-runtime")]
const SEAT_NAMES: [&str; 6] = ["甲", "乙", "丙", "丁", "戊", "己"];

#[cfg(feature = "fake-runtime")]
struct SeatGroup {
    client: TestClient,
    group: BotGroupRecord,
    log: std::path::PathBuf,
}

#[cfg(feature = "fake-runtime")]
impl SeatGroup {
    async fn new(test: &str, turns: Value) -> Option<Self> {
        let home = super::tests::isolated_home_child_with(
            "TC_SEAT_CONCURRENCY_HOME",
            &format!("app_server::bot_groups_tests::{test}"),
            |cmd, home| {
                let dir = home.parent().unwrap();
                let script = dir.join("runtime.json");
                std::fs::write(&script, json!({"turns":turns}).to_string()).unwrap();
                cmd.env(tiechui_runtime::fake::SCRIPT_ENV, script)
                    .env(tiechui_runtime::fake::LOG_ENV, dir.join("runtime.log"));
            },
        )?;
        let log = home.parent().unwrap().join("runtime.log");
        let mut client = TestClient::new(super::Server::new(home));
        let mut ids = Vec::new();
        for name in SEAT_NAMES {
            let bot: BotRecord = client
                .call_ok(
                    "bots/create",
                    json!({"name":name,"runtime":"fake","model":"fake-small"}),
                )
                .await;
            ids.push(bot.id);
        }
        let group = client
            .call_ok(
                "bots/groups/create",
                json!({"name":"并行核查","resident_seat_ids":ids}),
            )
            .await;
        Some(Self { client, group, log })
    }

    async fn sleeping(test: &str) -> Option<Self> {
        Self::new(
            test,
            json!([{"steps":[{"op":"sleep","ms":1200},{"op":"text","text":"已核查"}]}]),
        )
        .await
    }

    async fn approvals(test: &str) -> Option<Self> {
        Self::new(
            test,
            json!([{"steps":[{"op":"approval","tool":"bash","values":["echo REVIEW"]}]}]),
        )
        .await
    }

    async fn set_limit(&mut self, limit: usize) -> BotGroupRecord {
        self.client
            .call_ok(
                "bots/groups/update",
                json!({
                    "group_id":self.group.id, "max_running_seats":limit
                }),
            )
            .await
    }

    async fn send(&mut self, thread: Option<&str>, text: &str) -> BotGroupSendResult {
        self.client.call_ok("bots/groups/send", json!({
            "group_id":self.group.id, "thread_id":thread, "content":[{"kind":"text","text":text}]
        })).await
    }

    async fn read(&mut self, thread: Option<&str>) -> BotGroupReadResult {
        self.client
            .call_ok(
                "bots/groups/read",
                json!({"group_id":self.group.id,"thread_id":thread}),
            )
            .await
    }

    async fn waiting(&mut self, member: usize) -> tiechui_protocol::app::BotGroupWaitingMember {
        wait_waiting_member(
            &mut self.client,
            &self.group.id,
            &self.group.members[member].seat_id,
        )
        .await
    }

    fn starts(&self) -> Vec<String> {
        std::fs::read_to_string(&self.log)
            .unwrap()
            .lines()
            .filter(|line| line.starts_with("start_turn "))
            .map(|line| {
                line.split_once("以成员「")
                    .unwrap()
                    .1
                    .split_once('」')
                    .unwrap()
                    .0
                    .to_owned()
            })
            .collect()
    }

    async fn check_wave(&mut self, limit: usize) {
        let sent = self.send(None, "@all 请核查").await;
        assert_eq!(sent.message.turns.len(), 6);
        let mut peak = 0;
        let mut live_peak = 0;
        let mut starts = Vec::new();
        loop {
            let event = self
                .client
                .wait_matching("seat wave", |msg| {
                    let event = &msg["params"]["event"];
                    (event["message"]["id"] == sent.message.id).then(|| event.clone())
                })
                .await;
            let turns = event["message"]["turns"].as_array().unwrap();
            let running = turns.iter().filter(|t| t["status"] == "running").count();
            let live = event["group"]["member_live"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|m| m["status"] == "running")
                .count();
            peak = peak.max(running);
            live_peak = live_peak.max(live);
            for turn in turns {
                if turn["status"] == "running" && !starts.contains(&turn["seat_id"]) {
                    starts.push(turn["seat_id"].clone());
                }
                if turn["status"] == "queued" && running == limit {
                    assert_eq!(turn["queue_reason"], "并发已满");
                } else if turn["status"] != "queued" {
                    assert!(turn["queue_reason"].is_null());
                }
            }
            if turns.iter().all(|t| t["status"] == "completed") {
                break;
            }
        }
        assert_eq!(peak, limit);
        assert_eq!(live_peak, limit);
        assert_eq!(
            starts,
            sent.message
                .turns
                .iter()
                .map(|t| json!(t.seat_id))
                .collect::<Vec<_>>()
        );
        self.check_start_order(limit);
    }

    /// Admitted seats start concurrently, so a seat can overtake only the `limit - 1` others that
    /// run with it.
    fn check_start_order(&self, limit: usize) {
        let started: Vec<usize> = self
            .starts()
            .iter()
            .map(|name| SEAT_NAMES.iter().position(|seat| seat == name).unwrap())
            .collect();
        for (position, member) in started.iter().enumerate() {
            assert!(*member < position + limit, "{started:?}");
        }
        let mut members = started;
        members.sort_unstable();
        assert_eq!(members, [0, 1, 2, 3, 4, 5]);
    }
}

#[cfg(feature = "fake-runtime")]
#[tokio::test]
async fn seat_concurrency_fifo() {
    let Some(mut room) = SeatGroup::sleeping("seat_concurrency_fifo").await else {
        return;
    };
    room.check_wave(4).await;
    room.client.close().await;
}

#[cfg(feature = "fake-runtime")]
#[tokio::test]
async fn seat_concurrency_snapshot_keeps_queued_status_without_live_reason() {
    let Some(mut room) =
        SeatGroup::approvals("seat_concurrency_snapshot_keeps_queued_status_without_live_reason")
            .await
    else {
        return;
    };
    room.set_limit(1).await;
    room.send(None, "@甲 审批").await;
    let first = room.waiting(0).await;
    let queued = room.send(None, "@乙 核对").await.message;
    assert_eq!(queued.turns[0].queue_reason.as_deref(), Some("并发已满"));
    let dir = tempfile::tempdir().unwrap();
    tiechui_workspace::append_group_message_snapshot(dir.path(), None, &queued).unwrap();
    let bytes = std::fs::read(dir.path().join("messages.jsonl")).unwrap();
    let stored: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(stored["turns"][0]["status"], "queued");
    assert!(stored["turns"][0].get("queue_reason").is_none());
    decline_review(&mut room.client, &first.session_path).await;
    let second = room.waiting(1).await;
    let read = room.read(None).await;
    assert!(read.messages[1].turns[0].queue_reason.is_none());
    decline_review(&mut room.client, &second.session_path).await;
    wait_group_settled(&mut room.client, &room.group.id, None).await;
    room.client.close().await;
}

#[cfg(feature = "fake-runtime")]
#[tokio::test]
async fn seat_concurrency_update_validates_and_applies_to_new_turns() {
    let Some(mut room) =
        SeatGroup::sleeping("seat_concurrency_update_validates_and_applies_to_new_turns").await
    else {
        return;
    };
    let before = room_files(&room.group);
    for limit in [0, 17] {
        let error = room
            .client
            .call(
                "bots/groups/update",
                json!({
                    "group_id":room.group.id,"max_running_seats":limit
                }),
            )
            .await
            .unwrap_err();
        assert!(
            error["message"]
                .as_str()
                .unwrap()
                .contains("max_running_seats")
        );
        assert_eq!(room_files(&room.group), before);
    }
    let updated: BotGroupRecord = room
        .client
        .call_ok(
            "bots/groups/update",
            json!({
                "group_id":room.group.id,"revision":room.group.revision,"max_running_seats":2
            }),
        )
        .await;
    assert_eq!(updated.max_running_seats, 2);
    assert_eq!(room.read(None).await.group.max_running_seats, 2);
    room.check_wave(2).await;
    room.client.close().await;
}

#[cfg(feature = "fake-runtime")]
#[tokio::test]
async fn seat_concurrency_waiting_and_threads_share_the_queue() {
    let Some(mut room) =
        SeatGroup::approvals("seat_concurrency_waiting_and_threads_share_the_queue").await
    else {
        return;
    };
    let created: BotGroupCreateThreadResult = room
        .client
        .call_ok(
            "bots/groups/create_thread",
            json!({"group_id":room.group.id,"title":"子话题"}),
        )
        .await;
    let sub = Some(created.thread.id.as_str());
    room.set_limit(1).await;
    room.send(None, "@甲 等审批").await;
    let first = room.waiting(0).await;
    for (thread, text) in [(sub, "@乙 @丙 按顺序核对"), (None, "@丁 最后核对")] {
        let sent = room.send(thread, text).await;
        assert!(
            sent.message
                .turns
                .iter()
                .all(|turn| turn.status == BotGroupTurnStatus::Queued
                    && turn.queue_reason.as_deref() == Some("并发已满"))
        );
    }
    room.set_limit(2).await;
    let second = room.waiting(1).await;
    assert_eq!(second.thread_id.as_deref(), sub);
    assert_eq!(room.set_limit(1).await.waiting_members.len(), 2);
    decline_review(&mut room.client, &first.session_path).await;
    room.client
        .wait_matching("first approval resolved", |msg| {
            let turn = &msg["params"]["event"]["message"]["turns"][0];
            (turn["seat_id"] == first.seat_id && turn["status"] == "completed").then_some(())
        })
        .await;
    let read = room.read(sub).await;
    let turns = &read.messages[0].turns;
    assert_eq!(turns[0].status, BotGroupTurnStatus::Waiting);
    assert_eq!(turns[1].status, BotGroupTurnStatus::Queued);
    assert_eq!(turns[1].queue_reason.as_deref(), Some("并发已满"));
    decline_review(&mut room.client, &second.session_path).await;
    let third = room.waiting(2).await;
    assert_eq!(
        room.read(None).await.messages[1].turns[0]
            .queue_reason
            .as_deref(),
        Some("并发已满")
    );
    decline_review(&mut room.client, &third.session_path).await;
    let last = room.waiting(3).await;
    assert!(last.thread_id.is_none());
    decline_review(&mut room.client, &last.session_path).await;
    wait_group_settled(&mut room.client, &room.group.id, None).await;
    assert_eq!(room.starts(), ["甲", "乙", "丙", "丁"]);
    room.client.close().await;
}

#[cfg(feature = "fake-runtime")]
#[tokio::test]
async fn seat_concurrency_held_turn_does_not_take_a_slot() {
    let mut turns = vec![json!({"steps":[{"op":"text","text":"@甲 @乙 接力"}]}); 9];
    turns.push(json!({"steps":[{"op":"text","text":"新任务完成"}]}));
    let Some(mut room) = SeatGroup::new(
        "seat_concurrency_held_turn_does_not_take_a_slot",
        json!(turns),
    )
    .await
    else {
        return;
    };
    room.set_limit(1).await;
    let first = room.send(None, "@甲 开始接力").await;
    wait_group_settled(&mut room.client, &room.group.id, None).await;
    let second = room.send(None, "@甲 新任务").await;
    wait_group_settled(&mut room.client, &room.group.id, None).await;
    let read = room.read(None).await;
    let held: Vec<_> = read
        .messages
        .iter()
        .filter(|m| m.root_message_id.as_ref() == Some(&first.message.id))
        .flat_map(|m| &m.turns)
        .filter(|t| t.status == BotGroupTurnStatus::Held)
        .collect();
    assert_eq!(held.len(), 1);
    assert!(held[0].queue_reason.is_none());
    let next = read
        .messages
        .iter()
        .find(|m| m.id == second.message.id)
        .unwrap();
    assert_eq!(next.turns[0].reply.as_deref(), Some("新任务完成"));
    let home = room.group.path.ancestors().nth(2).unwrap().to_path_buf();
    room.client.close().await;

    let mut restarted = TestClient::new(super::Server::new(home));
    let groups: Vec<BotGroupRecord> = restarted.call_ok("bots/groups/list", json!({})).await;
    let restarted_group = groups.iter().find(|g| g.id == room.group.id).unwrap();
    assert_eq!(restarted_group.live_status, None);
    assert_eq!(restarted_group.member_live, vec![]);
    restarted.close().await;
}

#[cfg(feature = "fake-runtime")]
#[tokio::test]
async fn seat_concurrency_stop_drops_queued_turns_and_retry_joins_the_tail() {
    let Some(mut room) =
        SeatGroup::approvals("seat_concurrency_stop_drops_queued_turns_and_retry_joins_the_tail")
            .await
    else {
        return;
    };
    room.set_limit(1).await;
    let sent = room.send(None, "@甲 @乙 @丙 请核查").await;
    let first = room.waiting(0).await;
    let _: BotGroupRecord = room
        .client
        .call_ok(
            "bots/groups/stop",
            json!({
                "group_id":room.group.id,"seat_id":sent.message.turns[1].seat_id
            }),
        )
        .await;
    let read = room.read(None).await;
    let stopped = &read.messages[0].turns[1];
    assert_eq!(stopped.status, BotGroupTurnStatus::Interrupted);
    assert!(stopped.queue_reason.is_none());
    let retry: BotGroupRetryTurnResult = room
        .client
        .call_ok(
            "bots/groups/retry_turn",
            json!({
                "group_id":room.group.id,"operation_id":stopped.operation_id
            }),
        )
        .await;
    assert_eq!(retry.turn.queue_reason.as_deref(), Some("并发已满"));
    decline_review(&mut room.client, &first.session_path).await;
    let third = room.waiting(2).await;
    decline_review(&mut room.client, &third.session_path).await;
    room.waiting(1).await;
    room.send(None, "@丁 排队").await;
    let _: BotGroupRecord = room
        .client
        .call_ok("bots/groups/stop", json!({"group_id":room.group.id}))
        .await;
    wait_group_settled(&mut room.client, &room.group.id, None).await;
    let read = room.read(None).await;
    let canceled = &read.messages[1].turns[0];
    assert_eq!(canceled.status, BotGroupTurnStatus::Interrupted);
    assert!(canceled.queue_reason.is_none() && canceled.submission_id.is_none());
    assert_eq!(room.starts(), ["甲", "丙", "乙"]);
    room.client.close().await;
}

#[tokio::test]
async fn seat_fork() {
    let Some(home) = isolated_home_child(
        "TC_SEAT_FORK_HOME",
        "app_server::bot_groups_tests::seat_fork",
    ) else {
        return;
    };
    let (mock, mut client) = setup_mock_server_and_client(
        &home,
        vec![sse_chat("源席位的独立答复"), sse_chat("分叉检查完成")],
    )
    .await;
    let (group, dev, _) = audience_group(&mut client).await;
    let bot_dirs = || {
        std::fs::read_dir(home.join("bots"))
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.is_dir())
            .collect::<std::collections::BTreeSet<_>>()
    };
    let before = bot_dirs();
    let _: BotGroupSendResult = client
        .call_ok(
            "bots/groups/send",
            json!({"group_id":group.id,"content":[{"kind":"text","text":"第一次评审"}]}),
        )
        .await;
    wait_group_settled(&mut client, &group.id, None).await;
    let source = &group.members[0];
    let opened: BotGroupOpenSeatResult = client
        .call_ok(
            "bots/groups/open_seat",
            json!({"group_id":group.id,"kind":"fork","from_seat_id":dev.id,"brief":"再次核查"}),
        )
        .await;
    let seat = &opened.group.members[2];
    assert_eq!(opened.seat_ids, std::slice::from_ref(&seat.seat_id));
    let derived = seat.derived.as_ref().unwrap();
    assert_eq!(derived.name, "开发-1");
    assert_eq!(derived.avatar, dev.avatar);
    assert_eq!(derived.cwd, dev.path);
    assert_eq!(derived.model.as_deref(), Some("fixture/m1"));
    assert_eq!(
        derived.origin,
        tiechui_protocol::app::BotGroupSeatOrigin::Fork {
            from_seat_id: dev.id
        }
    );
    assert_ne!(seat.session_id, source.session_id);
    wait_group_settled(&mut client, &group.id, None).await;
    let read: BotGroupReadResult = client
        .call_ok("bots/groups/read", json!({"group_id":group.id}))
        .await;
    let handoff = &read.messages[1];
    assert_eq!(handoff.author, tiechui_protocol::app::BotGroupAuthor::User);
    assert_eq!(
        handoff.intent,
        Some(tiechui_protocol::app::BotGroupIntent::Handoff)
    );
    assert_eq!(handoff.to.as_ref(), Some(&seat.seat_id));
    assert_eq!(handoff.root_seq, None);
    assert_eq!(handoff.text, "再次核查");
    assert_eq!(handoff.turns[0].reply.as_deref(), Some("分叉检查完成"));
    let fork = std::fs::read_to_string(&seat.session_path).unwrap();
    let original = std::fs::read_to_string(&source.session_path).unwrap();
    let header: Value = serde_json::from_str(fork.lines().next().unwrap()).unwrap();
    assert_eq!(header["parent_session"], source.session_path);
    assert!(
        fork.split_once('\n')
            .unwrap()
            .1
            .starts_with(original.split_once('\n').unwrap().1)
    );
    let requests = mock.received_requests().await.unwrap();
    let payload: Value = serde_json::from_slice(&requests[1].body).unwrap();
    let mut messages = payload["messages"].as_array().unwrap().iter();
    assert!(messages.any(|msg| msg["role"] == "assistant"
        && extract_message_content_text(msg).contains("源席位的独立答复")));
    assert!(messages.any(|msg| {
        let text = extract_message_content_text(msg);
        msg["role"] == "user"
            && text.contains("以成员「开发-1」")
            && text.contains("[handoff] 再次核查")
    }));
    assert_eq!(bot_dirs(), before);
    client.close().await;
}

#[tokio::test]
async fn seat_fork_session_hidden_from_bot_list() {
    let Some(home) = isolated_home_child(
        "TC_SEAT_FORK_LIST_HOME",
        "app_server::bot_groups_tests::seat_fork_session_hidden_from_bot_list",
    ) else {
        return;
    };
    let (_mock, mut client) = setup_mock_server_and_client(
        &home,
        vec![sse_chat("源席位答复"), sse_chat("分叉检查完成")],
    )
    .await;
    let (group, dev, _) = audience_group(&mut client).await;
    let main: BotResetHomeResult = client
        .call_ok("bots/reset_home", json!({"bot_id":dev.id}))
        .await;
    let extra: Snapshot = client
        .call_ok("session/open", json!({"cwd":dev.path}))
        .await;
    send_group_turn(&mut client, &group.id, None, "@开发 第一次评审").await;

    let mut viewer = TestClient::new(client.server_clone());
    let mut list = async || {
        let sessions: Vec<SessionSummary> = viewer
            .call_ok("session/list", json!({"cwd":dev.path}))
            .await;
        sessions
            .into_iter()
            .map(|s| s.thread_id)
            .collect::<Vec<_>>()
    };
    let mut samples = Vec::new();
    let opened = {
        let open = client.call_ok::<BotGroupOpenSeatResult>(
            "bots/groups/open_seat",
            json!({"group_id":group.id,"kind":"fork","from_seat_id":dev.id,"brief":"再次核查"}),
        );
        tokio::pin!(open);
        loop {
            if let std::task::Poll::Ready(result) = futures::poll!(&mut open) {
                break result;
            }
            samples.push(list().await);
        }
    };
    assert!(
        !samples.is_empty(),
        "no session/list completed during open_seat"
    );
    samples.push(list().await);
    viewer.disconnect();
    wait_group_settled(&mut client, &group.id, None).await;
    client.close().await;

    let seat = &opened.group.members[2];
    assert_eq!(opened.seat_ids, std::slice::from_ref(&seat.seat_id));
    for ids in samples {
        assert!(
            !ids.contains(&seat.session_id),
            "session/list exposed forked seat {:?} in {ids:?}",
            seat.session_id
        );
        assert!(ids.contains(&main.session.thread_id));
        assert!(ids.contains(&extra.thread_id));
    }
}

#[tokio::test]
async fn seat_fork_cannot_become_the_bot_main_chat() {
    let Some(home) = isolated_home_child(
        "TC_SEAT_FORK_MAIN_HOME",
        "app_server::bot_groups_tests::seat_fork_cannot_become_the_bot_main_chat",
    ) else {
        return;
    };
    let (_mock, mut client) = setup_mock_server_and_client(&home, vec![sse_chat("已核查")]).await;
    let (group, dev, _) = audience_group(&mut client).await;
    let opened: BotGroupOpenSeatResult = client
        .call_ok(
            "bots/groups/open_seat",
            json!({"group_id":group.id,"kind":"fork","from_seat_id":dev.id,"brief":"核查"}),
        )
        .await;
    wait_group_settled(&mut client, &group.id, None).await;
    let result = client
        .call(
            "bots/update",
            json!({"bot_id":dev.id,"chat_session_id":opened.group.members[2].session_id}),
        )
        .await;
    let bots: Vec<BotRecord> = client.call_ok("bots/list", json!({})).await;
    client.close().await;
    let bot = bots.iter().find(|bot| bot.id == dev.id).unwrap();
    assert!(bot.first_run);
    assert!(bot.chat_session_id.is_none(), "{:?}", bot.chat_session_id);
    assert!(result.is_err());
}

#[tokio::test]
async fn seat_cold_session_hidden_from_its_working_directory() {
    let Some(home) = isolated_home_child(
        "TC_SEAT_COLD_LIST_HOME",
        "app_server::bot_groups_tests::seat_cold_session_hidden_from_its_working_directory",
    ) else {
        return;
    };
    let (_mock, mut client) = setup_mock_server_and_client(
        &home,
        vec![sse_chat("席位核查完成"), sse_chat("普通会话答复")],
    )
    .await;
    let (group, _, _) = audience_group(&mut client).await;
    let opened: BotGroupOpenSeatResult = client
        .call_ok(
            "bots/groups/open_seat",
            json!({"group_id":group.id,"kind":"cold","name":"验收","brief":"核查"}),
        )
        .await;
    wait_group_settled(&mut client, &group.id, None).await;
    let seat = &opened.group.members[2];
    let cwd = &seat.derived.as_ref().unwrap().cwd;
    let ordinary: Snapshot = client.call_ok("session/open", json!({"cwd":cwd})).await;
    super::worktree_tests::run_user_turn(&mut client, &ordinary.thread_id, "查看目录").await;
    let listed: Vec<SessionSummary> = client
        .call_ok("session/list", json!({"cwd":cwd,"archived":true}))
        .await;
    client.close().await;
    assert!(listed.iter().any(|s| s.thread_id == ordinary.thread_id));
    assert!(!listed.iter().any(|s| s.thread_id == seat.session_id));
}

#[tokio::test]
async fn seat_release() {
    let Some(home) = isolated_home_child(
        "TC_SEAT_RELEASE_HOME",
        "app_server::bot_groups_tests::seat_release",
    ) else {
        return;
    };
    tiechui_config::private::create_dir_all(&home).unwrap();
    let (mock, mut client) = setup_mock_server_and_client(&home, vec![sse_chat("验收通过")]).await;
    let (group, dev, _) = audience_group(&mut client).await;
    std::fs::write(dev.path.join("SOUL.md"), "RESIDENT_SOUL_MARKER").unwrap();
    std::fs::write(dev.path.join("MEMORY.md"), "RESIDENT_MEMORY_MARKER").unwrap();
    let opened: BotGroupOpenSeatResult = client
        .call_ok(
            "bots/groups/open_seat",
            json!({"group_id":group.id,"kind":"cold","name":"验收","brief":"核对清单"}),
        )
        .await;
    let seat = opened.group.members.last().unwrap();
    let derived = seat.derived.as_ref().unwrap();
    let cwd = group.path.join("seats").join(&seat.seat_id);
    assert_eq!(derived.cwd, cwd);
    assert_eq!(derived.model.as_deref(), Some("fixture/m1"));
    #[cfg(unix)]
    assert_mode(&cwd, 0o700);
    wait_group_settled(&mut client, &group.id, None).await;
    let read: BotGroupReadResult = client
        .call_ok("bots/groups/read", json!({"group_id":group.id}))
        .await;
    let row = &read.messages[0];
    assert_eq!(
        row.request_view.as_ref().unwrap().status,
        BotGroupRequestStatus::Done
    );
    assert_eq!(read.group.members, group.members);
    assert_eq!(read.group.released_seats.len(), 1);
    assert_eq!(read.group.released_seats[0].seat_id, seat.seat_id);
    assert_eq!(read.group.released_seats[0].seat_name, "验收");
    assert_eq!(
        read.group.former_session_ids,
        std::slice::from_ref(&seat.session_id)
    );
    assert!(client.server_clone().live(&seat.session_id).is_err());
    assert!(row.turns[0].revoked);
    assert!(row.turns[0].frozen_turn.is_some());
    assert_eq!(row.turns[0].reply.as_deref(), Some("验收通过"));
    let text = request_messages_text(&mock.received_requests().await.unwrap()[0]);
    assert!(text.contains("以成员「验收」"));
    assert!(!text.contains("RESIDENT_SOUL_MARKER"));
    assert!(!text.contains("RESIDENT_MEMORY_MARKER"));
    set_mode_0600(&home.join("providers.toml"));
    assert_doctor_ok(&home).await;
    client.close().await;
}

fn hold_for_review(id: &str) -> String {
    sse_tool_calls(&[(id, "bash", json!({"command":"echo REVIEW > review.txt"}))])
}

#[tokio::test]
async fn seat_release_during_cold_start_does_not_reopen_the_session() {
    let Some(home) = isolated_home_child(
        "TC_SEAT_CLOSE_HOME",
        "app_server::bot_groups_tests::seat_release_during_cold_start_does_not_reopen_the_session",
    ) else {
        return;
    };
    let (_mock, mut client) = setup_mock_server_and_client(&home, vec![sse_chat("继续评审")]).await;
    let (group, _, _) = audience_group(&mut client).await;
    let opened: BotGroupOpenSeatResult = client
        .call_ok(
            "bots/groups/open_seat",
            json!({
                "group_id":group.id,"kind":"cold","name":"临时检查","brief":"检查"
            }),
        )
        .await;
    let seat = &opened.group.members[2];
    let _: BotGroupRecord = client
        .call_ok(
            "bots/groups/release_seat",
            json!({
                "group_id":group.id, "seat_id":seat.seat_id
            }),
        )
        .await;
    let _: BotGroupSendResult = client
        .call_ok(
            "bots/groups/send",
            json!({
                "group_id":group.id, "content":[{"kind":"text","text":"继续"}]
            }),
        )
        .await;
    wait_group_settled(&mut client, &group.id, None).await;
    let read: BotGroupReadResult = client
        .call_ok("bots/groups/read", json!({"group_id":group.id}))
        .await;
    assert_eq!(
        read.messages[0].turns[0].status,
        BotGroupTurnStatus::Interrupted
    );
    assert_eq!(read.messages[1].turns[0].reply.as_deref(), Some("继续评审"));
    assert!(
        client.server_clone().live(&seat.session_id).is_err(),
        "released session reopened"
    );
    client.close().await;
}

async fn decline_review(client: &mut TestClient, path: &str) {
    let snapshot: Snapshot = client.call_ok("session/open", json!({"path":path})).await;
    let approval_id = snapshot
        .events
        .iter()
        .rev()
        .find_map(|ev| match &ev.event {
            tiechui_protocol::EventKind::ApprovalRequested { approval_id, .. } => {
                Some(approval_id.clone())
            }
            _ => None,
        })
        .expect("pending approval");
    let _: Value = client.call_ok("session/submit", json!({
        "thread_id":snapshot.thread_id,
        "op":Op::ApprovalResponse { approval_id, turn_id: None, decision: ApprovalDecision::Deny { reason: None } }
    })).await;
}

#[tokio::test]
async fn seat_release_kept_until_manually_stopped() {
    let Some(home) = isolated_home_child(
        "TC_SEAT_KEEP_HOME",
        "app_server::bot_groups_tests::seat_release_kept_until_manually_stopped",
    ) else {
        return;
    };
    let (_mock, mut client) = setup_mock_server_and_client(
        &home,
        vec![
            hold_for_review("keep"),
            sse_chat("已核查"),
            hold_for_review("release"),
        ],
    )
    .await;
    let (group, dev, _) = audience_group(&mut client).await;
    let _: Value = client
        .call_ok("trust", json!({"cwd":dev.path,"allow":true}))
        .await;
    let opened: BotGroupOpenSeatResult = client
        .call_ok(
            "bots/groups/open_seat",
            json!({"group_id":group.id,"kind":"fork","from_seat_id":dev.id,"brief":"核查"}),
        )
        .await;
    let seat = &opened.group.members[2];
    let waiting = wait_waiting_member(&mut client, &group.id, &seat.seat_id).await;
    assert_eq!(waiting.seat_name, "开发-1");
    let params = json!({"group_id":group.id,"seat_id":seat.seat_id});
    let kept: BotGroupRecord = client
        .call_ok("bots/groups/keep_seat", params.clone())
        .await;
    assert!(kept.members[2].derived.as_ref().unwrap().kept);
    decline_review(&mut client, &seat.session_path).await;
    wait_group_settled(&mut client, &group.id, None).await;
    let read: BotGroupReadResult = client
        .call_ok("bots/groups/read", json!({"group_id":group.id}))
        .await;
    assert_eq!(
        read.messages[0].request_view.as_ref().unwrap().status,
        BotGroupRequestStatus::Done
    );
    assert_eq!(read.group.members[2].seat_id, seat.seat_id);
    assert!(read.group.released_seats.is_empty());
    let preview: Value = client
        .call_ok(
            "bots/groups/preview_audience",
            json!({"group_id":group.id,"text":"@开发-1 再查"}),
        )
        .await;
    assert_eq!(preview["wake"], json!([seat.seat_id]));
    let sent: BotGroupSendResult = client
        .call_ok(
            "bots/groups/send",
            json!({"group_id":group.id,"content":[{"kind":"text","text":"@开发-1 再查"}]}),
        )
        .await;
    assert_eq!(sent.message.turns[0].seat_id, seat.seat_id);
    assert_eq!(sent.message.mention_spans.len(), 1);
    wait_waiting_member(&mut client, &group.id, &seat.seat_id).await;
    let released: BotGroupRecord = client.call_ok("bots/groups/release_seat", params).await;
    assert_eq!(released.members, group.members);
    assert_eq!(released.released_seats[0].seat_id, seat.seat_id);
    assert!(released.waiting_members.is_empty());
    assert!(client.server_clone().live(&seat.session_id).is_err());
    let read: BotGroupReadResult = client
        .call_ok("bots/groups/read", json!({"group_id":group.id}))
        .await;
    assert_eq!(
        read.messages[1].turns[0].status,
        BotGroupTurnStatus::Interrupted
    );
    for row in &read.messages {
        assert!(row.turns[0].revoked);
        assert!(row.turns[0].frozen_turn.is_some());
    }
    client.close().await;
}

async fn poll_once_ready<F: std::future::Future + Unpin>(fut: &mut F) -> Option<F::Output> {
    tokio::select! {
        biased;
        out = fut => Some(out),
        _ = std::future::ready(()) => None,
    }
}

async fn wait_turn_submitted_without_session_turn_id(client: &mut TestClient, group_id: &str) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let read: BotGroupReadResult = client
            .call_ok("bots/groups/read", json!({"group_id": group_id}))
            .await;
        if let Some(turn) = read.messages.get(1).and_then(|m| m.turns.first())
            && turn.submission_id.is_some()
        {
            assert!(
                turn.session_turn_id.is_none(),
                "precondition: paused seat queue must not start a turn before group_mutex is held"
            );
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for turn submission in group {group_id}"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

async fn release_seat_while_turn_waits_without_session_turn_id(
    client: &mut TestClient,
    group: &BotGroupRecord,
    seat: &tiechui_protocol::app::BotGroupMember,
    params: Value,
) -> BotGroupRecord {
    use tiechui_protocol::EventKind;

    let server = client.server_clone();
    let group_mutex = server.bot_groups.group_mutex(&group.id);
    let held_guard = group_mutex.lock_owned().await;
    let mut release_client = TestClient::new(server);
    let mut release_fut = Box::pin(release_client.call("bots/groups/release_seat", params));

    let release_done = poll_once_ready(&mut release_fut).await;
    assert!(
        release_done.is_none(),
        "release_seat must wait behind held group_mutex"
    );

    let _: Value = client
        .call_ok(
            "session/submit",
            json!({
                "thread_id": seat.session_id,
                "op": { "kind": "set_queue_paused", "paused": false }
            }),
        )
        .await;

    while !matches!(
        client.next_event(&seat.session_id).await,
        EventKind::ApprovalRequested { .. }
    ) {}
    let pre_msgs = tiechui_workspace::read_group_room_messages(&group.path, None, |_| {
        tiechui_workspace::BotGroupRequestContext::Turn
    })
    .unwrap();
    assert!(
        pre_msgs[1].turns[0].session_turn_id.is_none(),
        "precondition: session_turn_id must still be unpersisted before release_seat runs"
    );

    drop(held_guard);
    let release_val = release_fut.await.expect("release_seat should succeed");
    release_client.close().await;
    serde_json::from_value(release_val).unwrap()
}

#[tokio::test]
async fn seat_release_freezes_active_turn_before_session_turn_id_persists() {
    use tiechui_protocol::EventKind;

    let Some(home) = isolated_home_child(
        "TC_SEAT_FREEZE_ORDER_HOME",
        "app_server::bot_groups_tests::seat_release_freezes_active_turn_before_session_turn_id_persists",
    ) else {
        return;
    };
    let (_mock, mut client) = setup_mock_server_and_client(
        &home,
        vec![
            hold_for_review("keep"),
            sse_chat("已核查"),
            hold_for_review("release"),
        ],
    )
    .await;
    let (group, dev, _) = audience_group(&mut client).await;
    let _: Value = client
        .call_ok("trust", json!({"cwd":dev.path,"allow":true}))
        .await;
    let opened: BotGroupOpenSeatResult = client
        .call_ok(
            "bots/groups/open_seat",
            json!({"group_id":group.id,"kind":"fork","from_seat_id":dev.id,"brief":"核查"}),
        )
        .await;
    let seat = &opened.group.members[2];
    wait_waiting_member(&mut client, &group.id, &seat.seat_id).await;
    let params = json!({"group_id":group.id,"seat_id":seat.seat_id});
    let _: BotGroupRecord = client
        .call_ok("bots/groups/keep_seat", params.clone())
        .await;
    decline_review(&mut client, &seat.session_path).await;
    wait_group_settled(&mut client, &group.id, None).await;
    client.drain_notices();

    let _: Value = client
        .call_ok(
            "session/submit",
            json!({
                "thread_id": seat.session_id,
                "op": { "kind": "set_queue_paused", "paused": true }
            }),
        )
        .await;
    while !matches!(
        client.next_event(&seat.session_id).await,
        EventKind::QueueUpdated { paused: true, .. }
    ) {}

    let sent: BotGroupSendResult = client
        .call_ok(
            "bots/groups/send",
            json!({"group_id":group.id,"content":[{"kind":"text","text":"@开发-1 再查"}]}),
        )
        .await;
    assert_eq!(sent.message.turns[0].seat_id, seat.seat_id);

    wait_turn_submitted_without_session_turn_id(&mut client, &group.id).await;

    let released =
        release_seat_while_turn_waits_without_session_turn_id(&mut client, &group, seat, params)
            .await;
    assert_eq!(released.released_seats[0].seat_id, seat.seat_id);

    let read: BotGroupReadResult = client
        .call_ok("bots/groups/read", json!({"group_id":group.id}))
        .await;
    assert_eq!(
        read.messages[1].turns[0].status,
        BotGroupTurnStatus::Interrupted
    );
    for row in &read.messages {
        assert!(row.turns[0].revoked);
        assert!(
            row.turns[0].frozen_turn.is_some(),
            "released seat turn {} lost frozen_turn (session_turn_id={:?})",
            row.id,
            row.turns[0].session_turn_id
        );
    }
    client.close().await;
}

#[tokio::test]
async fn seat_release_distinguishes_reports_failures_and_room_stop() {
    use crate::bot::{GroupAction, group_cli::RoomPost};
    use tiechui_protocol::app::{BotGroupAuthor, BotGroupIntent};
    let Some(home) = isolated_home_child(
        "TC_SEAT_REPORT_HOME",
        "app_server::bot_groups_tests::seat_release_distinguishes_reports_failures_and_room_stop",
    ) else {
        return;
    };
    let (_mock, mut client) = setup_retry_mock_client(
        &home,
        ModelAndBotResponder::new(vec![
            (
                "开发-1",
                vec![hold_for_review("report"), sse_chat("NO_REPLY")],
            ),
            ("开发-2", vec![hold_for_review("stop")]),
        ]),
    )
    .await;
    let (group, dev, _) = audience_group(&mut client).await;
    let _: Value = client
        .call_ok("trust", json!({"cwd":dev.path,"allow":true}))
        .await;
    let params = json!({"group_id":group.id});
    let fork = json!({"group_id":group.id,"kind":"fork","from_seat_id":dev.id,"brief":"测试"});
    let opened: BotGroupOpenSeatResult =
        client.call_ok("bots/groups/open_seat", fork.clone()).await;
    let seat = &opened.group.members[2];
    wait_waiting_member(&mut client, &group.id, &seat.seat_id).await;
    let server = client.server_clone();
    let report = GroupAction::Post(RoomPost {
        text: "缺少资料".into(),
        refs: vec![1],
        intent: Some(BotGroupIntent::Blocked),
        to: None,
    });
    super::bot_groups::group_action(&server, &seat.session_id.0, report)
        .await
        .unwrap();
    let read: BotGroupReadResult = client.call_ok("bots/groups/read", params.clone()).await;
    assert_eq!(
        read.messages[0].request_view.as_ref().unwrap().status,
        BotGroupRequestStatus::Blocked
    );
    assert!(
        matches!(&read.messages[1].author, BotGroupAuthor::Seat { seat_id, .. } if seat_id == &seat.seat_id)
    );
    assert!(read.group.released_seats.is_empty());
    decline_review(&mut client, &seat.session_path).await;
    wait_group_settled(&mut client, &group.id, None).await;
    let read: BotGroupReadResult = client.call_ok("bots/groups/read", params.clone()).await;
    assert_eq!(read.group.released_seats[0].seat_id, seat.seat_id);
    assert!(server.live(&seat.session_id).is_err());

    let failed: BotGroupOpenSeatResult = client.call_ok("bots/groups/open_seat",
        json!({"group_id":group.id,"kind":"cold","name":"失败席","model":"fixture/bad","brief":"会失败"})).await;
    wait_group_settled(&mut client, &group.id, None).await;
    let read: BotGroupReadResult = client.call_ok("bots/groups/read", params.clone()).await;
    let request = read.messages.last().unwrap();
    assert_eq!(
        request.request_view.as_ref().unwrap().status,
        BotGroupRequestStatus::Blocked
    );
    assert_eq!(request.turns[0].status, BotGroupTurnStatus::Failed);
    assert_eq!(read.group.members[2].seat_id, failed.seat_ids[0]);
    let canceled: BotGroupOpenSeatResult = client.call_ok("bots/groups/open_seat", fork).await;
    let waiting = wait_waiting_member(&mut client, &group.id, &canceled.seat_ids[0]).await;
    assert_eq!(waiting.seat_name, "开发-2");
    let _: BotGroupRecord = client.call_ok("bots/groups/stop", params.clone()).await;
    wait_group_settled(&mut client, &group.id, None).await;
    let read: BotGroupReadResult = client.call_ok("bots/groups/read", params).await;
    assert_eq!(
        read.messages
            .last()
            .unwrap()
            .request_view
            .as_ref()
            .unwrap()
            .status,
        BotGroupRequestStatus::Canceled
    );
    assert_eq!(read.group.members[3].seat_id, canceled.seat_ids[0]);
    assert_eq!(read.group.released_seats.len(), 1);
    client.close().await;
}

fn room_files(group: &BotGroupRecord) -> std::collections::BTreeMap<std::path::PathBuf, Vec<u8>> {
    std::fs::read_dir(&group.path)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|path| path.is_file())
        .map(|path| (path.clone(), std::fs::read(path).unwrap()))
        .collect()
}

#[cfg(feature = "fake-runtime")]
#[tokio::test]
async fn seat_open_failure_leaves_nothing() {
    use tiechui_runtime::fake::{LOG_ENV, SCRIPT_ENV};

    let Some(home) = super::tests::isolated_home_child_with(
        "TC_SEAT_OPEN_FAILURE_HOME",
        "app_server::bot_groups_tests::seat_open_failure_leaves_nothing",
        |cmd, home| {
            // The first fake start appends its log to the script, so the second cannot parse it.
            let script = home.join("one-shot.json");
            std::fs::write(&script, "{}\n").unwrap();
            cmd.env(SCRIPT_ENV, &script).env(LOG_ENV, &script);
        },
    ) else {
        return;
    };
    let (_mock, mut client) =
        setup_mock_server_and_client(&home, vec![sse_chat("源席位答复"), sse_chat("重试完成")])
            .await;
    let (group, dev, _) = audience_group(&mut client).await;
    send_group_turn(&mut client, &group.id, None, "@开发 第一次评审").await;
    set_group_model(&mut client, &group, &dev.id, "fake", "fake-small").await;
    let sessions = tiechui_session::session_dir(&home, &dev.path).unwrap();
    let session_files = || {
        std::fs::read_dir(&sessions)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<std::collections::BTreeSet<_>>()
    };
    let before = session_files();
    let room = room_files(&group);
    let server = client.server_clone();
    let ids = server.bot_groups.group_session_ids(&home);
    let err = client
        .call(
            "bots/groups/open_seat",
            json!({
                "group_id":group.id,"kind":"batch","from_seat_id":dev.id,"briefs":["甲","乙"]
            }),
        )
        .await
        .unwrap_err();
    assert!(
        err["message"].as_str().unwrap().contains("one-shot.json"),
        "{err}"
    );
    let log = std::fs::read_to_string(home.join("one-shot.json")).unwrap();
    assert_eq!(log.matches("start resume=").count(), 1, "{log}");
    for cwd in [&dev.path, &home.join("bot-groups")] {
        let listed: Vec<SessionSummary> = client
            .call_ok("session/list", json!({"cwd":cwd,"archived":true}))
            .await;
        assert!(listed.is_empty(), "{listed:?}");
    }
    assert_eq!(room_files(&group), room);
    assert_eq!(session_files(), before, "failed batch left session files");
    assert_eq!(server.bot_groups.group_session_ids(&home), ids);
    assert!(
        super::lock(&server.sessions)
            .keys()
            .all(|id| ids.contains(id)),
        "failed batch left a live session"
    );

    set_group_model(&mut client, &group, &dev.id, "chui", "fixture/m1").await;
    let opened: BotGroupOpenSeatResult = client
        .call_ok(
            "bots/groups/open_seat",
            json!({"group_id":group.id,"kind":"fork","from_seat_id":dev.id,"brief":"重试"}),
        )
        .await;
    assert_eq!(
        opened.group.members[2].derived.as_ref().unwrap().name,
        "开发-1"
    );
    wait_group_settled(&mut client, &group.id, None).await;
    client.close().await;
}

#[tokio::test]
async fn seat_open_rejects() {
    let Some(home) = isolated_home_child(
        "TC_SEAT_REJECT_HOME",
        "app_server::bot_groups_tests::seat_open_rejects",
    ) else {
        return;
    };
    let (_mock, mut client) = setup_retry_mock_client(
        &home,
        ModelAndBotResponder::new(vec![("开发", vec![hold_for_review("busy")])]),
    )
    .await;
    let (group, dev, qa) = audience_group(&mut client).await;
    let _: Value = client
        .call_ok("trust", json!({"cwd":dev.path,"allow":true}))
        .await;
    let _: BotGroupSendResult = client
        .call_ok(
            "bots/groups/send",
            json!({"group_id":group.id,"content":[{"kind":"text","text":"等待审批"}]}),
        )
        .await;
    client
        .wait_matching("source turn waiting", |msg| {
            let turn = &msg["params"]["event"]["message"]["turns"][0];
            (turn["seat_id"] == dev.id && turn["status"] == "waiting").then_some(())
        })
        .await;
    let before = room_files(&group);
    for (kind, message) in [
        (
            json!({"kind":"fork","from_seat_id":dev.id,"brief":"审核"}),
            "正在运行",
        ),
        (
            json!({"kind":"cold","name":" 开发 ","brief":"审核"}),
            "already exists",
        ),
        (
            json!({"kind":"cold","name":"aLL","brief":"审核"}),
            "reserved",
        ),
        (
            json!({"kind":"cold","name":"  ","brief":"审核"}),
            "seat name",
        ),
        (
            json!({"kind":"batch","from_seat_id":qa.id,"briefs":["正常"," "]}),
            "任务说明",
        ),
        (
            json!({"kind":"batch","from_seat_id":qa.id,"briefs":vec!["任务";15]}),
            "16",
        ),
    ] {
        let mut params = kind;
        params["group_id"] = json!(group.id);
        let err = client
            .call("bots/groups/open_seat", params)
            .await
            .unwrap_err();
        assert!(
            err["message"].as_str().unwrap().contains(message),
            "{err:?}"
        );
        assert_eq!(room_files(&group), before);
    }
    assert!(!group.path.join("seats").exists());
    let _: BotGroupRecord = client
        .call_ok("bots/groups/stop", json!({"group_id":group.id}))
        .await;
    wait_group_settled(&mut client, &group.id, None).await;
    let _: BotGroupOpenSeatResult = client.call_ok("bots/groups/open_seat",
        json!({"group_id":group.id,"kind":"cold","name":"审校","brief":"核对","model":"fixture/bad"})).await;
    wait_group_settled(&mut client, &group.id, None).await;
    let mut ids = vec![dev.id, qa.id];
    for i in 1..=14 {
        let bot: BotRecord = client
            .call_ok("bots/create", json!({"name":format!("常驻{i}")}))
            .await;
        ids.push(bot.id);
    }
    let full: BotGroupRecord = client
        .call_ok(
            "bots/groups/update",
            json!({"group_id":group.id,"resident_seat_ids":&ids[..15]}),
        )
        .await;
    assert_eq!(full.members.len(), 16);
    let before = room_files(&group);
    for (method, params) in [
        (
            "bots/groups/open_seat",
            json!({"group_id":group.id,"kind":"cold","name":"溢出","brief":"核对"}),
        ),
        (
            "bots/groups/update",
            json!({"group_id":group.id,"resident_seat_ids":ids}),
        ),
    ] {
        let err = client.call(method, params).await.unwrap_err();
        assert!(err["message"].as_str().unwrap().contains("16"), "{err:?}");
        assert_eq!(room_files(&group), before);
    }
    client.close().await;
}

#[tokio::test]
async fn seat_residents_only_for_bot_deletion_and_new_threads() {
    let Some(home) = isolated_home_child(
        "TC_SEAT_RESIDENTS_HOME",
        "app_server::bot_groups_tests::seat_residents_only_for_bot_deletion_and_new_threads",
    ) else {
        return;
    };
    let (_mock, mut client) =
        setup_retry_mock_client(&home, ModelAndBotResponder::new(vec![])).await;
    let (group, dev, qa) = audience_group(&mut client).await;
    let mut args = json!({"group_id":group.id,"kind":"cold","name":"审校","brief":"核对","model":"fixture/bad"});
    let main: BotGroupOpenSeatResult = client.call_ok("bots/groups/open_seat", args.clone()).await;
    wait_group_settled(&mut client, &group.id, None).await;
    let err = client
        .call("bots/delete", json!({"bot_id":dev.id}))
        .await
        .unwrap_err();
    assert!(
        err["message"].as_str().unwrap().contains("2 人群聊"),
        "{err:?}"
    );
    let thread: BotGroupCreateThreadResult = client
        .call_ok("bots/groups/create_thread", json!({"group_id":group.id}))
        .await;
    assert_eq!(thread.thread.members.len(), 2);
    assert!(thread.thread.members.iter().all(|m| m.derived.is_none()));
    args["thread_id"] = json!(thread.thread.id);
    let sub: BotGroupOpenSeatResult = client.call_ok("bots/groups/open_seat", args).await;
    wait_group_settled(&mut client, &group.id, Some(&thread.thread.id)).await;
    let updated: BotGroupRecord = client
        .call_ok(
            "bots/groups/update",
            json!({
                "group_id":group.id,"resident_seat_ids":[qa.id, dev.id]
            }),
        )
        .await;
    assert_eq!(updated.members[0].seat_id, qa.id);
    assert_eq!(updated.members[2], main.group.members[2]);
    assert_eq!(
        updated.threads[0].members[2],
        sub.group.threads[0].members[2]
    );
    let released: BotGroupRecord = client
        .call_ok(
            "bots/groups/release_seat",
            json!({
                "group_id":group.id,"thread_id":thread.thread.id,"seat_id":sub.seat_ids[0]
            }),
        )
        .await;
    assert_eq!(
        released.threads[0].released_seats[0].seat_id,
        sub.seat_ids[0]
    );
    assert!(released.released_seats.is_empty());
    assert_eq!(released.members, updated.members);
    client.close().await;
}

#[cfg(feature = "fake-runtime")]
#[tokio::test]
async fn seat_cold_runtime_switch_clears_inherited_model() {
    let Some(home) = super::tests::isolated_home_child_with(
        "TC_SEAT_COLD_RT_HOME",
        "app_server::bot_groups_tests::seat_cold_runtime_switch_clears_inherited_model",
        |cmd, home| {
            let dir = home.parent().unwrap();
            cmd.env(tiechui_runtime::fake::SCRIPT_ENV, dir.join("runtime.json"))
                .env(tiechui_runtime::fake::LOG_ENV, dir.join("runtime.log"));
        },
    ) else {
        return;
    };
    let dir = home.parent().unwrap();
    let (_mock, mut client) = setup_retry_mock_client(
        &home,
        ModelAndBotResponder::new(vec![("切原生", vec![sse_chat("原生完成")])]),
    )
    .await;
    let fake_bot: BotRecord = client
        .call_ok(
            "bots/create",
            json!({"name":"外部","runtime":"fake","model":"fake-small"}),
        )
        .await;
    let native_bot: BotRecord = client
        .call_ok(
            "bots/create",
            json!({"name":"原生","runtime":"chui","model":"fixture/m2"}),
        )
        .await;
    let group: BotGroupRecord = client
        .call_ok(
            "bots/groups/create",
            json!({
                "name":"切运行时冷启动",
                "resident_seat_ids":[fake_bot.id, native_bot.id]
            }),
        )
        .await;
    std::fs::write(
        dir.join("runtime.json"),
        json!({"turns":[{"steps":[{"op":"text","text":"外部完成"}]}]}).to_string(),
    )
    .unwrap();

    let to_native: BotGroupOpenSeatResult = client
        .call_ok(
            "bots/groups/open_seat",
            json!({
                "group_id":group.id,"kind":"cold","name":"切原生","brief":"核查","runtime":"chui"
            }),
        )
        .await;
    let native_seat = to_native
        .group
        .members
        .iter()
        .find(|m| m.seat_id == to_native.seat_ids[0])
        .unwrap()
        .derived
        .as_ref()
        .unwrap();
    assert_eq!(native_seat.runtime, "chui");
    assert_eq!(native_seat.model.as_deref(), Some("fixture/m1"));
    wait_group_settled(&mut client, &group.id, None).await;

    let _: BotGroupRecord = client
        .call_ok(
            "bots/groups/update",
            json!({
                "group_id":group.id,"reply_mode":{"kind":"seat","seat_id":native_bot.id}
            }),
        )
        .await;
    let to_fake: BotGroupOpenSeatResult = client
        .call_ok(
            "bots/groups/open_seat",
            json!({
                "group_id":group.id,"kind":"cold","name":"切外部","brief":"复核","runtime":"fake"
            }),
        )
        .await;
    let fake_seat = to_fake
        .group
        .members
        .iter()
        .find(|m| m.seat_id == to_fake.seat_ids[0])
        .unwrap()
        .derived
        .as_ref()
        .unwrap();
    assert_eq!(fake_seat.runtime, "fake");
    assert_eq!(fake_seat.model, None);
    wait_group_settled(&mut client, &group.id, None).await;
    let log = std::fs::read_to_string(dir.join("runtime.log")).unwrap();
    assert!(log.contains("model=none"), "{log}");
    client.close().await;
}

#[tokio::test]
async fn seat_fork_member_batch_waits_for_its_turn_end() {
    use tiechui_protocol::app::{
        BotGroupAuthor, BotGroupIntent, BotGroupOpenSeatKind, BotGroupOpenSeatParams,
    };
    let Some(home) = isolated_home_child(
        "TC_SEAT_SELF_HOME",
        "app_server::bot_groups_tests::seat_fork_member_batch_waits_for_its_turn_end",
    ) else {
        return;
    };
    let (mock, mut client) = setup_retry_mock_client(
        &home,
        ModelAndBotResponder::new(vec![
            (
                "开发",
                vec![
                    hold_for_review("batch"),
                    sse_chat("本轮收尾"),
                    sse_chat("汇总完成"),
                ],
            ),
            ("开发-1", vec![sse_chat("第一个结果")]),
            ("开发-2", vec![sse_chat("第二个结果")]),
            ("开发-3", vec![sse_chat("第三个结果")]),
        ]),
    )
    .await;
    let (group, dev, _) = audience_group(&mut client).await;
    let _: Value = client
        .call_ok("trust", json!({"cwd":dev.path,"allow":true}))
        .await;
    let sent: BotGroupSendResult = client
        .call_ok(
            "bots/groups/send",
            json!({
                "group_id":group.id,"content":[{"kind":"text","text":"并行核查"}]
            }),
        )
        .await;
    let waiting = wait_waiting_member(&mut client, &group.id, &dev.id).await;
    client
        .wait_matching("opening turn waiting", |msg| {
            let turn = &msg["params"]["event"]["message"]["turns"][0];
            (turn["session_id"] == waiting.session_id.0 && turn["status"] == "waiting")
                .then_some(())
        })
        .await;
    let briefs = vec!["甲".to_owned(), "乙".to_owned(), "丙".to_owned()];
    let params = BotGroupOpenSeatParams {
        group_id: group.id.clone(),
        thread_id: None,
        kind: BotGroupOpenSeatKind::Batch {
            from_seat_id: dev.id.clone(),
            briefs: briefs.clone(),
        },
    };
    let server = client.server_clone();
    let before = room_files(&group);
    let result = super::bot_groups::open_seat(&server, params.clone(), Some(&waiting.session_id))
        .await
        .unwrap();
    let opened: BotGroupOpenSeatResult = serde_json::from_value(result).unwrap();
    assert_eq!(opened.seat_ids.len(), 3);
    for (kind, error) in [
        (
            json!({"kind":"cold","name":"开发-2","brief":"同名"}),
            "already exists",
        ),
        (
            json!({"kind":"batch","from_seat_id":group.members[1].seat_id,"briefs":vec!["分片";12]}),
            "16",
        ),
    ] {
        let mut request = kind;
        request["group_id"] = json!(group.id);
        let rejected = client
            .call("bots/groups/open_seat", request)
            .await
            .unwrap_err();
        assert!(
            rejected["message"].as_str().unwrap().contains(error),
            "{rejected}"
        );
    }
    assert_eq!(room_files(&group), before);
    decline_review(&mut client, &waiting.session_path).await;
    wait_group_settled(&mut client, &group.id, None).await;
    let read: BotGroupReadResult = client
        .call_ok("bots/groups/read", json!({"group_id":group.id}))
        .await;
    let requests: Vec<_> = read
        .messages
        .iter()
        .filter(|m| m.intent == Some(BotGroupIntent::Handoff))
        .collect();
    assert_eq!(requests.len(), 3);
    for (i, row) in requests.iter().enumerate() {
        assert!(matches!(&row.author, BotGroupAuthor::Seat { seat_id, .. } if seat_id == &dev.id));
        assert_eq!(row.root_message_id.as_ref(), Some(&sent.message.id));
        assert_eq!(row.refs, [sent.message.seq]);
        assert_eq!(row.to.as_ref(), Some(&opened.seat_ids[i]));
        assert_eq!(row.text, briefs[i]);
        assert_eq!(row.turns[0].seat_name, format!("开发-{}", i + 1));
        assert_eq!(
            row.request_view.as_ref().unwrap().status,
            BotGroupRequestStatus::Done
        );
    }
    assert_eq!(read.group.released_seats.len(), 3);
    assert_eq!(
        read.messages
            .iter()
            .filter(|m| matches!(m.notice, Some(BotGroupNotice::PeerResults { .. })))
            .count(),
        1
    );
    let requests = mock.received_requests().await.unwrap();
    let mut forks = 0;
    for req in requests {
        let text = request_messages_text(&req);
        if text.contains("以成员「开发-") {
            forks += 1;
            let payload: Value = serde_json::from_slice(&req.body).unwrap();
            assert!(
                payload["messages"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|m| m["role"] == "assistant"
                        && extract_message_content_text(m).contains("本轮收尾"))
            );
        }
    }
    assert_eq!(forks, 3);
    assert!(
        super::bot_groups::open_seat(&server, params, Some(&waiting.session_id))
            .await
            .is_err()
    );
    client.close().await;
}

#[cfg(feature = "fake-runtime")]
#[tokio::test]
async fn seat_fork_external_native_and_handoff() {
    let Some(home) = super::tests::isolated_home_child_with(
        "TC_SEAT_EXTERNAL_HOME",
        "app_server::bot_groups_tests::seat_fork_external_native_and_handoff",
        |cmd, home| {
            let dir = home.parent().unwrap();
            cmd.env(tiechui_runtime::fake::SCRIPT_ENV, dir.join("runtime.json"))
                .env(tiechui_runtime::fake::LOG_ENV, dir.join("runtime.log"));
        },
    ) else {
        return;
    };
    let dir = home.parent().unwrap();
    let (mock, mut client) = setup_mock_server_and_client(&home, vec![sse_chat("核查完毕")]).await;
    let mut bots = Vec::new();
    for name in ["原生", "交接"] {
        let bot: BotRecord = client
            .call_ok(
                "bots/create",
                json!({
                    "name":name, "runtime":"fake", "model":"fake-small"
                }),
            )
            .await;
        bots.push(bot);
    }
    let group: BotGroupRecord = client
        .call_ok(
            "bots/groups/create",
            json!({"name":"外部群","resident_seat_ids":[bots[0].id,bots[1].id]}),
        )
        .await;
    for bot in bots {
        let mut script = json!({"turns":[{"steps":[{"op":"text","text":"外部答复"}]}]});
        if bot.name == "原生" {
            script["fork_thread"] = json!({"result":"native-fork-id"});
        }
        std::fs::write(dir.join("runtime.json"), script.to_string()).unwrap();
        let _: BotGroupSendResult = client.call_ok("bots/groups/send", json!({
            "group_id":group.id,"content":[{"kind":"text","text":format!("@{} 请答复",bot.name)}]
        })).await;
        wait_group_settled(&mut client, &group.id, None).await;
        let opened: BotGroupOpenSeatResult = client
            .call_ok(
                "bots/groups/open_seat",
                json!({
                    "group_id":group.id,"kind":"fork","from_seat_id":bot.id,"brief":"继续核查"
                }),
            )
            .await;
        wait_group_settled(&mut client, &group.id, None).await;
        let read: BotGroupReadResult = client
            .call_ok("bots/groups/read", json!({"group_id":group.id}))
            .await;
        let turn = &read.messages.last().unwrap().turns[0];
        assert_eq!(turn.reply.as_deref(), Some("外部答复"), "{turn:?}");
        assert_eq!(turn.runtime, "fake");
        assert_eq!(turn.model, bot.model);
        assert_eq!(turn.seat_id, opened.seat_ids[0]);
        let contents = std::fs::read_to_string(&turn.session_path).unwrap();
        assert_eq!(
            contents.contains(tiechui_protocol::HANDOFF_KIND),
            bot.name == "交接"
        );
    }
    let log = std::fs::read_to_string(dir.join("runtime.log")).unwrap();
    assert_eq!(log.matches("fork_thread ").count(), 2, "{log}");
    assert!(log.contains("start resume=native-fork-id"), "{log}");
    assert!(
        log.lines().any(|line| line.starts_with("start_turn ")
            && line.contains("外部答复")
            && line.contains("继续核查")),
        "{log}"
    );
    let source = &group.members[1];
    let _: BotRecord = client
        .call_ok(
            "bots/update",
            json!({
                "bot_id":source.seat_id, "runtime":"chui", "model":"fixture/m1"
            }),
        )
        .await;
    let switched: BotGroupOpenSeatResult = client.call_ok("bots/groups/open_seat", json!({
        "group_id":group.id, "kind":"fork", "from_seat_id":source.seat_id, "brief":"核查新配置"
    })).await;
    wait_group_settled(&mut client, &group.id, None).await;
    let read: BotGroupReadResult = client
        .call_ok("bots/groups/read", json!({"group_id":group.id}))
        .await;
    let turn = &read.messages.last().unwrap().turns[0];
    assert_eq!(turn.runtime, "chui");
    assert_eq!(turn.session_id, switched.group.members[2].session_id);
    assert_eq!(turn.reply.as_deref(), Some("核查完毕"));
    let body: Value =
        serde_json::from_slice(&mock.received_requests().await.unwrap()[0].body).unwrap();
    assert!(
        body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["role"] == "assistant"
                && extract_message_content_text(m).contains("外部答复"))
    );
    client.close().await;
}

#[tokio::test]
async fn bot_groups_pasted_text_preview_send_and_reply_handoffs() {
    let Some(home) = isolated_home_child(
        "TC_GROUP_PASTE_HOME",
        "app_server::bot_groups_tests::bot_groups_pasted_text_preview_send_and_reply_handoffs",
    ) else {
        return;
    };
    let envelope = "<pasted-text label=\"日志\">\n@测试\n</pasted-text>";
    let reply = format!("日志摘录：\n{envelope}");
    let (mock, mut client) =
        setup_mock_server_and_client(&home, vec![sse_chat(&reply), sse_chat("NO_REPLY")]).await;
    let (group, dev, qa) = audience_group(&mut client).await;
    let text = format!("{envelope}\n\n看下日志");
    let preview: Value = client
        .call_ok(
            "bots/groups/preview_audience",
            json!({ "group_id": group.id, "text": text }),
        )
        .await;
    assert_eq!(preview["source"], "reply_mode");
    assert_eq!(preview["wake"], json!([dev.id]));
    let sent: BotGroupSendResult = client
        .call_ok(
            "bots/groups/send",
            json!({
                "group_id": group.id, "expected_wake": preview["wake"],
                "content": [{ "kind": "text", "text": text }]
            }),
        )
        .await;
    assert_eq!(sent.message.text, text);
    assert_eq!(sent.message.turns.len(), 1);
    assert_eq!(sent.message.turns[0].seat_id, dev.id);
    assert!(sent.message.mention_spans.is_empty());
    assert_eq!(sent.group.latest.unwrap().text, "看下日志");
    wait_group_settled(&mut client, &group.id, None).await;
    let read: BotGroupReadResult = client
        .call_ok("bots/groups/read", json!({ "group_id": group.id }))
        .await;
    assert_eq!(read.messages.len(), 1);
    let turn = &read.messages[0].turns[0];
    assert_eq!(turn.reply.as_ref(), Some(&reply));
    assert!(turn.handed_off.is_empty());
    assert!(turn.mention_spans.is_empty());
    assert_eq!(mock.received_requests().await.unwrap().len(), 1);

    let invalid = client
        .call(
            "bots/groups/send",
            json!({
                "group_id": group.id,
                "content": [{ "kind": "text", "text": format!("{envelope}\n\n@测式 看下") }]
            }),
        )
        .await
        .unwrap_err();
    assert_eq!(invalid["code"], -32051);
    assert_eq!(invalid["data"]["invalid"][0]["text"], "@测式");
    let sent: BotGroupSendResult = client
        .call_ok(
            "bots/groups/send",
            json!({
                "group_id": group.id,
                "content": [{ "kind": "text", "text": format!("{envelope}\n\n@测试 看下") }]
            }),
        )
        .await;
    assert_eq!(sent.message.turns.len(), 1);
    assert_eq!(sent.message.turns[0].seat_id, qa.id);
    assert_eq!(sent.message.mention_spans.len(), 1);
    wait_group_settled(&mut client, &group.id, None).await;
    client.close().await;
}

#[tokio::test]
async fn bot_groups_pasted_text_latest_and_auto_thread_title() {
    let Some(home) = isolated_home_child(
        "TC_GROUP_PASTE_TITLE_HOME",
        "app_server::bot_groups_tests::bot_groups_pasted_text_latest_and_auto_thread_title",
    ) else {
        return;
    };
    let (_mock, mut client) = setup_mock_server_and_client(&home, vec![]).await;
    let (group, _, _) = audience_group(&mut client).await;
    let _: BotGroupRecord = client
        .call_ok(
            "bots/groups/update",
            json!({ "group_id": group.id, "reply_mode": { "kind": "mentions" } }),
        )
        .await;
    let pasted = concat!(
        "<pasted-text label=\"一\">\n日志\n</pasted-text>\n\n",
        "<pasted-text-2 label=\"二\">\n</pasted-text>\n引用\n</pasted-text-2>",
    );
    for (part, latest, title) in [
        (
            json!({ "kind": "text", "text": format!("{pasted}\n\n 看下日志 \n第二行") }),
            "看下日志",
            Some("看下日志"),
        ),
        (
            json!({ "kind": "text", "text": pasted }),
            "[粘贴文本]",
            Some("[粘贴文本]"),
        ),
        (
            json!({ "kind": "image", "mime_type": "image/png", "data": RED_PNG }),
            "[图片]",
            None,
        ),
    ] {
        let created: BotGroupCreateThreadResult = client
            .call_ok("bots/groups/create_thread", json!({ "group_id": group.id }))
            .await;
        let sent: BotGroupSendResult = client
            .call_ok(
                "bots/groups/send",
                json!({ "group_id": group.id, "thread_id": created.thread.id, "content": [part] }),
            )
            .await;
        let thread = sent
            .group
            .threads
            .iter()
            .find(|t| t.id == created.thread.id)
            .unwrap();
        assert_eq!(sent.group.latest.unwrap().text, latest);
        assert_eq!(thread.latest.as_ref().unwrap().text, latest);
        assert_eq!(thread.title.as_deref(), title);
    }
    client.close().await;
}

#[tokio::test]
async fn bot_groups_root_images_reach_direct_and_relay_members_and_use_model_capabilities() {
    let Some(home) = isolated_home_child(
        "TC_GROUP_IMAGES_HOME",
        "app_server::bot_groups_tests::bot_groups_root_images_reach_direct_and_relay_members_and_use_model_capabilities",
    ) else {
        return;
    };
    let mock = MockServer::start().await;
    for (model, reply) in [
        ("dev", "@测试 请复核"),
        ("qa", "NO_REPLY"),
        ("product", "NO_REPLY"),
    ] {
        Mock::given(body_partial_json(json!({ "model": model })))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(sse_chat(reply)),
            )
            .expect(1)
            .mount(&mock)
            .await;
    }
    std::fs::write(
        home.join("providers.toml"),
        format!(
            r#"[fixture]
wire = "openai-completions"
base_url = "{}"
api_key = "sk-test"
models = [
    {{ id = "dev", context_window = 128000, max_output = 4096, images = true }},
    {{ id = "qa", context_window = 128000, max_output = 4096, images = true }},
    {{ id = "product", context_window = 128000, max_output = 4096, images = false }},
]
"#,
            mock.uri()
        ),
    )
    .unwrap();
    let mut client = TestClient::new(super::Server::new(home));
    let mut ids = Vec::new();
    for (name, model) in [("开发", "dev"), ("测试", "qa"), ("产品", "product")] {
        let bot: BotRecord = client
            .call_ok(
                "bots/create",
                json!({ "name": name, "model": format!("fixture/{model}") }),
            )
            .await;
        ids.push(bot.id);
    }
    let group: BotGroupRecord = client
        .call_ok(
            "bots/groups/create",
            json!({ "name": "评审", "resident_seat_ids": ids }),
        )
        .await;
    let sent: BotGroupSendResult = client
        .call_ok(
            "bots/groups/send",
            json!({
                "group_id": group.id,
                "content": [
                    { "kind": "text", "text": "@开发 @产品 看下这两张图" },
                    { "kind": "image", "mime_type": "image/png", "data": RED_PNG },
                    { "kind": "image", "mime_type": "image/png", "data": BLUE_PNG }
                ]
            }),
        )
        .await;
    wait_group_settled(&mut client, &group.id, None).await;
    let read: BotGroupReadResult = client
        .call_ok("bots/groups/read", json!({ "group_id": group.id }))
        .await;
    assert_eq!(read.messages.len(), 2);
    let root = &read.messages[0];
    let relay = &read.messages[1];
    assert_eq!(root.turns.len(), 2);
    assert_eq!(root.turns[0].seat_name, "开发");
    assert_eq!(root.turns[1].seat_name, "产品");
    assert_eq!(relay.root_message_id.as_ref(), Some(&sent.message.id));
    assert_eq!(relay.turns.len(), 1);
    assert_eq!(relay.turns[0].seat_name, "测试");
    for turn in root.turns.iter().chain(&relay.turns) {
        let items = &turn.frozen_turn.as_ref().unwrap().items;
        let content = items
            .iter()
            .find_map(|item| match item {
                Item::Known(KnownItem::UserMessage { content, .. }) => Some(content),
                _ => None,
            })
            .unwrap();
        assert_eq!(&content[1..], &root.content[1..]);
    }
    let requests = mock.received_requests().await.unwrap();
    assert_eq!(requests.len(), 3);
    for req in requests {
        let payload: Value = serde_json::from_slice(&req.body).unwrap();
        if payload["model"] == "product" {
            assert!(
                last_user_message_text(&req)
                    .contains("(image omitted: model does not support images)")
            );
            let body = payload.to_string();
            assert!(!body.contains("image_url"));
            assert!(!body.contains(RED_PNG) && !body.contains(BLUE_PNG));
        } else {
            let urls: Vec<_> = payload["messages"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|m| m["role"] == "user")
                .filter_map(|m| m["content"].as_array())
                .flatten()
                .filter_map(|part| part["image_url"]["url"].as_str())
                .collect();
            assert_eq!(
                urls,
                [RED_PNG, BLUE_PNG].map(|data| format!("data:image/png;base64,{data}"))
            );
        }
    }
    client.close().await;
}

#[tokio::test]
async fn bot_groups_preview_audience_reads_rooms_and_pauses_while_disabled() {
    let Some(home) = isolated_home_child(
        "TC_GROUP_PREVIEW_HOME",
        "app_server::bot_groups_tests::bot_groups_preview_audience_reads_rooms_and_pauses_while_disabled",
    ) else {
        return;
    };
    let (_mock, mut client) = setup_mock_server_and_client(&home, vec![]).await;
    let (group, dev, qa) = audience_group(&mut client).await;
    let created: BotGroupCreateThreadResult = client
        .call_ok("bots/groups/create_thread", json!({ "group_id": group.id }))
        .await;
    let _: BotRecord = client
        .call_ok("bots/update", json!({ "bot_id": qa.id, "paused": true }))
        .await;
    let _: Value = client
        .call_ok(
            "config/update",
            json!({ "key": "bots.enabled", "value": false }),
        )
        .await;
    let metadata = group.path.join("group.json");
    let before = std::fs::read(&metadata).unwrap();
    let method = "bots/groups/preview_audience";
    let main: Value = client
        .call_ok(method, json!({ "group_id": group.id, "text": "" }))
        .await;
    assert_eq!(
        main,
        json!({
            "status": "ok", "source": "reply_mode", "everyone": false,
            "targets": [dev.id], "wake": [dev.id], "paused": []
        })
    );
    let thread: Value = client
        .call_ok(
            method,
            json!({
                "group_id": group.id, "thread_id": created.thread.id, "text": "@测试，@all 看下"
            }),
        )
        .await;
    assert_eq!(
        thread,
        json!({
            "status": "ok", "source": "mention", "everyone": true,
            "targets": [qa.id, dev.id], "wake": [dev.id], "paused": [qa.id]
        })
    );
    let missing = client
        .call(
            method,
            json!({ "group_id": group.id, "thread_id": "missing", "text": "" }),
        )
        .await
        .unwrap_err();
    assert_eq!(missing["code"], -32602);
    assert_eq!(std::fs::read(metadata).unwrap(), before);
    assert!(
        std::fs::read(group.path.join("messages.jsonl"))
            .unwrap()
            .is_empty()
    );
    assert!(
        !group
            .path
            .join(format!("thread-{}.jsonl", created.thread.id))
            .exists()
    );
    client.close().await;
}

#[tokio::test]
async fn bot_groups_thread_send_rechecks_pauses_before_confirming_an_empty_wake() {
    let Some(home) = isolated_home_child(
        "TC_GROUP_PAUSE_HOME",
        "app_server::bot_groups_tests::bot_groups_thread_send_rechecks_pauses_before_confirming_an_empty_wake",
    ) else {
        return;
    };
    let (_mock, mut client) = setup_mock_server_and_client(&home, vec![]).await;
    let (group, _, qa) = audience_group(&mut client).await;
    let created: BotGroupCreateThreadResult = client
        .call_ok("bots/groups/create_thread", json!({ "group_id": group.id }))
        .await;
    let text = "@测试验证";
    let preview: Value = client
        .call_ok(
            "bots/groups/preview_audience",
            json!({ "group_id": group.id, "thread_id": created.thread.id, "text": text }),
        )
        .await;
    assert_eq!(preview["wake"], json!([qa.id]));
    let _: BotRecord = client
        .call_ok("bots/update", json!({ "bot_id": qa.id, "paused": true }))
        .await;
    let mut params = json!({
        "group_id": group.id, "thread_id": created.thread.id, "message_id": "confirm",
        "expected_wake": preview["wake"], "content": [{ "kind": "text", "text": text }]
    });
    let err = client
        .call("bots/groups/send", params.clone())
        .await
        .unwrap_err();
    assert_eq!(err["code"], -32052);
    assert_eq!(err["data"]["targets"], json!([qa.id]));
    assert_eq!(err["data"]["paused"], json!([qa.id]));
    assert_eq!(err["data"]["wake"], json!([]));
    let log = group
        .path
        .join(format!("thread-{}.jsonl", created.thread.id));
    assert!(!log.exists());
    params["expected_wake"] = err["data"]["wake"].clone();
    let sent: BotGroupSendResult = client.call_ok("bots/groups/send", params).await;
    assert!(sent.message.turns.is_empty());
    assert_eq!(std::fs::read_to_string(log).unwrap().lines().count(), 1);
    client.close().await;
}

#[tokio::test]
async fn bot_groups_send_rejects_invalid_then_changed_audience_without_writes() {
    let Some(home) = isolated_home_child(
        "TC_GROUP_REJECT_HOME",
        "app_server::bot_groups_tests::bot_groups_send_rejects_invalid_then_changed_audience_without_writes",
    ) else {
        return;
    };
    let (mock, mut client) =
        setup_mock_server_and_client(&home, vec![sse_chat("NO_REPLY"); 2]).await;
    let (group, dev, qa) = audience_group(&mut client).await;
    let _: BotGroupRecord = client
        .call_ok(
            "bots/groups/update",
            json!({
                "group_id": group.id, "reply_mode": { "kind": "all" }
            }),
        )
        .await;
    let metadata = group.path.join("group.json");
    let before = std::fs::read(&metadata).unwrap();
    let log = group.path.join("messages.jsonl");
    for (text, code) in [("@测式 验证", -32051), ("帮看下", -32052)] {
        let err = client
            .call(
                "bots/groups/send",
                json!({
                    "group_id": group.id, "expected_wake": [dev.id], "message_id": "retry",
                    "content": [{ "kind": "text", "text": text }]
                }),
            )
            .await
            .unwrap_err();
        assert_eq!(err["code"], code);
        let preview: Value = client
            .call_ok(
                "bots/groups/preview_audience",
                json!({ "group_id": group.id, "text": text }),
            )
            .await;
        assert_eq!(err["data"], preview);
        if code == -32051 {
            assert_eq!(preview["status"], "invalid");
            assert_eq!(
                preview["invalid"],
                json!([{ "start": 0, "end": 3, "text": "@测式", "reason": "unknown" }])
            );
        } else {
            assert_eq!(preview["wake"], json!([dev.id, qa.id]));
        }
        assert!(std::fs::read(&log).unwrap().is_empty());
        assert_eq!(std::fs::read(&metadata).unwrap(), before);
    }
    let sent: BotGroupSendResult = client
        .call_ok("bots/groups/send", json!({
            "group_id": group.id, "message_id": "retry", "expected_wake": [qa.id, dev.id, qa.id],
            "content": [{ "kind": "text", "text": "帮看下" }]
        }))
        .await;
    let woken: Vec<_> = sent
        .message
        .turns
        .iter()
        .map(|turn| &turn.seat_id)
        .collect();
    assert_eq!(woken, [&dev.id, &qa.id]);
    wait_group_settled(&mut client, &group.id, None).await;
    assert_eq!(mock.received_requests().await.unwrap().len(), 2);
    client.close().await;
}

#[tokio::test]
async fn bot_groups_send_replays_before_validation_and_accepts_legacy_senders() {
    let Some(home) = isolated_home_child(
        "TC_GROUP_REPLAY_HOME",
        "app_server::bot_groups_tests::bot_groups_send_replays_before_validation_and_accepts_legacy_senders",
    ) else {
        return;
    };
    let (mock, mut client) = setup_mock_server_and_client(&home, vec![sse_chat("NO_REPLY")]).await;
    let (group, dev, qa) = audience_group(&mut client).await;
    let sent: BotGroupSendResult = client
        .call_ok(
            "bots/groups/send",
            json!({
                "group_id": group.id, "message_id": "once",
                "content": [{ "kind": "text", "text": "@测试，帮看下" }]
            }),
        )
        .await;
    assert_eq!(sent.message.turns.len(), 1);
    assert_eq!(sent.message.turns[0].seat_id, qa.id);
    wait_group_settled(&mut client, &group.id, None).await;
    let original: BotGroupReadResult = client
        .call_ok("bots/groups/read", json!({ "group_id": group.id }))
        .await;
    let log = group.path.join("messages.jsonl");
    let metadata = group.path.join("group.json");
    let before_log = std::fs::read(&log).unwrap();
    let before_group = std::fs::read(&metadata).unwrap();
    for text in ["@测式 验证", "@测试", ""] {
        let replay: BotGroupSendResult = client
            .call_ok(
                "bots/groups/send",
                json!({
                    "group_id": group.id, "message_id": "once", "expected_wake": [dev.id],
                    "content": [{ "kind": "text", "text": text }]
                }),
            )
            .await;
        assert_eq!(replay.message, original.messages[0]);
    }
    let _: Value = client
        .call_ok(
            "config/update",
            json!({ "key": "bots.enabled", "value": false }),
        )
        .await;
    let mut params = json!({
        "group_id": group.id, "message_id": "once", "expected_wake": [dev.id],
        "content": [{ "kind": "text", "text": "@测式 验证" }]
    });
    let replay: BotGroupSendResult = client.call_ok("bots/groups/send", params.clone()).await;
    assert_eq!(replay.message, original.messages[0]);
    params["message_id"] = json!("new");
    let error = client.call("bots/groups/send", params).await.unwrap_err();
    assert_eq!(error["code"], tiechui_protocol::app::BOTS_DISABLED_CODE);
    assert_eq!(std::fs::read(&log).unwrap(), before_log);
    assert_eq!(std::fs::read(&metadata).unwrap(), before_group);
    assert_eq!(mock.received_requests().await.unwrap().len(), 1);
    client.close().await;
}

#[tokio::test]
async fn bot_groups_handoff_chain_silent_history_threads_revocation_and_doctor() {
    let Some(home) = isolated_home_child(
        "TC_BOT_GROUPS_HANDOFF_HOME",
        "app_server::bot_groups_tests::bot_groups_handoff_chain_silent_history_threads_revocation_and_doctor",
    ) else {
        return;
    };
    tiechui_config::private::create_dir_all(&home).unwrap();

    let (mock, mut client) = setup_mock_server_and_client(
        &home,
        vec![
            sse_chat("主理结论：架构可行（忽略 `@观察员` 代码块），请 @安全审计 继续核查风险。"),
            sse_chat(
                "安全核查完成：无高危漏洞，请 @观察员 补充意见，也忽略 @安全审计 自引用与 @all。",
            ),
            sse_chat("NO_REPLY"),
            sse_chat("收到前序全部结论，汇总完毕。"),
            sse_chat("子话题独立讨论回复。"),
            sse_chat("退群冻结后增量游标依然准确。"),
        ],
    )
    .await;

    let bot_arch: BotRecord = client
        .call_ok(
            "bots/create",
            json!({
                "name": "架构师",
                "avatar": "mascot:owl",
                "description": "负责系统架构评审。",
                "permission_mode": "yolo"
            }),
        )
        .await;
    let bot_sec: BotRecord = client
        .call_ok(
            "bots/create",
            json!({
                "name": "安全审计",
                "avatar": "mascot:fox",
                "description": "负责安全边界审计。",
                "permission_mode": "yolo"
            }),
        )
        .await;
    let bot_obs: BotRecord = client
        .call_ok(
            "bots/create",
            json!({
                "name": "观察员",
                "avatar": "mascot:cat",
                "description": "按需补充，无需发言时静默。",
                "permission_mode": "yolo"
            }),
        )
        .await;

    let group: BotGroupRecord = client
        .call_ok(
            "bots/groups/create",
            json!({
                "name": "核心架构群",
                "resident_seat_ids": [bot_arch.id, bot_sec.id, bot_obs.id]
            }),
        )
        .await;
    assert_eq!(
        group.reply_mode,
        BotGroupReplyMode::Seat {
            seat_id: bot_arch.id.clone()
        }
    );

    #[cfg(unix)]
    {
        assert_mode(&home.join("bot-groups"), 0o700);
        assert_mode(&home.join("bot-groups/.lock"), 0o600);
        assert_mode(&group.path, 0o700);
        assert_mode(&group.path.join("group.json"), 0o600);
        assert_mode(&group.path.join("messages.jsonl"), 0o600);
    }

    let sent1: BotGroupSendResult = client
        .call_ok(
            "bots/groups/send",
            json!({
                "group_id": group.id,
                "content": [{
                    "kind": "text",
                    "text": "请评审网关重构方案，示例代码 `@安全审计` 不触发点名"
                }]
            }),
        )
        .await;
    assert_eq!(sent1.message.turns.len(), 1);
    assert_eq!(sent1.message.turns[0].seat_id, bot_arch.id);

    wait_group_settled(&mut client, &group.id, None).await;

    let read1: BotGroupReadResult = client
        .call_ok("bots/groups/read", json!({ "group_id": group.id }))
        .await;
    assert_eq!(read1.messages.len(), 3);
    assert_eq!(
        read1.messages[0].turns[0].status,
        BotGroupTurnStatus::Completed
    );
    assert_eq!(
        read1.messages[0].turns[0].handed_off,
        vec![bot_sec.id.clone()]
    );
    assert_eq!(read1.messages[1].text, "架构师 点名 安全审计");
    assert_eq!(
        read1.messages[1].refs,
        [read1.messages[0].turns[0].seq.unwrap()]
    );
    assert_eq!(
        read1.messages[1].turns[0].status,
        BotGroupTurnStatus::Completed
    );
    assert_eq!(
        read1.messages[1].turns[0].handed_off,
        vec![bot_obs.id.clone()]
    );
    assert_eq!(read1.messages[2].text, "安全审计 点名 观察员");
    assert_eq!(
        read1.messages[2].refs,
        [read1.messages[1].turns[0].seq.unwrap()]
    );
    assert!(read1.messages[2].turns[0].seq.is_none());
    assert_eq!(
        read1.messages[2].turns[0].status,
        BotGroupTurnStatus::Silent
    );
    assert_eq!(
        read1.group.latest.as_ref().unwrap().author_name.as_deref(),
        Some("安全审计")
    );

    let _: BotGroupSendResult = client
        .call_ok(
            "bots/groups/send",
            json!({
                "group_id": group.id,
                "content": [{ "kind": "text", "text": "@架构师 请结合安全意见汇总" }]
            }),
        )
        .await;
    wait_group_settled(&mut client, &group.id, None).await;

    let requests = mock.received_requests().await.unwrap();
    let m2_req_text = request_messages_text(&requests[3]);
    let m2_last_user = last_user_message_text(&requests[3]);
    let m2_history = extract_quoted_history_block(&m2_last_user);
    assert!(m2_req_text.contains("负责系统架构评审。"), "{m2_req_text}");
    assert!(
        m2_last_user.contains("<quoted_room_history>"),
        "{m2_last_user}"
    );
    assert!(
        m2_history.contains("安全核查完成：无高危漏洞"),
        "{m2_history}"
    );
    assert!(
        !m2_history.contains("请评审网关重构方案"),
        "prior answered user prompt must not be re-injected: {m2_history}"
    );
    assert!(m2_history.contains("@架构师 请结合安全意见汇总"));
    assert_eq!(
        m2_last_user.matches("@架构师 请结合安全意见汇总").count(),
        1
    );

    let sub: BotGroupCreateThreadResult = client
        .call_ok("bots/groups/create_thread", json!({ "group_id": group.id }))
        .await;
    let _: BotGroupSendResult = client
        .call_ok(
            "bots/groups/send",
            json!({
                "group_id": group.id,
                "thread_id": sub.thread.id,
                "content": [{ "kind": "text", "text": "子话题专项排查连接池" }]
            }),
        )
        .await;
    wait_group_settled(&mut client, &group.id, Some(&sub.thread.id)).await;
    let sub_read: BotGroupReadResult = client
        .call_ok(
            "bots/groups/read",
            json!({ "group_id": group.id, "thread_id": sub.thread.id }),
        )
        .await;
    assert_eq!(sub_read.messages.len(), 1);
    let sub_meta = sub_read
        .group
        .threads
        .iter()
        .find(|t| t.id == sub.thread.id)
        .unwrap();
    assert_eq!(sub_meta.title.as_deref(), Some("子话题专项排查连接池"));

    let arch_sessions: Vec<SessionSummary> = client
        .call_ok("session/list", json!({ "cwd": bot_arch.path }))
        .await;
    assert!(arch_sessions.is_empty(), "{arch_sessions:?}");

    let updated_group: BotGroupRecord = client
        .call_ok(
            "bots/groups/update",
            json!({
                "group_id": group.id,
                "resident_seat_ids": [bot_sec.id, bot_obs.id]
            }),
        )
        .await;
    assert_eq!(updated_group.reply_mode, BotGroupReplyMode::Mentions);
    let after_revoke: BotGroupReadResult = client
        .call_ok("bots/groups/read", json!({ "group_id": group.id }))
        .await;
    assert!(after_revoke.messages[0].turns[0].revoked);
    assert!(after_revoke.messages[0].turns[0].frozen_turn.is_some());
    let bots_still: Vec<BotRecord> = client.call_ok("bots/list", json!({})).await;
    assert_eq!(bots_still.len(), 3);

    let unaddressed: BotGroupSendResult = client
        .call_ok(
            "bots/groups/send",
            json!({
                "group_id": group.id,
                "content": [{ "kind": "text", "text": "仅备忘一条记录，不点名任何人" }]
            }),
        )
        .await;
    assert!(unaddressed.message.turns.is_empty());

    let _: BotGroupSendResult = client
        .call_ok(
            "bots/groups/send",
            json!({
                "group_id": group.id,
                "content": [{ "kind": "text", "text": "请@安全审计 复核备忘记录" }]
            }),
        )
        .await;
    wait_group_settled(&mut client, &group.id, None).await;
    let post_revoke_reqs = mock.received_requests().await.unwrap();
    let sec_last_user = last_user_message_text(&post_revoke_reqs[5]);
    let sec_history = extract_quoted_history_block(&sec_last_user);
    assert!(
        sec_history.contains("仅备忘一条记录，不点名任何人"),
        "{sec_history}"
    );
    assert!(
        !sec_history.contains("请评审网关重构方案"),
        "frozen turn bump on m1 must not leak m1 back into the unread index: {sec_history}"
    );

    set_mode_0600(&home.join("providers.toml"));
    assert_doctor_ok(&home).await;

    let deleted: BotGroupDeleteResult = client
        .call_ok("bots/groups/delete", json!({ "group_id": group.id }))
        .await;
    assert!(!deleted.path.exists());
    client.close().await;
}

async fn set_group_model(
    client: &mut TestClient,
    group: &BotGroupRecord,
    seat_id: &str,
    runtime: &str,
    model: &str,
) -> BotGroupRecord {
    client
        .call_ok(
            "bots/groups/set_model",
            json!({ "group_id": group.id, "seat_id": seat_id, "runtime": runtime, "model": model }),
        )
        .await
}

async fn requested_models(mock: &MockServer) -> Vec<String> {
    mock.received_requests()
        .await
        .unwrap()
        .iter()
        .map(|r| {
            serde_json::from_slice::<Value>(&r.body).unwrap()["model"]
                .as_str()
                .unwrap()
                .to_owned()
        })
        .collect()
}

async fn send_group_turn(
    client: &mut TestClient,
    group_id: &str,
    thread_id: Option<&str>,
    text: &str,
) -> BotGroupReadResult {
    let _: BotGroupSendResult = client
        .call_ok(
            "bots/groups/send",
            json!({
                "group_id": group_id, "thread_id": thread_id,
                "content": [{ "kind": "text", "text": text }]
            }),
        )
        .await;
    wait_group_settled(client, group_id, thread_id).await;
    client
        .call_ok(
            "bots/groups/read",
            json!({ "group_id": group_id, "thread_id": thread_id }),
        )
        .await
}

#[tokio::test]
async fn seat_model() {
    let Some(home) = isolated_home_child(
        "TC_GROUP_MODEL_HOME",
        "app_server::bot_groups_tests::seat_model",
    ) else {
        return;
    };
    let (mock, mut client) = setup_retry_mock_client(
        &home,
        ModelAndBotResponder::new(vec![
            ("测试", vec![sse_chat("测试完成"); 6]),
            ("开发", vec![sse_chat("开发完成")]),
        ]),
    )
    .await;
    let (bot, group) = task_group(&mut client).await;
    let _: BotRecord = client
        .call_ok(
            "bots/update",
            json!({ "bot_id": bot.id, "model": "fixture/m1" }),
        )
        .await;
    let bot_json = bot.path.join("bot.json");
    let before = std::fs::read(&bot_json).unwrap();
    let existing = Some(group.threads[0].id.as_str());
    for thread in [None, existing] {
        send_group_turn(&mut client, &group.id, thread, "@测试 先检查").await;
    }
    let selected = set_group_model(&mut client, &group, &bot.id, "chui", "fixture/m2").await;
    assert_eq!(selected.model_overrides.len(), 1);
    let new: BotGroupCreateThreadResult = client
        .call_ok("bots/groups/create_thread", json!({ "group_id": group.id }))
        .await;
    for thread in [None, existing, Some(new.thread.id.as_str())] {
        let read = send_group_turn(&mut client, &group.id, thread, "@测试 再检查").await;
        let turn = &read.messages.last().unwrap().turns[0];
        assert_eq!(
            turn.status,
            BotGroupTurnStatus::Completed,
            "{:?}",
            turn.error
        );
        assert_eq!(turn.model.as_deref(), Some("fixture/m2"));
    }
    send_group_turn(&mut client, &group.id, None, "@开发 独立检查").await;
    let cleared: BotGroupRecord = client
        .call_ok(
            "bots/groups/set_model",
            json!({ "group_id": group.id, "seat_id": bot.id }),
        )
        .await;
    assert!(cleared.model_overrides.is_empty());
    let read = send_group_turn(&mut client, &group.id, None, "@测试 最后检查").await;
    assert_eq!(
        read.messages.last().unwrap().turns[0].model.as_deref(),
        Some("fixture/m1")
    );
    assert_eq!(
        requested_models(&mock).await,
        ["m1", "m1", "m2", "m2", "m2", "m1", "m1"]
    );
    assert_eq!(std::fs::read(bot_json).unwrap(), before);
    client.close().await;
}

#[tokio::test]
async fn seat_model_derived() {
    let Some(home) = isolated_home_child(
        "TC_GROUP_MODEL_DERIVED_HOME",
        "app_server::bot_groups_tests::seat_model_derived",
    ) else {
        return;
    };
    let (mock, mut client) = setup_retry_mock_client(
        &home,
        ModelAndBotResponder::new(vec![
            ("开发", vec![sse_chat("源席确认")]),
            (
                "开发-1",
                vec![
                    hold_for_review("keep"),
                    sse_chat("已检查"),
                    sse_chat("复核完成"),
                ],
            ),
            ("开发-2", vec![sse_chat("独立检查完成")]),
        ]),
    )
    .await;
    let (group, dev, _) = audience_group(&mut client).await;
    let _: BotRecord = client
        .call_ok(
            "bots/update",
            json!({"bot_id":dev.id, "model":"fixture/m2"}),
        )
        .await;
    let initial = set_group_model(&mut client, &group, &dev.id, "chui", "fixture/m1").await;
    let _: Value = client
        .call_ok("trust", json!({"cwd":dev.path,"allow":true}))
        .await;
    let fork = json!({
        "group_id": group.id, "kind": "fork", "from_seat_id": dev.id, "brief": "检查"
    });
    let first: BotGroupOpenSeatResult = client.call_ok("bots/groups/open_seat", fork.clone()).await;
    let id = &first.seat_ids[0];
    let waiting = wait_waiting_member(&mut client, &group.id, id).await;
    let params = json!({"group_id":group.id, "seat_id":id});
    let _: BotGroupRecord = client
        .call_ok("bots/groups/keep_seat", params.clone())
        .await;
    decline_review(&mut client, &waiting.session_path).await;
    wait_group_settled(&mut client, &group.id, None).await;
    let handoff_models = requested_models(&mock).await;
    assert_eq!(handoff_models, ["m1", "m1"]);

    let selected = set_group_model(&mut client, &group, id, "chui", "fixture/m2").await;
    assert_eq!(
        selected.model_overrides[id].model.as_deref(),
        Some("fixture/m2")
    );
    let _: BotGroupOpenSeatResult = client.call_ok("bots/groups/open_seat", fork).await;
    wait_group_settled(&mut client, &group.id, None).await;
    let read = send_group_turn(&mut client, &group.id, None, "@开发-1 @开发 分别确认").await;
    assert_eq!(read.group.model_overrides, selected.model_overrides);
    let requests = mock.received_requests().await.unwrap();
    let requests = &requests[handoff_models.len()..];
    assert_eq!(requests.len(), 3);
    for (name, model) in [("开发-1", "m2"), ("开发", "m1"), ("开发-2", "m1")] {
        assert!(
            requests.iter().any(|request| {
                let body: Value = serde_json::from_slice(&request.body).unwrap();
                body["model"] == model
                    && request_messages_text(request).contains(&format!("以成员「{name}」的身份"))
            }),
            "expected {name} to use {model}"
        );
    }
    let released: BotGroupRecord = client.call_ok("bots/groups/release_seat", params).await;
    assert_eq!(released.model_overrides, initial.model_overrides);
    let disk: Value =
        serde_json::from_slice(&std::fs::read(group.path.join("group.json")).unwrap()).unwrap();
    assert!(disk["model_overrides"].get(id).is_none());
    client.close().await;
}

#[tokio::test]
async fn seat_model_derived_retry_in_thread() {
    let Some(home) = isolated_home_child(
        "TC_GROUP_MODEL_DERIVED_RETRY_HOME",
        "app_server::bot_groups_tests::seat_model_derived_retry_in_thread",
    ) else {
        return;
    };
    let (mock, mut client) = setup_retry_mock_client(
        &home,
        ModelAndBotResponder::new(vec![("校对", vec![sse_chat("重试完成")])]),
    )
    .await;
    let (_, group) = task_group(&mut client).await;
    let thread = &group.threads[0].id;
    let params = json!({"group_id":group.id, "thread_id":thread});
    let opened: BotGroupOpenSeatResult = client
        .call_ok(
            "bots/groups/open_seat",
            json!({
                "group_id":group.id, "thread_id":thread, "kind":"cold",
                "name":"校对", "model":"fixture/bad", "brief":"核查清单"
            }),
        )
        .await;
    let id = &opened.seat_ids[0];
    wait_group_settled(&mut client, &group.id, Some(thread)).await;
    let read: BotGroupReadResult = client.call_ok("bots/groups/read", params.clone()).await;
    let failed = &read.messages[0].turns[0];
    assert_eq!(failed.status, BotGroupTurnStatus::Failed);
    let selected = set_group_model(&mut client, &group, id, "chui", "fixture/m1").await;
    assert_eq!(
        selected.model_overrides[id].model.as_deref(),
        Some("fixture/m1")
    );
    let retry: BotGroupRetryTurnResult = client
        .call_ok(
            "bots/groups/retry_turn",
            json!({
                "group_id":group.id, "thread_id":thread, "operation_id":failed.operation_id,
                "runtime":"chui", "model":"fixture/m2"
            }),
        )
        .await;
    assert_eq!(
        retry.group.model_overrides[id].model.as_deref(),
        Some("fixture/m2")
    );
    assert_eq!(retry.turn.model.as_deref(), Some("fixture/m2"));
    wait_group_settled(&mut client, &group.id, Some(thread)).await;
    let done: BotGroupReadResult = client.call_ok("bots/groups/read", params).await;
    assert_eq!(requested_models(&mock).await, ["bad", "m2"]);
    assert_eq!(done.messages[0].turns[0].reply.as_deref(), Some("重试完成"));
    assert_eq!(&done.group.threads[0].released_seats[0].seat_id, id);
    assert!(!done.group.model_overrides.contains_key(id));
    client.close().await;
}

#[tokio::test]
async fn seat_model_concurrent_open() {
    let Some(home) = isolated_home_child(
        "TC_GROUP_MODEL_CONCURRENT_HOME",
        "app_server::bot_groups_tests::seat_model_concurrent_open",
    ) else {
        return;
    };
    let (mock, mut client) = setup_retry_mock_client(
        &home,
        ModelAndBotResponder::new(vec![("开发", vec![sse_chat("检查完成")])]),
    )
    .await;
    let (group, bot, _) = audience_group(&mut client).await;
    set_group_model(&mut client, &group, &bot.id, "chui", "fixture/m2").await;
    let member = &group.members[0];
    let mut viewer = TestClient::new(client.server_clone());
    let (snapshot, read) = tokio::join!(
        biased;
        viewer.call_ok::<Snapshot>("session/open", json!({ "path": member.session_path })),
        send_group_turn(&mut client, &group.id, None, "@开发 检查"),
    );
    let turn = &read.messages[0].turns[0];
    assert_eq!(snapshot.thread_id, member.session_id);
    assert_eq!(turn.session_id, snapshot.thread_id);
    assert_eq!(
        turn.status,
        BotGroupTurnStatus::Completed,
        "{:?}",
        turn.error
    );
    assert_eq!(requested_models(&mock).await, ["m2"]);
    viewer.disconnect();
    client.close().await;
}

#[cfg(feature = "fake-runtime")]
async fn assert_followup_without_handoff(client: &mut TestClient, group: &BotGroupRecord) {
    let read = send_group_turn(client, &group.id, None, "@开发 @测试 各自确认").await;
    let turns = &read.messages.last().unwrap().turns;
    assert_eq!(turns.len(), group.members.len());
    for member in &group.members {
        let turn = turns.iter().find(|t| t.seat_id == member.seat_id).unwrap();
        assert_eq!(
            turn.status,
            BotGroupTurnStatus::Completed,
            "{:?}",
            turn.error
        );
        assert!(turn.handoff.is_none(), "{}", turn.seat_name);
    }
}

#[cfg(feature = "fake-runtime")]
#[tokio::test]
async fn seat_model_switch_runtime() {
    let Some(home) = fake_group_home(
        "app_server::bot_groups_tests::seat_model_switch_runtime",
        Some(json!({"turns": [
            {"steps": [{"op": "text", "text": "接手完成"}]},
            {"steps": [{"op": "text", "text": "开发确认"}]}
        ]})),
    ) else {
        return;
    };
    let (mock, mut client) = setup_mock_server_and_client(
        &home,
        vec![
            sse_chat("原生回复标记"),
            sse_chat("测试确认"),
            sse_chat("原生已恢复"),
        ],
    )
    .await;
    let (group, bot, _) = audience_group(&mut client).await;
    let first = send_group_turn(&mut client, &group.id, None, "原生问题标记").await;
    assert_eq!(
        first.messages[0].turns[0].status,
        BotGroupTurnStatus::Completed
    );
    set_group_model(&mut client, &group, &bot.id, "fake", "fake-small").await;
    let read = send_group_turn(&mut client, &group.id, None, "切换后请接手").await;
    let sid = &group.members[0].session_id;
    assert_eq!(&read.group.members[0].session_id, sid);
    assert_eq!(read.group.former_session_ids, group.former_session_ids);
    assert!(read.messages[0].turns[0].handoff.is_none());
    let turn = &read.messages[1].turns[0];
    assert_eq!(&turn.session_id, sid);
    assert_eq!(
        turn.status,
        BotGroupTurnStatus::Completed,
        "{:?}",
        turn.error
    );
    assert_eq!(turn.runtime, "fake");
    assert_eq!(turn.model.as_deref(), Some("fake-small"));
    assert_eq!(turn.reply.as_deref(), Some("接手完成"));
    let snapshot: Snapshot = client
        .call_ok("session/snapshot", json!({ "thread_id": sid }))
        .await;
    let handoff = super::bot_sessions::fold_snapshot_turns(&snapshot.events)
        .iter()
        .flat_map(|t| &t.items)
        .find_map(tiechui_protocol::RuntimeHandoff::from_item)
        .expect("handoff divider in session history");
    assert_eq!(handoff.from_runtime, "chui");
    assert_eq!(handoff.to_runtime, "fake");
    assert!(handoff.text.contains("原生问题标记"));
    assert!(handoff.text.contains("原生回复标记"));
    assert_eq!(turn.handoff.as_ref(), Some(&handoff));
    let log = std::fs::read_to_string(home.join("fake.log")).unwrap();
    assert!(
        log.lines()
            .any(|line| line.starts_with("start ") && line.contains("model=fake-small ")),
        "{log}"
    );
    let input = log
        .lines()
        .find_map(|line| line.strip_prefix("start_turn "))
        .unwrap();
    let text: String = serde_json::from_str(input).unwrap();
    assert!(text.contains(&handoff.text), "{text}");
    assert!(text.contains("切换后请接手"));
    assert_followup_without_handoff(&mut client, &group).await;
    let _: BotGroupRecord = client
        .call_ok(
            "bots/groups/set_model",
            json!({ "group_id": group.id, "seat_id": bot.id }),
        )
        .await;
    let restored = send_group_turn(&mut client, &group.id, None, "回到默认模型").await;
    let turn = &restored.messages[3].turns[0];
    assert_eq!(&turn.session_id, sid);
    assert_eq!(turn.runtime, "chui");
    let handoff = turn.handoff.as_ref().expect("handoff back to chui");
    assert_eq!(handoff.from_runtime, "fake");
    assert_eq!(handoff.to_runtime, "chui");
    assert!(handoff.text.contains("接手完成"));
    assert_eq!(
        turn.reply.as_deref(),
        Some("原生已恢复"),
        "{:?}",
        turn.error
    );
    assert!(
        request_messages_text(&mock.received_requests().await.unwrap()[2]).contains("接手完成")
    );
    client.close().await;
}

#[cfg(feature = "fake-runtime")]
#[tokio::test]
async fn seat_model_bot_default_runtime() {
    let Some(home) = fake_group_home(
        "app_server::bot_groups_tests::seat_model_bot_default_runtime",
        Some(json!({"turns": [
            {"steps": [{"op": "text", "text": "已接手"}]},
            {"steps": [{"op": "text", "text": "开发确认"}]}
        ]})),
    ) else {
        return;
    };
    let (_mock, mut client) =
        setup_mock_server_and_client(&home, vec![sse_chat("保留原生回复"), sse_chat("测试确认")])
            .await;
    let (group, bot, _) = audience_group(&mut client).await;
    send_group_turn(&mut client, &group.id, None, "原生提问").await;
    let updated: BotRecord = client
        .call_ok(
            "bots/update",
            json!({ "bot_id": bot.id, "runtime": "fake", "model": "fake-model" }),
        )
        .await;
    assert_eq!(updated.runtime, "fake");
    client.close().await;
    let mut client = TestClient::new(super::Server::new(home.clone()));
    let read = send_group_turn(&mut client, &group.id, None, "继续").await;
    assert!(read.group.model_overrides.is_empty());
    assert_eq!(
        read.group.members[0].session_id,
        group.members[0].session_id
    );
    assert_eq!(read.group.former_session_ids, group.former_session_ids);
    assert!(read.messages[0].turns[0].handoff.is_none());
    let turn = &read.messages[1].turns[0];
    assert_eq!(turn.runtime, "fake");
    assert_eq!(turn.reply.as_deref(), Some("已接手"));
    let handoff = turn
        .handoff
        .as_ref()
        .expect("handoff after default runtime change");
    assert_eq!(handoff.from_runtime, "chui");
    assert_eq!(handoff.to_runtime, "fake");
    assert!(handoff.text.contains("原生提问"));
    assert!(handoff.text.contains("保留原生回复"));
    let log = std::fs::read_to_string(home.join("fake.log")).unwrap();
    assert!(
        log.lines()
            .any(|line| line.starts_with("start_turn ") && line.contains("保留原生回复")),
        "{log}"
    );
    assert_followup_without_handoff(&mut client, &group).await;
    client.close().await;
}

#[tokio::test]
async fn seat_model_running_member_switches_only_at_next_preflight() {
    let Some(home) = isolated_home_child(
        "TC_GROUP_MODEL_RUNNING_HOME",
        "app_server::bot_groups_tests::seat_model_running_member_switches_only_at_next_preflight",
    ) else {
        return;
    };
    let (read, models) = change_model_while_waiting(&home, "chui", "fixture/m2").await;
    let running = &read.messages[0].turns[0];
    assert_eq!(running.reply.as_deref(), Some("原回合完成"));
    assert_eq!(running.model.as_deref(), Some("fixture/m1"));
    let next = &read.messages[1].turns[0];
    assert_eq!(next.reply.as_deref(), Some("下一回合完成"));
    assert_eq!(next.model.as_deref(), Some("fixture/m2"));
    assert_eq!(models, ["m1", "m1", "m2"]);
}

#[cfg(feature = "fake-runtime")]
#[tokio::test]
async fn seat_model_unavailable_runtime_keeps_override_and_fails_queued_turn() {
    let Some(home) = fake_group_home(
        "app_server::bot_groups_tests::seat_model_unavailable_runtime_keeps_override_and_fails_queued_turn",
        None,
    ) else {
        return;
    };
    let (read, models) = change_model_while_waiting(&home, "fake", "fake-small").await;
    let failed = &read.messages[1].turns[0];
    assert_eq!(failed.status, BotGroupTurnStatus::Failed);
    assert!(
        failed
            .error
            .as_deref()
            .unwrap()
            .contains("CHUI_FAKE_RUNTIME_SCRIPT is not set")
    );
    assert_eq!(failed.runtime, "fake");
    assert_eq!(failed.model.as_deref(), Some("fake-small"));
    let selection = &read.group.model_overrides[&failed.seat_id];
    assert_eq!(selection.runtime, "fake");
    assert_eq!(selection.model.as_deref(), Some("fake-small"));
    assert_eq!(models, ["m1", "m1"]);
}

async fn change_model_while_waiting(
    home: &Path,
    runtime: &str,
    model: &str,
) -> (BotGroupReadResult, Vec<String>) {
    let (mock, mut client) = setup_retry_mock_client(
        home,
        ModelAndBotResponder::new(vec![(
            "测试",
            vec![
                sse_tool_calls(&[(
                    "check",
                    "bash",
                    json!({ "command": "echo approved > check.txt" }),
                )]),
                sse_chat("原回合完成"),
                sse_chat("下一回合完成"),
            ],
        )]),
    )
    .await;
    let (bot, group) = task_group(&mut client).await;
    let _: BotRecord = client
        .call_ok(
            "bots/update",
            json!({ "bot_id": bot.id, "model": "fixture/m1" }),
        )
        .await;
    let send =
        |text: &str| json!({ "group_id": group.id, "content": [{"kind": "text", "text": text}] });
    let _: BotGroupSendResult = client
        .call_ok("bots/groups/send", send("@测试 先检查"))
        .await;
    let waiting = wait_waiting_member(&mut client, &group.id, &bot.id).await;
    let queued: BotGroupSendResult = client
        .call_ok("bots/groups/send", send("@测试 再检查"))
        .await;
    assert_eq!(queued.message.turns[0].status, BotGroupTurnStatus::Queued);
    set_group_model(&mut client, &group, &bot.id, runtime, model).await;
    let snap: Snapshot = client
        .call_ok("session/open", json!({ "path": waiting.session_path }))
        .await;
    let (approval_id, _) = super::bot_sessions::fold_snapshot_events(&snap.events)
        .pending_approvals
        .pop()
        .expect("the running turn still awaits approval");
    let op = Op::ApprovalResponse {
        approval_id,
        turn_id: None,
        decision: ApprovalDecision::AllowOnce,
    };
    let _: Value = client
        .call_ok(
            "session/submit",
            json!({ "thread_id": snap.thread_id, "op": op }),
        )
        .await;
    wait_group_settled(&mut client, &group.id, None).await;
    let read = client
        .call_ok("bots/groups/read", json!({ "group_id": group.id }))
        .await;
    let models = requested_models(&mock).await;
    client.close().await;
    (read, models)
}

#[cfg(feature = "fake-runtime")]
#[tokio::test]
async fn retry_turn_with_model_reuses_operation_and_keeps_selection() {
    let Some(home) = fake_group_home(
        "app_server::bot_groups_tests::retry_turn_with_model_reuses_operation_and_keeps_selection",
        Some(json!({"turns": [
            {"steps": [{"op": "turn_end", "status": "failed"}]},
            {"steps": [{"op": "text", "text": "重试完成"}]},
            {"steps": [{"op": "text", "text": "继续完成"}]}
        ]})),
    ) else {
        return;
    };
    let (_mock, mut client) =
        setup_retry_mock_client(&home, ModelAndBotResponder::new(vec![])).await;
    let (group, bot, _) = audience_group(&mut client).await;
    set_group_model(&mut client, &group, &bot.id, "chui", "fixture/bad").await;
    let read = send_group_turn(&mut client, &group.id, None, "检查清单").await;
    let original = &read.messages[0].turns[0];
    assert_eq!(original.status, BotGroupTurnStatus::Failed);
    let _: BotGroupRetryTurnResult = client
        .call_ok(
            "bots/groups/retry_turn",
            json!({
                "group_id": group.id, "operation_id": original.operation_id,
                "runtime": "fake", "model": "fake-model"
            }),
        )
        .await;
    wait_group_settled(&mut client, &group.id, None).await;
    let read: BotGroupReadResult = client
        .call_ok("bots/groups/read", json!({ "group_id": group.id }))
        .await;
    let failed = &read.messages[0].turns[0];
    assert_eq!(failed.operation_id, original.operation_id);
    assert_eq!(failed.status, BotGroupTurnStatus::Failed);
    assert_eq!(failed.model.as_deref(), Some("fake-model"));
    let handoff = failed
        .handoff
        .as_ref()
        .expect("handoff on cross-runtime retry");
    assert_eq!(handoff.from_runtime, "chui");
    assert_eq!(handoff.to_runtime, "fake");
    assert!(handoff.text.contains("检查清单"));
    let retry: BotGroupRetryTurnResult = client
        .call_ok(
            "bots/groups/retry_turn",
            json!({
                "group_id": group.id, "operation_id": failed.operation_id,
                "runtime": "fake", "model": "fake-small"
            }),
        )
        .await;
    assert_eq!(retry.turn.operation_id, failed.operation_id);
    assert_eq!(retry.turn.status, BotGroupTurnStatus::Queued);
    assert!(retry.turn.handoff.is_none());
    assert_eq!(retry.turn.runtime, "fake");
    assert_eq!(retry.turn.model.as_deref(), Some("fake-small"));
    assert_eq!(
        retry.group.model_overrides[&bot.id].model.as_deref(),
        Some("fake-small")
    );
    wait_group_settled(&mut client, &group.id, None).await;
    let read = send_group_turn(&mut client, &group.id, None, "继续检查").await;
    assert_eq!(read.messages.len(), 2);
    let completed = &read.messages[0].turns[0];
    assert_eq!(completed.operation_id, failed.operation_id);
    assert_eq!(completed.status, BotGroupTurnStatus::Completed);
    assert!(completed.handoff.is_none());
    assert_eq!(completed.reply.as_deref(), Some("重试完成"));
    let next = &read.messages[1].turns[0];
    assert_eq!(next.model.as_deref(), Some("fake-small"));
    assert_eq!(next.reply.as_deref(), Some("继续完成"));
    let log = std::fs::read_to_string(home.join("fake.log")).unwrap();
    assert!(
        log.lines().any(|line| line == "set_model fake-small"),
        "{log}"
    );
    client.close().await;
}

#[cfg(feature = "fake-runtime")]
#[tokio::test]
async fn retry_turn_switches_away_from_unavailable_runtime() {
    let Some(home) = fake_group_home(
        "app_server::bot_groups_tests::retry_turn_switches_away_from_unavailable_runtime",
        None,
    ) else {
        return;
    };
    let (_mock, mut client) =
        setup_mock_server_and_client(&home, vec![sse_chat("已恢复"), sse_chat("新话题正常")]).await;
    let bot: BotRecord = client
        .call_ok("bots/create", json!({"name": "开发", "runtime": "fake"}))
        .await;
    let peer: BotRecord = client.call_ok("bots/create", json!({"name": "测试"})).await;
    let group: BotGroupRecord = client
        .call_ok(
            "bots/groups/create",
            json!({ "name": "评审", "resident_seat_ids": [bot.id, peer.id] }),
        )
        .await;
    let read = send_group_turn(&mut client, &group.id, None, "检查").await;
    let failed = &read.messages[0].turns[0];
    assert_eq!(failed.status, BotGroupTurnStatus::Failed);
    assert!(
        failed
            .error
            .as_deref()
            .unwrap()
            .contains("CHUI_FAKE_RUNTIME_SCRIPT")
    );
    let _: BotGroupRetryTurnResult = client
        .call_ok(
            "bots/groups/retry_turn",
            json!({
                "group_id": group.id, "operation_id": failed.operation_id,
                "runtime": "chui", "model": "fixture/m1"
            }),
        )
        .await;
    wait_group_settled(&mut client, &group.id, None).await;
    let read: BotGroupReadResult = client
        .call_ok("bots/groups/read", json!({ "group_id": group.id }))
        .await;
    let retried = &read.messages[0].turns[0];
    assert_eq!(retried.operation_id, failed.operation_id);
    assert_eq!(retried.session_id, failed.session_id);
    assert_eq!(
        retried.reply.as_deref(),
        Some("已恢复"),
        "{:?}",
        retried.error
    );
    let thread: BotGroupCreateThreadResult = client
        .call_ok("bots/groups/create_thread", json!({ "group_id": group.id }))
        .await;
    let read = send_group_turn(&mut client, &group.id, Some(&thread.thread.id), "再检查").await;
    assert_eq!(
        read.messages[0].turns[0].reply.as_deref(),
        Some("新话题正常")
    );
    client.close().await;
}

#[cfg(feature = "fake-runtime")]
fn fake_group_home(test: &str, script: Option<Value>) -> Option<std::path::PathBuf> {
    use tiechui_runtime::fake::{LOG_ENV, SCRIPT_ENV};
    super::tests::isolated_home_child_with("TC_GROUP_FAKE_HOME", test, |cmd, home| {
        cmd.env(LOG_ENV, home.join("fake.log"));
        if let Some(script) = script {
            let path = home.join("fake.json");
            std::fs::write(&path, script.to_string()).unwrap();
            cmd.env(SCRIPT_ENV, path);
        } else {
            cmd.env_remove(SCRIPT_ENV);
        }
    })
}

#[tokio::test]
async fn seat_model_removed_member_loses_override() {
    let Some(home) = isolated_home_child(
        "TC_GROUP_MODEL_MEMBER_HOME",
        "app_server::bot_groups_tests::seat_model_removed_member_loses_override",
    ) else {
        return;
    };
    let (_mock, mut client) = setup_mock_server_and_client(&home, vec![]).await;
    let (bot, group) = task_group(&mut client).await;
    let method = "bots/groups/set_model";
    let metadata = group.path.join("group.json");
    let before = std::fs::read(&metadata).unwrap();
    for invalid in [
        json!({ "group_id": group.id, "seat_id": bot.id, "runtime": "unknown" }),
        json!({ "group_id": group.id, "seat_id": bot.id, "model": "fixture/m1" }),
    ] {
        assert_eq!(
            client.call(method, invalid).await.unwrap_err()["code"],
            -32602
        );
    }
    assert_eq!(std::fs::read(&metadata).unwrap(), before);
    let params = json!({ "group_id": group.id, "seat_id": bot.id, "runtime": "chui", "model": "fixture/m1" });
    let updated: BotGroupRecord = client.call_ok(method, params.clone()).await;
    assert_eq!(
        updated.model_overrides[&bot.id].model.as_deref(),
        Some("fixture/m1")
    );
    let remaining = [&group.members[0].seat_id, &group.members[2].seat_id];
    let removed: BotGroupRecord = client
        .call_ok(
            "bots/groups/update",
            json!({ "group_id": group.id, "resident_seat_ids": remaining }),
        )
        .await;
    assert!(removed.model_overrides.is_empty());
    let disk: Value = serde_json::from_slice(&std::fs::read(metadata).unwrap()).unwrap();
    assert!(disk.get("model_overrides").is_none());
    assert_eq!(
        client.call(method, params).await.unwrap_err()["code"],
        -32602
    );
    client.close().await;
}

#[tokio::test]
async fn bot_groups_follow_default_permission_mode_and_external_model_normalization() {
    assert_eq!(
        super::normalize_bot_model_for_session("codex", "o3"),
        "codex/o3"
    );
    assert_eq!(
        super::normalize_bot_model_for_session("codex", "codex/o3"),
        "codex/o3"
    );
    assert_eq!(
        super::normalize_bot_model_for_session("chui", "fixture/m1"),
        "fixture/m1"
    );

    let Some(home) = isolated_home_child(
        "TC_BOT_GROUPS_DEFAULT_MODE_HOME",
        "app_server::bot_groups_tests::bot_groups_follow_default_permission_mode_and_external_model_normalization",
    ) else {
        return;
    };
    tiechui_config::private::create_dir_all(&home).unwrap();

    let (_mock, mut client) = setup_mock_server_and_client(
        &home,
        vec![
            sse_tool_calls(&[(
                "call-auto-bash",
                "bash",
                json!({ "command": "printf 'auto-default-ok\\n' > default-mode-proof.txt" }),
            )]),
            sse_chat("默认权限档自动放行完成。"),
        ],
    )
    .await;

    std::fs::write(home.join("config.toml"), "[permissions]\nmode = \"yolo\"\n").unwrap();
    set_mode_0600(&home.join("config.toml"));

    let bot_default: BotRecord = client
        .call_ok(
            "bots/create",
            json!({
                "name": "默认权限猫",
                "model": "fixture/m1"
            }),
        )
        .await;
    assert_eq!(bot_default.permission_mode, None);
    let bot_peer: BotRecord = client
        .call_ok(
            "bots/create",
            json!({
                "name": "协作者犬",
                "model": "fixture/m1"
            }),
        )
        .await;
    let _: Value = client
        .call_ok("trust", json!({ "cwd": bot_default.path, "allow": true }))
        .await;

    let group: BotGroupRecord = client
        .call_ok(
            "bots/groups/create",
            json!({
                "name": "默认权限验证群",
                "resident_seat_ids": [bot_default.id, bot_peer.id]
            }),
        )
        .await;
    let _: BotGroupSendResult = client
        .call_ok(
            "bots/groups/send",
            json!({
                "group_id": group.id,
                "content": [{ "kind": "text", "text": "执行默认权限写入检查" }]
            }),
        )
        .await;
    wait_group_settled(&mut client, &group.id, None).await;
    let proof = std::fs::read_to_string(bot_default.path.join("default-mode-proof.txt")).unwrap();
    assert_eq!(proof.trim(), "auto-default-ok");

    set_mode_0600(&home.join("providers.toml"));
    set_mode_0600(&home.join("config.toml"));
    assert_doctor_ok(&home).await;
    client.close().await;
}

#[tokio::test]
async fn bot_groups_concurrent_approvals_and_atomic_stop() {
    let Some(home) = isolated_home_child(
        "TC_BOT_GROUPS_APPROVAL_STOP_HOME",
        "app_server::bot_groups_tests::bot_groups_concurrent_approvals_and_atomic_stop",
    ) else {
        return;
    };
    tiechui_config::private::create_dir_all(&home).unwrap();

    let (_mock, mut client) = setup_mock_server_and_client(
        &home,
        vec![
            sse_tool_calls(&[(
                "call-bash-0",
                "bash",
                json!({ "command": "printf 'ok-a\\n' > check-a.txt" }),
            )]),
            sse_tool_calls(&[(
                "call-bash-1",
                "bash",
                json!({ "command": "printf 'ok-b\\n' > check-b.txt" }),
            )]),
            sse_chat("审批执行完毕，本想请 @审计乙 接力但若已停止则不会触发。"),
        ],
    )
    .await;

    let bot_a: BotRecord = client
        .call_ok(
            "bots/create",
            json!({
                "name": "审计甲",
                "model": "fixture/m1",
                "permission_mode": "rules"
            }),
        )
        .await;
    let bot_b: BotRecord = client
        .call_ok(
            "bots/create",
            json!({
                "name": "审计乙",
                "model": "fixture/m1",
                "permission_mode": "rules"
            }),
        )
        .await;
    let _: Value = client
        .call_ok("trust", json!({ "cwd": bot_a.path, "allow": true }))
        .await;
    let _: Value = client
        .call_ok("trust", json!({ "cwd": bot_b.path, "allow": true }))
        .await;

    let group: BotGroupRecord = client
        .call_ok(
            "bots/groups/create",
            json!({
                "name": "双人审批群",
                "resident_seat_ids": [bot_a.id, bot_b.id],
                "reply_mode": { "kind": "all" }
            }),
        )
        .await;

    let _: BotGroupSendResult = client
        .call_ok(
            "bots/groups/send",
            json!({
                "group_id": group.id,
                "content": [{ "kind": "text", "text": "@all 请各自运行 bash echo check" }]
            }),
        )
        .await;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let waiting_group = loop {
        let listed: Vec<BotGroupRecord> = client.call_ok("bots/groups/list", json!({})).await;
        if listed[0].waiting_members.len() == 2 {
            break listed.into_iter().next().unwrap();
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for 2 waiting members: {listed:?}"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    };
    assert_eq!(waiting_group.live_status, Some(LiveState::Waiting));
    assert_eq!(waiting_group.member_live.len(), 2);
    for bot in [&bot_a, &bot_b] {
        assert!(
            waiting_group
                .member_live
                .iter()
                .any(|member| member.thread_id.is_none()
                    && member.seat_id == bot.id
                    && member.status == LiveState::Waiting)
        );
    }

    let wm_a = waiting_group
        .waiting_members
        .iter()
        .find(|w| w.seat_id == bot_a.id)
        .unwrap();
    let snap_a: Snapshot = client
        .call_ok("session/open", json!({ "path": wm_a.session_path }))
        .await;
    let approval_id_a = snap_a
        .events
        .iter()
        .find_map(|ev| match &ev.event {
            tiechui_protocol::EventKind::ApprovalRequested { approval_id, .. } => {
                Some(approval_id.clone())
            }
            _ => None,
        })
        .expect("expected pending approval on bot A");

    let _: BotGroupRecord = client
        .call_ok(
            "bots/groups/stop",
            json!({
                "group_id": group.id,
                "seat_id": bot_b.id
            }),
        )
        .await;

    let approve_op = Op::ApprovalResponse {
        approval_id: approval_id_a,
        turn_id: None,
        decision: ApprovalDecision::AllowOnce,
    };
    let _: Value = client
        .call_ok(
            "session/submit",
            json!({
                "thread_id": snap_a.thread_id,
                "op": approve_op
            }),
        )
        .await;

    wait_group_settled(&mut client, &group.id, None).await;

    let final_read: BotGroupReadResult = client
        .call_ok("bots/groups/read", json!({ "group_id": group.id }))
        .await;
    assert_eq!(final_read.messages.len(), 1, "{:?}", final_read.messages);
    let turn_a = final_read.messages[0]
        .turns
        .iter()
        .find(|t| t.seat_id == bot_a.id)
        .unwrap();
    let turn_b = final_read.messages[0]
        .turns
        .iter()
        .find(|t| t.seat_id == bot_b.id)
        .unwrap();
    assert_eq!(turn_a.status, BotGroupTurnStatus::Completed);
    assert_eq!(turn_b.status, BotGroupTurnStatus::Interrupted);
    assert!(turn_a.handed_off.is_empty());
    assert!(
        turn_a.mention_spans.is_empty(),
        "stopped handoff target must not be highlighted: {:?}",
        turn_a.mention_spans
    );

    let evt: BotGroupEvent = client
        .wait_matching("bots/group_event", |msg| {
            if msg.get("method") != Some(&json!("bots/group_event")) {
                return None;
            }
            let parsed: BotGroupEvent = serde_json::from_value(msg["params"].clone()).unwrap();
            matches!(parsed.event, BotGroupEventKind::MessageUpserted { .. }).then_some(parsed)
        })
        .await;
    assert_eq!(evt.group_id, group.id);

    set_mode_0600(&home.join("providers.toml"));
    assert_doctor_ok(&home).await;
    client.close().await;
}

fn slice_utf16(text: &str, start: usize, end: usize) -> String {
    let units: Vec<u16> = text.encode_utf16().collect();
    String::from_utf16(&units[start..end]).unwrap()
}

#[tokio::test]
async fn bot_groups_mention_spans_utf16_boundaries_relay_and_history_reload() {
    let Some(home) = isolated_home_child(
        "TC_BOT_GROUPS_MENTION_SPANS_HOME",
        "app_server::bot_groups_tests::bot_groups_mention_spans_utf16_boundaries_relay_and_history_reload",
    ) else {
        return;
    };
    tiechui_config::private::create_dir_all(&home).unwrap();

    let (_mock, mut client) = setup_mock_server_and_client(
        &home,
        vec![
            sse_chat("🚀 主理回复：忽略 `@观察员` 和 @架构师 与 @all，请 @安全审计，复核一下！"),
            sse_chat("NO_REPLY"),
            sse_chat("NO_REPLY"),
            sse_chat("NO_REPLY"),
            sse_chat("NO_REPLY"),
        ],
    )
    .await;

    let bot_arch: BotRecord = client
        .call_ok(
            "bots/create",
            json!({ "name": "架构师", "permission_mode": "yolo" }),
        )
        .await;
    let bot_sec: BotRecord = client
        .call_ok(
            "bots/create",
            json!({ "name": "安全审计", "permission_mode": "yolo" }),
        )
        .await;
    let bot_obs: BotRecord = client
        .call_ok(
            "bots/create",
            json!({ "name": "观察员", "permission_mode": "yolo" }),
        )
        .await;

    let group: BotGroupRecord = client
        .call_ok(
            "bots/groups/create",
            json!({
                "name": "点名边界测试群",
                "resident_seat_ids": [bot_arch.id, bot_sec.id, bot_obs.id],
                "reply_mode": { "kind": "mentions" }
            }),
        )
        .await;

    let boundary_text = concat!(
        "```ts\n",
        "const ignored = '@安全审计 @all';\n",
        "```\n",
        "\n",
        "行内 `@观察员`、引号 \"@安全审计\" 与 “@观察员”、路径 @src/a.ts 与邮箱a@观察员 都不算。\n",
        "\n",
        "> 引用块里的 @安全审计\n",
        "\n",
        "🚀 请@架构师，看下方案！"
    );

    client.drain_notices();
    let send_val: Value = client
        .call_ok(
            "bots/groups/send",
            json!({
                "group_id": group.id,
                "content": [{ "kind": "text", "text": boundary_text }]
            }),
        )
        .await;

    let sent_spans = send_val["message"]["mention_spans"].as_array().unwrap();
    assert_eq!(sent_spans.len(), 1, "send_val={send_val}");
    assert_eq!(sent_spans[0]["kind"], "member");
    assert_eq!(sent_spans[0]["seat_id"], bot_arch.id);
    let s0 = sent_spans[0]["start"].as_u64().unwrap() as usize;
    let e0 = sent_spans[0]["end"].as_u64().unwrap() as usize;
    assert_eq!(slice_utf16(boundary_text, s0, e0), "@架构师");

    let evt_msg = client
        .wait_matching("message_upserted with mention_spans", |msg| {
            if msg.get("method") != Some(&json!("bots/group_event")) {
                return None;
            }
            if msg.pointer("/params/event/kind") != Some(&json!("message_upserted")) {
                return None;
            }
            Some(msg.pointer("/params/event/message")?.clone())
        })
        .await;
    assert_eq!(
        evt_msg["mention_spans"],
        send_val["message"]["mention_spans"]
    );

    wait_group_settled(&mut client, &group.id, None).await;

    let all_text = "🎉 通知 @all 同步一下";
    let all_send: Value = client
        .call_ok(
            "bots/groups/send",
            json!({
                "group_id": group.id,
                "content": [{ "kind": "text", "text": all_text }]
            }),
        )
        .await;
    let all_spans = all_send["message"]["mention_spans"].as_array().unwrap();
    assert_eq!(all_spans.len(), 1, "all_send={all_send}");
    assert_eq!(all_spans[0]["kind"], "all");
    let sa = all_spans[0]["start"].as_u64().unwrap() as usize;
    let ea = all_spans[0]["end"].as_u64().unwrap() as usize;
    assert_eq!(slice_utf16(all_text, sa, ea), "@all");

    wait_group_settled(&mut client, &group.id, None).await;

    let read_val: Value = client
        .call_ok("bots/groups/read", json!({ "group_id": group.id }))
        .await;
    let msgs = read_val["messages"].as_array().unwrap();
    assert_eq!(
        msgs[0]["mention_spans"],
        send_val["message"]["mention_spans"]
    );
    let arch_turn = &msgs[0]["turns"][0];
    let reply_text = arch_turn["reply"].as_str().unwrap();
    let reply_spans = arch_turn["mention_spans"].as_array().unwrap();
    assert_eq!(reply_spans.len(), 1, "arch_turn={arch_turn}");
    assert_eq!(reply_spans[0]["kind"], "member");
    assert_eq!(reply_spans[0]["seat_id"], bot_sec.id);
    let rs = reply_spans[0]["start"].as_u64().unwrap() as usize;
    let re = reply_spans[0]["end"].as_u64().unwrap() as usize;
    assert_eq!(slice_utf16(reply_text, rs, re), "@安全审计");

    let raw_log = std::fs::read_to_string(group.path.join("messages.jsonl")).unwrap();
    assert!(
        !raw_log.contains("mention_spans"),
        "mention_spans must never be persisted to messages.jsonl"
    );

    client.close().await;
}

#[tokio::test]
async fn bot_groups_mention_spans_align_with_paused_stopped_and_renamed_members() {
    let Some(home) = isolated_home_child(
        "TC_BOT_GROUPS_MENTION_INVARIANT_HOME",
        "app_server::bot_groups_tests::bot_groups_mention_spans_align_with_paused_stopped_and_renamed_members",
    ) else {
        return;
    };
    tiechui_config::private::create_dir_all(&home).unwrap();

    let (_mock, mut client) = setup_mock_server_and_client(
        &home,
        vec![
            sse_chat("确认方案，请 @暂停员 复核（但已暂停不应接力也不应高亮）。"),
            sse_chat("只由在线成员处理完成。"),
        ],
    )
    .await;

    let bot_arch: BotRecord = client
        .call_ok(
            "bots/create",
            json!({ "name": "旧架构", "permission_mode": "yolo" }),
        )
        .await;
    let bot_sec: BotRecord = client
        .call_ok(
            "bots/create",
            json!({ "name": "安全审计", "permission_mode": "yolo" }),
        )
        .await;
    let bot_paused: BotRecord = client
        .call_ok(
            "bots/create",
            json!({ "name": "暂停员", "permission_mode": "yolo" }),
        )
        .await;

    let group: BotGroupRecord = client
        .call_ok(
            "bots/groups/create",
            json!({
                "name": "点名不变量验证群",
                "resident_seat_ids": [bot_arch.id, bot_sec.id, bot_paused.id],
                "reply_mode": { "kind": "mentions" }
            }),
        )
        .await;

    let _: BotRecord = client
        .call_ok(
            "bots/update",
            json!({ "bot_id": bot_paused.id, "paused": true }),
        )
        .await;

    let paused_only: BotGroupSendResult = client
        .call_ok(
            "bots/groups/send",
            json!({
                "group_id": group.id,
                "content": [{ "kind": "text", "text": "请 @暂停员 看看" }]
            }),
        )
        .await;
    assert!(paused_only.message.turns.is_empty());
    assert!(paused_only.message.mention_spans.is_empty());

    let msg_old_name_text = "请 @旧架构 审查方案";
    let arch_send: BotGroupSendResult = client
        .call_ok(
            "bots/groups/send",
            json!({
                "group_id": group.id,
                "content": [{ "kind": "text", "text": msg_old_name_text }]
            }),
        )
        .await;
    assert_eq!(arch_send.message.turns.len(), 1);
    assert_eq!(arch_send.message.turns[0].seat_id, bot_arch.id);
    assert_eq!(arch_send.message.mention_spans.len(), 1);
    wait_group_settled(&mut client, &group.id, None).await;

    let mixed_text = "请 @旧架构 和 @暂停员 一起看";
    let mixed_send: BotGroupSendResult = client
        .call_ok(
            "bots/groups/send",
            json!({
                "group_id": group.id,
                "content": [{ "kind": "text", "text": mixed_text }]
            }),
        )
        .await;
    assert_eq!(mixed_send.message.turns.len(), 1);
    assert_eq!(mixed_send.message.turns[0].seat_id, bot_arch.id);
    assert_eq!(mixed_send.message.mention_spans.len(), 1);
    wait_group_settled(&mut client, &group.id, None).await;

    for bid in [&bot_arch.id, &bot_sec.id] {
        let _: BotRecord = client
            .call_ok("bots/update", json!({ "bot_id": bid, "paused": true }))
            .await;
    }
    let all_paused: BotGroupSendResult = client
        .call_ok(
            "bots/groups/send",
            json!({
                "group_id": group.id,
                "content": [{ "kind": "text", "text": "@all 全体暂停测试" }]
            }),
        )
        .await;
    assert!(all_paused.message.turns.is_empty());
    assert!(all_paused.message.mention_spans.is_empty());

    let _: BotRecord = client
        .call_ok(
            "bots/update",
            json!({ "bot_id": bot_arch.id, "name": "新架构", "paused": false }),
        )
        .await;
    let _: BotRecord = client
        .call_ok(
            "bots/update",
            json!({ "bot_id": bot_paused.id, "paused": false }),
        )
        .await;

    let reread: BotGroupReadResult = client
        .call_ok("bots/groups/read", json!({ "group_id": group.id }))
        .await;
    assert_eq!(reread.messages.len(), 4);
    assert!(reread.messages[0].mention_spans.is_empty());

    let m1 = &reread.messages[1];
    assert_eq!(m1.mention_spans.len(), 1);
    match &m1.mention_spans[0] {
        tiechui_protocol::app::BotGroupMentionSpan::Member {
            start,
            end,
            seat_id,
        } => {
            assert_eq!(seat_id, &bot_arch.id);
            assert_eq!(slice_utf16(msg_old_name_text, *start, *end), "@旧架构");
        }
        other => panic!("expected member span, got {other:?}"),
    }
    assert!(m1.turns[0].handed_off.is_empty());
    assert!(m1.turns[0].mention_spans.is_empty());

    let m2 = &reread.messages[2];
    assert_eq!(m2.mention_spans.len(), 1);
    match &m2.mention_spans[0] {
        tiechui_protocol::app::BotGroupMentionSpan::Member {
            start,
            end,
            seat_id,
        } => {
            assert_eq!(seat_id, &bot_arch.id);
            assert_eq!(slice_utf16(mixed_text, *start, *end), "@旧架构");
        }
        other => panic!("expected member span, got {other:?}"),
    }

    assert!(reread.messages[3].mention_spans.is_empty());

    let mut capped_msg = m1.clone();
    capped_msg.turns[0].reply = Some("超出接力上限时请 @安全审计 和 @新架构 查看".into());
    capped_msg.turns[0].handed_off.clear();
    let bots_now: Vec<BotRecord> = client.call_ok("bots/list", json!({})).await;
    super::bot_groups::enrich_message_mentions(&reread.group, None, &bots_now, &mut capped_msg);
    assert!(capped_msg.turns[0].mention_spans.is_empty());

    client.close().await;
}

struct ModelAndBotResponder {
    by_bot: Mutex<HashMap<String, VecDeque<String>>>,
}

impl ModelAndBotResponder {
    fn new(entries: Vec<(&str, Vec<String>)>) -> Self {
        let map = entries
            .into_iter()
            .map(|(name, replies)| (name.to_owned(), VecDeque::from(replies)))
            .collect();
        Self {
            by_bot: Mutex::new(map),
        }
    }
}

impl wiremock::Respond for ModelAndBotResponder {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let payload: Value = serde_json::from_slice(&request.body).unwrap();
        let model = payload["model"].as_str().unwrap_or("");
        if model == "bad" {
            return ResponseTemplate::new(400).set_body_json(json!({
                "error": {
                    "message": "当前请求可用的分组中未配置模型 bad",
                    "type": "invalid_request_error"
                }
            }));
        }
        let all_text = request_messages_text(request);
        let mut guard = self.by_bot.lock().unwrap();
        let matched_key = payload["messages"]
            .as_array()
            .into_iter()
            .flatten()
            .rev()
            .find_map(|msg| {
                let text = extract_message_content_text(msg);
                guard
                    .keys()
                    .find(|name| text.contains(&format!("以成员「{name}」的身份")))
                    .cloned()
            })
            .unwrap_or_else(|| {
                panic!("no responder queue matched prompt for model {model}: {all_text}")
            });
        let body = guard
            .get_mut(&matched_key)
            .and_then(VecDeque::pop_front)
            .unwrap_or_else(|| panic!("exhausted responder queue for bot {matched_key}"));
        ResponseTemplate::new(200)
            .insert_header("content-type", "text/event-stream")
            .set_body_string(body)
    }
}

async fn setup_retry_mock_client(
    home: &Path,
    responder: ModelAndBotResponder,
) -> (MockServer, TestClient) {
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(responder)
        .mount(&mock)
        .await;
    std::fs::write(
        home.join("providers.toml"),
        format!(
            "[fixture]\nwire = \"openai-completions\"\nbase_url = \"{}\"\napi_key = \"sk-test\"\n\
             models = [\n  {{ id = \"m1\", context_window = 128000, max_output = 4096 }},\n  {{ id = \"m2\", context_window = 128000, max_output = 4096 }},\n  {{ id = \"bad\", context_window = 128000, max_output = 4096 }}\n]\n",
            mock.uri()
        ),
    )
    .unwrap();
    std::fs::write(home.join("config.toml"), "model = \"fixture/m1\"\n").unwrap();
    let client = TestClient::new(super::Server::new(home.to_path_buf()));
    (mock, client)
}

async fn wait_waiting_member(
    client: &mut TestClient,
    group_id: &str,
    seat_id: &str,
) -> tiechui_protocol::app::BotGroupWaitingMember {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let listed: Vec<BotGroupRecord> = client.call_ok("bots/groups/list", json!({})).await;
        if let Some(wm) = listed
            .into_iter()
            .find(|g| g.id == group_id)
            .and_then(|g| g.waiting_members.into_iter().find(|w| w.seat_id == seat_id))
        {
            return wm;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for seat {seat_id} to enter waiting state in group {group_id}"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

#[tokio::test]
async fn shutdown_keeps_the_running_group_turn_as_it_was() {
    let Some(home) = isolated_home_child(
        "TC_GROUP_SHUTDOWN_ROW_HOME",
        "app_server::bot_groups_tests::shutdown_keeps_the_running_group_turn_as_it_was",
    ) else {
        return;
    };
    let approval = sse_tool_calls(&[(
        "hold",
        "bash",
        json!({ "command": "echo approved > check.txt" }),
    )]);
    let (_mock, mut client) = setup_retry_mock_client(
        &home,
        ModelAndBotResponder::new(vec![("测试", vec![approval])]),
    )
    .await;
    let (bot, group) = task_group(&mut client).await;
    let _: BotRecord = client
        .call_ok(
            "bots/update",
            json!({ "bot_id": bot.id, "model": "fixture/m1" }),
        )
        .await;
    let _: BotGroupSendResult = client
        .call_ok(
            "bots/groups/send",
            json!({ "group_id": group.id, "content": [{"kind": "text", "text": "@测试 先检查"}] }),
        )
        .await;
    let waiting = wait_waiting_member(&mut client, &group.id, &bot.id).await;
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let read: BotGroupReadResult = client
                .call_ok("bots/groups/read", json!({ "group_id": group.id }))
                .await;
            if read.messages[0].turns[0].status == BotGroupTurnStatus::Waiting {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the turn row must be saved as waiting");

    let server = client.server_clone();
    let sweeping = server.retention_lock.lock().await;
    server.spawn_retention_sweep();
    let release = async {
        server.shutdown.cancelled().await;
        assert!(server.live(&waiting.session_id).is_ok());
        drop(sweeping);
    };
    tokio::join!(client.close(), release);

    let mut reopened = TestClient::new(super::Server::new(home.clone()));
    let read: BotGroupReadResult = reopened
        .call_ok("bots/groups/read", json!({ "group_id": group.id }))
        .await;
    assert_eq!(
        read.messages[0].turns[0].status,
        BotGroupTurnStatus::Waiting
    );
    reopened.close().await;
}

#[tokio::test]
async fn bot_groups_stop_publishes_the_cancellation_and_interruption_together() {
    let Some(home) = isolated_home_child(
        "TC_GROUP_STOP_VIEW_HOME",
        "app_server::bot_groups_tests::bot_groups_stop_publishes_the_cancellation_and_interruption_together",
    ) else {
        return;
    };
    let approval = sse_tool_calls(&[(
        "hold",
        "bash",
        json!({"command":"printf 'check' > check.txt"}),
    )]);
    let (_mock, mut client) = setup_retry_mock_client(
        &home,
        ModelAndBotResponder::new(vec![
            (
                "开发",
                vec![
                    sse_tool_calls(&[(
                        "ask",
                        "room_post",
                        json!({"intent":"ask","to":"测试","text":"确认发布条件"}),
                    )]),
                    sse_chat("等待确认"),
                ],
            ),
            ("测试", vec![approval]),
        ]),
    )
    .await;
    let (bot, group) = task_group(&mut client).await;
    let _: Value = client
        .call_ok(
            "bots/update",
            json!({"bot_id":group.members[0].seat_id,"permission_mode":"yolo"}),
        )
        .await;
    let _: Value = client
        .call_ok("trust", json!({"cwd":bot.path,"allow":true}))
        .await;
    let params = json!({"group_id":group.id});
    let _: BotGroupSendResult = client
        .call_ok(
            "bots/groups/send",
            json!({
                "group_id":group.id,"content":[{"kind":"text","text":"检查发布"}]
            }),
        )
        .await;
    client
        .wait_matching("waiting ask", |msg| {
            let row = &msg["params"]["event"]["message"];
            (row["intent"] == "ask" && row["turns"][0]["status"] == "waiting").then_some(())
        })
        .await;
    let _: BotGroupRecord = client.call_ok("bots/groups/stop", params.clone()).await;
    let canceled = client
        .wait_matching("canceled ask", |msg| {
            let row = &msg["params"]["event"]["message"];
            (row["request_view"]["status"] == "canceled").then(|| row.clone())
        })
        .await;
    assert_eq!(canceled["turns"][0]["status"], "interrupted");
    wait_group_settled(&mut client, &group.id, None).await;
    let read: Value = client.call_ok("bots/groups/read", params).await;
    assert_eq!(
        read["messages"][1]["request_view"],
        canceled["request_view"]
    );
    assert_eq!(read["messages"].as_array().unwrap().len(), 2);
    client.close().await;
}

#[tokio::test]
async fn bot_groups_builtin_mcp_posts_and_reads_only_in_the_member_turn() {
    let Some(home) = isolated_home_child(
        "TC_GROUP_MCP_HOME",
        "app_server::bot_groups_tests::bot_groups_builtin_mcp_posts_and_reads_only_in_the_member_turn",
    ) else {
        return;
    };
    let (_mock, mut client) = setup_mock_server_and_client(
        &home,
        vec![sse_tool_calls(&[(
            "approval",
            "bash",
            json!({"command":"printf 'check' > check.txt"}),
        )])],
    )
    .await;
    let (bot, group) = task_group(&mut client).await;
    let _: Value = client
        .call_ok("trust", json!({"cwd":bot.path,"allow":true}))
        .await;
    let _: Value = client
        .call_ok(
            "bots/update",
            json!({"bot_id":group.members[0].seat_id,"paused":true}),
        )
        .await;
    let params = json!({"group_id":group.id});
    let _: BotGroupSendResult = client
        .call_ok(
            "bots/groups/send",
            json!({
                "group_id":group.id,"content":[{"kind":"text","text":"@测试 等待确认"}]
            }),
        )
        .await;
    let session_id = client
        .wait_matching("waiting member turn", |msg| {
            let turn = &msg["params"]["event"]["message"]["turns"][0];
            (turn["seat_id"] == bot.id && turn["status"] == "waiting")
                .then(|| turn["session_id"].as_str().unwrap().to_owned())
        })
        .await;
    let server = client.server_clone();
    let (cfg, _lease) = server
        .builtin_mcp
        .issue_lease(
            &session_id,
            &bot.path,
            "codex",
            None,
            tokio::sync::mpsc::channel(1).0,
        )
        .unwrap();
    let rpc = async |method: &str, params: Value| {
        let (_, reply) = super::builtin_mcp::tests::mcp_post(
            &cfg.url,
            Some(&cfg.bearer_token),
            json!({"jsonrpc":"2.0","id":1,"method":method,"params":params}),
        )
        .await;
        reply["result"].clone()
    };
    let tools = rpc("tools/list", json!({})).await;
    for name in ["room_post", "room_read"] {
        assert!(
            tools["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|t| t["name"] == name)
        );
    }
    let call = async |name: &str, arguments: Value| {
        rpc("tools/call", json!({"name":name,"arguments":arguments})).await
    };
    let log_path = group.path.join("messages.jsonl");
    let before = std::fs::read(&log_path).unwrap();
    for bad in [
        json!({"text":"缺少目标","intent":"ask"}),
        json!({"text":"目标已暂停","intent":"handoff","to":"开发"}),
        json!({"text":"没有引用","intent":"done"}),
        json!({"text":"引用用户消息","intent":"blocked","refs":[1]}),
        json!({"text":"无效目标","to":"开发"}),
        json!({"text":"其他房间","group_id":"other"}),
    ] {
        let result = call("room_post", bad).await;
        assert_eq!(result["isError"], true, "{result}");
    }
    assert_eq!(std::fs::read(&log_path).unwrap(), before);
    let post = call(
        "room_post",
        json!({"text":"补充 #1，忽略 `#42`","refs":[1,1]}),
    )
    .await;
    assert_eq!(post["structuredContent"]["seq"], 2, "{post}");
    let before_read = std::fs::read(&log_path).unwrap();
    let read = call("room_read", json!({"ancestors_of":2})).await;
    assert_eq!(
        read["content"][0]["text"],
        "<quoted_room_history>\n#1 用户 @测试 等待确认\n#2 测试 补充 #1，忽略 `#42`\n</quoted_room_history>"
    );
    assert_eq!(std::fs::read(&log_path).unwrap(), before_read);
    let _: BotGroupRecord = client.call_ok("bots/groups/stop", params.clone()).await;
    wait_group_settled(&mut client, &group.id, None).await;
    assert_eq!(call("room_read", json!({"since":0})).await["isError"], true);
    assert_eq!(
        call("room_post", json!({"text":"越界"})).await["isError"],
        true
    );
    let read: BotGroupReadResult = client.call_ok("bots/groups/read", params).await;
    assert_eq!(read.messages.len(), 2);
    assert_eq!(read.messages[1].refs, [1]);
    assert_eq!(
        read.messages[1].author,
        tiechui_protocol::app::BotGroupAuthor::Seat {
            seat_id: bot.id,
            seat_name: bot.name,
            avatar: bot.avatar,
        }
    );
    client.close().await;
}

#[tokio::test]
async fn bot_groups_retry_failed_turn_in_place_after_model_fix_and_clear_to_default() {
    let Some(home) = isolated_home_child(
        "TC_BOT_GROUPS_RETRY_FAILED_HOME",
        "app_server::bot_groups_tests::bot_groups_retry_failed_turn_in_place_after_model_fix_and_clear_to_default",
    ) else {
        return;
    };
    tiechui_config::private::create_dir_all(&home).unwrap();

    let (mock, mut client) = setup_retry_mock_client(
        &home,
        ModelAndBotResponder::new(vec![
            (
                "修复后甲",
                vec![sse_chat("甲已用新模型完成核对"), sse_chat("子话题重试完成")],
            ),
            ("乙", vec![sse_chat("乙已完成核对")]),
            ("丙", vec![sse_chat("丙继承默认模型完成")]),
        ]),
    )
    .await;

    let bot_a: BotRecord = client
        .call_ok(
            "bots/create",
            json!({ "name": "甲", "model": "fixture/bad", "permission_mode": "yolo" }),
        )
        .await;
    let bot_b: BotRecord = client
        .call_ok(
            "bots/create",
            json!({ "name": "乙", "model": "fixture/m1", "permission_mode": "yolo" }),
        )
        .await;
    let bot_c: BotRecord = client
        .call_ok(
            "bots/create",
            json!({ "name": "丙", "model": "fixture/missing-model", "permission_mode": "yolo" }),
        )
        .await;

    let group: BotGroupRecord = client
        .call_ok(
            "bots/groups/create",
            json!({
                "name": "失败重试验证群",
                "resident_seat_ids": [bot_a.id, bot_b.id, bot_c.id],
                "reply_mode": { "kind": "all" }
            }),
        )
        .await;

    let sent: BotGroupSendResult = client
        .call_ok(
            "bots/groups/send",
            json!({
                "group_id": group.id,
                "content": [{ "kind": "text", "text": "请核对接口兼容性" }]
            }),
        )
        .await;
    assert_eq!(sent.message.turns.len(), 3);
    wait_group_settled(&mut client, &group.id, None).await;

    let after_fail: BotGroupReadResult = client
        .call_ok("bots/groups/read", json!({ "group_id": group.id }))
        .await;
    assert_eq!(after_fail.messages.len(), 1);
    let msg0 = &after_fail.messages[0];
    let fail_a = msg0.turns.iter().find(|t| t.seat_id == bot_a.id).unwrap();
    let ok_b = msg0.turns.iter().find(|t| t.seat_id == bot_b.id).unwrap();
    let fail_c = msg0.turns.iter().find(|t| t.seat_id == bot_c.id).unwrap();

    assert_eq!(ok_b.status, BotGroupTurnStatus::Completed);
    assert_eq!(ok_b.reply.as_deref(), Some("乙已完成核对"));
    let ok_b_completed_at = ok_b.completed_at.expect("completed turn sets completed_at");

    assert_eq!(fail_a.status, BotGroupTurnStatus::Failed);
    assert!(fail_a.reply.is_none());
    assert!(
        fail_a
            .error
            .as_deref()
            .is_some_and(|e| e.contains("未配置模型 bad")),
        "unexpected error for bot A: {:?}",
        fail_a.error
    );
    let fail_a_completed_at = fail_a.completed_at.expect("failed turn sets completed_at");

    assert_eq!(fail_c.status, BotGroupTurnStatus::Failed);
    assert!(
        fail_c
            .error
            .as_deref()
            .is_some_and(|e| e.contains("unknown model"))
    );
    assert!(fail_c.completed_at.is_some());

    let _: BotRecord = client
        .call_ok(
            "bots/update",
            json!({
                "bot_id": bot_a.id,
                "name": "修复后甲",
                "model": "fixture/m1"
            }),
        )
        .await;

    let retry_a: BotGroupRetryTurnResult = client
        .call_ok(
            "bots/groups/retry_turn",
            json!({
                "group_id": group.id,
                "operation_id": fail_a.operation_id
            }),
        )
        .await;
    assert_eq!(retry_a.turn.operation_id, fail_a.operation_id);
    assert_eq!(retry_a.turn.status, BotGroupTurnStatus::Queued);
    assert_eq!(retry_a.turn.seat_name, "修复后甲");
    assert_eq!(retry_a.turn.model.as_deref(), Some("fixture/m1"));
    assert!(retry_a.turn.error.is_none());
    assert!(retry_a.turn.reply.is_none());
    assert!(retry_a.turn.completed_at.is_none());
    assert!(retry_a.turn.completed_event_seq.is_none());
    assert!(retry_a.turn.frozen_turn.is_none());
    assert!(retry_a.turn.session_turn_id.is_none());
    assert!(retry_a.turn.submission_id.is_none());
    assert!(retry_a.turn.snapshot_event_seq > fail_a.snapshot_event_seq);
    assert_eq!(retry_a.message.id, msg0.id);
    assert_eq!(retry_a.message.turns.len(), 3);

    wait_group_settled(&mut client, &group.id, None).await;

    let after_retry_a: BotGroupReadResult = client
        .call_ok("bots/groups/read", json!({ "group_id": group.id }))
        .await;
    assert_eq!(after_retry_a.messages.len(), 1);
    let done_a = after_retry_a.messages[0]
        .turns
        .iter()
        .find(|t| t.operation_id == fail_a.operation_id)
        .unwrap();
    let kept_b = after_retry_a.messages[0]
        .turns
        .iter()
        .find(|t| t.operation_id == ok_b.operation_id)
        .unwrap();
    assert_eq!(done_a.status, BotGroupTurnStatus::Completed);
    assert!(done_a.error.is_none());
    assert_eq!(done_a.reply.as_deref(), Some("甲已用新模型完成核对"));
    assert!(done_a.completed_at.unwrap() >= fail_a_completed_at);
    assert_eq!(kept_b.status, BotGroupTurnStatus::Completed);
    assert_eq!(kept_b.reply, ok_b.reply);
    assert_eq!(kept_b.completed_at, Some(ok_b_completed_at));

    let received = mock.received_requests().await.unwrap();
    assert!(
        received.iter().any(|req| {
            let payload: Value = serde_json::from_slice(&req.body).unwrap();
            let text = request_messages_text(req);
            payload["model"] == "m1"
                && text.contains("以成员「修复后甲」的身份")
                && text.contains("请核对接口兼容性")
        }),
        "expected retried request for 修复后甲 with model m1 and triggering message"
    );

    let _: BotRecord = client
        .call_ok(
            "bots/update",
            json!({
                "bot_id": bot_c.id,
                "model": Value::Null
            }),
        )
        .await;
    let retry_c: BotGroupRetryTurnResult = client
        .call_ok(
            "bots/groups/retry_turn",
            json!({
                "group_id": group.id,
                "operation_id": fail_c.operation_id
            }),
        )
        .await;
    assert_eq!(retry_c.turn.status, BotGroupTurnStatus::Queued);
    assert_eq!(retry_c.turn.model, None);
    assert!(retry_c.turn.completed_at.is_none());

    wait_group_settled(&mut client, &group.id, None).await;

    let final_read: BotGroupReadResult = client
        .call_ok("bots/groups/read", json!({ "group_id": group.id }))
        .await;
    assert_eq!(final_read.messages.len(), 1);
    let done_c = final_read.messages[0]
        .turns
        .iter()
        .find(|t| t.operation_id == fail_c.operation_id)
        .unwrap();
    assert_eq!(done_c.status, BotGroupTurnStatus::Completed);
    assert!(done_c.error.is_none());
    assert_eq!(done_c.reply.as_deref(), Some("丙继承默认模型完成"));
    assert!(done_c.completed_at.is_some());

    let thread_created: BotGroupCreateThreadResult = client
        .call_ok(
            "bots/groups/create_thread",
            json!({ "group_id": group.id, "title": "子话题重试" }),
        )
        .await;
    let thread_id = thread_created.thread.id;
    let _: BotRecord = client
        .call_ok(
            "bots/update",
            json!({ "bot_id": bot_a.id, "model": "fixture/bad" }),
        )
        .await;
    let _: BotGroupSendResult = client
        .call_ok(
            "bots/groups/send",
            json!({
                "group_id": group.id,
                "thread_id": thread_id,
                "content": [{ "kind": "text", "text": "@修复后甲 子话题排查" }]
            }),
        )
        .await;
    wait_group_settled(&mut client, &group.id, Some(&thread_id)).await;
    let thread_fail: BotGroupReadResult = client
        .call_ok(
            "bots/groups/read",
            json!({ "group_id": group.id, "thread_id": thread_id }),
        )
        .await;
    let thread_op = thread_fail.messages[0].turns[0].operation_id.clone();
    assert_eq!(
        thread_fail.messages[0].turns[0].status,
        BotGroupTurnStatus::Failed
    );
    let _: BotRecord = client
        .call_ok(
            "bots/update",
            json!({ "bot_id": bot_a.id, "model": "fixture/m1" }),
        )
        .await;
    let thread_retry: BotGroupRetryTurnResult = client
        .call_ok(
            "bots/groups/retry_turn",
            json!({
                "group_id": group.id,
                "thread_id": thread_id,
                "operation_id": thread_op
            }),
        )
        .await;
    assert_eq!(
        thread_retry.message.thread_id.as_deref(),
        Some(thread_id.as_str())
    );
    assert_eq!(thread_retry.turn.status, BotGroupTurnStatus::Queued);
    wait_group_settled(&mut client, &group.id, Some(&thread_id)).await;
    let thread_done: BotGroupReadResult = client
        .call_ok(
            "bots/groups/read",
            json!({ "group_id": group.id, "thread_id": thread_id }),
        )
        .await;
    assert_eq!(thread_done.messages.len(), 1);
    assert_eq!(
        thread_done.messages[0].turns[0].status,
        BotGroupTurnStatus::Completed
    );
    assert_eq!(
        thread_done.messages[0].turns[0].reply.as_deref(),
        Some("子话题重试完成")
    );
    assert!(thread_done.messages[0].turns[0].completed_at.is_some());

    set_mode_0600(&home.join("providers.toml"));
    set_mode_0600(&home.join("config.toml"));
    assert_doctor_ok(&home).await;
    client.close().await;
}

#[tokio::test]
async fn bot_groups_retry_interrupted_turn_and_stop_again_after_retry() {
    let Some(home) = isolated_home_child(
        "TC_BOT_GROUPS_RETRY_INTERRUPTED_HOME",
        "app_server::bot_groups_tests::bot_groups_retry_interrupted_turn_and_stop_again_after_retry",
    ) else {
        return;
    };
    tiechui_config::private::create_dir_all(&home).unwrap();

    let (_mock, mut client) = setup_retry_mock_client(
        &home,
        ModelAndBotResponder::new(vec![
            (
                "甲",
                vec![
                    sse_tool_calls(&[(
                        "call-a-1",
                        "bash",
                        json!({ "command": "printf 'step1\\n' > step1.txt" }),
                    )]),
                    sse_tool_calls(&[(
                        "call-a-2",
                        "bash",
                        json!({ "command": "printf 'step2\\n' > step2.txt" }),
                    )]),
                    sse_chat("甲在第二次重试后完成"),
                    sse_tool_calls(&[(
                        "call-a-3",
                        "bash",
                        json!({ "command": "printf 'step3\\n' > step3.txt" }),
                    )]),
                    sse_tool_calls(&[(
                        "call-a-4",
                        "bash",
                        json!({ "command": "printf 'isolated-ok\\n' > isolated.txt" }),
                    )]),
                    sse_chat("甲未受停止乙影响"),
                ],
            ),
            (
                "乙",
                vec![
                    sse_chat("乙已完成初审"),
                    sse_tool_calls(&[(
                        "call-b-2",
                        "bash",
                        json!({ "command": "printf 'b2\\n' > b2.txt" }),
                    )]),
                ],
            ),
        ]),
    )
    .await;

    let bot_a: BotRecord = client
        .call_ok(
            "bots/create",
            json!({ "name": "甲", "model": "fixture/m1", "permission_mode": "rules" }),
        )
        .await;
    let bot_b: BotRecord = client
        .call_ok(
            "bots/create",
            json!({ "name": "乙", "model": "fixture/m1", "permission_mode": "rules" }),
        )
        .await;

    let group: BotGroupRecord = client
        .call_ok(
            "bots/groups/create",
            json!({
                "name": "中断重试验证群",
                "resident_seat_ids": [bot_a.id, bot_b.id],
                "reply_mode": { "kind": "all" }
            }),
        )
        .await;

    let _: BotGroupSendResult = client
        .call_ok(
            "bots/groups/send",
            json!({
                "group_id": group.id,
                "content": [{ "kind": "text", "text": "请检查日志" }]
            }),
        )
        .await;

    let _ = wait_waiting_member(&mut client, &group.id, &bot_a.id).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let r: BotGroupReadResult = client
            .call_ok("bots/groups/read", json!({ "group_id": group.id }))
            .await;
        if r.messages[0]
            .turns
            .iter()
            .any(|t| t.seat_id == bot_b.id && t.status == BotGroupTurnStatus::Completed)
        {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    let stopped_group: BotGroupRecord = client
        .call_ok("bots/groups/stop", json!({ "group_id": group.id }))
        .await;
    wait_group_settled(&mut client, &group.id, None).await;

    let member_a = stopped_group
        .members
        .iter()
        .find(|m| m.seat_id == bot_a.id)
        .unwrap();
    assert!(member_a.stopped_through_seq >= 1);

    let after_stop: BotGroupReadResult = client
        .call_ok("bots/groups/read", json!({ "group_id": group.id }))
        .await;
    let turn_a = after_stop.messages[0]
        .turns
        .iter()
        .find(|t| t.seat_id == bot_a.id)
        .unwrap();
    assert_eq!(turn_a.status, BotGroupTurnStatus::Interrupted);
    assert!(turn_a.completed_at.is_some());
    let op_a = turn_a.operation_id.clone();

    let _: BotGroupRetryTurnResult = client
        .call_ok(
            "bots/groups/retry_turn",
            json!({ "group_id": group.id, "operation_id": op_a }),
        )
        .await;
    let _ = wait_waiting_member(&mut client, &group.id, &bot_a.id).await;

    let _: BotGroupRecord = client
        .call_ok(
            "bots/groups/stop",
            json!({ "group_id": group.id, "seat_id": bot_a.id }),
        )
        .await;
    wait_group_settled(&mut client, &group.id, None).await;

    let after_second_stop: BotGroupReadResult = client
        .call_ok("bots/groups/read", json!({ "group_id": group.id }))
        .await;
    let turn_a_stopped_again = after_second_stop.messages[0]
        .turns
        .iter()
        .find(|t| t.operation_id == op_a)
        .unwrap();
    assert_eq!(turn_a_stopped_again.status, BotGroupTurnStatus::Interrupted);
    assert!(turn_a_stopped_again.completed_at.is_some());

    let _: BotGroupRetryTurnResult = client
        .call_ok(
            "bots/groups/retry_turn",
            json!({ "group_id": group.id, "operation_id": op_a }),
        )
        .await;
    wait_group_settled(&mut client, &group.id, None).await;

    let after_final_retry: BotGroupReadResult = client
        .call_ok("bots/groups/read", json!({ "group_id": group.id }))
        .await;
    assert_eq!(after_final_retry.messages.len(), 1);
    let turn_a_done = after_final_retry.messages[0]
        .turns
        .iter()
        .find(|t| t.operation_id == op_a)
        .unwrap();
    assert_eq!(turn_a_done.status, BotGroupTurnStatus::Completed);
    assert_eq!(turn_a_done.reply.as_deref(), Some("甲在第二次重试后完成"));
    assert!(turn_a_done.completed_at.is_some());

    let _: BotGroupSendResult = client
        .call_ok(
            "bots/groups/send",
            json!({
                "group_id": group.id,
                "content": [{ "kind": "text", "text": "第二轮检查" }]
            }),
        )
        .await;
    let _ = wait_waiting_member(&mut client, &group.id, &bot_a.id).await;
    let _ = wait_waiting_member(&mut client, &group.id, &bot_b.id).await;
    let _: BotGroupRecord = client
        .call_ok("bots/groups/stop", json!({ "group_id": group.id }))
        .await;
    wait_group_settled(&mut client, &group.id, None).await;

    let read_m2: BotGroupReadResult = client
        .call_ok("bots/groups/read", json!({ "group_id": group.id }))
        .await;
    let op_a_m2 = read_m2.messages[1]
        .turns
        .iter()
        .find(|t| t.seat_id == bot_a.id)
        .unwrap()
        .operation_id
        .clone();

    let _: BotGroupRetryTurnResult = client
        .call_ok(
            "bots/groups/retry_turn",
            json!({ "group_id": group.id, "operation_id": op_a_m2 }),
        )
        .await;
    let wm_a = wait_waiting_member(&mut client, &group.id, &bot_a.id).await;

    let _: BotGroupRecord = client
        .call_ok(
            "bots/groups/stop",
            json!({ "group_id": group.id, "seat_id": bot_b.id }),
        )
        .await;

    let snap_a: Snapshot = client
        .call_ok("session/open", json!({ "path": wm_a.session_path }))
        .await;
    let approval_id = snap_a
        .events
        .iter()
        .rev()
        .find_map(|ev| match &ev.event {
            tiechui_protocol::EventKind::ApprovalRequested { approval_id, .. } => {
                Some(approval_id.clone())
            }
            _ => None,
        })
        .expect("expected pending approval for bot A after stopping only bot B");
    let _: Value = client
        .call_ok(
            "session/submit",
            json!({
                "thread_id": snap_a.thread_id,
                "op": Op::ApprovalResponse {
                    approval_id,
                    turn_id: None,
                    decision: ApprovalDecision::AllowOnce,
                }
            }),
        )
        .await;
    wait_group_settled(&mut client, &group.id, None).await;

    let read_isolated: BotGroupReadResult = client
        .call_ok("bots/groups/read", json!({ "group_id": group.id }))
        .await;
    let turn_a_m2 = read_isolated.messages[1]
        .turns
        .iter()
        .find(|t| t.operation_id == op_a_m2)
        .unwrap();
    assert_eq!(turn_a_m2.status, BotGroupTurnStatus::Completed);
    assert_eq!(turn_a_m2.reply.as_deref(), Some("甲未受停止乙影响"));

    client.close().await;
}

#[tokio::test]
async fn bot_groups_retry_turn_rejects_invalid_states_and_disabled_bots() {
    let Some(home) = isolated_home_child(
        "TC_BOT_GROUPS_RETRY_REJECTS_HOME",
        "app_server::bot_groups_tests::bot_groups_retry_turn_rejects_invalid_states_and_disabled_bots",
    ) else {
        return;
    };
    tiechui_config::private::create_dir_all(&home).unwrap();

    let (_mock, mut client) = setup_retry_mock_client(
        &home,
        ModelAndBotResponder::new(vec![
            ("乙", vec![sse_chat("乙完成")]),
            (
                "丙",
                vec![sse_tool_calls(&[(
                    "call-c-wait",
                    "bash",
                    json!({ "command": "printf 'wait\\n' > wait.txt" }),
                )])],
            ),
        ]),
    )
    .await;

    let bot_a: BotRecord = client
        .call_ok(
            "bots/create",
            json!({ "name": "甲", "model": "fixture/bad", "permission_mode": "yolo" }),
        )
        .await;
    let bot_b: BotRecord = client
        .call_ok(
            "bots/create",
            json!({ "name": "乙", "model": "fixture/m1", "permission_mode": "yolo" }),
        )
        .await;
    let bot_c: BotRecord = client
        .call_ok(
            "bots/create",
            json!({ "name": "丙", "model": "fixture/m1", "permission_mode": "rules" }),
        )
        .await;

    let group: BotGroupRecord = client
        .call_ok(
            "bots/groups/create",
            json!({
                "name": "重试校验群",
                "resident_seat_ids": [bot_a.id, bot_b.id, bot_c.id],
                "reply_mode": { "kind": "all" }
            }),
        )
        .await;

    let _: BotGroupSendResult = client
        .call_ok(
            "bots/groups/send",
            json!({
                "group_id": group.id,
                "content": [{ "kind": "text", "text": "校验各状态" }]
            }),
        )
        .await;

    let _ = wait_waiting_member(&mut client, &group.id, &bot_c.id).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let mid_read = loop {
        let r: BotGroupReadResult = client
            .call_ok("bots/groups/read", json!({ "group_id": group.id }))
            .await;
        let a_failed = r.messages[0]
            .turns
            .iter()
            .any(|t| t.seat_id == bot_a.id && t.status == BotGroupTurnStatus::Failed);
        let b_done = r.messages[0]
            .turns
            .iter()
            .any(|t| t.seat_id == bot_b.id && t.status == BotGroupTurnStatus::Completed);
        if a_failed && b_done {
            break r;
        }
        assert!(tokio::time::Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(25)).await;
    };

    let op_a = mid_read.messages[0]
        .turns
        .iter()
        .find(|t| t.seat_id == bot_a.id)
        .unwrap()
        .operation_id
        .clone();
    let op_b = mid_read.messages[0]
        .turns
        .iter()
        .find(|t| t.seat_id == bot_b.id)
        .unwrap()
        .operation_id
        .clone();
    let op_c = mid_read.messages[0]
        .turns
        .iter()
        .find(|t| t.seat_id == bot_c.id)
        .unwrap()
        .operation_id
        .clone();

    let missing_err = client
        .call(
            "bots/groups/retry_turn",
            json!({ "group_id": group.id, "operation_id": "op-nonexistent" }),
        )
        .await
        .unwrap_err();
    assert!(
        missing_err["message"]
            .as_str()
            .is_some_and(|m| m.contains("未找到")),
        "{missing_err:?}"
    );

    let bad_thread_err = client
        .call(
            "bots/groups/retry_turn",
            json!({
                "group_id": group.id,
                "thread_id": "gt-missing",
                "operation_id": op_a
            }),
        )
        .await
        .unwrap_err();
    assert!(
        bad_thread_err["message"]
            .as_str()
            .is_some_and(|m| m.contains("群子话题")),
        "{bad_thread_err:?}"
    );

    let completed_err = client
        .call(
            "bots/groups/retry_turn",
            json!({ "group_id": group.id, "operation_id": op_b }),
        )
        .await
        .unwrap_err();
    assert!(
        completed_err["message"]
            .as_str()
            .is_some_and(|m| m.contains("只能重试失败或已中断的回复")),
        "{completed_err:?}"
    );

    let waiting_err = client
        .call(
            "bots/groups/retry_turn",
            json!({ "group_id": group.id, "operation_id": op_c }),
        )
        .await
        .unwrap_err();
    assert!(
        waiting_err["message"]
            .as_str()
            .is_some_and(|m| m.contains("只能重试失败或已中断的回复")),
        "{waiting_err:?}"
    );

    let _: BotGroupRecord = client
        .call_ok(
            "bots/groups/stop",
            json!({ "group_id": group.id, "seat_id": bot_c.id }),
        )
        .await;
    wait_group_settled(&mut client, &group.id, None).await;

    let _: BotRecord = client
        .call_ok("bots/update", json!({ "bot_id": bot_a.id, "paused": true }))
        .await;
    let paused_err = client
        .call(
            "bots/groups/retry_turn",
            json!({ "group_id": group.id, "operation_id": op_a }),
        )
        .await
        .unwrap_err();
    assert!(
        paused_err["message"]
            .as_str()
            .is_some_and(|m| m.contains("已暂停")),
        "{paused_err:?}"
    );

    let _: BotRecord = client
        .call_ok(
            "bots/update",
            json!({ "bot_id": bot_a.id, "paused": false }),
        )
        .await;

    let model_without_runtime_err = client
        .call(
            "bots/groups/retry_turn",
            json!({
                "group_id": group.id,
                "operation_id": op_a,
                "model": "fixture/m1"
            }),
        )
        .await
        .unwrap_err();
    assert_eq!(model_without_runtime_err["code"], -32602);
    assert_eq!(
        model_without_runtime_err["message"],
        "指定模型时必须提供 Runtime"
    );

    let _: BotGroupRecord = client
        .call_ok(
            "bots/groups/update",
            json!({
                "group_id": group.id,
                "resident_seat_ids": [bot_a.id, bot_b.id]
            }),
        )
        .await;
    let revoked_err = client
        .call(
            "bots/groups/retry_turn",
            json!({ "group_id": group.id, "operation_id": op_c }),
        )
        .await
        .unwrap_err();
    assert!(
        revoked_err["message"]
            .as_str()
            .is_some_and(|m| m.contains("移出群聊")),
        "{revoked_err:?}"
    );

    std::fs::write(
        home.join("config.toml"),
        "model = \"fixture/m1\"\n\n[bots]\nenabled = false\n",
    )
    .unwrap();
    let disabled_err = client
        .call(
            "bots/groups/retry_turn",
            json!({ "group_id": group.id, "operation_id": op_a }),
        )
        .await
        .unwrap_err();
    assert_eq!(disabled_err["code"].as_i64(), Some(BOTS_DISABLED_CODE));

    client.close().await;
}

#[tokio::test]
async fn bot_groups_retry_failed_ask_reopens_and_delivers_result() {
    let Some(home) = isolated_home_child(
        "TC_BOT_GROUPS_RETRY_ASK_HOME",
        "app_server::bot_groups_tests::bot_groups_retry_failed_ask_reopens_and_delivers_result",
    ) else {
        return;
    };
    tiechui_config::private::create_dir_all(&home).unwrap();

    let (_mock, mut client) = setup_retry_mock_client(
        &home,
        ModelAndBotResponder::new(vec![
            (
                "甲",
                vec![
                    sse_tool_calls(&[(
                        "ask-port",
                        "room_post",
                        json!({ "intent": "ask", "to": "乙", "text": "请确认服务端口" }),
                    )]),
                    sse_chat("已向乙提问，等待答复。"),
                    sse_chat("收到乙受阻通知。"),
                    sse_chat("汇总：乙确认端口为 8443。"),
                ],
            ),
            ("乙", vec![sse_chat("端口确认为 8443")]),
        ]),
    )
    .await;

    let bot_a: BotRecord = client
        .call_ok(
            "bots/create",
            json!({ "name": "甲", "model": "fixture/m1", "permission_mode": "yolo" }),
        )
        .await;
    let bot_b: BotRecord = client
        .call_ok(
            "bots/create",
            json!({ "name": "乙", "model": "fixture/bad", "permission_mode": "yolo" }),
        )
        .await;

    let group: BotGroupRecord = client
        .call_ok(
            "bots/groups/create",
            json!({
                "name": "请求重试验证群",
                "resident_seat_ids": [bot_a.id, bot_b.id],
                "reply_mode": { "kind": "seat", "seat_id": bot_a.id }
            }),
        )
        .await;

    let _: BotGroupSendResult = client
        .call_ok(
            "bots/groups/send",
            json!({
                "group_id": group.id,
                "content": [{ "kind": "text", "text": "核对线上端口" }]
            }),
        )
        .await;
    wait_group_settled(&mut client, &group.id, None).await;

    let after_fail: BotGroupReadResult = client
        .call_ok("bots/groups/read", json!({ "group_id": group.id }))
        .await;
    let req_msg = after_fail
        .messages
        .iter()
        .find(|m| m.intent == Some(tiechui_protocol::app::BotGroupIntent::Ask))
        .expect("expected ask message");
    assert_eq!(
        req_msg.request_view.as_ref().unwrap().status,
        BotGroupRequestStatus::Blocked
    );
    let fail_turn = &req_msg.turns[0];
    assert_eq!(fail_turn.seat_id, bot_b.id);
    assert_eq!(fail_turn.status, BotGroupTurnStatus::Failed);
    assert!(fail_turn.completed_at.is_some());

    let _: BotRecord = client
        .call_ok(
            "bots/update",
            json!({ "bot_id": bot_b.id, "model": "fixture/m1" }),
        )
        .await;

    let retried: BotGroupRetryTurnResult = client
        .call_ok(
            "bots/groups/retry_turn",
            json!({
                "group_id": group.id,
                "operation_id": fail_turn.operation_id
            }),
        )
        .await;
    let reopened = retried.message.request_view.as_ref().unwrap();
    assert_eq!(reopened.status, BotGroupRequestStatus::Open);
    assert!(reopened.result.is_none());

    wait_group_settled(&mut client, &group.id, None).await;

    let after_retry: BotGroupReadResult = client
        .call_ok("bots/groups/read", json!({ "group_id": group.id }))
        .await;
    let updated_req_msg = after_retry
        .messages
        .iter()
        .find(|m| m.id == req_msg.id)
        .unwrap();
    let updated_req = updated_req_msg.request_view.as_ref().unwrap();
    assert_eq!(updated_req.status, BotGroupRequestStatus::Answered);
    assert_eq!(updated_req.result.as_deref(), Some("端口确认为 8443"));
    assert_eq!(
        updated_req_msg.turns[0].status,
        BotGroupTurnStatus::Completed
    );
    assert!(updated_req_msg.turns[0].completed_at.is_some());

    assert!(
        after_retry.messages.iter().any(|m| {
            matches!(&m.notice, Some(BotGroupNotice::PeerResults { request_ids, .. }) if request_ids == std::slice::from_ref(&req_msg.id))
                && m.refs == [updated_req_msg.turns[0].seq.unwrap()]
                && m.text.contains("端口确认为 8443")
                && m.turns.iter().any(|t| {
                    t.seat_id == bot_a.id
                        && t.status == BotGroupTurnStatus::Completed
                        && t.reply.as_deref() == Some("汇总：乙确认端口为 8443。")
                })
        }),
        "expected PeerResults delivery with retried answer: {:?}",
        after_retry.messages
    );

    client.close().await;
}

#[tokio::test]
async fn bot_groups_interrupted_peer_request_without_stop_still_delivers_sibling_result() {
    let Some(home) = isolated_home_child(
        "TC_BOT_GROUPS_INTERRUPTED_SIBLING_HOME",
        "app_server::bot_groups_tests::bot_groups_interrupted_peer_request_without_stop_still_delivers_sibling_result",
    ) else {
        return;
    };
    tiechui_config::private::create_dir_all(&home).unwrap();

    let (_mock, mut client) = setup_retry_mock_client(
        &home,
        ModelAndBotResponder::new(vec![
            (
                "甲",
                vec![
                    sse_tool_calls(&[
                        (
                            "call-ask-b",
                            "room_post",
                            json!({ "intent": "ask", "to": "乙", "text": "核对配置" }),
                        ),
                        (
                            "call-ask-c",
                            "room_post",
                            json!({ "intent": "ask", "to": "丙", "text": "核对日志" }),
                        ),
                    ]),
                    sse_chat("已同时向乙和丙提问。"),
                    sse_chat("已汇总丙的结论与乙的中断状态。"),
                ],
            ),
            (
                "乙",
                vec![sse_tool_calls(&[(
                    "call-b-wait",
                    "bash",
                    json!({ "command": "printf 'check\\n' > check.txt" }),
                )])],
            ),
            ("丙", vec![sse_chat("丙日志正常")]),
        ]),
    )
    .await;

    let bot_a: BotRecord = client
        .call_ok(
            "bots/create",
            json!({ "name": "甲", "model": "fixture/m1", "permission_mode": "yolo" }),
        )
        .await;
    let bot_b: BotRecord = client
        .call_ok(
            "bots/create",
            json!({ "name": "乙", "model": "fixture/m1", "permission_mode": "rules" }),
        )
        .await;
    let bot_c: BotRecord = client
        .call_ok(
            "bots/create",
            json!({ "name": "丙", "model": "fixture/m1", "permission_mode": "yolo" }),
        )
        .await;

    let group: BotGroupRecord = client
        .call_ok(
            "bots/groups/create",
            json!({
                "name": "中断不阻塞同伴投递群",
                "resident_seat_ids": [bot_a.id, bot_b.id, bot_c.id],
                "reply_mode": { "kind": "seat", "seat_id": bot_a.id }
            }),
        )
        .await;

    let _: BotGroupSendResult = client
        .call_ok(
            "bots/groups/send",
            json!({
                "group_id": group.id,
                "content": [{ "kind": "text", "text": "请排查" }]
            }),
        )
        .await;

    let wm_b = wait_waiting_member(&mut client, &group.id, &bot_b.id).await;
    let snap_b: Snapshot = client
        .call_ok("session/open", json!({ "path": wm_b.session_path }))
        .await;
    let turn_id = snap_b
        .events
        .iter()
        .rev()
        .find_map(|ev| match &ev.event {
            tiechui_protocol::EventKind::TurnStarted { turn } => Some(turn.id.clone()),
            _ => None,
        })
        .expect("expected active turn_id for bot_b");
    let _: Value = client
        .call_ok(
            "session/submit",
            json!({
                "thread_id": snap_b.thread_id,
                "op": Op::Interrupt { turn_id }
            }),
        )
        .await;

    wait_group_settled(&mut client, &group.id, None).await;

    let after: BotGroupReadResult = client
        .call_ok("bots/groups/read", json!({ "group_id": group.id }))
        .await;
    let req_b = after
        .messages
        .iter()
        .find(|m| {
            m.intent == Some(tiechui_protocol::app::BotGroupIntent::Ask)
                && m.to.as_deref() == Some(bot_b.id.as_str())
        })
        .expect("expected ask to bot_b");
    assert!(req_b.request_stop.is_none());
    assert_eq!(req_b.turns[0].status, BotGroupTurnStatus::Interrupted);
    let view_b = req_b.request_view.as_ref().expect("view_b");
    assert_eq!(view_b.status, BotGroupRequestStatus::Blocked);
    assert_eq!(view_b.result.as_deref(), Some("回合已中断"));

    let req_c = after
        .messages
        .iter()
        .find(|m| {
            m.intent == Some(tiechui_protocol::app::BotGroupIntent::Ask)
                && m.to.as_deref() == Some(bot_c.id.as_str())
        })
        .expect("expected ask to bot_c");
    assert_eq!(
        req_c.request_view.as_ref().unwrap().status,
        BotGroupRequestStatus::Answered
    );

    assert!(
        after.messages.iter().any(|m| {
            matches!(
                &m.notice,
                Some(BotGroupNotice::PeerResults { seat_id, request_ids, .. })
                    if seat_id == &bot_a.id
                        && request_ids.contains(&req_b.id)
                        && request_ids.contains(&req_c.id)
            ) && m.text.contains("丙日志正常")
                && m.text.contains("回合已中断")
                && m.turns.iter().any(|t| {
                    t.seat_id == bot_a.id
                        && t.status == BotGroupTurnStatus::Completed
                        && t.reply.as_deref() == Some("已汇总丙的结论与乙的中断状态。")
                })
        }),
        "expected PeerResults delivery after sibling interruption: {:?}",
        after.messages
    );

    client.close().await;
}

#[tokio::test]
async fn bot_groups_retry_turn_clears_stopped_through_seq_for_peer_result_delivery() {
    let Some(home) = isolated_home_child(
        "TC_BOT_GROUPS_RETRY_STOP_DELIVER_HOME",
        "app_server::bot_groups_tests::bot_groups_retry_turn_clears_stopped_through_seq_for_peer_result_delivery",
    ) else {
        return;
    };
    tiechui_config::private::create_dir_all(&home).unwrap();

    let (_mock, mut client) = setup_retry_mock_client(
        &home,
        ModelAndBotResponder::new(vec![
            (
                "甲",
                vec![
                    sse_tool_calls(&[(
                        "call-a-wait",
                        "bash",
                        json!({ "command": "printf 'v\\n' > ver.txt" }),
                    )]),
                    sse_tool_calls(&[(
                        "call-ask-b",
                        "room_post",
                        json!({ "intent": "ask", "to": "乙", "text": "确认版本号" }),
                    )]),
                    sse_chat("已向乙提问。"),
                    sse_chat("收到重试结果：v2.3.4。"),
                ],
            ),
            ("乙", vec![sse_chat("版本号是 v2.3.4")]),
        ]),
    )
    .await;

    let bot_a: BotRecord = client
        .call_ok(
            "bots/create",
            json!({ "name": "甲", "model": "fixture/m1", "permission_mode": "rules" }),
        )
        .await;
    let bot_b: BotRecord = client
        .call_ok(
            "bots/create",
            json!({ "name": "乙", "model": "fixture/m1", "permission_mode": "yolo" }),
        )
        .await;

    let group: BotGroupRecord = client
        .call_ok(
            "bots/groups/create",
            json!({
                "name": "停止后重试投递群",
                "resident_seat_ids": [bot_a.id, bot_b.id],
                "reply_mode": { "kind": "seat", "seat_id": bot_a.id }
            }),
        )
        .await;

    let _: BotGroupSendResult = client
        .call_ok(
            "bots/groups/send",
            json!({
                "group_id": group.id,
                "content": [{ "kind": "text", "text": "查一下版本" }]
            }),
        )
        .await;

    let _ = wait_waiting_member(&mut client, &group.id, &bot_a.id).await;
    let stopped_group: BotGroupRecord = client
        .call_ok(
            "bots/groups/stop",
            json!({ "group_id": group.id, "seat_id": bot_a.id }),
        )
        .await;
    wait_group_settled(&mut client, &group.id, None).await;

    assert!(
        stopped_group
            .members
            .iter()
            .find(|m| m.seat_id == bot_a.id)
            .unwrap()
            .stopped_through_seq
            >= 1
    );

    let after_stop: BotGroupReadResult = client
        .call_ok("bots/groups/read", json!({ "group_id": group.id }))
        .await;
    let interrupted_turn = &after_stop.messages[0].turns[0];
    assert_eq!(interrupted_turn.status, BotGroupTurnStatus::Interrupted);

    let _: BotRecord = client
        .call_ok(
            "bots/update",
            json!({ "bot_id": bot_a.id, "permission_mode": "yolo" }),
        )
        .await;

    let retried: BotGroupRetryTurnResult = client
        .call_ok(
            "bots/groups/retry_turn",
            json!({
                "group_id": group.id,
                "operation_id": interrupted_turn.operation_id
            }),
        )
        .await;
    assert_eq!(
        retried
            .group
            .members
            .iter()
            .find(|m| m.seat_id == bot_a.id)
            .unwrap()
            .stopped_through_seq,
        0
    );

    wait_group_settled(&mut client, &group.id, None).await;

    let after_retry: BotGroupReadResult = client
        .call_ok("bots/groups/read", json!({ "group_id": group.id }))
        .await;
    let ask_msg = after_retry
        .messages
        .iter()
        .find(|m| m.intent == Some(tiechui_protocol::app::BotGroupIntent::Ask))
        .expect("expected ask message from retried initiator");
    assert_eq!(
        ask_msg.request_view.as_ref().unwrap().status,
        BotGroupRequestStatus::Answered
    );
    assert!(
        after_retry.messages.iter().any(|m| {
            matches!(
                &m.notice,
                Some(BotGroupNotice::PeerResults { seat_id, request_ids, .. })
                    if seat_id == &bot_a.id && request_ids == std::slice::from_ref(&ask_msg.id)
            ) && m.text.contains("版本号是 v2.3.4")
                && m.turns.iter().any(|t| {
                    t.seat_id == bot_a.id
                        && t.status == BotGroupTurnStatus::Completed
                        && t.reply.as_deref() == Some("收到重试结果：v2.3.4。")
                })
        }),
        "expected PeerResults delivery after retrying stopped initiator: {:?}",
        after_retry.messages
    );

    client.close().await;
}

#[tokio::test]
async fn bot_groups_preview_audience_does_not_block_on_group_mutex() {
    let Some(home) = isolated_home_child(
        "TC_BOT_GROUPS_PREVIEW_LOCKFREE_HOME",
        "app_server::bot_groups_tests::bot_groups_preview_audience_does_not_block_on_group_mutex",
    ) else {
        return;
    };
    tiechui_config::private::create_dir_all(&home).unwrap();

    let server = super::Server::new(home.clone());
    let mut client = TestClient::new(server.clone());

    let bot_a: BotRecord = client
        .call_ok("bots/create", json!({ "name": "开发" }))
        .await;
    let bot_b: BotRecord = client
        .call_ok("bots/create", json!({ "name": "测试" }))
        .await;
    let group: BotGroupRecord = client
        .call_ok(
            "bots/groups/create",
            json!({
                "name": "预览无锁群",
                "resident_seat_ids": [bot_a.id, bot_b.id],
                "reply_mode": { "kind": "seat", "seat_id": bot_a.id }
            }),
        )
        .await;

    let initial: Value = client
        .call_ok(
            "bots/groups/preview_audience",
            json!({ "group_id": group.id, "text": "@测试" }),
        )
        .await;
    assert_eq!(initial["wake"], json!([bot_b.id]));

    let _: BotRecord = client
        .call_ok("bots/update", json!({ "bot_id": bot_b.id, "paused": true }))
        .await;

    let group_mutex = server.bot_groups.group_mutex(&group.id);
    let _held_guard = group_mutex.lock().await;
    let while_locked: Value = tokio::time::timeout(
        Duration::from_secs(2),
        client.call_ok(
            "bots/groups/preview_audience",
            json!({ "group_id": group.id, "text": "@测试" }),
        ),
    )
    .await
    .expect("preview_audience must not block on group_mutex");
    assert_eq!(while_locked["targets"], json!([bot_b.id]));
    assert_eq!(while_locked["paused"], json!([bot_b.id]));
    assert_eq!(while_locked["wake"], json!([]));

    drop(_held_guard);
    client.close().await;
}

#[tokio::test]
async fn bot_groups_delete_thread_removes_member_sessions_and_preserves_main_and_sibling_threads() {
    let Some(home) = isolated_home_child(
        "TC_BOT_GROUPS_DELETE_THREAD_HOME",
        "app_server::bot_groups_tests::bot_groups_delete_thread_removes_member_sessions_and_preserves_main_and_sibling_threads",
    ) else {
        return;
    };
    tiechui_config::private::create_dir_all(&home).unwrap();
    let (_mock, mut client) =
        setup_mock_server_and_client(&home, vec![sse_chat("收到，已记录处理。"); 16]).await;

    let bot_a: BotRecord = client
        .call_ok("bots/create", json!({ "name": "架构师" }))
        .await;
    let bot_b: BotRecord = client
        .call_ok("bots/create", json!({ "name": "安全审计" }))
        .await;
    let group: BotGroupRecord = client
        .call_ok(
            "bots/groups/create",
            json!({
                "name": "子话题清理验证群",
                "resident_seat_ids": [bot_a.id, bot_b.id],
                "reply_mode": { "kind": "all" }
            }),
        )
        .await;

    let _: BotGroupSendResult = client
        .call_ok(
            "bots/groups/send",
            json!({
                "group_id": group.id,
                "content": [{ "kind": "text", "text": "主房间同步背景" }]
            }),
        )
        .await;
    wait_group_settled(&mut client, &group.id, None).await;

    let sub_del: BotGroupCreateThreadResult = client
        .call_ok(
            "bots/groups/create_thread",
            json!({ "group_id": group.id, "title": "待删除子话题" }),
        )
        .await;
    let sub_keep: BotGroupCreateThreadResult = client
        .call_ok(
            "bots/groups/create_thread",
            json!({ "group_id": group.id, "title": "保留子话题" }),
        )
        .await;

    let _: BotGroupSendResult = client
        .call_ok(
            "bots/groups/send",
            json!({
                "group_id": group.id,
                "thread_id": sub_del.thread.id,
                "content": [{ "kind": "text", "text": "排查待删子话题问题" }]
            }),
        )
        .await;
    wait_group_settled(&mut client, &group.id, Some(&sub_del.thread.id)).await;

    let _: BotGroupSendResult = client
        .call_ok(
            "bots/groups/send",
            json!({
                "group_id": group.id,
                "thread_id": sub_keep.thread.id,
                "content": [{ "kind": "text", "text": "保留子话题持续跟进" }]
            }),
        )
        .await;
    wait_group_settled(&mut client, &group.id, Some(&sub_keep.thread.id)).await;

    let opened_seat: BotGroupOpenSeatResult = client
        .call_ok(
            "bots/groups/open_seat",
            json!({
                "group_id": group.id,
                "thread_id": sub_del.thread.id,
                "kind": "fork",
                "from_seat_id": bot_a.id,
                "brief": "子话题专项核验"
            }),
        )
        .await;
    wait_group_settled(&mut client, &group.id, Some(&sub_del.thread.id)).await;
    let derived_seat_id = opened_seat.seat_ids[0].clone();
    let derived_seat = opened_seat
        .group
        .threads
        .iter()
        .find(|t| t.id == sub_del.thread.id)
        .unwrap()
        .members
        .iter()
        .find(|m| m.seat_id == derived_seat_id)
        .unwrap()
        .clone();
    let derived_session_path = std::path::PathBuf::from(&derived_seat.session_path);
    assert!(derived_session_path.is_file());

    let after_seat: BotGroupReadResult = client
        .call_ok(
            "bots/groups/read",
            json!({
                "group_id": group.id,
                "thread_id": sub_del.thread.id
            }),
        )
        .await;
    let del_thread_before = after_seat
        .group
        .threads
        .iter()
        .find(|t| t.id == sub_del.thread.id)
        .unwrap();
    assert!(
        del_thread_before
            .former_session_ids
            .contains(&derived_seat.session_id),
        "auto-released derived seat should be tracked in former_session_ids: {del_thread_before:?}"
    );

    let main_paths: Vec<std::path::PathBuf> = group
        .members
        .iter()
        .map(|m| std::path::PathBuf::from(&m.session_path))
        .collect();
    let del_member_paths: Vec<std::path::PathBuf> = sub_del
        .thread
        .members
        .iter()
        .map(|m| std::path::PathBuf::from(&m.session_path))
        .collect();
    let keep_member_paths: Vec<std::path::PathBuf> = sub_keep
        .thread
        .members
        .iter()
        .map(|m| std::path::PathBuf::from(&m.session_path))
        .collect();

    let visuals_dir = del_member_paths[0].with_extension("");
    let visuals_pages = visuals_dir.join("visuals");
    tiechui_config::private::create_dir_all(&visuals_pages).unwrap();
    std::fs::write(visuals_pages.join("card.html"), "<p>demo</p>").unwrap();
    set_mode_0600(&visuals_pages.join("card.html"));

    for p in main_paths
        .iter()
        .chain(del_member_paths.iter())
        .chain(keep_member_paths.iter())
    {
        assert!(p.is_file(), "missing session file {}", p.display());
        assert!(
            p.with_extension("meta.json").is_file(),
            "missing meta file for {}",
            p.display()
        );
    }

    client.drain_notices();
    let updated: BotGroupRecord = client
        .call_ok(
            "bots/groups/delete_thread",
            json!({ "group_id": group.id, "thread_id": sub_del.thread.id }),
        )
        .await;
    client.wait_sessions_changed().await;

    assert!(updated.threads.iter().all(|t| t.id != sub_del.thread.id));
    assert!(updated.threads.iter().any(|t| t.id == sub_keep.thread.id));
    assert!(
        !group
            .path
            .join(format!("thread-{}.jsonl", sub_del.thread.id))
            .exists()
    );

    for p in del_member_paths
        .iter()
        .chain(std::iter::once(&derived_session_path))
    {
        assert!(
            !p.exists(),
            "deleted thread session file must be removed: {}",
            p.display()
        );
        assert!(
            !p.with_extension("meta.json").exists(),
            "deleted thread session meta file must be removed: {}",
            p.with_extension("meta.json").display()
        );
    }
    assert!(
        !visuals_dir.exists(),
        "deleted thread session visuals dir must be removed: {}",
        visuals_dir.display()
    );

    for bot in [&bot_a, &bot_b] {
        for archived in [false, true] {
            let listed: Vec<SessionSummary> = client
                .call_ok(
                    "session/list",
                    json!({ "cwd": bot.path, "archived": archived }),
                )
                .await;
            assert!(
                listed.is_empty(),
                "deleted thread sessions leaked into session/list for {} (archived={archived}): {listed:?}",
                bot.name
            );
        }
    }

    let (all_persisted, _) = tiechui_session::summaries_without_text(
        &home,
        None,
        &tokio_util::sync::CancellationToken::new(),
    )
    .unwrap();
    let deleted_ids: Vec<_> = sub_del
        .thread
        .members
        .iter()
        .map(|m| m.session_id.0.as_str())
        .chain(std::iter::once(derived_seat.session_id.0.as_str()))
        .collect();
    assert!(
        all_persisted
            .iter()
            .all(|s| !deleted_ids.contains(&s.header.id.as_str())),
        "deleted thread session remained under sessions/: {all_persisted:?}"
    );

    for p in main_paths.iter().chain(keep_member_paths.iter()) {
        assert!(
            p.is_file(),
            "main or sibling thread session must remain intact: {}",
            p.display()
        );
        assert!(
            p.with_extension("meta.json").is_file(),
            "main or sibling thread meta must remain intact: {}",
            p.with_extension("meta.json").display()
        );
    }

    let _: BotGroupSendResult = client
        .call_ok(
            "bots/groups/send",
            json!({
                "group_id": group.id,
                "content": [{ "kind": "text", "text": "主房间继续推进" }]
            }),
        )
        .await;
    wait_group_settled(&mut client, &group.id, None).await;

    let _: BotGroupSendResult = client
        .call_ok(
            "bots/groups/send",
            json!({
                "group_id": group.id,
                "thread_id": sub_keep.thread.id,
                "content": [{ "kind": "text", "text": "保留子话题继续推进" }]
            }),
        )
        .await;
    wait_group_settled(&mut client, &group.id, Some(&sub_keep.thread.id)).await;

    set_mode_0600(&home.join("providers.toml"));
    assert_doctor_ok(&home).await;
    client.close().await;
}

#[tokio::test]
async fn bot_groups_delete_thread_tolerates_already_missing_session_file() {
    let Some(home) = isolated_home_child(
        "TC_BOT_GROUPS_DELETE_THREAD_MISSING_HOME",
        "app_server::bot_groups_tests::bot_groups_delete_thread_tolerates_already_missing_session_file",
    ) else {
        return;
    };
    tiechui_config::private::create_dir_all(&home).unwrap();
    let server = super::Server::new(home.clone());
    let mut client = TestClient::new(server);

    let bot_a: BotRecord = client
        .call_ok("bots/create", json!({ "name": "前端" }))
        .await;
    let bot_b: BotRecord = client
        .call_ok("bots/create", json!({ "name": "后端" }))
        .await;
    let group: BotGroupRecord = client
        .call_ok(
            "bots/groups/create",
            json!({
                "name": "容错删话题群",
                "resident_seat_ids": [bot_a.id, bot_b.id]
            }),
        )
        .await;
    let sub: BotGroupCreateThreadResult = client
        .call_ok(
            "bots/groups/create_thread",
            json!({ "group_id": group.id, "title": "半缺失话题" }),
        )
        .await;

    let missing_path = std::path::PathBuf::from(&sub.thread.members[0].session_path);
    let intact_path = std::path::PathBuf::from(&sub.thread.members[1].session_path);
    std::fs::remove_file(&missing_path).unwrap();
    assert!(missing_path.with_extension("meta.json").is_file());
    assert!(intact_path.is_file());

    let updated: BotGroupRecord = client
        .call_ok(
            "bots/groups/delete_thread",
            json!({ "group_id": group.id, "thread_id": sub.thread.id }),
        )
        .await;
    assert!(updated.threads.is_empty());
    assert!(!missing_path.with_extension("meta.json").exists());
    assert!(!intact_path.exists());
    assert!(!intact_path.with_extension("meta.json").exists());

    for bot in [&bot_a, &bot_b] {
        let listed: Vec<SessionSummary> = client
            .call_ok("session/list", json!({ "cwd": bot.path }))
            .await;
        assert!(listed.is_empty(), "{listed:?}");
    }
    client.close().await;
}

#[cfg(feature = "fake-runtime")]
#[tokio::test]
async fn group_open_seat_fork_joins_concurrent_viewer_open() {
    use std::task::Poll;

    use super::multi_client_tests::fake_lifecycle_harness::{
        advance_blocking_polls, fake_home_child, poll_blocking_until, poll_once, server_with_fakes,
    };

    let Some((home, _work)) = fake_home_child(
        "TC_GROUP_FORK_VIEWER_RACE_HOME",
        "app_server::bot_groups_tests::group_open_seat_fork_joins_concurrent_viewer_open",
    ) else {
        return;
    };
    let server = server_with_fakes(home);
    let mut c1 = TestClient::new(server.clone());
    let mut c2 = TestClient::new(server.clone());

    let dev: BotRecord = c1
        .call_ok(
            "bots/create",
            json!({ "name": "开发", "runtime": "fake", "model": "fake-model" }),
        )
        .await;
    let qa: BotRecord = c1
        .call_ok(
            "bots/create",
            json!({ "name": "测试", "runtime": "fake", "model": "fake-model" }),
        )
        .await;
    let group: BotGroupRecord = c1
        .call_ok(
            "bots/groups/create",
            json!({ "name": "评审", "resident_seat_ids": [dev.id, qa.id] }),
        )
        .await;
    let dev_member = group.members.iter().find(|m| m.seat_id == dev.id).unwrap();
    let dev_path = dev_member.session_path.clone();

    let (viewer_res, fork_res) = {
        let viewer_fut = c1.call("session/open", json!({ "path": dev_path }));
        let fork_fut = c2.call(
            "bots/groups/open_seat",
            json!({
                "group_id": group.id,
                "kind": "fork",
                "from_seat_id": dev.id,
                "brief": "核查并发打开"
            }),
        );
        tokio::pin!(viewer_fut);
        tokio::pin!(fork_fut);

        let mut viewer_done = advance_blocking_polls(&mut viewer_fut, 2);
        let mut fork_done = poll_blocking_until(&mut fork_fut, || {
            super::lock(&server.opening).values().any(|w| !w.is_empty())
        });
        while viewer_done.is_none() || fork_done.is_none() {
            if viewer_done.is_none()
                && let Poll::Ready(res) = poll_once(&mut viewer_fut).await
            {
                viewer_done = Some(res);
            }
            if fork_done.is_none()
                && let Poll::Ready(res) = poll_once(&mut fork_fut).await
            {
                fork_done = Some(res);
            }
            tokio::task::yield_now().await;
        }
        (viewer_done.unwrap(), fork_done.unwrap())
    };

    viewer_res.expect("viewer session/open should succeed");
    let opened: BotGroupOpenSeatResult = serde_json::from_value(
        fork_res.expect("bots/groups/open_seat must join concurrent viewer open"),
    )
    .unwrap();
    assert_eq!(opened.seat_ids.len(), 1);

    c2.disconnect();
    c1.close().await;
}

#[tokio::test]
async fn bot_groups_member_stop_late_report_marks_blocked_and_late() {
    let Some(home) = isolated_home_child(
        "TC_BOT_GROUPS_MEMBER_STOP_LATE_REPORT_HOME",
        "app_server::bot_groups_tests::bot_groups_member_stop_late_report_marks_blocked_and_late",
    ) else {
        return;
    };
    tiechui_config::private::create_dir_all(&home).unwrap();

    let (_mock, mut client) = setup_retry_mock_client(
        &home,
        ModelAndBotResponder::new(vec![
            (
                "甲",
                vec![
                    sse_tool_calls(&[(
                        "handoff-b",
                        "room_post",
                        json!({ "intent": "handoff", "to": "乙", "text": "实现功能" }),
                    )]),
                    sse_chat("已交办给乙"),
                    sse_chat("收到乙已停止"),
                ],
            ),
            (
                "乙",
                vec![
                    sse_tool_calls(&[(
                        "wait-b",
                        "bash",
                        json!({ "command": "printf 'x\\n' > x.txt" }),
                    )]),
                    sse_tool_calls(&[(
                        "late-b",
                        "room_post",
                        json!({ "intent": "done", "refs": [2], "text": "单停后迟到回报" }),
                    )]),
                    sse_chat("迟到汇报完成"),
                ],
            ),
        ]),
    )
    .await;

    let bot_a: BotRecord = client
        .call_ok(
            "bots/create",
            json!({ "name": "甲", "model": "fixture/m1", "permission_mode": "yolo" }),
        )
        .await;
    let bot_b: BotRecord = client
        .call_ok(
            "bots/create",
            json!({ "name": "乙", "model": "fixture/m1", "permission_mode": "rules" }),
        )
        .await;
    let group: BotGroupRecord = client
        .call_ok(
            "bots/groups/create",
            json!({
                "name": "单停迟到回报群",
                "resident_seat_ids": [bot_a.id, bot_b.id],
                "reply_mode": { "kind": "seat", "seat_id": bot_a.id }
            }),
        )
        .await;

    let _: BotGroupSendResult = client
        .call_ok(
            "bots/groups/send",
            json!({
                "group_id": group.id,
                "content": [{ "kind": "text", "text": "开始任务" }]
            }),
        )
        .await;
    let _ = wait_waiting_member(&mut client, &group.id, &bot_b.id).await;

    let _: BotGroupRecord = client
        .call_ok(
            "bots/groups/stop",
            json!({ "group_id": group.id, "seat_id": bot_b.id }),
        )
        .await;
    wait_group_settled(&mut client, &group.id, None).await;

    let after_stop: BotGroupReadResult = client
        .call_ok("bots/groups/read", json!({ "group_id": group.id }))
        .await;
    let handoff = after_stop
        .messages
        .iter()
        .find(|m| m.intent == Some(BotGroupIntent::Handoff))
        .unwrap();
    assert_eq!(handoff.seq, 2);
    assert_eq!(
        handoff.request_view,
        Some(BotGroupRequestView {
            status: BotGroupRequestStatus::Blocked,
            result: Some("已被用户停止".into()),
            late: false,
        })
    );

    let _: BotRecord = client
        .call_ok(
            "bots/update",
            json!({ "bot_id": bot_b.id, "permission_mode": "yolo" }),
        )
        .await;
    let _: BotGroupSendResult = client
        .call_ok(
            "bots/groups/send",
            json!({
                "group_id": group.id,
                "content": [{ "kind": "text", "text": "@乙 补充汇报" }]
            }),
        )
        .await;
    wait_group_settled(&mut client, &group.id, None).await;

    let after_late: BotGroupReadResult = client
        .call_ok("bots/groups/read", json!({ "group_id": group.id }))
        .await;
    let updated = after_late
        .messages
        .iter()
        .find(|m| m.id == handoff.id)
        .unwrap();
    assert_eq!(
        updated.request_view,
        Some(BotGroupRequestView {
            status: BotGroupRequestStatus::Blocked,
            result: Some("单停后迟到回报".into()),
            late: true,
        })
    );

    client.close().await;
}

#[tokio::test]
async fn bot_groups_member_stop_keeps_peer_request_open_and_budget_paused() {
    let Some(home) = isolated_home_child(
        "TC_BOT_GROUPS_MEMBER_STOP_PEER_BUDGET_HOME",
        "app_server::bot_groups_tests::bot_groups_member_stop_keeps_peer_request_open_and_budget_paused",
    ) else {
        return;
    };
    tiechui_config::private::create_dir_all(&home).unwrap();

    let mut replies_a = vec![sse_chat("@乙 接力"); 9];
    replies_a.push(sse_tool_calls(&[
        (
            "handoff-b",
            "room_post",
            json!({ "intent": "handoff", "to": "乙", "text": "交办给乙" }),
        ),
        (
            "ask-c",
            "room_post",
            json!({ "intent": "ask", "to": "丙", "text": "提问给丙" }),
        ),
    ]));
    replies_a.push(sse_chat("已派发给乙和丙"));

    let mut replies_b = vec![sse_chat("@甲 接力"); 8];
    replies_b.push(sse_tool_calls(&[(
        "wait-b",
        "bash",
        json!({ "command": "printf 'b\\n' > b.txt" }),
    )]));

    let (_mock, mut client) = setup_retry_mock_client(
        &home,
        ModelAndBotResponder::new(vec![
            ("甲", replies_a),
            ("乙", replies_b),
            (
                "丙",
                vec![sse_tool_calls(&[(
                    "wait-c",
                    "bash",
                    json!({ "command": "printf 'c\\n' > c.txt" }),
                )])],
            ),
        ]),
    )
    .await;

    let bot_a: BotRecord = client
        .call_ok(
            "bots/create",
            json!({ "name": "甲", "model": "fixture/m1", "permission_mode": "yolo" }),
        )
        .await;
    let bot_b: BotRecord = client
        .call_ok(
            "bots/create",
            json!({ "name": "乙", "model": "fixture/m1", "permission_mode": "yolo" }),
        )
        .await;
    let bot_c: BotRecord = client
        .call_ok(
            "bots/create",
            json!({ "name": "丙", "model": "fixture/m1", "permission_mode": "rules" }),
        )
        .await;
    let group: BotGroupRecord = client
        .call_ok(
            "bots/groups/create",
            json!({
                "name": "单停保活校验群",
                "resident_seat_ids": [bot_a.id, bot_b.id, bot_c.id],
                "reply_mode": { "kind": "mentions" }
            }),
        )
        .await;

    let _: BotGroupSendResult = client
        .call_ok(
            "bots/groups/send",
            json!({
                "group_id": group.id,
                "content": [{ "kind": "text", "text": "@甲 开始接力" }]
            }),
        )
        .await;
    wait_group_settled(&mut client, &group.id, None).await;

    let _: BotRecord = client
        .call_ok(
            "bots/update",
            json!({ "bot_id": bot_b.id, "permission_mode": "rules" }),
        )
        .await;
    let _: BotGroupSendResult = client
        .call_ok(
            "bots/groups/send",
            json!({
                "group_id": group.id,
                "content": [{ "kind": "text", "text": "@甲 派发任务" }]
            }),
        )
        .await;
    let _ = wait_waiting_member(&mut client, &group.id, &bot_b.id).await;
    let _ = wait_waiting_member(&mut client, &group.id, &bot_c.id).await;

    let _: BotGroupRecord = client
        .call_ok(
            "bots/groups/stop",
            json!({ "group_id": group.id, "seat_id": bot_b.id }),
        )
        .await;

    let after: BotGroupReadResult = client
        .call_ok("bots/groups/read", json!({ "group_id": group.id }))
        .await;
    let req_b = after
        .messages
        .iter()
        .find(|m| m.intent == Some(BotGroupIntent::Handoff))
        .unwrap();
    let req_c = after
        .messages
        .iter()
        .find(|m| m.intent == Some(BotGroupIntent::Ask))
        .unwrap();
    let pause_msg = after
        .messages
        .iter()
        .find(|m| matches!(m.notice, Some(BotGroupNotice::BudgetPaused { .. })))
        .unwrap();

    assert_eq!(
        req_b.request_view,
        Some(BotGroupRequestView {
            status: BotGroupRequestStatus::Blocked,
            result: Some("已被用户停止".into()),
            late: false,
        })
    );
    assert!(matches!(
        req_b.request_stop,
        Some(BotGroupRequestStop::Member { .. })
    ));
    assert_eq!(req_b.turns[0].status, BotGroupTurnStatus::Interrupted);
    assert_eq!(
        req_c.request_view,
        Some(BotGroupRequestView {
            status: BotGroupRequestStatus::Open,
            result: None,
            late: false,
        })
    );
    assert_eq!(req_c.request_stop, None);
    assert_eq!(
        pause_msg.notice,
        Some(BotGroupNotice::BudgetPaused {
            limit: 16,
            state: BotGroupBudgetState::Paused,
        })
    );

    client.close().await;
}
