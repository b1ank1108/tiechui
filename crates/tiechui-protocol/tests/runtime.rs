use serde_json::json;
use tiechui_protocol::*;

#[test]
fn native_capabilities_allow_every_gated_entry() {
    let native = RuntimeCapabilities::native();
    for op in [
        Op::Retry,
        Op::Compact { instructions: None },
        Op::RunShell {
            command: "ls".into(),
        },
        Op::SwitchRuntime {
            runtime: "codex".into(),
            model: None,
            thinking: None,
            runtime_options: None,
        },
    ] {
        assert_eq!(native.unsupported_op(&op), None);
    }
    for method in [
        "session/branch",
        "session/fork",
        "session/rewind",
        "btw/ask",
    ] {
        assert_eq!(native.unsupported_method(method), None);
    }
}

#[test]
fn a_runtime_lacking_a_capability_refuses_exactly_its_entries() {
    let caps = RuntimeCapabilities {
        commands: true,
        ..RuntimeCapabilities::minimal()
    };
    assert_eq!(caps.unsupported_op(&Op::Retry), Some("retry"));
    assert_eq!(
        caps.unsupported_op(&Op::RunCommand {
            name: "x".into(),
            arguments: String::new()
        }),
        None
    );
    assert_eq!(
        caps.unsupported_op(&Op::SetThinking {
            level: ThinkingLevel::High
        }),
        Some("set_thinking")
    );
    assert_eq!(
        caps.unsupported_op(&Op::SwitchRuntime {
            runtime: "codex".into(),
            model: None,
            thinking: None,
            runtime_options: None,
        }),
        Some("switch_runtime")
    );
    assert_eq!(caps.unsupported_op(&Op::Reload), None);
    assert_eq!(
        caps.unsupported_method("session/fork"),
        Some("session/fork")
    );
    assert_eq!(caps.unsupported_method("btw/open"), Some("btw/open"));
    assert_eq!(caps.unsupported_method("turn/undo"), None);
    assert_eq!(caps.unsupported_method("session/list"), None);
}

#[test]
fn gated_methods_are_refused_without_their_capability() {
    let cases = [
        (
            "session/branch",
            RuntimeCapabilities {
                branch: true,
                ..RuntimeCapabilities::minimal()
            },
        ),
        (
            "session/fork",
            RuntimeCapabilities {
                fork: true,
                ..RuntimeCapabilities::minimal()
            },
        ),
        (
            "session/rewind",
            RuntimeCapabilities {
                rewind: true,
                ..RuntimeCapabilities::minimal()
            },
        ),
        (
            "btw/ask",
            RuntimeCapabilities {
                side_chat: true,
                ..RuntimeCapabilities::minimal()
            },
        ),
    ];
    let minimal = RuntimeCapabilities::minimal();
    for (method, allowed) in &cases {
        assert_eq!(minimal.unsupported_method(method), Some(*method));
        assert_eq!(allowed.unsupported_method(method), None);
        for (other, _) in &cases {
            if other != method {
                assert_eq!(allowed.unsupported_method(other), Some(*other));
            }
        }
    }
}

#[test]
fn the_permissions_command_is_gated_by_permissions_and_every_other_command_by_commands() {
    let run = |name: &str| Op::RunCommand {
        name: name.into(),
        arguments: String::new(),
    };
    let commands_only = RuntimeCapabilities {
        commands: true,
        ..RuntimeCapabilities::minimal()
    };
    assert_eq!(
        commands_only.unsupported_op(&run("permissions")),
        Some("permissions")
    );
    assert_eq!(commands_only.unsupported_op(&run("review")), None);

    let permissions_only = RuntimeCapabilities {
        permissions: true,
        ..RuntimeCapabilities::minimal()
    };
    assert_eq!(permissions_only.unsupported_op(&run("permissions")), None);
    assert_eq!(
        permissions_only.unsupported_op(&run("review")),
        Some("run_command")
    );
    assert_eq!(
        permissions_only.unsupported_op(&Op::CommandInput {
            name: "permissions".into(),
            data: serde_json::Value::Null,
        }),
        Some("command_input")
    );
    assert_eq!(
        RuntimeCapabilities::native().unsupported_op(&run("permissions")),
        None
    );
}

