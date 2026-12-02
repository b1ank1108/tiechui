use super::*;
use tiechui_plugin_api::{Module, ModuleConfig};

async fn harness(scripts: Vec<Script>) -> Harness {
    Harness::with_contributions(
        scripts,
        Arc::new(BoundedRetry::default()),
        json!({"type":"object"}),
        |registry| {
            tiechui_module_btw::BtwModule
                .register(registry, &ModuleConfig::default())
                .unwrap();
        },
    )
    .await
}
async fn command(h: &mut Harness, arguments: &str) {
    h.send(Op::RunCommand {
        name: "btw".into(),
        arguments: arguments.into(),
    })
    .await;
}
async fn action(h: &mut Harness, action: BtwAction) {
    h.send(Op::CommandInput {
        name: "btw".into(),
        data: serde_json::to_value(action).unwrap(),
    })
    .await;
}
async fn side(h: &mut Harness, predicate: impl Fn(&BtwView) -> bool) -> BtwView {
    let event = h.until(|event| match event {
        EventKind::Extension { name, data } if name == BTW_EVENT => matches!(serde_json::from_value::<BtwEvent>(data.clone()).unwrap(), BtwEvent::Update { view, .. } if predicate(&view)),
        _ => false,
    }).await;
    let EventKind::Extension { data, .. } = event.event else {
        unreachable!()
    };
    let BtwEvent::Update { view, .. } = serde_json::from_value(data).unwrap() else {
        unreachable!()
    };
    view
}
#[tokio::test]
async fn side_runs_during_main_stream_and_share_is_one_custom_message_for_next_request() {
    let (release, wait) = oneshot::channel();
    let main = Script {
        error: None,
        steps: VecDeque::from([
            Step::Wait(wait),
            Step::Event(StreamEvent::TextDelta {
                index: 0,
                delta: "MAIN_DONE".into(),
            }),
            Step::Event(finish(StopReason::EndTurn)),
        ]),
    };
    let mut h = harness(vec![main, answer("SIDE_ANSWER"), answer("NEXT_MAIN")]).await;
    h.input("MAIN_CONTEXT", InputDelivery::FollowUp).await;
    let main_turn = h.started_turn().await;
    let main_request = h.request().await;
    assert!(!main_request.tools.is_empty());
    command(&mut h, "SIDE_QUESTION").await;
    let request = h.request().await;
    assert!(!request.tools.is_empty());
    assert_eq!(request.model.0, "fake/a");
    let system = serde_json::to_string(&request.messages[0]).unwrap();
    assert!(
        system.contains("MAIN_CONTEXT")
            && system.contains("base")
            && system.contains("Tools are available")
    );
    let view = side(&mut h, |view| {
        !view.busy && view.messages.last().is_some_and(|m| m.complete)
    })
    .await;
    assert_eq!(view.messages[1].text, "SIDE_ANSWER");
    assert_eq!(view.total.cost_nano_usd, Some(5000));
    let before = h.snapshot().await.entries().len();
    action(&mut h, BtwAction::Share).await;
    side(&mut h, |view| {
        view.notice
            .as_ref()
            .is_some_and(|s| s.contains("Shared with main"))
    })
    .await;
    assert!(h.requests.try_recv().is_err());
    assert!(!h.seen.iter().any(
        |event| matches!(&event.event, EventKind::TurnCompleted { turn } if turn.id == main_turn)
    ));
    let saved = h.snapshot().await;
    assert_eq!(saved.entries().len(), before + 1);
    assert!(
        matches!(&saved.entries().last().unwrap().kind, EntryKind::CustomMessage { text, .. } if text.ends_with("SIDE_ANSWER"))
    );
    assert!(
        !serde_json::to_string(saved.entries())
            .unwrap()
            .contains("SIDE_QUESTION")
    );
    release.send(()).unwrap();
    h.end(TurnStatus::Completed).await;
    action(&mut h, BtwAction::Close).await;
    h.input("NEXT_QUESTION", InputDelivery::FollowUp).await;
    let next = h.request().await;
    assert!(users(&next).iter().any(|text| text.contains("SIDE_ANSWER")));
    assert!(
        !serde_json::to_string(&main_request)
            .unwrap()
            .contains("SIDE_ANSWER")
    );
    h.end(TurnStatus::Completed).await;
    h.stop().await;
}
#[tokio::test]
async fn stopping_and_epoch_navigation_discard_only_side_state() {
    let (release, wait) = oneshot::channel();
    let (_side_release, side_wait) = oneshot::channel();
    let main = Script {
        error: None,
        steps: VecDeque::from([
            Step::Wait(wait),
            Step::Event(StreamEvent::TextDelta {
                index: 0,
                delta: "MAIN_DONE".into(),
            }),
            Step::Event(finish(StopReason::EndTurn)),
        ]),
    };
    let held = Script {
        error: None,
        steps: VecDeque::from([
            Step::Event(StreamEvent::TextDelta {
                index: 0,
                delta: "SIDE_PARTIAL".into(),
            }),
            Step::Wait(side_wait),
        ]),
    };
    let mut h = harness(vec![main, held]).await;
    h.input("MAIN", InputDelivery::FollowUp).await;
    let turn = h.started_turn().await;
    h.request().await;
    command(&mut h, "question").await;
    h.request().await;
    side(&mut h, |v| {
        v.messages.last().is_some_and(|m| m.text == "SIDE_PARTIAL")
    })
    .await;
    action(&mut h, BtwAction::Stop).await;
    side(&mut h, |v| {
        !v.busy && v.messages.last().is_some_and(|m| m.interrupted)
    })
    .await;
    assert!(
        !h.seen
            .iter()
            .any(|e| matches!(&e.event, EventKind::TurnCompleted { turn: t } if t.id == turn))
    );
    release.send(()).unwrap();
    h.end(TurnStatus::Completed).await;
    let leaf = h.snapshot().await.current_leaf().unwrap().to_owned();
    for op in [Op::Reload, Op::Branch { entry_id: leaf }] {
        h.send(op).await;
        let event = h
            .until(|e| matches!(e, EventKind::ThreadStarted { .. }))
            .await;
        h.epoch = event.epoch;
        command(&mut h, "").await;
        let view = side(&mut h, |v| v.messages.is_empty()).await;
        assert!(!view.busy);
    }
    h.stop().await;
}

