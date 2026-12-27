use super::runtime_limits_support::{
    TEST_PNG_1X1, UnavailableRetryKind, assert_compaction_pair, assert_no_limits_broadcast,
    assert_reopened_failure, completed_turn, expect_limits_broadcast, limits_notifications,
    login_failure as shared_login_failure, parse_limits, retries_in, run_compaction_turn,
    run_manual_retry_image_case, run_retry_unavailable_case, run_retry_waiting_queue_case,
    run_single_turn, simple_failure, start_daemon,
};
use super::*;

use tiechui_protocol::{RuntimeLimitStatus, RuntimeLimitWindow, TurnFailure, TurnFailureKind};

const AUTH_ERROR: &str = "Failed to authenticate. API Error: 401 OAuth token has expired. Please obtain a new token or refresh your existing token.";
const USAGE_ERROR: &str = "You've hit your 5-hour limit \u{00b7} resets 1:19pm (Asia/Shanghai)";
const FIVE_HOUR_RESET_SECS: u64 = 1_798_348_777;
const SEVEN_DAY_RESET_SECS: u64 = 1_798_435_177;

fn init_with_source(api_key_source: &str) -> Value {
    system(
        "init",
        json!({
            "apiKeySource": api_key_source,
            "model": "claude-sonnet-4-6",
            "permissionMode": "bypassPermissions",
        }),
    )
}

fn api_retry(attempt: u32, max_retries: u32, delay_ms: u64, status: u16, error: &str) -> Value {
    system(
        "api_retry",
        json!({
            "attempt": attempt,
            "max_retries": max_retries,
            "retry_delay_ms": delay_ms,
            "error_status": status,
            "error": error,
        }),
    )
}

fn synthetic_assistant(uuid: &str, msg_id: &str, error: Option<&str>, text: &str) -> Value {
    let mut fields = json!({
        "uuid": uuid,
        "message": {
            "id": msg_id,
            "model": "<synthetic>",
            "content": [{"type": "text", "text": text}],
        },
    });
    if let Some(err) = error {
        fields["error"] = json!(err);
    }
    frame("assistant", fields)
}

fn api_error_result(status: u16, text: &str) -> Value {
    frame(
        "result",
        json!({
            "subtype": "success",
            "is_error": true,
            "api_error_status": status,
            "result": text,
            "terminal_reason": "api_error",
            "stop_reason": "stop_sequence",
        }),
    )
}

fn compact_result(text: &str) -> Value {
    frame(
        "result",
        json!({
            "subtype": "success",
            "is_error": false,
            "result": text,
            "stop_reason": null,
            "local_command": "compact",
        }),
    )
}

fn rate_limit_event(top_status: &str, five_hour_util: f64, five_hour_status: &str) -> Value {
    frame(
        "rate_limit_event",
        json!({
            "rate_limit_info": {
                "status": top_status,
                "resetsAt": FIVE_HOUR_RESET_SECS,
                "rateLimitType": "five_hour",
                "isUsingOverage": false,
                "unifiedWindows": {
                    "five_hour": {
                        "utilization": five_hour_util,
                        "resetsAt": FIVE_HOUR_RESET_SECS,
                        "status": five_hour_status,
                    },
                    "seven_day": {
                        "utilization": 0.4,
                        "resetsAt": SEVEN_DAY_RESET_SECS,
                        "status": "allowed",
                    },
                },
            },
        }),
    )
}

fn auth_oauth_frames() -> Vec<Value> {
    vec![
        init_with_source("none"),
        system("status", json!({"status": "requesting"})),
        api_retry(1, 10, 504, 401, "authentication_failed"),
        api_retry(2, 10, 1090, 401, "authentication_failed"),
        synthetic_assistant(
            "a20c5a6a-1eb1-4949-8eee-a2b24b6198f8",
            "6d42388b-bb21-4415-a365-8e54f6ef2796",
            Some("authentication_failed"),
            AUTH_ERROR,
        ),
        api_error_result(401, AUTH_ERROR),
    ]
}

