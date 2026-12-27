use super::*;

const NOW: u64 = 1_800_000_000_000;
const REQUESTED: u64 = 1_799_999_998_750;
pub(super) const DUE: u64 = 1_800_003_238_750;
const EXPIRES: u64 = 1_800_003_598_750;

#[tokio::test]
async fn idle_compaction_is_a_host_preference_off_by_default() {
    let fixture = Fixture::new();
    let mut client = fixture.client();
    let get = "config/get";
    let key = "claude.idle_compaction";
    let field = "claude_idle_compaction";
    assert_eq!(client.ok(get, json!({})).await[field], false);
    assert!(
        client
            .call("config/update", json!({"key":key,"value":"true"}))
            .await
            .is_err()
    );
    client
        .ok("config/update", json!({"key":key,"value":true}))
        .await;
    assert!(client.finish().await.success());
    let mut reopened = fixture.client();
    assert_eq!(reopened.ok(get, json!({})).await[field], true);
    reopened
        .ok("config/update", json!({"key":key,"value":null}))
        .await;
    assert_eq!(reopened.ok(get, json!({})).await[field], false);
}

pub(super) fn clock_client(fixture: &Fixture) -> Client {
    let clock = fixture.path("clock");
    set_time(fixture, NOW);
    fixture.client_with(&[("CHUI_CLAUDE_CLOCK_FILE", clock.to_str().unwrap())])
}

pub(super) fn set_time(fixture: &Fixture, time: u64) {
    tiechui_config::private::write_atomic(&fixture.path("clock"), time.to_string().as_bytes())
        .unwrap();
}

pub(super) fn hour_request(id: &str, tokens: u64) -> Value {
    start(
        id,
        json!({
            "cache_creation_input_tokens": tokens,
            "cache_creation": {"ephemeral_1h_input_tokens": tokens}
        }),
    )
}

pub(super) fn compact_handshake() -> Vec<Value> {
    initialize_with(json!({"commands":[{"name":"compact", "builtin":true}]}))
}

pub(super) async fn set_enabled(client: &mut Client, enabled: bool) {
    client
        .ok(
            "config/update",
            json!({"key":"claude.idle_compaction","value":enabled}),
        )
        .await;
}

pub(super) fn compaction(event: &EventKind) -> Option<&Value> {
    match event {
        EventKind::Extension { name, data } if name == "tiechui.idle_compaction" => Some(data),
        _ => None,
    }
}

fn compactions_sent(fixture: &Fixture) -> usize {
    fixture
        .received()
        .iter()
        .filter(|frame| frame["message"]["content"][0]["text"] == "/compact")
        .count()
}

async fn run_request(client: &mut Client, thread: &str, text: &str) -> Vec<SessionEvent> {
    submit(client, thread, text, "follow_up").await;
    client.until(is_completed).await
}

async fn scheduled(fixture: &Fixture, extra: Vec<Value>) -> (Client, String) {
    let mut script = compact_handshake();
    script.extend([
        user_message("go"),
        hour_request("one", 200_000),
        result_ok("done"),
    ]);
    script.extend(extra);
    fixture.script(script);
    let mut client = clock_client(fixture);
    set_enabled(&mut client, true).await;
    let opened = open(&mut client, fixture, None).await;
    let events = run_request(&mut client, &opened.thread_id.0, "go").await;
    assert!(
        events
            .iter()
            .any(|e| compaction(&e.event.event).is_some_and(|c| c["status"] == "scheduled"))
    );
    (client, opened.thread_id.0)
}

async fn next_outcome(client: &mut Client) -> Value {
    let events = client.until(|e| compaction(e).is_some()).await;
    compaction(&events.last().unwrap().event.event)
        .unwrap()
        .clone()
}

async fn assert_skipped(client: &mut Client, fixture: &Fixture, reason: &str) {
    let next = next_outcome(client).await;
    assert_eq!(next["status"], "skipped", "{next}");
    assert_eq!(next["reason"], reason);
    assert_eq!(next["last_request_at"], REQUESTED);
    assert_eq!(compactions_sent(fixture), 0);
    assert_script_followed(fixture);
}

