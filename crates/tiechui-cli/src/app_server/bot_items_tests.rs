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

    let tool_step_1a = sse_tool_calls(&[(
        "c1",
        "bot_item_add",
        json!({
            "title": "重构认证中间件",
            "done_means": "全量鉴权回归通过",
            "status": "planned"
        }),
    )]);
    let tool_step_1b = sse_tool_calls(&[(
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
    )]);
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
            tool_step_1a,
            tool_step_1b,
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
    let item1 = listed.iter().find(|i| i.title == "重构认证中间件").unwrap();
    let item2 = listed.iter().find(|i| i.title == "确认灰度策略").unwrap();
    assert_eq!(item1.number, 1);
    assert_eq!(item2.number, 2);
    assert_eq!(item1.status, BotItemStatus::Working);
    assert_eq!(item1.links.len(), 1);
    assert_eq!(item2.status, BotItemStatus::NeedsYou);
    let q_v1 = item2.question.as_ref().unwrap().event_id.clone();

    let _ = client.wait_turn_completed(&extra_snap.thread_id).await;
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
    let _ = client.wait_turn_completed(&main_snap.thread_id).await;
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

    let _ = client.wait_turn_completed(&main_snap.thread_id).await;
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

    let _ = client.wait_turn_completed(&main_snap.thread_id).await;
    let _ = run_user_turn(&mut client, &main_snap.thread_id, "请尝试直接重开 #1").await;
    let item1_after: BotItemDetail = client
        .call_ok("bots/items/get", json!({ "bot_id": bot.id, "number": 1 }))
        .await;
    assert_eq!(item1_after.item.status, BotItemStatus::Canceled);
}

