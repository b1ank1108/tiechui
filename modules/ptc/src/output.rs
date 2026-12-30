use std::borrow::Cow;
use std::collections::HashMap;
use std::io::{self, Write};

use tiechui_module_api::{
    ToolError, ToolOutput,
    model::Content,
    protocol::{ProgramCallState, ProgramRun, ShellState},
    serde_json::{self, Map, Value, json},
    tools::output::{OutputAccumulator, is_equivalent_text_fallback},
};

pub const TASK_POLLING_NO_PROGRESS_CODE: &str = "TASK_POLLING_NO_PROGRESS";
const NO_PROGRESS_POLL_LIMIT: u32 = 3;
const MAX_SAFE_JS_INT: i128 = (1_i128 << 53) - 1;

pub(super) struct ShellOutputPoll {
    task_id: String,
    state: ShellState,
    cursor: u64,
    has_output: bool,
}

impl ShellOutputPoll {
    pub(super) fn extract(name: &str, output: &ToolOutput, is_mcp: bool) -> Option<Self> {
        if name != "shell_output" || is_mcp || output.is_error {
            return None;
        }
        let structured = output.structured_content.as_ref()?.as_object()?;
        parse_shell_poll(structured, output.details.as_ref())
    }
}

fn parse_shell_poll(
    structured: &Map<String, Value>,
    details: Option<&Value>,
) -> Option<ShellOutputPoll> {
    let task_id = structured
        .get("task_id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())?
        .to_owned();
    let state: ShellState = serde_json::from_value(structured.get("state")?.clone()).ok()?;
    let cursor = structured.get("cursor").and_then(Value::as_u64)?;
    let has_output = shell_has_output(structured, details);
    Some(ShellOutputPoll {
        task_id,
        state,
        cursor,
        has_output,
    })
}

fn shell_has_output(structured: &Map<String, Value>, details: Option<&Value>) -> bool {
    details
        .and_then(|details| details.get("shell"))
        .and_then(|shell| shell.get("new_output"))
        .and_then(Value::as_bool)
        .or_else(|| {
            structured
                .get("output")
                .and_then(Value::as_str)
                .map(|text| !text.is_empty())
        })
        .unwrap_or(false)
}

#[derive(Clone, Copy)]
struct PollStreak {
    state: ShellState,
    cursor: u64,
    no_progress: u32,
}

impl PollStreak {
    fn advance(prev: Option<Self>, poll: &ShellOutputPoll) -> Self {
        match prev {
            None => Self {
                state: poll.state,
                cursor: poll.cursor,
                no_progress: u32::from(!poll.has_output),
            },
            Some(prev) if poll.cursor > prev.cursor => Self {
                state: poll.state,
                cursor: poll.cursor,
                no_progress: 0,
            },
            Some(prev) if poll.state != prev.state => Self {
                state: poll.state,
                cursor: prev.cursor,
                no_progress: 1,
            },
            Some(prev) => Self {
                state: prev.state,
                cursor: prev.cursor,
                no_progress: prev.no_progress.saturating_add(1),
            },
        }
    }
}

#[derive(Default)]
pub(super) struct ShellOutputPollGuard {
    streaks: HashMap<String, PollStreak>,
}

impl ShellOutputPollGuard {
    pub(super) fn apply(
        &mut self,
        state: &mut ProgramCallState,
        reply: &mut super::Reply,
        poll: Option<ShellOutputPoll>,
    ) {
        let Some(poll) = poll else {
            return;
        };
        let Some(error) = self.observe(poll) else {
            return;
        };
        if *state == ProgramCallState::Completed {
            *state = ProgramCallState::Failed;
            reply.error = true;
            reply.structured = false;
            reply.payload = error;
        }
    }

    fn observe(&mut self, poll: ShellOutputPoll) -> Option<String> {
        if !poll.state.active() {
            self.streaks.remove(&poll.task_id);
            return None;
        }
        let next = PollStreak::advance(self.streaks.get(&poll.task_id).copied(), &poll);
        self.streaks.insert(poll.task_id.clone(), next);
        (next.no_progress >= NO_PROGRESS_POLL_LIMIT)
            .then(|| polling_no_progress_error(&poll, next.no_progress))
    }
}

fn polling_no_progress_error(poll: &ShellOutputPoll, count: u32) -> String {
    format!(
        "{TASK_POLLING_NO_PROGRESS_CODE}: Task {} is still {} (cursor {}) with no new output after {count} consecutive shell_output reads in this run_code call. Background tasks automatically notify you when they finish; do not poll in a loop. Exit run_code now and wait for the completion notification.",
        poll.task_id,
        poll.state.label(),
        poll.cursor,
    )
}

fn format_image_placeholder(mime_type: &str, data: &str) -> String {
    let padding = data.bytes().rev().take_while(|&b| b == b'=').count();
    let bytes = (data.len() * 3 / 4).saturating_sub(padding);
    format!("[image: {mime_type}, {bytes} bytes]")
}

fn content_piece(part: &Content) -> Option<Cow<'_, str>> {
    match part {
        Content::Text { text, .. } => Some(Cow::Borrowed(text)),
        Content::Image { mime_type, data } => {
            Some(Cow::Owned(format_image_placeholder(mime_type, data)))
        }
        _ => None,
    }
}