#[tokio::test]
async fn a_turn_still_waiting_at_the_deadline_cannot_compact_when_it_eventually_finishes() {
    let fixture = Fixture::new();
    let mut script = compact_handshake();
    let command = json!({"command":"echo SHOULD_NOT_ARRIVE"});
    script.extend([
        user_message("go"),
        hour_request("busy", 200_000),
        can_use_tool("p", "Bash", &command, "cmd"),
        expect_permission_answer("p", json!({"behavior":"deny"})),
        tool_result("cmd", json!("denied"), true),
        result_ok("done"),
    ]);
    fixture.script(script);
    let mut client = clock_client(&fixture);
    set_enabled(&mut client, true).await;
    let opened = open(&mut client, &fixture, None).await;
    let thread = &opened.thread_id.0;
    submit(&mut client, thread, "go", "follow_up").await;
    let (_, approval, _) = next_approval(&mut client).await;
    set_time(&fixture, DUE + 5000);
    answer(
        &mut client,
        thread,
        &approval,
        json!({"kind":"deny","reason":"denied"}),
    )
    .await;
    let events = client.until(is_completed).await;
    let next = events
        .iter()
        .find_map(|e| compaction(&e.event.event))
        .unwrap();
    assert_eq!(next["status"], "skipped");
    assert_eq!(next["reason"], "busy");
    assert_eq!(compactions_sent(&fixture), 0);
    assert_script_followed(&fixture);
}

#[cfg(unix)]
#[tokio::test]
async fn two_clients_share_one_compaction_and_input_during_it_waits_for_cancellation() {
    let fixture = Fixture::new();
    let mut script = compact_handshake();
    script.extend([
        user_message("go"),
        hour_request("one", 200_000),
        result_ok("done"),
        user_message("/compact"),
        control(json!({"subtype": "interrupt"})),
        control_ok(json!({"still_queued":[]})),
        frame(
            "result",
            json!({"subtype":"error_during_execution","is_error":true,
            "terminal_reason":"aborted_streaming"}),
        ),
        user_message("from second"),
        result_ok("ok"),
    ]);
    fixture.script(script);
    set_time(&fixture, NOW);
    let directory = tempfile::Builder::new()
        .prefix("tc-idle-")
        .tempdir_in("/tmp")
        .unwrap();
    let socket = directory.path().join("app.sock");
    let mut daemon = fixture
        .app_server()
        .env("CHUI_CLAUDE_CLOCK_FILE", fixture.path("clock"))
        .arg("--socket")
        .arg(&socket)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while tokio::net::UnixStream::connect(&socket).await.is_err() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("daemon socket");
    let mut first = fixture.connect(&socket);
    let mut second = fixture.connect(&socket);
    set_enabled(&mut first, true).await;
    let opened = open(&mut first, &fixture, None).await;
    let thread = &opened.thread_id.0;
    let attached = snapshot(second.ok("session/open", json!({"path":opened.path})).await);
    assert_eq!(attached.thread_id, opened.thread_id);
    run_request(&mut first, thread, "go").await;
    second.until(is_completed).await;
    set_time(&fixture, DUE);
    let sent = next_outcome(&mut first).await;
    assert_eq!(sent["status"], "sent");
    assert_eq!(next_outcome(&mut second).await, sent);
    assert_eq!(
        first.ok("daemon/status", json!({})).await["busy_sessions"],
        1
    );
    submit(&mut second, thread, "from second", "steer").await;
    let queued = runtime_e2e::follow_ups(&mut second, 1).await;
    assert_eq!(
        queued[0].content,
        [tiechui_protocol::InputContent::Text {
            text: "from second".into()
        }]
    );
    submit_op(&mut first, thread, json!({"kind":"interrupt_idle"})).await;
    let failed = next_outcome(&mut first).await;
    assert_eq!(failed["status"], "failed");
    assert_eq!(failed["reason"], "compaction interrupted");
    assert_eq!(next_outcome(&mut second).await, failed);
    assert_eq!(
        completed_status(&second.until(is_completed).await),
        TurnStatus::Completed
    );
    assert_eq!(compactions_sent(&fixture), 1);
    assert_eq!(fixture.launches().len(), 1);
    assert_script_followed(&fixture);
    first.ok("session/close", json!({"thread_id":thread})).await;
    second
        .ok("session/close", json!({"thread_id":thread}))
        .await;
    daemon.kill().await.unwrap();
}