fn usage_limit_tail_frames() -> Vec<Value> {
    vec![
        rate_limit_event("rejected", 1.0, "rejected"),
        synthetic_assistant(
            "76a5c5d4-6be8-4108-8c77-03c431bcc8f5",
            "0f300dca-3897-44b8-9346-837e8844bb20",
            Some("rate_limit"),
            USAGE_ERROR,
        ),
        api_error_result(429, USAGE_ERROR),
    ]
}

fn login_failure() -> TurnFailure {
    shared_login_failure("claude auth login")
}

#[tokio::test]
async fn runtime_retry_claude() {
    let fixture = Fixture::new();
    let mut script = handshake();
    script.push(user_message("go"));
    script.extend([
        init_with_source("ANTHROPIC_API_KEY"),
        system("status", json!({"status": "requesting"})),
        api_retry(1, 10, 596, 529, "overloaded"),
        api_retry(2, 10, 1028, 529, "overloaded"),
    ]);
    script.extend(streamed_block("msg_3", 0, "text", &["done"]));
    script.extend([
        frame(
            "assistant",
            json!({
                "uuid": "a2e0479c-dc9f-4f67-8278-be58cfbf4dcf",
                "message": {
                    "id": "msg_3",
                    "model": "claude-sonnet-4-6",
                    "content": [{"type": "text", "text": "done"}],
                },
            }),
        ),
        result_ok("done"),
    ]);
    fixture.script(script);

    let (client, _, events) = run_single_turn(&fixture).await;
    let retries = retries_in(&events);
    assert_eq!(retries.len(), 2, "expected 2 retries, got {retries:?}");
    assert_eq!(
        (
            retries[0].attempt,
            retries[0].max_retries,
            retries[0].delay_ms
        ),
        (1, Some(10), Some(596))
    );
    assert!(
        retries[0].message.contains("529") && retries[0].message.contains("overloaded"),
        "{}",
        retries[0].message
    );
    assert_eq!(retries[0].failure, None);
    assert_eq!(
        (
            retries[1].attempt,
            retries[1].max_retries,
            retries[1].delay_ms
        ),
        (2, Some(10), Some(1028))
    );
    assert_eq!(retries[1].failure, None);

    let turn = completed_turn(&events);
    assert_eq!(turn.status, TurnStatus::Completed);
    assert_eq!(turn.error, None);
    assert_eq!(turn.failure, None);
    assert!(known(&events).iter().any(|item| matches!(
        item,
        KnownItem::AssistantMessage { text, .. } if text == "done"
    )));
    assert!(client.finish().await.success());
    assert_script_followed(&fixture);

    let auth_fixture = Fixture::new();
    let mut auth_script = handshake();
    auth_script.push(user_message("go"));
    auth_script.extend(auth_oauth_frames());
    auth_fixture.script(auth_script);

    let (auth_client, _, events) = run_single_turn(&auth_fixture).await;
    let expected_login = Some(login_failure());
    let retries = retries_in(&events);
    assert_eq!(retries.len(), 2, "expected 2 auth retries, got {retries:?}");
    assert_eq!(
        (
            retries[0].attempt,
            retries[0].max_retries,
            retries[0].delay_ms
        ),
        (1, Some(10), Some(504))
    );
    assert_eq!(retries[0].failure, expected_login);
    assert_eq!(completed_turn(&events).failure, expected_login);
    assert!(auth_client.finish().await.success());
    assert_script_followed(&auth_fixture);
}

struct FailureCase {
    name: &'static str,
    frames: Vec<Value>,
    expected: Option<TurnFailure>,
    first_retry_failure: Option<Option<TurnFailure>>,
}

