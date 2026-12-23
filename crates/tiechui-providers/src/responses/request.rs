use std::collections::BTreeSet;

use serde_json::{Value, json};
use tiechui_config::{CompletionsCompat, ModelConfig};
use tiechui_model::{Content, ModelRequest, Role, ToolCall, ToolSpec};

use crate::{ErrorKind, ProviderError};

fn invalid(message: &str) -> ProviderError {
    ProviderError::new(ErrorKind::InvalidRequest, message)
}

fn image(content: &Content, supported: bool) -> Result<Value, ProviderError> {
    match content {
        Content::Image { mime_type, data } if supported => Ok(json!({
            "type":"input_image", "image_url":format!("data:{mime_type};base64,{data}"), "detail":"auto"
        })),
        _ => Err(invalid("selected model does not support images")),
    }
}

/// A streamed reasoning item, kept without its id so it replays with `store: false`.
fn reasoning(data: &str) -> Result<Value, ProviderError> {
    serde_json::from_str::<Value>(data)
        .ok()
        .filter(|item| item["type"] == "reasoning" && item["encrypted_content"].is_string())
        .ok_or_else(|| invalid("unsupported thinking replay metadata"))
}

fn push_system_message(
    systems: &mut Vec<String>,
    content: &[Content],
) -> Result<(), ProviderError> {
    let text = crate::transport::system_message_text(content)?;
    if !text.is_empty() {
        systems.push(text);
    }
    Ok(())
}

fn push_user_input(
    input: &mut Vec<Value>,
    content: &[Content],
    images: bool,
) -> Result<(), ProviderError> {
    let mut parts = Vec::new();
    for block in content {
        match block {
            Content::Text { text, opaque: None } => {
                if !text.is_empty() {
                    parts.push(json!({"type":"input_text", "text":text}));
                }
            }
            Content::Image { .. } => parts.push(image(block, images)?),
            _ => return Err(invalid("unsupported user content or replay metadata")),
        }
    }
    if !parts.is_empty() {
        input.push(json!({"type":"message", "role":"user", "content":parts}));
    }
    Ok(())
}

fn encode_function_call(
    call: &ToolCall,
    pending: &mut BTreeSet<String>,
    seen: &mut BTreeSet<String>,
) -> Result<Value, ProviderError> {
    if call.id.is_empty()
        || call.name.is_empty()
        || !call.arguments.is_object()
        || !seen.insert(call.id.clone())
    {
        return Err(invalid(
            "tool calls require unique ids, names, and object arguments",
        ));
    }
    pending.insert(call.id.clone());
    Ok(
        json!({"type":"function_call", "call_id":call.id, "name":call.name, "arguments":call.arguments.to_string()}),
    )
}

fn encode_assistant_block(
    block: &Content,
    pending: &mut BTreeSet<String>,
    seen: &mut BTreeSet<String>,
) -> Result<Option<Value>, ProviderError> {
    match block {
        Content::Text { text, opaque: None } => Ok((!text.trim().is_empty())
            .then(|| json!({"type":"message", "role":"assistant", "content":text}))),
        // Reasoning without encrypted content cannot be replayed.
        Content::Thinking {
            redacted: false,
            opaque,
            ..
        } => opaque.as_ref().map(|item| reasoning(&item.0)).transpose(),
        Content::ToolCall(call) if call.opaque.is_none() => {
            encode_function_call(call, pending, seen).map(Some)
        }
        _ => Err(invalid("unsupported assistant content or replay metadata")),
    }
}

fn push_assistant_input(
    input: &mut Vec<Value>,
    content: &[Content],
    pending: &mut BTreeSet<String>,
    seen: &mut BTreeSet<String>,
) -> Result<(), ProviderError> {
    for block in content {
        if let Some(item) = encode_assistant_block(block, pending, seen)? {
            input.push(item);
        }
    }
    Ok(())
}

fn format_tool_output(parts: &[&str], mut images: Vec<Value>) -> Value {
    let text = parts.join("\n");
    if images.is_empty() {
        return json!(if text.trim().is_empty() {
            "(no tool output)"
        } else {
            text.as_str()
        });
    }
    let mut output = Vec::new();
    if !text.trim().is_empty() {
        output.push(json!({"type":"input_text", "text":text}));
    }
    output.append(&mut images);
    json!(output)
}

fn encode_function_call_output(
    block: &Content,
    images_supported: bool,
    pending: &mut BTreeSet<String>,
) -> Result<Value, ProviderError> {
    let Content::ToolResult(result) = block else {
        return Err(invalid("tool messages must contain tool results"));
    };
    if !pending.remove(&result.call_id) {
        return Err(invalid("tool result has no pending call or is duplicated"));
    }
    let mut parts = Vec::new();
    let mut images = Vec::new();
    for block in &result.content {
        match block {
            Content::Text { text, opaque: None } => parts.push(text.as_str()),
            Content::Image { .. } => images.push(image(block, images_supported)?),
            _ => {
                return Err(invalid(
                    "unsupported tool-result content or replay metadata",
                ));
            }
        }
    }
    let output = format_tool_output(&parts, images);
    Ok(json!({"type":"function_call_output", "call_id":result.call_id, "output":output}))
}

