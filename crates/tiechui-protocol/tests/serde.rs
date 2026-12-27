use std::fmt::Debug;

use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use tiechui_protocol::{rpc::*, *};

fn round_trip<T: Serialize + DeserializeOwned + PartialEq + Debug>(value: &T) -> Value {
    let json = serde_json::to_value(value).expect("fixture serializes");
    let decoded: T = serde_json::from_value(json.clone()).expect("fixture deserializes");
    assert_eq!(&decoded, value);
    json
}

fn input() -> Vec<InputContent> {
    vec![
        InputContent::Text {
            text: "hello 世界".into(),
        },
        InputContent::Image {
            mime_type: "image/png".into(),
            data: "AA==".into(),
        },
    ]
}

fn item() -> Item {
    Item::Known(KnownItem::AssistantMessage {
        id: ItemId("item-1".into()),
        text: "hello".into(),
    })
}

fn turn() -> Turn {
    Turn {
        started_at: 0,
        ended_at: None,
        error: None,
        failure: None,
        model: None,
        id: TurnId("turn-1".into()),
        status: TurnStatus::InProgress,
        items: vec![item()],
    }
}

fn event(event: EventKind) -> Event {
    Event {
        submission_id: Some(SubmissionId("submission-1".into())),
        thread_id: ThreadId("thread-1".into()),
        epoch: SessionEpoch(7),
        event,
    }
}

#[test]
fn structured_command_panel_round_trips() {
    let snapshot = ContextSnapshot {
        model: "fixture/model".into(),
        window: 200_000,
        messages: vec![ContextItem {
            label: "user #1".into(),
            text: "hello".into(),
            ..Default::default()
        }],
        ..Default::default()
    };
    for view in [
        ContextView::Overview,
        ContextView::System,
        ContextView::Tools,
        ContextView::Injections,
        ContextView::Messages,
        ContextView::Cache,
    ] {
        round_trip(&event(EventKind::CommandPanel {
            name: "context".into(),
            panel: Box::new(snapshot.clone()),
            view,
            text: "Summary only".into(),
        }));
    }
}

#[test]
fn input_and_approval_variants() {
    insta::assert_json_snapshot!(json!({
        "input": input().iter().map(round_trip).collect::<Vec<_>>(),
        "decisions": ([
            ApprovalDecision::AllowOnce,
            ApprovalDecision::AllowSession { both_directions: true },
            ApprovalDecision::Deny { reason: Some("use git diff".into()) },
            ApprovalDecision::Accept { content: Some(json!({"name": "x"})) },
            ApprovalDecision::Decline,
            ApprovalDecision::Cancel,
        ].iter().map(round_trip).collect::<Vec<_>>()),
        "delivery": ([InputDelivery::Steer, InputDelivery::FollowUp].iter().map(round_trip).collect::<Vec<_>>()),
    }));
}

#[test]
fn questions_and_retry_round_trip() {
    let request = ApprovalRequest::Questions {
        questions: vec![Question {
            id: "detail".into(),
            header: "Detail".into(),
            question: "What should change?".into(),
            options: None,
            secret: false,
            fixed_options: false,
        }],
    };
    let serialized = round_trip(&request);
    assert_eq!(serialized["kind"], "questions");
    assert!(serialized["questions"][0].get("secret").is_none());
    assert!(serialized["questions"][0].get("fixed_options").is_none());

    let legacy: Question = serde_json::from_value(json!({
        "id": "detail",
        "header": "Detail",
        "question": "What should change?",
    }))
    .expect("legacy question deserializes");
    assert!(!legacy.secret);
    assert!(!legacy.fixed_options);

    let secret_question = Question {
        secret: true,
        fixed_options: true,
        ..legacy
    };
    let round = round_trip(&secret_question);
    assert_eq!(round["secret"], true);
    assert_eq!(round["fixed_options"], true);

    let failed = Turn {
        status: TurnStatus::Failed,
        error: Some("request failed".into()),
        ..turn()
    };
    assert_eq!(round_trip(&failed)["error"], "request failed");
    assert!(round_trip(&turn()).get("error").is_none());
    let legacy_turn: Turn = serde_json::from_value(json!({
        "id": "turn-1",
        "status": "completed",
        "items": [],
    }))
    .expect("legacy turn deserializes");
    assert_eq!(legacy_turn.error, None);
    assert_eq!(legacy_turn.model, None);

    let modeled = Turn {
        model: Some("mock-model".into()),
        ..turn()
    };
    assert_eq!(round_trip(&modeled)["model"], "mock-model");
    assert!(round_trip(&turn()).get("model").is_none());

    assert_eq!(round_trip(&Op::Retry), json!({"kind":"retry"}));
    assert_eq!(
        round_trip(&EventKind::RetryAvailable { available: true }),
        json!({"kind":"retry_available","available":true})
    );
}

#[test]
fn operation_variants() {
    let values = [
        Op::UserInput {
            content: input(),
            delivery: InputDelivery::Steer,
            client_id: None,
        },
        Op::UserInput {
            content: input(),
            delivery: InputDelivery::FollowUp,
            client_id: None,
        },
        Op::Interrupt {
            turn_id: TurnId("turn-1".into()),
        },
        Op::SetModel {
            provider: "test".into(),
            model: "test/model".into(),
        },
        Op::SetThinking {
            level: ThinkingLevel::High,
        },
        Op::SetThinking {
            level: ThinkingLevel::Off,
        },
        Op::Branch {
            entry_id: "entry-1".into(),
        },
        Op::Reload,
        Op::ApprovalResponse {
            approval_id: ApprovalId("approval-1".into()),
            turn_id: None,
            decision: ApprovalDecision::AllowOnce,
        },
    ];
    insta::assert_json_snapshot!(values.iter().map(round_trip).collect::<Vec<_>>());
}

