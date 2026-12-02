use std::fmt;
use std::time::{Duration, SystemTime};

use reqwest::header::HeaderMap;
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorKind {
    Auth,
    RateLimit,
    ContextOverflow,
    Overloaded,
    TransientNetwork,
    /// An ambiguous request rejection eligible for one bounded recovery attempt.
    AmbiguousRequest,
    InvalidRequest,
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderError {
    pub kind: ErrorKind,
    pub message: String,
    pub retry_after: Option<Duration>,
}

impl ProviderError {
    pub(crate) fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: tiechui_config::redact_proxy_secrets(&message.into()),
            retry_after: None,
        }
    }

    pub(crate) fn cancelled() -> Self {
        Self::new(ErrorKind::Cancelled, "request cancelled")
    }

    pub(crate) fn transport(error: reqwest::Error) -> Self {
        Self::new(ErrorKind::TransientNetwork, error.without_url().to_string())
    }

    pub(crate) fn stream(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::TransientNetwork, message)
    }
}

impl fmt::Display for ProviderError {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(output, "{:?}: {}", self.kind, self.message)
    }
}

impl std::error::Error for ProviderError {}

const TERMINAL_LIMIT_PATTERNS: &[&str] = &[
    "gousagelimiterror",
    "freeusagelimiterror",
    "available balance",
    "insufficient_quota",
    "out of budget",
    "quota exceeded",
    "billing",
    "subscription_sharing_usage_limit_exceeded",
    "subscription_sharing_workplace_individual_usage_limit_exceeded",
    "spend limit",
    "spending limit",
    "spend_limit",
    "spending_limit",
    "spend cap",
    "spending cap",
    "spend budget",
    "spending budget",
    "monthly spend",
    "monthly limit",
    "monthly budget",
    "daily budget",
    "hard limit",
    "hard_limit",
    "budget exceeded",
    "budget_exceeded",
    "budget limit",
    "budget reached",
    "over budget",
    "exceeded budget",
    "exceeded its budget",
    "exceeded your budget",
    "exceeded the budget",
    "max_budget",
    "max budget",
    "key limit exceeded",
    "key limit reached",
    "key_limit_exceeded",
    "api key limit",
    "key budget",
    "project limit exceeded",
    "project limit reached",
    "project_limit_exceeded",
    "project budget",
    "organization limit exceeded",
    "organization limit reached",
    "organization_limit_exceeded",
    "organization budget",
    "org limit exceeded",
    "org limit reached",
    "org_limit_exceeded",
    "org budget",
    "workspace limit exceeded",
    "workspace limit reached",
    "workspace_limit_exceeded",
    "workspace budget",
    "usage limit exceeded",
    "usage limit reached",
    "usage_limit_exceeded",
    "usage_limit_reached",
    "usage limit has been",
    "api usage limit",
    "monthly usage limit",
    "daily usage limit",
    "credit balance is too low",
    "insufficient balance",
    "insufficient credits",
    "insufficient_credits",
    "credits exhausted",
    "credits_exhausted",
    "out of credits",
    "credit limit",
    "exceeded your current quota",
    "quota_exceeded",
    "package quota has reached",
    "plan limit reached",
];

const CONTENT_POLICY_CODES: &[&str] = &[
    "invalid_prompt",
    "content_policy_violation",
    "content_policy_rejected",
    "content_filter",
    "content_error",
    "moderation_blocked",
    "safety_violation",
    "responsibleaipolicyviolation",
    "data_inspection_failed",
];

const CONTENT_POLICY_PATTERNS: &[&str] = &[
    "content policy",
    "content_policy",
    "content_filter",
    "content filter",
    "content management policy",
    "responsibleaipolicyviolation",
    "safety system",
    "safety policy",
    "safety_policy",
    "safety filter",
    "safety_filter",
    "safety violation",
    "safety_violation",
    "safety refusal",
    "safety_refusal",
    "safety guidelines",
    "safety check",
    "usage policy",
    "usage policies",
    "acceptable use policy",
    "flagged as potentially violating",
    "blocked by safety",
    "blocked by policy",
    "blocked by moderation",
    "rejected by moderation",
    "flagged by moderation",
    "moderation policy",
    "moderation filter",
    "moderation_blocked",
    "content moderation",
    "input moderation",
    "output moderation",
    "prohibited_content",
    "prohibited content",
    "harmful content",
    "inappropriate content",
    "sensitive content",
    "stop_reason: refusal",
    "data_inspection_failed",
];

pub(crate) fn classify(
    status: Option<u16>,
    body: &Value,
    retry_after: Option<Duration>,
) -> ProviderError {
    let error = body.get("error").unwrap_or(body);
    let message = extract_error_message(status, error);
    let (kind, retry_after) = if terminal_rejection(status, error, &message) {
        (ErrorKind::InvalidRequest, None)
    } else {
        let kind = classify_by_status(status, error)
            .unwrap_or_else(|| classify_by_error_type(status, error, &message));
        (kind, retry_after)
    };
    ProviderError {
        kind,
        message: tiechui_config::redact_proxy_secrets(&message)
            .chars()
            .take(2048)
            .collect(),
        retry_after,
    }
}

