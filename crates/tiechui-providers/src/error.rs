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
    pub should_retry: Option<bool>,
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
            should_retry: None,
            terminal_rejection: None,
            code: None,
            param: None,
        }
    }

    pub fn is_terminal_rejection(&self) -> bool {
        self.terminal_rejection.is_some()
    }

    pub fn with_should_retry(mut self, should_retry: bool) -> Self {
        self.should_retry = Some(should_retry);
        self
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

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct RetryHeaders {
    pub retry_after: Option<Duration>,
    pub rate_limit_reset: Option<Duration>,
    pub should_retry: Option<bool>,
}

impl RetryHeaders {
    #[cfg(test)]
    pub(crate) fn with_retry_after(retry_after: Option<Duration>) -> Self {
        Self {
            retry_after,
            ..Self::default()
        }
    }
}

pub(crate) fn resolve_retry_after(
    kind: ErrorKind,
    headers: RetryHeaders,
    body_hint: Option<Duration>,
) -> Option<Duration> {
    headers.retry_after.or(body_hint).or_else(|| {
        (kind == ErrorKind::RateLimit)
            .then_some(headers.rate_limit_reset)
            .flatten()
    })
}

pub(crate) fn classify(status: Option<u16>, body: &Value, headers: RetryHeaders) -> ProviderError {
    let error = body.get("error").unwrap_or(body);
    let message = extract_error_message(status, error);
    let (code, param) = extract_code_and_param(error);
    let terminal_rejection = classify_terminal_rejection(status, error, &message, true);
    let (kind, retry_after) = if terminal_rejection.is_some() {
        (ErrorKind::InvalidRequest, None)
    } else {
        let kind = classify_by_status(status, error)
            .unwrap_or_else(|| classify_by_error_type(status, error, &message));
        let body_hint = body_retry_hint(error, &message);
        (kind, resolve_retry_after(kind, headers, body_hint))
    };
    ProviderError {
        kind,
        message: tiechui_config::redact_proxy_secrets(&message)
            .chars()
            .take(2048)
            .collect(),
        retry_after,
        should_retry: headers.should_retry,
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

pub(crate) fn retry_headers(headers: &HeaderMap, now: SystemTime) -> RetryHeaders {
    RetryHeaders {
        retry_after: retry_after(headers, now),
        rate_limit_reset: parse_rate_limit_reset(headers, now),
        should_retry: parse_should_retry(headers),
    }
}

fn parse_should_retry(headers: &HeaderMap) -> Option<bool> {
    headers.get_all("x-should-retry").iter().find_map(|value| {
        let trimmed = value.to_str().ok()?.trim();
        if trimmed.eq_ignore_ascii_case("true") {
            Some(true)
        } else if trimmed.eq_ignore_ascii_case("false") {
            Some(false)
        } else {
            None
        }
    })
}

fn parse_non_negative_f64(raw: &str) -> Option<f64> {
    let value: f64 = raw.trim().parse().ok()?;
    (value.is_finite() && value >= 0.0).then_some(value)
}

fn parse_millis(raw: &str) -> Option<Duration> {
    let trimmed = raw.trim();
    if let Ok(millis) = trimmed.parse::<u64>() {
        return Some(Duration::from_millis(millis));
    }
    Duration::try_from_secs_f64(parse_non_negative_f64(trimmed)? / 1000.0).ok()
}

fn parse_seconds(raw: &str) -> Option<Duration> {
    Duration::try_from_secs_f64(parse_non_negative_f64(raw)?).ok()
}

fn parse_nanos(frac: &str) -> Option<u32> {
    if frac.is_empty() {
        return Some(0);
    }
    if !frac.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let mut nanos = 0u32;
    let mut scale = 100_000_000u32;
    for byte in frac.bytes().take(9) {
        nanos += u32::from(byte - b'0') * scale;
        scale /= 10;
    }
    Some(nanos)
}

fn parse_u32_digits(raw: &str) -> Option<u32> {
    (!raw.is_empty() && raw.bytes().all(|b| b.is_ascii_digit()))
        .then(|| raw.parse().ok())
        .flatten()
}

fn days_in_month(year: i64, month: u32) -> u32 {
    let leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => 0,
    }
}

fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400) as u64;
    let m = u64::from(month);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + u64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe as i64 - 719_468
}