#[test]
fn turn_status_variants() {
    let values = [
        TurnStatus::InProgress,
        TurnStatus::Completed,
        TurnStatus::Interrupted,
        TurnStatus::Failed,
    ];
    insta::assert_json_snapshot!(values.iter().map(round_trip).collect::<Vec<_>>());
}

#[test]
fn thinking_levels_are_typed_lowercase_operations() {
    for (level, name) in [
        (ThinkingLevel::Off, "off"),
        (ThinkingLevel::Minimal, "minimal"),
        (ThinkingLevel::Low, "low"),
        (ThinkingLevel::Medium, "medium"),
        (ThinkingLevel::High, "high"),
        (ThinkingLevel::Xhigh, "xhigh"),
        (ThinkingLevel::Max, "max"),
    ] {
        assert_eq!(round_trip(&level), json!(name));
        assert_eq!(
            round_trip(&Op::SetThinking { level }),
            json!({"kind":"set_thinking", "level":name})
        );
    }
    for level in [json!("invalid"), Value::Null, json!("High")] {
        assert!(
            serde_json::from_value::<Op>(json!({"kind":"set_thinking", "level":level})).is_err()
        );
    }
}

#[test]
fn known_item_variants() {
    let values = [
        KnownItem::UserMessage {
            message_id: None,
            id: ItemId("user-1".into()),
            content: input(),
            client_id: None,
        },
        KnownItem::AssistantMessage {
            id: ItemId("assistant-1".into()),
            text: "answer".into(),
        },
        KnownItem::Thinking {
            id: ItemId("thinking-1".into()),
            text: "checking".into(),
        },
        KnownItem::ToolCall {
            id: ItemId("call-1".into()),
            name: "read".into(),
            arguments: json!({"path":"fixture.txt"}),
        },
        KnownItem::ToolResult {
            id: ItemId("result-1".into()),
            call_id: ItemId("call-1".into()),
            output: json!({"text":"file content"}),
            is_error: false,
            deferred: false,
            total_bytes: None,
        },
    ];
    let values: Vec<_> = values
        .into_iter()
        .map(|value| {
            round_trip(&value);
            round_trip(&Item::Known(value))
        })
        .collect();
    insta::assert_json_snapshot!(values);
}

#[test]
fn unknown_item_kind_survives_unchanged() {
    let original = json!({
        "kind": "future.widget",
        "id": "future-1",
        "payload": {"entries":[null, false, "opaque"], "revision": 18446744073709551615u64},
        "extra": {"unknown": true},
    });
    let item: Item = serde_json::from_value(original.clone()).unwrap();
    match &item {
        Item::Custom { kind, payload } => {
            assert_eq!(kind, "future.widget");
            assert_eq!(payload["id"], "future-1");
            assert_eq!(payload["payload"], original["payload"]);
        }
        Item::Known(_) => panic!("future kind must remain custom"),
    }
    assert_eq!(round_trip(&item), original);
    insta::assert_json_snapshot!(round_trip(&item));
}

#[test]
fn future_fields_on_known_items_are_not_discarded() {
    let original =
        json!({"kind":"assistant_message", "id":"item-1", "text":"hello", "future_field": [1,2]});
    let item: Item = serde_json::from_value(original.clone()).unwrap();
    assert!(matches!(item, Item::Custom { .. }));
    assert_eq!(round_trip(&item), original);
}

#[test]
fn event_variants() {
    let values = [
        EventKind::ThreadStarted {
            replay: false,
            thread: Thread {
                id: ThreadId("thread-1".into()),
                epoch: SessionEpoch(7),
                turns: vec![],
            },
        },
        EventKind::TurnStarted { turn: turn() },
        EventKind::ItemStarted {
            turn_id: TurnId("turn-1".into()),
            item: item(),
        },
        EventKind::ItemDelta {
            turn_id: TurnId("turn-1".into()),
            item_id: ItemId("item-1".into()),
            delta: " world".into(),
        },
        EventKind::ItemCompleted {
            turn_id: TurnId("turn-1".into()),
            item: item(),
        },
        EventKind::TokenUsageUpdated {
            turn_id: TurnId("turn-1".into()),
            last: TokenUsage {
                input: 17,
                output: 5,
                cache_read: 11,
                cache_write: 3,
                ..Default::default()
            },
            total: TokenUsage {
                input: 170,
                output: 50,
                cache_read: 110,
                cache_write: 30,
                ..Default::default()
            },
            turn_total: None,
        },
        EventKind::TokenUsageUpdated {
            turn_id: TurnId("turn-1".into()),
            last: TokenUsage {
                input: 17,
                output: 5,
                ..Default::default()
            },
            total: TokenUsage {
                input: 170,
                output: 50,
                ..Default::default()
            },
            turn_total: Some(TokenUsage {
                input: 34,
                output: 10,
                ..Default::default()
            }),
        },
        EventKind::TurnCompleted {
            turn: Turn {
                started_at: 0,
                ended_at: None,
                status: TurnStatus::Completed,
                ..turn()
            },
        },
        EventKind::ApprovalRequested {
            turn_id: Some(TurnId("turn-1".into())),
            approval_id: ApprovalId("approval-1".into()),
            request: ApprovalRequest::Permission {
                actor: None,
                call_id: "call-1".into(),
                tool: "bash".into(),
                arguments: json!({"command": "rm -rf build"}),
                surface: "bash".into(),
                values: vec!["rm -rf build".into()],
                matched_pattern: Some("rm *".into()),
                origin: "user".into(),
                session_patterns: vec!["rm *".into()],
                preview: None,
                reason: None,
            },
        },
        EventKind::ApprovalRequested {
            turn_id: None,
            approval_id: ApprovalId("approval-2".into()),
            request: ApprovalRequest::Elicitation {
                server: "docs".into(),
                request: json!({"message": "Pick one", "requestedSchema": {"type": "object", "properties": {}}}),
            },
        },
        EventKind::ApprovalResolved {
            approval_id: ApprovalId("approval-2".into()),
        },
        EventKind::Error {
            message: "fixture failure".into(),
        },
    ];
    let values: Vec<_> = values
        .into_iter()
        .map(|kind| {
            round_trip(&kind);
            round_trip(&event(kind))
        })
        .collect();
    insta::assert_json_snapshot!(values);
}

