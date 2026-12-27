use super::runtime_limits_support::{
    RetryInfo, TEST_PNG_1X1, UnavailableRetryKind, assert_compaction_pair,
    assert_no_limits_broadcast, assert_reopened_failure, completed_turn, expect_limits_broadcast,
    login_failure as shared_login_failure, parse_limits, retries_in, run_compaction_turn,
    run_manual_retry_image_case, run_retry_unavailable_case, run_retry_waiting_queue_case,
    run_single_turn, simple_failure, start_daemon,
};
use super::*;

use tiechui_protocol::{RuntimeLimitStatus, RuntimeLimitWindow, TurnFailure, TurnFailureKind};

const AUTH_DETAILS: &str = "unexpected status 401 Unauthorized: Provided authentication token is expired. Please try signing in again., url: http://127.0.0.1:51203/v1/responses";
const FORBID_DETAILS: &str = "unexpected status 403 Forbidden: You exceeded your current quota, please check your plan and billing details., url: http://127.0.0.1:51205/v1/responses";
const STREAM_DETAILS: &str = "stream disconnected before completion: Transport error: network error: error decoding response body";
const RATE_SSE_DETAILS: &str = "rate limit exceeded: Rate limit reached for gpt-6.2-astra in organization org-1 on tokens per min (TPM): Limit 30000, Used 29000, Requested 2000. Please try again in 1.2s.";
const RATE_429_DETAILS: &str = "exceeded retry limit, last status: 429 Too Many Requests. Try again later. If this keeps happening, check your provider's rate limits.";
const USAGE_LIMIT_TEXT: &str = "You\u{2019}ve hit your usage limit. Upgrade to Pro (https://chatgpt.com/explore/pro), visit https://chatgpt.com/settings/usage to purchase more credits or try again at 1:19 PM.";
const QUOTA_SSE_TEXT: &str = "Quota exceeded. Check your plan and billing details.";
const UNAUTHORIZED_TEXT: &str =
    "Your access token could not be refreshed. Please log out and sign in again.";
const PRIMARY_RESET_SECS: u64 = 1_798_348_779;
const SECONDARY_RESET_SECS: u64 = 1_798_435_179;
const ACCOUNT_PRIMARY_RESET_SECS: u64 = 1_798_348_873;
const ACCOUNT_SECONDARY_RESET_SECS: u64 = 1_798_435_273;

fn login_failure() -> TurnFailure {
    shared_login_failure("codex login")
}

fn handshake_with_provider(provider: &str) -> Vec<Value> {
    let mut steps = handshake(("untrusted", "read-only"));
    steps[4]["emit"]["result"]["modelProvider"] = json!(provider);
    steps
}

fn error_note(
    will_retry: bool,
    message: &str,
    codex_error_info: Value,
    additional_details: Option<&str>,
) -> Value {
    notify(
        "error",
        json!({
            "error": {
                "message": message,
                "codexErrorInfo": codex_error_info,
                "additionalDetails": additional_details,
                "misalignment": null,
            },
            "willRetry": will_retry,
            "threadId": THREAD,
            "turnId": TURN,
        }),
    )
}

fn failed_turn(message: &str, codex_error_info: Value, additional_details: Option<&str>) -> Value {
    notify(
        "turn/completed",
        json!({
            "threadId": THREAD,
            "turn": {
                "id": TURN,
                "items": [],
                "status": "failed",
                "error": {
                    "message": message,
                    "codexErrorInfo": codex_error_info,
                    "additionalDetails": additional_details,
                    "misalignment": null,
                },
            },
        }),
    )
}

fn rate_limits_snapshot(
    limit_id: Option<&str>,
    primary: Option<(u32, u32, u64)>,
    secondary: Option<(u32, u32, u64)>,
) -> Value {
    let window = |spec: Option<(u32, u32, u64)>| match spec {
        Some((used_percent, window_duration_mins, resets_at)) => json!({
            "usedPercent": used_percent,
            "windowDurationMins": window_duration_mins,
            "resetsAt": resets_at,
        }),
        None => Value::Null,
    };
    json!({
        "limitId": limit_id,
        "limitName": null,
        "normalModelSlug": null,
        "primary": window(primary),
        "secondary": window(secondary),
        "credits": null,
        "individualLimit": null,
        "spendControlReached": null,
        "planType": null,
        "rateLimitReachedType": null,
    })
}

