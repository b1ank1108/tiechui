use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};
use tiechui_model::{Content, OpaqueData, StopReason, StreamEvent, ToolCall, Usage};

use crate::transport::Decoder;
use crate::{ErrorKind, ProviderError, TerminalRejection};

static NEXT_ATTEMPT: AtomicU64 = AtomicU64::new(1);

const MAX_ERROR_MESSAGE_CHARS: usize = 2048;

const RATE_QUOTA_MARKERS: &[&str] = &[
    "perminute",
    "per_minute",
    "per-minute",
    "per minute",
    "persecond",
    "per_second",
    "per-second",
    "per second",
];

const DAILY_QUOTA_MARKERS: &[&str] = &["perday", "per_day", "per-day", "per day", "daily"];

const CONTEXT_OVERFLOW_PATTERNS: &[&str] = &[
    "exceeds the maximum number of tokens",
    "token count exceeds",
    "input token count",
    "prompt is too long",
    "prompt too long",
    "context length",
    "too many tokens",
];

const OVERFLOW_CODES: &[&str] = &["context_length_exceeded", "context_window_exceeded"];

const OVERFLOW_TYPES: &[&str] = &[
    "request_too_large",
    "request_too_large_error",
    "context_length_exceeded",
    "context_window_exceeded",
];

const TRANSIENT_RPC_STATUSES: &[&str] = &["INTERNAL", "DEADLINE_EXCEEDED", "ABORTED"];

fn first_element(value: &Value) -> &Value {
    value
        .as_array()
        .and_then(|items| items.first())
        .unwrap_or(value)
}

fn unwrap_error(body: &Value) -> &Value {
    let root = first_element(body);
    root.get("error").unwrap_or(root)
}

fn non_empty_str(value: Option<&Value>) -> Option<&str> {
    value
        .and_then(Value::as_str)
        .filter(|text| !text.trim().is_empty())
}

fn extract_message(error: &Value, status: Option<u16>) -> String {
    non_empty_str(error.get("message"))
        .or_else(|| non_empty_str(Some(error)))
        .or_else(|| non_empty_str(error.get("status")))
        .map(str::to_owned)
        .unwrap_or_else(|| match status {
            Some(code) => format!("HTTP {code}"),
            None => "provider request failed".into(),
        })
}

fn numeric_code(error: &Value) -> Option<u16> {
    let code = error.get("code")?;
    code.as_u64()
        .and_then(|value| u16::try_from(value).ok())
        .or_else(|| code.as_str()?.trim().parse::<u16>().ok())
}

fn is_auth(status: Option<u16>, code: Option<u16>, rpc: &str) -> bool {
    matches!(status, Some(401 | 403))
        || matches!(code, Some(401 | 403))
        || matches!(rpc, "UNAUTHENTICATED" | "PERMISSION_DENIED")
}

fn is_rate_limit(status: Option<u16>, code: Option<u16>, rpc: &str) -> bool {
    status == Some(429) || code == Some(429) || rpc == "RESOURCE_EXHAUSTED"
}

fn is_overflow_code(status: Option<u16>, code: Option<u16>, error: &Value) -> bool {
    status == Some(413)
        || code == Some(413)
        || error
            .get("code")
            .and_then(Value::as_str)
            .is_some_and(|value| OVERFLOW_CODES.contains(&value))
        || error
            .get("type")
            .and_then(Value::as_str)
            .is_some_and(|value| OVERFLOW_TYPES.contains(&value))
}

fn is_overflow_message(status: Option<u16>, code: Option<u16>, rpc: &str, message: &str) -> bool {
    if !(status == Some(400) || code == Some(400) || rpc == "INVALID_ARGUMENT") {
        return false;
    }
    let lower = message.to_ascii_lowercase();
    CONTEXT_OVERFLOW_PATTERNS
        .iter()
        .any(|pattern| lower.contains(pattern))
}

fn is_overloaded(status: Option<u16>, code: Option<u16>, rpc: &str) -> bool {
    matches!(status, Some(503 | 529)) || matches!(code, Some(503 | 529)) || rpc == "UNAVAILABLE"
}

