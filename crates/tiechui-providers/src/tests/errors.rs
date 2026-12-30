use std::time::{Duration, SystemTime};

use reqwest::header::{HeaderMap, HeaderValue};

use super::*;
use crate::{
    ErrorKind, TerminalRejection,
    error::{RetryHeaders, classify, retry_after, retry_headers},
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
                RetryHeaders::default()
            )
            .kind,
            expected
        );
    }
    for message in ["Prompt is too long: fixture limits", "PROMPT TOO LONG"] {
        let body = json!({"error":{"type":"invalid_request_error","message":message}});
        assert_eq!(
            classify(Some(400), &body, RetryHeaders::default()).kind,
            ErrorKind::ContextOverflow
        );
        assert_eq!(
            classify(Some(422), &body, RetryHeaders::default()).kind,
            ErrorKind::InvalidRequest
        );
    }
    assert_eq!(
        classify(
            Some(400),
            &json!({"error":{"type":"unknown","message":"prompt is too long"}}),
            RetryHeaders::default()
        )
        .kind,
        ErrorKind::InvalidRequest
    );
    assert_eq!(classify(Some(400), &json!({"error":{"type":"invalid_request_error","message":"rate limit auth overloaded timeout"}}), RetryHeaders::default()).kind, ErrorKind::InvalidRequest);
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
                    classify(status, &error, RetryHeaders::default()).kind,
                    ErrorKind::AmbiguousRequest
                );
                assert_eq!(
                    classify(status, &json!({"error":error}), RetryHeaders::default()).kind,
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
            classify(Some(400), &error, RetryHeaders::default()).kind,
            ErrorKind::InvalidRequest,
            "{field}"
        );
    }
    let mut missing = wrapped.clone();
    missing.as_object_mut().unwrap().remove("param");
    assert_eq!(
        classify(Some(400), &missing, RetryHeaders::default()).kind,
        ErrorKind::InvalidRequest
    );
    for body in [
        json!({"error":wrapped.to_string()}),
        json!({"message":wrapped.to_string()}),
        Value::Null,
    ] {
        assert_eq!(
            classify(Some(400), &body, RetryHeaders::default()).kind,
            ErrorKind::InvalidRequest
        );
    }
    assert_eq!(
        classify(Some(401), &wrapped, RetryHeaders::default()).kind,
        ErrorKind::Auth
    );
    assert_ne!(
        classify(Some(422), &wrapped, RetryHeaders::default()).kind,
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
        let error = classify(
            status,
            &body,
            RetryHeaders::with_retry_after(Some(Duration::from_secs(1))),
        );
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
            let error = classify(
                status,
                &body,
                RetryHeaders::with_retry_after(Some(Duration::from_secs(5))),
            );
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
        let error = classify(Some(429), &body, RetryHeaders::with_retry_after(delay));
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
        RetryHeaders::with_retry_after(delay),
    );
    assert_eq!(key_rpm.kind, ErrorKind::RateLimit);
    assert_eq!(key_rpm.retry_after, delay);
    assert_eq!(key_rpm.terminal_rejection, None);

    let safety_overload = classify(
        Some(503),
        &json!({"error":{"type":"overloaded_error","message":"safety system temporarily overloaded"}}),
        RetryHeaders::with_retry_after(delay),
    );
    assert_eq!(safety_overload.kind, ErrorKind::Overloaded);
    assert_eq!(safety_overload.retry_after, delay);
    assert_eq!(safety_overload.terminal_rejection, None);

    let policy_with_image_msg = classify(
        Some(400),
        &json!({"error":{"type":"invalid_request_error","code":"content_policy_violation","param":"messages","message":"Invalid image"}}),
        RetryHeaders::with_retry_after(delay),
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

#[tokio::test]
async fn x_should_retry_header_propagates_across_http_sse_and_models() {
    for (header_value, expected) in [
        (Some("false"), Some(false)),
        (Some(" FALSE "), Some(false)),
        (Some("true"), Some(true)),
        (Some(" True "), Some(true)),
        (Some("maybe"), None),
        (Some(""), None),
        (None, None),
    ] {
        let server = MockServer::start().await;
        let mut response = ResponseTemplate::new(503)
            .set_body_json(json!({"error":{"type":"overloaded_error","message":"busy"}}));
        if let Some(value) = header_value {
            response = response.insert_header("x-should-retry", value);
        }
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .respond_with(response)
            .expect(1)
            .mount(&server)
            .await;
        let error = provider(&server.uri())
            .stream(request(), CancellationToken::new())
            .await
            .err()
            .unwrap();
        assert_eq!(error.kind, ErrorKind::Overloaded, "{header_value:?}");
        assert_eq!(error.should_retry, expected, "{header_value:?}");
    }

    let sse_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("x-should-retry", "false")
                .set_body_raw(ERROR, "text/event-stream"),
        )
        .expect(1)
        .mount(&sse_server)
        .await;
    let events = collect(&sse_server.uri(), request()).await;
    let sse_err = events.last().unwrap().as_ref().unwrap_err();
    assert_eq!(sse_err.should_retry, Some(false));

    let list_server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(
            ResponseTemplate::new(503)
                .insert_header("x-should-retry", "false")
                .set_body_json(json!({"error":{"type":"overloaded_error","message":"busy"}})),
        )
        .expect(1)
        .mount(&list_server)
        .await;
    let mut cfg = config(&list_server.uri());
    cfg.api_key = Some(tiechui_config::ApiKey("fixture-key".into()));
    let list_err = crate::list_models(&cfg, &Default::default(), &CancellationToken::new())
        .await
        .unwrap_err();
    assert_eq!(list_err.kind, ErrorKind::Overloaded);
    assert_eq!(list_err.should_retry, Some(false));
}