#[test]
fn clamping_prefers_the_nearest_higher_level() {
    use ThinkingLevel::*;
    let supported = [Low, High, Max];
    assert_eq!(Off.clamp(&supported), Low);
    assert_eq!(Medium.clamp(&supported), High);
    assert_eq!(Xhigh.clamp(&supported), Max);
    assert_eq!(High.clamp(&supported), High);
    assert_eq!(Max.clamp(&[Off, Low]), Low);
    assert_eq!(High.clamp(&[Off]), Off);
    assert_eq!(Medium.clamp(&[]), Medium);
}

#[test]
fn command_info_kind_defaults_to_command_and_is_omitted_then() {
    let command: CommandInfo =
        serde_json::from_value(json!({"name": "review", "description": "d"})).unwrap();
    assert_eq!(command.kind, CommandKind::Command);
    let wire = serde_json::to_value(&command).unwrap();
    assert!(wire.get("kind").is_none(), "{wire}");

    let skill: CommandInfo =
        serde_json::from_value(json!({"name": "pdf", "description": "d", "kind": "skill"}))
            .unwrap();
    assert_eq!(skill.kind, CommandKind::Skill);
    assert_eq!(serde_json::to_value(&skill).unwrap()["kind"], "skill");
}

#[test]
fn capabilities_serialize_with_a_lowercase_steering_mode() {
    let value = serde_json::to_value(RuntimeCapabilities::minimal()).unwrap();
    assert_eq!(value["steering"], "inject");
    assert_eq!(value["branch"], false);
    let queue: RuntimeCapabilities = serde_json::from_value(json!({
        "steering": "queue", "branch": false, "fork": false, "rewind": false, "retry": false,
        "compact": false, "side_chat": false, "commands": false, "permissions": false,
        "thinking": false,
        "model": false, "shell": false,
    }))
    .unwrap();
    assert_eq!(queue.steering, SteeringMode::Queue);
}

#[test]
fn subagent_and_derived_turn_items_are_custom_items_that_round_trip() {
    let child = SubagentItem {
        id: ItemId("a1:text-1".into()),
        parent_call_id: ItemId("spawn-a1".into()),
        agent_id: "a1".into(),
        item: KnownItem::AssistantMessage {
            id: ItemId("a1:text-1".into()),
            text: "hi".into(),
        },
    }
    .into_item();
    let wire = serde_json::to_value(&child).unwrap();
    assert_eq!(wire["kind"], SUBAGENT_ITEM_KIND);
    assert_eq!(wire["id"], "a1:text-1");
    assert_eq!(wire["parent_call_id"], "spawn-a1");
    assert_eq!(wire["item"]["kind"], "assistant_message");
    let decoded: Item = serde_json::from_value(wire).unwrap();
    assert_eq!(decoded, child);
    assert_eq!(SubagentItem::from_item(&decoded).unwrap().agent_id, "a1");
    assert_eq!(SubagentStatus::from_item(&decoded), None);

    let status = SubagentStatus {
        id: SubagentStatus::item_id("a1"),
        parent_call_id: ItemId("spawn-a1".into()),
        agent_id: "a1".into(),
        name: None,
        state: SubagentState::Waiting,
        message: None,
    }
    .into_item();
    let wire = serde_json::to_value(&status).unwrap();
    assert_eq!(
        wire,
        json!({"kind": "runtime.subagent_status", "id": "subagent-status:a1",
            "parent_call_id": "spawn-a1", "agent_id": "a1", "state": "waiting"})
    );

    let marker = DerivedTurnMarker {
        id: ItemId("t-derived".into()),
        derived_from: TurnId("t0".into()),
        reason: DerivedReason::Subagent,
    }
    .into_item();
    assert_eq!(
        serde_json::to_value(&marker).unwrap(),
        json!({"kind": "runtime.derived_turn", "id": "t-derived",
            "derived_from": "t0", "reason": "subagent"})
    );
    assert!(DerivedTurnMarker::from_item(&marker).is_some());

    let handoff = RuntimeHandoff {
        id: ItemId("h1".into()),
        from_runtime: "chui".into(),
        to_runtime: "codex".into(),
        from_thread_id: None,
        to_thread_id: Some("ext-1".into()),
        strategy: HandoffStrategy::FullThreadSummary,
        covered_turns: 2,
        first_entry_id: Some("e1".into()),
        last_entry_id: Some("e4".into()),
        omitted_items: 1,
        text: "handoff body".into(),
    };
    let item = handoff.clone().into_item();
    let wire = serde_json::to_value(&item).unwrap();
    assert_eq!(wire["kind"], HANDOFF_KIND);
    assert_eq!(wire["strategy"], "full_thread_summary");
    assert_eq!(wire["covered_turns"], 2);
    assert_eq!(RuntimeHandoff::from_item(&item), Some(handoff));
}