fn push_tool_outputs(
    input: &mut Vec<Value>,
    content: &[Content],
    images_supported: bool,
    pending: &mut BTreeSet<String>,
) -> Result<(), ProviderError> {
    for block in content {
        input.push(encode_function_call_output(
            block,
            images_supported,
            pending,
        )?);
    }
    Ok(())
}

fn finalize_input(
    input: &mut Vec<Value>,
    systems: &[String],
    pending: &BTreeSet<String>,
    model_reasoning: bool,
    compat: &CompletionsCompat,
) -> Result<(), ProviderError> {
    if !pending.is_empty() {
        return Err(invalid("history ends with unresolved tool calls"));
    }
    if input.is_empty() {
        return Err(invalid(
            "at least one user or assistant message is required",
        ));
    }
    if !systems.is_empty() {
        let role = if model_reasoning && compat.supports_developer_role {
            "developer"
        } else {
            "system"
        };
        input.insert(
            0,
            json!({"type":"message", "role":role, "content":systems.join("\n\n")}),
        );
    }
    Ok(())
}

fn encode_input(
    request: &ModelRequest,
    model: &ModelConfig,
    compat: &CompletionsCompat,
) -> Result<(Vec<Value>, bool), ProviderError> {
    let mut input = Vec::new();
    let mut systems = Vec::new();
    let mut pending = BTreeSet::new();
    let mut seen = BTreeSet::new();
    for message in &request.messages {
        if message.opaque.is_some() {
            return Err(invalid("unsupported message replay metadata"));
        }
        if matches!(message.role, Role::User | Role::Assistant) && !pending.is_empty() {
            return Err(invalid(
                "tool calls must have results before the next user or assistant message",
            ));
        }
        match message.role {
            Role::System => push_system_message(&mut systems, &message.content),
            Role::User => push_user_input(&mut input, &message.content, model.images),
            Role::Assistant => {
                push_assistant_input(&mut input, &message.content, &mut pending, &mut seen)
            }
            Role::Tool => {
                push_tool_outputs(&mut input, &message.content, model.images, &mut pending)
            }
        }?;
    }
    finalize_input(&mut input, &systems, &pending, model.reasoning, compat)
        .map(|()| (input, !seen.is_empty()))
}

fn encode_tool_spec<'a>(
    tool: &'a ToolSpec,
    names: &mut BTreeSet<&'a str>,
) -> Result<Value, ProviderError> {
    if tool.name.is_empty() || !names.insert(&tool.name) || !tool.input_schema.is_object() {
        return Err(invalid(
            "tools require unique names and object input schemas",
        ));
    }
    // Responses tools are strict unless told otherwise.
    Ok(
        json!({"type":"function", "name":tool.name, "description":tool.description, "parameters":tool.input_schema, "strict":false}),
    )
}

fn attach_tools(
    body: &mut Value,
    request: &ModelRequest,
    tool_history: bool,
) -> Result<(), ProviderError> {
    if request.tools.is_empty() && !tool_history {
        return Ok(());
    }
    let mut names = BTreeSet::new();
    let tools = request
        .tools
        .iter()
        .map(|tool| encode_tool_spec(tool, &mut names))
        .collect::<Result<Vec<_>, _>>()?;
    body["tools"] = json!(tools);
    if request.forbid_tools && !request.tools.is_empty() {
        body["tool_choice"] = json!("none");
    }
    Ok(())
}

fn attach_reasoning(
    body: &mut Value,
    request: &ModelRequest,
    model: &ModelConfig,
    compat: &CompletionsCompat,
    mapped: Option<&str>,
) {
    if !model.reasoning {
        return;
    }
    let mut reasoning = json!({"summary":"auto"});
    let effort = match request.reasoning {
        Some(level) => Some(mapped.unwrap_or(crate::thinking::effort(level))),
        // Off is an explicit effort unless the model cannot turn reasoning off.
        None => mapped.or_else(|| {
            crate::thinking::offered(model)
                .contains(&None)
                .then_some("none")
        }),
    };
    if compat.supports_reasoning_effort
        && let Some(effort) = effort
    {
        reasoning["effort"] = json!(effort);
    }
    body["reasoning"] = reasoning;
    body["include"] = json!(["reasoning.encrypted_content"]);
}

pub(crate) fn encode(
    request: &ModelRequest,
    model: &ModelConfig,
    compat: &CompletionsCompat,
) -> Result<Value, ProviderError> {
    let (max_output, mapped) = crate::transport::resolve_request_budget(request, model)?;
    let (input, tool_history) = encode_input(request, model, compat)?;
    let mut body =
        json!({"model":model.id, "input":input, "stream":true, "max_output_tokens":max_output});
    if let Some(key) = &request.cache_key {
        body["prompt_cache_key"] = json!(key);
    }
    if compat.supports_store {
        body["store"] = json!(false);
    }
    attach_tools(&mut body, request, tool_history)?;
    attach_reasoning(&mut body, request, model, compat, mapped);
    Ok(body)
}
