#![allow(clippy::unwrap_used)]

use serde_json::{Value, json};
use tiechui_protocol::app::{BotRecord, Snapshot};
use tiechui_protocol::bot_items::{
    BOT_ITEM_QUESTION_CONFLICT_CODE, BotItem, BotItemDetail, BotItemStatus, BotsItemsChanged,
};
use tiechui_protocol::{EventKind, InputContent, Item, KnownItem};

use super::tests::{TestClient, isolated_home_child, sse_chat};
use super::worktree_tests::{run_user_turn, setup_mock_server_and_client, sse_tool_calls};

async fn wait_items_changed(client: &mut TestClient) -> BotsItemsChanged {
    client
        .wait_matching("bots/items_changed", |msg| {
            if msg.get("method") != Some(&json!("bots/items_changed")) {
                return None;
            }
            Some(serde_json::from_value(msg["params"].clone()).unwrap())
        })
        .await
}

fn item_user_text(item: &Item) -> Option<String> {
    let Item::Known(KnownItem::UserMessage { content, .. }) = item else {
        return None;
    };
    Some(
        content
            .iter()
            .filter_map(|c| match c {
                InputContent::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n"),
    )
}

fn turn_user_texts(snap: &Snapshot) -> Vec<String> {
    let mut out = Vec::new();
    for ev in &snap.events {
        match &ev.event {
            EventKind::ThreadStarted { thread, .. } => {
                for turn in &thread.turns {
                    out.extend(turn.items.iter().filter_map(item_user_text));
                }
            }
            EventKind::TurnStarted { turn } | EventKind::TurnCompleted { turn } => {
                out.extend(turn.items.iter().filter_map(item_user_text));
            }
            EventKind::ItemStarted { item, .. } | EventKind::ItemCompleted { item, .. } => {
                if let Some(t) = item_user_text(item) {
                    out.push(t);
                }
            }
            _ => {}
        }
    }
    out
}

#[tokio::test]
async fn bot_items_rpc_native_tools_cli_subagent_binding_conflict_and_wakeup_fallback() {
    let Some(home) = isolated_home_child(
        "TC_BOT_ITEMS_E2E_HOME",
        "app_server::bot_items_tests::bot_items_rpc_native_tools_cli_subagent_binding_conflict_and_wakeup_fallback",
    ) else {
        return;
    };
    tiechui_config::private::create_dir_all(&home).unwrap();

    let tool_step_1 = sse_tool_calls(&[
        (
            "c1",
            "bot_item_add",
            json!({
                "title": "重构认证中间件",
                "done_means": "全量鉴权回归通过",
                "status": "planned"
            }),
        ),
        (
            "c2",
            "bot_item_add",
            json!({
                "title": "确认灰度策略",
                "status": "needs_you",
                "question": {
                    "context": "请选择首轮流量比例",
                    "questions": [{
                        "prompt": "首轮灰度百分比？",
                        "options": [
                            { "label": "5%", "detail": "最稳妥" },
                            { "label": "20%" }
                        ],
                        "recommended": 0,
                        "multi": false
                    }]
                }
            }),
        ),
    ]);
    let tool_step_2 = sse_tool_calls(&[(
        "c3",
        "subagent",
        json!({
            "task": "统计鉴权调用方",
            "background": true,
            "item_number": 1
        }),
    )]);

    let (_mock, mut client) = setup_mock_server_and_client(
        &home,
        vec![
            tool_step_1,
            tool_step_2,
            sse_chat("已建事项并派发后台子代理"),
            sse_chat("子代理统计完成"),
            sse_chat("[[SILENT]]"),
            sse_chat("[[SILENT]]"),
            sse_chat("[[SILENT]]"),
            sse_chat("[[SILENT]]"),
            sse_tool_calls(&[(
                "c4",
                "bot_item_set",
                json!({
                    "item": 1,
                    "status": "working"
                }),
            )]),
            sse_chat("收到重开拦截提示"),
        ],
    )
    .await;

    let bot: BotRecord = client
        .call_ok(
            "bots/create",
            json!({
                "name": "Items Bot",
                "description": "测试事项全链路",
                "permission_mode": "rules"
            }),
        )
        .await;
    let main_snap: Snapshot = client
        .call_ok("session/open", json!({ "cwd": bot.path, "mode": "yolo" }))
        .await;
    let _: BotRecord = client
        .call_ok(
            "bots/update",
            json!({ "bot_id": bot.id, "chat_session_id": main_snap.thread_id }),
        )
        .await;

    let extra_snap: Snapshot = client
        .call_ok("session/open", json!({ "cwd": bot.path, "mode": "yolo" }))
        .await;
    assert_ne!(extra_snap.thread_id, main_snap.thread_id);

    let _ = run_user_turn(
        &mut client,
        &extra_snap.thread_id,
        "创建两个事项并启动子代理",
    )
    .await;

    let listed: Vec<BotItem> = client
        .call_ok("bots/items/list", json!({ "bot_id": bot.id }))
        .await;
    assert_eq!(listed.len(), 2);
    let item1 = listed.iter().find(|i| i.number == 1).unwrap();
    let item2 = listed.iter().find(|i| i.number == 2).unwrap();
    assert_eq!(item1.status, BotItemStatus::Working);
    assert_eq!(item1.links.len(), 1);
    assert_eq!(item2.status, BotItemStatus::NeedsYou);
    let q_v1 = item2.question.as_ref().unwrap().event_id.clone();

    let _: Value = client
        .call_ok(
            "session/close",
            json!({ "thread_id": extra_snap.thread_id }),
        )
        .await;

    client.drain_notices();
    let after_plain: BotItemDetail = client
        .call_ok(
            "bots/items/comment",
            json!({
                "bot_id": bot.id,
                "item_id": item2.id,
                "text": "稍等，先看监控面板",
                "plain": true
            }),
        )
        .await;
    let _ = wait_items_changed(&mut client).await;
    assert_eq!(after_plain.item.status, BotItemStatus::NeedsYou);
    assert_eq!(after_plain.item.question.as_ref().unwrap().event_id, q_v1);

    let conflict_err = client
        .call(
            "bots/items/comment",
            json!({
                "bot_id": bot.id,
                "item_id": item2.id,
                "text": "选 5%",
                "plain": false,
                "question_event_id": "e999"
            }),
        )
        .await
        .unwrap_err();
    assert_eq!(conflict_err["code"], BOT_ITEM_QUESTION_CONFLICT_CODE);

    let answered: BotItemDetail = client
        .call_ok(
            "bots/items/comment",
            json!({
                "bot_id": bot.id,
                "item_id": item2.id,
                "text": "",
                "plain": false,
                "question_event_id": q_v1,
                "answers": [{
                    "prompt": "首轮灰度百分比？",
                    "selected": ["5%"],
                    "skipped": false
                }]
            }),
        )
        .await;
    assert_eq!(answered.item.status, BotItemStatus::Working);
    assert!(answered.item.question.is_none());

    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    let refreshed_main: Snapshot = client
        .call_ok(
            "session/snapshot",
            json!({ "thread_id": main_snap.thread_id }),
        )
        .await;
    let main_texts = turn_user_texts(&refreshed_main);
    assert!(
        main_texts
            .iter()
            .any(|t| t.contains("[事项 #2]") && t.contains("5%")),
        "expected fallback wakeup on main chat, got: {main_texts:?}"
    );

    let canceled: BotItemDetail = client
        .call_ok(
            "bots/items/update",
            json!({
                "bot_id": bot.id,
                "item_id": item1.id,
                "status": "canceled",
                "close_note": "架构评审决定延期"
            }),
        )
        .await;
    assert_eq!(canceled.item.status, BotItemStatus::Canceled);
    assert!(canceled.item.canceled_by_owner);

    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    let _ = run_user_turn(&mut client, &main_snap.thread_id, "请尝试直接重开 #1").await;
    let item1_after: BotItemDetail = client
        .call_ok("bots/items/get", json!({ "bot_id": bot.id, "number": 1 }))
        .await;
    assert_eq!(item1_after.item.status, BotItemStatus::Canceled);
}