#[test]
fn session_origin_protocol_types_round_trip() {
    let legacy_summary: app::SessionSummary = serde_json::from_value(json!({
        "thread_id": "t1",
        "path": "/tmp/t1.jsonl",
        "cwd": "/tmp/work",
        "created_at": 1,
        "modified": 2,
        "first_message": "hi",
        "title": null,
        "archived_at": null,
        "parent": null,
        "live": null
    }))
    .unwrap();
    assert_eq!(legacy_summary.origin, None);
    let legacy_wire = serde_json::to_value(&legacy_summary).unwrap();
    assert!(legacy_wire.get("origin").is_none());

    let origin_cases = [
        (
            app::SessionOriginView {
                session_id: ThreadId("orig-1".into()),
                bot_id: None,
                title: Some("Origin title".into()),
                archived: false,
            },
            false,
            true,
        ),
        (
            app::SessionOriginView {
                session_id: ThreadId("orig-2".into()),
                bot_id: Some("bot-1".into()),
                title: None,
                archived: true,
            },
            true,
            false,
        ),
    ];
    for (origin, has_bot, has_title) in origin_cases {
        let mut summary = legacy_summary.clone();
        summary.origin = Some(origin.clone());
        let wire = serde_json::to_value(&summary).unwrap();
        assert_eq!(wire["origin"]["session_id"], origin.session_id.0);
        assert_eq!(wire["origin"]["archived"], origin.archived);
        assert_eq!(wire["origin"].get("bot_id").is_some(), has_bot);
        assert_eq!(wire["origin"].get("title").is_some(), has_title);
        let decoded: app::SessionSummary = serde_json::from_value(wire).unwrap();
        assert_eq!(decoded.origin, Some(origin));
    }

    let notice = NotificationItem {
        source: NotificationSource::Session,
        task_id: "sess-9".into(),
        name: None,
        outcome: NotificationOutcome::Completed,
        summary: "session completed".into(),
        detail: Some(NotificationDetail {
            runtime: Some("codex".into()),
            open_steps: Some(2),
            ..Default::default()
        }),
        timestamp: 42,
    };
    let notice_wire = serde_json::to_value(&notice).unwrap();
    assert_eq!(notice_wire["source"], "session");
    assert_eq!(notice_wire["detail"]["runtime"], "codex");
    assert_eq!(notice_wire["detail"]["open_steps"], 2);
    let decoded_notice: NotificationItem = serde_json::from_value(notice_wire).unwrap();
    assert_eq!(decoded_notice, notice);

    let default_detail_wire = serde_json::to_value(NotificationDetail::default()).unwrap();
    assert!(default_detail_wire.get("runtime").is_none());
    assert!(default_detail_wire.get("open_steps").is_none());

    for branch in [None, Some("wt-feat".to_owned())] {
        let started = SessionStarted {
            id: ItemId("ss-1".into()),
            session_id: ThreadId("sess-2".into()),
            title: "Build parser".into(),
            runtime: "claude".into(),
            project: "tiechui".into(),
            project_path: "/tmp/tiechui".into(),
            branch: branch.clone(),
            bot_id: None,
        };
        let item = started.clone().into_item();
        let wire = serde_json::to_value(&item).unwrap();
        assert_eq!(wire["kind"], SESSION_STARTED_KIND);
        assert_eq!(SESSION_STARTED_KIND, "runtime.session_started");
        assert_eq!(wire["session_id"], "sess-2");
        assert_eq!(wire.get("branch").is_some(), branch.is_some());
        assert_eq!(SessionStarted::from_item(&item), Some(started));
    }
    assert_eq!(
        SessionStarted::from_item(&Item::Known(KnownItem::AssistantMessage {
            id: ItemId("a1".into()),
            text: "hi".into(),
        })),
        None
    );
}

