//! Parser for external Codex CLI rollout JSONL logs (`$CODEX_HOME/sessions` / `~/.codex/sessions`).

use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::Path;

use serde_json::Value;

use super::external_claude::{parse_timestamp_value, trimmed_non_empty};
use super::tiechui_parser::compact_title;
use super::types::{ParsedUsageFile, ParsedUsageTurn, UsageRecordSource};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct RawCodexUsage {
    input_tokens: u64,
    cached_input_tokens: u64,
    cache_write_input_tokens: u64,
    output_tokens: u64,
    reasoning_output_tokens: u64,
    total_tokens: u64,
}

enum DeltaResolution {
    Event {
        delta: RawCodexUsage,
        next_totals: Option<RawCodexUsage>,
    },
    Baseline {
        next_totals: RawCodexUsage,
    },
}

struct CodexParseContext {
    session_id: String,
    session_cwd: Option<String>,
    current_cwd: Option<String>,
    current_model: Option<String>,
    current_turn_id: Option<String>,
    previous_totals: Option<RawCodexUsage>,
    first_message: Option<String>,
}

/// Parse one external Codex CLI rollout JSONL file using cumulative-to-delta subtraction
/// and subtracting cached input tokens from total input tokens.
pub fn parse_codex_jsonl_file(path: &Path) -> Result<ParsedUsageFile, String> {
    let file = File::open(path).map_err(|err| format!("{}: {err}", path.display()))?;
    let mut reader = BufReader::with_capacity(64 * 1024, file);
    let fallback_session_id = path
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("unknown")
        .to_owned();

    let mut ctx = CodexParseContext {
        session_id: fallback_session_id,
        session_cwd: None,
        current_cwd: None,
        current_model: None,
        current_turn_id: None,
        previous_totals: None,
        first_message: None,
    };
    let mut turns: Vec<ParsedUsageTurn> = Vec::new();
    let mut line = String::new();

    loop {
        line.clear();
        let count = reader
            .read_line(&mut line)
            .map_err(|err| format!("{}: {err}", path.display()))?;
        if count == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let Some(kind) = value.get("type").and_then(Value::as_str) else {
            continue;
        };
        let Some(payload) = value.get("payload").and_then(Value::as_object) else {
            continue;
        };
        let line_ts = value.get("timestamp").and_then(parse_timestamp_value);

        match kind {
            "session_meta" => {
                if let Some(id) = trimmed_non_empty(payload.get("id").and_then(Value::as_str)) {
                    ctx.session_id = id.to_owned();
                }
                if let Some(cwd) = trimmed_non_empty(payload.get("cwd").and_then(Value::as_str)) {
                    ctx.session_cwd = Some(cwd.to_owned());
                    if ctx.current_cwd.is_none() {
                        ctx.current_cwd = Some(cwd.to_owned());
                    }
                }
                if let Some(model) = extract_model(value.get("payload")) {
                    ctx.current_model = Some(model);
                }
            }
            "turn_context" => {
                ctx.current_turn_id =
                    trimmed_non_empty(payload.get("turn_id").and_then(Value::as_str))
                        .map(str::to_owned);
                if let Some(cwd) = trimmed_non_empty(payload.get("cwd").and_then(Value::as_str)) {
                    ctx.current_cwd = Some(cwd.to_owned());
                } else if ctx.current_cwd.is_none() {
                    ctx.current_cwd = ctx.session_cwd.clone();
                }
                if let Some(model) = extract_model(value.get("payload")) {
                    ctx.current_model = Some(model);
                }
            }
            "response_item" => {
                if ctx.first_message.is_none()
                    && payload.get("type").and_then(Value::as_str) == Some("message")
                    && payload.get("role").and_then(Value::as_str) == Some("user")
                    && let Some(content) = payload.get("content")
                {
                    ctx.first_message = extract_codex_user_text(content);
                }
            }
            "event_msg" => {
                let payload_type = payload.get("type").and_then(Value::as_str);
                if payload_type == Some("user_message") && ctx.first_message.is_none() {
                    let text = payload
                        .get("message")
                        .or_else(|| payload.get("text"))
                        .and_then(Value::as_str);
                    ctx.first_message = text.and_then(compact_title);
                    continue;
                }
                if payload_type != Some("token_count") {
                    continue;
                }
                let Some(ts) = line_ts.filter(|&t| t > 0) else {
                    continue;
                };
                let Some(info) = payload.get("info").and_then(Value::as_object) else {
                    continue;
                };
                let total_usage = info.get("total_token_usage").and_then(normalize_raw_usage);
                let last_usage = info.get("last_token_usage").and_then(normalize_raw_usage);
                let Some(resolved) =
                    resolve_codex_usage_delta(total_usage, last_usage, ctx.previous_totals)
                else {
                    continue;
                };
                let delta = match resolved {
                    DeltaResolution::Baseline { next_totals } => {
                        ctx.previous_totals = Some(next_totals);
                        continue;
                    }
                    DeltaResolution::Event { delta, next_totals } => {
                        ctx.previous_totals = next_totals;
                        delta
                    }
                };

                // Codex reports cached tokens inside `input_tokens`; subtract them so uncached
                // input and cache reads are never double-counted.
                let cached = delta.cached_input_tokens.min(delta.input_tokens);
                let cache_write = delta
                    .cache_write_input_tokens
                    .min(delta.input_tokens - cached);
                let uncached_input = delta.input_tokens - cached - cache_write;
                let output = delta.output_tokens;
                let reasoning = delta.reasoning_output_tokens;

                if uncached_input
                    .saturating_add(output)
                    .saturating_add(cached)
                    .saturating_add(cache_write)
                    == 0
                {
                    continue;
                }

                let model = extract_model(value.get("payload"))
                    .or_else(|| ctx.current_model.clone())
                    .unwrap_or_else(|| "unknown".to_owned());
                let raw_ts = value
                    .get("timestamp")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .unwrap_or_else(|| ts.to_string());
                let identity = match (&total_usage, ctx.current_turn_id.as_deref()) {
                    (Some(_), Some(turn_id)) => turn_id,
                    _ => raw_ts.as_str(),
                };
                let dedupe_key = build_codex_event_key(identity, total_usage, last_usage);
                let cwd = ctx.current_cwd.clone().or_else(|| ctx.session_cwd.clone());

                turns.push(ParsedUsageTurn {
                    timestamp_ms: ts,
                    model,
                    input: uncached_input,
                    output,
                    cache_read: cached,
                    cache_write,
                    cache_write_1h: 0,
                    reasoning,
                    cost_nano_usd: None,
                    dedupe_key: Some(dedupe_key),
                    cwd,
                });
            }
            _ => {}
        }
    }

    Ok(ParsedUsageFile {
        session_id: ctx.session_id,
        source: UsageRecordSource::Codex,
        parent_session_id: None,
        runtime_thread_ids: Vec::new(),
        cwd: ctx.current_cwd.or(ctx.session_cwd),
        first_message: ctx.first_message,
        turns,
    })
}