fn failure_cases() -> Vec<FailureCase> {
    let billing_text = "Credit balance is too low";
    let rate_text = "API Error: Request rejected (429) \u{00b7} This request would exceed your account's rate limit.";
    let mut limit_oauth = vec![
        init_with_source("none"),
        system("status", json!({"status": "requesting"})),
    ];
    limit_oauth.extend(usage_limit_tail_frames());
    vec![
        FailureCase {
            name: "claude-auth-oauth",
            frames: auth_oauth_frames(),
            expected: Some(login_failure()),
            first_retry_failure: Some(Some(login_failure())),
        },
        FailureCase {
            name: "claude-auth-key",
            frames: vec![
                init_with_source("ANTHROPIC_API_KEY"),
                system("status", json!({"status": "requesting"})),
                api_retry(1, 10, 613, 401, "authentication_failed"),
                synthetic_assistant(
                    "e2b78ef5-b5d4-4d40-8afb-414a7ef93b2d",
                    "auth-key-msg",
                    Some("authentication_failed"),
                    AUTH_ERROR,
                ),
                api_error_result(401, AUTH_ERROR),
            ],
            expected: None,
            first_retry_failure: Some(None),
        },
        FailureCase {
            name: "claude-forbid-oauth",
            frames: vec![
                init_with_source("none"),
                system("status", json!({"status": "requesting"})),
                synthetic_assistant(
                    "f30980a0-7783-40e4-aa3a-6f91641adeb8",
                    "49b97733-1957-4af9-9c3c-e3501029959b",
                    Some("billing_error"),
                    billing_text,
                ),
                api_error_result(403, billing_text),
            ],
            expected: Some(simple_failure(TurnFailureKind::Billing)),
            first_retry_failure: None,
        },
        FailureCase {
            name: "claude-limit-oauth",
            frames: limit_oauth,
            expected: Some(TurnFailure {
                kind: TurnFailureKind::UsageLimit,
                window_minutes: Some(300),
                resets_at: Some(FIVE_HOUR_RESET_SECS * 1000),
                login_command: None,
            }),
            first_retry_failure: None,
        },
        FailureCase {
            name: "claude-limit-key",
            frames: vec![
                init_with_source("ANTHROPIC_API_KEY"),
                system("status", json!({"status": "requesting"})),
                frame(
                    "rate_limit_event",
                    json!({
                        "rate_limit_info": {
                            "status": "rejected",
                            "isUsingOverage": false,
                        },
                    }),
                ),
                synthetic_assistant(
                    "8ebb4190-08e3-4080-bd0e-9b6eb140f05c",
                    "60a5e6c5-202e-4c71-a22b-3edebac08fb4",
                    Some("rate_limit"),
                    rate_text,
                ),
                api_error_result(429, rate_text),
            ],
            expected: Some(simple_failure(TurnFailureKind::RateLimit)),
            first_retry_failure: None,
        },
        FailureCase {
            name: "unknown-error",
            frames: vec![
                init_with_source("ANTHROPIC_API_KEY"),
                synthetic_assistant(
                    "00000000-0000-0000-0000-000000000001",
                    "server-err-msg",
                    Some("server_error"),
                    "Internal server error",
                ),
                api_error_result(500, "Internal server error"),
            ],
            expected: None,
            first_retry_failure: None,
        },
    ]
}

#[tokio::test]
async fn runtime_failure_claude() {
    for case in failure_cases() {
        let fixture = Fixture::new();
        let mut first = handshake();
        first.push(user_message("go"));
        first.extend(case.frames);
        fixture.script_for_launch(0, first);
        fixture.script_for_launch(1, handshake());

        let (mut client, opened, events) = run_single_turn(&fixture).await;
        if let Some(expected_retry_failure) = case.first_retry_failure {
            let retries = retries_in(&events);
            assert!(!retries.is_empty(), "missing retry for {}", case.name);
            assert_eq!(retries[0].failure, expected_retry_failure, "{}", case.name);
        }
        let turn = completed_turn(&events);
        assert_eq!(turn.status, TurnStatus::Failed, "{}", case.name);
        assert_eq!(turn.failure, case.expected, "live {}", case.name);

        assert_reopened_failure(&mut client, &opened, case.name, &case.expected).await;

        assert!(client.finish().await.success());
        assert_script_followed(&fixture);
    }
}

