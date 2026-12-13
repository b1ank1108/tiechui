#![allow(clippy::unwrap_used)]

use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;

use serde_json::{Value, json};
use tiechui_protocol::app::{
    BOTS_DISABLED_CODE, BotGroupCreateThreadResult, BotGroupDeleteResult, BotGroupEvent,
    BotGroupEventKind, BotGroupItemEvent, BotGroupItemEventKind, BotGroupMember, BotGroupNotice,
    BotGroupPeerRequestStatus, BotGroupReadResult, BotGroupRecord, BotGroupReplyMode,
    BotGroupRetryTurnResult, BotGroupSendResult, BotGroupTurnStatus, BotRecord, LiveState,
    SessionSummary, Snapshot,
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
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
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

async fn item_group(client: &mut TestClient) -> (BotRecord, Snapshot, BotGroupRecord) {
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
    let bot = &bots[1];
    let main: Snapshot = client
        .call_ok("session/open", json!({"cwd": bot.path}))
        .await;
    let bot = client
        .call_ok(
            "bots/update",
            json!({
                "bot_id": bot.id, "chat_session_id": main.thread_id
            }),
        )
        .await;
    let group: BotGroupRecord = client
        .call_ok(
            "bots/groups/create",
            json!({
                "name": "发布群", "member_bot_ids": [bots[0].id, bots[1].id, bots[2].id]
            }),
        )
        .await;
    let sub: BotGroupCreateThreadResult = client
        .call_ok(
            "bots/groups/create_thread",
            json!({"group_id": group.id, "title": "发布检查"}),
        )
        .await;
    (bot, main, sub.group)
}

async fn create_room_item(client: &mut TestClient, member: &BotGroupMember) -> Value {
    let detail: Value = client.call_ok("bots/items/create", json!({
        "bot_id": member.bot_id, "chat_session_id": member.session_id,
        "title": "灰度发布", "status": "needs_you",
        "question": {"questions": [{"prompt": "首轮流量", "options": [{"label":"5%"},{"label":"20%"}]}]}
    })).await;
    detail["item"].clone()
}

async fn comment_item(client: &mut TestClient, item: &Value, text: &str) {
    let _: Value = client
        .call_ok(
            "bots/items/comment",
            json!({
                "bot_id": item["bot_id"], "item_id": item["id"], "text": text, "plain": true
            }),
        )
        .await;
}

#[tokio::test]
async fn bot_items_group_origin_native_and_owner_creation() {
    let Some(home) = isolated_home_child(
        "TC_GROUP_ORIGIN_HOME",
        "app_server::bot_groups_tests::bot_items_group_origin_native_and_owner_creation",
    ) else {
        return;
    };
    let add = || sse_tool_calls(&[("add", "bot_item_add", json!({"title": "验收"}))]);
    let (_mock, mut client) = setup_mock_server_and_client(
        &home,
        vec![add(), sse_chat("已记录"), add(), sse_chat("已记录")],
    )
    .await;
    let (bot, main, group) = item_group(&mut client).await;
    let thread = &group.threads[0];
    for (tid, member) in [
        (None, &group.members[1]),
        (Some(&thread.id), &thread.members[1]),
    ] {
        let _: Value = client
            .call_ok(
                "bots/groups/send",
                json!({
                    "group_id": group.id, "thread_id": tid,
                    "content": [{"kind": "text", "text": "@测试 新建事项"}]
                }),
            )
            .await;
        wait_group_settled(&mut client, &group.id, tid.map(String::as_str)).await;
        let notice = client
            .wait_matching("bots/items_changed", |msg| {
                (msg["method"] == "bots/items_changed").then(|| msg["params"]["items"].clone())
            })
            .await;
        let item = notice
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["chat_session_id"] == member.session_id.0)
            .unwrap();
        assert_eq!(item["group_origin"]["group_id"], group.id);
        assert_eq!(item["group_origin"]["thread_id"], json!(tid));
        let created = create_room_item(&mut client, member).await;
        assert_eq!(created["group_origin"], item["group_origin"]);
        client.drain_notices();
    }
    for session in [&main.thread_id, &thread.members[0].session_id] {
        let detail: Value = client
            .call_ok(
                "bots/items/create",
                json!({
                    "bot_id": bot.id, "title": "私聊事项", "chat_session_id": session,
                    "group_origin": {"group_id": group.id, "thread_id": thread.id}
                }),
            )
            .await;
        assert!(detail["item"].get("group_origin").is_none());
    }
    client.close().await;
}

