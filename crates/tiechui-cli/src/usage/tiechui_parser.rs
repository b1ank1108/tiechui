//! Parser for Tiechui native, external-runtime, Bot, and subagent JSONL session files.

use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::Path;

use serde_json::Value;
use tiechui_model::{Content, Role, Usage};
use tiechui_session::{Entry, EntryKind, FORMAT_VERSION, Header, strip_pasted_text_envelopes};

use super::types::{ParsedUsageFile, ParsedUsageTurn, UsageRecordSource};

const RUNTIME_THREAD_ENTRY: &str = "runtime.thread";
const RUNTIME_TURN_END_ENTRY: &str = "runtime.turn_end";
const FAILED_SUMMARY_USAGE_KIND: &str = "failed_summary_usage";
const MAX_TITLE_CHARS: usize = 96;

/// Parse one Tiechui JSONL session file (either under `sessions/` or `state/subagents/sessions/`).
pub fn parse_tiechui_session_file(
    path: &Path,
    is_subagent: bool,
) -> Result<ParsedUsageFile, String> {
    let file = File::open(path).map_err(|err| format!("{}: {err}", path.display()))?;
    let mut reader = BufReader::with_capacity(64 * 1024, file);
    let mut line = Vec::new();
    let header_bytes = reader
        .read_until(b'\n', &mut line)
        .map_err(|err| format!("{}: {err}", path.display()))?;
    if header_bytes == 0 {
        return Err(format!("{}: empty session file", path.display()));
    }
    let header: Header = serde_json::from_slice(&line)
        .map_err(|err| format!("{}: invalid session header: {err}", path.display()))?;
    if header.format_version != FORMAT_VERSION || header.id.is_empty() {
        return Err(format!(
            "{}: unsupported format_version {} or empty session id",
            path.display(),
            header.format_version
        ));
    }

    let source = source_for_runtime(header.runtime.as_deref());
    let parent_session_id = is_subagent
        .then(|| resolve_subagent_parent_id(path, header.parent_session.as_deref()))
        .flatten();

    let mut active_model: Option<String> = None;
    let mut first_message: Option<String> = None;
    let mut runtime_thread_ids: Vec<String> = Vec::new();
    let mut turns: Vec<ParsedUsageTurn> = Vec::new();
    let mut request_index: HashMap<String, usize> = HashMap::new();

    loop {
        line.clear();
        let count = reader
            .read_until(b'\n', &mut line)
            .map_err(|err| format!("{}: {err}", path.display()))?;
        if count == 0 {
            break;
        }
        let Ok(entry) = serde_json::from_slice::<Entry>(&line) else {
            continue;
        };
        let timestamp_ms = if entry.timestamp > 0 {
            entry.timestamp
        } else {
            header.created_at
        };

        match entry.kind {
            EntryKind::ModelChange { model } => {
                if let Some(display) = tiechui_core::model_display_id(&model) {
                    active_model = Some(display);
                }
            }
            EntryKind::Message { message, model, .. } => {
                if message.role == Role::User && first_message.is_none() {
                    first_message = extract_user_title(&message.content);
                }
                if message.role == Role::Assistant
                    && let Some(display) = model.as_ref().and_then(tiechui_core::model_display_id)
                {
                    active_model = Some(display);
                }
            }
            EntryKind::Usage {
                usage,
                model,
                request_id,
                ..
            } => {
                let resolved_model = model
                    .as_ref()
                    .and_then(tiechui_core::model_display_id)
                    .or_else(|| active_model.clone())
                    .unwrap_or_else(|| "unknown".to_owned());
                if resolved_model != "unknown" {
                    active_model = Some(resolved_model.clone());
                }
                if is_zero_usage(usage) {
                    continue;
                }
                let turn = usage_to_turn(timestamp_ms, resolved_model, usage);
                let req_key = request_id.as_deref().unwrap_or(&entry.id);
                if let Some(&idx) = request_index.get(req_key) {
                    turns[idx] = turn;
                } else {
                    let idx = turns.len();
                    turns.push(turn);
                    request_index.insert(req_key.to_owned(), idx);
                }
            }
            EntryKind::Compaction {
                usage: Some(usage), ..
            } if !is_zero_usage(usage) => {
                let model = active_model.clone().unwrap_or_else(|| "unknown".to_owned());
                turns.push(usage_to_turn(timestamp_ms, model, usage));
            }
            EntryKind::Custom { kind, data } => {
                handle_custom_entry(
                    &kind,
                    &data,
                    timestamp_ms,
                    &mut active_model,
                    &mut runtime_thread_ids,
                    &mut turns,
                );
            }
            _ => {}
        }
    }

    Ok(ParsedUsageFile {
        session_id: header.id,
        source,
        parent_session_id,
        runtime_thread_ids,
        cwd: Some(header.cwd.to_string_lossy().into_owned()),
        first_message,
        turns,
    })
}