#[tokio::test]
async fn side_tools_edit_and_read_shared_files_without_adding_to_main_history() {
    let (release, wait) = oneshot::channel();
    let main = Script {
        error: None,
        steps: VecDeque::from([
            Step::Wait(wait),
            Step::Event(StreamEvent::TextDelta {
                index: 0,
                delta: "MAIN_DONE".into(),
            }),
            Step::Event(finish(StopReason::EndTurn)),
        ]),
    };
    let tool = |id: &str, name: &str, arguments| {
        Content::ToolCall(ToolCall {
            id: id.into(),
            name: name.into(),
            arguments,
            opaque: None,
        })
    };
    let mut h = Harness::with_contributions(
        vec![
            main,
            reply(vec![
                tool(
                    "write",
                    "write",
                    json!({"path":"side.txt","content":"side contents"}),
                ),
                tool("read", "read", json!({"path":"side.txt"})),
            ]),
            answer("SIDE_DONE"),
            answer("FOLLOWUP"),
        ],
        Arc::new(BoundedRetry::default()),
        json!({"type":"object"}),
        |registry| {
            tiechui_module_btw::BtwModule
                .register(registry, &ModuleConfig::default())
                .unwrap();
            tiechui_module_editing::EditingModule
                .register(registry, &ModuleConfig::default())
                .unwrap();
        },
    )
    .await;
    h.input("MAIN", InputDelivery::FollowUp).await;
    let main_turn = h.started_turn().await;
    h.request().await;
    let before = h.snapshot().await.entries().len();
    command(
        &mut h,
        "Create side.txt with side contents and read it back.",
    )
    .await;
    let first = h.request().await;
    assert!(first.tools.iter().any(|tool| tool.name == "write"));
    let continuation = h.request().await;
    let results: Vec<_> = continuation
        .messages
        .iter()
        .flat_map(|message| &message.content)
        .filter_map(|part| match part {
            Content::ToolResult(result) => Some(result),
            _ => None,
        })
        .collect();
    assert_eq!(results.len(), 2);
    assert!(results.iter().all(|result| !result.is_error));
    assert!(
        serde_json::to_string(results[1])
            .unwrap()
            .contains("side contents")
    );
    let view = side(&mut h, |view| !view.busy).await;
    assert!(view.messages.last().unwrap().text.contains("SIDE_DONE"));
    assert_eq!(view.total.input, 6);
    assert_eq!(
        std::fs::read_to_string(h._root.path().join("side.txt")).unwrap(),
        "side contents"
    );
    assert_eq!(h.snapshot().await.entries().len(), before);
    assert!(!h.seen.iter().any(
        |event| matches!(&event.event, EventKind::TurnCompleted { turn } if turn.id == main_turn)
    ));
    command(&mut h, "What did you read?").await;
    let followup = h.request().await;
    assert!(
        serde_json::to_string(&followup.messages)
            .unwrap()
            .contains("side contents")
    );
    side(&mut h, |view| !view.busy).await;
    release.send(()).unwrap();
    h.end(TurnStatus::Completed).await;
    h.stop().await;
}