fn has_rfc3339_seps(bytes: &[u8]) -> bool {
    bytes[4] == b'-'
        && bytes[7] == b'-'
        && matches!(bytes[10], b'T' | b't' | b' ')
        && bytes[13] == b':'
        && bytes[16] == b':'
}

fn parse_ymd(raw: &str) -> Option<(i64, u32, u32)> {
    let year = i64::from(parse_u32_digits(&raw[0..4])?);
    let month = parse_u32_digits(&raw[5..7])?;
    let day = parse_u32_digits(&raw[8..10])?;
    ((1..=12).contains(&month) && (1..=days_in_month(year, month)).contains(&day))
        .then_some((year, month, day))
}

fn parse_hms(raw: &str) -> Option<(u32, u32, u32)> {
    let hour = parse_u32_digits(&raw[11..13])?;
    let minute = parse_u32_digits(&raw[14..16])?;
    let second = parse_u32_digits(&raw[17..19])?;
    (hour <= 23 && minute <= 59 && second <= 60).then_some((hour, minute, second))
}

fn parse_rfc3339_fraction(raw: &str) -> Option<(u32, &str)> {
    let Some(after_dot) = raw.strip_prefix('.') else {
        return Some((0, raw));
    };
    let digits = after_dot.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 {
        return None;
    }
    Some((parse_nanos(&after_dot[..digits])?, &after_dot[digits..]))
}

fn parse_rfc3339_offset(raw: &str) -> Option<i64> {
    if matches!(raw, "Z" | "z") {
        return Some(0);
    }
    let bytes = raw.as_bytes();
    if bytes.len() != 6 || bytes[3] != b':' {
        return None;
    }
    let sign = match bytes[0] {
        b'+' => 1i64,
        b'-' => -1i64,
        _ => return None,
    };
    let hours = parse_u32_digits(&raw[1..3])?;
    let minutes = parse_u32_digits(&raw[4..6])?;
    (hours <= 23 && minutes <= 59)
        .then_some(sign * (i64::from(hours) * 3_600 + i64::from(minutes) * 60))
}

fn system_time_from_unix(epoch_secs: i64, nanos: u32) -> Option<SystemTime> {
    if epoch_secs >= 0 {
        SystemTime::UNIX_EPOCH.checked_add(Duration::new(epoch_secs as u64, nanos))
    } else if nanos == 0 {
        SystemTime::UNIX_EPOCH.checked_sub(Duration::from_secs(epoch_secs.unsigned_abs()))
    } else {
        SystemTime::UNIX_EPOCH.checked_sub(Duration::new(
            epoch_secs.unsigned_abs() - 1,
            1_000_000_000 - nanos,
        ))
    }
}

fn parse_rfc3339_date_time(raw: &str) -> Option<i64> {
    let (year, month, day) = parse_ymd(raw)?;
    let (hour, minute, second) = parse_hms(raw)?;
    let day_secs = days_from_civil(year, month, day).checked_mul(86_400)?;
    let time_secs = i64::from(hour) * 3_600 + i64::from(minute) * 60 + i64::from(second);
    day_secs.checked_add(time_secs)
}

fn parse_rfc3339(raw: &str) -> Option<SystemTime> {
    if !raw.is_ascii() || raw.len() < 20 || !has_rfc3339_seps(raw.as_bytes()) {
        return None;
    }
    let base_secs = parse_rfc3339_date_time(raw)?;
    let (nanos, tz) = parse_rfc3339_fraction(&raw[19..])?;
    let epoch_secs = base_secs.checked_sub(parse_rfc3339_offset(tz)?)?;
    system_time_from_unix(epoch_secs, nanos)
}

fn parse_date(raw: &str, now: SystemTime) -> Option<Duration> {
    let trimmed = raw.trim();
    let date = httpdate::parse_http_date(trimmed)
        .ok()
        .or_else(|| parse_rfc3339(trimmed))?;
    Some(date.duration_since(now).unwrap_or_default())
}

#[derive(Clone, Copy)]
enum DurationUnit {
    Millis,
    Seconds,
    Minutes,
    Hours,
}

