#![allow(clippy::unwrap_used)]

mod agy_support;
#[cfg(all(unix, feature = "workspace"))]
#[path = "../../../tests/e2e/support/mod.rs"]
mod support;

use agy_support::{AgyFixture, Client, runtime_entry, snapshot};
use serde_json::{Value, json};
use tiechui_protocol::{
    ApprovalRequest, CommandKind, DerivedReason, DerivedTurnMarker, EventKind, Item, KnownItem,
    PERMISSION_MODE_EVENT, QueuedInput, RUNTIME_UNSUPPORTED_CODE, SteeringMode, SubagentState,
    SubagentStatus, Turn, TurnId, TurnStatus,
};

async fn submit_text(client: &mut Client, thread_id: &str, text: &str) {
    client
        .ok(
            "session/submit",
            json!({
                "thread_id": thread_id,
                "op": {
                    "kind": "user_input",
                    "delivery": "follow_up",
                    "content": [{ "kind": "text", "text": text }]
                }
            }),
        )
        .await;
}

fn turns_from_snapshot(snap: &tiechui_protocol::app::Snapshot) -> Vec<Turn> {
    snap.events
        .iter()
        .find_map(|ev| match &ev.event {
            EventKind::ThreadStarted { thread, .. } => Some(thread.turns.clone()),
            _ => None,
        })
        .unwrap_or_default()
}

async fn queued_agy_turn(
    fixture: &AgyFixture,
    client: &mut Client,
) -> (String, TurnId, Vec<QueuedInput>) {
    let opened = snapshot(
        client
            .ok("session/open", json!({"cwd":fixture.cwd,"runtime":"agy"}))
            .await,
    );
    let thread = opened.thread_id.0;
    submit_text(client, &thread, "start").await;
    let started = client
        .until(|e| matches!(e, EventKind::TurnStarted { .. }))
        .await;
    let EventKind::TurnStarted { turn } = &started.last().unwrap().event.event else {
        unreachable!()
    };
    client
        .ok(
            "session/submit",
            json!({"thread_id":thread,"op":{"kind":"set_queue_paused","paused":true}}),
        )
        .await;
    for text in ["A", "B"] {
        submit_text(client, &thread, text).await;
    }
    let mut events = client
        .until(|e| {
            matches!(e, EventKind::QueueUpdated { follow_up, paused: true, .. }
                if follow_up.len() == 2)
        })
        .await;
    let EventKind::QueueUpdated { follow_up, .. } = events.pop().unwrap().event.event else {
        unreachable!()
    };
    (thread, turn.id.clone(), follow_up)
}

fn agy_prompts_and_cancels(fixture: &AgyFixture) -> Vec<Value> {
    fixture
        .logs()
        .into_iter()
        .map(|mut entry| entry["msg"].take())
        .filter(|msg| {
            matches!(
                msg["method"].as_str(),
                Some("session/prompt" | "session/cancel")
            )
        })
        .collect()
}

fn send_now(thread: &str, input: &QueuedInput) -> Value {
    json!({"thread_id":thread, "op":{"kind":"send_queued_now","message_id":input.message_id}})
}

async fn interrupt_queued_turn(client: &mut Client, thread: &str, turn_id: &TurnId) {
    client
        .ok(
            "session/submit",
            json!({"thread_id":thread,"op":{"kind":"interrupt","turn_id":turn_id}}),
        )
        .await;
    let events = client
        .until(|e| matches!(e, EventKind::TurnCompleted { .. }))
        .await;
    assert!(
        matches!(&events.last().unwrap().event.event, EventKind::TurnCompleted { turn }
        if turn.id == *turn_id && turn.status == TurnStatus::Interrupted)
    );
}

#[tokio::test]
async fn send_now_requires_explicit_interrupt_when_agy_does_not_declare_concurrency() {
    let fixture = AgyFixture::new();
    fixture.write_scenario(&json!({"turns":[{"steps":[{"waitCancel":true}]},{}]}));
    let mut client = fixture.client();
    let (thread, turn, queued) = queued_agy_turn(&fixture, &mut client).await;
    let send = send_now(&thread, &queued[1]);
    let error = client
        .call("session/submit", send.clone())
        .await
        .unwrap_err();
    assert_eq!(error["code"], -32012);
    assert_eq!(error["data"]["kind"], "interrupt_required");
    let view = snapshot(
        client
            .ok("session/snapshot", json!({"thread_id":thread}))
            .await,
    );
    assert!(view.events.iter().any(|e| matches!(&e.event,
        EventKind::QueueUpdated { follow_up, steering, paused:true, .. }
        if follow_up == &queued && steering.is_empty())));
    assert!(view.events.iter().any(|e| matches!(&e.event,
        EventKind::TurnStarted { turn: current }
        if current.id == turn && current.status == TurnStatus::InProgress)));

    interrupt_queued_turn(&mut client, &thread, &turn).await;
    client.ok("session/submit", send).await;
    let sent = client
        .until(|e| matches!(e, EventKind::TurnCompleted { .. }))
        .await;
    assert!(sent.iter().any(|e| matches!(&e.event.event,
        EventKind::ItemCompleted { item: Item::Known(KnownItem::UserMessage { message_id:Some(id), .. }), .. }
        if id == &queued[1].message_id)));
    let frames = agy_prompts_and_cancels(&fixture);
    assert_eq!(frames.len(), 3, "{frames:?}");
    assert_eq!(frames[0]["params"]["prompt"][0]["text"], "start");
    assert_eq!(frames[1]["method"], "session/cancel");
    assert_eq!(frames[2]["params"]["prompt"][0]["text"], "B");
    assert!(client.finish().await.success());
}

#[tokio::test]
async fn send_now_uses_a_concurrent_agy_prompt_without_settling_the_root_or_approval() {
    let fixture = AgyFixture::new();
    fixture.write_scenario(&json!({
        "agentCapabilities":{"promptCapabilities":{"concurrent":true}},
        "sessionId":"active",
        "turns":[{"steps":[
            {"permission":{
                "toolCall":{"toolCallId":"gate","kind":"execute","title":"echo SHOULD_NOT_ARRIVE"},
                "options":[{"optionId":"allow_once","name":"Allow","kind":"allow_once"}]
            }},
            {"notify":{"params":{"update":{"sessionUpdate":"agent_message_chunk",
                "content":{"type":"text","text":"root finished"}}}}}
        ]},{}]
    }));
    let mut client = fixture.client();
    let (thread, turn_id, queued) = queued_agy_turn(&fixture, &mut client).await;
    let selected = &queued[1].message_id;
    client
        .ok("session/submit", send_now(&thread, &queued[1]))
        .await;
    let sent = client
        .until(|e| {
            matches!(e, EventKind::QueueUpdated { follow_up, steering, paused:true, .. }
                if follow_up == &queued[..1] && steering.is_empty())
        })
        .await;
    assert!(sent.iter().any(|e| matches!(&e.event.event,
        EventKind::ItemCompleted { turn_id: turn, item:Item::Known(KnownItem::UserMessage { message_id:Some(id), .. }) }
        if turn == &turn_id && id == selected)));
    assert!(
        !sent
            .iter()
            .any(|e| matches!(e.event.event, EventKind::TurnCompleted { .. }))
    );
    let view = snapshot(
        client
            .ok("session/snapshot", json!({"thread_id":thread}))
            .await,
    );
    let approval = view
        .events
        .iter()
        .find_map(|e| match &e.event {
            EventKind::ApprovalRequested { approval_id, .. } => Some(approval_id),
            _ => None,
        })
        .expect("the original approval must remain open");
    client
        .ok(
            "session/submit",
            json!({"thread_id":thread,"op":{
                "kind":"approval_response","approval_id":approval,"decision":{"kind":"allow_once"}
            }}),
        )
        .await;
    let completed = client
        .until(|e| matches!(e, EventKind::TurnCompleted { .. }))
        .await;
    let EventKind::TurnCompleted { turn } = &completed.last().unwrap().event.event else {
        unreachable!()
    };
    assert_eq!(turn.id, turn_id);
    assert_eq!(turn.status, TurnStatus::Completed);
    assert!(turn.items.iter().any(|item| matches!(item,
        Item::Known(KnownItem::AssistantMessage { text, .. }) if text == "root finished")));
    let frames = agy_prompts_and_cancels(&fixture);
    assert_eq!(frames.len(), 2, "{frames:?}");
    assert_ne!(frames[0]["id"], frames[1]["id"]);
    assert_eq!(frames[1]["method"], "session/prompt");
    assert_eq!(
        frames[1]["params"],
        json!({"sessionId":"active","prompt":[{"type":"text","text":"B"}]})
    );
    assert!(client.finish().await.success());
}

#[tokio::test]
async fn a_queued_turn_that_starts_with_mcp_keeps_both_plan_sources_in_their_own_turns() {
    let fixture = AgyFixture::new();
    fixture.write_scenario(&json!({"turns":[
        {"steps":[{"notify":{"params":{"update":{
            "sessionUpdate":"plan","entries":[{"content":"Build","status":"in_progress"}]
        }}}}]},
        {"steps":[
            {"setPlan":{"steps":[{"title":"Build","status":"in_progress"}]}},
            {"setPlan":{"steps":[{"title":"Build","status":"completed"}]}}
        ]},
        {"steps":[]}
    ]}));
    let mut client = fixture.client();
    let opened = snapshot(
        client
            .ok("session/open", json!({"cwd":fixture.cwd,"runtime":"agy"}))
            .await,
    );
    let thread = &opened.thread_id.0;
    let finished = |event: &EventKind| matches!(event, EventKind::TurnCompleted { .. });
    submit_text(&mut client, thread, "first").await;
    client.until(finished).await;
    let pause =
        |paused| json!({"thread_id":thread,"op":{"kind":"set_queue_paused","paused":paused}});
    client.ok("session/submit", pause(true)).await;
    submit_text(&mut client, thread, "queued").await;
    client
        .until(|event| {
            matches!(event,
                EventKind::QueueUpdated { follow_up, paused:true, .. } if follow_up.len() == 1
            )
        })
        .await;
    let view = snapshot(
        client
            .ok("session/snapshot", json!({"thread_id":thread}))
            .await,
    );
    assert_eq!(turns_from_snapshot(&view).len(), 1);
    assert!(
        view.events
            .iter()
            .any(|e| matches!(&e.event, EventKind::Extension { name, data }
        if name == tiechui_protocol::PLAN_EVENT && data["steps"][0]["status"] == "in_progress"))
    );
    client.ok("session/submit", pause(false)).await;
    let queued = client.until(finished).await;
    let EventKind::TurnCompleted { turn } = &queued.last().unwrap().event.event else {
        unreachable!()
    };
    assert!(
        matches!(
            turn.items.first(),
            Some(Item::Known(KnownItem::UserMessage { .. }))
        ),
        "queued user entry must precede its plan: {:?}",
        turn.items
    );
    submit_text(&mut client, thread, "next").await;
    client.until(finished).await;
    let current = snapshot(
        client
            .ok("session/snapshot", json!({"thread_id":thread}))
            .await,
    );
    client
        .ok("session/close", json!({"thread_id":thread}))
        .await;
    let reopened = snapshot(client.ok("session/open", json!({"path":opened.path})).await);
    for snap in [current, reopened] {
        let turns = turns_from_snapshot(&snap);
        assert_eq!(turns.len(), 3);
        let by_turn: Vec<Vec<_>> = turns
            .iter()
            .map(|turn| {
                turn.items
                    .iter()
                    .filter_map(|item| match item {
                        Item::Custom { kind, payload } if kind == tiechui_protocol::PLAN_EVENT => {
                            Some((
                                payload["data"]["source"].as_str().unwrap(),
                                payload["data"]["steps"][0]["status"].as_str().unwrap(),
                            ))
                        }
                        _ => None,
                    })
                    .collect()
            })
            .collect();
        assert_eq!(
            by_turn,
            [
                vec![("agy", "in_progress")],
                vec![("set_plan", "in_progress"), ("set_plan", "completed")],
                vec![],
            ]
        );
        let active: Vec<_> = snap
            .events
            .iter()
            .filter_map(|e| match &e.event {
                EventKind::Extension { name, data } if name == tiechui_protocol::PLAN_EVENT => {
                    data["source"].as_str()
                }
                _ => None,
            })
            .collect();
        assert_eq!(active, ["agy", "set_plan"]);
    }
    assert!(client.finish().await.success());
}