#[tokio::test]
async fn side_calls_obey_the_same_permission_denials() {
    use tiechui_module_permissions::{HeadlessPolicy, PermissionsModule};
    let root = tempfile::tempdir().unwrap();
    let mut config = ModuleConfig::default();
    config.permissions.rules = Some(
        serde_json::from_value(json!([{"surface":"probe","pattern":"*","action":"deny"}])).unwrap(),
    );
    let permissions = PermissionsModule::headless(
        root.path().into(),
        root.path().into(),
        HeadlessPolicy::Unavailable,
    )
    .with_mode(tiechui_plugin_api::PermissionMode::Yolo);
    let mut h = Harness::with_contributions(
        vec![reply(vec![call("denied")]), answer("DENIED")],
        Arc::new(BoundedRetry::default()),
        json!({"type":"object"}),
        |registry| {
            tiechui_module_btw::BtwModule
                .register(registry, &config)
                .unwrap();
            permissions.register(registry, &config).unwrap();
        },
    )
    .await;
    command(&mut h, "Try the probe.").await;
    h.request().await;
    let next = h.request().await;
    assert!(
        next.messages
            .iter()
            .flat_map(|message| &message.content)
            .any(|part| matches!(part, Content::ToolResult(result) if result.is_error))
    );
    assert_eq!(h.tool.runs.load(Ordering::SeqCst), 0);
    side(&mut h, |view| !view.busy).await;
    h.stop().await;
}

#[tokio::test]
async fn stopping_a_side_tool_settles_it_and_keeps_tool_pairs_for_followup() {
    let mut h = harness(vec![reply(vec![call("held")]), answer("RECOVERED")]).await;
    command(&mut h, "").await;
    let view = side(&mut h, |view| view.messages.is_empty()).await;
    let (_release, wait) = oneshot::channel();
    h.tool
        .gates
        .lock()
        .unwrap()
        .insert(format!("command-{}-1-held", view.id), wait);
    command(&mut h, "Run the probe.").await;
    h.request().await;
    h.started.recv().await.unwrap();
    action(&mut h, BtwAction::Stop).await;
    side(&mut h, |view| {
        !view.busy
            && view
                .messages
                .last()
                .is_some_and(|message| message.interrupted)
    })
    .await;
    assert!(h.requests.try_recv().is_err());
    command(&mut h, "Continue answering without the probe.").await;
    let next = h.request().await;
    assert!(next.messages.iter().flat_map(|message| &message.content).any(|part| matches!(part, Content::ToolResult(result) if result.call_id == "held" && result.is_error)));
    side(&mut h, |view| !view.busy).await;
    h.stop().await;
}

struct InteractiveRequester {
    interactions: Interactions,
    requested: tokio::sync::mpsc::UnboundedSender<String>,
}

#[async_trait]
impl tiechui_module_permissions::ApprovalRequester for InteractiveRequester {
    async fn request(
        &self,
        request: tiechui_module_permissions::ApprovalRequest,
        cancel: CancellationToken,
    ) -> Result<tiechui_module_permissions::ApprovalDecision, ToolError> {
        let tiechui_module_permissions::ApprovalRequest {
            actor,
            turn_id,
            call,
            surface,
            values,
            matched_pattern,
            origin,
            session_patterns,
            ..
        } = request;
        let _ = self.requested.send(call.id.clone());
        let prompt = ApprovalRequest::Permission {
            actor: actor.map(String::into_boxed_str),
            call_id: call.id,
            tool: call.name,
            arguments: call.arguments,
            surface,
            values,
            matched_pattern,
            origin,
            session_patterns,
            preview: None,
        };
        Ok(
            match self
                .interactions
                .ask_for_turn(Some(turn_id), prompt, cancel)
                .await
            {
                Some(ApprovalDecision::AllowOnce) => {
                    tiechui_module_permissions::ApprovalDecision::AllowOnce
                }
                Some(ApprovalDecision::Deny { reason }) => {
                    tiechui_module_permissions::ApprovalDecision::Deny { reason }
                }
                _ => tiechui_module_permissions::ApprovalDecision::Deny {
                    reason: Some("Approval cancelled.".into()),
                },
            },
        )
    }
}

