//! Parser for external Claude Code JSONL logs (`~/.claude/projects` and `~/.claude/transcripts`).

use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::Path;

use serde::Deserialize;
use serde_json::Value;

use super::tiechui_parser::compact_title;
use super::time::parse_iso8601_to_unix_ms;
use super::types::{ParsedUsageFile, ParsedUsageTurn, UsageRecordSource};

#[derive(Deserialize)]
struct ClaudeLine {
    #[serde(rename = "type")]
    kind: Option<String>,
    #[serde(rename = "sessionId")]
    session_id: Option<String>,
    timestamp: Option<Value>,
    cwd: Option<String>,
    #[serde(rename = "requestId")]
    request_id: Option<String>,
    uuid: Option<String>,
    #[serde(rename = "costUSD")]
    cost_usd: Option<f64>,
    summary: Option<String>,
    message: Option<ClaudeMessage>,
}

#[derive(Deserialize)]
struct ClaudeMessage {
    id: Option<String>,
    model: Option<String>,
    content: Option<Value>,
    usage: Option<ClaudeUsage>,
}

#[derive(Deserialize)]
struct ClaudeUsage {
    #[serde(default)]
    input_tokens: u64,
    #[serde(default)]
    output_tokens: u64,
    #[serde(default)]
    cache_read_input_tokens: u64,
    #[serde(default)]
    cache_creation_input_tokens: u64,
    cache_creation: Option<ClaudeCacheCreation>,
    output_tokens_details: Option<ClaudeOutputDetails>,
}

#[derive(Deserialize)]
struct ClaudeCacheCreation {
    #[serde(default)]
    ephemeral_5m_input_tokens: u64,
    #[serde(default)]
    ephemeral_1h_input_tokens: u64,
}

#[derive(Deserialize)]
struct ClaudeOutputDetails {
    #[serde(default)]
    thinking_tokens: u64,
}

/// Parse one external Claude Code JSONL transcript or project session file.
pub fn parse_claude_jsonl_file(path: &Path) -> Result<ParsedUsageFile, String> {
    let file = File::open(path).map_err(|err| format!("{}: {err}", path.display()))?;
    let mut reader = BufReader::with_capacity(64 * 1024, file);
    let fallback_session_id = if path
        .parent()
        .and_then(Path::file_name)
        .is_some_and(|n| n == "subagents")
    {
        path.parent()
            .and_then(Path::parent)
            .and_then(Path::file_name)
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
    } else {
        None
    }
    .or_else(|| {
        path.file_stem()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
    })
    .unwrap_or("unknown")
    .to_owned();

    let mut session_id: Option<String> = None;
    let mut latest_cwd: Option<String> = None;
    let mut first_message: Option<String> = None;
    let mut turns: Vec<ParsedUsageTurn> = Vec::new();
    let mut dedupe_index: HashMap<String, usize> = HashMap::new();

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
        if !trimmed.contains("\"assistant\"")
            && !trimmed.contains("\"user\"")
            && !trimmed.contains("\"summary\"")
        {
            continue;
        }
        let Ok(parsed) = serde_json::from_str::<ClaudeLine>(trimmed) else {
            continue;
        };
        if let Some(sid) = trimmed_non_empty(parsed.session_id.as_deref())
            && session_id.is_none()
        {
            session_id = Some(sid.to_owned());
        }
        if let Some(cwd) = trimmed_non_empty(parsed.cwd.as_deref()) {
            latest_cwd = Some(cwd.to_owned());
        }
        let ts = parsed.timestamp.as_ref().and_then(parse_timestamp_value);

        match parsed.kind.as_deref() {
            Some("summary") => {
                if first_message.is_none()
                    && let Some(text) = parsed.summary.as_deref().and_then(compact_title)
                {
                    first_message = Some(text);
                }
            }
            Some("user") => {
                if first_message.is_none()
                    && let Some(msg) = parsed.message.as_ref()
                    && let Some(content) = msg.content.as_ref()
                {
                    first_message = extract_claude_user_text(content);
                }
            }
            Some("assistant") => {
                let Some(ts) = ts.filter(|&t| t > 0) else {
                    continue;
                };
                let Some(message) = parsed.message.as_ref() else {
                    continue;
                };
                let Some(usage) = message.usage.as_ref() else {
                    continue;
                };
                let ephemeral_5m = usage
                    .cache_creation
                    .as_ref()
                    .map_or(0, |c| c.ephemeral_5m_input_tokens);
                let ephemeral_1h = usage
                    .cache_creation
                    .as_ref()
                    .map_or(0, |c| c.ephemeral_1h_input_tokens);
                let cache_write = if usage.cache_creation_input_tokens > 0 {
                    usage.cache_creation_input_tokens
                } else {
                    ephemeral_5m.saturating_add(ephemeral_1h)
                };
                let cache_write_1h = ephemeral_1h.min(cache_write);
                let input = usage.input_tokens;
                let output = usage.output_tokens;
                let cache_read = usage.cache_read_input_tokens;
                let reasoning = usage
                    .output_tokens_details
                    .as_ref()
                    .map_or(0, |d| d.thinking_tokens);

                if input
                    .saturating_add(output)
                    .saturating_add(cache_read)
                    .saturating_add(cache_write)
                    == 0
                {
                    continue;
                }

                let model = trimmed_non_empty(message.model.as_deref())
                    .unwrap_or("unknown")
                    .to_owned();
                let dedupe_key = build_claude_dedupe_key(
                    message.id.as_deref(),
                    parsed.request_id.as_deref(),
                    parsed.uuid.as_deref(),
                );
                let cost_nano_usd = parsed
                    .cost_usd
                    .filter(|c| c.is_finite() && *c >= 0.0)
                    .map(|c| (c * 1_000_000_000.0).round() as u64);
                let turn_cwd = trimmed_non_empty(parsed.cwd.as_deref())
                    .map(str::to_owned)
                    .or_else(|| latest_cwd.clone());

                let turn = ParsedUsageTurn {
                    timestamp_ms: ts,
                    model,
                    input,
                    output,
                    cache_read,
                    cache_write,
                    cache_write_1h,
                    reasoning,
                    cost_nano_usd,
                    dedupe_key: dedupe_key.clone(),
                    cwd: turn_cwd,
                };

                if let Some(key) = dedupe_key {
                    if let Some(&idx) = dedupe_index.get(&key) {
                        merge_streaming_turn(&mut turns[idx], turn);
                    } else {
                        let idx = turns.len();
                        turns.push(turn);
                        dedupe_index.insert(key, idx);
                    }
                } else {
                    turns.push(turn);
                }
            }
            _ => {}
        }
    }

    Ok(ParsedUsageFile {
        session_id: session_id.unwrap_or(fallback_session_id),
        source: UsageRecordSource::Claude,
        parent_session_id: None,
        runtime_thread_ids: Vec::new(),
        cwd: latest_cwd,
        first_message,
        turns,
    })
}

