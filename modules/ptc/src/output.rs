use tiechui_plugin_api::{
    ToolError, ToolOutput,
    model::Content,
    protocol::{ProgramCallState, ProgramRun},
    serde_json::{self, Map, Number, Value, json},
    tools::output::OutputAccumulator,
};

const MAX_JSON_DEPTH: usize = 64;

pub(super) fn text(output: &ToolOutput) -> String {
    output
        .content
        .iter()
        .filter_map(|part| match part {
            Content::Text { text, .. } => Some(text.clone()),
            Content::Image { mime_type, data } => {
                let padding = data.bytes().rev().take_while(|&b| b == b'=').count();
                let bytes = (data.len() * 3 / 4).saturating_sub(padding);
                Some(format!("[image: {mime_type}, {bytes} bytes]"))
            }
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub(super) fn resolve_reply(
    name: &str,
    output: &ToolOutput,
    is_mcp: bool,
) -> Result<(String, bool), String> {
    let (payload, structured) = match mcp_structured_value(output, is_mcp) {
        Some(value) => (
            serde_json::to_string(&value)
                .map_err(|error| format!("Failed to serialize structured MCP result: {error}"))?,
            true,
        ),
        None => (text(output), false),
    };
    if payload.len() > super::MAX_RESULT {
        return Err(format!(
            "{name} has already executed, but its result exceeds 1 MiB and cannot be passed to JavaScript"
        ));
    }
    if output.is_error {
        Err(payload)
    } else {
        Ok((payload, structured))
    }
}

fn mcp_structured_value(output: &ToolOutput, is_mcp: bool) -> Option<Value> {
    if output.is_error || !is_mcp {
        return None;
    }
    let envelope = output.structured_content.as_ref()?.as_object()?;
    let structured = envelope.get("structuredContent").filter(|v| !v.is_null())?;
    let extra = envelope
        .get("content")
        .filter(|content| has_non_equivalent_content(structured, content));
    match extra {
        Some(content) => Some(json!({
            "structuredContent": structured,
            "content": content,
        })),
        None => Some(structured.clone()),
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
    !single_text_matches(structured, blocks)
}

fn single_text_matches(structured: &Value, blocks: &[Value]) -> bool {
    let [single] = blocks else {
        return false;
    };
    let Some(entry) = single.as_object() else {
        return false;
    };
    if entry.len() != 2 || entry.get("type").and_then(Value::as_str) != Some("text") {
        return false;
    }
    entry
        .get("text")
        .and_then(Value::as_str)
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
        .is_some_and(|parsed| values_match(structured, &parsed, MAX_JSON_DEPTH))
}

fn number_matches(lhs: &Number, rhs: &Number) -> bool {
    let is_neg_zero = |n: &Number| n.as_f64().is_some_and(|f| f == 0.0 && f.is_sign_negative());
    if is_neg_zero(lhs) != is_neg_zero(rhs) {
        return false;
    }
    match (lhs.as_i128(), rhs.as_i128()) {
        (Some(a), Some(b)) => a == b,
        (Some(a), None) => rhs.as_f64().is_some_and(|b| int_matches_float(a, b)),
        (None, Some(b)) => lhs.as_f64().is_some_and(|a| int_matches_float(b, a)),
        (None, None) => lhs.as_f64() == rhs.as_f64(),
    }
}

fn int_matches_float(int: i128, float: f64) -> bool {
    let truncated = float as i128;
    truncated == int && (truncated as f64) == float
}

fn slices_match(lhs: &[Value], rhs: &[Value], depth: usize) -> bool {
    lhs.len() == rhs.len() && lhs.iter().zip(rhs).all(|(x, y)| values_match(x, y, depth))
}

fn maps_match(lhs: &Map<String, Value>, rhs: &Map<String, Value>, depth: usize) -> bool {
    lhs.len() == rhs.len()
        && lhs
            .iter()
            .all(|(k, v)| rhs.get(k).is_some_and(|rv| values_match(v, rv, depth)))
}

fn values_match(lhs: &Value, rhs: &Value, depth: usize) -> bool {
    let Some(next) = depth.checked_sub(1) else {
        return false;
    };
    match (lhs, rhs) {
        (Value::Null, Value::Null) => true,
        (Value::Bool(a), Value::Bool(b)) => a == b,
        (Value::String(a), Value::String(b)) => a == b,
        (Value::Number(a), Value::Number(b)) => number_matches(a, b),
        (Value::Array(a), Value::Array(b)) => slices_match(a, b, next),
        (Value::Object(a), Value::Object(b)) => maps_match(a, b, next),
        _ => false,
    }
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