#[tokio::test]
async fn bot_items_group_answer_after_restart_and_live_comment() {
    let Some(home) = isolated_home_child(
        "TC_GROUP_ANSWER_HOME",
        "app_server::bot_groups_tests::bot_items_group_answer_after_restart_and_live_comment",
    ) else {
        return;
    };
    let (mock, mut client) = setup_mock_server_and_client(
        &home,
        vec![
            sse_chat("按 5% 发布"),
            sse_chat("[[SILENT]]"),
            sse_chat("请 @开发 跟进"),
            sse_chat("NO_REPLY"),
        ],
    )
    .await;
    let (bot, main, group) = item_group(&mut client).await;
    let thread = &group.threads[0];
    let member = &thread.members[1];
    let item = create_room_item(&mut client, member).await;
    client.close().await;
    let before = std::fs::read(&main.path).unwrap();
    let mut client = TestClient::new(super::Server::new(home));
    let room = json!({"group_id": group.id, "thread_id": thread.id});
    let answered: Value = client
        .call_ok(
            "bots/items/comment",
            json!({
                "bot_id": bot.id, "item_id": item["id"], "text": "",
                "question_event_id": item["question"]["event_id"],
                "answers": [{"prompt": "首轮流量", "selected": ["5%"]}]
            }),
        )
        .await;
    assert_eq!(answered["item"]["status"], "working");
    wait_group_settled(&mut client, &group.id, Some(&thread.id)).await;
    let read: Value = client.call_ok("bots/groups/read", room.clone()).await;
    assert_eq!(read["messages"].as_array().unwrap().len(), 1);
    assert_eq!(answered["item"]["group_origin"], room);
    let msg = &read["messages"][0];
    assert_eq!(msg["author"], json!({"kind": "user"}));
    assert_eq!(
        msg["item_event"],
        json!({
            "bot_id": bot.id, "item_id": item["id"], "number": 1, "kind": "answer"
        })
    );
    assert_eq!(msg["turns"].as_array().unwrap().len(), 1);
    assert_eq!(msg["turns"][0]["session_id"], member.session_id.0);
    assert_eq!(msg["turns"][0]["reply"], "按 5% 发布");
    let prompt = last_user_message_text(&mock.received_requests().await.unwrap()[0]);
    assert!(prompt.contains("发布群 / 发布检查"), "{prompt}");
    let (_, instruction) = prompt.rsplit_once("</quoted_room_history>\n\n").unwrap();
    assert_eq!(instruction, msg["text"]);
    assert_eq!(prompt.matches("首轮流量：5%").count(), 1);
    assert!(!extract_quoted_history_block(&prompt).contains("首轮流量"));

    comment_item(&mut client, &item, "记录 @all @开发 @测试 这些字样").await;
    wait_group_settled(&mut client, &group.id, Some(&thread.id)).await;
    let _: Value = client
        .call_ok(
            "bots/items/update",
            json!({
                "bot_id": bot.id, "item_id": item["id"], "status": "done"
            }),
        )
        .await;
    wait_group_settled(&mut client, &group.id, Some(&thread.id)).await;
    let read: BotGroupReadResult = client.call_ok("bots/groups/read", room).await;
    assert_eq!(read.messages.len(), 4);
    let comment = &read.messages[1];
    assert_eq!(
        comment.item_event.as_ref().unwrap().kind,
        BotGroupItemEventKind::Comment
    );
    assert!(comment.mention_spans.is_empty());
    assert_eq!(comment.turns.len(), 1);
    assert_eq!(comment.turns[0].session_id, member.session_id);
    assert_eq!(comment.turns[0].status, BotGroupTurnStatus::Silent);
    let status = &read.messages[2];
    assert_eq!(
        status.item_event.as_ref().unwrap().kind,
        BotGroupItemEventKind::Status
    );
    assert_eq!(
        status.turns[0].handed_off,
        [group.members[0].bot_id.clone()]
    );
    assert_eq!(read.messages[3].turns[0].status, BotGroupTurnStatus::Silent);
    assert_eq!(mock.received_requests().await.unwrap().len(), 4);
    let root: BotGroupReadResult = client
        .call_ok("bots/groups/read", json!({"group_id": group.id}))
        .await;
    assert!(root.messages.is_empty());
    client.close().await;
    assert_eq!(std::fs::read(main.path).unwrap(), before);
}