#[tokio::test]
async fn a_rejection_is_terminal_and_the_next_input_stays_a_user_turn() {
    let fixture = Fixture::new();
    let (mut client, thread) = scheduled(
        &fixture,
        vec![
            user_message("/compact"),
            result_error("error_during_execution", &["compaction refused"]),
            user_message("keep going"),
            result_ok("ok"),
        ],
    )
    .await;
    set_time(&fixture, DUE);
    let mut events = client
        .until(|event| compaction(event).is_some_and(|data| data["status"] == "rejected"))
        .await;
    let outcomes: Vec<_> = events
        .iter()
        .filter_map(|e| compaction(&e.event.event))
        .collect();
    assert_eq!(outcomes.len(), 2);
    assert_eq!(outcomes[0]["status"], "sent");
    assert_eq!(outcomes[1]["reason"], "compaction refused");
    set_time(&fixture, EXPIRES - 1);
    let next = run_request(&mut client, &thread, "keep going").await;
    assert_eq!(completed_status(&next), TurnStatus::Completed);
    events.extend(next);
    assert!(events.iter().all(|e| !matches!(
        e.event.event,
        EventKind::ComposerRestored { .. }
            | EventKind::ComposerRefilled { .. }
            | EventKind::DraftImagesDetached
            | EventKind::Error { .. }
    )));
    assert_eq!(compactions_sent(&fixture), 1);
    assert_eq!(fixture.launches().len(), 1);
    let snap = snapshot(
        client
            .ok("session/snapshot", json!({"thread_id":thread}))
            .await,
    );
    let EventKind::ThreadStarted { thread, .. } = &snap.events[0].event else {
        panic!("missing thread")
    };
    assert_eq!(thread.turns.len(), 2);
    assert!(
        !serde_json::to_string(&thread.turns)
            .unwrap()
            .contains("/compact")
    );
    assert_script_followed(&fixture);
}

#[tokio::test]
async fn a_model_switch_or_new_authentication_invalidates_the_scheduled_identity() {
    for reason in ["model_changed", "account_changed"] {
        let fixture = Fixture::new();
        let switching_model = reason == "model_changed";
        let extra = if switching_model {
            set_model("lite", "claude-lite")
        } else {
            vec![frame(
                "auth_status",
                json!({"isAuthenticating":true, "output":[]}),
            )]
        };
        let (mut client, thread) = scheduled(&fixture, extra).await;
        if switching_model {
            submit_op(&mut client, &thread, set_model_op("lite")).await;
        }
        set_time(&fixture, DUE);
        assert_skipped(&mut client, &fixture, reason).await;
        let snap = snapshot(
            client
                .ok("session/snapshot", json!({"thread_id":thread}))
                .await,
        );
        assert_eq!(
            snap.events.iter().find_map(|e| cache(&e.event)),
            Some(&json!({"source":"reset"}))
        );
    }
}

#[tokio::test]
async fn late_usage_from_the_previous_model_cannot_arm_the_new_model() {
    let fixture = Fixture::new();
    let mut script = compact_handshake();
    script.extend([user_message("go"), hour_request("root", 200_000)]);
    script.extend(set_model("lite", "claude-lite"));
    script.extend([
        can_use_tool(
            "p",
            "Bash",
            &json!({"command":"echo SHOULD_NOT_ARRIVE"}),
            "cmd",
        ),
        expect_permission_answer("p", json!({"behavior":"deny"})),
        tool_result("cmd", json!("denied"), true),
        hour_request("late", 205_000),
        result_ok("done"),
        user_message("next"),
        start("read-only", usage_json(1, 0, 200_000, 0)),
        result_ok("next"),
    ]);
    fixture.script(script);
    let mut client = clock_client(&fixture);
    set_enabled(&mut client, true).await;
    let opened = open(&mut client, &fixture, None).await;
    let thread = &opened.thread_id.0;
    submit(&mut client, thread, "go", "follow_up").await;
    client.until(|e| cache(e).is_some()).await;
    submit_op(&mut client, thread, set_model_op("lite")).await;
    let (_, approval, _) = next_approval(&mut client).await;
    answer(
        &mut client,
        thread,
        &approval,
        json!({"kind":"deny","reason":"denied"}),
    )
    .await;
    let events = client.until(is_completed).await;
    assert!(
        events
            .iter()
            .all(|e| !compaction(&e.event.event).is_some_and(|c| c["status"] == "scheduled"))
    );
    let second = run_request(&mut client, thread, "next").await;
    assert_eq!(clocks(&second)[0]["source"], "none");
    assert_eq!(compactions_sent(&fixture), 0);
    assert_script_followed(&fixture);
}