fn handle_custom_entry(
    kind: &str,
    data: &Value,
    timestamp_ms: u64,
    active_model: &mut Option<String>,
    runtime_thread_ids: &mut Vec<String>,
    turns: &mut Vec<ParsedUsageTurn>,
) {
    match kind {
        RUNTIME_THREAD_ENTRY => {
            if let Some(id) = data
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                && !runtime_thread_ids.iter().any(|existing| existing == id)
            {
                runtime_thread_ids.push(id.to_owned());
            }
        }
        RUNTIME_TURN_END_ENTRY => {
            if let Some(model) = data
                .get("model")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                *active_model = Some(model.to_owned());
                if let Some(last) = turns.last_mut()
                    && last.model == "unknown"
                {
                    last.model = model.to_owned();
                }
            }
        }
        FAILED_SUMMARY_USAGE_KIND => {
            if let Ok(usage) = serde_json::from_value::<Usage>(data.clone())
                && !is_zero_usage(usage)
            {
                let model = active_model.clone().unwrap_or_else(|| "unknown".to_owned());
                turns.push(usage_to_turn(timestamp_ms, model, usage));
            }
        }
        _ => {}
    }
}

fn usage_to_turn(timestamp_ms: u64, model: String, usage: Usage) -> ParsedUsageTurn {
    ParsedUsageTurn {
        timestamp_ms,
        model,
        input: usage.input,
        output: usage.output,
        cache_read: usage.cache_read,
        cache_write: usage.cache_write,
        cache_write_1h: usage.cache_write_1h.min(usage.cache_write),
        reasoning: usage.reasoning,
        cost_nano_usd: usage.cost_nano_usd,
        dedupe_key: None,
        cwd: None,
    }
}

fn is_zero_usage(usage: Usage) -> bool {
    usage.input == 0 && usage.output == 0 && usage.cache_read == 0 && usage.cache_write == 0
}

fn source_for_runtime(runtime: Option<&str>) -> UsageRecordSource {
    match runtime {
        Some("claude") => UsageRecordSource::Claude,
        Some("codex") => UsageRecordSource::Codex,
        Some("agy") => UsageRecordSource::Agy,
        _ => UsageRecordSource::Tiechui,
    }
}

fn resolve_subagent_parent_id(path: &Path, header_parent: Option<&Path>) -> Option<String> {
    if let Some(parent_dir) = path.parent()
        && let Some(grandparent) = parent_dir.parent()
        && grandparent.file_name().is_some_and(|n| n == "sessions")
        && let Some(parent_id) = parent_dir
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|s| !s.is_empty())
    {
        return Some(parent_id.to_owned());
    }
    header_parent
        .and_then(Path::file_stem)
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn extract_user_title(content: &[Content]) -> Option<String> {
    let mut joined = String::new();
    for part in content {
        if let Content::Text { text, .. } = part {
            let stripped = strip_pasted_text_envelopes(text);
            let trimmed = stripped.trim();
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

pub(crate) fn compact_title(raw: &str) -> Option<String> {
    let mut out = String::new();
    let mut prev_space = true;
    for ch in raw.chars() {
        if ch.is_whitespace() || ch.is_control() {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch);
            prev_space = false;
        }
    }
    let trimmed = out.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut chars = trimmed.chars();
    let truncated: String = chars.by_ref().take(MAX_TITLE_CHARS).collect();
    if chars.next().is_some() {
        Some(format!("{}…", truncated.trim_end()))
    } else {
        Some(truncated)
    }
}