#[tokio::test]
async fn bot_items_group_removed_destinations_fall_back_with_notice() {
    let Some(home) = isolated_home_child(
        "TC_GROUP_FALLBACK_HOME",
        "app_server::bot_groups_tests::bot_items_group_removed_destinations_fall_back_with_notice",
    ) else {
        return;
    };
    let (mock, mut client) = setup_mock_server_and_client(
        &home,
        vec![
            sse_chat("收到"),
            sse_chat("收到"),
            sse_chat("回到群聊"),
            sse_chat("收到"),
        ],
    )
    .await;
    let (_, main, group) = item_group(&mut client).await;
    let thread = &group.threads[0];
    let sub_item = create_room_item(&mut client, &thread.members[1]).await;
    let root_item = create_room_item(&mut client, &group.members[1]).await;
    let _: Value = client
        .call_ok(
            "bots/groups/delete_thread",
            json!({
                "group_id": group.id, "thread_id": thread.id
            }),
        )
        .await;
    let _: Value = client
        .call_ok(
            "bots/items/comment",
            json!({
                "bot_id": sub_item["bot_id"], "item_id": sub_item["id"],
                "question_event_id": sub_item["question"]["event_id"], "text": "话题删除后"
            }),
        )
        .await;
    client.wait_turn_completed(&main.thread_id).await;
    let _: Value = client.call_ok("bots/groups/update", json!({
        "group_id": group.id, "member_bot_ids": [group.members[0].bot_id, group.members[2].bot_id]
    })).await;
    comment_item(&mut client, &root_item, "成员移出后").await;
    client.wait_turn_completed(&main.thread_id).await;
    let restored: BotGroupRecord = client.call_ok("bots/groups/update", json!({
        "group_id": group.id, "member_bot_ids": group.members.iter().map(|m| &m.bot_id).collect::<Vec<_>>()
    })).await;
    assert_ne!(restored.members[1].session_id, group.members[1].session_id);
    comment_item(&mut client, &root_item, "重新加入后").await;
    wait_group_settled(&mut client, &group.id, None).await;
    let read: BotGroupReadResult = client
        .call_ok("bots/groups/read", json!({"group_id": group.id}))
        .await;
    assert_eq!(read.messages.len(), 1);
    let turn = &read.messages[0].turns[0];
    assert_eq!(turn.session_id, restored.members[1].session_id);
    assert_eq!(turn.reply.as_deref(), Some("回到群聊"));
    let _: Value = client
        .call_ok("bots/groups/delete", json!({"group_id": group.id}))
        .await;
    comment_item(&mut client, &root_item, "群聊删除后").await;
    client.wait_turn_completed(&main.thread_id).await;
    let requests = mock.received_requests().await.unwrap();
    assert_eq!(requests.len(), 4);
    for (index, text) in [(0, "话题删除后"), (1, "成员移出后"), (3, "群聊删除后")] {
        let request = &requests[index];
        let prompt = last_user_message_text(request);
        assert!(
            prompt.starts_with("[原群聊话题已删除或成员已移出，通知已回退至主对话]\n[事项"),
            "{prompt}"
        );
        assert!(prompt.contains(text));
    }
    client.close().await;
}