#[test]
fn protocol_message_variants() {
    let values = [
        ProtocolMessage::Submission(Submission {
            id: SubmissionId("submission-1".into()),
            thread_id: ThreadId("thread-1".into()),
            epoch: SessionEpoch(7),
            op: Op::UserInput {
                content: input(),
                delivery: InputDelivery::FollowUp,
                client_id: None,
            },
        }),
        ProtocolMessage::Event(Box::new(Event {
            submission_id: None,
            ..event(EventKind::TurnStarted { turn: turn() })
        })),
        ProtocolMessage::JsonRpc(JsonRpcMessage::Notification(Notification {
            jsonrpc: Version::V2,
            method: "event".into(),
            params: None,
        })),
    ];
    insta::assert_json_snapshot!(values.iter().map(round_trip).collect::<Vec<_>>());
}

#[test]
fn rpc_version_id_and_params_variants() {
    let ids = [Id::String("request-1".into()), Id::Number(42), Id::Null];
    let params = [
        Params::Array(vec![json!("hello"), json!(2)]),
        Params::Object(serde_json::from_value(json!({"thread_id":"thread-1"})).unwrap()),
    ];
    insta::assert_json_snapshot!(json!({
        "version": round_trip(&Version::V2),
        "ids": ids.iter().map(round_trip).collect::<Vec<_>>(),
        "params": params.iter().map(round_trip).collect::<Vec<_>>(),
    }));
}

#[test]
fn rpc_envelope_variants() {
    let values = [
        JsonRpcMessage::Request(Request {
            jsonrpc: Version::V2,
            id: Id::String("request-1".into()),
            method: "submit".into(),
            params: Some(Params::Array(vec![json!("hello")])),
        }),
        JsonRpcMessage::Notification(Notification {
            jsonrpc: Version::V2,
            method: "event".into(),
            params: Some(Params::Object(
                serde_json::from_value(json!({"epoch":7})).unwrap(),
            )),
        }),
        JsonRpcMessage::Success(Success {
            jsonrpc: Version::V2,
            id: Id::Number(42),
            result: Value::Null,
        }),
        JsonRpcMessage::Failure(Failure {
            jsonrpc: Version::V2,
            id: Id::Null,
            error: Error {
                code: -32600,
                message: "Invalid Request".into(),
                data: Some(Value::Null),
            },
        }),
    ];
    insta::assert_json_snapshot!(values.iter().map(round_trip).collect::<Vec<_>>());
}

#[test]
fn rpc_envelopes_reject_invalid_shapes() {
    for invalid in [
        json!({"jsonrpc":"1.0","id":1,"method":"submit"}),
        json!({"id":1,"method":"submit"}),
        json!({"jsonrpc":"2.0","id":1,"method":"submit","params":5}),
        json!({"jsonrpc":"2.0","id":1,"method":"submit","params":null}),
        json!({"jsonrpc":"2.0","id":1,"result":null,"error":{"code":-1,"message":"bad"}}),
        json!({"jsonrpc":"2.0","result":null}),
        json!({"jsonrpc":"2.0","id":1}),
    ] {
        assert!(
            serde_json::from_value::<JsonRpcMessage>(invalid.clone()).is_err(),
            "{invalid}"
        );
    }
    let request: JsonRpcMessage =
        serde_json::from_value(json!({"jsonrpc":"2.0","id":null,"method":"submit"})).unwrap();
    assert!(matches!(
        request,
        JsonRpcMessage::Request(Request { id: Id::Null, .. })
    ));
    let notification: JsonRpcMessage =
        serde_json::from_value(json!({"jsonrpc":"2.0","method":"event"})).unwrap();
    assert!(matches!(notification, JsonRpcMessage::Notification(_)));
}

#[test]
fn workspace_port_contracts_round_trip() {
    use tiechui_protocol::workspace::{PortEntry, PortStopParams, PortsChanged, PortsListParams};

    let list = PortsListParams {
        roots: vec!["/repo".into(), "/repo/packages/web".into()],
    };
    assert_eq!(
        round_trip(&list),
        json!({"roots": ["/repo", "/repo/packages/web"]})
    );

    let entry = PortEntry {
        root: "/repo/packages/web".into(),
        port: 5173,
        pid: 4242,
        process: "node".into(),
        address: "127.0.0.1".into(),
        worktree_path: None,
        worktree_branch: None,
    };
    assert_eq!(
        round_trip(&PortsChanged { ports: vec![entry] }),
        json!({
            "ports": [{
                "root": "/repo/packages/web",
                "port": 5173,
                "pid": 4242,
                "process": "node",
                "address": "127.0.0.1"
            }]
        })
    );

    let wt_entry = PortEntry {
        root: "/repo".into(),
        port: 5174,
        pid: 4243,
        process: "node".into(),
        address: "127.0.0.1".into(),
        worktree_path: Some("/repo/.tiechui/worktrees/20261122-abcd".into()),
        worktree_branch: Some("tiechui/20261122-abcd".into()),
    };
    assert_eq!(
        round_trip(&PortsChanged {
            ports: vec![wt_entry]
        }),
        json!({
            "ports": [{
                "root": "/repo",
                "port": 5174,
                "pid": 4243,
                "process": "node",
                "address": "127.0.0.1",
                "worktree_path": "/repo/.tiechui/worktrees/20261122-abcd",
                "worktree_branch": "tiechui/20261122-abcd"
            }]
        })
    );

    let stop_without_port: PortStopParams =
        serde_json::from_value(json!({"root": "/repo", "pid": 4242})).unwrap();
    assert_eq!(stop_without_port.port, None);
    assert_eq!(
        round_trip(&stop_without_port),
        json!({"root": "/repo", "pid": 4242})
    );

    let stop_with_port = PortStopParams {
        root: "/repo".into(),
        pid: 4242,
        port: Some(5173),
    };
    assert_eq!(
        round_trip(&stop_with_port),
        json!({"root": "/repo", "pid": 4242, "port": 5173})
    );
}