#[cfg(test)]
pub(super) fn text(output: &ToolOutput) -> String {
    output
        .content
        .iter()
        .filter_map(content_piece)
        .collect::<Vec<_>>()
        .join("\n")
}

fn text_bounded(output: &ToolOutput, limit: usize) -> Option<String> {
    let mut out = String::new();
    let mut first = true;
    for piece in output.content.iter().filter_map(content_piece) {
        let extra = piece.len() + usize::from(!first);
        if out.len().saturating_add(extra) > limit {
            return None;
        }
        if !first {
            out.push('\n');
        }
        out.push_str(&piece);
        first = false;
    }
    Some(out)
}

fn exceeded_error(name: &str) -> String {
    format!(
        "{name} has already executed, but its result exceeds 1 MiB and cannot be passed to JavaScript"
    )
}

struct BoundedWriter {
    buf: Vec<u8>,
    limit: usize,
    exceeded: bool,
}

impl BoundedWriter {
    fn new(limit: usize) -> Self {
        Self {
            buf: Vec::new(),
            limit,
            exceeded: false,
        }
    }

    fn write_bytes(&mut self, bytes: &[u8]) -> Result<(), String> {
        self.write_all(bytes).map_err(|error| error.to_string())
    }
}

impl Write for BoundedWriter {
    fn write(&mut self, chunk: &[u8]) -> io::Result<usize> {
        if self.buf.len().saturating_add(chunk.len()) > self.limit {
            self.exceeded = true;
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "output size limit exceeded",
            ));
        }
        self.buf.extend_from_slice(chunk);
        Ok(chunk.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

enum StructuredPayload<'a> {
    Direct(&'a Value),
    Envelope {
        structured: &'a Value,
        extra: Option<&'a Value>,
        appended: &'a [Content],
    },
}

impl<'a> StructuredPayload<'a> {
    fn structured(&self) -> &'a Value {
        match self {
            Self::Direct(value)
            | Self::Envelope {
                structured: value, ..
            } => value,
        }
    }

    fn extra(&self) -> Option<&'a Value> {
        match self {
            Self::Direct(_) => None,
            Self::Envelope { extra, .. } => *extra,
        }
    }
}

fn find_unsafe_js_int(root: &Value) -> Option<i128> {
    let mut stack = vec![root];
    while let Some(value) = stack.pop() {
        match value {
            Value::Number(n) => {
                if let Some(i) = n.as_i128()
                    && i.unsigned_abs() > MAX_SAFE_JS_INT as u128
                {
                    return Some(i);
                }
            }
            Value::Array(items) => stack.extend(items.iter().rev()),
            Value::Object(map) => stack.extend(map.values()),
            _ => {}
        }
    }
    None
}