#[tokio::test]
async fn bot_items_group_foreign_session_never_receives_direct_input_but_live_chat_does() {
    let Some(home) = isolated_home_child(
        "TC_GROUP_NON_MEMBER_HOME",
        "app_server::bot_groups_tests::bot_items_group_foreign_session_never_receives_direct_input_but_live_chat_does",
    ) else {
        return;
    };
    let (mock, mut client) =
        setup_mock_server_and_client(&home, vec![sse_chat("收到"), sse_chat("收到")]).await;
    let (bot, main, group) = item_group(&mut client).await;
    let extra: Snapshot = client
        .call_ok("session/open", json!({"cwd": bot.path}))
        .await;
    let peer: Snapshot = client
        .call_ok(
            "session/open",
            json!({"path": group.members[0].session_path}),
        )
        .await;
    for (origin, target) in [
        (&extra.thread_id, &extra.thread_id),
        (&peer.thread_id, &main.thread_id),
    ] {
        let detail: Value = client
            .call_ok(
                "bots/items/create",
                json!({
                    "bot_id": bot.id, "chat_session_id": origin, "title": "私聊跟进"
                }),
            )
            .await;
        assert!(detail["item"].get("group_origin").is_none());
        comment_item(&mut client, &detail["item"], "普通评论").await;
        client.wait_turn_completed(target).await;
    }
    let requests = mock.received_requests().await.unwrap();
    assert_eq!(requests.len(), 2);
    for request in requests {
        assert!(last_user_message_text(&request).starts_with("[事项 #"));
    }
    client.close().await;
}

#[tokio::test]
async fn bot_items_group_legacy_live_session_uses_room_and_paused_skips_wake() {
    let Some(home) = isolated_home_child(
        "TC_GROUP_LEGACY_HOME",
        "app_server::bot_groups_tests::bot_items_group_legacy_live_session_uses_room_and_paused_skips_wake",
    ) else {
        return;
    };
    let (mock, mut client) = setup_mock_server_and_client(&home, vec![sse_chat("已处理")]).await;
    let (bot, main, group) = item_group(&mut client).await;
    let member = &group.members[1];
    let item = create_room_item(&mut client, member).await;
    let path = bot.path.join("items.json");
    let mut disk: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    disk["items"][0]
        .as_object_mut()
        .unwrap()
        .remove("group_origin");
    std::fs::write(path, serde_json::to_vec(&disk).unwrap()).unwrap();
    let _: Snapshot = client
        .call_ok("session/open", json!({"path": member.session_path}))
        .await;
    let before = std::fs::read(&main.path).unwrap();
    comment_item(&mut client, &item, "旧事项跟进").await;
    client.wait_turn_completed(&member.session_id).await;
    wait_group_settled(&mut client, &group.id, None).await;
    let _: Value = client
        .call_ok("bots/update", json!({"bot_id": bot.id, "paused": true}))
        .await;
    comment_item(&mut client, &item, "暂停时不唤醒").await;
    let _: Value = client
        .call_ok("bots/update", json!({"bot_id": bot.id, "paused": false}))
        .await;
    let _: Value = client
        .call_ok(
            "config/update",
            json!({"key": "bots.enabled", "value": false}),
        )
        .await;
    let error = client
        .call(
            "bots/items/comment",
            json!({
                "bot_id": bot.id, "item_id": item["id"], "text": "主机已停用", "plain": true
            }),
        )
        .await
        .unwrap_err();
    assert_eq!(error["code"], tiechui_protocol::app::BOTS_DISABLED_CODE);
    let read: BotGroupReadResult = client
        .call_ok("bots/groups/read", json!({"group_id": group.id}))
        .await;
    assert_eq!(read.messages.len(), 1);
    assert_eq!(read.messages[0].turns.len(), 1);
    assert_eq!(read.messages[0].turns[0].session_id, member.session_id);
    assert_eq!(read.messages[0].turns[0].reply.as_deref(), Some("已处理"));
    let requests = mock.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    assert!(last_user_message_text(&requests[0]).contains("<quoted_room_history>"));
    assert_eq!(std::fs::read(main.path).unwrap(), before);
    client.close().await;
}

