use std::time::{Duration, SystemTime};

use reqwest::header::{HeaderMap, HeaderValue};

use super::*;
use crate::{
    ErrorKind, TerminalRejection,
    error::{classify, retry_after},
};

#[tokio::test]
async fn http_errors_use_status_and_type_without_retrying() {
    let cases = [
        (401, "invalid_request_error", ErrorKind::Auth),
        (403, "invalid_request_error", ErrorKind::Auth),
        (429, "invalid_request_error", ErrorKind::RateLimit),
        (413, "invalid_request_error", ErrorKind::ContextOverflow),
        (529, "api_error", ErrorKind::Overloaded),
        (503, "api_error", ErrorKind::Overloaded),
        (500, "api_error", ErrorKind::TransientNetwork),
        (408, "unknown", ErrorKind::TransientNetwork),
        (400, "context_length_exceeded", ErrorKind::ContextOverflow),
        (400, "invalid_request_error", ErrorKind::InvalidRequest),
    ];
    for (status, kind, expected) in cases {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .respond_with(
                ResponseTemplate::new(status)
                    .insert_header("retry-after", "2")
                    .insert_header("retry-after-ms", "1250")
                    .set_body_json(json!({"error":{"type":kind,"message":"fixture failure"}})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let error = provider(&server.uri())
            .stream(request(), CancellationToken::new())
            .await
            .err()
            .unwrap();
        assert_eq!(error.kind, expected);
        assert_eq!(error.retry_after, Some(Duration::from_millis(1250)));
    }
}

#[tokio::test]
async fn http_error_messages_handle_empty_malformed_and_string_bodies() {
    for (body, message) in [
        ("", "HTTP 502"),
        ("<html>bad gateway</html>", "HTTP 502"),
        ("{}", "HTTP 502"),
        (r#"{"error":{"type":"api_error"}}"#, "HTTP 502"),
        (r#"{"error":{"message":null}}"#, "HTTP 502"),
        (r#"{"error":{"message":17}}"#, "HTTP 502"),
        (r#"{"error":{"message":" \n\t"}}"#, "HTTP 502"),
        (r#"{"error":""}"#, "HTTP 502"),
        (r#"{"error":"fixture failure"}"#, "fixture failure"),
        (r#"{"message":"top level failure"}"#, "top level failure"),
    ] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(502).set_body_raw(body, "application/json"))
            .expect(1)
            .mount(&server)
            .await;
        let error = provider(&server.uri())
            .stream(request(), CancellationToken::new())
            .await
            .err()
            .unwrap();
        assert_eq!(error.message, message);
        assert_eq!(error.kind, ErrorKind::TransientNetwork);
    }
}

#[test]
fn structured_stream_errors_and_narrow_overflow_exception() {
    for (kind, expected) in [
        ("authentication_error", ErrorKind::Auth),
        ("permission_error", ErrorKind::Auth),
        ("rate_limit_error", ErrorKind::RateLimit),
        ("overloaded_error", ErrorKind::Overloaded),
        ("request_too_large", ErrorKind::ContextOverflow),
        ("request_too_large_error", ErrorKind::ContextOverflow),
        ("context_window_exceeded", ErrorKind::ContextOverflow),
        ("api_error", ErrorKind::TransientNetwork),
        ("invalid_request_error", ErrorKind::InvalidRequest),
    ] {
        assert_eq!(
            classify(
                None,
                &json!({"type":kind,"message":"prompt is too long"}),
                None
            )
            .kind,
            expected
        );
    }
    for message in ["Prompt is too long: fixture limits", "PROMPT TOO LONG"] {
        let body = json!({"error":{"type":"invalid_request_error","message":message}});
        assert_eq!(
            classify(Some(400), &body, None).kind,
            ErrorKind::ContextOverflow
        );
        assert_eq!(
            classify(Some(422), &body, None).kind,
            ErrorKind::InvalidRequest
        );
    }
    assert_eq!(
        classify(
            Some(400),
            &json!({"error":{"type":"unknown","message":"prompt is too long"}}),
            None
        )
        .kind,
        ErrorKind::InvalidRequest
    );
    assert_eq!(classify(Some(400), &json!({"error":{"type":"invalid_request_error","message":"rate limit auth overloaded timeout"}}), None).kind, ErrorKind::InvalidRequest);
}

#[test]
fn ambiguous_request_requires_a_bounded_structured_gateway_error() {
    let wrapped = json!({"type":"upstream_error", "code":"upstream_400", "param":"", "message":"400 · Request contains an invalid argument."});
    for message in [
        "Request contains an invalid argument",
        "request contains an invalid argument.",
        "400: Request contains an invalid argument.",
        "400 · Request contains an invalid argument.",
    ] {
        for param in [json!(""), Value::Null] {
            let mut error = wrapped.clone();
            error["param"] = param;
            error["message"] = json!(message);
            for status in [Some(400), None] {
                assert_eq!(
                    classify(status, &error, None).kind,
                    ErrorKind::AmbiguousRequest
                );
                assert_eq!(
                    classify(status, &json!({"error":error}), None).kind,
                    ErrorKind::AmbiguousRequest
                );
            }
        }
    }
    for (field, value) in [
        ("type", json!("invalid_request_error")),
        ("code", json!("invalid_argument")),
        ("param", json!("tools")),
        ("param", json!(" ")),
        ("param", json!(false)),
        ("message", json!("invalid argument")),
        (
            "message",
            json!("Request contains an invalid argument: tools"),
        ),
        ("message", json!("invalid schema")),
        (
            "message",
            json!("Request contains an invalid argument. signature mismatch"),
        ),
        (
            "message",
            json!("Request contains an invalid argument. insufficient_quota"),
        ),
        ("extra", json!("x".repeat(16_384))),
    ] {
        let mut error = wrapped.clone();
        error[field] = value;
        assert_eq!(
            classify(Some(400), &error, None).kind,
            ErrorKind::InvalidRequest,
            "{field}"
        );
    }
    let mut missing = wrapped.clone();
    missing.as_object_mut().unwrap().remove("param");
    assert_eq!(
        classify(Some(400), &missing, None).kind,
        ErrorKind::InvalidRequest
    );
    for body in [
        json!({"error":wrapped.to_string()}),
        json!({"message":wrapped.to_string()}),
        Value::Null,
    ] {
        assert_eq!(
            classify(Some(400), &body, None).kind,
            ErrorKind::InvalidRequest
        );
    }
    assert_eq!(classify(Some(401), &wrapped, None).kind, ErrorKind::Auth);
    assert_ne!(
        classify(Some(422), &wrapped, None).kind,
        ErrorKind::AmbiguousRequest
    );
}

#[test]
fn retry_after_seconds_milliseconds_dates_and_invalid_headers() {
    let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    for (milliseconds, seconds, expected) in [
        (Some("1250"), Some("9"), Some(Duration::from_millis(1250))),
        (None, Some("1.5"), Some(Duration::from_millis(1500))),
        (Some("invalid"), Some("2"), Some(Duration::from_secs(2))),
        (Some("-1"), Some("NaN"), None),
        (None, Some("inf"), None),
        (None, None, None),
    ] {
        let mut headers = HeaderMap::new();
        if let Some(value) = milliseconds {
            headers.insert("retry-after-ms", HeaderValue::from_str(value).unwrap());
        }
        if let Some(value) = seconds {
            headers.insert("retry-after", HeaderValue::from_str(value).unwrap());
        }
        assert_eq!(retry_after(&headers, now), expected);
    }
    for (date, expected) in [
        (now + Duration::from_secs(10), Duration::from_secs(10)),
        (now - Duration::from_secs(10), Duration::ZERO),
    ] {
        let mut headers = HeaderMap::new();
        headers.insert(
            "retry-after",
            HeaderValue::from_str(&httpdate::fmt_http_date(date)).unwrap(),
        );
        assert_eq!(retry_after(&headers, now), Some(expected));
    }
}

#[test]
fn terminal_spend_and_budget_limits_ignore_retry_after_even_on_429() {
    let cases = [
        (
            Some(402),
            json!({"error":{"type":"invalid_request_error","message":"Payment required"}}),
            TerminalRejection::Billing,
        ),
        (
            Some(429),
            json!({"error":{"type":"rate_limit_error","message":"Key limit exceeded"}}),
            TerminalRejection::UsageLimit,
        ),
        (
            Some(429),
            json!({"error":{"type":"rate_limit_error","message":"API key spending limit reached"}}),
            TerminalRejection::UsageLimit,
        ),
        (
            Some(429),
            json!({"error":{"type":"rate_limit_error","code":"key_limit_exceeded","message":"limit hit"}}),
            TerminalRejection::UsageLimit,
        ),
        (
            Some(429),
            json!({"error":{"type":"rate_limit_error","message":"Project spend limit exceeded"}}),
            TerminalRejection::UsageLimit,
        ),
        (
            Some(429),
            json!({"error":{"type":"rate_limit_error","message":"Project limit exceeded for proj_123"}}),
            TerminalRejection::UsageLimit,
        ),
        (
            Some(429),
            json!({"error":{"type":"rate_limit_error","message":"Your organization has reached its monthly spend limit."}}),
            TerminalRejection::UsageLimit,
        ),
        (
            Some(429),
            json!({"error":{"type":"rate_limit_error","message":"Org spend limit exceeded"}}),
            TerminalRejection::UsageLimit,
        ),
        (
            Some(429),
            json!({"error":{"type":"rate_limit_error","message":"Organization limit exceeded"}}),
            TerminalRejection::UsageLimit,
        ),
        (
            Some(429),
            json!({"error":{"type":"rate_limit_error","code":"budget_exceeded","message":"Budget exceeded"}}),
            TerminalRejection::UsageLimit,
        ),
        (
            Some(429),
            json!({"error":{"type":"rate_limit_error","message":"You have reached your specified API usage limits."}}),
            TerminalRejection::UsageLimit,
        ),
        (
            Some(429),
            json!({"error":{"type":"rate_limit_error","message":"Your credit balance is too low to access the API."}}),
            TerminalRejection::Billing,
        ),
        (
            Some(429),
            json!({"error":{"type":"rate_limit_error","message":"You exceeded your current quota, please check your plan."}}),
            TerminalRejection::Billing,
        ),
        (
            Some(429),
            json!({"error":{"type":"rate_limit_error","code":"insufficient_quota","message":"quota depleted"}}),
            TerminalRejection::Billing,
        ),
        (
            Some(429),
            json!({"error":{"type":"rate_limit_error","message":"Insufficient balance in account"}}),
            TerminalRejection::Billing,
        ),
        (
            Some(429),
            json!({"error":{"type":"rate_limit_error","message":"Available balance is zero"}}),
            TerminalRejection::Billing,
        ),
        (
            Some(429),
            json!({"error":{"type":"rate_limit_error","message":"Billing is not active"}}),
            TerminalRejection::Billing,
        ),
        (
            Some(429),
            json!({"error":{"type":"rate_limit_error","message":"Hard limit has been reached for this account"}}),
            TerminalRejection::UsageLimit,
        ),
        (
            Some(429),
            json!({"error":{"type":"rate_limit_error","message":"API key has exceeded its monthly budget"}}),
            TerminalRejection::UsageLimit,
        ),
    ];
    for (status, body, expected_rejection) in cases {
        let error = classify(status, &body, Some(Duration::from_secs(1)));
        assert_eq!(error.kind, ErrorKind::InvalidRequest, "{body}");
        assert_eq!(error.retry_after, None, "{body}");
        assert_eq!(error.terminal_rejection, Some(expected_rejection), "{body}");
    }
}

#[test]
fn content_policy_and_safety_refusals_are_terminal_and_clear_retry_after() {
    let cases = [
        json!({"error":{"type":"invalid_request_error","code":"content_policy_violation","message":"Your request was rejected as a result of our safety system."}}),
        json!({"error":{"type":"invalid_request_error","code":"invalid_prompt","message":"Your prompt was flagged as potentially violating our usage policy."}}),
        json!({"error":{"type":"invalid_request_error","code":"content_filter","message":"The response was filtered due to the prompt triggering Azure OpenAI's content management policy."}}),
        json!({"error":{"message":"Output blocked by content filtering policy"}}),
        json!({"error":{"message":"Request violates our usage policies"}}),
        json!({"error":{"message":"Blocked by content filter"}}),
        json!({"error":{"message":"Flagged by moderation filter"}}),
        json!({"error":{"code":"content_policy_rejected","message":"model refused this request (safety filter: high)"}}),
    ];
    for body in cases {
        for status in [Some(400), Some(429)] {
            let error = classify(status, &body, Some(Duration::from_secs(5)));
            assert_eq!(error.kind, ErrorKind::InvalidRequest, "{status:?} {body}");
            assert_eq!(error.retry_after, None, "{status:?} {body}");
        }
    }
}

#[test]
fn transient_rate_limits_preserve_rate_limit_kind_and_retry_after() {
    let cases = [
        "Rate limit reached for gpt-4o in organization org-123 on requests per min (RPM): Limit 500, Used 500, Requested 1.",
        "Rate limit reached for default-gpt-4o in project proj_123 on tokens per min (TPM).",
        "Rate limit reached for omni-moderation-latest on requests per min (RPM).",
        "This request would exceed your organization's rate limit of 40,000 input tokens per minute.",
        "Too many requests. Please try again later.",
        "Concurrency limit exceeded for this API key.",
        "Hard limit of 60 requests per minute",
        "Hard limit reached: 100000 tokens per minute",
        "Hard limit of 60 requests per 60 seconds",
        "Hard limit of 5000 tokens per 5 minutes",
    ];
    let delay = Some(Duration::from_secs(3));
    for message in cases {
        let body = json!({"error":{"type":"rate_limit_error","message":message}});
        let error = classify(Some(429), &body, delay);
        assert_eq!(error.kind, ErrorKind::RateLimit, "{message}");
        assert_eq!(error.retry_after, delay, "{message}");
        assert_eq!(error.terminal_rejection, None, "{message}");
    }
}

#[tokio::test]
async fn http_429_spend_limit_with_retry_after_header_clears_retry_after() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(
            ResponseTemplate::new(429)
                .insert_header("retry-after", "1")
                .set_body_json(json!({
                    "error": {
                        "type": "rate_limit_error",
                        "message": "Your organization has reached its monthly spend limit."
                    }
                })),
        )
        .expect(1)
        .mount(&server)
        .await;
    let error = provider(&server.uri())
        .stream(request(), CancellationToken::new())
        .await
        .err()
        .unwrap();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert_eq!(error.retry_after, None);
    assert_eq!(
        error.terminal_rejection,
        Some(TerminalRejection::UsageLimit)
    );
}

#[test]
fn time_window_key_limits_and_safety_system_overload_are_not_misclassified_as_terminal() {
    let delay = Some(Duration::from_secs(4));
    let key_rpm = classify(
        Some(429),
        &json!({"error":{"type":"rate_limit_error","message":"API key limit: 60 requests per minute"}}),
        delay,
    );
    assert_eq!(key_rpm.kind, ErrorKind::RateLimit);
    assert_eq!(key_rpm.retry_after, delay);
    assert_eq!(key_rpm.terminal_rejection, None);

    let safety_overload = classify(
        Some(503),
        &json!({"error":{"type":"overloaded_error","message":"safety system temporarily overloaded"}}),
        delay,
    );
    assert_eq!(safety_overload.kind, ErrorKind::Overloaded);
    assert_eq!(safety_overload.retry_after, delay);
    assert_eq!(safety_overload.terminal_rejection, None);

    let policy_with_image_msg = classify(
        Some(400),
        &json!({"error":{"type":"invalid_request_error","code":"content_policy_violation","param":"messages","message":"Invalid image"}}),
        delay,
    );
    assert_eq!(policy_with_image_msg.kind, ErrorKind::InvalidRequest);
    assert_eq!(policy_with_image_msg.retry_after, None);
    assert_eq!(
        policy_with_image_msg.terminal_rejection,
        Some(TerminalRejection::ContentPolicy)
    );
    assert_eq!(
        policy_with_image_msg.code.as_deref(),
        Some("content_policy_violation")
    );
    assert_eq!(policy_with_image_msg.param.as_deref(), Some("messages"));
}

#[tokio::test]
async fn plain_text_non_json_error_body_preserves_bounded_text_for_terminal_classification() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(
            ResponseTemplate::new(429)
                .insert_header("retry-after", "5")
                .set_body_raw("Project spend limit exceeded", "text/plain"),
        )
        .expect(1)
        .mount(&server)
        .await;
    let error = provider(&server.uri())
        .stream(request(), CancellationToken::new())
        .await
        .err()
        .unwrap();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert_eq!(error.retry_after, None);
    assert_eq!(
        error.terminal_rejection,
        Some(TerminalRejection::UsageLimit)
    );
    assert_eq!(error.message, "Project spend limit exceeded");
}