#[test]
fn daemon_status_round_trips() {
    use tiechui_protocol::app::{APP_PROTOCOL_VERSION, DaemonStatus};

    let status = DaemonStatus {
        pid: 12345,
        server_version: "0.5.0".into(),
        protocol_version: APP_PROTOCOL_VERSION,
        connected_clients: 2,
        busy_sessions: 1,
        alive_terminals: 3,
    };
    assert_eq!(
        round_trip(&status),
        json!({
            "pid": 12345,
            "server_version": "0.5.0",
            "protocol_version": APP_PROTOCOL_VERSION,
            "connected_clients": 2,
            "busy_sessions": 1,
            "alive_terminals": 3,
        })
    );
}

#[test]
fn subagent_task_dispatch_and_view_defaults_and_pending_work() {
    let legacy_view: SubagentsView = serde_json::from_value(json!({
        "records": [{
            "id": "call-1",
            "session_id": "main",
            "mode": "single",
            "tasks": [{
                "agent": "default",
                "task": "check logs",
                "state": "Running",
                "output": "",
                "thinking": "",
                "diagnostic": null,
                "output_path": null,
                "thinking_path": null,
                "usage": TokenUsage::default(),
                "turns": 0,
                "model": "alpha/fast"
            }]
        }],
        "open": false
    }))
    .expect("legacy subagents view deserializes");

    assert_eq!(legacy_view.pending_notifications, 0);
    assert_eq!(legacy_view.background(), 0);
    assert!(!legacy_view.has_pending_work());
    let legacy_task = &legacy_view.records[0].tasks[0];
    assert_eq!(legacy_task.id, "");
    assert_eq!(legacy_task.name, None);
    assert!(!legacy_task.background);
    assert!(!legacy_task.fork);
    assert_eq!(legacy_task.started_at, 0);
    assert!(!legacy_view.records[0].background);
    assert_eq!(legacy_view.records[0].started_at, 0);
    assert!(
        serde_json::to_value(legacy_task)
            .expect("task serializes")
            .get("name")
            .is_none()
    );

    let active_view = SubagentsView {
        records: vec![AgentDispatch {
            id: "dispatch-1".into(),
            session_id: "main".into(),
            mode: "parallel".into(),
            background: true,
            started_at: 1_700_000_000_000,
            tasks: vec![
                AgentTask {
                    id: "ag1".into(),
                    name: Some("auditor".into()),
                    runtime: None,
                    background: true,
                    fork: true,
                    started_at: 1_700_000_000_001,
                    agent: "fork".into(),
                    task: "audit module".into(),
                    state: AgentState::Running,
                    output: String::new(),
                    thinking: String::new(),
                    diagnostic: None,
                    output_path: None,
                    thinking_path: None,
                    usage: TokenUsage::default(),
                    turns: 1,
                    model: "alpha/fast".into(),
                },
                AgentTask {
                    id: "ag2".into(),
                    name: None,
                    runtime: Some("codex".into()),
                    background: true,
                    fork: false,
                    started_at: 1_700_000_000_002,
                    agent: "default".into(),
                    task: "queued work".into(),
                    state: AgentState::Waiting,
                    output: String::new(),
                    thinking: String::new(),
                    diagnostic: None,
                    output_path: None,
                    thinking_path: None,
                    usage: TokenUsage::default(),
                    turns: 0,
                    model: String::new(),
                },
                AgentTask {
                    id: "ag3".into(),
                    name: None,
                    runtime: None,
                    background: true,
                    fork: false,
                    started_at: 1_700_000_000_003,
                    agent: "default".into(),
                    task: "settled background".into(),
                    state: AgentState::Completed,
                    output: "ok".into(),
                    thinking: String::new(),
                    diagnostic: None,
                    output_path: None,
                    thinking_path: None,
                    usage: TokenUsage::default(),
                    turns: 1,
                    model: "alpha/fast".into(),
                },
                AgentTask {
                    id: "ag4".into(),
                    name: None,
                    runtime: None,
                    background: false,
                    fork: false,
                    started_at: 1_700_000_000_004,
                    agent: "default".into(),
                    task: "foreground running".into(),
                    state: AgentState::Running,
                    output: String::new(),
                    thinking: String::new(),
                    diagnostic: None,
                    output_path: None,
                    thinking_path: None,
                    usage: TokenUsage::default(),
                    turns: 0,
                    model: "alpha/fast".into(),
                },
            ],
        }],
        open: true,
        pending_notifications: 0,
    };

    let serialized = round_trip(&active_view);
    assert_eq!(serialized["records"][0]["tasks"][0]["name"], "auditor");
    assert!(serialized["records"][0]["tasks"][1].get("name").is_none());
    assert_eq!(active_view.background(), 2);
    assert!(active_view.has_pending_work());

    let mut settled_with_notice = active_view;
    settled_with_notice.records[0].tasks[0].state = AgentState::Completed;
    settled_with_notice.records[0].tasks[1].state = AgentState::Cancelled;
    assert_eq!(settled_with_notice.background(), 0);
    assert!(!settled_with_notice.has_pending_work());
    settled_with_notice.pending_notifications = 1;
    assert!(settled_with_notice.has_pending_work());
    round_trip(&settled_with_notice);
}