struct CompactionCase {
    name: &'static str,
    tail: Vec<Value>,
    interrupt_after_start: bool,
    expected_aborted: bool,
    expected_error: Option<&'static str>,
    expected_turn_status: TurnStatus,
}

fn compaction_cases() -> Vec<CompactionCase> {
    let fail_error = "Error during compaction: API Error: 400 summary refused";
    vec![
        CompactionCase {
            name: "success",
            tail: vec![
                system(
                    "status",
                    json!({"status": null, "compact_result": "success"}),
                ),
                init_with_source("ANTHROPIC_API_KEY"),
                system(
                    "compact_boundary",
                    json!({"compact_metadata": {"trigger": "manual", "pre_tokens": 15, "post_tokens": 2623, "cumulative_dropped_tokens": 0, "duration_ms": 4}}),
                ),
                compact_result(""),
            ],
            interrupt_after_start: false,
            expected_aborted: false,
            expected_error: None,
            expected_turn_status: TurnStatus::Completed,
        },
        CompactionCase {
            name: "failure",
            tail: vec![
                system(
                    "status",
                    json!({"status": null, "compact_result": "failed", "compact_error": fail_error}),
                ),
                init_with_source("ANTHROPIC_API_KEY"),
                synthetic_assistant(
                    "1d663618-18bd-4611-b690-fa2feef739bd",
                    "c039584c-a51f-4477-9501-8c182bee1584",
                    None,
                    fail_error,
                ),
                compact_result(fail_error),
            ],
            interrupt_after_start: false,
            expected_aborted: false,
            expected_error: Some(fail_error),
            expected_turn_status: TurnStatus::Completed,
        },
        CompactionCase {
            name: "interrupt",
            tail: vec![
                expect(json!({"type": "control_request", "request": {"subtype": "interrupt"}})),
                emit(json!({"type": "control_response", "response": {
                    "subtype": "success", "request_id": "$id", "response": {"still_queued": []}
                }})),
                system(
                    "status",
                    json!({"status": null, "compact_result": "failed", "compact_error": "API Error: Request was aborted."}),
                ),
                init_with_source("ANTHROPIC_API_KEY"),
                synthetic_assistant(
                    "f013b0a2-5d42-44e8-be2d-77898f61378b",
                    "e2c8100d-fab7-4e78-a409-42d42f6d5b8a",
                    None,
                    "Compaction canceled.",
                ),
                compact_result(""),
            ],
            interrupt_after_start: true,
            expected_aborted: true,
            expected_error: None,
            expected_turn_status: TurnStatus::Completed,
        },
        CompactionCase {
            name: "process_exit",
            tail: vec![json!({"exit": 1})],
            interrupt_after_start: false,
            expected_aborted: true,
            expected_error: None,
            expected_turn_status: TurnStatus::Failed,
        },
    ]
}