#[tokio::test]
async fn bot_items_group_member_live_and_stop_queued_wake() {
    let Some(home) = isolated_home_child(
        "TC_GROUP_STOP_HOME",
        "app_server::bot_groups_tests::bot_items_group_member_live_and_stop_queued_wake",
    ) else {
        return;
    };
    let (mock, mut client) = setup_mock_server_and_client(
        &home,
        vec![sse_tool_calls(&[(
            "review",
            "bash",
            json!({"command": "echo SHOULD_NOT_ARRIVE > review.txt"}),
        )])],
    )
    .await;
    let (bot, _, group) = item_group(&mut client).await;
    let _: Value = client
        .call_ok("trust", json!({"cwd": bot.path, "allow": true}))
        .await;
    let thread = &group.threads[0];
    let room = json!({"group_id": group.id, "thread_id": thread.id});
    let item = create_room_item(&mut client, &thread.members[1]).await;
    client.drain_notices();
    comment_item(&mut client, &item, "等待审批").await;
    let read: Value = client.call_ok("bots/groups/read", room.clone()).await;
    assert_eq!(read["messages"].as_array().unwrap().len(), 1);
    let event = client
        .wait_matching("queued item wake", |msg| {
            let ev = &msg["params"]["event"];
            (msg["method"] == "bots/group_event" && ev["message"]["turns"][0]["status"] == "queued")
                .then(|| ev.clone())
        })
        .await;
    assert_eq!(
        event["group"]["member_live"],
        json!([
            {"thread_id": thread.id, "bot_id": bot.id, "status": "running"}
        ])
    );
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let groups: Value = client.call_ok("bots/groups/list", json!({})).await;
            if groups[0]["live_status"] == "waiting" {
                assert_eq!(
                    groups[0]["member_live"],
                    json!([
                        {"thread_id": thread.id, "bot_id": bot.id, "status": "waiting"}
                    ])
                );
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();
    comment_item(&mut client, &item, "排队等待").await;
    let _: Value = client.call_ok("bots/groups/stop", room.clone()).await;
    wait_group_settled(&mut client, &group.id, Some(&thread.id)).await;
    let read: BotGroupReadResult = client.call_ok("bots/groups/read", room).await;
    assert_eq!(read.messages.len(), 2);
    for message in read.messages {
        assert_eq!(message.turns[0].status, BotGroupTurnStatus::Interrupted);
    }
    assert_eq!(mock.received_requests().await.unwrap().len(), 1);
    let disk: Value =
        serde_json::from_slice(&std::fs::read(group.path.join("group.json")).unwrap()).unwrap();
    assert!(disk.get("member_live").is_none());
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
            json!({ "name": "评审", "member_bot_ids": [dev.id, qa.id] }),
        )
        .await;
    (group, dev, qa)
}