fn duration_from_unit(num: &str, unit: DurationUnit) -> Option<Duration> {
    match unit {
        DurationUnit::Millis => parse_millis(num),
        DurationUnit::Seconds => parse_seconds(num),
        DurationUnit::Minutes => {
            Duration::try_from_secs_f64(parse_non_negative_f64(num)? * 60.0).ok()
        }
        DurationUnit::Hours => {
            Duration::try_from_secs_f64(parse_non_negative_f64(num)? * 3_600.0).ok()
        }
    }
}

fn split_decimal_prefix(raw: &str) -> Option<(&str, &str)> {
    let bytes = raw.as_bytes();
    let int_len = bytes.iter().take_while(|b| b.is_ascii_digit()).count();
    if int_len == 0 {
        return None;
    }
    let end = if bytes.get(int_len) == Some(&b'.') {
        let frac_len = bytes[int_len + 1..]
            .iter()
            .take_while(|b| b.is_ascii_digit())
            .count();
        if frac_len == 0 {
            return None;
        }
        int_len + 1 + frac_len
    } else {
        int_len
    };
    Some((&raw[..end], &raw[end..]))
}

fn split_go_unit(raw: &str) -> Option<(DurationUnit, &str)> {
    let bytes = raw.as_bytes();
    if bytes.len() >= 2
        && bytes[0].eq_ignore_ascii_case(&b'm')
        && bytes[1].eq_ignore_ascii_case(&b's')
    {
        return Some((DurationUnit::Millis, &raw[2..]));
    }
    let unit = match bytes.first()?.to_ascii_lowercase() {
        b'h' => DurationUnit::Hours,
        b'm' => DurationUnit::Minutes,
        b's' => DurationUnit::Seconds,
        _ => return None,
    };
    Some((unit, &raw[1..]))
}

fn parse_go_duration(trimmed: &str) -> Option<Duration> {
    let mut rest = trimmed;
    let mut total = Duration::ZERO;
    let mut parts = 0usize;
    while !rest.is_empty() {
        let (num, after_num) = split_decimal_prefix(rest)?;
        let (unit, after_unit) = split_go_unit(after_num)?;
        total = total.checked_add(duration_from_unit(num, unit)?)?;
        parts += 1;
        rest = after_unit.trim_start();
    }
    (parts > 0).then_some(total)
}

fn unix_wait(since_epoch: Duration, now: SystemTime) -> Option<Duration> {
    Some(
        SystemTime::UNIX_EPOCH
            .checked_add(since_epoch)?
            .duration_since(now)
            .unwrap_or_default(),
    )
}

fn parse_int_reset(trimmed: &str, now: SystemTime) -> Option<Duration> {
    let int_val = trimmed.parse::<u64>().ok()?;
    if int_val >= 1_000_000_000_000 {
        unix_wait(Duration::from_millis(int_val), now)
    } else if int_val >= 1_000_000_000 {
        unix_wait(Duration::from_secs(int_val), now)
    } else {
        Some(Duration::from_secs(int_val))
    }
}

fn parse_float_reset(trimmed: &str, now: SystemTime) -> Option<Duration> {
    let value = parse_non_negative_f64(trimmed)?;
    if value >= 1_000_000_000_000.0 {
        unix_wait(Duration::try_from_secs_f64(value / 1000.0).ok()?, now)
    } else if value >= 1_000_000_000.0 {
        unix_wait(Duration::try_from_secs_f64(value).ok()?, now)
    } else {
        Duration::try_from_secs_f64(value).ok()
    }
}

fn parse_numeric_reset(trimmed: &str, now: SystemTime) -> Option<Duration> {
    parse_int_reset(trimmed, now).or_else(|| parse_float_reset(trimmed, now))
}

fn parse_duration_or_reset(raw: &str, now: SystemTime) -> Option<Duration> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    parse_numeric_reset(trimmed, now)
        .or_else(|| parse_go_duration(trimmed))
        .or_else(|| parse_date(trimmed, now))
}

fn is_rate_limit_reset_header(name: &str) -> bool {
    if name == "x-ratelimit-reset-ms" {
        return false;
    }
    if name == "x-ratelimit-reset"
        || name
            .strip_prefix("x-ratelimit-reset-")
            .is_some_and(|suffix| !suffix.is_empty())
    {
        return true;
    }
    name.strip_suffix("-reset")
        .and_then(|prefix| prefix.split_once("-ratelimit-"))
        .is_some_and(|(vendor, bucket)| !vendor.is_empty() && !bucket.is_empty())
}