#[tokio::test]
async fn agy_only_requeues_a_batch_refused_before_execution() {
    let fixture = AgyFixture::new();
    fixture.write_scenario(&json!({"turns":[
        {"stopReason":"refusal"},
        {"steps":[{"notify":{"params":{"update":{"sessionUpdate":"agent_message_chunk",
            "content":{"type":"text","text":"already executing"}}}}}],"stopReason":"refusal"}
    ]}));
    let mut client = fixture.client();
    let opened = snapshot(
        client
            .ok("session/open", json!({"cwd":fixture.cwd,"runtime":"agy"}))
            .await,
    );
    let thread = &opened.thread_id.0;
    client
        .ok(
            "session/submit",
            json!({"thread_id":thread,"op":{"kind":"set_queue_paused","paused":true}}),
        )
        .await;
    for text in ["A", "B"] {
        submit_text(&mut client, thread, text).await;
    }
    let events = client
        .until(|e| matches!(e, EventKind::QueueUpdated {follow_up, ..} if follow_up.len() == 2))
        .await;
    let EventKind::QueueUpdated {
        follow_up: queued, ..
    } = &events.last().unwrap().event.event
    else {
        unreachable!()
    };
    let send = json!({"thread_id":thread,"op":{"kind":"send_all_queued","message_id":queued[0].message_id}});
    for executed in [false, true] {
        client.ok("session/submit", send.clone()).await;
        let events = client
            .until(|e| matches!(e, EventKind::TurnCompleted { .. }))
            .await;
        let EventKind::TurnCompleted { turn } = &events.last().unwrap().event.event else {
            unreachable!()
        };
        assert_eq!(turn.status, TurnStatus::Failed);
        let receipts: Vec<_> = turn
            .items
            .iter()
            .filter_map(|item| match item {
                Item::Known(KnownItem::UserMessage {
                    message_id: Some(id),
                    ..
                }) => Some(id),
                _ => None,
            })
            .collect();
        let view = snapshot(
            client
                .ok("session/snapshot", json!({"thread_id":thread}))
                .await,
        );
        let remaining = view
            .events
            .iter()
            .find_map(|e| match &e.event {
                EventKind::QueueUpdated {
                    follow_up,
                    paused: true,
                    ..
                } => Some(follow_up),
                _ => None,
            })
            .unwrap();
        if executed {
            assert_eq!(receipts, [&queued[0].message_id, &queued[1].message_id]);
            assert!(
                remaining.is_empty(),
                "input that reached execution cannot be retried"
            );
        } else {
            assert!(
                receipts.is_empty(),
                "writing session/prompt is not an execution receipt"
            );
            let mut expected = queued.clone();
            for input in &mut expected {
                input.failure = Some("The agent refused the request".into());
            }
            assert_eq!(remaining, &expected);
        }
    }
    let requests = agy_prompts_and_cancels(&fixture);
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[0]["params"]["prompt"],
        json!([{"type":"text","text":"A"},{"type":"text","text":"B"}])
    );
    assert_eq!(requests[1]["params"], requests[0]["params"]);
    assert!(client.finish().await.success());
}

#[tokio::test]
async fn a_rejected_concurrent_agy_prompt_keeps_the_message_in_place() {
    let fixture = AgyFixture::new();
    fixture.write_scenario(&json!({
        "agentCapabilities":{"promptCapabilities":{"concurrent":true}},
        "turns":[
            {"steps":[{"waitCancel":true}]},
            {"stopReason":"refusal"},
            {"error":{"code":-32600,"message":"prompt rejected"}}
        ]
    }));
    let mut client = fixture.client();
    let (thread, turn, mut queued) = queued_agy_turn(&fixture, &mut client).await;
    let send = send_now(&thread, &queued[1]);
    for reason in ["The agent refused the request", "prompt rejected"] {
        queued[1].failure = Some(reason.into());
        client.ok("session/submit", send.clone()).await;
        let events = client
            .until(|e| matches!(e, EventKind::QueueUpdated { steering, .. } if steering.is_empty()))
            .await;
        assert!(
            matches!(&events.last().unwrap().event.event,
            EventKind::QueueUpdated { follow_up, paused:true, .. } if follow_up == &queued),
            "rejected input changed the queue: {events:?}"
        );
        assert!(!events.iter().any(|e| matches!(
            e.event.event,
            EventKind::TurnCompleted { .. }
                | EventKind::ItemCompleted {
                    item: Item::Known(KnownItem::UserMessage { .. }),
                    ..
                }
        )));
    }
    interrupt_queued_turn(&mut client, &thread, &turn).await;
    assert!(client.finish().await.success());
}

#[cfg(all(unix, feature = "workspace"))]
#[tokio::test]
async fn github_agy_matches_a_porcelain_push_by_destination_branch_and_commit() {
    let fixture = AgyFixture::new();
    support::github_path(
        fixture.root.path(),
        r#"
case "$*" in
  'pr list --repo remote/project --head review --state open --json '*)
    echo '[{"number":17,"title":"On the host","url":"https://github.com/remote/project/pull/17","headRefOid":"abcdef0123456789abcdef0123456789abcdef01","headRefName":"review","isCrossRepository":false}]' ;;
  *) exit 1 ;;
esac
"#,
    );
    let step = |id: &str, code: u8| {
        let output = format!(
            "Created At: 2026-12-17\nCompleted At: 2026-12-17\nCommand exited with code {code}.\n\nCommand output:\nTo https://github.com/remote/project.git\n \trefs/heads/topic:refs/heads/review\t1234567..abcdef0\nDone\n"
        );
        json!({"notify":{"params":{"update":{
            "sessionUpdate":"tool_call","toolCallId":id,"name":"run_command","kind":"execute",
            "status":"completed","rawInput":{"CommandLine":"git -C project push --porcelain origin topic:review"},
            "rawOutput":output
        }}}})
    };
    fixture.write_scenario(&json!({"turns":[{"steps":[step("bad",1),step("ok",0)]}]}));
    let mut client = fixture.client();
    let opened = snapshot(
        client
            .ok("session/open", json!({"cwd":fixture.cwd,"runtime":"agy"}))
            .await,
    );
    submit_text(&mut client, &opened.thread_id.0, "go").await;
    let events = tokio::time::timeout(std::time::Duration::from_secs(8), client.until(|event|
        matches!(event, EventKind::Extension { name, .. } if name == "tiechui.github.pull_request")
    )).await.expect("missing agy push");
    let EventKind::Extension { data, .. } = &events.last().unwrap().event.event else {
        unreachable!()
    };
    assert_eq!(data["action"], "pushed");
    assert_eq!(data["pr"]["repo"], "remote/project");
    assert_eq!(data["pr"]["info"]["status"], "stats_missing");
    assert_eq!(data["pr"]["info"]["head_branch"], "review");
    let queries = std::fs::read_to_string(fixture.root.path().join("gh-queries")).unwrap();
    assert_eq!(
        queries
            .lines()
            .filter(|q| q.starts_with("pr list "))
            .count(),
        1
    );
    assert!(client.finish().await.success());
}

#[tokio::test]
async fn runtimes_list_checks_agy_version_gate_and_leaves_conversations_untouched() {
    let fixture = AgyFixture::new();
    let conv_dir = fixture
        .root
        .path()
        .join(".gemini/antigravity-cli/conversations");
    std::fs::create_dir_all(&conv_dir).unwrap();

    let mut missing = fixture.client_without_agy();
    let list = missing.ok("runtimes/list", json!({})).await;
    let agy_missing = runtime_entry(&list, "agy");
    assert_eq!(agy_missing["label"], "Antigravity");
    assert_eq!(agy_missing["available"], false);
    assert!(
        agy_missing["reason"]
            .as_str()
            .unwrap()
            .contains("not on PATH"),
        "{agy_missing}"
    );
    let _ = missing.finish().await;

    fixture.write_scenario(&json!({ "cliVersion": "1.5.1" }));
    let mut old_client = fixture.client_with(
        &[
            ("GEMINI_API_KEY", "secret-gemini"),
            ("GOOGLE_API_KEY", "secret-google"),
        ],
        true,
    );
    let old_list = old_client.ok("runtimes/list", json!({})).await;
    let agy_old = runtime_entry(&old_list, "agy");
    assert_eq!(agy_old["available"], false, "{agy_old}");
    assert_eq!(agy_old["version"], "1.5.1");
    assert_eq!(
        agy_old["path"],
        fixture.agy_binary_path().display().to_string()
    );
    let old_reason = agy_old["reason"].as_str().unwrap();
    assert!(
        old_reason.contains("1.5.1") && old_reason.contains("需要 1.5.2 及以上"),
        "{old_reason}"
    );
    let _ = old_client.finish().await;

    fixture.write_scenario(&json!({ "cliVersion": "1.5.14" }));
    let mut ok_client = fixture.client_with(
        &[
            ("GEMINI_API_KEY", "secret-gemini"),
            ("GOOGLE_API_KEY", "secret-google"),
        ],
        true,
    );
    let ok_list = ok_client.ok("runtimes/list", json!({})).await;
    let agy_ok = runtime_entry(&ok_list, "agy");
    assert_eq!(agy_ok["available"], true, "{agy_ok}");
    assert_eq!(agy_ok["version"], "1.5.14");
    assert_eq!(
        agy_ok["path"],
        fixture.agy_binary_path().display().to_string()
    );
    assert_eq!(agy_ok["capabilities"]["steering"], "queue");
    assert_eq!(agy_ok["capabilities"]["commands"], true);
    assert_eq!(agy_ok["capabilities"]["model"], true);
    assert_eq!(agy_ok["capabilities"]["thinking"], false);
    for op in ["branch", "fork", "rewind"] {
        assert_eq!(agy_ok["capabilities"][op], true, "{op}");
    }
    let _ = ok_client.finish().await;

    let entries: Vec<_> = std::fs::read_dir(&conv_dir).unwrap().collect();
    assert!(
        entries.is_empty(),
        "probe touched conversations: {entries:?}"
    );
    let spawns: Vec<_> = fixture
        .logs()
        .into_iter()
        .filter(|e| e["kind"] == "spawn")
        .collect();
    assert!(!spawns.is_empty());
    for s in spawns {
        assert_eq!(s["argv"], json!(["--version"]));
        assert_eq!(s["env"]["AGY_CLI_DISABLE_AUTO_UPDATE"], "true");
        assert!(s["env"]["GEMINI_API_KEY"].is_null());
        assert!(s["env"]["GOOGLE_API_KEY"].is_null());
    }
}