#[test]
fn background_notification_items_round_trip() {
    let subagent = NotificationItem {
        source: NotificationSource::Subagent,
        task_id: "ag1".into(),
        name: Some("auditor".into()),
        outcome: NotificationOutcome::Completed,
        summary: "Audited parser".into(),
        detail: Some(NotificationDetail {
            agent: Some("default".into()),
            model: Some("alpha/fast".into()),
            dispatch_id: Some("call-1".into()),
            duration_ms: Some(1250),
            turns: Some(3),
            usage: Some(TokenUsage {
                input: 120,
                output: 45,
                cache_read: 10,
                cache_write: 5,
                ..Default::default()
            }),
            output_preview: Some("All checks passed".into()),
            output_path: Some("/tmp/ag1.txt".into()),
            ..Default::default()
        }),
        timestamp: 1_700_000_000_123,
    };
    let shell = NotificationItem {
        source: NotificationSource::Shell,
        task_id: "sh1".into(),
        name: None,
        outcome: NotificationOutcome::Failed,
        summary: "cargo test failed".into(),
        detail: Some(NotificationDetail {
            command: Some("cargo test".into()),
            exit_code: Some(101),
            diagnostic: Some("process exited with status 101".into()),
            ..Default::default()
        }),
        timestamp: 1_700_000_000_456,
    };
    let stopped = NotificationItem {
        source: NotificationSource::Subagent,
        task_id: "ag2".into(),
        name: None,
        outcome: NotificationOutcome::Stopped,
        summary: "Stopped by user".into(),
        detail: None,
        timestamp: 1_700_000_000_789,
    };
    let notification = BackgroundNotification {
        id: ItemId("notif-1".into()),
        notifications: vec![subagent, shell, stopped],
    };

    let wire = round_trip(&notification);
    assert_eq!(wire["notifications"][0]["source"], "subagent");
    assert_eq!(wire["notifications"][0]["outcome"], "completed");
    assert!(wire["notifications"][0]["detail"].get("command").is_none());
    assert_eq!(wire["notifications"][1]["source"], "shell");
    assert_eq!(wire["notifications"][1]["outcome"], "failed");
    assert!(wire["notifications"][1].get("name").is_none());
    assert!(wire["notifications"][1]["detail"].get("agent").is_none());
    assert_eq!(wire["notifications"][2]["outcome"], "stopped");
    assert!(wire["notifications"][2].get("detail").is_none());

    let item = notification.clone().into_item();
    let item_wire = round_trip(&item);
    assert_eq!(item_wire["kind"], NOTIFICATION_KIND);
    assert_eq!(item_wire["id"], "notif-1");
    assert_eq!(BackgroundNotification::from_item(&item), Some(notification));
    assert_eq!(
        BackgroundNotification::from_item(&Item::Known(KnownItem::AssistantMessage {
            id: ItemId("a1".into()),
            text: "hi".into(),
        })),
        None
    );
    let empty_detail: NotificationDetail = serde_json::from_value(json!({})).unwrap();
    assert_eq!(empty_detail, NotificationDetail::default());
}

#[test]
fn initialize_protocol_window_types_round_trip_and_preserve_legacy_defaults() {
    use tiechui_protocol::app::{
        APP_MIN_COMPATIBLE_VERSION, APP_PROTOCOL_VERSION, InitializeParams, InitializeResult,
        ProtocolIncompatible, ProtocolIncompatibleReason, check_protocol_compatibility,
    };

    let legacy_params: InitializeParams =
        serde_json::from_value(json!({"protocol_version": 1})).unwrap();
    assert_eq!(
        legacy_params,
        InitializeParams {
            protocol_version: 1,
            min_compatible_version: None,
            client_name: None,
            capabilities: None,
        }
    );
    assert_eq!(round_trip(&legacy_params), json!({"protocol_version": 1}));

    let full_params = InitializeParams {
        protocol_version: 2,
        min_compatible_version: Some(1),
        client_name: Some("tiechui-desktop".into()),
        capabilities: Some(vec!["workspace".into()]),
    };
    assert_eq!(
        round_trip(&full_params),
        json!({
            "protocol_version": 2,
            "min_compatible_version": 1,
            "client_name": "tiechui-desktop",
            "capabilities": ["workspace"],
        })
    );

    let legacy_result: InitializeResult = serde_json::from_value(json!({
        "protocol_version": 1,
        "server_version": "0.5.0",
        "home": "/home/u/.tiechui",
        "capabilities": ["workspace"],
    }))
    .unwrap();
    assert_eq!(
        legacy_result.min_compatible_version,
        APP_MIN_COMPATIBLE_VERSION
    );
    assert_eq!(
        round_trip(&legacy_result),
        json!({
            "protocol_version": APP_PROTOCOL_VERSION,
            "min_compatible_version": APP_MIN_COMPATIBLE_VERSION,
            "server_version": "0.5.0",
            "home": "/home/u/.tiechui",
            "capabilities": ["workspace"],
        })
    );

    for (reason, expected) in [
        (ProtocolIncompatibleReason::ClientTooOld, "client_too_old"),
        (ProtocolIncompatibleReason::ServerTooOld, "server_too_old"),
    ] {
        let payload = ProtocolIncompatible {
            reason,
            client_protocol_version: 2,
            client_min_compatible_version: 2,
            server_protocol_version: 1,
            server_min_compatible_version: 1,
            server_version: "0.7.0".into(),
        };
        let wire = round_trip(&payload);
        assert_eq!(wire["reason"], expected);
    }

    assert_eq!(check_protocol_compatibility(1, 1, 1, 1), Ok(()));
    assert_eq!(check_protocol_compatibility(2, 1, 1, 1), Ok(()));
    assert_eq!(check_protocol_compatibility(2, 1, 3, 2), Ok(()));
    assert_eq!(check_protocol_compatibility(4, 3, 3, 2), Ok(()));
    assert_eq!(
        check_protocol_compatibility(1, 1, 3, 2),
        Err(ProtocolIncompatibleReason::ClientTooOld)
    );
    assert_eq!(
        check_protocol_compatibility(4, 4, 3, 2),
        Err(ProtocolIncompatibleReason::ServerTooOld)
    );
}