#[tokio::test]
async fn bot_items_group_wake_ignores_invalid_mentions_and_broadcasts() {
    let Some(home) = isolated_home_child(
        "TC_GROUP_WAKE_MENTIONS_HOME",
        "app_server::bot_groups_tests::bot_items_group_wake_ignores_invalid_mentions_and_broadcasts",
    ) else {
        return;
    };
    let (mock, mut client) = setup_mock_server_and_client(&home, vec![sse_chat("NO_REPLY")]).await;
    let (group, _, qa) = audience_group(&mut client).await;
    let text = "@测式 @all @开发";
    let error = client
        .call(
            "bots/groups/send",
            json!({ "group_id": group.id, "content": [{ "kind": "text", "text": text }] }),
        )
        .await
        .unwrap_err();
    assert_eq!(error["code"], -32051);
    let event = BotGroupItemEvent {
        bot_id: qa.id,
        item_id: "item-1".into(),
        number: 1,
        kind: BotGroupItemEventKind::Comment,
    };
    let sent = super::bot_groups::enqueue_member_wake(
        &client.server_clone(),
        group.id.clone(),
        None,
        event.clone(),
        text,
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(sent.message.item_event, Some(event));
    assert!(sent.message.mention_spans.is_empty());
    assert_eq!(sent.message.turns.len(), 1);
    assert_eq!(
        sent.message.turns[0].session_id,
        group.members[1].session_id
    );
    wait_group_settled(&mut client, &group.id, None).await;
    assert_eq!(mock.received_requests().await.unwrap().len(), 1);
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
    assert_eq!(sent.message.turns[0].bot_id, dev.id);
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
    assert_eq!(sent.message.turns[0].bot_id, qa.id);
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
            json!({ "name": "评审", "member_bot_ids": ids }),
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
    assert_eq!(root.turns[0].bot_name, "开发");
    assert_eq!(root.turns[1].bot_name, "产品");
    assert_eq!(relay.root_message_id.as_ref(), Some(&sent.message.id));
    assert_eq!(relay.turns.len(), 1);
    assert_eq!(relay.turns[0].bot_name, "测试");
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
    let woken: Vec<_> = sent.message.turns.iter().map(|turn| &turn.bot_id).collect();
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
    assert_eq!(sent.message.turns[0].bot_id, qa.id);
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
async fn bot_groups_handoff_chain_silent_incremental_history_threads_revocation_and_doctor() {
    let Some(home) = isolated_home_child(
        "TC_BOT_GROUPS_HANDOFF_HOME",
        "app_server::bot_groups_tests::bot_groups_handoff_chain_silent_incremental_history_threads_revocation_and_doctor",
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
                "member_bot_ids": [bot_arch.id, bot_sec.id, bot_obs.id]
            }),
        )
        .await;
    assert_eq!(
        group.reply_mode,
        BotGroupReplyMode::Bot {
            bot_id: bot_arch.id.clone()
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
    assert_eq!(sent1.message.turns[0].bot_id, bot_arch.id);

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
        read1.messages[1].turns[0].status,
        BotGroupTurnStatus::Completed
    );
    assert_eq!(
        read1.messages[1].turns[0].handed_off,
        vec![bot_obs.id.clone()]
    );
    assert_eq!(read1.messages[2].text, "安全审计 点名 观察员");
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
    assert!(
        !m2_history.contains("@架构师 请结合安全意见汇总"),
        "current trigger prompt must not be duplicated inside quoted history: {m2_history}"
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
                "member_bot_ids": [bot_sec.id, bot_obs.id]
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
        "frozen turn bump on m1 must not leak m1 back into incremental history: {sec_history}"
    );

    set_mode_0600(&home.join("providers.toml"));
    assert_doctor_ok(&home).await;

    let deleted: BotGroupDeleteResult = client
        .call_ok("bots/groups/delete", json!({ "group_id": group.id }))
        .await;
    assert!(!deleted.path.exists());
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
                "member_bot_ids": [bot_default.id, bot_peer.id]
            }),
        )
        .await;
    let initial_peer_sid = group
        .members
        .iter()
        .find(|m| m.bot_id == bot_peer.id)
        .unwrap()
        .session_id
        .clone();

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

    let updated_peer: BotRecord = client
        .call_ok(
            "bots/update",
            json!({
                "bot_id": bot_peer.id,
                "runtime": "codex",
                "model": "o3"
            }),
        )
        .await;
    assert_eq!(updated_peer.runtime, "codex");
    let (rotated_member, rotated_old) = super::bot_groups::rotate_member_session_for_test(
        &home,
        &group.id,
        &bot_peer.id,
        &initial_peer_sid,
    );
    assert_eq!(rotated_old, Some(initial_peer_sid.clone()));
    assert_ne!(rotated_member.session_id, initial_peer_sid);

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
                "member_bot_ids": [bot_a.id, bot_b.id],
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
                    && member.bot_id == bot.id
                    && member.status == LiveState::Waiting)
        );
    }

    let wm_a = waiting_group
        .waiting_members
        .iter()
        .find(|w| w.bot_id == bot_a.id)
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
                "bot_id": bot_b.id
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
        .find(|t| t.bot_id == bot_a.id)
        .unwrap();
    let turn_b = final_read.messages[0]
        .turns
        .iter()
        .find(|t| t.bot_id == bot_b.id)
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
                "member_bot_ids": [bot_arch.id, bot_sec.id, bot_obs.id],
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
    assert_eq!(sent_spans[0]["bot_id"], bot_arch.id);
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
    assert_eq!(reply_spans[0]["bot_id"], bot_sec.id);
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
                "member_bot_ids": [bot_arch.id, bot_sec.id, bot_paused.id],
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
    assert_eq!(arch_send.message.turns[0].bot_id, bot_arch.id);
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
    assert_eq!(mixed_send.message.turns[0].bot_id, bot_arch.id);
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
        tiechui_protocol::app::BotGroupMentionSpan::Member { start, end, bot_id } => {
            assert_eq!(bot_id, &bot_arch.id);
            assert_eq!(slice_utf16(msg_old_name_text, *start, *end), "@旧架构");
        }
        other => panic!("expected member span, got {other:?}"),
    }
    assert!(m1.turns[0].handed_off.is_empty());
    assert!(m1.turns[0].mention_spans.is_empty());

    let m2 = &reread.messages[2];
    assert_eq!(m2.mention_spans.len(), 1);
    match &m2.mention_spans[0] {
        tiechui_protocol::app::BotGroupMentionSpan::Member { start, end, bot_id } => {
            assert_eq!(bot_id, &bot_arch.id);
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
             models = [\n  {{ id = \"m1\", context_window = 128000, max_output = 4096 }},\n  {{ id = \"bad\", context_window = 128000, max_output = 4096 }}\n]\n",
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
    bot_id: &str,
) -> tiechui_protocol::app::BotGroupWaitingMember {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let listed: Vec<BotGroupRecord> = client.call_ok("bots/groups/list", json!({})).await;
        if let Some(wm) = listed
            .into_iter()
            .find(|g| g.id == group_id)
            .and_then(|g| g.waiting_members.into_iter().find(|w| w.bot_id == bot_id))
        {
            return wm;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for bot {bot_id} to enter waiting state in group {group_id}"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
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
                "member_bot_ids": [bot_a.id, bot_b.id, bot_c.id],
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
    let fail_a = msg0.turns.iter().find(|t| t.bot_id == bot_a.id).unwrap();
    let ok_b = msg0.turns.iter().find(|t| t.bot_id == bot_b.id).unwrap();
    let fail_c = msg0.turns.iter().find(|t| t.bot_id == bot_c.id).unwrap();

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
    assert_eq!(retry_a.turn.bot_name, "修复后甲");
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
                "member_bot_ids": [bot_a.id, bot_b.id],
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
            .any(|t| t.bot_id == bot_b.id && t.status == BotGroupTurnStatus::Completed)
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
        .find(|m| m.bot_id == bot_a.id)
        .unwrap();
    assert!(member_a.stopped_through_seq >= 1);

    let after_stop: BotGroupReadResult = client
        .call_ok("bots/groups/read", json!({ "group_id": group.id }))
        .await;
    let turn_a = after_stop.messages[0]
        .turns
        .iter()
        .find(|t| t.bot_id == bot_a.id)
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
            json!({ "group_id": group.id, "bot_id": bot_a.id }),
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
        .find(|t| t.bot_id == bot_a.id)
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
            json!({ "group_id": group.id, "bot_id": bot_b.id }),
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
                "member_bot_ids": [bot_a.id, bot_b.id, bot_c.id],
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
            .any(|t| t.bot_id == bot_a.id && t.status == BotGroupTurnStatus::Failed);
        let b_done = r.messages[0]
            .turns
            .iter()
            .any(|t| t.bot_id == bot_b.id && t.status == BotGroupTurnStatus::Completed);
        if a_failed && b_done {
            break r;
        }
        assert!(tokio::time::Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(25)).await;
    };

    let op_a = mid_read.messages[0]
        .turns
        .iter()
        .find(|t| t.bot_id == bot_a.id)
        .unwrap()
        .operation_id
        .clone();
    let op_b = mid_read.messages[0]
        .turns
        .iter()
        .find(|t| t.bot_id == bot_b.id)
        .unwrap()
        .operation_id
        .clone();
    let op_c = mid_read.messages[0]
        .turns
        .iter()
        .find(|t| t.bot_id == bot_c.id)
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
            json!({ "group_id": group.id, "bot_id": bot_c.id }),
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

    let _: BotGroupRecord = client
        .call_ok(
            "bots/groups/update",
            json!({
                "group_id": group.id,
                "member_bot_ids": [bot_a.id, bot_b.id]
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
async fn bot_groups_retry_failed_peer_request_reopens_and_delivers_result() {
    let Some(home) = isolated_home_child(
        "TC_BOT_GROUPS_RETRY_PEER_REQUEST_HOME",
        "app_server::bot_groups_tests::bot_groups_retry_failed_peer_request_reopens_and_delivers_result",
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
                        "bot_group_ask",
                        json!({ "to": "乙", "question": "请确认服务端口" }),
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
                "member_bot_ids": [bot_a.id, bot_b.id],
                "reply_mode": { "kind": "bot", "bot_id": bot_a.id }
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
        .find(|m| m.peer_request.is_some())
        .expect("expected peer_request message");
    assert_eq!(
        req_msg.peer_request.as_ref().unwrap().status,
        BotGroupPeerRequestStatus::Blocked
    );
    let fail_turn = &req_msg.turns[0];
    assert_eq!(fail_turn.bot_id, bot_b.id);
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
    let reopened = retried.message.peer_request.as_ref().unwrap();
    assert_eq!(reopened.status, BotGroupPeerRequestStatus::Open);
    assert!(reopened.result.is_none());
    assert!(reopened.delivered_in.is_none());

    wait_group_settled(&mut client, &group.id, None).await;

    let after_retry: BotGroupReadResult = client
        .call_ok("bots/groups/read", json!({ "group_id": group.id }))
        .await;
    let updated_req_msg = after_retry
        .messages
        .iter()
        .find(|m| m.id == req_msg.id)
        .unwrap();
    let updated_req = updated_req_msg.peer_request.as_ref().unwrap();
    assert_eq!(updated_req.status, BotGroupPeerRequestStatus::Answered);
    assert_eq!(updated_req.result.as_deref(), Some("端口确认为 8443"));
    assert!(updated_req.delivered_in.is_some());
    assert_eq!(
        updated_req_msg.turns[0].status,
        BotGroupTurnStatus::Completed
    );
    assert!(updated_req_msg.turns[0].completed_at.is_some());

    assert!(
        after_retry.messages.iter().any(|m| {
            matches!(m.notice, Some(BotGroupNotice::PeerResults { .. }))
                && m.text.contains("端口确认为 8443")
                && m.turns.iter().any(|t| {
                    t.bot_id == bot_a.id
                        && t.status == BotGroupTurnStatus::Completed
                        && t.reply.as_deref() == Some("汇总：乙确认端口为 8443。")
                })
        }),
        "expected PeerResults delivery with retried answer: {:?}",
        after_retry.messages
    );

    client.close().await;
}