#[tokio::test]
async fn runtime_compaction_claude() {
    for case in compaction_cases() {
        let fixture = Fixture::new();
        let mut script = handshake();
        script.extend([
            user_message("/compact"),
            system("status", json!({"status": "compacting"})),
        ]);
        script.extend(case.tail);
        fixture.script(script);

        let (client, events) =
            run_compaction_turn(&fixture, "/compact", case.interrupt_after_start).await;

        assert_compaction_pair(
            case.name,
            &events,
            case.expected_aborted,
            case.expected_error,
            case.expected_turn_status,
        );
        assert!(client.finish().await.success());
        assert_script_followed(&fixture);
    }

    let fixture = Fixture::new();
    let mut script = prompt_cache::compact_handshake();
    script.extend([
        user_message("go"),
        prompt_cache::hour_request("one", 200_000),
        result_ok("done"),
        user_message("/compact"),
        system("status", json!({"status": "compacting"})),
        system(
            "status",
            json!({"status": null, "compact_result": "success"}),
        ),
        system(
            "compact_boundary",
            json!({"compact_metadata": {"trigger": "manual", "pre_tokens": 200_000}}),
        ),
        result_ok("compacted"),
    ]);
    fixture.script(script);

    let mut client = prompt_cache::clock_client(&fixture);
    prompt_cache::set_enabled(&mut client, true).await;
    let opened = open(&mut client, &fixture, None).await;
    submit(&mut client, &opened.thread_id.0, "go", "follow_up").await;
    client.until(is_completed).await;

    prompt_cache::set_time(&fixture, prompt_cache::DUE);
    let events = client
        .until(|e| prompt_cache::compaction(e).is_some_and(|c| c["status"] == "succeeded"))
        .await;
    let starts = events
        .iter()
        .filter(|e| matches!(e.event.event, EventKind::CompactionStarted { .. }))
        .count();
    let ends = events
        .iter()
        .filter(|e| matches!(e.event.event, EventKind::CompactionEnded { .. }))
        .count();
    assert_eq!((starts, ends), (1, 1), "idle compaction must report once");
    assert!(client.finish().await.success());
    assert_script_followed(&fixture);
}

fn expected_windows(
    five_hour_percent: u32,
    five_hour_status: RuntimeLimitStatus,
) -> Vec<RuntimeLimitWindow> {
    vec![
        RuntimeLimitWindow {
            id: "five_hour".into(),
            window_minutes: Some(300),
            used_percent: five_hour_percent,
            resets_at: Some(FIVE_HOUR_RESET_SECS * 1000),
            status: five_hour_status,
        },
        RuntimeLimitWindow {
            id: "seven_day".into(),
            window_minutes: Some(10_080),
            used_percent: 40,
            resets_at: Some(SEVEN_DAY_RESET_SECS * 1000),
            status: RuntimeLimitStatus::Allowed,
        },
    ]
}