#[tokio::test]
async fn a_completed_autonomous_turn_breaks_the_idle_period_but_cannot_renew_the_clock() {
    let fixture = Fixture::new();
    let mut autonomous = vec![
        system("init", json!({"model":"default"})),
        hour_request("background", 250_000),
    ];
    autonomous.extend(streamed_block(
        "background",
        0,
        "text",
        &["background result"],
    ));
    autonomous.push(result_ok("done"));
    let (mut client, _) = scheduled(&fixture, autonomous).await;
    let events = client.until(is_completed).await;
    assert!(clocks(&events).is_empty());
    let outcome = events
        .iter()
        .find_map(|e| compaction(&e.event.event))
        .expect("idle period ended");
    assert_eq!(outcome["status"], "skipped");
    assert_eq!(outcome["reason"], "background_work");
    assert_eq!(outcome["last_request_at"], REQUESTED);
    assert_eq!(compactions_sent(&fixture), 0);
}

#[tokio::test]
async fn approval_active_turn_and_background_tasks_block_the_send() {
    let mut running = vec![system("init", json!({"model":"default"}))];
    running.extend(streamed_block("derived", 0, "text", &["working"]));
    for (mut extra, reason) in [
        (
            vec![can_use_tool(
                "p",
                "Bash",
                &json!({"command":"echo SHOULD_NOT_ARRIVE"}),
                "cmd",
            )],
            "pending_approval",
        ),
        (running, "busy"),
        (
            vec![task_started("agent", "parent", true)],
            "background_work",
        ),
        (
            vec![system(
                "task_started",
                json!({"task_id":"bash","task_type":"local_bash",
            "is_backgrounded":true,"tool_use_id":"cmd"}),
            )],
            "background_work",
        ),
        (
            vec![system(
                "background_tasks_changed",
                json!({"tasks":[{"task_id":"job", "task_type":"local_bash"}]}),
            )],
            "background_work",
        ),
    ] {
        extra.push(system(
            "commands_changed",
            json!({"commands":[builtin_command("compact"), listed_command("ready", "", "")]}),
        ));
        let fixture = Fixture::new();
        let (mut client, _) = scheduled(&fixture, extra).await;
        client
            .until(|e| {
                matches!(e, EventKind::CommandsUpdated { commands }
            if commands.iter().any(|c| c.name == "ready"))
            })
            .await;
        set_time(&fixture, DUE);
        assert_skipped(&mut client, &fixture, reason).await;
    }
}

#[tokio::test]
async fn new_direct_or_queued_input_cancels_the_old_request_even_without_fresh_usage() {
    for queued in [false, true] {
        let fixture = Fixture::new();
        let (mut client, thread) =
            scheduled(&fixture, vec![user_message("next"), result_ok("ok")]).await;
        if queued {
            submit_op(
                &mut client,
                &thread,
                json!({"kind":"set_queue_paused","paused":true}),
            )
            .await;
        }
        submit(&mut client, &thread, "next", "follow_up").await;
        set_time(&fixture, DUE);
        assert_skipped(
            &mut client,
            &fixture,
            if queued { "queued" } else { "new_message" },
        )
        .await;
        if queued {
            let queued = runtime_e2e::follow_ups(&mut client, 1).await;
            assert_eq!(
                queued[0].content,
                [tiechui_protocol::InputContent::Text {
                    text: "next".into()
                }]
            );
            submit_op(
                &mut client,
                &thread,
                json!({"kind":"set_queue_paused","paused":false}),
            )
            .await;
        }
        let sent = client.until(is_completed).await;
        assert_eq!(completed_status(&sent), TurnStatus::Completed);
        assert_eq!(compactions_sent(&fixture), 0);
        assert_script_followed(&fixture);
    }
}

#[tokio::test]
async fn interrupt_idle_cancels_an_unsent_plan_without_interrupting_claude() {
    let fixture = Fixture::new();
    let (mut client, thread) = scheduled(&fixture, vec![]).await;
    submit_op(&mut client, &thread, json!({"kind":"interrupt_idle"})).await;
    set_time(&fixture, DUE);
    assert_skipped(&mut client, &fixture, "cancelled").await;
    assert!(
        fixture
            .received()
            .iter()
            .all(|frame| frame["request"]["subtype"] != "interrupt")
    );
}