fn reset_header_priority(name: &str) -> u8 {
    match name {
        "x-ratelimit-reset" => 0,
        "x-ratelimit-reset-requests" => 1,
        "x-ratelimit-reset-tokens" => 2,
        _ if name.ends_with("-ratelimit-unified-reset") => 3,
        _ => 4,
    }
}

fn parse_rate_limit_reset(headers: &HeaderMap, now: SystemTime) -> Option<Duration> {
    if let Some(delay) = headers
        .get_all("x-ratelimit-reset-ms")
        .iter()
        .find_map(|value| value.to_str().ok().and_then(parse_millis))
    {
        return Some(delay);
    }
    let mut candidates: Vec<(u8, &str, &reqwest::header::HeaderValue)> = headers
        .iter()
        .filter_map(|(name, value)| {
            let name = name.as_str();
            is_rate_limit_reset_header(name).then_some((reset_header_priority(name), name, value))
        })
        .collect();
    candidates.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(b.1)));
    candidates
        .into_iter()
        .find_map(|(_, _, value)| parse_duration_or_reset(value.to_str().ok()?, now))
}

const MINUTE_UNITS: &[&str] = &["minutes", "minute", "mins", "min", "m"];
const SECOND_UNITS: &[&str] = &["seconds", "second", "secs", "sec", "s"];
const MILLIS_UNITS: &[&str] = &["milliseconds", "millisecond", "ms"];

fn parse_seconds_duration(raw: &str) -> Option<Duration> {
    let (whole, frac) = match raw.split_once('.') {
        Some((whole, frac)) if !frac.is_empty() => (whole, frac),
        Some(_) => return None,
        None => (raw, ""),
    };
    if whole.is_empty() || !whole.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let secs: u64 = whole.parse().ok()?;
    let nanos = parse_nanos(frac)?;
    Some(Duration::new(secs, nanos))
}

pub(crate) fn parse_retry_delay(raw: &str) -> Option<Duration> {
    let trimmed = raw.trim();
    let bytes = trimmed.as_bytes();
    if bytes.len() >= 2
        && bytes[bytes.len() - 2].eq_ignore_ascii_case(&b'm')
        && bytes[bytes.len() - 1].eq_ignore_ascii_case(&b's')
    {
        return parse_millis(&trimmed[..trimmed.len() - 2]);
    }
    if bytes.last().is_some_and(|b| b.eq_ignore_ascii_case(&b's')) {
        return parse_seconds_duration(trimmed[..trimmed.len() - 1].trim());
    }
    None
}

fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn strip_word_prefix<'a>(text: &'a str, word: &str) -> Option<&'a str> {
    let rest = text.strip_prefix(word)?;
    rest.as_bytes()
        .first()
        .is_none_or(|b| !is_word_byte(*b))
        .then_some(rest)
}

fn strip_any_unit<'a>(text: &'a str, units: &[&str]) -> Option<&'a str> {
    units.iter().find_map(|unit| strip_word_prefix(text, unit))
}

fn strip_ws_required(text: &str) -> Option<&str> {
    let trimmed = text.trim_start_matches(|c: char| c.is_ascii_whitespace());
    (trimmed.len() < text.len()).then_some(trimmed)
}

fn strip_retry_lead(text: &str) -> Option<&str> {
    let after_verb = if let Some(rest) = text.strip_prefix("retry") {
        strip_ws_required(rest)?
    } else if let Some(rest) = text.strip_prefix("try") {
        let after_try = strip_ws_required(rest)?;
        let after_again = after_try.strip_prefix("again")?;
        strip_ws_required(after_again)?
    } else {
        return None;
    };
    let after_prep = after_verb
        .strip_prefix("in")
        .or_else(|| after_verb.strip_prefix("after"))?;
    strip_ws_required(after_prep)
}

