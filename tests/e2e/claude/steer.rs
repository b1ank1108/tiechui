use super::*;
use tiechui_protocol::{InputContent, QueuedInput, QueuedInputState};

pub(super) fn command_lifecycle(state: &str) -> Value {
    frame(
        "command_lifecycle",
        json!({
            "command_uuid": "$uuid",
            "state": state,
            "uuid": "00000000-0000-4000-8000-000000000001",
            "written_at": "2026-12-27T06:00:00.000Z",
        }),
    )
}

fn steer_expect(text: &str) -> Value {
    expect(json!({
        "type": "user",
        "priority": "next",
        "message": {"role": "user", "content": [{"type": "text", "text": text}]},
    }))
}

fn steer_expect_with_image(text: &str) -> Value {
    expect(json!({
        "type": "user",
        "priority": "next",
        "message": {"role": "user", "content": [
            {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": PNG_1X1}},
            {"type": "text", "text": text},
        ]},
    }))
}

fn cancel_async_step(emit_cancelled: bool) -> Vec<Value> {
    let mut steps = vec![expect(json!({
        "type": "control_request",
        "request": {"subtype": "cancel_async_message"},
    }))];
    if emit_cancelled {
        steps.extend([
            command_lifecycle("cancelled"),
            emit(json!({"type": "control_response", "response": {
                "subtype": "success",
                "request_id": "$id",
                "response": {"cancelled": true, "message_uuid": "$uuid"},
            }})),
        ]);
    }
    steps
}

fn aborted_tools_result() -> Value {
    frame(
        "result",
        json!({
            "subtype": "error_during_execution",
            "is_error": true,
            "errors": ["[ede_diagnostic] result_type=user last_content_type=n/a stop_reason=tool_use"],
            "terminal_reason": "aborted_tools",
            "stop_reason": "tool_use",
        }),
    )
}

fn interrupt_aborted_steps(still_queued: Value) -> Vec<Value> {
    vec![
        expect(json!({"type": "control_request", "request": {"subtype": "interrupt"}})),
        emit(json!({"type": "control_response", "response": {
            "subtype": "success",
            "request_id": "$id",
            "response": {"still_queued": still_queued},
        }})),
        aborted_tools_result(),
    ]
}

fn tool_turn_prefix(cmd: &str) -> Vec<Value> {
    let input = json!({"command": cmd, "description": "wait"});
    let mut steps = handshake();
    steps.push(user_message("go"));
    steps.extend([system("init", json!({})), message_start("msg_1")]);
    steps.extend(tool_use("msg_1", 0, "toolu_1", "Bash", &input));
    steps
}

fn queued_steer_prefix(text: &str, tail: Value) -> Vec<Value> {
    let mut steps = tool_turn_prefix("sleep 8");
    steps.extend([
        steer_expect(text),
        command_lifecycle("queued"),
        tool_result("toolu_1", json!("ready"), false),
        tail,
    ]);
    steps
}

fn assistant_text(msg_id: &str, uuid: &str, text: &str) -> Vec<Value> {
    let mut steps = streamed_block(msg_id, 0, "text", &[text]);
    steps.push(frame(
        "assistant",
        json!({
            "uuid": uuid,
            "message": {
                "id": msg_id,
                "model": "claude-sonnet-4-6",
                "content": [{"type": "text", "text": text}],
            },
        }),
    ));
    steps
}

fn queue_of(
    view: &Snapshot,
) -> (
    Vec<QueuedInput>,
    Vec<QueuedInput>,
    bool,
    Option<QueuePauseReason>,
) {
    view.events
        .iter()
        .rev()
        .find_map(|event| match &event.event {
            EventKind::QueueUpdated {
                steering,
                follow_up,
                paused,
                pause_reason,
            } => Some((steering.clone(), follow_up.clone(), *paused, *pause_reason)),
            _ => None,
        })
        .expect("missing queue_updated in snapshot")
}

fn snapshot_turns(view: &Snapshot) -> Vec<tiechui_protocol::Turn> {
    view.events
        .iter()
        .find_map(|event| match &event.event {
            EventKind::ThreadStarted { thread, .. } => Some(thread.turns.clone()),
            _ => None,
        })
        .expect("missing thread_started in snapshot")
}

fn user_contents(items: &[Item]) -> Vec<Vec<InputContent>> {
    items
        .iter()
        .filter_map(|item| match item {
            Item::Known(KnownItem::UserMessage { content, .. }) => Some(content.clone()),
            _ => None,
        })
        .collect()
}

fn snapshot_user_contents(view: &Snapshot) -> Vec<Vec<InputContent>> {
    let mut contents = Vec::new();
    for event in &view.events {
        match &event.event {
            EventKind::ThreadStarted { thread, .. } => {
                for turn in &thread.turns {
                    contents.extend(user_contents(&turn.items));
                }
            }
            EventKind::ItemCompleted {
                item: Item::Known(KnownItem::UserMessage { content, .. }),
                ..
            } => contents.push(content.clone()),
            _ => {}
        }
    }
    contents
}

fn text_content(text: &str) -> Vec<InputContent> {
    vec![InputContent::Text {
        text: text.to_owned(),
    }]
}

fn image_and_text_content(text: &str) -> Vec<InputContent> {
    vec![
        InputContent::Image {
            mime_type: "image/png".into(),
            data: PNG_1X1.into(),
        },
        InputContent::Text {
            text: text.to_owned(),
        },
    ]
}

async fn start_tool_turn(client: &mut Client, fixture: &Fixture) -> (Snapshot, TurnId) {
    let opened = open(client, fixture, None).await;
    submit(client, &opened.thread_id.0, "go", "follow_up").await;
    let events = client
        .until(|kind| {
            matches!(
                kind,
                EventKind::ItemCompleted {
                    item: Item::Known(KnownItem::ToolCall { .. }),
                    ..
                }
            )
        })
        .await;
    let turn_id = events
        .iter()
        .find_map(|e| match &e.event.event {
            EventKind::TurnStarted { turn } => Some(turn.id.clone()),
            _ => None,
        })
        .expect("missing turn_started before tool call");
    (opened, turn_id)
}

async fn wait_for_tool_result(client: &mut Client) {
    client
        .until(|kind| {
            matches!(
                kind,
                EventKind::ItemCompleted {
                    item: Item::Known(KnownItem::ToolResult { .. }),
                    ..
                }
            )
        })
        .await;
}

async fn view_of(client: &mut Client, thread: &str) -> Snapshot {
    snapshot(
        client
            .ok("session/snapshot", json!({"thread_id": thread}))
            .await,
    )
}

async fn close_and_reopen(client: &mut Client, opened: &Snapshot) -> Snapshot {
    client
        .ok("session/close", json!({"thread_id": opened.thread_id}))
        .await;
    snapshot(
        client
            .ok("session/open", json!({"path": opened.path}))
            .await,
    )
}

async fn set_paused(client: &mut Client, thread: &str, paused: bool) {
    submit_op(
        client,
        thread,
        json!({"kind": "set_queue_paused", "paused": paused}),
    )
    .await;
}

fn assert_waiting_follow_up(
    view: &Snapshot,
    text: &str,
    expected_pause_reason: Option<QueuePauseReason>,
) {
    let (steering, follow_up, paused, pause_reason) = queue_of(view);
    assert!(steering.is_empty(), "steer must not stay sending");
    assert_eq!(follow_up.len(), 1);
    assert_eq!(follow_up[0].content, text_content(text));
    assert_eq!(follow_up[0].state, QueuedInputState::Queued);
    assert_eq!(follow_up[0].failure, None);
    assert!(paused);
    assert_eq!(pause_reason, expected_pause_reason);
}

fn finish_and_check(fixture: &Fixture, status: std::process::ExitStatus) {
    assert!(status.success());
    assert_script_followed(fixture);
}

#[tokio::test]
async fn claude_steer_read_inside_turn() {
    let fixture = Fixture::new();
    let input = json!({"command": "echo wait", "description": "wait"});
    let mut steps = tool_turn_prefix("echo wait");
    steps.extend([
        steer_expect("STEER0"),
        command_lifecycle("queued"),
        can_use_tool("perm-1", "Bash", &input, "toolu_1"),
        expect_permission_answer(
            "perm-1",
            json!({"behavior": "allow", "updatedInput": input}),
        ),
        tool_result("toolu_1", json!("(Bash completed with no output)"), false),
        command_lifecycle("started"),
    ]);
    steps.extend(assistant_text(
        "msg_2",
        "44b7680e-d30e-4a76-b58b-8b6bcba6504d",
        "answer 2",
    ));
    steps.extend([command_lifecycle("completed"), result_ok("answer 2")]);
    fixture.script(steps);

    let mut client = fixture.client();
    let (opened, _) = start_tool_turn(&mut client, &fixture).await;
    let thread = &opened.thread_id.0;

    submit(&mut client, thread, "STEER0", "steer").await;
    let (_, approval_id, _) = next_approval(&mut client).await;

    let view = view_of(&mut client, thread).await;
    let (steering, follow_up, _, _) = queue_of(&view);
    assert_eq!(steering.len(), 1, "steer must stay sending until started");
    assert_eq!(steering[0].state, QueuedInputState::Sending);
    assert!(follow_up.is_empty());
    assert_eq!(snapshot_user_contents(&view), vec![text_content("go")]);

    answer(
        &mut client,
        thread,
        &approval_id,
        json!({"kind": "allow_once"}),
    )
    .await;
    let events = client.until(is_completed).await;
    assert_eq!(completed_status(&events), TurnStatus::Completed);
    assert!(
        known(&events).iter().any(|item| matches!(
            item,
            KnownItem::UserMessage { content, .. } if content == &text_content("STEER0")
        )),
        "steer should join the turn once started"
    );
    let after = view_of(&mut client, thread).await;
    let (steering, follow_up, _, _) = queue_of(&after);
    assert!(steering.is_empty() && follow_up.is_empty());

    let steer_frame = fixture
        .received()
        .into_iter()
        .find(|line| line["type"] == "user" && line["priority"] == "next")
        .expect("missing steer frame");
    assert!(
        steer_frame["uuid"].as_str().is_some_and(|u| u.len() == 36),
        "steer frame must carry a top-level uuid: {steer_frame}"
    );
    finish_and_check(&fixture, client.finish().await);
}

struct ReadAfterTurnCase {
    name: &'static str,
    turn_end_frames: Vec<Value>,
    expected_status: TurnStatus,
}

fn read_after_turn_cases() -> Vec<ReadAfterTurnCase> {
    vec![
        ReadAfterTurnCase {
            name: "after_completed_turn",
            turn_end_frames: vec![
                frame(
                    "assistant",
                    json!({
                        "uuid": "16fcc0d9-a54c-4d55-b4e1-1253f33aa55b",
                        "message": {"id": "msg_1", "model": "claude-sonnet-4-6",
                            "content": [{"type": "text", "text": "answer 1"}]},
                    }),
                ),
                result_ok("answer 1"),
            ],
            expected_status: TurnStatus::Completed,
        },
        ReadAfterTurnCase {
            name: "after_failed_turn",
            turn_end_frames: vec![
                frame(
                    "assistant",
                    json!({
                        "uuid": "39a2575b-9c59-4163-bf0a-8d98c41eac7c",
                        "error": "authentication_failed",
                        "message": {"id": "msg_1", "model": "<synthetic>",
                            "content": [{"type": "text", "text": "Failed to authenticate. API Error: 401 expired"}]},
                    }),
                ),
                frame(
                    "result",
                    json!({
                        "subtype": "success",
                        "is_error": true,
                        "api_error_status": 401,
                        "result": "Failed to authenticate. API Error: 401 expired",
                        "terminal_reason": "api_error",
                        "stop_reason": "stop_sequence",
                    }),
                ),
            ],
            expected_status: TurnStatus::Failed,
        },
    ]
}

#[tokio::test]
async fn claude_steer_read_after_turn_table() {
    for case in read_after_turn_cases() {
        let fixture = Fixture::new();
        let mut steps = tool_turn_prefix("echo wait");
        steps.extend([steer_expect("STEER0"), command_lifecycle("queued")]);
        steps.extend(case.turn_end_frames);
        steps.extend([
            json!({"sleep_ms": 150}),
            command_lifecycle("started"),
            system("init", json!({})),
        ]);
        steps.extend(assistant_text(
            "msg_2",
            "ece9fb47-5875-45ce-ab48-68e5add92853",
            "answer 2",
        ));
        steps.extend([
            result_ok("answer 2"),
            command_lifecycle("completed"),
            user_message("after"),
        ]);
        steps.extend(simple_turn("msg_3", "still alive", usage_json(1, 1, 0, 0)));
        fixture.script(steps);

        let mut client = fixture.client_with(&[("CHUI_CLAUDE_REAP_TIMEOUT_MS", "50")]);
        let (opened, _) = start_tool_turn(&mut client, &fixture).await;
        let thread = &opened.thread_id.0;
        submit(&mut client, thread, "STEER0", "steer").await;

        let first = client.until(is_completed).await;
        assert_eq!(
            completed_status(&first),
            case.expected_status,
            "{}",
            case.name
        );
        assert!(
            known(&first).iter().any(|item| matches!(
                item,
                KnownItem::UserMessage { content, .. } if content == &text_content("STEER0")
            )),
            "{}: steer should resolve before turn 1 completes",
            case.name
        );

        let derived = client.until(is_completed).await;
        assert_eq!(
            completed_status(&derived),
            TurnStatus::Completed,
            "{}",
            case.name
        );
        assert!(
            known(&derived).iter().any(|item| matches!(
                item,
                KnownItem::AssistantMessage { text, .. } if text == "answer 2"
            )),
            "{}: derived turn should carry answer 2",
            case.name
        );

        submit(&mut client, thread, "after", "follow_up").await;
        let follow = client.until(is_completed).await;
        assert_eq!(
            completed_status(&follow),
            TurnStatus::Completed,
            "{}",
            case.name
        );
        assert_eq!(
            fixture.launches().len(),
            1,
            "{}: process must not be reaped while a steer is unread",
            case.name
        );
        finish_and_check(&fixture, client.finish().await);
    }
}

struct StopWithdrawnCase {
    name: &'static str,
    first_read: bool,
    hang_on_interrupt: bool,
    second_has_image: bool,
    expected_retracted: Vec<Vec<InputContent>>,
    expected_kept_users: Vec<Vec<InputContent>>,
    expected_cancels: usize,
}

fn two_unread_case(name: &'static str, hang_on_interrupt: bool) -> StopWithdrawnCase {
    StopWithdrawnCase {
        name,
        first_read: false,
        hang_on_interrupt,
        second_has_image: true,
        expected_retracted: vec![text_content("STEER0"), image_and_text_content("STEER1")],
        expected_kept_users: vec![text_content("go")],
        expected_cancels: 2,
    }
}

fn stop_withdrawn_cases() -> Vec<StopWithdrawnCase> {
    vec![
        two_unread_case("two_unread_with_image", false),
        StopWithdrawnCase {
            name: "one_read_and_one_unread",
            first_read: true,
            hang_on_interrupt: false,
            second_has_image: false,
            expected_retracted: vec![text_content("STEER1")],
            expected_kept_users: vec![text_content("go"), text_content("STEER0")],
            expected_cancels: 1,
        },
        two_unread_case("never_answers_interrupt", true),
    ]
}

fn build_stop_withdrawn_script(case: &StopWithdrawnCase, pid_file: Option<&Path>) -> Vec<Value> {
    let mut steps = Vec::new();
    if let Some(pid) = pid_file {
        steps.push(json!({"self_pid": pid}));
    }
    steps.extend(tool_turn_prefix("sleep 8"));
    steps.extend([steer_expect("STEER0"), command_lifecycle("queued")]);
    if case.first_read {
        steps.push(command_lifecycle("started"));
    }
    let second = if case.second_has_image {
        steer_expect_with_image("STEER1")
    } else {
        steer_expect("STEER1")
    };
    steps.extend([
        second,
        command_lifecycle("queued"),
        tool_result("toolu_1", json!("ready"), false),
    ]);
    for _ in 0..case.expected_cancels {
        steps.extend(cancel_async_step(!case.hang_on_interrupt));
    }
    if case.hang_on_interrupt {
        steps.push(expect(
            json!({"type": "control_request", "request": {"subtype": "interrupt"}}),
        ));
        steps.push(json!({"hang": true}));
    } else {
        steps.extend(interrupt_aborted_steps(json!([])));
    }
    steps
}

fn assert_retracted_order_and_snapshot(
    name: &str,
    events: &[SessionEvent],
    expected_retracted: &[Vec<InputContent>],
    view: &Snapshot,
    expected_kept_users: &[Vec<InputContent>],
) {
    let retracted: Vec<(usize, Vec<Vec<InputContent>>)> = events
        .iter()
        .enumerate()
        .filter_map(|(idx, e)| match &e.event.event {
            EventKind::InputRetracted { inputs } => {
                Some((idx, inputs.iter().map(|i| i.content.clone()).collect()))
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        retracted.len(),
        1,
        "{name}: expected one InputRetracted: {retracted:?}"
    );
    assert_eq!(retracted[0].1, expected_retracted, "{name}");
    let retract_idx = retracted[0].0;
    let queue_after = events[retract_idx + 1..].iter().position(|e| {
        matches!(
            &e.event.event,
            EventKind::QueueUpdated { steering, follow_up, .. }
                if steering.is_empty() && follow_up.is_empty()
        )
    });
    assert!(
        queue_after.is_some(),
        "{name}: queue_updated must follow input_retracted"
    );
    assert_eq!(completed_status(events), TurnStatus::Interrupted, "{name}");

    let turns = snapshot_turns(view);
    assert_eq!(turns.len(), 1, "{name}: no further turn may run after stop");
    assert_eq!(turns[0].status, TurnStatus::Interrupted, "{name}");
    assert_eq!(
        user_contents(&turns[0].items),
        expected_kept_users,
        "{name}"
    );
    let (steering, follow_up, _, _) = queue_of(view);
    assert!(
        steering.is_empty() && follow_up.is_empty(),
        "{name}: queue must be empty"
    );
}

async fn submit_case_steers(client: &mut Client, thread: &str, case: &StopWithdrawnCase) {
    submit(client, thread, "STEER0", "steer").await;
    if case.first_read {
        let want = text_content("STEER0");
        client
            .until(|kind| {
                matches!(
                    kind,
                    EventKind::ItemCompleted { item: Item::Known(KnownItem::UserMessage { content, .. }), .. }
                        if content == &want
                )
            })
            .await;
    }
    if case.second_has_image {
        submit_content(
            client,
            thread,
            json!([
                {"kind": "image", "mime_type": "image/png", "data": PNG_1X1},
                {"kind": "text", "text": "STEER1"},
            ]),
            "steer",
        )
        .await;
    } else {
        submit(client, thread, "STEER1", "steer").await;
    }
}

fn assert_cancel_uuids_match(fixture: &Fixture, case: &StopWithdrawnCase) {
    let received = fixture.received();
    let steer_uuids: Vec<String> = received
        .iter()
        .filter(|line| line["type"] == "user" && line["priority"] == "next")
        .map(|line| line["uuid"].as_str().unwrap().to_owned())
        .collect();
    let cancel_uuids: Vec<String> = received
        .iter()
        .filter(|line| {
            line["type"] == "control_request"
                && line["request"]["subtype"] == "cancel_async_message"
        })
        .map(|line| line["request"]["message_uuid"].as_str().unwrap().to_owned())
        .collect();
    let expected = if case.first_read {
        &steer_uuids[1..]
    } else {
        steer_uuids.as_slice()
    };
    assert_eq!(cancel_uuids, expected, "{}", case.name);
}

#[tokio::test]
async fn claude_steer_stop_withdrawn_table() {
    for case in stop_withdrawn_cases() {
        let fixture = Fixture::new();
        let pid_path = case.hang_on_interrupt.then(|| fixture.path("fake.pid"));
        fixture.script_for_launch(0, build_stop_withdrawn_script(&case, pid_path.as_deref()));
        fixture.script_for_launch(1, handshake());

        let mut client = if case.hang_on_interrupt {
            fixture.client_with(&[("CHUI_EXTERNAL_INTERRUPT_WINDOW_MS", "200")])
        } else {
            fixture.client()
        };
        let (opened, turn_id) = start_tool_turn(&mut client, &fixture).await;
        let thread = &opened.thread_id.0;
        submit_case_steers(&mut client, thread, &case).await;
        wait_for_tool_result(&mut client).await;

        client
            .ok("session/submit", interrupt(thread, &turn_id))
            .await;
        let events = client.until(is_completed).await;
        let live_view = view_of(&mut client, thread).await;
        assert_retracted_order_and_snapshot(
            case.name,
            &events,
            &case.expected_retracted,
            &live_view,
            &case.expected_kept_users,
        );
        #[cfg(unix)]
        if let Some(pid_path) = &pid_path {
            let pid = pid_in(pid_path);
            assert!(
                gone_within(pid, Duration::from_secs(5)).await,
                "{}: hanging claude process was not killed",
                case.name
            );
        }
        assert_cancel_uuids_match(&fixture, &case);

        let reopened = close_and_reopen(&mut client, &opened).await;
        let turns = snapshot_turns(&reopened);
        assert_eq!(turns.len(), 1, "{}: reopened turns", case.name);
        assert_eq!(
            user_contents(&turns[0].items),
            case.expected_kept_users,
            "{}: reopened user messages",
            case.name
        );
        let (steering, follow_up, _, _) = queue_of(&reopened);
        assert!(
            steering.is_empty() && follow_up.is_empty(),
            "{}: reopened queue must be empty",
            case.name
        );
        finish_and_check(&fixture, client.finish().await);
    }
}

#[tokio::test]
async fn claude_steer_stop_when_cancel_fails() {
    let fixture = Fixture::new();
    let mut steps = queued_steer_prefix(
        "STEER0",
        expect(json!({
            "type": "control_request",
            "request": {"subtype": "cancel_async_message"},
        })),
    );
    steps.push(emit(json!({"type": "control_response", "response": {
        "subtype": "error",
        "request_id": "$id",
        "error": "unsupported control request",
    }})));
    steps.extend(interrupt_aborted_steps(json!(["$uuid"])));
    steps.extend([command_lifecycle("started"), system("init", json!({}))]);
    steps.extend(assistant_text(
        "msg_2",
        "394ab096-82a4-4db7-b777-ebbe4b230f7c",
        "answer 2",
    ));
    steps.extend([result_ok("answer 2"), command_lifecycle("completed")]);
    fixture.script_for_launch(0, steps);
    fixture.script_for_launch(1, handshake());

    let mut client = fixture.client();
    let (opened, turn_id) = start_tool_turn(&mut client, &fixture).await;
    let thread = &opened.thread_id.0;
    submit(&mut client, thread, "STEER0", "steer").await;
    wait_for_tool_result(&mut client).await;

    client
        .ok("session/submit", interrupt(thread, &turn_id))
        .await;
    let first = client.until(is_completed).await;
    assert_eq!(completed_status(&first), TurnStatus::Interrupted);
    assert!(
        !first
            .iter()
            .any(|e| matches!(e.event.event, EventKind::InputRetracted { .. })),
        "failed cancel must not retract the steer"
    );

    let derived = client.until(is_completed).await;
    assert_eq!(completed_status(&derived), TurnStatus::Completed);
    assert!(known(&derived).iter().any(|item| matches!(
        item,
        KnownItem::AssistantMessage { text, .. } if text == "answer 2"
    )));

    let reopened = close_and_reopen(&mut client, &opened).await;
    let turns = snapshot_turns(&reopened);
    assert_eq!(turns.len(), 2);
    assert_eq!(turns[0].status, TurnStatus::Interrupted);
    assert_eq!(
        user_contents(&turns[0].items),
        vec![text_content("go"), text_content("STEER0")]
    );
    let (steering, follow_up, _, _) = queue_of(&reopened);
    assert!(steering.is_empty() && follow_up.is_empty());
    finish_and_check(&fixture, client.finish().await);
}

#[tokio::test]
async fn claude_steer_process_exit_without_stop() {
    let fixture = Fixture::new();
    fixture.script_for_launch(0, queued_steer_prefix("STEER0", json!({"exit": 1})));
    let mut launch1 = handshake();
    launch1.push(user_message("STEER0"));
    launch1.extend(simple_turn("msg_2", "recovered", usage_json(1, 1, 0, 0)));
    fixture.script_for_launch(1, launch1);

    let mut client = fixture.client();
    let (opened, _) = start_tool_turn(&mut client, &fixture).await;
    let thread = &opened.thread_id.0;
    submit(&mut client, thread, "STEER0", "steer").await;

    let failed = client.until(is_completed).await;
    assert_eq!(completed_status(&failed), TurnStatus::Failed);
    assert!(
        !failed
            .iter()
            .any(|e| matches!(e.event.event, EventKind::InputRetracted { .. })),
        "process exit without stop returns steer to queue instead of retracting"
    );
    let view = view_of(&mut client, thread).await;
    assert_waiting_follow_up(&view, "STEER0", Some(QueuePauseReason::TurnFailed));
    assert_eq!(snapshot_user_contents(&view), vec![text_content("go")]);

    set_paused(&mut client, thread, false).await;
    let recovered = client.until(is_completed).await;
    assert_eq!(completed_status(&recovered), TurnStatus::Completed);
    assert_eq!(fixture.launches().len(), 2);
    finish_and_check(&fixture, client.finish().await);
}

async fn submit_unread_steer_for_close(client: &mut Client, thread: &str, close_daemon: bool) {
    if close_daemon {
        submit(client, thread, "STEER0", "steer").await;
        return;
    }
    set_paused(client, thread, true).await;
    submit(client, thread, "STEER0", "follow_up").await;
    let queued = runtime_e2e::follow_ups(client, 1).await;
    submit_op(
        client,
        thread,
        json!({"kind": "send_queued_now", "message_id": queued[0].message_id}),
    )
    .await;
}

async fn close_and_reopen_for_unread_steer(
    fixture: &Fixture,
    mut client: Client,
    opened: &Snapshot,
    close_daemon: bool,
) -> (Client, Snapshot) {
    if close_daemon {
        assert!(client.finish().await.success());
        let has_release = entries(&opened.path, "custom").iter().any(|entry| {
            entry["custom_kind"] == "queue.update"
                && entry["data"]["update"]["kind"] == "release"
                && entry["data"]["update"]["failure"].is_null()
        });
        assert!(
            has_release,
            "closing server must release unread steer as a waiting message"
        );
        let mut reopened_client = fixture.client();
        let reopened = snapshot(
            reopened_client
                .ok("session/open", json!({"path": opened.path}))
                .await,
        );
        return (reopened_client, reopened);
    }
    let reopened = close_and_reopen(&mut client, opened).await;
    (client, reopened)
}

#[tokio::test]
async fn claude_steer_close_and_reopen_with_unread_steer() {
    for close_daemon in [false, true] {
        let fixture = Fixture::new();
        fixture.script_for_launch(0, queued_steer_prefix("STEER0", json!({"hang": true})));
        let mut launch1 = handshake();
        launch1.push(user_message("STEER0"));
        launch1.extend(simple_turn("msg_2", "after reopen", usage_json(1, 1, 0, 0)));
        fixture.script_for_launch(1, launch1);

        let mut client = fixture.client();
        let (opened, _) = start_tool_turn(&mut client, &fixture).await;
        let thread = &opened.thread_id.0;
        submit_unread_steer_for_close(&mut client, thread, close_daemon).await;
        wait_for_tool_result(&mut client).await;
        let before = view_of(&mut client, thread).await;
        assert_eq!(queue_of(&before).0[0].state, QueuedInputState::Sending);

        let (mut client, reopened) =
            close_and_reopen_for_unread_steer(&fixture, client, &opened, close_daemon).await;
        let done = if close_daemon {
            client.until(is_completed).await
        } else {
            assert_waiting_follow_up(&reopened, "STEER0", Some(QueuePauseReason::User));
            set_paused(&mut client, thread, false).await;
            let new_turn = until_turn_started(&mut client).await;
            client
                .until(
                    |kind| matches!(kind, EventKind::TurnCompleted { turn } if turn.id == new_turn),
                )
                .await
        };
        assert_eq!(completed_status(&done), TurnStatus::Completed);
        assert!(known(&done).iter().any(|item| matches!(
            item,
            KnownItem::AssistantMessage { text, .. } if text == "after reopen"
        )));
        assert_eq!(fixture.launches().len(), 2);
        finish_and_check(&fixture, client.finish().await);
    }
}

fn subagent_states_in_turns(turns: &[tiechui_protocol::Turn]) -> Vec<(String, SubagentState)> {
    turns
        .iter()
        .flat_map(|turn| &turn.items)
        .filter_map(SubagentStatus::from_item)
        .map(|status| (status.agent_id, status.state))
        .collect()
}

fn child_error_results_in_turns(turns: &[tiechui_protocol::Turn]) -> usize {
    turns
        .iter()
        .flat_map(|turn| &turn.items)
        .filter_map(SubagentItem::from_item)
        .filter(|child| matches!(child.item, KnownItem::ToolResult { is_error: true, .. }))
        .count()
}

#[tokio::test]
async fn claude_steer_forced_stop_keeps_subagent_end() {
    let fixture = Fixture::new();
    let input = json!({"command": "sleep 25"});
    let mut steps = handshake();
    steps.push(user_message("go"));
    steps.extend(background_spawn("a1", "toolu_agent"));
    steps.extend([
        child_tool_use(
            "a1",
            "toolu_agent",
            "msg_c1",
            "toolu_bg_bash",
            "Bash",
            &input,
        ),
        expect(json!({"type": "control_request", "request": {"subtype": "interrupt"}})),
        json!({"hang": true}),
    ]);
    fixture.script_for_launch(0, steps);
    fixture.script_for_launch(1, handshake());

    let mut client = fixture.client_with(&[("CHUI_EXTERNAL_INTERRUPT_WINDOW_MS", "200")]);
    let opened = open(&mut client, &fixture, None).await;
    let thread = opened.thread_id.0.clone();
    submit(&mut client, &thread, "go", "follow_up").await;
    client.until(is_completed).await;

    let child = client
        .until(|kind| {
            matches!(
                kind,
                EventKind::ItemCompleted { item, .. } if SubagentItem::from_item(item).is_some()
            )
        })
        .await;
    let EventKind::ItemCompleted { turn_id, .. } = &child.last().unwrap().event.event else {
        unreachable!()
    };
    client
        .ok("session/submit", interrupt(&thread, turn_id))
        .await;
    let stopped = client.until(is_completed).await;
    assert_eq!(completed_status(&stopped), TurnStatus::Interrupted);

    set_paused(&mut client, &thread, true).await;
    client
        .until(|kind| matches!(kind, EventKind::QueueUpdated { paused: true, .. }))
        .await;

    let view = view_of(&mut client, &thread).await;
    let turns = snapshot_turns(&view);
    let expected = vec![
        ("a1".to_owned(), SubagentState::Running),
        ("a1".to_owned(), SubagentState::Interrupted),
    ];
    assert_eq!(subagent_states_in_turns(&turns), expected);
    assert_eq!(child_error_results_in_turns(&turns), 1);

    let reopened = close_and_reopen(&mut client, &opened).await;
    assert_eq!(
        subagent_states_in_turns(&snapshot_turns(&reopened)),
        expected
    );
    finish_and_check(&fixture, client.finish().await);
}