#[cfg(unix)]
#[tokio::test]
async fn runtime_limits_claude() {
    let fixture = Fixture::new();
    let mut key_script = handshake();
    key_script.extend([
        user_message("go"),
        init_with_source("ANTHROPIC_API_KEY"),
        system("status", json!({"status": "requesting"})),
        frame(
            "assistant",
            json!({
                "uuid": "0942646c-dc84-4b2a-b0bd-b1519e5ff253",
                "message": {"id": "msg_1", "model": "claude-sonnet-4-6", "content": [{"type": "text", "text": "done"}]},
            }),
        ),
        result_ok("done"),
    ]);
    fixture.script_for_launch(0, key_script);

    let warn_event = rate_limit_event("allowed", 0.93, "allowed_warning");
    let mut oauth_script = handshake();
    oauth_script.extend([
        user_message("warn-1"),
        init_with_source("none"),
        warn_event.clone(),
        result_ok("done"),
        user_message("warn-2"),
        warn_event,
        result_ok("done"),
        user_message("limit"),
    ]);
    oauth_script.extend(usage_limit_tail_frames());
    fixture.script_for_launch(1, oauth_script);

    let (_dir, socket, mut daemon) = start_daemon(&fixture).await;

    let mut first = fixture.connect(&socket);
    let mut second = fixture.connect(&socket);

    assert!(
        first
            .call("runtimes/limits", json!({"runtime": "unknown"}))
            .await
            .is_err()
    );
    let agy_empty = parse_limits(first.ok("runtimes/limits", json!({"runtime": "agy"})).await);
    assert_eq!(agy_empty.runtime, "agy");
    assert!(agy_empty.windows.is_empty());
    assert_eq!(agy_empty.updated_at, None);

    let key_session = open(&mut first, &fixture, None).await;
    submit(&mut first, &key_session.thread_id.0, "go", "follow_up").await;
    first.until(is_completed).await;
    let key_limits = parse_limits(
        second
            .ok("runtimes/limits", json!({"runtime": "claude"}))
            .await,
    );
    assert!(key_limits.windows.is_empty());
    assert_eq!(key_limits.updated_at, None);
    assert!(limits_notifications(&first).is_empty());
    assert!(limits_notifications(&second).is_empty());
    first
        .ok("session/close", json!({"thread_id": key_session.thread_id}))
        .await;

    let oauth_session = open(&mut first, &fixture, None).await;
    let thread = &oauth_session.thread_id.0;
    submit(&mut first, thread, "warn-1", "follow_up").await;
    first.until(is_completed).await;

    let warn_windows = expected_windows(93, RuntimeLimitStatus::Warning);
    expect_limits_broadcast(&mut first, &mut second, "claude", &warn_windows).await;

    let queried_warn = parse_limits(
        second
            .ok("runtimes/limits", json!({"runtime": "claude"}))
            .await,
    );
    assert_eq!(queried_warn.windows, warn_windows);
    assert!(queried_warn.updated_at.is_some());

    submit(&mut first, thread, "warn-2", "follow_up").await;
    first.until(is_completed).await;
    assert_no_limits_broadcast(&mut first, &mut second).await;

    submit(&mut first, thread, "limit", "follow_up").await;
    first.until(is_completed).await;
    let limit_windows = expected_windows(100, RuntimeLimitStatus::Exhausted);
    expect_limits_broadcast(&mut first, &mut second, "claude", &limit_windows).await;

    let queried_limit = parse_limits(
        first
            .ok(
                "runtimes/limits",
                json!({"runtime": "claude", "refresh": true}),
            )
            .await,
    );
    assert_eq!(queried_limit.windows, limit_windows);
    let agy_after = parse_limits(first.ok("runtimes/limits", json!({"runtime": "agy"})).await);
    assert!(agy_after.windows.is_empty());
    assert_eq!(agy_after.updated_at, None);

    first
        .ok(
            "session/close",
            json!({"thread_id": oauth_session.thread_id}),
        )
        .await;
    daemon.kill().await.unwrap();
    assert_script_followed(&fixture);
}