#[test]
fn open_params_and_snapshots_from_servers_without_runtimes_decode() {
    let params: app::SessionOpenParams = serde_json::from_value(json!({"cwd": "/w"})).unwrap();
    assert_eq!(params.runtime, None);
    let snapshot: app::Snapshot = serde_json::from_value(json!({
        "thread_id": "t", "path": "/p", "cwd": "/w", "seq": 0, "events": [],
    }))
    .unwrap();
    assert_eq!(snapshot.runtime, None);
    assert_eq!(snapshot.capabilities, None);
    let wire = serde_json::to_value(&snapshot).unwrap();
    assert!(wire.get("runtime").is_none() && wire.get("capabilities").is_none());
}

#[test]
fn switch_runtime_carries_optional_thinking_and_runtime_options() {
    let legacy: Op = serde_json::from_value(json!({
        "kind": "switch_runtime",
        "runtime": "codex",
    }))
    .unwrap();
    assert_eq!(
        legacy,
        Op::SwitchRuntime {
            runtime: "codex".into(),
            model: None,
            thinking: None,
            runtime_options: None,
        }
    );
    let wire = serde_json::to_value(&legacy).unwrap();
    assert!(wire.get("model").is_none());
    assert!(wire.get("thinking").is_none());
    assert!(wire.get("runtime_options").is_none());

    let with_options = Op::SwitchRuntime {
        runtime: "codex".into(),
        model: Some("codex/gpt-5".into()),
        thinking: Some(ThinkingLevel::High),
        runtime_options: Some(RuntimeOptions {
            effort: Some("high".into()),
            service_tier: Some("fast".into()),
        }),
    };
    let wire = serde_json::to_value(&with_options).unwrap();
    assert_eq!(wire["thinking"], "high");
    assert_eq!(wire["runtime_options"]["effort"], "high");
    assert_eq!(wire["runtime_options"]["service_tier"], "fast");
    assert_eq!(serde_json::from_value::<Op>(wire).unwrap(), with_options);
}

#[test]
fn runtime_models_params_and_result_round_trip() {
    let params: app::RuntimeModelsParams =
        serde_json::from_value(json!({"runtime": "codex"})).unwrap();
    assert_eq!(params.runtime, "codex");
    assert!(!params.refresh);
    assert!(
        serde_json::to_value(&params)
            .unwrap()
            .get("refresh")
            .is_none()
    );

    let refreshed: app::RuntimeModelsParams =
        serde_json::from_value(json!({"runtime": "claude", "refresh": true})).unwrap();
    assert!(refreshed.refresh);
    assert_eq!(serde_json::to_value(&refreshed).unwrap()["refresh"], true);

    let result = app::RuntimeModelsResult {
        runtime: "codex".into(),
        models: vec![ModelInfo {
            provider: "codex".into(),
            id: "gpt-5".into(),
            context_window: 0,
            reasoning: true,
            thinking_levels: Vec::new(),
            runtime_options: Some(Box::new(RuntimeModelOptions {
                efforts: vec![RuntimeOption::new("high")],
                service_tiers: vec![RuntimeOption::new("fast")],
                default_effort: Some("high".into()),
                default_service_tier: None,
            })),
        }],
        default_model: Some("gpt-5".into()),
        fetched_at: 1_700_000_000_000,
    };
    let wire = serde_json::to_value(&result).unwrap();
    assert_eq!(wire["runtime"], "codex");
    assert_eq!(wire["default_model"], "gpt-5");
    assert_eq!(wire["fetched_at"], 1_700_000_000_000_u64);
    assert_eq!(
        serde_json::from_value::<app::RuntimeModelsResult>(wire).unwrap(),
        result
    );
}