fn extract_error_message(status: Option<u16>, error: &Value) -> String {
    error
        .get("message")
        .and_then(Value::as_str)
        .or_else(|| error.as_str())
        .filter(|message| !message.trim().is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| match status {
            Some(status) => format!("HTTP {status}"),
            None => "provider request failed".into(),
        })
}

fn classify_by_status(status: Option<u16>, error: &Value) -> Option<ErrorKind> {
    match status {
        Some(401 | 403) => Some(ErrorKind::Auth),
        Some(429) => Some(ErrorKind::RateLimit),
        Some(413) => Some(ErrorKind::ContextOverflow),
        Some(503 | 529) => Some(ErrorKind::Overloaded),
        None | Some(400) if ambiguous_request(error) => Some(ErrorKind::AmbiguousRequest),
        _ => None,
    }
}

fn is_context_overflow(
    status: Option<u16>,
    error_type: &str,
    error_code: &str,
    message: &str,
) -> bool {
    if matches!(
        error_type,
        "request_too_large"
            | "request_too_large_error"
            | "context_length_exceeded"
            | "context_window_exceeded"
    ) || matches!(
        error_code,
        "context_length_exceeded" | "context_window_exceeded"
    ) {
        return true;
    }
    // Native overflow shares invalid_request_error, so the text exception is scoped
    // to that type and HTTP 400; see README.md.
    if error_type == "invalid_request_error" && status == Some(400) {
        let lower = message.to_ascii_lowercase();
        return lower.contains("prompt is too long") || lower.contains("prompt too long");
    }
    false
}

fn is_transient_status(status: Option<u16>) -> bool {
    status.is_some_and(|code| code == 408 || code == 409 || code >= 500)
}

fn classify_by_error_type(status: Option<u16>, error: &Value, message: &str) -> ErrorKind {
    let error_type = error.get("type").and_then(Value::as_str).unwrap_or("");
    let error_code = error.get("code").and_then(Value::as_str).unwrap_or("");
    match error_type {
        "authentication_error" | "permission_error" => ErrorKind::Auth,
        "rate_limit_error" => ErrorKind::RateLimit,
        "overloaded_error" => ErrorKind::Overloaded,
        _ if is_context_overflow(status, error_type, error_code, message) => {
            ErrorKind::ContextOverflow
        }
        "api_error" => ErrorKind::TransientNetwork,
        _ if is_transient_status(status) => ErrorKind::TransientNetwork,
        _ => ErrorKind::InvalidRequest,
    }
}

fn ambiguous_request(error: &Value) -> bool {
    if error["type"] != "upstream_error"
        || error["code"] != "upstream_400"
        || !error
            .get("param")
            .is_some_and(|param| param.is_null() || param.as_str() == Some(""))
        || serde_json::to_vec(error).map_or(true, |bytes| bytes.len() > 16_384)
    {
        return false;
    }
    let Some(message) = error["message"]
        .as_str()
        .filter(|message| message.len() <= 128)
    else {
        return false;
    };
    let message = message.strip_prefix("400").map_or(Some(message), |tail| {
        tail.trim_start()
            .strip_prefix(['·', ':'])
            .map(str::trim_start)
    });
    message.is_some_and(|message| {
        message
            .strip_suffix('.')
            .unwrap_or(message)
            .eq_ignore_ascii_case("Request contains an invalid argument")
    })
}

/// Reports whether an error message matches a terminal spend/quota limit or content-policy rejection.
pub fn is_terminal_rejection_message(message: &str) -> bool {
    is_terminal_rejection_text(&message.to_ascii_lowercase())
}

fn terminal_rejection(status: Option<u16>, error: &Value, message: &str) -> bool {
    if status == Some(402) {
        return true;
    }
    let error_type = error.get("type").and_then(Value::as_str).unwrap_or("");
    let error_code = error.get("code").and_then(Value::as_str).unwrap_or("");
    let text = format!("{error_type} {error_code} {message}").to_ascii_lowercase();
    is_terminal_rejection_text(&text)
}

fn is_terminal_rejection_text(lower: &str) -> bool {
    TERMINAL_LIMIT_PATTERNS
        .iter()
        .chain(CONTENT_POLICY_PATTERNS)
        .any(|pattern| lower.contains(pattern))
        || lower
            .split(|ch: char| !ch.is_ascii_alphanumeric() && ch != '_')
            .any(|token| CONTENT_POLICY_CODES.contains(&token))
}

pub(crate) fn retry_after(headers: &HeaderMap, now: SystemTime) -> Option<Duration> {
    fn seconds(value: &str) -> Option<Duration> {
        Duration::try_from_secs_f64(value.parse().ok()?).ok()
    }
    if let Some(value) = headers
        .get("retry-after-ms")
        .and_then(|value| value.to_str().ok())
        && let Some(delay) = seconds(value).map(|delay| delay.div_f64(1000.0))
    {
        return Some(delay);
    }
    let value = headers.get("retry-after")?.to_str().ok()?;
    seconds(value).or_else(|| {
        httpdate::parse_http_date(value)
            .ok()
            .map(|date| date.duration_since(now).unwrap_or_default())
    })
}