fn image_user_expect(text: &str) -> Value {
    expect(json!({
        "type": "user",
        "message": {
            "role": "user",
            "content": [
                {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": TEST_PNG_1X1}},
                {"type": "text", "text": text},
            ],
        },
    }))
}

fn claude_approval_turn_prefix(prompt: Value, perm_id: &str) -> Vec<Value> {
    let input = json!({"command": "echo ok"});
    let mut steps = vec![prompt, system("init", json!({})), message_start("msg_1")];
    steps.extend(tool_use("msg_1", 0, "toolu_1", "Bash", &input));
    steps.push(can_use_tool(perm_id, "Bash", &input, "toolu_1"));
    steps
}

fn claude_approval_allow_tail(perm_id: &str, final_frame: Value) -> Vec<Value> {
    let input = json!({"command": "echo ok"});
    vec![
        expect_permission_answer(perm_id, json!({"behavior": "allow", "updatedInput": input})),
        tool_result("toolu_1", json!("ok"), false),
        final_frame,
    ]
}

fn claude_unavailable_script(kind: UnavailableRetryKind) -> Vec<Vec<Value>> {
    match kind {
        UnavailableRetryKind::Completed => {
            let mut launch0 = handshake();
            launch0.extend([user_message("go"), result_ok("done")]);
            vec![launch0, handshake()]
        }
        UnavailableRetryKind::Interrupted => {
            let mut launch0 = handshake();
            launch0.extend(claude_approval_turn_prefix(user_message("go"), "perm-int"));
            launch0.extend([
                expect(json!({"type": "control_request", "request": {"subtype": "interrupt"}})),
                emit(json!({"type": "control_response", "response": {
                    "subtype": "success", "request_id": "$id", "response": {"still_queued": []}
                }})),
                frame(
                    "result",
                    json!({
                        "subtype": "error_during_execution",
                        "is_error": true,
                        "terminal_reason": "aborted_tools",
                        "stop_reason": "tool_use",
                    }),
                ),
            ]);
            vec![launch0, handshake()]
        }
        UnavailableRetryKind::RuntimeSwitch => {
            let mut launch0 = handshake();
            launch0.extend([user_message("go"), api_error_result(500, "boom")]);
            vec![launch0, handshake(), handshake()]
        }
    }
}

#[tokio::test]
async fn runtime_manual_retry_claude() {
    for (name, reopen_before_retry) in [("live_image", false), ("reopen_image", true)] {
        let fixture = Fixture::new();
        let mut launch0 = handshake();
        launch0.extend([
            image_user_expect("retry me"),
            api_error_result(500, "temporary failure"),
        ]);
        let mut launch1 = handshake();
        launch1.extend(claude_approval_turn_prefix(
            image_user_expect("retry me"),
            "perm-retry",
        ));
        launch1.extend(claude_approval_allow_tail(
            "perm-retry",
            result_ok("retried"),
        ));
        fixture.script_for_launch(0, launch0);
        fixture.script_for_launch(1, launch1);
        fixture.script_for_launch(2, handshake());

        let client =
            run_manual_retry_image_case(&fixture, name, Some("manual"), reopen_before_retry).await;
        let sent: Vec<_> = fixture
            .received()
            .into_iter()
            .filter(|line| line["type"] == "user")
            .collect();
        assert_eq!(sent.len(), 2, "{name}: CLI must receive input twice");
        assert_eq!(
            sent[0]["message"]["content"], sent[1]["message"]["content"],
            "{name}: retry must resend identical text and image"
        );
        assert!(client.finish().await.success());
        assert_script_followed(&fixture);
    }

    for (name, kind) in [
        ("completed", UnavailableRetryKind::Completed),
        ("interrupted", UnavailableRetryKind::Interrupted),
        ("runtime_switch", UnavailableRetryKind::RuntimeSwitch),
    ] {
        let fixture = Fixture::new();
        for (idx, steps) in claude_unavailable_script(kind).into_iter().enumerate() {
            fixture.script_for_launch(idx, steps);
        }
        let client =
            run_retry_unavailable_case(&fixture, name, "claude", Some("manual"), kind).await;
        assert!(client.finish().await.success());
        assert_script_followed(&fixture);
    }

    let fixture = Fixture::new();
    let mut launch0 = handshake();
    launch0.extend(claude_approval_turn_prefix(user_message("first"), "perm-q"));
    launch0.extend(claude_approval_allow_tail(
        "perm-q",
        api_error_result(500, "fail 1"),
    ));
    let mut launch1 = handshake();
    launch1.extend([user_message("first"), api_error_result(500, "fail 2")]);
    let mut launch2 = handshake();
    launch2.extend([
        user_message("first"),
        result_ok("retried"),
        user_message("wait-1"),
        result_ok("done-1"),
        user_message("wait-2"),
        result_ok("done-2"),
    ]);
    fixture.script_for_launch(0, launch0);
    fixture.script_for_launch(1, launch1);
    fixture.script_for_launch(2, launch2);

    let client = run_retry_waiting_queue_case(&fixture, Some("manual")).await;
    let sent_texts: Vec<String> = fixture
        .received()
        .into_iter()
        .filter(|line| line["type"] == "user")
        .map(|line| {
            line["message"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .to_owned()
        })
        .collect();
    assert_eq!(sent_texts, ["first", "first", "first", "wait-1", "wait-2"]);
    assert!(client.finish().await.success());
    assert_script_followed(&fixture);
}