#[test]
fn approval_response_and_params_support_optional_turn_id() {
    use tiechui_protocol::app::ApprovalParams;

    let with_turn = Op::ApprovalResponse {
        approval_id: ApprovalId("approval-1".into()),
        turn_id: Some(TurnId("side-1".into())),
        decision: ApprovalDecision::AllowOnce,
    };
    assert_eq!(
        round_trip(&with_turn),
        json!({
            "kind": "approval_response",
            "approval_id": "approval-1",
            "turn_id": "side-1",
            "decision": { "kind": "allow_once" }
        })
    );

    let legacy_op: Op = serde_json::from_value(json!({
        "kind": "approval_response",
        "approval_id": "approval-1",
        "decision": { "kind": "allow_once" }
    }))
    .expect("legacy approval_response without turn_id deserializes");
    assert_eq!(
        legacy_op,
        Op::ApprovalResponse {
            approval_id: ApprovalId("approval-1".into()),
            turn_id: None,
            decision: ApprovalDecision::AllowOnce,
        }
    );
    assert!(round_trip(&legacy_op).get("turn_id").is_none());

    let params_with_turn = ApprovalParams {
        thread_id: ThreadId("thread-1".into()),
        approval_id: ApprovalId("approval-2".into()),
        turn_id: Some(TurnId("turn-1".into())),
        decision: ApprovalDecision::Deny {
            reason: Some("no".into()),
        },
    };
    assert_eq!(
        round_trip(&params_with_turn),
        json!({
            "thread_id": "thread-1",
            "approval_id": "approval-2",
            "turn_id": "turn-1",
            "decision": { "kind": "deny", "reason": "no" }
        })
    );

    let legacy_params: ApprovalParams = serde_json::from_value(json!({
        "thread_id": "thread-1",
        "approval_id": "approval-2",
        "decision": { "kind": "allow_once" }
    }))
    .expect("legacy ApprovalParams without turn_id deserializes");
    assert_eq!(legacy_params.turn_id, None);
    assert!(round_trip(&legacy_params).get("turn_id").is_none());
}

#[test]
fn approval_response_and_params_accept_explicit_null_turn_id() {
    use tiechui_protocol::app::ApprovalParams;

    let op: Op = serde_json::from_value(json!({
        "kind": "approval_response",
        "approval_id": "approval-1",
        "turn_id": null,
        "decision": { "kind": "allow_once" }
    }))
    .expect("approval_response with null turn_id deserializes");
    assert_eq!(
        op,
        Op::ApprovalResponse {
            approval_id: ApprovalId("approval-1".into()),
            turn_id: None,
            decision: ApprovalDecision::AllowOnce,
        }
    );
    assert!(round_trip(&op).get("turn_id").is_none());

    let params: ApprovalParams = serde_json::from_value(json!({
        "thread_id": "thread-1",
        "approval_id": "approval-2",
        "turn_id": null,
        "decision": { "kind": "allow_once" }
    }))
    .expect("ApprovalParams with null turn_id deserializes");
    assert_eq!(params.turn_id, None);
    assert!(round_trip(&params).get("turn_id").is_none());
}

#[cfg(feature = "typescript")]
#[test]
fn approval_turn_id_typescript_declaration_is_optional_and_nullable() {
    use ts_rs::{Config, TS};

    let cfg = Config::default();
    let op_decl = Op::decl(&cfg);
    assert!(op_decl.contains("turn_id?: TurnId | null"), "{op_decl}");
    let params_decl = tiechui_protocol::app::ApprovalParams::decl(&cfg);
    assert!(
        params_decl.contains("turn_id?: TurnId | null"),
        "{params_decl}"
    );
}