fn is_transient_http(code: Option<u16>) -> bool {
    code.is_some_and(|value| value == 408 || value == 409 || value >= 500)
}

fn is_transient(status: Option<u16>, code: Option<u16>, rpc: &str) -> bool {
    is_transient_http(status) || is_transient_http(code) || TRANSIENT_RPC_STATUSES.contains(&rpc)
}

#[derive(Default)]
struct ErrorDetails {
    retry_delay: Option<Duration>,
    error_reason: Option<String>,
    has_invalid_api_key: bool,
    terminal_reason: Option<TerminalRejection>,
    has_daily_quota_failure: bool,
    has_rate_quota_failure: bool,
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

fn parse_seconds_duration(raw: &str) -> Option<Duration> {
    let (whole, frac) = raw.split_once('.').unwrap_or((raw, ""));
    if whole.is_empty() || !whole.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let secs: u64 = whole.parse().ok()?;
    let nanos = parse_nanos(frac)?;
    Some(Duration::new(secs, nanos))
}

fn parse_retry_delay(raw: &str) -> Option<Duration> {
    let trimmed = raw.trim();
    if let Some(ms) = trimmed.strip_suffix("ms") {
        let millis: u64 = ms.trim().parse().ok()?;
        return Some(Duration::from_millis(millis));
    }
    parse_seconds_duration(trimmed.strip_suffix('s')?.trim())
}

fn violation_matches(violation: &Value, markers: &[&str]) -> bool {
    ["quotaId", "description", "subject", "quotaMetric"]
        .into_iter()
        .filter_map(|field| violation.get(field).and_then(Value::as_str))
        .any(|text| {
            let lower = text.to_ascii_lowercase();
            markers.iter().any(|marker| lower.contains(marker))
        })
}

fn apply_error_info(details: &mut ErrorDetails, item: &Value) {
    let Some(reason) = item.get("reason").and_then(Value::as_str) else {
        return;
    };
    if details.error_reason.is_none() && !reason.trim().is_empty() {
        details.error_reason = Some(reason.trim().chars().take(128).collect());
    }
    match reason {
        "API_KEY_INVALID" => details.has_invalid_api_key = true,
        "BILLING_DISABLED" | "BILLING_NOT_ENABLED" | "ACCOUNT_SUSPENDED" => {
            details.terminal_reason = Some(TerminalRejection::Billing);
        }
        "SPEND_LIMIT_EXCEEDED" | "BUDGET_EXCEEDED" => {
            details
                .terminal_reason
                .get_or_insert(TerminalRejection::UsageLimit);
        }
        _ => {}
    }
}

fn apply_quota_failure(details: &mut ErrorDetails, item: &Value) {
    let Some(violations) = item.get("violations").and_then(Value::as_array) else {
        return;
    };
    for violation in violations {
        if violation_matches(violation, DAILY_QUOTA_MARKERS) {
            details.has_daily_quota_failure = true;
        } else if violation_matches(violation, RATE_QUOTA_MARKERS) {
            details.has_rate_quota_failure = true;
        }
    }
}

fn apply_error_detail(details: &mut ErrorDetails, item: &Value) {
    let Some(kind) = item.get("@type").and_then(Value::as_str) else {
        return;
    };
    if kind.ends_with("google.rpc.RetryInfo") {
        details.retry_delay = details.retry_delay.or_else(|| {
            item.get("retryDelay")
                .and_then(Value::as_str)
                .and_then(parse_retry_delay)
        });
    } else if kind.ends_with("google.rpc.ErrorInfo") {
        apply_error_info(details, item);
    } else if kind.ends_with("google.rpc.QuotaFailure") {
        apply_quota_failure(details, item);
    }
}

fn parse_error_details(error: &Value) -> ErrorDetails {
    let mut details = ErrorDetails::default();
    let Some(items) = error.get("details").and_then(Value::as_array) else {
        return details;
    };
    for item in items {
        apply_error_detail(&mut details, item);
    }
    details
}

fn is_auth_error(
    status: Option<u16>,
    code: Option<u16>,
    rpc: &str,
    details: &ErrorDetails,
) -> bool {
    is_auth(status, code, rpc) || details.has_invalid_api_key
}

fn classify_terminal(
    status: Option<u16>,
    code: Option<u16>,
    error: &Value,
    message: &str,
    details: &ErrorDetails,
) -> Option<TerminalRejection> {
    if let Some(reason) = details.terminal_reason {
        return Some(reason);
    }
    if status == Some(402) || code == Some(402) {
        return Some(TerminalRejection::Billing);
    }
    if details.has_daily_quota_failure {
        return Some(TerminalRejection::UsageLimit);
    }
    let effective_status = status.or(code);
    if crate::error::classify_content_policy(effective_status, error, message) {
        return Some(TerminalRejection::ContentPolicy);
    }
    if !details.has_rate_quota_failure {
        return crate::error::classify_terminal_rejection(effective_status, error, message, false);
    }
    None
}

fn classify_non_terminal_kind(
    status: Option<u16>,
    code: Option<u16>,
    rpc: &str,
    error: &Value,
    message: &str,
) -> ErrorKind {
    if is_rate_limit(status, code, rpc) {
        return ErrorKind::RateLimit;
    }
    if is_overflow_code(status, code, error) || is_overflow_message(status, code, rpc, message) {
        return ErrorKind::ContextOverflow;
    }
    if is_overloaded(status, code, rpc) {
        return ErrorKind::Overloaded;
    }
    if is_transient(status, code, rpc) {
        return ErrorKind::TransientNetwork;
    }
    ErrorKind::InvalidRequest
}

pub(crate) fn classify_error(
    status: Option<u16>,
    body: &Value,
    retry_after: Option<Duration>,
) -> ProviderError {
    let error = unwrap_error(body);
    let message = extract_message(error, status);
    let details = parse_error_details(error);
    let code_num = numeric_code(error);
    let rpc = error.get("status").and_then(Value::as_str).unwrap_or("");
    let (mut err_code, param) = crate::error::extract_code_and_param(error);
    if err_code.is_none() {
        err_code = details.error_reason.clone();
    }
    let (kind, terminal_rejection, retry_after) = if let Some(terminal) = details.terminal_reason {
        (ErrorKind::InvalidRequest, Some(terminal), None)
    } else if is_auth_error(status, code_num, rpc, &details) {
        (ErrorKind::Auth, None, retry_after.or(details.retry_delay))
    } else if let Some(terminal) = classify_terminal(status, code_num, error, &message, &details) {
        (ErrorKind::InvalidRequest, Some(terminal), None)
    } else {
        (
            classify_non_terminal_kind(status, code_num, rpc, error, &message),
            None,
            retry_after.or(details.retry_delay),
        )
    };
    ProviderError {
        kind,
        message: tiechui_config::redact_proxy_secrets(&message)
            .chars()
            .take(MAX_ERROR_MESSAGE_CHARS)
            .collect(),
        retry_after,
        terminal_rejection,
        code: err_code,
        param,
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Chunk {
    candidates: Option<Vec<Candidate>>,
    prompt_feedback: Option<PromptFeedback>,
    usage_metadata: Option<WireUsage>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Candidate {
    content: Option<CandidateContent>,
    finish_reason: Option<String>,
}

#[derive(Deserialize)]
struct CandidateContent {
    parts: Option<Vec<Part>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Part {
    text: Option<String>,
    thought: Option<bool>,
    thought_signature: Option<String>,
    function_call: Option<FunctionCallPart>,
}

#[derive(Deserialize)]
struct FunctionCallPart {
    name: Option<String>,
    args: Option<Value>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PromptFeedback {
    block_reason: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WireUsage {
    prompt_token_count: Option<u64>,
    candidates_token_count: Option<u64>,
    thoughts_token_count: Option<u64>,
    cached_content_token_count: Option<u64>,
}

impl WireUsage {
    fn has_counts(&self) -> bool {
        self.prompt_token_count.is_some()
            || self.candidates_token_count.is_some()
            || self.thoughts_token_count.is_some()
            || self.cached_content_token_count.is_some()
    }
}

#[derive(Default, Clone, Copy)]
struct RawUsage {
    prompt_token_count: Option<u64>,
    candidates_token_count: Option<u64>,
    thoughts_token_count: Option<u64>,
    cached_content_token_count: Option<u64>,
}

impl RawUsage {
    fn merge(&mut self, incoming: WireUsage) {
        self.prompt_token_count = incoming.prompt_token_count.or(self.prompt_token_count);
        self.candidates_token_count = incoming
            .candidates_token_count
            .or(self.candidates_token_count);
        self.thoughts_token_count = incoming.thoughts_token_count.or(self.thoughts_token_count);
        self.cached_content_token_count = incoming
            .cached_content_token_count
            .or(self.cached_content_token_count);
    }

    fn neutral(self) -> Usage {
        let cache_read = self.cached_content_token_count.unwrap_or(0);
        let reasoning = self.thoughts_token_count.unwrap_or(0);
        Usage {
            partial: self.prompt_token_count.is_none() || self.candidates_token_count.is_none(),
            input: self
                .prompt_token_count
                .unwrap_or(0)
                .saturating_sub(cache_read),
            output: self
                .candidates_token_count
                .unwrap_or(0)
                .saturating_add(reasoning),
            cache_read,
            reasoning,
            ..Usage::default()
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BlockKind {
    Thinking,
    Text,
}

struct OpenBlock {
    kind: BlockKind,
    index: u32,
    text: String,
}

pub(crate) struct State {
    used_call_ids: BTreeSet<String>,
    attempt: u64,
    next_call_seq: u64,
    next_index: u32,
    open: Option<OpenBlock>,
    has_tool_calls: bool,
    reason: Option<StopReason>,
    raw_usage: RawUsage,
    usage: Usage,
    usage_update: Option<Usage>,
    usage_seen: bool,
    terminal_usage_seen: bool,
    finished: bool,
}

fn is_error_payload(value: &Value) -> bool {
    first_element(value)
        .get("error")
        .is_some_and(|error| !error.is_null())
}

fn non_empty_signature(sig: Option<String>) -> Option<OpaqueData> {
    sig.filter(|value| !value.trim().is_empty()).map(OpaqueData)
}

fn part_has_content(part: &Part) -> bool {
    part.function_call.is_some()
        || part.text.as_deref().is_some_and(|text| !text.is_empty())
        || part
            .thought_signature
            .as_deref()
            .is_some_and(|sig| !sig.trim().is_empty())
}

fn block_reason(feedback: Option<PromptFeedback>) -> Option<String> {
    feedback
        .and_then(|fb| fb.block_reason)
        .filter(|reason| !reason.is_empty() && reason != "BLOCK_REASON_UNSPECIFIED")
}

fn is_content_policy_finish_reason(reason: &str) -> bool {
    matches!(
        reason,
        "SAFETY"
            | "RECITATION"
            | "BLOCKLIST"
            | "PROHIBITED_CONTENT"
            | "SPII"
            | "IMAGE_SAFETY"
            | "IMAGE_PROHIBITED_CONTENT"
            | "IMAGE_RECITATION"
            | "LANGUAGE"
    )
}

fn map_finish_reason(reason: &str) -> Result<StopReason, ProviderError> {
    match reason {
        "STOP" => Ok(StopReason::EndTurn),
        "MAX_TOKENS" | "CONTINUATION" => Ok(StopReason::Length),
        _ => {
            let err = ProviderError::new(
                ErrorKind::InvalidRequest,
                format!("response blocked by gemini: {reason}"),
            );
            if is_content_policy_finish_reason(reason) {
                Err(err.with_terminal_rejection(TerminalRejection::ContentPolicy))
            } else {
                Err(err)
            }
        }
    }
}

fn text_content(kind: BlockKind, text: String, opaque: Option<OpaqueData>) -> Content {
    match kind {
        BlockKind::Thinking => Content::Thinking {
            text,
            redacted: false,
            opaque,
        },
        BlockKind::Text => Content::Text { text, opaque },
    }
}

fn text_delta(kind: BlockKind, index: u32, delta: String) -> StreamEvent {
    match kind {
        BlockKind::Thinking => StreamEvent::ThinkingDelta { index, delta },
        BlockKind::Text => StreamEvent::TextDelta { index, delta },
    }
}

impl State {
    pub(crate) fn new(existing_call_ids: BTreeSet<String>) -> Self {
        Self {
            used_call_ids: existing_call_ids,
            attempt: NEXT_ATTEMPT.fetch_add(1, Ordering::Relaxed),
            next_call_seq: 0,
            next_index: 0,
            open: None,
            has_tool_calls: false,
            reason: None,
            raw_usage: RawUsage::default(),
            usage: Usage::default(),
            usage_update: None,
            usage_seen: false,
            terminal_usage_seen: false,
            finished: false,
        }
    }

    fn record_usage(&mut self, usage: Option<WireUsage>) {
        if let Some(usage) = usage.filter(WireUsage::has_counts) {
            self.usage_seen = true;
            self.raw_usage.merge(usage);
            self.usage = self.raw_usage.neutral();
            self.usage_update = Some(self.usage);
        }
    }

    fn flush_open(&mut self, events: &mut Vec<StreamEvent>) {
        let Some(block) = self.open.take() else {
            return;
        };
        events.push(StreamEvent::ContentComplete {
            index: block.index,
            content: text_content(block.kind, block.text, None),
        });
    }

    fn alloc_index(&mut self) -> u32 {
        let index = self.next_index;
        self.next_index += 1;
        index
    }

    fn allocate_call_id(&mut self) -> String {
        loop {
            self.next_call_seq += 1;
            let candidate = format!("call_gemini_{}_{}", self.attempt, self.next_call_seq);
            if self.used_call_ids.insert(candidate.clone()) {
                return candidate;
            }
        }
    }

    fn decode_part(
        &mut self,
        part: Part,
        events: &mut Vec<StreamEvent>,
    ) -> Result<(), ProviderError> {
        let sig = non_empty_signature(part.thought_signature);
        if let Some(call) = part.function_call {
            return self.decode_function_call(call, sig, events);
        }
        let text = part.text.unwrap_or_default();
        if text.is_empty() && sig.is_none() {
            return Ok(());
        }
        let kind = if part.thought == Some(true) {
            BlockKind::Thinking
        } else {
            BlockKind::Text
        };
        self.decode_text_part(kind, text, sig, events);
        Ok(())
    }

    fn emit_signed_text_part(
        &mut self,
        kind: BlockKind,
        text: String,
        sig: OpaqueData,
        events: &mut Vec<StreamEvent>,
    ) {
        self.flush_open(events);
        let index = self.alloc_index();
        if !text.is_empty() {
            events.push(text_delta(kind, index, text.clone()));
        }
        events.push(StreamEvent::ContentComplete {
            index,
            content: text_content(kind, text, Some(sig)),
        });
    }

    fn decode_text_part(
        &mut self,
        kind: BlockKind,
        text: String,
        sig: Option<OpaqueData>,
        events: &mut Vec<StreamEvent>,
    ) {
        if let Some(sig) = sig {
            self.emit_signed_text_part(kind, text, sig, events);
            return;
        }
        if self.open.as_ref().is_some_and(|block| block.kind != kind) {
            self.flush_open(events);
        }
        let block = if let Some(block) = self.open.as_mut() {
            block
        } else {
            let index = self.alloc_index();
            self.open.insert(OpenBlock {
                kind,
                index,
                text: String::new(),
            })
        };
        if !text.is_empty() {
            block.text.push_str(&text);
            events.push(text_delta(kind, block.index, text));
        }
    }

    fn decode_function_call(
        &mut self,
        call: FunctionCallPart,
        opaque: Option<OpaqueData>,
        events: &mut Vec<StreamEvent>,
    ) -> Result<(), ProviderError> {
        self.flush_open(events);
        let name = call
            .name
            .filter(|name| !name.is_empty())
            .ok_or_else(|| ProviderError::stream("tool call missing name"))?;
        let arguments = call.args.unwrap_or_else(|| json!({}));
        if !arguments.is_object() {
            return Err(ProviderError::stream(
                "tool-call arguments must be an object",
            ));
        }
        let id = self.allocate_call_id();
        let index = self.alloc_index();
        self.has_tool_calls = true;
        events.push(StreamEvent::ToolCallStart {
            index,
            id: id.clone(),
            name: name.clone(),
        });
        events.push(StreamEvent::ToolCallArgumentsDelta {
            index,
            delta: arguments.to_string(),
        });
        events.push(StreamEvent::ContentComplete {
            index,
            content: Content::ToolCall(ToolCall {
                id,
                name,
                arguments,
                opaque,
            }),
        });
        Ok(())
    }

    fn decode_candidate(
        &mut self,
        candidate: Candidate,
    ) -> Result<Vec<StreamEvent>, ProviderError> {
        let parts = candidate.content.and_then(|c| c.parts).unwrap_or_default();
        if self.reason.is_some() && parts.iter().any(part_has_content) {
            return Err(ProviderError::stream("content after finishReason"));
        }
        let mut events = Vec::new();
        for part in parts {
            self.decode_part(part, &mut events)?;
        }
        if let Some(reason) = candidate
            .finish_reason
            .filter(|reason| !reason.is_empty() && reason != "FINISH_REASON_UNSPECIFIED")
        {
            self.reason = Some(map_finish_reason(&reason)?);
        }
        Ok(events)
    }

    fn ready_to_finish(&self) -> bool {
        self.reason.is_some() && self.terminal_usage_seen && !self.usage.partial
    }

    fn finish_if_ready(
        &mut self,
        chunk_has_candidates_usage: bool,
        events: &mut Vec<StreamEvent>,
    ) -> Result<(), ProviderError> {
        if self.reason.is_some() && chunk_has_candidates_usage {
            self.terminal_usage_seen = true;
        }
        if !self.finished && self.ready_to_finish() {
            self.finalize(events)?;
        }
        Ok(())
    }

    fn finalize(&mut self, events: &mut Vec<StreamEvent>) -> Result<(), ProviderError> {
        let mut reason = self
            .reason
            .ok_or_else(|| ProviderError::stream("stream ended before completion"))?;
        self.flush_open(events);
        if reason == StopReason::EndTurn && self.has_tool_calls {
            reason = StopReason::ToolUse;
        }
        self.usage.partial |= !self.usage_seen;
        events.push(StreamEvent::Finish {
            reason,
            usage: self.usage,
        });
        self.finished = true;
        Ok(())
    }
}

fn parse_chunk(data: &str, delay: Option<Duration>) -> Result<Chunk, ProviderError> {
    let value: Value =
        serde_json::from_str(data).map_err(|_| ProviderError::stream("invalid SSE event JSON"))?;
    if is_error_payload(&value) {
        return Err(classify_error(None, &value, delay));
    }
    serde_json::from_value(value).map_err(|_| ProviderError::stream("invalid gemini stream chunk"))
}

impl Decoder for State {
    fn take_usage(&mut self) -> Option<Usage> {
        self.usage_update.take()
    }

    fn accept(
        &mut self,
        _name: &str,
        data: &str,
        delay: Option<Duration>,
    ) -> Result<Vec<StreamEvent>, ProviderError> {
        let chunk = parse_chunk(data, delay)?;
        let chunk_has_candidates_usage = chunk
            .usage_metadata
            .as_ref()
            .is_some_and(|usage| usage.candidates_token_count.is_some());
        self.record_usage(chunk.usage_metadata);
        let mut events = if let Some(candidate) = chunk.candidates.into_iter().flatten().next() {
            self.decode_candidate(candidate)?
        } else if let Some(reason) = block_reason(chunk.prompt_feedback) {
            return Err(ProviderError::new(
                ErrorKind::InvalidRequest,
                format!("prompt blocked: {reason}"),
            )
            .with_terminal_rejection(TerminalRejection::ContentPolicy));
        } else {
            Vec::new()
        };
        self.finish_if_ready(chunk_has_candidates_usage, &mut events)?;
        Ok(events)
    }

    fn eof(&mut self) -> Result<Vec<StreamEvent>, ProviderError> {
        if self.finished {
            return Ok(Vec::new());
        }
        let mut events = Vec::new();
        self.finalize(&mut events)?;
        Ok(events)
    }

    fn finished(&self) -> bool {
        self.finished
    }
}