fn rate_limits_note(
    limit_id: Option<&str>,
    primary: Option<(u32, u32, u64)>,
    secondary: Option<(u32, u32, u64)>,
) -> Value {
    notify(
        "account/rateLimits/updated",
        json!({"rateLimits": rate_limits_snapshot(limit_id, primary, secondary)}),
    )
}

fn empty_rate_limits() -> Value {
    rate_limits_note(Some("codex"), None, None)
}

#[tokio::test]
async fn runtime_retry_codex() {
    let fixture = Fixture::new();
    let mut script = handshake_with_provider("probe");
    script.extend(turn_start("go", TURN));
    script.extend([
        empty_rate_limits(),
        error_note(
            true,
            "Reconnecting... 1/3",
            json!({"responseStreamDisconnected": {"httpStatusCode": null}}),
            Some(STREAM_DETAILS),
        ),
        empty_rate_limits(),
        error_note(
            true,
            "Reconnecting... 2/3",
            json!({"responseStreamDisconnected": {"httpStatusCode": null}}),
            Some(STREAM_DETAILS),
        ),
    ]);
    script.extend(agent_text("m3", TURN, &["done"]));
    script.extend([empty_rate_limits(), turn_done(TURN, "completed")]);
    fixture.script(script);

    let (client, _, events) = run_single_turn(&fixture).await;
    let retries = retries_in(&events);
    assert_eq!(
        retries,
        vec![
            RetryInfo {
                attempt: 1,
                max_retries: Some(3),
                delay_ms: None,
                message: STREAM_DETAILS.into(),
                failure: None,
            },
            RetryInfo {
                attempt: 2,
                max_retries: Some(3),
                delay_ms: None,
                message: STREAM_DETAILS.into(),
                failure: None,
            },
        ]
    );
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
    let mut auth_script = handshake_with_provider("openai");
    auth_script.extend(turn_start("go", TURN));
    auth_script.extend([
        error_note(
            true,
            "Reconnecting... 1/3",
            json!({"responseStreamDisconnected": {"httpStatusCode": 401}}),
            Some(AUTH_DETAILS),
        ),
        error_note(
            true,
            "Reconnecting... 2/3",
            json!({"responseStreamDisconnected": {"httpStatusCode": 401}}),
            Some(AUTH_DETAILS),
        ),
        error_note(
            false,
            AUTH_DETAILS,
            json!({"httpConnectionFailed": {"httpStatusCode": 401}}),
            None,
        ),
        failed_turn(
            AUTH_DETAILS,
            json!({"httpConnectionFailed": {"httpStatusCode": 401}}),
            None,
        ),
    ]);
    auth_fixture.script(auth_script);

    let (auth_client, _, events) = run_single_turn(&auth_fixture).await;
    let expected = Some(login_failure());
    let retries = retries_in(&events);
    assert_eq!(retries.len(), 2, "expected 2 auth retries, got {retries:?}");
    assert_eq!(retries[0].attempt, 1);
    assert_eq!(retries[0].max_retries, Some(3));
    assert_eq!(retries[0].delay_ms, None);
    assert_eq!(retries[0].failure, expected);
    assert_eq!(completed_turn(&events).failure, expected);
    assert!(auth_client.finish().await.success());
    assert_script_followed(&auth_fixture);
}

struct FailureCase {
    name: &'static str,
    provider: &'static str,
    frames: Vec<Value>,
    expected: Option<TurnFailure>,
    first_retry_failure: Option<Option<TurnFailure>>,
}