#[tokio::test]
async fn bot_items_stale_detection_cancel_stale_and_tool_list_consistency() {
    let Some(home) = isolated_home_child(
        "TC_BOT_ITEMS_STALE_HOME",
        "app_server::bot_items_tests::bot_items_stale_detection_cancel_stale_and_tool_list_consistency",
    ) else {
        return;
    };
    tiechui_config::private::create_dir_all(&home).unwrap();

    let day_ms: u64 = 86_400_000;
    let (_mock, mut client) = setup_mock_server_and_client(
        &home,
        vec![
            sse_tool_calls(&[(
                "hold-bash",
                "bash",
                json!({ "command": "printf 'hold\\n' > hold.txt" }),
            )]),
            sse_tool_calls(&[("list-stale", "bot_item_list", json!({}))]),
            sse_chat("已列出事项"),
        ],
    )
    .await;

    let bot: BotRecord = client
        .call_ok(
            "bots/create",
            json!({
                "name": "Stale Bot",
                "description": "测试久置判定",
                "permission_mode": "rules"
            }),
        )
        .await;
    let _: Value = client
        .call_ok("trust", json!({ "cwd": bot.path, "allow": true }))
        .await;

    let active_snap: Snapshot = client
        .call_ok("session/open", json!({ "cwd": bot.path, "mode": "rules" }))
        .await;
    let _: Value = client
        .call_ok(
            "session/submit",
            json!({
                "thread_id": &active_snap.thread_id,
                "op": {
                    "kind": "user_input",
                    "delivery": "follow_up",
                    "content": [{ "kind": "text", "text": "执行需要审批的命令" }]
                }
            }),
        )
        .await;
    let _ = client
        .wait_matching("waiting approval", |msg| {
            let ev = msg.pointer("/params/event/event/kind")?.as_str()?;
            (ev == "approval_requested").then_some(())
        })
        .await;

    let mut ids = Vec::new();
    for (title, status, wait_note) in [
        ("planned-16d", "planned", None),
        ("planned-14d", "planned", None),
        ("working-6d", "working", None),
        ("waiting-6d", "waiting", Some("等待上游合入")),
        ("needs-you-6d", "needs_you", None),
        ("working-active-10d", "working", None),
        ("working-snoozed-10d", "working", None),
        ("done-20d", "done", None),
    ] {
        let mut req = json!({
            "bot_id": bot.id,
            "title": title,
            "status": status,
        });
        if let Some(note) = wait_note {
            req["wait_note"] = json!(note);
        }
        let created: BotItemDetail = client.call_ok("bots/items/create", req).await;
        ids.push((title, created.item.id));
    }

    let active_item_id = ids
        .iter()
        .find(|(t, _)| *t == "working-active-10d")
        .unwrap()
        .1
        .clone();
    let _: BotItemDetail = client
        .call_ok(
            "bots/items/link",
            json!({
                "bot_id": bot.id,
                "item_id": active_item_id,
                "kind": "session",
                "target": active_snap.thread_id
            }),
        )
        .await;

    let snoozed_id = ids
        .iter()
        .find(|(t, _)| *t == "working-snoozed-10d")
        .unwrap()
        .1
        .clone();
    let now = tiechui_session::now_ms();
    let _: BotItemDetail = client
        .call_ok(
            "bots/items/snooze",
            json!({
                "bot_id": bot.id,
                "item_id": snoozed_id,
                "snoozed_until": now + 2 * day_ms
            }),
        )
        .await;

    let items_json_path = bot.path.join("items.json");
    let mut disk: Value =
        serde_json::from_slice(&std::fs::read(&items_json_path).unwrap()).unwrap();
    let ages_days: [(&str, u64); 8] = [
        ("planned-16d", 16),
        ("planned-14d", 14),
        ("working-6d", 6),
        ("waiting-6d", 6),
        ("needs-you-6d", 6),
        ("working-active-10d", 10),
        ("working-snoozed-10d", 10),
        ("done-20d", 20),
    ];
    for item in disk["items"].as_array_mut().unwrap() {
        let title = item["title"].as_str().unwrap().to_owned();
        let days = ages_days.iter().find(|(t, _)| *t == title).unwrap().1;
        item["last_activity_at"] = json!(now - days * day_ms);
    }
    std::fs::write(&items_json_path, serde_json::to_vec_pretty(&disk).unwrap()).unwrap();

    let listed: Vec<Value> = client
        .call_ok("bots/items/list", json!({ "bot_id": bot.id }))
        .await;
    let stale_by_title = |title: &str| {
        listed
            .iter()
            .find(|i| i["title"] == title)
            .unwrap()
            .get("stale_days")
            .and_then(Value::as_u64)
    };
    assert_eq!(stale_by_title("planned-16d"), Some(15));
    assert_eq!(stale_by_title("planned-14d"), None);
    assert_eq!(stale_by_title("working-6d"), Some(5));
    assert_eq!(stale_by_title("waiting-6d"), Some(5));
    assert_eq!(stale_by_title("needs-you-6d"), Some(5));
    assert_eq!(stale_by_title("working-active-10d"), None);
    assert_eq!(stale_by_title("working-snoozed-10d"), None);
    assert_eq!(stale_by_title("done-20d"), None);

    let on_disk_raw = std::fs::read_to_string(&items_json_path).unwrap();
    assert!(
        !on_disk_raw.contains("stale_days"),
        "stale_days must never be persisted to items.json"
    );

    let tool_snap: Snapshot = client
        .call_ok("session/open", json!({ "cwd": bot.path, "mode": "yolo" }))
        .await;
    let _: Value = client
        .call_ok(
            "session/submit",
            json!({
                "thread_id": &tool_snap.thread_id,
                "op": {
                    "kind": "user_input",
                    "delivery": "follow_up",
                    "content": [{ "kind": "text", "text": "调用 bot_item_list" }]
                }
            }),
        )
        .await;
    let tool_events = client.wait_turn_completed(&tool_snap.thread_id).await;
    let tool_output = tool_events
        .iter()
        .find_map(|ev| match ev {
            EventKind::ItemCompleted {
                item: Item::Known(KnownItem::ToolResult { output, .. }),
                ..
            } => Some(output.clone()),
            _ => None,
        })
        .expect("expected bot_item_list tool result");
    let tool_text = tool_output["content"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("unexpected tool output shape: {tool_output}"));
    let line_for = |title: &str| {
        tool_text
            .lines()
            .find(|l| l.contains(title))
            .unwrap_or_else(|| panic!("missing {title} in:\n{tool_text}"))
    };
    assert!(
        line_for("planned-16d").contains("[stale >=15d]"),
        "{tool_text}"
    );
    assert!(!line_for("planned-14d").contains("stale"), "{tool_text}");
    assert!(
        line_for("working-6d").contains("[stale >=5d]"),
        "{tool_text}"
    );
    assert!(
        line_for("waiting-6d").contains("[stale >=5d]"),
        "{tool_text}"
    );
    assert!(
        line_for("needs-you-6d").contains("[stale >=5d]"),
        "{tool_text}"
    );
    assert!(
        !line_for("working-active-10d").contains("stale"),
        "{tool_text}"
    );
    assert!(
        !line_for("working-snoozed-10d").contains("stale"),
        "{tool_text}"
    );

    let tool_items = tool_output["structured_content"]["items"]
        .as_array()
        .unwrap();
    let tool_stale_titles: Vec<&str> = tool_items
        .iter()
        .filter(|i| i.get("stale_days").and_then(Value::as_u64).is_some())
        .filter_map(|i| i["title"].as_str())
        .collect();
    let rpc_stale_titles: Vec<&str> = listed
        .iter()
        .filter(|i| i.get("stale_days").and_then(Value::as_u64).is_some())
        .filter_map(|i| i["title"].as_str())
        .collect();
    assert_eq!(tool_stale_titles, rpc_stale_titles);

    let got_planned: Value = client
        .call_ok("bots/items/get", json!({ "bot_id": bot.id, "number": 1 }))
        .await;
    assert_eq!(got_planned["item"]["stale_days"], json!(15));

    client.drain_notices();
    let cancel_res: Value = client
        .call_ok("bots/items/cancel_stale", json!({ "bot_id": bot.id }))
        .await;
    let canceled_ids: Vec<&str> = cancel_res["canceled_ids"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert_eq!(canceled_ids.len(), 4);

    let notice = wait_items_changed(&mut client).await;
    assert_eq!(notice.bot_id, bot.id);

    let after: Vec<Value> = client
        .call_ok("bots/items/list", json!({ "bot_id": bot.id }))
        .await;
    let item_by_title = |title: &str| after.iter().find(|i| i["title"] == title).unwrap();
    assert_eq!(item_by_title("planned-16d")["status"], "canceled");
    assert_eq!(item_by_title("planned-16d")["canceled_by_owner"], true);
    assert_eq!(
        item_by_title("planned-16d")["close_note"],
        "超过 15 天无活动"
    );
    assert_eq!(item_by_title("working-6d")["status"], "canceled");
    assert_eq!(item_by_title("working-6d")["close_note"], "超过 5 天无活动");
    assert_eq!(item_by_title("waiting-6d")["status"], "canceled");
    assert_eq!(item_by_title("waiting-6d")["close_note"], "超过 5 天无活动");
    assert_eq!(item_by_title("needs-you-6d")["status"], "canceled");
    assert_eq!(
        item_by_title("needs-you-6d")["close_note"],
        "超过 5 天无活动"
    );
    assert_eq!(item_by_title("working-active-10d")["status"], "working");
    assert_eq!(item_by_title("working-snoozed-10d")["status"], "working");
    assert_eq!(item_by_title("planned-14d")["status"], "planned");

    let on_disk_after = std::fs::read_to_string(&items_json_path).unwrap();
    assert!(!on_disk_after.contains("stale_days"));

    let journal_dir = bot.path.join("memory").join("journal");
    let journal_text: String = std::fs::read_dir(&journal_dir)
        .unwrap()
        .map(|entry| std::fs::read_to_string(entry.unwrap().path()).unwrap())
        .collect();
    assert!(
        journal_text.contains("| canceled | planned-16d"),
        "{journal_text}"
    );
    assert!(
        journal_text.contains("| canceled | working-6d"),
        "{journal_text}"
    );
    assert!(
        journal_text.contains("| canceled | waiting-6d"),
        "{journal_text}"
    );
    assert!(
        journal_text.contains("| canceled | needs-you-6d"),
        "{journal_text}"
    );
}

#[tokio::test]
async fn bot_items_stale_exempts_active_background_subagent_but_not_completed_subagent() {
    use tiechui_protocol::{
        AgentDispatch, AgentState, AgentTask, Event, SUBAGENTS_EVENT, SessionEpoch, SubagentsView,
        TokenUsage,
    };

    let Some(home) = isolated_home_child(
        "TC_BOT_ITEMS_STALE_SUBAGENT_HOME",
        "app_server::bot_items_tests::bot_items_stale_exempts_active_background_subagent_but_not_completed_subagent",
    ) else {
        return;
    };
    tiechui_config::private::create_dir_all(&home).unwrap();

    let (_mock, mut client) = setup_mock_server_and_client(&home, vec![]).await;
    let bot: BotRecord = client
        .call_ok("bots/create", json!({ "name": "Subagent Stale Bot" }))
        .await;
    let snap: Snapshot = client
        .call_ok("session/open", json!({ "cwd": bot.path }))
        .await;

    let make_task = |id: &str, state: AgentState| AgentTask {
        id: id.into(),
        name: Some(id.into()),
        runtime: None,
        background: true,
        fork: false,
        started_at: 1,
        agent: "default".into(),
        task: "work".into(),
        state,
        output: String::new(),
        thinking: String::new(),
        diagnostic: None,
        output_path: None,
        thinking_path: None,
        usage: TokenUsage::default(),
        turns: 0,
        model: "fixture/m1".into(),
    };
    let view = SubagentsView {
        records: vec![AgentDispatch {
            id: "d1".into(),
            session_id: snap.thread_id.0.clone(),
            mode: "single".into(),
            background: true,
            started_at: 1,
            tasks: vec![
                make_task("bg-running", AgentState::Running),
                make_task("bg-completed", AgentState::Completed),
            ],
        }],
        open: false,
        pending_notifications: 0,
    };
    let server = client.server_clone();
    let live = server.live(&snap.thread_id).unwrap();
    super::lock(&live.projection).apply(&Event {
        submission_id: None,
        thread_id: snap.thread_id.clone(),
        epoch: SessionEpoch(0),
        event: EventKind::Extension {
            name: SUBAGENTS_EVENT.into(),
            data: serde_json::to_value(view).unwrap(),
        },
    });

    let active_item: BotItemDetail = client
        .call_ok(
            "bots/items/create",
            json!({ "bot_id": bot.id, "title": "running-subagent-10d", "status": "working" }),
        )
        .await;
    let done_sub_item: BotItemDetail = client
        .call_ok(
            "bots/items/create",
            json!({ "bot_id": bot.id, "title": "completed-subagent-10d", "status": "working" }),
        )
        .await;
    let _: BotItemDetail = client
        .call_ok(
            "bots/items/link",
            json!({
                "bot_id": bot.id,
                "item_id": active_item.item.id,
                "kind": "session",
                "target": format!("{}/bg-running", snap.thread_id.0)
            }),
        )
        .await;
    let _: BotItemDetail = client
        .call_ok(
            "bots/items/link",
            json!({
                "bot_id": bot.id,
                "item_id": done_sub_item.item.id,
                "kind": "session",
                "target": format!("{}/bg-completed", snap.thread_id.0)
            }),
        )
        .await;

    let items_json_path = bot.path.join("items.json");
    let mut disk: Value =
        serde_json::from_slice(&std::fs::read(&items_json_path).unwrap()).unwrap();
    let ten_days_ago = tiechui_session::now_ms() - 10 * 86_400_000;
    for item in disk["items"].as_array_mut().unwrap() {
        item["last_activity_at"] = json!(ten_days_ago);
    }
    std::fs::write(&items_json_path, serde_json::to_vec_pretty(&disk).unwrap()).unwrap();

    let listed: Vec<BotItem> = client
        .call_ok("bots/items/list", json!({ "bot_id": bot.id }))
        .await;
    let running_it = listed.iter().find(|i| i.id == active_item.item.id).unwrap();
    let completed_it = listed
        .iter()
        .find(|i| i.id == done_sub_item.item.id)
        .unwrap();
    assert_eq!(running_it.links[0].active, Some(true));
    assert_eq!(running_it.stale_days, None);
    assert_eq!(completed_it.links[0].active, Some(false));
    assert_eq!(completed_it.stale_days, Some(5));

    let res: tiechui_protocol::BotItemCancelStaleResult = client
        .call_ok("bots/items/cancel_stale", json!({ "bot_id": bot.id }))
        .await;
    assert_eq!(res.canceled_ids, vec![done_sub_item.item.id.clone()]);
    let running_after = res
        .items
        .iter()
        .find(|i| i.id == active_item.item.id)
        .unwrap();
    let completed_after = res
        .items
        .iter()
        .find(|i| i.id == done_sub_item.item.id)
        .unwrap();
    assert_eq!(running_after.status, BotItemStatus::Working);
    assert_eq!(completed_after.status, BotItemStatus::Canceled);
    assert!(completed_after.canceled_by_owner);
    assert_eq!(
        completed_after.close_note.as_deref(),
        Some("超过 5 天无活动")
    );
}