async fn approval_harness(
    scripts: Vec<Script>,
) -> (tempfile::TempDir, Harness, mpsc::UnboundedReceiver<String>) {
    use tiechui_module_permissions::PermissionsModule;

    let root = tempfile::tempdir().unwrap();
    let (req_tx, req_rx) = mpsc::unbounded_channel();
    let mut config = ModuleConfig::default();
    config.permissions.rules = Some(
        serde_json::from_value(json!([{"surface":"probe","pattern":"*","action":"ask"}])).unwrap(),
    );
    let h = Harness::with_interactions(
        scripts,
        Arc::new(BoundedRetry::default()),
        json!({"type":"object"}),
        |registry, interactions| {
            tiechui_module_btw::BtwModule
                .register(registry, &config)
                .unwrap();
            let permissions = PermissionsModule::with_requester(
                root.path().into(),
                root.path().into(),
                Arc::new(InteractiveRequester {
                    interactions: interactions.clone(),
                    requested: req_tx,
                }),
            );
            permissions.register(registry, &config).unwrap();
        },
    )
    .await;
    (root, h, req_rx)
}

async fn wait_approval_requested(h: &mut Harness) -> (ApprovalId, Option<TurnId>) {
    let ev = tokio::time::timeout(
        Duration::from_secs(2),
        h.until(|e| matches!(e, EventKind::ApprovalRequested { .. })),
    )
    .await
    .expect("timed out waiting for ApprovalRequested");
    let EventKind::ApprovalRequested {
        turn_id,
        approval_id,
        ..
    } = ev.event
    else {
        unreachable!()
    };
    (approval_id, turn_id)
}