fn scan_retry_phrases(lower: &str, parse: fn(&str) -> Option<Duration>) -> Option<Duration> {
    let bytes = lower.as_bytes();
    for (idx, &byte) in bytes.iter().enumerate() {
        if !matches!(byte, b'r' | b't') || (idx > 0 && is_word_byte(bytes[idx - 1])) {
            continue;
        }
        if let Some(rest) = strip_retry_lead(&lower[idx..])
            && let Some(delay) = parse(rest)
        {
            return Some(delay);
        }
    }
    None
}

fn parse_multi_hint(rest: &str) -> Option<Duration> {
    let min_len = rest.bytes().take_while(u8::is_ascii_digit).count();
    if min_len == 0 {
        return None;
    }
    let minutes: u64 = rest[..min_len].parse().ok()?;
    let after_min_num = rest[min_len..].trim_start_matches(|c: char| c.is_ascii_whitespace());
    let after_min_unit = MINUTE_UNITS
        .iter()
        .find_map(|unit| after_min_num.strip_prefix(unit))?;
    let after_min = after_min_unit.trim_start_matches(|c: char| c.is_ascii_whitespace());
    let (sec_num, after_sec_num) = split_decimal_prefix(after_min)?;
    let after_sec = after_sec_num.trim_start_matches(|c: char| c.is_ascii_whitespace());
    strip_any_unit(after_sec, SECOND_UNITS)?;
    let min_dur = Duration::from_secs(minutes.checked_mul(60)?);
    min_dur.checked_add(parse_seconds(sec_num)?)
}

fn parse_single_hint(rest: &str) -> Option<Duration> {
    let (num, after_num) = split_decimal_prefix(rest)?;
    let unit_text = after_num.trim_start_matches(|c: char| c.is_ascii_whitespace());
    let unit = if strip_any_unit(unit_text, MILLIS_UNITS).is_some() {
        DurationUnit::Millis
    } else if strip_any_unit(unit_text, SECOND_UNITS).is_some() {
        DurationUnit::Seconds
    } else if strip_any_unit(unit_text, MINUTE_UNITS).is_some() {
        DurationUnit::Minutes
    } else {
        return None;
    };
    duration_from_unit(num, unit)
}

fn parse_google_retry_delay_text(lower: &str) -> Option<Duration> {
    const KEY: &str = "\"retrydelay\"";
    let mut rest = lower;
    while let Some(pos) = rest.find(KEY) {
        rest = &rest[pos + KEY.len()..];
        let after_key = rest.trim_start_matches(|c: char| c.is_ascii_whitespace());
        let Some(after_colon) = after_key.strip_prefix(':') else {
            continue;
        };
        let after_ws = after_colon.trim_start_matches(|c: char| c.is_ascii_whitespace());
        let Some(after_quote) = after_ws.strip_prefix('"') else {
            continue;
        };
        let Some((value, _)) = after_quote.split_once('"') else {
            continue;
        };
        if let Some(delay) = parse_retry_delay(value) {
            return Some(delay);
        }
    }
    None
}

fn parse_json_retry_delay(value: &Value) -> Option<Duration> {
    if let Some(delay) = value
        .get("retryDelay")
        .and_then(Value::as_str)
        .and_then(parse_retry_delay)
    {
        return Some(delay);
    }
    value
        .get("details")
        .and_then(Value::as_array)?
        .iter()
        .find_map(|item| {
            item.get("retryDelay")
                .and_then(Value::as_str)
                .and_then(parse_retry_delay)
        })
}

pub(crate) fn body_retry_hint(error: &Value, message: &str) -> Option<Duration> {
    let lower = message.to_ascii_lowercase();
    scan_retry_phrases(&lower, parse_multi_hint)
        .or_else(|| scan_retry_phrases(&lower, parse_single_hint))
        .or_else(|| parse_google_retry_delay_text(&lower))
        .or_else(|| parse_json_retry_delay(error))
}

pub(crate) fn retry_after(headers: &HeaderMap, now: SystemTime) -> Option<Duration> {
    if let Some(delay) = headers
        .get_all("retry-after-ms")
        .iter()
        .find_map(|value| value.to_str().ok().and_then(parse_millis))
    {
        return Some(delay);
    }
    headers.get_all("retry-after").iter().find_map(|value| {
        let raw = value.to_str().ok()?;
        parse_seconds(raw).or_else(|| parse_date(raw, now))
    })
}