#[test]
fn deferred_tool_result_image_ref_and_read_rpcs_round_trip() {
    use tiechui_protocol::app::{
        ReadImageParams, ReadImageResult, ReadToolOutputParams, ReadToolOutputResult,
        SessionCloseParams, SessionOpenParams, ThreadParams,
    };

    let inline_result = KnownItem::ToolResult {
        id: ItemId("r-small".into()),
        call_id: ItemId("c-small".into()),
        output: json!({"content":[{"kind":"text","text":"ok"}]}),
        is_error: false,
        deferred: false,
        total_bytes: None,
    };
    let inline_val = round_trip(&inline_result);
    assert!(inline_val.get("deferred").is_none());
    assert!(inline_val.get("total_bytes").is_none());

    let deferred_result = KnownItem::ToolResult {
        id: ItemId("r-big".into()),
        call_id: ItemId("c-big".into()),
        output: json!({"content":[{"kind":"text","text":"head...tail"}]}),
        is_error: false,
        deferred: true,
        total_bytes: Some(65_536),
    };
    let deferred_val = round_trip(&deferred_result);
    assert_eq!(deferred_val["deferred"], true);
    assert_eq!(deferred_val["total_bytes"], 65_536);

    let img_ref = InputContent::ImageRef {
        mime_type: "image/png".into(),
        byte_len: 12_345,
        width: Some(800),
        height: Some(600),
    };
    let img_val = round_trip(&img_ref);
    assert_eq!(img_val["kind"], "image_ref");
    assert_eq!(img_val["byte_len"], 12_345);
    assert_eq!(img_val["width"], 800);
    assert_eq!(img_val["height"], 600);

    let legacy_open: SessionOpenParams = serde_json::from_value(json!({"cwd": "/tmp"})).unwrap();
    assert!(!legacy_open.defer_outputs);
    assert!(!legacy_open.defer_images);

    let legacy_thread: ThreadParams = serde_json::from_value(json!({"thread_id": "t1"})).unwrap();
    assert!(!legacy_thread.defer_outputs);
    assert!(!legacy_thread.defer_images);

    let legacy_close: SessionCloseParams =
        serde_json::from_value(json!({"thread_id": "t1"})).unwrap();
    assert_eq!(legacy_close.thread_id, ThreadId("t1".into()));
    assert_eq!(legacy_close.keep_running, None);
    let close_none_val = round_trip(&legacy_close);
    assert!(close_none_val.get("keep_running").is_none());

    let close_keep_val = round_trip(&SessionCloseParams {
        thread_id: ThreadId("t1".into()),
        keep_running: Some(true),
    });
    assert_eq!(close_keep_val["keep_running"], true);

    let close_stop_val = round_trip(&SessionCloseParams {
        thread_id: ThreadId("t1".into()),
        keep_running: Some(false),
    });
    assert_eq!(close_stop_val["keep_running"], false);

    round_trip(&ReadToolOutputParams {
        thread_id: ThreadId("t1".into()),
        call_id: ItemId("c-big".into()),
    });
    round_trip(&ReadToolOutputResult {
        call_id: ItemId("c-big".into()),
        output: json!({"content":[{"kind":"text","text":"full"}]}),
        is_error: false,
        total_bytes: 65_536,
    });
    round_trip(&ReadImageParams {
        thread_id: ThreadId("t1".into()),
        item_id: ItemId("u1".into()),
        index: 0,
    });
    round_trip(&ReadImageResult {
        item_id: ItemId("u1".into()),
        index: 0,
        mime_type: "image/png".into(),
        data: "AAAA".into(),
        byte_len: 3,
        width: Some(1),
        height: Some(1),
    });
}

#[test]
fn bot_grants_card_answer_access_notice_and_legacy_session_started_round_trip() {
    for (action, expected_action) in [
        (BotAccessAction::Start, "start"),
        (BotAccessAction::Send, "send"),
        (BotAccessAction::SwitchRuntime, "switch_runtime"),
    ] {
        let card = ApprovalRequest::BotAccess {
            bots: vec![
                BotAccessBot {
                    id: "bot-a".into(),
                    name: "Alpha".into(),
                },
                BotAccessBot {
                    id: "bot-b".into(),
                    name: "Beta".into(),
                },
            ],
            action,
            project: "tiechui".into(),
            project_path: "/tmp/tiechui".into(),
            subject: "Fix parser".into(),
            modes: vec!["rules".into(), "auto".into()],
        };
        let wire = round_trip(&card);
        assert_eq!(wire["kind"], "bot_access");
        assert_eq!(wire["action"], expected_action);
        assert_eq!(wire["bots"][0]["id"], "bot-a");
        assert_eq!(wire["modes"], json!(["rules", "auto"]));
    }

    for (scope, expected_scope) in [
        (BotAccessScope::Once, "once"),
        (BotAccessScope::Project, "project"),
    ] {
        let answer = BotAccessAnswer {
            scope,
            permission_mode: "auto".into(),
        };
        let answer_wire = round_trip(&answer);
        assert_eq!(answer_wire["scope"], expected_scope);
        let decision = ApprovalDecision::Accept {
            content: Some(answer_wire.clone()),
        };
        let decision_wire = round_trip(&decision);
        let decoded: BotAccessAnswer =
            serde_json::from_value(decision_wire["content"].clone()).unwrap();
        assert_eq!(decoded, answer);
    }

    let access_notice = NotificationItem {
        source: NotificationSource::Access,
        task_id: "access-1".into(),
        name: None,
        outcome: NotificationOutcome::Completed,
        summary: "access granted".into(),
        detail: None,
        timestamp: 100,
    };
    let notice_wire = round_trip(&access_notice);
    assert_eq!(notice_wire["source"], "access");

    let list_params = BotGrantsListParams {
        bot_id: "bot-1".into(),
    };
    round_trip(&list_params);
    let set_with_mode = BotGrantsSetParams {
        bot_id: "bot-1".into(),
        project_path: "/tmp/demo".into(),
        permission_mode: Some("auto".into()),
    };
    assert_eq!(round_trip(&set_with_mode)["permission_mode"], "auto");
    let set_null: BotGrantsSetParams = serde_json::from_value(json!({
        "bot_id": "bot-1",
        "project_path": "/tmp/demo",
        "permission_mode": null
    }))
    .unwrap();
    let set_absent: BotGrantsSetParams = serde_json::from_value(json!({
        "bot_id": "bot-1",
        "project_path": "/tmp/demo"
    }))
    .unwrap();
    assert_eq!(set_null.permission_mode, None);
    assert_eq!(set_absent, set_null);
    assert!(round_trip(&set_absent).get("permission_mode").is_none());
    round_trip(&BotGrantsResult {
        grants: vec![BotGrant {
            project_path: "/tmp/demo".into(),
            permission_mode: "auto".into(),
        }],
    });

    let legacy_started: SessionStarted = serde_json::from_value(json!({
        "id": "ss-legacy",
        "session_id": "sess-1",
        "title": "Old dispatch",
        "runtime": "codex",
        "project": "tiechui",
        "project_path": "/tmp/tiechui"
    }))
    .unwrap();
    assert_eq!(legacy_started.branch, None);
    assert_eq!(legacy_started.bot_id, None);
    let legacy_wire = serde_json::to_value(&legacy_started).unwrap();
    assert!(legacy_wire.get("bot_id").is_none());

    let handoff_started = SessionStarted {
        bot_id: Some("bot-receiver".into()),
        ..legacy_started
    };
    let handoff_wire = round_trip(&handoff_started);
    assert_eq!(handoff_wire["bot_id"], "bot-receiver");
}