#[tokio::test]
async fn a_late_wake_or_a_disabled_preference_cancels_the_scheduled_attempt() {
    for reason in ["expired", "disabled"] {
        let fixture = Fixture::new();
        let (mut client, _) = scheduled(&fixture, vec![]).await;
        if reason == "expired" {
            set_time(&fixture, EXPIRES);
        } else {
            set_enabled(&mut client, false).await;
            set_time(&fixture, DUE);
        }
        assert_skipped(&mut client, &fixture, reason).await;
    }
}

#[tokio::test]
async fn an_external_edit_disabling_compaction_is_seen_before_sending() {
    let fixture = Fixture::new();
    let (mut client, _) = scheduled(&fixture, vec![]).await;
    std::fs::write(
        fixture.path("home/config.toml"),
        "[claude]\nidle_compaction = false\n",
    )
    .unwrap();
    set_time(&fixture, DUE);
    assert_skipped(&mut client, &fixture, "disabled").await;
}

#[tokio::test]
async fn only_enabled_long_hour_requests_with_a_builtin_compact_can_be_scheduled() {
    let fixture = Fixture::new();
    let mut script = compact_handshake();
    let cases = [
        ("off", hour_request("off", 200_000), None),
        (
            "short",
            hour_request("short", 199_999),
            Some("below_threshold"),
        ),
        (
            "five",
            start(
                "five",
                json!({"cache_creation_input_tokens":200000,
            "cache_creation":{"ephemeral_5m_input_tokens":200000}}),
            ),
            Some("short_ttl"),
        ),
        (
            "none",
            start("none", usage_json(200_000, 0, 0, 0)),
            Some("no_evidence"),
        ),
        (
            "custom",
            hour_request("custom", 200_000),
            Some("unsupported"),
        ),
        (
            "missing",
            hour_request("missing", 200_000),
            Some("unsupported"),
        ),
    ];
    for (text, request, _) in &cases {
        script.push(user_message(text));
        if *text == "custom" {
            script.push(system(
                "commands_changed",
                json!({"commands":[{"name":"compact","builtin":false}]}),
            ));
        } else if *text == "missing" {
            script.push(system("commands_changed", json!({"commands":[]})));
        }
        script.extend([request.clone(), result_ok("ok")]);
    }
    fixture.script(script);
    let mut client = clock_client(&fixture);
    let opened = open(&mut client, &fixture, None).await;
    for (text, _, reason) in cases {
        let events = run_request(&mut client, &opened.thread_id.0, text).await;
        let outcomes: Vec<_> = events
            .iter()
            .filter_map(|e| compaction(&e.event.event))
            .collect();
        match reason {
            Some(reason) => {
                assert_eq!(outcomes.len(), 1);
                assert_eq!(outcomes[0]["status"], "skipped", "{text}");
                assert_eq!(outcomes[0]["reason"], reason, "{text}");
            }
            None => {
                assert!(outcomes.is_empty());
                set_enabled(&mut client, true).await;
            }
        }
    }
    set_time(&fixture, DUE);
    assert!(client.finish().await.success());
    assert_eq!(compactions_sent(&fixture), 0);
    assert_script_followed(&fixture);
}