async fn approve_side_and_finish(
    h: &mut Harness,
    approval_id: ApprovalId,
    turn_id: TurnId,
    expected_text: &str,
) {
    h.send(Op::ApprovalResponse {
        approval_id,
        turn_id: Some(turn_id),
        decision: ApprovalDecision::AllowOnce,
    })
    .await;
    let done = side(h, |v| !v.busy).await;
    assert!(done.messages.last().unwrap().text.contains(expected_text));
    assert_eq!(h.tool.runs.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn interrupting_main_turn_preserves_side_approval_and_side_turn_id() {
    let (_root, mut h, mut req_rx) = approval_harness(vec![
        reply(vec![call("main_probe")]),
        reply(vec![call("side_probe")]),
        answer("SIDE_APPROVED"),
    ])
    .await;

    h.input("MAIN_CALL", InputDelivery::FollowUp).await;
    let main_turn = h.started_turn().await;
    h.request().await;
    assert_eq!(req_rx.recv().await.unwrap(), "main_probe");
    let (main_approval, main_prompt_turn) = wait_approval_requested(&mut h).await;
    assert_eq!(main_prompt_turn, Some(main_turn.clone()));

    command(&mut h, "SIDE_CALL").await;
    let opened = side(&mut h, |v| v.busy).await;
    let side_turn = TurnId(format!("{}-1", opened.id));
    h.request().await;
    let second_call = req_rx.recv().await.unwrap();
    assert!(second_call.starts_with(&format!("command-{}-", side_turn.0)));
    tokio::time::sleep(Duration::from_millis(20)).await;

    h.send(Op::Interrupt {
        turn_id: main_turn.clone(),
    })
    .await;
    let resolved = h
        .until(|e| matches!(e, EventKind::ApprovalResolved { approval_id } if *approval_id == main_approval))
        .await;
    assert!(matches!(
        resolved.event,
        EventKind::ApprovalResolved { approval_id } if approval_id == main_approval
    ));

    let (side_approval, side_prompt_turn) = wait_approval_requested(&mut h).await;
    assert_eq!(side_prompt_turn, Some(side_turn.clone()));

    h.end(TurnStatus::Interrupted).await;

    h.send(Op::ApprovalResponse {
        approval_id: side_approval.clone(),
        turn_id: Some(main_turn.clone()),
        decision: ApprovalDecision::AllowOnce,
    })
    .await;
    let err_ev = h
        .until(|e| matches!(e, EventKind::Error { message } if message.contains(&side_approval.0)))
        .await;
    assert!(
        matches!(&err_ev.event, EventKind::Error { message } if message.contains(&side_turn.0) && message.contains(&main_turn.0))
    );
    assert_eq!(h.tool.runs.load(Ordering::SeqCst), 0);

    approve_side_and_finish(&mut h, side_approval, side_turn, "SIDE_APPROVED").await;
    h.stop().await;
}

async fn start_side_waiting_approval(
    h: &mut Harness,
    req_rx: &mut mpsc::UnboundedReceiver<String>,
    prompt: &str,
) -> (TurnId, ApprovalId) {
    start_side_waiting_approval_seq(h, req_rx, prompt, 1).await
}

async fn start_side_waiting_approval_seq(
    h: &mut Harness,
    req_rx: &mut mpsc::UnboundedReceiver<String>,
    prompt: &str,
    answer_seq: u64,
) -> (TurnId, ApprovalId) {
    command(h, prompt).await;
    let opened = side(h, |v| v.busy).await;
    let side_turn = TurnId(format!("{}-{answer_seq}", opened.id));
    h.request().await;
    let call_id = req_rx.recv().await.unwrap();
    assert!(call_id.starts_with(&format!("command-{}-", side_turn.0)));
    let (approval_id, prompt_turn) = wait_approval_requested(h).await;
    assert_eq!(prompt_turn, Some(side_turn.clone()));
    (side_turn, approval_id)
}

async fn queue_main_probe_behind_side(
    h: &mut Harness,
    req_rx: &mut mpsc::UnboundedReceiver<String>,
    prompt: &str,
) -> TurnId {
    h.input(prompt, InputDelivery::FollowUp).await;
    let main_turn = h.started_turn().await;
    h.request().await;
    assert_eq!(req_rx.recv().await.unwrap(), "main_probe");
    tokio::time::sleep(Duration::from_millis(20)).await;
    main_turn
}

#[tokio::test]
async fn interrupting_main_turn_queued_behind_side_head_keeps_side_head_pending() {
    let (_root, mut h, mut req_rx) = approval_harness(vec![
        reply(vec![call("side_probe")]),
        reply(vec![call("main_probe")]),
        answer("SIDE_HEAD_OK"),
    ])
    .await;

    let (side_turn, side_approval) =
        start_side_waiting_approval(&mut h, &mut req_rx, "SIDE_FIRST").await;
    let main_turn = queue_main_probe_behind_side(&mut h, &mut req_rx, "MAIN_SECOND").await;

    h.send(Op::Interrupt {
        turn_id: main_turn.clone(),
    })
    .await;
    h.end(TurnStatus::Interrupted).await;
    assert!(!h.seen.iter().any(|ev| matches!(
        &ev.event,
        EventKind::ApprovalResolved { approval_id } if approval_id == &side_approval
    )));

    approve_side_and_finish(&mut h, side_approval, side_turn, "SIDE_HEAD_OK").await;
    h.stop().await;
}

async fn wait_side_interrupted(h: &mut Harness, approval_id: &ApprovalId) {
    h.until(|e| matches!(e, EventKind::ApprovalResolved { approval_id: id } if id == approval_id))
        .await;
    let settled = side(h, |v| !v.busy).await;
    assert!(settled.messages.last().unwrap().interrupted);
}

#[tokio::test]
async fn interrupting_side_turn_cancels_btw_and_promotes_main_approval() {
    let (_root, mut h, mut req_rx) = approval_harness(vec![
        reply(vec![call("side_probe")]),
        reply(vec![call("main_probe")]),
        answer("MAIN_APPROVED"),
    ])
    .await;

    let (side_turn, side_approval) =
        start_side_waiting_approval(&mut h, &mut req_rx, "SIDE_HEAD").await;
    let main_turn = queue_main_probe_behind_side(&mut h, &mut req_rx, "MAIN_BEHIND").await;

    h.send(Op::Interrupt {
        turn_id: TurnId("stale-turn".into()),
    })
    .await;
    h.send(Op::Interrupt {
        turn_id: side_turn.clone(),
    })
    .await;

    h.until(|e| matches!(e, EventKind::ApprovalResolved { approval_id } if *approval_id == side_approval))
        .await;
    let (main_approval, main_prompt_turn) = wait_approval_requested(&mut h).await;
    assert_eq!(main_prompt_turn, Some(main_turn.clone()));
    let settled = side(&mut h, |v| !v.busy).await;
    assert!(settled.messages.last().unwrap().interrupted);
    assert!(!h.seen.iter().any(|ev| matches!(
        &ev.event,
        EventKind::TurnCompleted { turn } if turn.id == main_turn
    )));

    h.send(Op::ApprovalResponse {
        approval_id: main_approval,
        turn_id: Some(main_turn),
        decision: ApprovalDecision::AllowOnce,
    })
    .await;
    h.request().await;
    h.end(TurnStatus::Completed).await;
    assert_eq!(h.tool.runs.load(Ordering::SeqCst), 1);
    h.stop().await;
}

#[tokio::test]
async fn interrupting_side_turn_while_main_idle_cancels_btw_and_withdraws_approval() {
    let (_root, mut h, mut req_rx) = approval_harness(vec![reply(vec![call("side_probe")])]).await;

    let (side_turn, side_approval) =
        start_side_waiting_approval(&mut h, &mut req_rx, "SIDE_IDLE").await;
    h.send(Op::Interrupt { turn_id: side_turn }).await;
    wait_side_interrupted(&mut h, &side_approval).await;
    assert_eq!(h.tool.runs.load(Ordering::SeqCst), 0);
    h.stop().await;
}

#[tokio::test]
async fn side_post_tool_use_on_failure_block_stops_before_next_model_request() {
    let (_root, _cwd, hooks) = super::hooks_tests::load_hooks(json!({
        "PostToolUse": [{"hooks": [{
            "type": "command",
            "command": "python3",
            "args": ["-c", "import sys; sys.stderr.write('btw-post-guard-boom'); sys.exit(1)"],
            "onFailure": "block"
        }]}]
    }));
    let mut h = Harness::with_contributions(
        vec![reply(vec![call("side_hooked")]), answer("SHOULD_NOT_RUN")],
        Arc::new(BoundedRetry::default()),
        json!({"type":"object","properties":{"value":{"type":"string"}},"required":["value"]}),
        |registry| {
            tiechui_module_btw::BtwModule
                .register(registry, &ModuleConfig::default())
                .unwrap();
            hooks.register(registry, &ModuleConfig::default()).unwrap();
        },
    )
    .await;

    command(&mut h, "Run the side probe.").await;
    h.request().await;
    let settled = side(&mut h, |view| !view.busy).await;
    let reply_msg = settled.messages.last().unwrap();
    assert!(!reply_msg.complete, "{reply_msg:?}");
    assert!(
        reply_msg
            .error
            .as_deref()
            .is_some_and(|err| err.contains("btw-post-guard-boom")),
        "{reply_msg:?}"
    );
    assert_eq!(h.tool.runs.load(Ordering::SeqCst), 1);
    assert!(h.requests.try_recv().is_err());
    h.stop().await;
}

#[tokio::test]
async fn late_interrupt_from_previous_side_answer_preserves_next_side_answer_and_approval() {
    let (_root, mut h, mut req_rx) = approval_harness(vec![
        reply(vec![call("side_probe_1")]),
        answer("FIRST_DONE"),
        reply(vec![call("side_probe_2")]),
        answer("SECOND_DONE"),
    ])
    .await;

    let (first_turn, first_approval) =
        start_side_waiting_approval_seq(&mut h, &mut req_rx, "SIDE_Q1", 1).await;
    approve_side_and_finish(&mut h, first_approval, first_turn.clone(), "FIRST_DONE").await;

    let (second_turn, second_approval) =
        start_side_waiting_approval_seq(&mut h, &mut req_rx, "SIDE_Q2", 2).await;
    assert_ne!(first_turn, second_turn);

    h.send(Op::Interrupt {
        turn_id: first_turn,
    })
    .await;
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(!h.seen.iter().any(|ev| matches!(
        &ev.event,
        EventKind::ApprovalResolved { approval_id } if approval_id == &second_approval
    )));

    h.send(Op::ApprovalResponse {
        approval_id: second_approval,
        turn_id: Some(second_turn),
        decision: ApprovalDecision::AllowOnce,
    })
    .await;
    let done = side(&mut h, |v| !v.busy).await;
    assert!(done.messages.last().unwrap().text.contains("SECOND_DONE"));
    assert_eq!(h.tool.runs.load(Ordering::SeqCst), 2);
    h.stop().await;
}