#[test]
fn turn_failure_retry_and_runtime_limits_round_trip_and_load_legacy() {
    let legacy_turn: Turn = serde_json::from_value(json!({
        "id": "turn-legacy",
        "status": "failed",
        "items": [],
        "error": "upstream error"
    }))
    .expect("legacy turn without failure loads");
    assert_eq!(legacy_turn.failure, None);
    assert!(round_trip(&legacy_turn).get("failure").is_none());

    let legacy_retry: EventKind = serde_json::from_value(json!({
        "kind": "request_retry",
        "turn_id": "turn-1",
        "attempt": 1,
        "max_retries": 3,
        "delay_ms": 2000,
        "message": "rate limited"
    }))
    .expect("legacy request_retry without failure loads");
    assert!(matches!(
        legacy_retry,
        EventKind::RequestRetry { failure: None, .. }
    ));
    assert!(round_trip(&legacy_retry).get("failure").is_none());

    for (kind, wire) in [
        (TurnFailureKind::UsageLimit, "usage_limit"),
        (TurnFailureKind::RateLimit, "rate_limit"),
        (TurnFailureKind::Billing, "billing"),
        (TurnFailureKind::LoginRequired, "login_required"),
    ] {
        assert_eq!(round_trip(&kind), json!(wire));
    }

    let full_failure = TurnFailure {
        kind: TurnFailureKind::UsageLimit,
        window_minutes: Some(300),
        resets_at: Some(1_767_225_600_000),
        login_command: Some("claude auth login".into()),
    };
    let failure_wire = round_trip(&full_failure);
    assert_eq!(
        failure_wire,
        json!({
            "kind": "usage_limit",
            "window_minutes": 300,
            "resets_at": 1_767_225_600_000u64,
            "login_command": "claude auth login"
        })
    );

    let minimal_failure = TurnFailure {
        kind: TurnFailureKind::Billing,
        window_minutes: None,
        resets_at: None,
        login_command: None,
    };
    assert_eq!(round_trip(&minimal_failure), json!({ "kind": "billing" }));

    let failed_turn = Turn {
        status: TurnStatus::Failed,
        error: Some("usage limit reached".into()),
        failure: Some(full_failure.clone()),
        ..turn()
    };
    assert_eq!(round_trip(&failed_turn)["failure"], failure_wire);

    let retry_with_failure = EventKind::RequestRetry {
        turn_id: TurnId("turn-1".into()),
        attempt: 1,
        max_retries: Some(3),
        delay_ms: Some(1500),
        message: "auth required".into(),
        failure: Some(TurnFailure {
            kind: TurnFailureKind::LoginRequired,
            window_minutes: None,
            resets_at: None,
            login_command: Some("codex login".into()),
        }),
    };
    let retry_wire = round_trip(&retry_with_failure);
    assert_eq!(
        retry_wire["failure"],
        json!({
            "kind": "login_required",
            "login_command": "codex login"
        })
    );

    let default_params: RuntimeLimitsParams =
        serde_json::from_value(json!({ "runtime": "codex" })).expect("default refresh loads");
    assert!(!default_params.refresh);
    assert!(round_trip(&default_params).get("refresh").is_none());

    let refresh_params = RuntimeLimitsParams {
        runtime: "codex".into(),
        refresh: true,
    };
    assert_eq!(
        round_trip(&refresh_params),
        json!({ "runtime": "codex", "refresh": true })
    );

    for (status, wire) in [
        (RuntimeLimitStatus::Allowed, "allowed"),
        (RuntimeLimitStatus::Warning, "warning"),
        (RuntimeLimitStatus::Exhausted, "exhausted"),
    ] {
        assert_eq!(round_trip(&status), json!(wire));
    }

    let limits = RuntimeLimits {
        runtime: "claude".into(),
        windows: vec![RuntimeLimitWindow {
            id: "five_hour".into(),
            window_minutes: Some(300),
            used_percent: 91,
            resets_at: Some(1_767_225_600_000),
            status: RuntimeLimitStatus::Warning,
        }],
        updated_at: Some(1_767_220_000_000),
    };
    assert_eq!(
        round_trip(&limits),
        json!({
            "runtime": "claude",
            "windows": [{
                "id": "five_hour",
                "window_minutes": 300,
                "used_percent": 91,
                "resets_at": 1_767_225_600_000u64,
                "status": "warning"
            }],
            "updated_at": 1_767_220_000_000u64
        })
    );

    let empty_limits = RuntimeLimits {
        runtime: "codex".into(),
        windows: vec![],
        updated_at: None,
    };
    assert_eq!(
        round_trip(&empty_limits),
        json!({ "runtime": "codex", "windows": [] })
    );
}