fn normalize_raw_usage(value: &Value) -> Option<RawCodexUsage> {
    let obj = value.as_object()?;
    let input_tokens = obj.get("input_tokens").and_then(as_u64).unwrap_or(0);
    let cached_input_tokens = obj
        .get("cached_input_tokens")
        .or_else(|| obj.get("cache_read_input_tokens"))
        .and_then(as_u64)
        .unwrap_or(0);
    let cache_write_input_tokens = obj
        .get("cache_write_input_tokens")
        .and_then(as_u64)
        .unwrap_or(0);
    let output_tokens = obj.get("output_tokens").and_then(as_u64).unwrap_or(0);
    let reasoning_output_tokens = obj
        .get("reasoning_output_tokens")
        .and_then(as_u64)
        .unwrap_or(0);
    let raw_total = obj.get("total_tokens").and_then(as_u64).unwrap_or(0);
    let total_tokens = if raw_total > 0 {
        raw_total
    } else {
        input_tokens.saturating_add(output_tokens)
    };
    Some(RawCodexUsage {
        input_tokens,
        cached_input_tokens,
        cache_write_input_tokens,
        output_tokens,
        reasoning_output_tokens,
        total_tokens,
    })
}

fn as_u64(value: &Value) -> Option<u64> {
    value
        .as_u64()
        .or_else(|| value.as_i64().and_then(|v| u64::try_from(v).ok()))
        .or_else(|| {
            value
                .as_f64()
                .filter(|v| v.is_finite() && *v >= 0.0)
                .map(|v| v.floor() as u64)
        })
}