fn failure_cases() -> Vec<FailureCase> {
    let auth_frames = || {
        vec![
            error_note(
                true,
                "Reconnecting... 1/3",
                json!({"responseStreamDisconnected": {"httpStatusCode": 401}}),
                Some(AUTH_DETAILS),
            ),
            error_note(
                false,
                AUTH_DETAILS,
                json!({"httpConnectionFailed": {"httpStatusCode": 401}}),
                None,
            ),
            failed_turn(
                AUTH_DETAILS,
                json!({"httpConnectionFailed": {"httpStatusCode": 401}}),
                None,
            ),
        ]
    };
    vec![
        FailureCase {
            name: "codex-auth-openai",
            provider: "openai",
            frames: auth_frames(),
            expected: Some(login_failure()),
            first_retry_failure: Some(Some(login_failure())),
        },
        FailureCase {
            name: "codex-auth-custom",
            provider: "probe",
            frames: auth_frames(),
            expected: None,
            first_retry_failure: Some(None),
        },
        FailureCase {
            name: "codex-account-unauthorized",
            provider: "openai",
            frames: vec![
                error_note(false, UNAUTHORIZED_TEXT, json!("unauthorized"), None),
                failed_turn(UNAUTHORIZED_TEXT, json!("unauthorized"), None),
            ],
            expected: Some(login_failure()),
            first_retry_failure: None,
        },
        FailureCase {
            name: "codex-forbid",
            provider: "probe",
            frames: vec![
                error_note(
                    true,
                    "Reconnecting... 1/3",
                    json!({"responseStreamDisconnected": {"httpStatusCode": 403}}),
                    Some(FORBID_DETAILS),
                ),
                error_note(
                    false,
                    FORBID_DETAILS,
                    json!({"httpConnectionFailed": {"httpStatusCode": 403}}),
                    None,
                ),
                failed_turn(
                    FORBID_DETAILS,
                    json!({"httpConnectionFailed": {"httpStatusCode": 403}}),
                    None,
                ),
            ],
            expected: Some(simple_failure(TurnFailureKind::Billing)),
            first_retry_failure: Some(Some(simple_failure(TurnFailureKind::Billing))),
        },
        FailureCase {
            name: "codex-limit",
            provider: "probe",
            frames: vec![
                rate_limits_note(
                    Some("codex"),
                    Some((100, 300, PRIMARY_RESET_SECS)),
                    Some((40, 10_080, SECONDARY_RESET_SECS)),
                ),
                error_note(false, USAGE_LIMIT_TEXT, json!("usageLimitExceeded"), None),
                failed_turn(USAGE_LIMIT_TEXT, json!("usageLimitExceeded"), None),
            ],
            expected: Some(TurnFailure {
                kind: TurnFailureKind::UsageLimit,
                window_minutes: Some(300),
                resets_at: Some(PRIMARY_RESET_SECS * 1000),
                login_command: None,
            }),
            first_retry_failure: None,
        },
        FailureCase {
            name: "codex-quotasse",
            provider: "probe",
            frames: vec![
                empty_rate_limits(),
                error_note(false, QUOTA_SSE_TEXT, json!("usageLimitExceeded"), None),
                failed_turn(QUOTA_SSE_TEXT, json!("usageLimitExceeded"), None),
            ],
            expected: Some(simple_failure(TurnFailureKind::Billing)),
            first_retry_failure: None,
        },
        FailureCase {
            name: "codex-ratesse",
            provider: "probe",
            frames: vec![
                empty_rate_limits(),
                error_note(
                    true,
                    "Reconnecting... 1/3",
                    json!({"responseStreamDisconnected": {"httpStatusCode": null}}),
                    Some(RATE_SSE_DETAILS),
                ),
                error_note(false, RATE_SSE_DETAILS, json!("rateLimitExceeded"), None),
                failed_turn(RATE_SSE_DETAILS, json!("rateLimitExceeded"), None),
            ],
            expected: Some(simple_failure(TurnFailureKind::RateLimit)),
            first_retry_failure: Some(None),
        },
        FailureCase {
            name: "codex-rate429",
            provider: "probe",
            frames: vec![
                error_note(
                    false,
                    RATE_429_DETAILS,
                    json!({"responseTooManyFailedAttempts": {"httpStatusCode": 429}}),
                    None,
                ),
                failed_turn(
                    RATE_429_DETAILS,
                    json!({"responseTooManyFailedAttempts": {"httpStatusCode": 429}}),
                    None,
                ),
            ],
            expected: Some(simple_failure(TurnFailureKind::RateLimit)),
            first_retry_failure: None,
        },
        FailureCase {
            name: "codex-other",
            provider: "openai",
            frames: vec![
                error_note(
                    false,
                    "workspace routing discovery failed",
                    json!("other"),
                    None,
                ),
                failed_turn("workspace routing discovery failed", json!("other"), None),
            ],
            expected: None,
            first_retry_failure: None,
        },
    ]
}