#[tokio::test]
async fn an_idle_hour_at_200000_tokens_compacts_once_at_minute_54() {
    let fixture = Fixture::new();
    let mut script = compact_handshake();
    script.extend([
        user_message("go"),
        hour_request("one", 200_000),
        result_ok("done"),
        user_message("/compact"),
        system(
            "compact_boundary",
            json!({"compact_metadata":{"trigger":"manual","pre_tokens":200000}}),
        ),
        result_ok("compacted"),
    ]);
    fixture.script(script);
    let mut client = clock_client(&fixture);
    set_enabled(&mut client, true).await;
    let opened = open(&mut client, &fixture, None).await;
    let thread = &opened.thread_id.0;
    submit(&mut client, thread, "go", "follow_up").await;
    let events = client.until(is_completed).await;
    let plan = events
        .iter()
        .find_map(|e| compaction(&e.event.event))
        .expect("scheduled compaction");
    assert_eq!(
        plan,
        &json!({"status":"scheduled","last_request_at":REQUESTED,
        "context_tokens":200000,"at":NOW,"due_at":DUE,"expires_at":EXPIRES})
    );
    set_enabled(&mut client, true).await;
    set_time(&fixture, DUE - 1000);
    let snap = snapshot(
        client
            .ok("session/snapshot", json!({"thread_id":thread}))
            .await,
    );
    assert_eq!(
        snap.events.iter().find_map(|e| compaction(&e.event)),
        Some(plan)
    );
    assert_eq!(compactions_sent(&fixture), 0);
    set_time(&fixture, DUE);
    let events = client
        .until(|e| compaction(e).is_some_and(|c| c["status"] == "succeeded"))
        .await;
    let outcomes: Vec<_> = events
        .iter()
        .filter_map(|e| compaction(&e.event.event))
        .collect();
    assert_eq!(outcomes.len(), 2);
    assert_eq!(outcomes[0]["status"], "sent");
    assert_eq!(outcomes[0]["at"], DUE);
    assert_eq!(outcomes[1]["last_request_at"], REQUESTED);
    assert_eq!(clocks(&events), [&json!({"source":"reset"})]);
    set_time(&fixture, EXPIRES - 1);
    let snap = snapshot(
        client
            .ok("session/snapshot", json!({"thread_id":thread}))
            .await,
    );
    assert_eq!(
        snap.events.iter().find_map(|e| compaction(&e.event)),
        Some(outcomes[1])
    );
    assert_eq!(compactions_sent(&fixture), 1);
    assert_script_followed(&fixture);
}

fn start(id: &str, usage: Value) -> Value {
    frame(
        "stream_event",
        json!({
            "api_message_id": id, "ttft_ms": 1250,
            "event": {"type":"message_start", "message":{"id":id, "usage":usage}}
        }),
    )
}

fn cache(event: &EventKind) -> Option<&Value> {
    match event {
        EventKind::Extension { name, data } if name == "tiechui.prompt_cache" => Some(data),
        _ => None,
    }
}

fn clocks(events: &[SessionEvent]) -> Vec<&Value> {
    events
        .iter()
        .filter_map(|e| cache(&e.event.event))
        .collect()
}

#[tokio::test]
async fn a_compact_boundary_and_a_successful_clear_forget_the_previous_lifetime() {
    let fixture = Fixture::new();
    let mut script = handshake();
    let hour = json!({"cache_creation_input_tokens":120,
        "cache_creation":{"ephemeral_1h_input_tokens":120}});
    script.extend([
        user_message("go"),
        start("one", hour.clone()),
        system(
            "compact_boundary",
            json!({"compact_metadata":{"trigger":"auto","pre_tokens":120}}),
        ),
        start("read", usage_json(3, 0, 100, 0)),
        start("two", hour),
        result_ok("done"),
        user_message("/clear"),
        result_ok("cleared"),
        user_message("next"),
        start("after-clear", usage_json(2, 0, 110, 0)),
        result_ok("next"),
    ]);
    fixture.script(script);
    let mut client = clock_client(&fixture);
    let opened = open(&mut client, &fixture, None).await;
    let thread = &opened.thread_id.0;
    for (text, expected) in [
        ("go", vec!["measured", "reset", "none", "measured"]),
        ("/clear", vec!["reset"]),
        ("next", vec!["none"]),
    ] {
        submit(&mut client, thread, text, "follow_up").await;
        let events = client.until(is_completed).await;
        let sources: Vec<_> = clocks(&events)
            .into_iter()
            .map(|data| data["source"].as_str().unwrap())
            .collect();
        assert_eq!(sources, expected, "{text}");
    }
    assert_script_followed(&fixture);
}