fn subtract_raw_usage(current: RawCodexUsage, previous: RawCodexUsage) -> RawCodexUsage {
    RawCodexUsage {
        input_tokens: current.input_tokens.saturating_sub(previous.input_tokens),
        cached_input_tokens: current
            .cached_input_tokens
            .saturating_sub(previous.cached_input_tokens),
        cache_write_input_tokens: current
            .cache_write_input_tokens
            .saturating_sub(previous.cache_write_input_tokens),
        output_tokens: current.output_tokens.saturating_sub(previous.output_tokens),
        reasoning_output_tokens: current
            .reasoning_output_tokens
            .saturating_sub(previous.reasoning_output_tokens),
        total_tokens: current.total_tokens.saturating_sub(previous.total_tokens),
    }
}

fn add_raw_usage(left: RawCodexUsage, right: RawCodexUsage) -> RawCodexUsage {
    RawCodexUsage {
        input_tokens: left.input_tokens.saturating_add(right.input_tokens),
        cached_input_tokens: left
            .cached_input_tokens
            .saturating_add(right.cached_input_tokens),
        cache_write_input_tokens: left
            .cache_write_input_tokens
            .saturating_add(right.cache_write_input_tokens),
        output_tokens: left.output_tokens.saturating_add(right.output_tokens),
        reasoning_output_tokens: left
            .reasoning_output_tokens
            .saturating_add(right.reasoning_output_tokens),
        total_tokens: left.total_tokens.saturating_add(right.total_tokens),
    }
}

fn raw_usage_equals(left: RawCodexUsage, right: RawCodexUsage) -> bool {
    left.input_tokens == right.input_tokens
        && left.cached_input_tokens == right.cached_input_tokens
        && left.cache_write_input_tokens == right.cache_write_input_tokens
        && left.output_tokens == right.output_tokens
        && left.reasoning_output_tokens == right.reasoning_output_tokens
}

fn raw_usage_is_monotonic(current: RawCodexUsage, previous: RawCodexUsage) -> bool {
    current.input_tokens >= previous.input_tokens
        && current.cached_input_tokens >= previous.cached_input_tokens
        && current.cache_write_input_tokens >= previous.cache_write_input_tokens
        && current.output_tokens >= previous.output_tokens
        && current.reasoning_output_tokens >= previous.reasoning_output_tokens
}

fn raw_usage_magnitude(usage: RawCodexUsage) -> u128 {
    u128::from(usage.input_tokens)
        + u128::from(usage.cached_input_tokens)
        + u128::from(usage.cache_write_input_tokens)
        + u128::from(usage.output_tokens)
        + u128::from(usage.reasoning_output_tokens)
}

fn looks_like_stale_regression(
    current: RawCodexUsage,
    previous: RawCodexUsage,
    last: RawCodexUsage,
) -> bool {
    let previous_total = raw_usage_magnitude(previous);
    let current_total = raw_usage_magnitude(current);
    let last_total = raw_usage_magnitude(last);
    if previous_total == 0 || current_total == 0 || last_total == 0 {
        return false;
    }
    current_total * 100 >= previous_total * 98 || current_total + last_total * 2 >= previous_total
}