fn check_safe_js_ints(name: &str, payload: &StructuredPayload<'_>) -> Result<(), String> {
    let unsafe_int = find_unsafe_js_int(payload.structured())
        .or_else(|| payload.extra().and_then(find_unsafe_js_int));
    if let Some(i) = unsafe_int {
        return Err(format!(
            "{name} has already executed, but its structured result contains an integer ({i}) outside JavaScript's safe integer range and cannot be passed losslessly to JavaScript"
        ));
    }
    Ok(())
}

fn write_sep(writer: &mut BoundedWriter, first: &mut bool) -> Result<(), String> {
    if !*first {
        writer.write_bytes(b",")?;
    }
    *first = false;
    Ok(())
}

fn write_json_item(
    writer: &mut BoundedWriter,
    first: &mut bool,
    value: &Value,
) -> Result<(), String> {
    write_sep(writer, first)?;
    serde_json::to_writer(writer, value).map_err(|error| error.to_string())
}

fn write_text_block(
    writer: &mut BoundedWriter,
    first: &mut bool,
    text: &str,
) -> Result<(), String> {
    write_sep(writer, first)?;
    writer.write_bytes(br#"{"type":"text","text":"#)?;
    serde_json::to_writer(&mut *writer, text).map_err(|error| error.to_string())?;
    writer.write_bytes(b"}")
}

fn write_extra_content(
    writer: &mut BoundedWriter,
    first: &mut bool,
    extra: Option<&Value>,
) -> Result<(), String> {
    match extra {
        Some(Value::Array(items)) => {
            for item in items {
                write_json_item(writer, first, item)?;
            }
        }
        Some(other) => write_json_item(writer, first, other)?,
        None => {}
    }
    Ok(())
}

fn write_appended_content(
    writer: &mut BoundedWriter,
    first: &mut bool,
    appended: &[Content],
) -> Result<(), String> {
    for part in appended {
        if let Some(piece) = content_piece(part) {
            write_text_block(writer, first, &piece)?;
        }
    }
    Ok(())
}

fn write_merged_content(
    writer: &mut BoundedWriter,
    extra: Option<&Value>,
    appended: &[Content],
) -> Result<(), String> {
    if appended.is_empty()
        && let Some(extra) = extra
    {
        return serde_json::to_writer(writer, extra).map_err(|error| error.to_string());
    }
    writer.write_bytes(b"[")?;
    let mut first = true;
    write_extra_content(writer, &mut first, extra)?;
    write_appended_content(writer, &mut first, appended)?;
    writer.write_bytes(b"]")
}

fn write_structured_payload(
    writer: &mut BoundedWriter,
    payload: &StructuredPayload<'_>,
) -> Result<(), String> {
    match payload {
        StructuredPayload::Direct(value) => {
            serde_json::to_writer(writer, value).map_err(|error| error.to_string())
        }
        StructuredPayload::Envelope {
            structured,
            extra,
            appended,
        } => {
            writer.write_bytes(br#"{"structuredContent":"#)?;
            serde_json::to_writer(&mut *writer, structured).map_err(|error| error.to_string())?;
            writer.write_bytes(br#","content":"#)?;
            write_merged_content(writer, *extra, appended)?;
            writer.write_bytes(b"}")
        }
    }
}

fn serialize_bounded(
    name: &str,
    payload: &StructuredPayload<'_>,
    limit: usize,
) -> Result<String, String> {
    let mut writer = BoundedWriter::new(limit);
    match write_structured_payload(&mut writer, payload) {
        Ok(()) => String::from_utf8(writer.buf)
            .map_err(|error| format!("Failed to serialize structured MCP result: {error}")),
        Err(_) if writer.exceeded => Err(exceeded_error(name)),
        Err(error) => Err(format!(
            "Failed to serialize structured MCP result: {error}"
        )),
    }
}

pub(super) fn resolve_reply(
    name: &str,
    output: &ToolOutput,
    is_mcp: bool,
) -> Result<(String, bool), String> {
    if let Some(payload) = mcp_structured_payload(output, is_mcp) {
        check_safe_js_ints(name, &payload)?;
        let json = serialize_bounded(name, &payload, super::MAX_RESULT)?;
        return Ok((json, true));
    }
    let plain = text_bounded(output, super::MAX_RESULT).ok_or_else(|| exceeded_error(name))?;
    if output.is_error {
        Err(plain)
    } else {
        Ok((plain, false))
    }
}

fn appended_content_blocks(output: &ToolOutput) -> &[Content] {
    let Some(base) = output
        .details
        .as_ref()
        .and_then(|details| details.get("contentBlockCount"))
        .and_then(Value::as_u64)
        .and_then(|count| usize::try_from(count).ok())
    else {
        return &[];
    };
    output.content.get(base..).unwrap_or(&[])
}

fn mcp_structured_payload(output: &ToolOutput, is_mcp: bool) -> Option<StructuredPayload<'_>> {
    if output.is_error || !is_mcp {
        return None;
    }
    let envelope = output.structured_content.as_ref()?.as_object()?;
    let structured = envelope.get("structuredContent")?;
    let extra = envelope
        .get("content")
        .filter(|content| has_non_equivalent_content(structured, content));
    let appended = appended_content_blocks(output);
    let has_appended = appended.iter().any(|part| content_piece(part).is_some());
    if extra.is_none() && !has_appended {
        Some(StructuredPayload::Direct(structured))
    } else {
        Some(StructuredPayload::Envelope {
            structured,
            extra,
            appended: if has_appended { appended } else { &[] },
        })
    }
}

fn has_non_equivalent_content(structured: &Value, content: &Value) -> bool {
    if content.is_null() {
        return false;
    }
    let Some(blocks) = content.as_array() else {
        return true;
    };
    if blocks.is_empty() {
        return false;
    }
    !is_equivalent_text_fallback(structured, content)
}

fn shorten(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        text.into()
    } else {
        text.chars()
            .take(limit.saturating_sub(1))
            .chain(['…'])
            .collect()
    }
}

pub(super) fn arguments(mut value: Value) -> Value {
    match &mut value {
        Value::String(text) => *text = shorten(text, 200),
        Value::Array(items) => {
            for item in items {
                *item = arguments(item.take());
            }
        }
        Value::Object(fields) => {
            for item in fields.values_mut() {
                *item = arguments(item.take());
            }
        }
        _ => {}
    }
    value
}

pub(super) fn finish(
    result: super::engine::Result,
    record: ProgramRun,
    abandoned: usize,
) -> Result<ToolOutput, ToolError> {
    let is_error = result.value.is_err();
    let mut parts = Vec::new();
    match result.value {
        Ok(Some(value)) if !value.is_empty() => parts.push(value),
        Err(error) => parts.push(error),
        _ => {}
    }
    if !result.console.is_empty() {
        parts.push(format!("console:\n{}", result.console));
    }
    let succeeded = record
        .calls
        .iter()
        .filter(|call| call.state == ProgramCallState::Completed)
        .count();
    let failed: Vec<_> = record
        .calls
        .iter()
        .filter(|call| call.state == ProgramCallState::Failed)
        .collect();
    let cancelled = record
        .calls
        .iter()
        .filter(|call| call.state == ProgramCallState::Cancelled)
        .count();
    let mut summary = format!("tool calls: {succeeded} succeeded");
    if !failed.is_empty() {
        summary.push_str(&format!(", {} failed", failed.len()));
    }
    if cancelled > 0 {
        summary.push_str(&format!(", {cancelled} cancelled"));
    }
    for call in failed.iter().take(10) {
        summary.push('\n');
        summary.push_str(&shorten(
            &format!(
                "✗ {} {}: {}",
                call.name,
                call.arguments,
                call.error.as_deref().unwrap_or("Failed")
            )
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" "),
            200,
        ));
    }
    if failed.len() > 10 {
        summary.push_str(&format!("\n{} more failed calls", failed.len() - 10));
    }
    if abandoned > 0 {
        summary.push_str(&format!(
            "\n{abandoned} calls were still running and were cancelled"
        ));
    }
    parts.push(summary);
    let mut output = OutputAccumulator::new();
    output.append(parts.join("\n\n").as_bytes())?;
    output.finish()?;
    Ok(ToolOutput {
        is_error,
        details: Some(json!(record)),
        ..ToolOutput::text(output.snapshot().text(""))
    })
}
