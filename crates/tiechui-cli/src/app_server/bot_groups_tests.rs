#![allow(clippy::unwrap_used)]

use std::path::Path;
use std::time::Duration;

use serde_json::{Value, json};
use tiechui_protocol::app::{
    BotGroupCreateThreadResult, BotGroupDeleteResult, BotGroupEvent, BotGroupEventKind,
    BotGroupReadResult, BotGroupRecord, BotGroupReplyMode, BotGroupSendResult, BotGroupTurnStatus,
    BotRecord, LiveState, SessionSummary, Snapshot,
};
use tiechui_protocol::{ApprovalDecision, Op};
use wiremock::Request;

use super::tests::{TestClient, isolated_home_child, sse_chat};
use super::worktree_tests::{assert_doctor_ok, setup_mock_server_and_client, sse_tool_calls};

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