#[tokio::test]
async fn runtime_failure_codex() {
    for case in failure_cases() {
        let fixture = Fixture::new();
        let mut first = handshake_with_provider(case.provider);
        first.extend(turn_start("go", TURN));
        first.extend(case.frames);
        fixture.script_for_launch(0, first);
        fixture.script_for_launch(1, resumed());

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
    expected_turn_status: TurnStatus,
}

fn compaction_cases() -> Vec<CompactionCase> {
    let fail_text =
        "{\"error\":{\"message\":\"summary refused\",\"type\":\"invalid_request_error\"}}";
    vec![
        CompactionCase {
            name: "success",
            tail: vec![
                empty_rate_limits(),
                notify(
                    "item/completed",
                    json!({
                        "threadId": THREAD,
                        "turnId": TURN,
                        "item": {
                            "type": "contextCompaction",
                            "id": "01a2b582-d5a3-7971-a1dd-e6e91b015a7c",
                            "startedAtMs": 1_798_341_580_195_i64,
                            "completedAtMs": 1_798_341_580_200_i64,
                        },
                        "contentTokenCount": null,
                        "completedAtMs": 1_798_341_580_200_i64,
                    }),
                ),
                turn_done(TURN, "completed"),
            ],
            interrupt_after_start: false,
            expected_aborted: false,
            expected_turn_status: TurnStatus::Completed,
        },
        CompactionCase {
            name: "failure",
            tail: vec![
                error_note(false, fail_text, json!("other"), None),
                failed_turn(fail_text, json!("other"), None),
            ],
            interrupt_after_start: false,
            expected_aborted: true,
            expected_turn_status: TurnStatus::Failed,
        },
        CompactionCase {
            name: "interrupt",
            tail: vec![
                expect(
                    json!({"method": "turn/interrupt", "params": {"threadId": THREAD, "turnId": TURN}}),
                ),
                answer(json!({})),
                turn_done(TURN, "interrupted"),
            ],
            interrupt_after_start: true,
            expected_aborted: true,
            expected_turn_status: TurnStatus::Interrupted,
        },
        CompactionCase {
            name: "process_exit",
            tail: vec![json!({"exit": 1})],
            interrupt_after_start: false,
            expected_aborted: true,
            expected_turn_status: TurnStatus::Failed,
        },
    ]
}

#[tokio::test]
async fn runtime_compaction_codex() {
    for case in compaction_cases() {
        let fixture = Fixture::new();
        let mut script = handshake_with_provider("probe");
        script.extend(turn_start("go", TURN));
        script.push(notify(
            "item/started",
            json!({
                "threadId": THREAD,
                "turnId": TURN,
                "item": {
                    "type": "contextCompaction",
                    "id": "01a2b582-d5a3-7971-a1dd-e6e91b015a7c",
                    "startedAtMs": 1_798_341_580_195_i64,
                    "completedAtMs": null,
                },
                "startedAtMs": 1_798_341_580_195_i64,
            }),
        ));
        script.extend(case.tail);
        fixture.script(script);

        let (client, events) =
            run_compaction_turn(&fixture, "go", case.interrupt_after_start).await;
        assert_compaction_pair(
            case.name,
            &events,
            case.expected_aborted,
            None,
            case.expected_turn_status,
        );
        assert!(
            !known(&events)
                .iter()
                .any(|item| matches!(item, KnownItem::ToolCall { .. })),
            "{}: contextCompaction must not appear as a tool call",
            case.name
        );
        assert!(client.finish().await.success());
        assert_script_followed(&fixture);
    }
}

fn expected_codex_windows(
    primary_reset_secs: u64,
    secondary_reset_secs: u64,
) -> Vec<RuntimeLimitWindow> {
    vec![
        RuntimeLimitWindow {
            id: "primary".into(),
            window_minutes: Some(300),
            used_percent: 93,
            resets_at: Some(primary_reset_secs * 1000),
            status: RuntimeLimitStatus::Warning,
        },
        RuntimeLimitWindow {
            id: "secondary".into(),
            window_minutes: Some(10_080),
            used_percent: 40,
            resets_at: Some(secondary_reset_secs * 1000),
            status: RuntimeLimitStatus::Allowed,
        },
    ]
}

fn rate_limits_probe_script(reply: Value) -> Vec<Value> {
    vec![
        expect(json!({"method": "initialize", "params": {"clientInfo": {"name": "tiechui"}}})),
        answer(json!({"userAgent": format!("fake/{VERSION} (test)")})),
        expect(json!({"method": "initialized"})),
        expect(json!({"method": "account/rateLimits/read"})),
        reply,
    ]
}

#[cfg(unix)]
#[tokio::test]
async fn runtime_limits_codex() {
    let fixture = Fixture::new();
    let warn_note = rate_limits_note(
        Some("codex"),
        Some((93, 300, PRIMARY_RESET_SECS)),
        Some((40, 10_080, SECONDARY_RESET_SECS)),
    );
    let mut session_script = handshake_with_provider("openai");
    session_script.extend(turn_start("warn-1", "turn-1"));
    session_script.extend([warn_note.clone(), turn_done("turn-1", "completed")]);
    session_script.extend(turn_start("warn-2", "turn-2"));
    session_script.extend([warn_note, turn_done("turn-2", "completed")]);
    session_script.extend(turn_start("empty", "turn-3"));
    session_script.extend([empty_rate_limits(), turn_done("turn-3", "completed")]);
    fixture.script_for_launch(0, session_script);

    let account_snapshot = rate_limits_snapshot(
        Some("codex"),
        Some((93, 300, ACCOUNT_PRIMARY_RESET_SECS)),
        Some((40, 10_080, ACCOUNT_SECONDARY_RESET_SECS)),
    );
    fixture.script_for_launch(
        1,
        rate_limits_probe_script(answer(json!({
            "ordinaryUsageAllowed": null,
            "rateLimits": account_snapshot.clone(),
            "rateLimitsByLimitId": {"codex": account_snapshot},
            "rateLimitResetCredits": null,
            "accountId": null,
            "rateLimitUpsell": null,
        }))),
    );
    fixture.script_for_launch(
        2,
        rate_limits_probe_script(emit(json!({
            "id": "$id",
            "error": {"code": -32603, "message": "rate limit backend unavailable"},
        }))),
    );
    fixture.script_for_launch(
        3,
        rate_limits_probe_script(emit(json!({
            "id": "$id",
            "error": {"code": -32600, "message": "codex account authentication required to read rate limits"},
        }))),
    );

    let (_dir, socket, mut daemon) = start_daemon(&fixture).await;
    let mut first = fixture.connect(&socket);
    let mut second = fixture.connect(&socket);

    let session = open(&mut first, &fixture, None).await;
    let thread = &session.thread_id.0;
    submit(&mut first, thread, "warn-1", "follow_up").await;
    first.until(is_completed).await;

    let warn_windows = expected_codex_windows(PRIMARY_RESET_SECS, SECONDARY_RESET_SECS);
    expect_limits_broadcast(&mut first, &mut second, "codex", &warn_windows).await;

    submit(&mut first, thread, "warn-2", "follow_up").await;
    first.until(is_completed).await;
    assert_no_limits_broadcast(&mut first, &mut second).await;

    submit(&mut first, thread, "empty", "follow_up").await;
    first.until(is_completed).await;
    assert_no_limits_broadcast(&mut first, &mut second).await;
    let after_empty = parse_limits(
        second
            .ok("runtimes/limits", json!({"runtime": "codex"}))
            .await,
    );
    assert_eq!(after_empty.windows, warn_windows);

    let account_windows =
        expected_codex_windows(ACCOUNT_PRIMARY_RESET_SECS, ACCOUNT_SECONDARY_RESET_SECS);
    let refreshed = parse_limits(
        first
            .ok(
                "runtimes/limits",
                json!({"runtime": "codex", "refresh": true}),
            )
            .await,
    );
    assert_eq!(refreshed.windows, account_windows);
    expect_limits_broadcast(&mut first, &mut second, "codex", &account_windows).await;

    let failed = first
        .call(
            "runtimes/limits",
            json!({"runtime": "codex", "refresh": true}),
        )
        .await;
    assert!(failed.is_err(), "failing query must return an error");
    assert_no_limits_broadcast(&mut first, &mut second).await;
    let after_fail = parse_limits(
        second
            .ok("runtimes/limits", json!({"runtime": "codex"}))
            .await,
    );
    assert_eq!(after_fail.windows, account_windows);

    let cleared = parse_limits(
        first
            .ok(
                "runtimes/limits",
                json!({"runtime": "codex", "refresh": true}),
            )
            .await,
    );
    assert!(cleared.windows.is_empty());
    expect_limits_broadcast(&mut first, &mut second, "codex", &[]).await;
    let after_clear = parse_limits(
        second
            .ok("runtimes/limits", json!({"runtime": "codex"}))
            .await,
    );
    assert!(after_clear.windows.is_empty());

    first
        .ok("session/close", json!({"thread_id": session.thread_id}))
        .await;
    daemon.kill().await.unwrap();
    assert_script_followed(&fixture);
}

fn codex_image_turn_start(text: &str, turn_id: &str) -> Vec<Value> {
    vec![
        expect(json!({
            "method": "turn/start",
            "params": {
                "threadId": THREAD,
                "input": [
                    {"type": "image", "url": format!("data:image/png;base64,{TEST_PNG_1X1}")},
                    {"type": "text", "text": text, "text_elements": []},
                ],
            },
        })),
        answer(json!({"turn": {"id": turn_id, "items": [], "status": "inProgress"}})),
    ]
}

fn codex_approval_step(turn_id: &str, request_id: u64) -> Vec<Value> {
    vec![
        notify(
            "item/started",
            json!({
                "threadId": THREAD,
                "turnId": turn_id,
                "item": {
                    "type": "commandExecution",
                    "id": format!("exec-{request_id}"),
                    "command": "/bin/bash -lc \"echo ok\"",
                    "commandActions": [{"type": "unknown", "command": "echo ok"}],
                    "cwd": "/x",
                    "status": "inProgress",
                },
            }),
        ),
        emit(json!({
            "id": request_id,
            "method": "item/commandExecution/requestApproval",
            "params": {
                "threadId": THREAD,
                "turnId": turn_id,
                "itemId": format!("exec-{request_id}"),
                "startedAtMs": 1,
                "command": "/bin/bash -lc \"echo ok\"",
                "commandActions": [{"type": "unknown", "command": "echo ok"}],
                "cwd": "/x",
            },
        })),
    ]
}

fn codex_approval_allow_tail(request_id: u64, turn_end: Value) -> Vec<Value> {
    vec![
        expect(json!({"id": request_id, "result": {"decision": "accept"}})),
        notify(
            "serverRequest/resolved",
            json!({"threadId": THREAD, "requestId": request_id}),
        ),
        turn_end,
    ]
}

fn codex_failed_turn(turn_id: &str, message: &str) -> Value {
    notify(
        "turn/completed",
        json!({
            "threadId": THREAD,
            "turn": {
                "id": turn_id,
                "items": [],
                "status": "failed",
                "error": {
                    "message": message,
                    "codexErrorInfo": "other",
                    "additionalDetails": null,
                    "misalignment": null,
                },
            },
        }),
    )
}

fn codex_unavailable_script(kind: UnavailableRetryKind) -> Vec<Vec<Value>> {
    match kind {
        UnavailableRetryKind::Completed => {
            let mut launch0 = handshake_with_provider("openai");
            launch0.extend(turn_start("go", TURN));
            launch0.push(turn_done(TURN, "completed"));
            vec![launch0, resumed()]
        }
        UnavailableRetryKind::Interrupted => {
            let mut launch0 = handshake_with_provider("openai");
            launch0.extend(turn_start("go", TURN));
            launch0.extend(codex_approval_step(TURN, 7));
            launch0.extend([
                expect(
                    json!({"method": "turn/interrupt", "params": {"threadId": THREAD, "turnId": TURN}}),
                ),
                answer(json!({})),
                turn_done(TURN, "interrupted"),
            ]);
            vec![launch0, resumed()]
        }
        UnavailableRetryKind::RuntimeSwitch => {
            let mut launch0 = handshake_with_provider("openai");
            launch0.extend(turn_start("go", TURN));
            launch0.push(codex_failed_turn(TURN, "boom"));
            vec![launch0, resumed(), resumed()]
        }
    }
}

#[tokio::test]
async fn runtime_manual_retry_codex() {
    for (name, reopen_before_retry) in [("live_image", false), ("reopen_image", true)] {
        let fixture = Fixture::new();
        let mut launch0 = handshake_with_provider("openai");
        launch0.extend(codex_image_turn_start("retry me", "turn-1"));
        launch0.push(codex_failed_turn("turn-1", "temporary failure"));
        let mut retry_steps = codex_image_turn_start("retry me", "turn-2");
        retry_steps.extend(codex_approval_step("turn-2", 7));
        retry_steps.extend(codex_approval_allow_tail(
            7,
            turn_done("turn-2", "completed"),
        ));
        if reopen_before_retry {
            let mut launch1 = resumed();
            launch1.extend(retry_steps);
            fixture.script_for_launch(0, launch0);
            fixture.script_for_launch(1, launch1);
            fixture.script_for_launch(2, resumed());
        } else {
            launch0.extend(retry_steps);
            fixture.script_for_launch(0, launch0);
            fixture.script_for_launch(1, resumed());
        }

        let client = run_manual_retry_image_case(&fixture, name, None, reopen_before_retry).await;
        let starts = turn_starts(&fixture);
        assert_eq!(starts.len(), 2, "{name}: CLI must receive turn/start twice");
        assert_eq!(
            starts[0]["input"], starts[1]["input"],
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
        for (idx, steps) in codex_unavailable_script(kind).into_iter().enumerate() {
            fixture.script_for_launch(idx, steps);
        }
        let client = run_retry_unavailable_case(&fixture, name, "codex", None, kind).await;
        assert!(client.finish().await.success());
        assert_script_followed(&fixture);
    }

    let fixture = Fixture::new();
    let mut steps = handshake_with_provider("openai");
    steps.extend(turn_start("first", "turn-1"));
    steps.extend(codex_approval_step("turn-1", 11));
    steps.extend(codex_approval_allow_tail(
        11,
        codex_failed_turn("turn-1", "fail 1"),
    ));
    steps.extend(turn_start("first", "turn-2"));
    steps.push(codex_failed_turn("turn-2", "fail 2"));
    steps.extend(turn_start("first", "turn-3"));
    steps.push(turn_done("turn-3", "completed"));
    steps.extend(turn_start("wait-1", "turn-4"));
    steps.push(turn_done("turn-4", "completed"));
    steps.extend(turn_start("wait-2", "turn-5"));
    steps.push(turn_done("turn-5", "completed"));
    fixture.script(steps);

    let client = run_retry_waiting_queue_case(&fixture, None).await;
    let sent_texts: Vec<String> = turn_starts(&fixture)
        .into_iter()
        .map(|params| params["input"][0]["text"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(sent_texts, ["first", "first", "first", "wait-1", "wait-2"]);
    assert!(client.finish().await.success());
    assert_script_followed(&fixture);
}