#[tokio::test]
async fn replay_and_subagents_never_refresh_the_main_clock_even_on_reopen() {
    let fixture = Fixture::new();
    let hour = json!({"cache_creation_input_tokens":101,
        "cache_creation":{"ephemeral_1h_input_tokens":101}});
    let mut child = start("child", hour.clone());
    child["emit"]["parent_tool_use_id"] = json!("call");
    let mut agent = start("agent", hour.clone());
    agent["emit"]["agent_id"] = json!("agent");
    let mut replay = start("replayed", hour.clone());
    replay["emit"]["isReplay"] = json!(true);
    let mut first = handshake();
    first.extend([
        user_message("go"),
        start("main", hour.clone()),
        start("main", hour.clone()),
        child,
        agent,
        replay,
        result_ok("done"),
    ]);
    fixture.script_for_launch(0, first);
    let mut second = handshake();
    second.insert(1, start("main", hour.clone()));
    second.extend([
        user_message("again"),
        start("main", hour),
        start("fresh", usage_json(1, 0, 99, 0)),
        result_ok("done"),
    ]);
    fixture.script_for_launch(1, second);
    let mut client = clock_client(&fixture);
    let opened = open(&mut client, &fixture, None).await;
    submit(&mut client, &opened.thread_id.0, "go", "follow_up").await;
    let events = client.until(is_completed).await;
    let first = clocks(&events);
    assert_eq!(first.len(), 1, "{first:?}");
    client
        .ok("session/close", json!({"thread_id": opened.thread_id}))
        .await;
    let reopened = snapshot(
        client
            .ok("session/open", json!({"path": opened.path}))
            .await,
    );
    assert!(reopened.events.iter().all(|e| cache(&e.event).is_none()));
    submit(&mut client, &opened.thread_id.0, "again", "follow_up").await;
    let events = client.until(is_completed).await;
    assert_eq!(
        clocks(&events),
        [&json!({
            "source":"none", "last_request_at":1_799_999_998_750_u64, "context_tokens":100
        })]
    );
    assert_script_followed(&fixture);
}

#[tokio::test]
async fn only_pure_reads_inherit_a_known_lifetime() {
    let fixture = Fixture::new();
    let mut script = handshake();
    let mut read = start("read", usage_json(1, 0, 100, 0));
    read["emit"]["ttft_ms"] = json!(50);
    script.extend([
        user_message("go"),
        start("cold", usage_json(2, 0, 80, 0)),
        start(
            "write",
            json!({"cache_creation_input_tokens":90,
            "cache_creation":{"ephemeral_1h_input_tokens":90}}),
        ),
        read,
        start("unclassified", usage_json(2, 0, 100, 12)),
        start("unknown", usage_json(3, 0, 0, 0)),
        result_ok("done"),
    ]);
    fixture.script(script);
    let mut client = clock_client(&fixture);
    let opened = open(&mut client, &fixture, None).await;
    submit(&mut client, &opened.thread_id.0, "go", "follow_up").await;
    let events = client.until(is_completed).await;
    let clocks = clocks(&events);
    assert_eq!(
        clocks[2],
        &json!({"source":"measured","ttl_secs":3600,
        "last_request_at":1_799_999_999_950_u64,"context_tokens":101})
    );
    for (request, tokens) in [(0, 82), (3, 114), (4, 3)] {
        assert_eq!(
            clocks[request],
            &json!({"source":"none",
            "last_request_at":1_799_999_998_750_u64,"context_tokens":tokens})
        );
    }
}

#[tokio::test]
async fn mixed_writes_use_five_minutes_and_the_snapshot_keeps_the_last_request() {
    let fixture = Fixture::new();
    let mut script = handshake();
    script.extend([
        user_message("go"),
        start(
            "one",
            json!({"input_tokens": 10, "cache_creation_input_tokens": 90,
            "cache_creation":{"ephemeral_1h_input_tokens":90}}),
        ),
        start(
            "both",
            json!({"input_tokens": 2, "output_tokens": 3,
            "cache_read_input_tokens": 100, "cache_creation_input_tokens": 40,
            "cache_creation":{"ephemeral_5m_input_tokens":5, "ephemeral_1h_input_tokens":35}}),
        ),
        result_ok("done"),
    ]);
    fixture.script(script);
    let mut client = clock_client(&fixture);
    let opened = open(&mut client, &fixture, None).await;
    submit(&mut client, &opened.thread_id.0, "go", "follow_up").await;
    let events = client.until(is_completed).await;
    let clocks = clocks(&events);
    assert_eq!(
        clocks,
        [
            &json!({"source":"measured","ttl_secs":3600,"last_request_at":1_799_999_998_750_u64,"context_tokens":100}),
            &json!({"source":"measured","ttl_secs":300,"last_request_at":1_799_999_998_750_u64,"context_tokens":145}),
        ]
    );
    let snap = snapshot(
        client
            .ok("session/snapshot", json!({"thread_id":opened.thread_id}))
            .await,
    );
    assert_eq!(
        snap.events
            .iter()
            .filter_map(|e| cache(&e.event))
            .collect::<Vec<_>>(),
        [clocks[1]]
    );
    assert!(usages(&events).is_empty());
}