#[tokio::test]
async fn initialize_rejects_agent_info_version_below_minimum() {
    let fixture = AgyFixture::new();
    fixture.write_scenario(&json!({
        "cliVersion": "1.5.14",
        "agentVersion": "1.5.1",
    }));
    let mut client = fixture.client();
    let err = client
        .call(
            "session/open",
            json!({ "cwd": fixture.cwd, "runtime": "agy" }),
        )
        .await
        .unwrap_err();
    let msg = err["message"].as_str().unwrap_or_default();
    assert!(
        msg.contains("1.5.1") && msg.contains("需要 1.5.2 及以上"),
        "{err}"
    );
    let _ = client.finish().await;
}

#[tokio::test]
async fn permission_modes_map_to_acp_and_yolo_restarts_process_and_resumes_without_duplication() {
    let fixture = AgyFixture::new();
    fixture.write_scenario(&json!({
        "sessionId": "agy-sess-modes",
        "useGlobalTurnCounter": true,
        "resumeError": { "code": -32601, "message": "Method not found" },
        "loadReplayBefore": [
            { "update": { "sessionUpdate": "user_message_chunk", "content": { "type": "text", "text": "turn one" } } },
            { "update": { "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": "replayed answer" } } }
        ],
        "turns": [
            {
                "steps": [
                    {
                        "permission": {
                            "toolCall": {
                                "toolCallId": "call_touch_ok",
                                "title": "touch approved.txt",
                                "kind": "execute",
                                "rawInput": { "CommandLine": "touch approved.txt" }
                            },
                            "options": [
                                { "optionId": "allow_once", "name": "Allow", "kind": "allow_once" },
                                { "optionId": "deny_once", "name": "Deny", "kind": "reject_once" }
                            ]
                        },
                        "echoDecision": true
                    },
                    {
                        "permission": {
                            "toolCall": {
                                "toolCallId": "call_touch_no",
                                "title": "touch denied.txt",
                                "kind": "execute",
                                "rawInput": { "CommandLine": "touch denied.txt" }
                            },
                            "options": [
                                { "optionId": "allow_once", "name": "Allow", "kind": "allow_once" },
                                { "optionId": "deny_once", "name": "Deny", "kind": "reject_once" }
                            ]
                        },
                        "echoDecision": true
                    }
                ]
            },
            {
                "steps": [
                    {
                        "notify": {
                            "params": {
                                "update": {
                                    "sessionUpdate": "agent_message_chunk",
                                    "content": { "type": "text", "text": "yolo turn done" }
                                }
                            }
                        }
                    }
                ]
            }
        ]
    }));

    let mut client = fixture.client();
    let opened = snapshot(
        client
            .ok(
                "session/open",
                json!({ "cwd": fixture.cwd, "runtime": "agy", "mode": "rules" }),
            )
            .await,
    );
    assert_eq!(opened.runtime.as_deref(), Some("agy"));
    assert_eq!(
        opened.capabilities.as_ref().map(|c| c.steering),
        Some(SteeringMode::Queue)
    );
    let thread_id = opened.thread_id.0.clone();

    submit_text(&mut client, &thread_id, "turn one").await;

    let first_approval = client
        .until(|e| matches!(e, EventKind::ApprovalRequested { .. }))
        .await;
    let first_id = first_approval
        .iter()
        .find_map(|e| match &e.event.event {
            EventKind::ApprovalRequested { approval_id, .. } => Some(approval_id.0.clone()),
            _ => None,
        })
        .unwrap();
    client
        .ok(
            "session/submit",
            json!({
                "thread_id": thread_id,
                "op": { "kind": "approval_response", "approval_id": first_id, "decision": { "kind": "allow_once" } }
            }),
        )
        .await;

    let second_approval = client
        .until(|e| matches!(e, EventKind::ApprovalRequested { .. }))
        .await;
    let second_id = second_approval
        .iter()
        .find_map(|e| match &e.event.event {
            EventKind::ApprovalRequested { approval_id, .. } => Some(approval_id.0.clone()),
            _ => None,
        })
        .unwrap();
    client
        .ok(
            "session/submit",
            json!({
                "thread_id": thread_id,
                "op": { "kind": "approval_response", "approval_id": second_id, "decision": { "kind": "deny" } }
            }),
        )
        .await;

    client
        .until(|e| matches!(e, EventKind::TurnCompleted { .. }))
        .await;

    client
        .ok(
            "session/submit",
            json!({
                "thread_id": thread_id,
                "op": { "kind": "run_command", "name": "permissions", "arguments": "auto" }
            }),
        )
        .await;
    client
        .until(|e| {
            matches!(
                e,
                EventKind::Extension { name, data }
                if name == PERMISSION_MODE_EVENT && data == "auto"
            )
        })
        .await;

    let spawns_before_yolo: Vec<_> = fixture
        .logs()
        .into_iter()
        .filter(|e| e["kind"] == "spawn" && e["argv"][0] == "acp")
        .collect();
    assert_eq!(spawns_before_yolo.len(), 1);
    assert_eq!(spawns_before_yolo[0]["argv"], json!(["acp"]));

    client
        .ok(
            "session/submit",
            json!({
                "thread_id": thread_id,
                "op": { "kind": "run_command", "name": "permissions", "arguments": "yolo" }
            }),
        )
        .await;
    client
        .until(|e| {
            matches!(
                e,
                EventKind::Extension { name, data }
                if name == PERMISSION_MODE_EVENT && data == "yolo"
            )
        })
        .await;

    submit_text(&mut client, &thread_id, "turn two").await;
    client
        .until(|e| matches!(e, EventKind::TurnCompleted { .. }))
        .await;

    let snap = snapshot(
        client
            .ok("session/snapshot", json!({ "thread_id": thread_id }))
            .await,
    );
    let turns = turns_from_snapshot(&snap);
    assert_eq!(
        turns.len(),
        2,
        "history must not duplicate on yolo restart: {turns:?}"
    );
    let all_text: String = turns
        .iter()
        .flat_map(|t| &t.items)
        .filter_map(|i| match i {
            Item::Known(KnownItem::AssistantMessage { text, .. }) => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(!all_text.contains("replayed answer"), "{all_text}");
    assert!(all_text.contains("yolo turn done"), "{all_text}");

    client
        .ok(
            "session/submit",
            json!({
                "thread_id": thread_id,
                "op": { "kind": "run_command", "name": "permissions", "arguments": "rules" }
            }),
        )
        .await;
    client
        .until(|e| {
            matches!(
                e,
                EventKind::Extension { name, data }
                if name == PERMISSION_MODE_EVENT && data == "rules"
            )
        })
        .await;

    let logs = fixture.logs();
    let acp_spawns: Vec<_> = logs
        .iter()
        .filter(|e| e["kind"] == "spawn" && e["argv"][0] == "acp")
        .collect();
    assert_eq!(acp_spawns.len(), 3, "{acp_spawns:?}");
    assert_eq!(acp_spawns[0]["argv"], json!(["acp"]));
    assert_eq!(
        acp_spawns[1]["argv"],
        json!(["acp", "--dangerously-skip-permissions"])
    );
    assert_eq!(acp_spawns[2]["argv"], json!(["acp"]));

    let set_modes: Vec<_> = logs
        .iter()
        .filter(|e| e["kind"] == "inbound" && e["msg"]["method"] == "session/set_mode")
        .map(|e| e["msg"]["params"]["modeId"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(set_modes, vec!["accept-edits".to_owned()]);

    let _ = client.finish().await;
}

#[tokio::test]
async fn agy_ask_question_keeps_each_answer_with_its_request_and_reopens_without_cards() {
    let fixture = AgyFixture::new();
    let form = |key: &str, title: &str| {
        json!({
            "mode":"form","message":"Choose one","toolCallId":"ask-1",
            "requestedSchema":{"type":"object","properties":{key:{
                "title":title,"type":"string","oneOf":[
                    {"const":"one","title":"Alpha"},{"const":"two","title":"Beta"}
                ]
            }}}
        })
    };
    let first = json!({"rawFrame":{"jsonrpc":"2.0","id":"first","method":"elicitation/create",
        "params":form("source","Source")}});
    fixture.write_scenario(&json!({"turns":[{"steps":[
        {"notify":{"params":{"update":{"sessionUpdate":"tool_call","toolCallId":"ask-1",
            "name":"ask_question","kind":"other","status":"in_progress"}}}},
        first, first, {"elicitation":form("target","Target")},
        {"notify":{"params":{"update":{"sessionUpdate":"tool_call_update","toolCallId":"ask-1",
            "status":"completed","rawOutput":"answered"}}}}
    ]}]}));
    let mut client = fixture.client();
    let opened = snapshot(
        client
            .ok("session/open", json!({"runtime":"agy","cwd":fixture.cwd}))
            .await,
    );
    let thread = &opened.thread_id.0;
    submit_text(&mut client, thread, "ask").await;
    let events = client
        .until(|e| {
            matches!(e, EventKind::ApprovalRequested {
                request: ApprovalRequest::Questions { questions }, ..
            } if questions[0].header == "Target")
        })
        .await;
    let cards: Vec<_> = events
        .iter()
        .filter_map(|event| match &event.event.event {
            EventKind::ApprovalRequested {
                approval_id,
                request: ApprovalRequest::Questions { questions },
                ..
            } => Some((approval_id.0.clone(), questions[0].header.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(
        cards,
        [
            ("acp-first".to_owned(), "Source".to_owned()),
            ("acp-srv-1".to_owned(), "Target".to_owned())
        ]
    );
    for ((id, _), answer) in cards.into_iter().zip(["Alpha", "Beta"]) {
        for decision in [
            json!({"kind":"accept","content":{"answers":{"q1":{"answers":[answer]}}}}),
            json!({"kind":"cancel"}),
        ] {
            client
                .ok(
                    "session/submit",
                    json!({"thread_id":thread, "op":{
                        "kind":"approval_response","approval_id":id,"decision":decision
                    }}),
                )
                .await;
        }
    }
    let done = client
        .until(|e| matches!(e, EventKind::TurnCompleted { .. }))
        .await;
    assert_eq!(
        done.iter()
            .filter(|e| matches!(e.event.event, EventKind::ApprovalResolved { .. }))
            .count(),
        2
    );
    client
        .ok("session/close", json!({"thread_id":thread}))
        .await;
    let reopened = snapshot(client.ok("session/open", json!({"path":opened.path})).await);
    assert!(
        !reopened
            .events
            .iter()
            .any(|e| matches!(e.event, EventKind::ApprovalRequested { .. }))
    );
    let turns = turns_from_snapshot(&reopened);
    assert_eq!(turns.len(), 1);
    assert_eq!(
        turns[0]
            .items
            .iter()
            .filter(
                |item| matches!(item, Item::Known(KnownItem::ToolCall { id, name, .. })
                if id.0 == "ask-1" && name == "ask_question")
            )
            .count(),
        1
    );
    let answers: Vec<_> = fixture
        .logs()
        .into_iter()
        .filter_map(|entry| {
            let msg = &entry["msg"];
            msg.get("result")
                .map(|result| (msg["id"].clone(), result.clone()))
        })
        .collect();
    assert_eq!(
        answers,
        [
            (
                json!("first"),
                json!({"action":"accept","content":{"source":"one"}})
            ),
            (
                json!("srv-1"),
                json!({"action":"accept","content":{"target":"two"}})
            ),
        ]
    );
}

#[tokio::test]
async fn interaction_permissions_and_form_elicitations_become_question_cards_and_return_answers() {
    let fixture = AgyFixture::new();
    fixture.write_scenario(&json!({
        "turns": [
            {
                "steps": [
                    {
                        "permission": {
                            "toolCall": {
                                "toolCallId": "interaction_9960062f",
                                "title": "Which branch strategy?"
                            },
                            "options": [
                                { "optionId": "opt_rebase", "name": "(Recommended) Rebase", "kind": "allow_once" },
                                { "optionId": "opt_merge", "name": "Merge commit", "kind": "allow_once" }
                            ]
                        },
                        "echoDecision": true
                    },
                    {
                        "elicitation": {
                            "mode": "form",
                            "message": "The agent has a question.",
                            "toolCallId": "call_ask_1",
                            "requestedSchema": {
                                "type": "object",
                                "properties": {
                                    "q1": {
                                        "type": "string",
                                        "title": "Pick one",
                                        "oneOf": [
                                            { "const": "1", "title": "(Recommended) Blue" },
                                            { "const": "2", "title": "Green" }
                                        ]
                                    },
                                    "q1_other": {
                                        "type": "string",
                                        "title": "Other",
                                        "description": "Provide a custom answer if none of the options fit"
                                    }
                                }
                            }
                        },
                        "echoDecision": true
                    },
                    {
                        "elicitation": {
                            "mode": "form",
                            "message": "The agent has a question.",
                            "toolCallId": "call_ask_2",
                            "requestedSchema": {
                                "type": "object",
                                "properties": {
                                    "q1": {
                                        "type": "string",
                                        "title": "Pick one or write in",
                                        "oneOf": [
                                            { "const": "1", "title": "Alpha" },
                                            { "const": "2", "title": "Beta" }
                                        ]
                                    },
                                    "q1_other": {
                                        "type": "string",
                                        "title": "Other"
                                    }
                                }
                            }
                        },
                        "echoDecision": true
                    }
                ]
            }
        ]
    }));

    let mut client = fixture.client();
    let opened = snapshot(
        client
            .ok(
                "session/open",
                json!({ "cwd": fixture.cwd, "runtime": "agy" }),
            )
            .await,
    );
    let thread_id = opened.thread_id.0;
    submit_text(&mut client, &thread_id, "ask me").await;

    let ev1 = client
        .until(|e| matches!(e, EventKind::ApprovalRequested { .. }))
        .await;
    let (id1, qid1) = ev1
        .iter()
        .find_map(|e| match &e.event.event {
            EventKind::ApprovalRequested {
                approval_id,
                request: ApprovalRequest::Questions { questions },
                ..
            } => Some((approval_id.0.clone(), questions[0].id.clone())),
            _ => None,
        })
        .expect("interaction_ permission must map to Questions");
    client
        .ok(
            "session/submit",
            json!({
                "thread_id": thread_id,
                "op": {
                    "kind": "approval_response",
                    "approval_id": id1,
                    "decision": {
                        "kind": "accept",
                        "content": { "answers": { qid1: { "answers": ["Rebase"] } } }
                    }
                }
            }),
        )
        .await;

    let ev2 = client
        .until(|e| matches!(e, EventKind::ApprovalRequested { .. }))
        .await;
    let (id2, q2) = ev2
        .iter()
        .find_map(|e| match &e.event.event {
            EventKind::ApprovalRequested {
                approval_id,
                request: ApprovalRequest::Questions { questions },
                ..
            } => Some((approval_id.0.clone(), questions.clone())),
            _ => None,
        })
        .expect("form elicitation must map to Questions");
    assert_eq!(q2.len(), 1, "q1_other companion folded into q1: {q2:?}");
    client
        .ok(
            "session/submit",
            json!({
                "thread_id": thread_id,
                "op": {
                    "kind": "approval_response",
                    "approval_id": id2,
                    "decision": {
                        "kind": "accept",
                        "content": { "answers": { "q1": { "answers": ["Blue"] } } }
                    }
                }
            }),
        )
        .await;

    let ev3 = client
        .until(|e| matches!(e, EventKind::ApprovalRequested { .. }))
        .await;
    let id3 = ev3
        .iter()
        .find_map(|e| match &e.event.event {
            EventKind::ApprovalRequested {
                approval_id,
                request: ApprovalRequest::Questions { .. },
                ..
            } => Some(approval_id.0.clone()),
            _ => None,
        })
        .unwrap();
    client
        .ok(
            "session/submit",
            json!({
                "thread_id": thread_id,
                "op": {
                    "kind": "approval_response",
                    "approval_id": id3,
                    "decision": {
                        "kind": "accept",
                        "content": { "answers": { "q1": { "answers": ["custom write-in"] } } }
                    }
                }
            }),
        )
        .await;

    client
        .until(|e| matches!(e, EventKind::TurnCompleted { .. }))
        .await;

    let logs = fixture.logs();
    let perm_reply = logs
        .iter()
        .find(|e| e["kind"] == "permission_reply")
        .unwrap();
    assert_eq!(
        perm_reply["reply"]["outcome"],
        json!({ "outcome": "selected", "optionId": "opt_rebase" })
    );
    let elicit_replies: Vec<_> = logs
        .iter()
        .filter(|e| e["kind"] == "elicitation_reply")
        .collect();
    assert_eq!(elicit_replies.len(), 2);
    assert_eq!(
        elicit_replies[0]["reply"],
        json!({ "action": "accept", "content": { "q1": "1" } })
    );
    assert_eq!(
        elicit_replies[1]["reply"],
        json!({ "action": "accept", "content": { "q1_other": "custom write-in" } })
    );
    let _ = client.finish().await;
}

#[tokio::test]
async fn unauthenticated_401_errors_show_login_guidance_without_stack_traces() {
    let fixture = AgyFixture::new();
    fixture.write_scenario(&json!({
        "newError": {
            "code": -32603,
            "message": "Internal error: {\"error\":{\"code\":401,\"message\":\"Request had invalid authentication credentials.\",\"status\":\"UNAUTHENTICATED\"}}\n    at Object.createSession (/dist/server.js:412:19)\n    at processTicksAndRejections (node:internal/process/task_queues:95:5)"
        }
    }));
    let mut client = fixture.client();
    let open_err = client
        .call(
            "session/open",
            json!({ "cwd": fixture.cwd, "runtime": "agy" }),
        )
        .await
        .unwrap_err();
    let msg = open_err["message"].as_str().unwrap_or_default();
    assert!(msg.contains("请在终端运行 agy"), "{open_err}");
    assert!(msg.contains("完成登录"), "{open_err}");
    assert!(!msg.contains("at Object.createSession"), "{open_err}");
    assert!(!msg.contains("UNAUTHENTICATED"), "{open_err}");
    let _ = client.finish().await;

    fixture.write_scenario(&json!({
        "turns": [
            {
                "steps": [
                    {
                        "notify": {
                            "params": {
                                "update": {
                                    "sessionUpdate": "agent_message_chunk",
                                    "content": {
                                        "type": "text",
                                        "text": "⚠ UNAUTHENTICATED (code 401): OAuth token expired\n    at StreamRunner.step (/dist/runner.js:88:11)"
                                    }
                                }
                            }
                        }
                    }
                ]
            }
        ]
    }));
    let mut client2 = fixture.client();
    let opened = snapshot(
        client2
            .ok(
                "session/open",
                json!({ "cwd": fixture.cwd, "runtime": "agy" }),
            )
            .await,
    );
    let thread_id = opened.thread_id.0;
    submit_text(&mut client2, &thread_id, "hi").await;
    let turn_events = client2
        .until(|e| matches!(e, EventKind::TurnCompleted { .. }))
        .await;
    let err_msg = turn_events
        .iter()
        .find_map(|e| match &e.event.event {
            EventKind::Error { message } => Some(message.clone()),
            _ => None,
        })
        .expect("401 chunk must emit Error");
    assert!(err_msg.contains("请在终端运行 agy"), "{err_msg}");
    assert!(err_msg.contains("完成登录"), "{err_msg}");
    assert!(!err_msg.contains("StreamRunner"), "{err_msg}");
    assert_eq!(
        turn_events.last().and_then(|e| match &e.event.event {
            EventKind::TurnCompleted { turn } => Some(turn.status),
            _ => None,
        }),
        Some(TurnStatus::Failed)
    );
    let _ = client2.finish().await;
}

#[tokio::test]
async fn child_env_scrubs_google_keys_sets_disable_auto_update_and_filters_logout_command() {
    let fixture = AgyFixture::new();
    fixture.write_scenario(&json!({
        "commands": [
            { "name": "plan", "description": "Create plan" },
            { "name": "logout", "description": "Sign out" },
            { "name": "/LOGOUT", "description": "Sign out upper" },
            { "name": "goal", "description": "Run until done", "input": { "hint": "<task>" } }
        ]
    }));
    let mut client = fixture.client_with(
        &[
            ("GEMINI_API_KEY", "leak-gemini"),
            ("GOOGLE_API_KEY", "leak-google"),
        ],
        true,
    );
    let opened = snapshot(
        client
            .ok(
                "session/open",
                json!({ "cwd": fixture.cwd, "runtime": "agy" }),
            )
            .await,
    );
    let thread_id = opened.thread_id.0;
    let cmd_events = client
        .until(|e| matches!(e, EventKind::CommandsUpdated { commands } if !commands.is_empty()))
        .await;
    let names: Vec<String> = cmd_events
        .iter()
        .filter_map(|e| match &e.event.event {
            EventKind::CommandsUpdated { commands } if !commands.is_empty() => {
                Some(commands.iter().map(|c| c.name.clone()).collect::<Vec<_>>())
            }
            _ => None,
        })
        .next_back()
        .unwrap();
    assert_eq!(names, vec!["plan", "goal"]);

    client
        .ok(
            "session/submit",
            json!({
                "thread_id": thread_id,
                "op": { "kind": "run_command", "name": "logout", "arguments": "" }
            }),
        )
        .await;
    let err_ev = client.until(|e| matches!(e, EventKind::Error { .. })).await;
    assert!(
        err_ev.iter().any(|e| matches!(
            &e.event.event,
            EventKind::Error { message } if message.contains("logout")
        )),
        "{err_ev:?}"
    );

    submit_text(&mut client, &thread_id, "/Logout now").await;
    let typed = client
        .until(|e| matches!(e, EventKind::TurnCompleted { .. }))
        .await;
    assert!(
        typed.iter().any(|e| matches!(
            &e.event.event,
            EventKind::Error { message } if message == "command /Logout is not available"
        )),
        "{typed:?}"
    );
    assert!(
        !fixture
            .logs()
            .iter()
            .any(|e| e["kind"] == "inbound" && e["msg"]["method"] == "session/prompt"),
        "a filtered command must not reach agy"
    );

    let acp_spawn = fixture
        .logs()
        .into_iter()
        .find(|e| e["kind"] == "spawn" && e["argv"][0] == "acp")
        .unwrap();
    assert_eq!(acp_spawn["env"]["AGY_CLI_DISABLE_AUTO_UPDATE"], "true");
    assert!(acp_spawn["env"]["GEMINI_API_KEY"].is_null());
    assert!(acp_spawn["env"]["GOOGLE_API_KEY"].is_null());
    let _ = client.finish().await;
}

#[tokio::test]
async fn models_fallback_set_model_and_config_update_preserve_native_config() {
    let fixture = AgyFixture::new();
    let config_before = std::fs::read_to_string(fixture.home.join("config.toml")).unwrap();
    fixture.write_scenario(&json!({
        "sessionId": "agy-sess-models",
        "omitSessionModels": true,
        "cliModels": [
            "gemini-4-neon-high\tGemini 4 Neon (High)",
            "gemini-3.8-flash-low\tGemini 3.8 Flash (Low)",
            "claude-opus-5-5-high\tClaude Opus 5.5 (High)"
        ]
    }));

    let mut client = fixture.client();
    let opened = snapshot(
        client
            .ok(
                "session/open",
                json!({ "cwd": fixture.cwd, "runtime": "agy" }),
            )
            .await,
    );
    let thread_id = opened.thread_id.0.clone();
    let session_path = opened.path.clone();

    let model_events = client
        .until(|e| matches!(e, EventKind::ModelsUpdated { models } if models.len() >= 3))
        .await;
    let listed_models = model_events
        .iter()
        .filter_map(|e| match &e.event.event {
            EventKind::ModelsUpdated { models } if models.len() >= 3 => Some(models.clone()),
            _ => None,
        })
        .next_back()
        .unwrap();
    let listed_ids: Vec<&str> = listed_models.iter().map(|m| m.id.as_str()).collect();
    assert_eq!(
        listed_ids,
        vec![
            "gemini-4-neon-high",
            "gemini-3.8-flash-low",
            "claude-opus-5-5-high"
        ]
    );
    assert!(
        listed_models
            .iter()
            .all(|m| m.provider == "agy" && m.thinking_levels.is_empty()),
        "expected provider=\"agy\" and empty thinking_levels for agy models: {listed_models:?}"
    );

    client
        .ok(
            "session/submit",
            json!({
                "thread_id": thread_id,
                "op": { "kind": "set_model", "provider": "agy", "model": "gemini-3.8-flash-low" }
            }),
        )
        .await;
    client
        .until(|e| {
            matches!(
                e,
                EventKind::SessionUpdated { model, .. } if model.id == "gemini-3.8-flash-low"
            )
        })
        .await;

    for (op, feature) in [
        (
            json!({ "kind": "set_runtime_options", "options": { "effort": "high" } }),
            "set_runtime_options",
        ),
        (
            json!({ "kind": "set_thinking", "level": "high" }),
            "set_thinking",
        ),
    ] {
        let err = client
            .call(
                "session/submit",
                json!({ "thread_id": thread_id, "op": op }),
            )
            .await
            .unwrap_err();
        assert_eq!(err["code"], RUNTIME_UNSUPPORTED_CODE);
        assert_eq!(
            err["message"],
            format!("runtime agy does not support {feature}")
        );
        assert_eq!(err["data"], json!({ "runtime": "agy", "feature": feature }));
    }

    client
        .ok(
            "config/update",
            json!({ "key": "model", "value": "agy/gemini-3.8-flash-low" }),
        )
        .await;
    assert_eq!(
        std::fs::read_to_string(fixture.home.join("config.toml")).unwrap(),
        config_before,
        "external runtime model selection must not overwrite native config.toml"
    );
    let bogus_err = client
        .call(
            "config/update",
            json!({ "key": "model", "value": "undeclared_provider/foo" }),
        )
        .await
        .unwrap_err();
    assert!(
        bogus_err["message"]
            .as_str()
            .unwrap_or_default()
            .contains("is not declared"),
        "{bogus_err}"
    );

    client
        .ok("session/close", json!({ "thread_id": thread_id }))
        .await;

    fixture.write_scenario(&json!({
        "sessionId": "agy-sess-models",
        "resumeModels": {
            "currentModelId": "gemini-4-neon-high",
            "availableModels": [
                { "modelId": "gemini-4-neon-high", "name": "Gemini 4 Neon (High)" },
                { "modelId": "gemini-3.8-flash-low", "name": "Gemini 3.8 Flash (Low)" }
            ]
        }
    }));

    let reopened = snapshot(
        client
            .ok("session/open", json!({ "path": session_path }))
            .await,
    );
    let reopened_model = reopened
        .events
        .iter()
        .find_map(|ev| match &ev.event {
            EventKind::SessionUpdated { model, .. } => Some(model.clone()),
            _ => None,
        })
        .unwrap();
    assert_eq!(reopened_model.id, "gemini-3.8-flash-low");
    assert_eq!(reopened_model.provider, "agy");
    assert!(
        reopened_model.thinking_levels.is_empty(),
        "expected empty thinking_levels on reopened agy model: {reopened_model:?}"
    );
    let reopened_models = reopened
        .events
        .iter()
        .filter_map(|ev| match &ev.event {
            EventKind::ModelsUpdated { models } if models.len() == 2 => Some(models),
            _ => None,
        })
        .next_back()
        .expect("reopened agy session should list availableModels");
    assert!(
        reopened_models
            .iter()
            .all(|m| m.provider == "agy" && m.thinking_levels.is_empty()),
        "expected provider=\"agy\" and empty thinking_levels for reopened agy models: {reopened_models:?}"
    );

    let set_model_calls: Vec<_> = fixture
        .logs()
        .into_iter()
        .filter(|e| e["kind"] == "inbound" && e["msg"]["method"] == "session/set_model")
        .map(|e| e["msg"]["params"]["modelId"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(
        set_model_calls,
        vec!["gemini-3.8-flash-low", "gemini-3.8-flash-low"]
    );

    let providers = fixture.home.join("providers.toml");
    let mut declared = std::fs::read_to_string(&providers).unwrap();
    declared.push_str("\n[agy]\nwire = \"openai-completions\"\nbase_url = \"http://127.0.0.1:9\"\napi_key_env = \"TC_AGY_TEST_KEY\"\nmodels = [{ id = \"native\", context_window = 200000, max_output = 4096 }]\n");
    std::fs::write(&providers, declared).unwrap();
    client
        .ok(
            "config/update",
            json!({ "key": "model", "value": "agy/native" }),
        )
        .await;
    assert!(
        std::fs::read_to_string(fixture.home.join("config.toml"))
            .unwrap()
            .contains("model = \"agy/native\""),
        "a declared native provider wins over a runtime id"
    );
    let _ = client.finish().await;
}

#[tokio::test]
async fn an_agy_subagent_completion_without_output_still_accepts_its_late_body() {
    let fixture = AgyFixture::new();
    let update = |fields: serde_json::Value| {
        let mut frame = json!({"sessionUpdate":"tool_call_update","toolCallId":"reader"});
        frame
            .as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
        json!({"notify":{"params":{"update":frame}}})
    };
    let result =
        update(json!({"content":[{"type":"content","content":{"type":"text","text":"found it"}}]}));
    fixture.write_scenario(&json!({"turns":[{
        "steps":[
            update(json!({"sessionUpdate":"tool_call","name":"invoke_subagent","kind":"other",
                "rawInput":{"Role":"Reader","Prompt":"Inspect"},"status":"in_progress"})),
            update(json!({"status":"completed"}))
        ],
        "afterEndTurn":[update(json!({"status":"completed"})),result,result,{"notify":{"params":{"update":{
            "sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Finished."}
        }}}}]
    }]}));
    let mut client = fixture.client();
    let opened = snapshot(
        client
            .ok("session/open", json!({"cwd":fixture.cwd,"runtime":"agy"}))
            .await,
    );
    let thread = &opened.thread_id.0;
    submit_text(&mut client, thread, "inspect").await;
    let mut completions = Vec::new();
    for _ in 0..2 {
        let events = client
            .until(|e| matches!(e, EventKind::TurnCompleted { .. }))
            .await;
        completions.extend(events.iter().filter_map(|event| {
            let EventKind::ItemCompleted { item, .. } = &event.event.event else {
                return None;
            };
            let status = SubagentStatus::from_item(item)?;
            (status.state == SubagentState::Completed).then_some(status.message)
        }));
    }
    assert_eq!(completions, [None, Some("found it".to_owned())]);
    client
        .ok("session/close", json!({"thread_id":thread}))
        .await;
    let reopened = snapshot(client.ok("session/open", json!({"path":opened.path})).await);
    let turns = turns_from_snapshot(&reopened);
    let statuses: Vec<_> = turns
        .iter()
        .flat_map(|turn| &turn.items)
        .filter_map(SubagentStatus::from_item)
        .filter_map(|status| status.message)
        .collect();
    assert_eq!(statuses, ["found it"]);
    let results: Vec<_> = turns
        .iter()
        .flat_map(|turn| &turn.items)
        .filter_map(|item| match item {
            Item::Known(KnownItem::ToolResult {
                call_id, output, ..
            }) if call_id.0 == "reader" => Some(&output["content"][0]["text"]),
            _ => None,
        })
        .collect();
    assert_eq!(results, [&json!("found it")]);
}

#[tokio::test]
async fn agy_late_subagent_result_completes_the_original_call_once_live_and_on_reopen() {
    let fixture = AgyFixture::new();
    let late = json!({"notify":{"params":{"update":{
        "sessionUpdate":"tool_call_update","toolCallId":"sub-late",
        "status":"completed","rawOutput":{"output":"42"}
    }}}});
    fixture.write_scenario(&json!({"turns":[{
        "steps":[{"notify":{"params":{"update":{
            "sessionUpdate":"tool_call","name":"invoke_subagent","toolCallId":"sub-late",
            "kind":"other","status":"in_progress","rawInput":{"Prompt":"Read the version","Role":"Reader"}
        }}}}],
        "afterEndTurn":[late,late]
    }]}));
    let mut client = fixture.client();
    let opened = snapshot(
        client
            .ok("session/open", json!({"cwd":fixture.cwd,"runtime":"agy"}))
            .await,
    );
    let thread = &opened.thread_id.0;
    submit_text(&mut client, thread, "read").await;
    let mut events = client
        .until(|e| matches!(e, EventKind::TurnCompleted { .. }))
        .await;
    events.extend(
        client
            .until(|e| matches!(e, EventKind::TurnCompleted { .. }))
            .await,
    );
    let live = snapshot(
        client
            .ok("session/snapshot", json!({"thread_id":thread}))
            .await,
    );
    client
        .ok("session/close", json!({"thread_id":thread}))
        .await;
    let reopened = snapshot(client.ok("session/open", json!({"path":opened.path})).await);
    for snap in [live, reopened] {
        let turns = turns_from_snapshot(&snap);
        assert_eq!(turns.len(), 2, "{turns:?}");
        let marker = DerivedTurnMarker::from_item(&turns[1].items[0]).unwrap();
        assert_eq!(marker.derived_from, turns[0].id);
        let items = || turns.iter().flat_map(|turn| &turn.items);
        let calls: Vec<_> = items()
            .filter_map(|item| match item {
                Item::Known(KnownItem::ToolCall { id, name, .. }) => {
                    Some((id.0.as_str(), name.as_str()))
                }
                _ => None,
            })
            .collect();
        assert_eq!(calls, [("sub-late", "invoke_subagent")]);
        let results: Vec<_> = items()
            .filter_map(|item| match item {
                Item::Known(KnownItem::ToolResult {
                    call_id, output, ..
                }) => Some((call_id.0.as_str(), &output["content"][0]["text"])),
                _ => None,
            })
            .collect();
        assert_eq!(results, [("sub-late", &json!("42"))]);
        let states: Vec<_> = items().filter_map(SubagentStatus::from_item).collect();
        assert_eq!(states.len(), 2);
        assert_eq!(states[0].state, SubagentState::Running);
        assert_eq!(states[1].state, SubagentState::Completed);
        assert_eq!(states[1].message.as_deref(), Some("42"));
        assert!(states.iter().all(|s| s.agent_id == "sub-late"
            && s.parent_call_id.0 == "sub-late"
            && s.name.as_deref() == Some("Reader")));
    }
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(
                &e.event.event,
                EventKind::ItemCompleted {
                    item: Item::Known(KnownItem::ToolResult { .. }),
                    ..
                }
            ))
            .count(),
        1
    );
}

#[tokio::test]
async fn normalizes_real_agy_tools_subagent_cards_and_reactive_wakeup_across_reopen() {
    let fixture = AgyFixture::new();
    let abs_hello = fixture.cwd.join("src/hello.ts").display().to_string();
    let abs_new = fixture.cwd.join("src/created.ts").display().to_string();
    fixture.write_scenario(&json!({
        "sessionId": "agy-sess-tools",
        "turns": [
            {
                "steps": [
                    {
                        "notify": {
                            "params": {
                                "update": {
                                    "sessionUpdate": "tool_call",
                                    "toolCallId": "call_read_1",
                                    "name": "read_file",
                                    "title": format!("Read {abs_hello}"),
                                    "kind": "read",
                                    "status": "completed",
                                    "locations": [{ "path": abs_hello, "line": 1 }],
                                    "rawInput": { "Path": abs_hello, "StartLine": 1, "EndLine": 5 },
                                    "content": [{ "type": "content", "content": { "type": "text", "text": "1: export const x = 1;" } }]
                                }
                            }
                        }
                    },
                    {
                        "notify": {
                            "params": {
                                "update": {
                                    "sessionUpdate": "tool_call",
                                    "toolCallId": "call_edit_1",
                                    "name": "edit_file",
                                    "title": format!("Edit {abs_hello}"),
                                    "kind": "edit",
                                    "status": "completed",
                                    "locations": [{ "path": abs_hello }],
                                    "rawInput": { "Path": abs_hello, "Target": "x = 1", "Replacement": "x = 2" },
                                    "rawOutput": {},
                                    "content": [{ "type": "diff", "path": abs_hello, "oldText": "export const x = 1;\n", "newText": "export const x = 2;\n" }]
                                }
                            }
                        }
                    },
                    {
                        "notify": {
                            "params": {
                                "update": {
                                    "sessionUpdate": "tool_call",
                                    "toolCallId": "call_write_1",
                                    "name": "write_file",
                                    "title": format!("Write {abs_new}"),
                                    "kind": "edit",
                                    "status": "completed",
                                    "locations": [{ "path": abs_new }],
                                    "rawInput": { "Path": abs_new, "Content": "export const y = 3;\n", "Overwrite": true },
                                    "rawOutput": {},
                                    "content": [{ "type": "diff", "path": abs_new, "oldText": "", "newText": "export const y = 3;\n" }]
                                }
                            }
                        }
                    },
                    {
                        "notify": {
                            "params": {
                                "update": {
                                    "sessionUpdate": "tool_call",
                                    "toolCallId": "call_cmd_1",
                                    "name": "run_command",
                                    "title": "printf 'AGY_OK\\n'",
                                    "kind": "execute",
                                    "status": "completed",
                                    "rawInput": { "CommandLine": "printf 'AGY_OK\\n'", "WaitMsBeforeAsync": 5000, "toolSummary": "Print ok" },
                                    "rawOutput": "Created At: 2026-11-22T13:09:49+08:00\nCompleted At: 2026-11-22T13:09:49+08:00\nCommand exited with code 0.\n\nCommand output:\nAGY_OK\r\n",
                                    "content": [{ "type": "content", "content": { "type": "text", "text": "Created At: 2026-11-22T13:09:49+08:00\nCompleted At: 2026-11-22T13:09:49+08:00\nCommand exited with code 0.\n\nCommand output:\nAGY_OK\r\n" } }]
                                }
                            }
                        }
                    },
                    {
                        "notify": {
                            "params": {
                                "update": {
                                    "sessionUpdate": "tool_call",
                                    "toolCallId": "call_sub_1",
                                    "name": "invoke_subagent",
                                    "title": "Run invoke_subagent",
                                    "kind": "other",
                                    "status": "in_progress",
                                    "rawInput": { "Prompt": "Reply PONG_SUB", "Role": "Tiny Ping", "TypeName": "research" }
                                }
                            }
                        }
                    },
                    {
                        "notify": {
                            "params": {
                                "update": {
                                    "sessionUpdate": "tool_call_update",
                                    "toolCallId": "call_sub_1",
                                    "status": "completed",
                                    "rawOutput": "PONG_SUB",
                                    "content": [{ "type": "content", "content": { "type": "text", "text": "PONG_SUB" } }]
                                }
                            }
                        }
                    },
                    {
                        "notify": {
                            "params": {
                                "update": {
                                    "sessionUpdate": "agent_message_chunk",
                                    "content": { "type": "text", "text": "All done." }
                                }
                            }
                        }
                    }
                ],
                "afterEndTurn": [
                    { "sleepMs": 40 },
                    {
                        "notify": {
                            "params": {
                                "update": {
                                    "sessionUpdate": "agent_message_chunk",
                                    "content": { "type": "text", "text": "Background wakeup output." }
                                }
                            }
                        }
                    }
                ]
            }
        ]
    }));

    let mut client = fixture.client();
    let opened = snapshot(
        client
            .ok(
                "session/open",
                json!({ "cwd": fixture.cwd, "runtime": "agy" }),
            )
            .await,
    );
    let thread_id = opened.thread_id.0.clone();
    let session_path = opened.path.clone();

    submit_text(&mut client, &thread_id, "run tools and subagent").await;

    let first_turn_events = client
        .until(|e| matches!(e, EventKind::TurnCompleted { .. }))
        .await;
    let saw_running_subagent = first_turn_events.iter().any(|e| match &e.event.event {
        EventKind::ItemCompleted { item, .. } => serde_json::to_value(item)
            .ok()
            .is_some_and(|v| v["kind"] == "runtime.subagent_status" && v["state"] == "running"),
        _ => false,
    });
    assert!(saw_running_subagent, "subagent must report running first");

    client
        .until(|e| matches!(e, EventKind::TurnCompleted { .. }))
        .await;

    let live_snap = snapshot(
        client
            .ok("session/snapshot", json!({ "thread_id": thread_id }))
            .await,
    );
    let live_turns = turns_from_snapshot(&live_snap);
    assert_eq!(live_turns.len(), 2, "{live_turns:?}");

    let root_items = &live_turns[0].items;
    let find_call = |id: &str| {
        root_items.iter().find_map(|item| match item {
            Item::Known(KnownItem::ToolCall {
                id: cid,
                name,
                arguments,
            }) if cid.0 == id => Some((name.as_str(), arguments)),
            _ => None,
        })
    };
    let find_result = |call_id: &str| {
        root_items.iter().find_map(|item| match item {
            Item::Known(KnownItem::ToolResult {
                call_id: cid,
                output,
                is_error,
                ..
            }) if cid.0 == call_id => Some((output, *is_error)),
            _ => None,
        })
    };

    let (read_name, read_args) = find_call("call_read_1").unwrap();
    assert_eq!(read_name, "read");
    assert_eq!(read_args["path"], "src/hello.ts");

    let (edit_name, edit_args) = find_call("call_edit_1").unwrap();
    assert_eq!(edit_name, "edit");
    assert_eq!(edit_args["path"], "src/hello.ts");
    let (edit_out, edit_err) = find_result("call_edit_1").unwrap();
    assert!(!edit_err);
    assert_eq!(edit_out["content"][0]["text"], "");

    let (write_name, write_args) = find_call("call_write_1").unwrap();
    assert_eq!(write_name, "write");
    assert_eq!(write_args["path"], "src/created.ts");
    assert_eq!(write_args["content"], "export const y = 3;\n");

    let (bash_name, bash_args) = find_call("call_cmd_1").unwrap();
    assert_eq!(bash_name, "bash");
    assert_eq!(bash_args["command"], "printf 'AGY_OK\\n'");
    let (bash_out, bash_err) = find_result("call_cmd_1").unwrap();
    assert!(!bash_err);
    assert_eq!(bash_out["content"][0]["text"], "AGY_OK");

    let sub_status: SubagentStatus = root_items
        .iter()
        .find_map(|item| {
            let val = serde_json::to_value(item).ok()?;
            (val["kind"] == "runtime.subagent_status")
                .then(|| serde_json::from_value(val).ok())
                .flatten()
        })
        .expect("subagent status item must exist");
    assert_eq!(sub_status.parent_call_id.0, "call_sub_1");
    assert_eq!(sub_status.name.as_deref(), Some("Tiny Ping"));
    assert_eq!(sub_status.state, SubagentState::Completed);
    assert_eq!(sub_status.message.as_deref(), Some("PONG_SUB"));

    let derived_marker: DerivedTurnMarker =
        serde_json::from_value(serde_json::to_value(&live_turns[1].items[0]).unwrap()).unwrap();
    assert_eq!(derived_marker.derived_from, live_turns[0].id);
    assert_eq!(derived_marker.reason, DerivedReason::Runtime);

    client
        .ok("session/close", json!({ "thread_id": thread_id }))
        .await;
    let reopened = snapshot(
        client
            .ok("session/open", json!({ "path": session_path }))
            .await,
    );
    let reopened_turns = turns_from_snapshot(&reopened);
    assert_eq!(reopened_turns.len(), 2);
    let shape = |turns: &[Turn]| {
        turns
            .iter()
            .map(|t| {
                (
                    t.status,
                    t.items
                        .iter()
                        .map(|i| {
                            serde_json::to_value(i).unwrap()["kind"]
                                .as_str()
                                .unwrap()
                                .to_owned()
                        })
                        .collect::<Vec<_>>(),
                )
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(shape(&reopened_turns), shape(&live_turns));

    let _ = client.finish().await;
}

#[tokio::test]
async fn session_open_strips_runtime_prefix_from_initial_model_and_persists_across_reopen() {
    let fixture = AgyFixture::new();
    fixture.write_scenario(&json!({
        "sessionId": "agy-sess-initial-model",
        "resumeModels": {
            "currentModelId": "gemini-4-neon-high",
            "availableModels": [
                { "modelId": "gemini-4-neon-high", "name": "Gemini 4 Neon (High)" },
                { "modelId": "claude-opus-5-5-high", "name": "Claude Opus 5.5 (High)" }
            ]
        }
    }));

    let mut client = fixture.client();
    let opened = snapshot(
        client
            .ok(
                "session/open",
                json!({
                    "cwd": fixture.cwd,
                    "runtime": "agy",
                    "model": "agy/claude-opus-5-5-high"
                }),
            )
            .await,
    );
    let initial_model = opened
        .events
        .iter()
        .find_map(|ev| match &ev.event {
            EventKind::SessionUpdated { model, .. } => Some(model.id.clone()),
            _ => None,
        })
        .unwrap();
    assert_eq!(initial_model, "claude-opus-5-5-high");

    let session_path = opened.path.clone();
    client
        .ok("session/close", json!({ "thread_id": opened.thread_id }))
        .await;

    let reopened = snapshot(
        client
            .ok("session/open", json!({ "path": session_path }))
            .await,
    );
    let reopened_model = reopened
        .events
        .iter()
        .find_map(|ev| match &ev.event {
            EventKind::SessionUpdated { model, .. } => Some(model.id.clone()),
            _ => None,
        })
        .unwrap();
    assert_eq!(reopened_model, "claude-opus-5-5-high");

    let set_model_ids: Vec<String> = fixture
        .logs()
        .into_iter()
        .filter(|e| e["kind"] == "inbound" && e["msg"]["method"] == "session/set_model")
        .map(|e| e["msg"]["params"]["modelId"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(
        set_model_ids,
        vec![
            "claude-opus-5-5-high".to_owned(),
            "claude-opus-5-5-high".to_owned()
        ]
    );

    let _ = client.finish().await;
}

fn session_model(snap: &tiechui_protocol::app::Snapshot) -> String {
    snap.events
        .iter()
        .find_map(|ev| match &ev.event {
            EventKind::SessionUpdated { model, .. } => Some(model.id.clone()),
            _ => None,
        })
        .unwrap()
}

#[tokio::test]
async fn reopen_with_an_unavailable_model_warns_and_records_the_model_in_use() {
    let fixture = AgyFixture::new();
    let neon = json!({ "modelId": "gemini-4-neon-high", "name": "Gemini 4 Neon (High)" });
    let opus = json!({ "modelId": "claude-opus-5-5-high", "name": "Claude Opus 5.5 (High)" });
    let flash = json!({ "modelId": "gemini-3.8-flash-low", "name": "Gemini 3.8 Flash (Low)" });
    fixture.write_scenario(&json!({
        "sessionId": "agy-sess-stale-model",
        "models": { "currentModelId": "gemini-4-neon-high", "availableModels": [neon, opus] }
    }));
    let mut client = fixture.client();
    let opened = snapshot(
        client
            .ok(
                "session/open",
                json!({ "cwd": fixture.cwd, "runtime": "agy", "model": "agy/claude-opus-5-5-high" }),
            )
            .await,
    );
    assert_eq!(session_model(&opened), "claude-opus-5-5-high");
    client
        .ok("session/close", json!({ "thread_id": opened.thread_id }))
        .await;

    fixture.write_scenario(&json!({
        "sessionId": "agy-sess-stale-model",
        "resumeModels": { "currentModelId": "gemini-4-neon-high", "availableModels": [neon, flash] }
    }));
    let reopened = snapshot(
        client
            .ok("session/open", json!({ "path": opened.path }))
            .await,
    );
    assert_eq!(session_model(&reopened), "gemini-4-neon-high");
    client
        .until(|e| {
            matches!(
                e,
                EventKind::Error { message }
                if message == "agy model claude-opus-5-5-high is not available; using gemini-4-neon-high"
            )
        })
        .await;
    client
        .ok("session/close", json!({ "thread_id": reopened.thread_id }))
        .await;

    fixture.write_scenario(&json!({
        "sessionId": "agy-sess-stale-model",
        "resumeModels": { "currentModelId": "gemini-3.8-flash-low", "availableModels": [neon, flash] },
        "setModelError": { "code": -32603, "message": "model quota exhausted" }
    }));
    let third = snapshot(
        client
            .ok("session/open", json!({ "path": opened.path }))
            .await,
    );
    assert_eq!(session_model(&third), "gemini-3.8-flash-low");
    client
        .until(|e| {
            matches!(
                e,
                EventKind::Error { message }
                if message == "agy model gemini-4-neon-high is not available (agy session/set_model: model quota exhausted); using gemini-3.8-flash-low"
            )
        })
        .await;

    let set_model_ids: Vec<String> = fixture
        .logs()
        .into_iter()
        .filter(|e| e["kind"] == "inbound" && e["msg"]["method"] == "session/set_model")
        .map(|e| e["msg"]["params"]["modelId"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(
        set_model_ids,
        ["claude-opus-5-5-high", "gemini-4-neon-high"]
    );
    let _ = client.finish().await;
}

#[tokio::test]
async fn yolo_restart_reports_an_error_instead_of_starting_a_new_session_when_resume_fails() {
    let fixture = AgyFixture::new();
    fixture.write_scenario(&json!({
        "sessionId": "agy-sess-restart-lost",
        "resumeError": { "code": -32002, "message": "session not found" }
    }));
    let mut client = fixture.client();
    let opened = snapshot(
        client
            .ok(
                "session/open",
                json!({ "cwd": fixture.cwd, "runtime": "agy", "mode": "rules" }),
            )
            .await,
    );
    client
        .ok(
            "session/submit",
            json!({
                "thread_id": opened.thread_id,
                "op": { "kind": "run_command", "name": "permissions", "arguments": "yolo" }
            }),
        )
        .await;
    let events = client.until(|e| matches!(e, EventKind::Error { .. })).await;
    assert!(
        events.iter().any(|e| matches!(
            &e.event.event,
            EventKind::Error { message } if message == "agy could not resume session agy-sess-restart-lost"
        )),
        "{events:?}"
    );
    assert!(
        !events.iter().any(|e| matches!(
            &e.event.event,
            EventKind::Extension { name, data } if name == PERMISSION_MODE_EVENT && data == "yolo"
        )),
        "{events:?}"
    );
    let logs = fixture.logs();
    let inbound = |method: &str| {
        logs.iter()
            .filter(|e| e["kind"] == "inbound" && e["msg"]["method"] == method)
            .count()
    };
    assert_eq!(inbound("session/resume"), 1);
    assert_eq!(inbound("session/new"), 1);
    let _ = client.finish().await;
}

#[tokio::test]
async fn replays_sanitized_recorded_agy_1_5_14_frames_end_to_end() {
    let fixture = AgyFixture::new();
    let raw_fixture = include_str!("fixtures/agy-1.5.14-recorded.json");
    let cwd_str = fixture.cwd.display().to_string().replace('\\', "/");
    let hydrated = raw_fixture.replace("__WORKSPACE__", &cwd_str);
    let parsed: serde_json::Value = serde_json::from_str(&hydrated).unwrap();
    fixture.write_scenario(&parsed);

    let mut client = fixture.client();
    let opened = snapshot(
        client
            .ok(
                "session/open",
                json!({ "cwd": fixture.cwd, "runtime": "agy" }),
            )
            .await,
    );
    let thread_id = opened.thread_id.0.clone();

    let cmd_ev = client
        .until(|e| matches!(e, EventKind::CommandsUpdated { commands } if !commands.is_empty()))
        .await;
    let cmd_names: Vec<String> = cmd_ev
        .iter()
        .filter_map(|e| match &e.event.event {
            EventKind::CommandsUpdated { commands } if !commands.is_empty() => {
                Some(commands.iter().map(|c| c.name.clone()).collect::<Vec<_>>())
            }
            _ => None,
        })
        .next_back()
        .unwrap();
    assert!(cmd_names.contains(&"goal".to_owned()));
    assert!(cmd_names.contains(&"swarm".to_owned()));
    assert!(!cmd_names.contains(&"logout".to_owned()));

    submit_text(&mut client, &thread_id, "run recorded turn 1").await;

    for _ in 0..2 {
        let asked = client
            .until(|e| matches!(e, EventKind::ApprovalRequested { .. }))
            .await;
        let aid = asked
            .iter()
            .find_map(|e| match &e.event.event {
                EventKind::ApprovalRequested { approval_id, .. } => Some(approval_id.0.clone()),
                _ => None,
            })
            .unwrap();
        client
            .ok(
                "session/submit",
                json!({
                    "thread_id": thread_id,
                    "op": {
                        "kind": "approval_response",
                        "approval_id": aid,
                        "decision": { "kind": "allow_once" }
                    }
                }),
            )
            .await;
    }

    let t1_events = client
        .until(|e| matches!(e, EventKind::TurnCompleted { .. }))
        .await;
    assert!(t1_events.iter().any(|e| matches!(
        &e.event.event,
        EventKind::TokenUsageUpdated { last, .. }
            if last.input == 16061 && last.output == 832 && last.cache_read == 21432 && last.reasoning == 465
    )));

    submit_text(&mut client, &thread_id, "run recorded subagent turn").await;
    client
        .until(|e| matches!(e, EventKind::TurnCompleted { .. }))
        .await;
    client
        .until(|e| matches!(e, EventKind::TurnCompleted { .. }))
        .await;

    let snap = snapshot(
        client
            .ok("session/snapshot", json!({ "thread_id": thread_id }))
            .await,
    );
    let turns = turns_from_snapshot(&snap);
    assert_eq!(turns.len(), 3, "{turns:?}");
    assert!(turns[0].items.iter().any(|i| matches!(
        i,
        Item::Known(KnownItem::ToolCall { name, arguments, .. })
            if name == "read" && arguments["path"] == "src/hello.ts"
    )));
    assert!(turns[0].items.iter().any(|i| matches!(
        i,
        Item::Known(KnownItem::ToolResult { output, is_error: false, .. })
            if output["content"][0]["text"] == "AGY_A2_OK"
    )));
    assert!(turns[1].items.iter().any(|i| {
        SubagentStatus::from_item(i).is_some_and(|s| {
            s.name.as_deref() == Some("Repo Inspector") && s.state == SubagentState::Completed
        })
    }));
    assert!(turns[2].items.iter().any(|i| matches!(
        i,
        Item::Known(KnownItem::AssistantMessage { text, .. }) if text.contains("MAGIC_IS_42")
    )));

    let _ = client.finish().await;
}

#[cfg(unix)]
fn pid_alive(pid: i32) -> bool {
    // SAFETY: signal 0 only checks process existence without delivering a signal.
    unsafe { libc::kill(pid, 0) == 0 }
}

#[cfg(unix)]
async fn wait_pid_gone(pid: i32) -> bool {
    for _ in 0..80 {
        if !pid_alive(pid) {
            return true;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    false
}

#[tokio::test]
async fn interrupt_cancels_turn_reaps_grandchild_on_close_and_crash_emits_session_closed() {
    let fixture = AgyFixture::new();
    fixture.write_scenario(&json!({
        "turns": [
            {
                "steps": [
                    { "spawnChild": true },
                    {
                        "notify": {
                            "params": {
                                "update": {
                                    "sessionUpdate": "tool_call",
                                    "toolCallId": "call_long",
                                    "name": "run_command",
                                    "kind": "execute",
                                    "status": "in_progress",
                                    "rawInput": { "CommandLine": "node -e 'setInterval(()=>{},1000)'" }
                                }
                            }
                        }
                    },
                    { "waitCancel": true }
                ]
            }
        ]
    }));

    let mut client = fixture.client();
    let opened = snapshot(
        client
            .ok(
                "session/open",
                json!({ "cwd": fixture.cwd, "runtime": "agy" }),
            )
            .await,
    );
    let thread_id = opened.thread_id.0.clone();

    submit_text(&mut client, &thread_id, "run long child").await;
    let started = client
        .until(|e| {
            matches!(
                e,
                EventKind::ItemStarted {
                    item: Item::Known(KnownItem::ToolCall { .. }),
                    ..
                }
            )
        })
        .await;
    let turn_id = started
        .iter()
        .find_map(|e| match &e.event.event {
            EventKind::TurnStarted { turn } => Some(turn.id.0.clone()),
            _ => None,
        })
        .unwrap();

    client
        .ok(
            "session/submit",
            json!({
                "thread_id": thread_id,
                "op": { "kind": "run_command", "name": "permissions", "arguments": "yolo" }
            }),
        )
        .await;
    let reject_ev = client
        .until(|e| matches!(e, EventKind::Error { message } if message.contains("while a turn or approval is active")))
        .await;
    assert!(!reject_ev.is_empty());

    #[cfg(unix)]
    let (agy_pid, grandchild_pid) = {
        let logs = fixture.logs();
        let agy_pid = logs
            .iter()
            .find(|e| e["kind"] == "spawn" && e["argv"][0] == "acp")
            .and_then(|e| e["pid"].as_i64())
            .unwrap() as i32;
        let grandchild_pid = logs
            .iter()
            .find(|e| e["kind"] == "grandchild")
            .and_then(|e| e["pid"].as_i64())
            .unwrap() as i32;
        assert!(pid_alive(agy_pid) && pid_alive(grandchild_pid));
        (agy_pid, grandchild_pid)
    };

    client
        .ok(
            "session/submit",
            json!({
                "thread_id": thread_id,
                "op": { "kind": "interrupt", "turn_id": turn_id }
            }),
        )
        .await;
    let interrupted = client
        .until(|e| matches!(e, EventKind::TurnCompleted { .. }))
        .await;
    assert_eq!(
        interrupted.last().and_then(|e| match &e.event.event {
            EventKind::TurnCompleted { turn } => Some(turn.status),
            _ => None,
        }),
        Some(TurnStatus::Interrupted)
    );

    client
        .ok("session/close", json!({ "thread_id": thread_id }))
        .await;
    let _ = client.finish().await;

    #[cfg(unix)]
    {
        assert!(
            wait_pid_gone(agy_pid).await,
            "agy acp process {agy_pid} survived close"
        );
        assert!(
            wait_pid_gone(grandchild_pid).await,
            "grandchild process {grandchild_pid} survived close"
        );
    }

    fixture.write_scenario(&json!({
        "turns": [
            {
                "steps": [
                    { "crashCode": 1, "crashStderr": "unexpected crash" }
                ]
            }
        ]
    }));
    let mut crash_client = fixture.client();
    let crash_opened = snapshot(
        crash_client
            .ok(
                "session/open",
                json!({ "cwd": fixture.cwd, "runtime": "agy" }),
            )
            .await,
    );
    let crash_thread = crash_opened.thread_id.0;
    submit_text(&mut crash_client, &crash_thread, "trigger crash").await;
    let closed_note = crash_client.until_notification("session/closed").await;
    assert_eq!(closed_note["params"]["thread_id"], crash_thread);
    assert!(
        closed_note["params"]["error"]
            .as_str()
            .unwrap_or_default()
            .contains("agy exited"),
        "{closed_note}"
    );
    let _ = crash_client.finish().await;
}

#[cfg(unix)]
#[tokio::test]
async fn detached_background_run_command_is_reaped_on_session_close() {
    let fixture = AgyFixture::new();
    fixture.write_scenario(&json!({
        "turns": [
            {
                "steps": [
                    { "spawnDetachedChild": true },
                    {
                        "notify": {
                            "params": {
                                "update": {
                                    "sessionUpdate": "tool_call",
                                    "toolCallId": "call_bg_cmd",
                                    "name": "run_command",
                                    "kind": "execute",
                                    "status": "completed",
                                    "rawInput": { "CommandLine": "daemon", "IsDaemon": true },
                                    "rawOutput": { "stdout": "running", "exitCode": 0 }
                                }
                            }
                        }
                    }
                ],
                "stopReason": "end_turn"
            }
        ]
    }));

    let mut client = fixture.client();
    let opened = snapshot(
        client
            .ok(
                "session/open",
                json!({ "cwd": fixture.cwd, "runtime": "agy" }),
            )
            .await,
    );
    let thread_id = opened.thread_id.0;

    submit_text(&mut client, &thread_id, "start detached daemon").await;
    client
        .until(|e| matches!(e, EventKind::TurnCompleted { .. }))
        .await;

    let logs = fixture.logs();
    let agy_pid = logs
        .iter()
        .find(|e| e["kind"] == "spawn" && e["argv"][0] == "acp")
        .and_then(|e| e["pid"].as_i64())
        .unwrap() as i32;
    let detached_pid = logs
        .iter()
        .find(|e| e["kind"] == "detached_grandchild")
        .and_then(|e| e["pid"].as_i64())
        .unwrap() as i32;
    assert!(pid_alive(agy_pid) && pid_alive(detached_pid));
    // SAFETY: getpgid queries process group ID without mutating process state.
    let agy_pgid = unsafe { libc::getpgid(agy_pid) };
    let detached_pgid = unsafe { libc::getpgid(detached_pid) };
    assert_ne!(
        agy_pgid, detached_pgid,
        "detached run_command child must live in its own process group"
    );

    client
        .ok("session/close", json!({ "thread_id": thread_id }))
        .await;
    let _ = client.finish().await;

    assert!(
        wait_pid_gone(agy_pid).await,
        "agy acp process {agy_pid} survived session/close"
    );
    assert!(
        wait_pid_gone(detached_pid).await,
        "detached background command {detached_pid} survived session/close"
    );
}

#[tokio::test]
async fn local_skills_are_classified_as_skills_and_literal_dollar_submission_reaches_agy() {
    let fixture = AgyFixture::new();
    std::fs::create_dir_all(fixture.cwd.join(".agents/skills/my-local-skill")).unwrap();
    std::fs::write(
        fixture.cwd.join(".agents/skills/my-local-skill/SKILL.md"),
        "---\nname: my-local-skill\ndescription: Local workspace skill\n---\nbody\n",
    )
    .unwrap();
    std::fs::create_dir_all(fixture.cwd.join(".agents/skills/plan")).unwrap();
    std::fs::write(
        fixture.cwd.join(".agents/skills/plan/SKILL.md"),
        "---\nname: plan\ndescription: Colliding local plan skill\n---\nbody\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        std::fs::create_dir_all(fixture.cwd.join(".agents/skills/fifo-skill")).unwrap();
        let fifo = std::ffi::CString::new(
            fixture
                .cwd
                .join(".agents/skills/fifo-skill/SKILL.md")
                .to_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
    }
    std::fs::create_dir_all(fixture.cwd.join(".agent/skills/renamed_dir")).unwrap();
    std::fs::write(
        fixture.cwd.join(".agent/skills/renamed_dir/SKILL.md"),
        "---\nname: frontmatter-skill\ndescription: Frontmatter renamed skill\n---\nbody\n",
    )
    .unwrap();
    std::fs::create_dir_all(
        fixture
            .root
            .path()
            .join(".gemini/config/skills/global-skill"),
    )
    .unwrap();
    std::fs::write(
        fixture
            .root
            .path()
            .join(".gemini/config/skills/global-skill/SKILL.md"),
        "# global skill without frontmatter\n",
    )
    .unwrap();

    fixture.write_scenario(&json!({
        "commands": [
            { "name": "plan", "description": "Plan mode" },
            { "name": "goal", "description": "Run until done" },
            { "name": "logout", "description": "Sign out" },
            { "name": "my-local-skill", "description": "Local workspace skill" },
            { "name": "frontmatter-skill", "description": "Frontmatter renamed skill" },
            { "name": "global-skill", "description": "Global skill" }
        ],
        "turns": [
            {
                "steps": [{
                    "notify": { "params": { "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": "skill ran 1" }
                    }}}
                }],
                "stopReason": "end_turn"
            },
            {
                "steps": [{
                    "notify": { "params": { "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": "skill ran 2" }
                    }}}
                }],
                "stopReason": "end_turn"
            },
            {
                "steps": [{
                    "notify": { "params": { "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": "plan ran" }
                    }}}
                }],
                "stopReason": "end_turn"
            }
        ]
    }));

    let mut client = fixture.client();
    let opened = snapshot(
        client
            .ok(
                "session/open",
                json!({ "cwd": fixture.cwd, "runtime": "agy" }),
            )
            .await,
    );
    let thread_id = opened.thread_id.0;

    let cmd_events = client
        .until(|e| matches!(e, EventKind::CommandsUpdated { commands } if !commands.is_empty()))
        .await;
    let commands = cmd_events
        .iter()
        .filter_map(|e| match &e.event.event {
            EventKind::CommandsUpdated { commands } if !commands.is_empty() => {
                Some(commands.clone())
            }
            _ => None,
        })
        .next_back()
        .unwrap();
    let classified: Vec<(String, CommandKind)> = commands
        .iter()
        .map(|cmd| (cmd.name.clone(), cmd.kind))
        .collect();
    assert_eq!(
        classified,
        vec![
            ("plan".into(), CommandKind::Command),
            ("goal".into(), CommandKind::Command),
            ("my-local-skill".into(), CommandKind::Skill),
            ("frontmatter-skill".into(), CommandKind::Skill),
            ("global-skill".into(), CommandKind::Skill),
        ]
    );

    submit_text(&mut client, &thread_id, "$my-local-skill check src").await;
    client
        .until(|e| matches!(e, EventKind::TurnCompleted { .. }))
        .await;

    client
        .ok(
            "session/submit",
            json!({
                "thread_id": thread_id,
                "op": { "kind": "run_command", "name": "frontmatter-skill", "arguments": "now" }
            }),
        )
        .await;
    client
        .until(|e| matches!(e, EventKind::TurnCompleted { .. }))
        .await;

    client
        .ok(
            "session/submit",
            json!({
                "thread_id": thread_id,
                "op": { "kind": "run_command", "name": "plan", "arguments": "keep slash" }
            }),
        )
        .await;
    client
        .until(|e| matches!(e, EventKind::TurnCompleted { .. }))
        .await;

    let prompts: Vec<String> = fixture
        .logs()
        .into_iter()
        .filter(|entry| entry["kind"] == "inbound" && entry["msg"]["method"] == "session/prompt")
        .filter_map(|entry| {
            entry["msg"]["params"]["prompt"][0]["text"]
                .as_str()
                .map(str::to_owned)
        })
        .collect();
    assert_eq!(
        prompts,
        vec![
            "$my-local-skill check src".to_owned(),
            "$frontmatter-skill now".to_owned(),
            "/plan keep slash".to_owned(),
        ]
    );

    client
        .ok("session/close", json!({ "thread_id": thread_id }))
        .await;
    let _ = client.finish().await;
}