fn merge_streaming_turn(existing: &mut ParsedUsageTurn, incoming: ParsedUsageTurn) {
    existing.timestamp_ms = existing.timestamp_ms.max(incoming.timestamp_ms);
    if incoming.model != "unknown" {
        existing.model = incoming.model;
    }
    if incoming.cwd.is_some() {
        existing.cwd = incoming.cwd;
    }
    existing.input = existing.input.max(incoming.input);
    existing.output = existing.output.max(incoming.output);
    existing.cache_read = existing.cache_read.max(incoming.cache_read);
    existing.cache_write = existing.cache_write.max(incoming.cache_write);
    existing.cache_write_1h = existing
        .cache_write_1h
        .max(incoming.cache_write_1h)
        .min(existing.cache_write);
    existing.reasoning = existing.reasoning.max(incoming.reasoning);
    if incoming.cost_nano_usd.is_some() {
        existing.cost_nano_usd = incoming.cost_nano_usd;
    }
}

fn build_claude_dedupe_key(
    message_id: Option<&str>,
    request_id: Option<&str>,
    uuid: Option<&str>,
) -> Option<String> {
    let msg = trimmed_non_empty(message_id);
    let req = trimmed_non_empty(request_id);
    match (msg, req) {
        (Some(m), Some(r)) => Some(format!("{m}:{r}")),
        (Some(m), None) => Some(format!("msg:{m}")),
        (None, Some(r)) => Some(format!("req:{r}")),
        (None, None) => trimmed_non_empty(uuid).map(|u| format!("uuid:{u}")),
    }
}

fn extract_claude_user_text(content: &Value) -> Option<String> {
    match content {
        Value::String(text) => compact_title(text),
        Value::Array(blocks) => {
            let mut joined = String::new();
            for block in blocks {
                if block.get("type").and_then(Value::as_str) == Some("text")
                    && let Some(text) = block.get("text").and_then(Value::as_str)
                {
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

pub(crate) fn parse_timestamp_value(value: &Value) -> Option<u64> {
    match value {
        Value::String(s) => parse_iso8601_to_unix_ms(s),
        Value::Number(n) => n.as_u64(),
        _ => None,
    }
}

pub(crate) fn trimmed_non_empty(raw: Option<&str>) -> Option<&str> {
    raw.map(str::trim).filter(|s| !s.is_empty())
}
