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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalRejection {
    Billing,
    UsageLimit,
    ContentPolicy,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderError {
    pub kind: ErrorKind,
    pub message: String,
    pub retry_after: Option<Duration>,
    pub terminal_rejection: Option<TerminalRejection>,
    pub code: Option<String>,
    pub param: Option<String>,
}

impl ProviderError {
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: tiechui_config::redact_proxy_secrets(&message.into()),
            retry_after: None,
            terminal_rejection: None,
            code: None,
            param: None,
        }
    }

    pub fn is_terminal_rejection(&self) -> bool {
        self.terminal_rejection.is_some()
    }

    pub fn with_terminal_rejection(mut self, reason: TerminalRejection) -> Self {
        self.terminal_rejection = Some(reason);
        self.retry_after = None;
        self
    }

    pub fn with_code(mut self, code: impl Into<String>) -> Self {
        self.code = Some(code.into());
        self
    }

    pub fn with_param(mut self, param: impl Into<String>) -> Self {
        self.param = Some(param.into());
        self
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

const STRONG_BILLING_PATTERNS: &[&str] = &[
    "available balance",
    "insufficient_quota",
    "billing",
    "credit balance is too low",
    "insufficient balance",
    "insufficient credits",
    "insufficient_credits",
    "credits exhausted",
    "credits_exhausted",
    "out of credits",
    "credit limit",
    "exceeded your current quota",
];

const STRONG_USAGE_LIMIT_PATTERNS: &[&str] = &[
    "gousagelimiterror",
    "freeusagelimiterror",
    "out of budget",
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
    "key budget",
    "api key spend",
    "api key spending",
    "api key budget",
    "project budget",
    "organization budget",
    "org budget",
    "workspace budget",
    "monthly usage limit",
    "daily usage limit",
    "package quota has reached",
    "plan limit reached",
];

const SCOPED_LIMIT_PATTERNS: &[&str] = &[
    "key limit exceeded",
    "key limit reached",
    "key_limit_exceeded",
    "project limit exceeded",
    "project limit reached",
    "project_limit_exceeded",
    "organization limit exceeded",
    "organization limit reached",
    "organization_limit_exceeded",
    "org limit exceeded",
    "org limit reached",
    "org_limit_exceeded",
    "workspace limit exceeded",
    "workspace limit reached",
    "workspace_limit_exceeded",
    "usage limit exceeded",
    "usage limit reached",
    "usage_limit_exceeded",
    "usage_limit_reached",
    "usage limit has been",
    "api usage limit",
    "quota_exceeded",
    "hard limit",
    "hard_limit",
];

const SHORT_RATE_WINDOW_MARKERS: &[&str] = &[
    "requests per minute",
    "tokens per minute",
    "per minute",
    "per min",
    "per second",
    "per sec",
    "(rpm)",
    "(tpm)",
    " rpm",
    " tpm",
    "requests/min",
    "tokens/min",
    "requests/sec",
    "tokens/sec",
    "rpm limit",
    "tpm limit",
    "concurrency limit",
];

const TRANSIENT_SERVICE_MARKERS: &[&str] = &[
    "temporarily overloaded",
    "temporarily unavailable",
    "service unavailable",
    "timed out",
    "try again later",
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
    "rejected as a result of our safety system",
    "blocked by our safety system",
    "flagged by our safety system",
    "violates our safety system",
    "safety system rejected",
    "safety system blocked",
    "safety policy",
    "safety_policy",
    "safety filter",
    "safety_filter",
    "safety violation",
    "safety_violation",
    "safety refusal",
    "safety_refusal",
    "safety guidelines",
    "failed safety check",
    "blocked by safety check",
    "rejected by safety check",
    "did not pass safety check",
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

pub(crate) fn extract_code_and_param(error: &Value) -> (Option<String>, Option<String>) {
    let field = |name: &str| {
        error
            .get(name)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.chars().take(128).collect::<String>())
    };
    (field("code"), field("param"))
}

pub(crate) fn classify(
    status: Option<u16>,
    body: &Value,
    retry_after: Option<Duration>,
) -> ProviderError {
    let error = body.get("error").unwrap_or(body);
    let message = extract_error_message(status, error);
    let (code, param) = extract_code_and_param(error);
    let terminal_rejection = classify_terminal_rejection(status, error, &message, true);
    let (kind, retry_after) = if terminal_rejection.is_some() {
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
        terminal_rejection,
        code,
        param,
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

/// Reports whether an error message matches a terminal billing/usage limit or content-policy rejection.
pub fn is_terminal_rejection_message(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    classify_terminal_spend_text(&lower, true).is_some()
        || classify_content_policy_text(&lower, false)
}

pub(crate) fn classify_content_policy(status: Option<u16>, error: &Value, message: &str) -> bool {
    let error_type = error.get("type").and_then(Value::as_str).unwrap_or("");
    let error_code = error.get("code").and_then(Value::as_str).unwrap_or("");
    let structured_lower = format!("{error_type} {error_code}").to_ascii_lowercase();
    if has_content_policy_code(&structured_lower) {
        return true;
    }
    let transient =
        is_transient_status(status) || matches!(error_type, "overloaded_error" | "api_error");
    if transient {
        return false;
    }
    let text = format!("{structured_lower} {message}").to_ascii_lowercase();
    classify_content_policy_text(&text, false)
}

pub(crate) fn classify_terminal_rejection(
    status: Option<u16>,
    error: &Value,
    message: &str,
    allow_generic_quota_exceeded: bool,
) -> Option<TerminalRejection> {
    if status == Some(402) {
        return Some(TerminalRejection::Billing);
    }
    if classify_content_policy(status, error, message) {
        return Some(TerminalRejection::ContentPolicy);
    }
    let error_type = error.get("type").and_then(Value::as_str).unwrap_or("");
    let error_code = error.get("code").and_then(Value::as_str).unwrap_or("");
    let text = format!("{error_type} {error_code} {message}").to_ascii_lowercase();
    classify_terminal_spend_text(&text, allow_generic_quota_exceeded)
}

fn has_short_rate_window(lower: &str) -> bool {
    SHORT_RATE_WINDOW_MARKERS
        .iter()
        .any(|marker| lower.contains(marker))
        || has_numeric_short_rate_window(lower)
}

fn has_numeric_short_rate_window(lower: &str) -> bool {
    const UNITS: &[&str] = &[
        "milliseconds",
        "millisecond",
        "seconds",
        "second",
        "minutes",
        "minute",
        "secs",
        "sec",
        "mins",
        "min",
        "ms",
    ];
    let bytes = lower.as_bytes();
    let mut offset = 0usize;
    while let Some(rel) = lower[offset..].find("per ") {
        let idx = offset + rel;
        let after_start = idx + 4;
        offset = after_start;
        if idx > 0 && bytes[idx - 1].is_ascii_alphanumeric() {
            continue;
        }
        let trimmed = lower[after_start..].trim_start();
        let rest = trimmed.trim_start_matches(|c: char| c.is_ascii_digit() || c == ',' || c == '.');
        let digits = &trimmed[..trimmed.len() - rest.len()];
        if !digits.bytes().any(|b| b.is_ascii_digit()) {
            continue;
        }
        let unit = rest.trim_start();
        if UNITS.iter().any(|candidate| {
            unit.strip_prefix(candidate).is_some_and(|tail| {
                tail.as_bytes()
                    .first()
                    .is_none_or(|b| !b.is_ascii_alphabetic())
            })
        }) {
            return true;
        }
    }
    false
}

fn classify_terminal_spend_text(
    lower: &str,
    allow_generic_quota_exceeded: bool,
) -> Option<TerminalRejection> {
    if STRONG_BILLING_PATTERNS
        .iter()
        .any(|pattern| lower.contains(pattern))
    {
        return Some(TerminalRejection::Billing);
    }
    if STRONG_USAGE_LIMIT_PATTERNS
        .iter()
        .any(|pattern| lower.contains(pattern))
    {
        return Some(TerminalRejection::UsageLimit);
    }
    if has_short_rate_window(lower) {
        return None;
    }
    if SCOPED_LIMIT_PATTERNS
        .iter()
        .any(|pattern| lower.contains(pattern))
        || (allow_generic_quota_exceeded && lower.contains("quota exceeded"))
    {
        return Some(TerminalRejection::UsageLimit);
    }
    None
}

fn has_content_policy_code(lower: &str) -> bool {
    lower
        .split(|ch: char| !ch.is_ascii_alphanumeric() && ch != '_')
        .any(|token| CONTENT_POLICY_CODES.contains(&token))
}

fn classify_content_policy_text(lower: &str, transient: bool) -> bool {
    if has_content_policy_code(lower) {
        return true;
    }
    if transient
        || TRANSIENT_SERVICE_MARKERS
            .iter()
            .any(|marker| lower.contains(marker))
    {
        return false;
    }
    CONTENT_POLICY_PATTERNS
        .iter()
        .any(|pattern| lower.contains(pattern))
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