fn single_header(name: &'static str, value: &str) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(name, HeaderValue::from_str(value).unwrap());
    headers
}

#[test]
fn rate_limit_reset_headers_support_all_names_and_duration_formats() {
    // 2023-11-14T22:13:20Z
    let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    let http_future = httpdate::fmt_http_date(now + Duration::from_secs(15));
    let http_past = httpdate::fmt_http_date(now - Duration::from_secs(10));

    let cases: &[(&'static str, &str, Option<Duration>)] = &[
        (
            "x-ratelimit-reset-ms",
            "1250",
            Some(Duration::from_millis(1250)),
        ),
        ("x-ratelimit-reset-ms", " 0 ", Some(Duration::ZERO)),
        ("x-ratelimit-reset-ms", "-1", None),
        ("x-ratelimit-reset", "30", Some(Duration::from_secs(30))),
        (
            "x-ratelimit-reset",
            "1.5",
            Some(Duration::from_millis(1500)),
        ),
        (
            "x-ratelimit-reset",
            "1700000010",
            Some(Duration::from_secs(10)),
        ),
        (
            "x-ratelimit-reset",
            "1700000010.5",
            Some(Duration::from_millis(10_500)),
        ),
        ("x-ratelimit-reset", "1699999990", Some(Duration::ZERO)),
        (
            "x-ratelimit-reset",
            "1700000010500",
            Some(Duration::from_millis(10_500)),
        ),
        ("x-ratelimit-reset", "1699999990000", Some(Duration::ZERO)),
        (
            "x-ratelimit-reset-requests",
            "1s",
            Some(Duration::from_secs(1)),
        ),
        (
            "x-ratelimit-reset-requests",
            "6m0s",
            Some(Duration::from_secs(360)),
        ),
        (
            "x-ratelimit-reset-tokens",
            "500ms",
            Some(Duration::from_millis(500)),
        ),
        (
            "x-ratelimit-reset-tokens",
            "1m 30s",
            Some(Duration::from_secs(90)),
        ),
        (
            "x-ratelimit-reset-input-tokens",
            "1h2m3.5s",
            Some(Duration::from_millis(3_723_500)),
        ),
        (
            "x-ratelimit-reset-requests",
            "2M30S",
            Some(Duration::from_secs(150)),
        ),
        (
            "anthropic-ratelimit-requests-reset",
            "2023-11-14T22:13:30Z",
            Some(Duration::from_secs(10)),
        ),
        (
            "anthropic-ratelimit-tokens-reset",
            "2023-11-14T22:13:20.250Z",
            Some(Duration::from_millis(250)),
        ),
        (
            "anthropic-ratelimit-unified-reset",
            "2023-11-15T06:13:35+08:00",
            Some(Duration::from_secs(15)),
        ),
        (
            "openai-ratelimit-requests-reset",
            "2023-11-14T17:13:25-05:00",
            Some(Duration::from_secs(5)),
        ),
        (
            "anthropic-ratelimit-requests-reset",
            "2023-11-14T22:13:10Z",
            Some(Duration::ZERO),
        ),
        (
            "x-ratelimit-reset",
            &http_future,
            Some(Duration::from_secs(15)),
        ),
        ("x-ratelimit-reset", &http_past, Some(Duration::ZERO)),
        ("x-ratelimit-reset-requests", "-1", None),
        ("x-ratelimit-reset-requests", "NaN", None),
        ("x-ratelimit-reset-requests", "inf", None),
        ("x-ratelimit-reset-requests", "1m 2x", None),
        ("x-ratelimit-reset-requests", "2023-13-40T00:00:00Z", None),
        ("x-ratelimit-remaining-requests", "10", None),
        ("x-ratelimit-limit-tokens", "10000", None),
    ];
    for &(name, value, expected) in cases {
        let parsed = retry_headers(&single_header(name, value), now);
        assert_eq!(parsed.rate_limit_reset, expected, "{name}: {value}");
    }

    let mut preferred = HeaderMap::new();
    preferred.insert("x-ratelimit-reset-ms", HeaderValue::from_static("750"));
    preferred.insert("x-ratelimit-reset-requests", HeaderValue::from_static("9s"));
    assert_eq!(
        retry_headers(&preferred, now).rate_limit_reset,
        Some(Duration::from_millis(750))
    );

    let mut fallback = HeaderMap::new();
    fallback.insert("x-ratelimit-reset-ms", HeaderValue::from_static("invalid"));
    fallback.insert("x-ratelimit-reset-requests", HeaderValue::from_static("4s"));
    assert_eq!(
        retry_headers(&fallback, now).rate_limit_reset,
        Some(Duration::from_secs(4))
    );

    assert_eq!(
        retry_after(&single_header("retry-after", "2023-11-14T22:13:30Z"), now),
        Some(Duration::from_secs(10))
    );
}

#[tokio::test]
async fn rate_limit_reset_headers_apply_only_to_rate_limit_errors() {
    for (status, err_type, header_name, header_value, expected_kind, expected_delay) in [
        (
            429,
            "rate_limit_error",
            "x-ratelimit-reset-requests",
            "1s",
            ErrorKind::RateLimit,
            Some(Duration::from_secs(1)),
        ),
        (
            429,
            "rate_limit_error",
            "anthropic-ratelimit-tokens-reset",
            "2m30s",
            ErrorKind::RateLimit,
            Some(Duration::from_secs(150)),
        ),
        (
            429,
            "rate_limit_error",
            "x-ratelimit-reset-ms",
            "750",
            ErrorKind::RateLimit,
            Some(Duration::from_millis(750)),
        ),
        (
            503,
            "overloaded_error",
            "x-ratelimit-reset-requests",
            "5s",
            ErrorKind::Overloaded,
            None,
        ),
        (
            500,
            "api_error",
            "x-ratelimit-reset-requests",
            "5s",
            ErrorKind::TransientNetwork,
            None,
        ),
        (
            400,
            "invalid_request_error",
            "x-ratelimit-reset-requests",
            "5s",
            ErrorKind::InvalidRequest,
            None,
        ),
    ] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .respond_with(
                ResponseTemplate::new(status)
                    .insert_header(header_name, header_value)
                    .set_body_json(json!({"error":{"type":err_type,"message":"fixture"}})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let error = provider(&server.uri())
            .stream(request(), CancellationToken::new())
            .await
            .err()
            .unwrap();
        assert_eq!(error.kind, expected_kind, "{status} {header_name}");
        assert_eq!(error.retry_after, expected_delay, "{status} {header_name}");
    }

    let sse_server = MockServer::start().await;
    let sse_rate_limit = concat!(
        "event: error\n",
        "data: {\"type\":\"error\",\"error\":{\"type\":\"rate_limit_error\",\"message\":\"slow down\"}}\n\n"
    );
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("x-ratelimit-reset-requests", "4s")
                .set_body_raw(sse_rate_limit, "text/event-stream"),
        )
        .expect(1)
        .mount(&sse_server)
        .await;
    let events = collect(&sse_server.uri(), request()).await;
    let sse_err = events.last().unwrap().as_ref().unwrap_err();
    assert_eq!(sse_err.kind, ErrorKind::RateLimit);
    assert_eq!(sse_err.retry_after, Some(Duration::from_secs(4)));
}

#[test]
fn error_body_retry_hints_parse_phrases_and_google_retry_delay() {
    let cases: &[(&str, Option<Duration>)] = &[
        ("Please try again in 1m 30s.", Some(Duration::from_secs(90))),
        (
            "Rate limit reached. Retry after 2m5.5s",
            Some(Duration::from_millis(125_500)),
        ),
        (
            "Please retry in 1 min 15 secs",
            Some(Duration::from_secs(75)),
        ),
        (
            "Try again in 2 minutes 10 seconds",
            Some(Duration::from_secs(130)),
        ),
        (
            "Please try again in 500ms.",
            Some(Duration::from_millis(500)),
        ),
        (
            "Retry after 250 milliseconds",
            Some(Duration::from_millis(250)),
        ),
        (
            "Please retry in 12.5 seconds",
            Some(Duration::from_millis(12_500)),
        ),
        ("Try again after 2m", Some(Duration::from_secs(120))),
        (
            "You may retry in a moment; please try again in 8s.",
            Some(Duration::from_secs(8)),
        ),
        ("限流了，retry in 10s。", Some(Duration::from_secs(10))),
        (
            r#"Upstream error: {"retryDelay": "15.5s"}"#,
            Some(Duration::from_millis(15_500)),
        ),
        (
            r#"Upstream error: {"retryDelay":"500ms"}"#,
            Some(Duration::from_millis(500)),
        ),
        ("noretry in 5s", None),
        ("retry in 5 months", None),
        ("retry in 5 steps", None),
        ("Please try again later", None),
    ];
    for &(message, expected) in cases {
        let body = json!({"error": {"type": "rate_limit_error", "message": message}});
        let err = classify(Some(429), &body, RetryHeaders::default());
        assert_eq!(err.kind, ErrorKind::RateLimit, "{message}");
        assert_eq!(err.retry_after, expected, "{message}");
    }

    let structured_google = json!({
        "error": {
            "message": "Resource has been exhausted",
            "details": [{
                "@type": "type.googleapis.com/google.rpc.RetryInfo",
                "retryDelay": "18.5s"
            }]
        }
    });
    assert_eq!(
        classify(Some(429), &structured_google, RetryHeaders::default()).retry_after,
        Some(Duration::from_millis(18_500))
    );

    let plain_text = Value::String("Too many requests. Please retry in 1m 10s".into());
    assert_eq!(
        classify(Some(429), &plain_text, RetryHeaders::default()).retry_after,
        Some(Duration::from_secs(70))
    );
}

#[tokio::test]
async fn retry_after_priority_prefers_explicit_header_then_body_then_rate_limit_reset() {
    let cases = [
        (
            vec![
                ("retry-after-ms", "1500"),
                ("retry-after", "4"),
                ("x-ratelimit-reset-requests", "2s"),
            ],
            "Please retry in 1m 5s",
            ErrorKind::RateLimit,
            Some(Duration::from_millis(1500)),
        ),
        (
            vec![("retry-after", "4"), ("x-ratelimit-reset-requests", "2s")],
            "Please retry in 1m 5s",
            ErrorKind::RateLimit,
            Some(Duration::from_secs(4)),
        ),
        (
            vec![("x-ratelimit-reset-requests", "2s")],
            "Please retry in 1m 5s",
            ErrorKind::RateLimit,
            Some(Duration::from_secs(65)),
        ),
        (
            vec![("x-ratelimit-reset-requests", "2s")],
            r#"Upstream 429: {"retryDelay": "12.5s"}"#,
            ErrorKind::RateLimit,
            Some(Duration::from_millis(12_500)),
        ),
        (
            vec![("x-ratelimit-reset-requests", "2s")],
            "Too many requests",
            ErrorKind::RateLimit,
            Some(Duration::from_secs(2)),
        ),
        (
            vec![("retry-after", "4"), ("x-ratelimit-reset-requests", "2s")],
            "Project spend limit exceeded. Please retry in 10s",
            ErrorKind::InvalidRequest,
            None,
        ),
    ];

    for (headers, message, expected_kind, expected_delay) in cases {
        let server = MockServer::start().await;
        let mut response = ResponseTemplate::new(429)
            .set_body_json(json!({"error": {"type": "rate_limit_error", "message": message}}));
        for (name, value) in &headers {
            response = response.insert_header(*name, *value);
        }
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .respond_with(response)
            .expect(1)
            .mount(&server)
            .await;
        let error = provider(&server.uri())
            .stream(request(), CancellationToken::new())
            .await
            .err()
            .unwrap();
        assert_eq!(error.kind, expected_kind, "{message}");
        assert_eq!(error.retry_after, expected_delay, "{message}");
    }
}