fn resolve_codex_usage_delta(
    total_usage: Option<RawCodexUsage>,
    last_usage: Option<RawCodexUsage>,
    previous_totals: Option<RawCodexUsage>,
) -> Option<DeltaResolution> {
    match (total_usage, last_usage, previous_totals) {
        (Some(total), Some(last), Some(prev)) => {
            if raw_usage_equals(total, prev) {
                return None;
            }
            if !raw_usage_is_monotonic(total, prev)
                && looks_like_stale_regression(total, prev, last)
            {
                return None;
            }
            Some(DeltaResolution::Event {
                delta: last,
                next_totals: Some(total),
            })
        }
        (Some(total), Some(last), None) => Some(DeltaResolution::Event {
            delta: last,
            next_totals: Some(total),
        }),
        (Some(total), None, Some(prev)) => {
            if raw_usage_equals(total, prev) {
                return None;
            }
            if !raw_usage_is_monotonic(total, prev) {
                return Some(DeltaResolution::Baseline { next_totals: total });
            }
            Some(DeltaResolution::Event {
                delta: subtract_raw_usage(total, prev),
                next_totals: Some(total),
            })
        }
        (Some(total), None, None) => Some(DeltaResolution::Event {
            delta: total,
            next_totals: Some(total),
        }),
        (None, Some(last), Some(prev)) => Some(DeltaResolution::Event {
            delta: last,
            next_totals: Some(add_raw_usage(prev, last)),
        }),
        (None, Some(last), None) => Some(DeltaResolution::Event {
            delta: last,
            next_totals: None,
        }),
        (None, None, _) => None,
    }
}

fn build_codex_event_key(
    identity: &str,
    total_usage: Option<RawCodexUsage>,
    last_usage: Option<RawCodexUsage>,
) -> String {
    fn tuple_of(usage: Option<RawCodexUsage>) -> String {
        match usage {
            Some(u) => format!(
                "{},{},{},{},{},{}",
                u.input_tokens,
                u.cached_input_tokens,
                u.cache_write_input_tokens,
                u.output_tokens,
                u.reasoning_output_tokens,
                u.total_tokens
            ),
            None => String::new(),
        }
    }
    format!(
        "{identity}|{}|{}",
        tuple_of(total_usage),
        tuple_of(last_usage)
    )
}

fn extract_model(value: Option<&Value>) -> Option<String> {
    let obj = value?.as_object()?;
    for key in ["model", "model_name"] {
        if let Some(m) = trimmed_non_empty(obj.get(key).and_then(Value::as_str)) {
            return Some(m.to_owned());
        }
    }
    if let Some(info) = obj.get("info").and_then(Value::as_object) {
        for key in ["model", "model_name"] {
            if let Some(m) = trimmed_non_empty(info.get(key).and_then(Value::as_str)) {
                return Some(m.to_owned());
            }
        }
        if let Some(meta) = info.get("metadata").and_then(Value::as_object)
            && let Some(m) = trimmed_non_empty(meta.get("model").and_then(Value::as_str))
        {
            return Some(m.to_owned());
        }
    }
    if let Some(meta) = obj.get("metadata").and_then(Value::as_object)
        && let Some(m) = trimmed_non_empty(meta.get("model").and_then(Value::as_str))
    {
        return Some(m.to_owned());
    }
    None
}

fn extract_codex_user_text(content: &Value) -> Option<String> {
    match content {
        Value::String(s) => compact_title(s),
        Value::Array(items) => {
            let mut joined = String::new();
            for item in items {
                let text = item
                    .get("text")
                    .or_else(|| item.get("input_text"))
                    .and_then(Value::as_str);
                if let Some(text) = text {
                    let trimmed = text.trim();
                    if !trimmed.is_empty() {
                        if !joined.is_empty() {
                            joined.push(' ');
                        }
                        joined.push_str(trimmed);
                    }
                }
            }
            compact_title(&joined)
        }
        _ => None,
    }
}
