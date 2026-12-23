use std::collections::BTreeSet;

use serde_json::{Value, json};
use tiechui_config::{
    CompletionsCompat, MaxTokensField, ModelConfig, ThinkingFormat, ThinkingLevel,
    ThinkingLevelValue,
};
use tiechui_model::{Content, ModelRequest, OpaqueData, Role, ToolCall, ToolSpec};

use crate::{ErrorKind, ProviderError};

fn invalid(message: &str) -> ProviderError {
    ProviderError::new(ErrorKind::InvalidRequest, message)
}

pub(super) fn encode_thought_signature(extra: Option<&Value>) -> Option<OpaqueData> {
    let sig = extra?
        .get("google")?
        .get("thought_signature")?
        .as_str()
        .filter(|sig| !sig.is_empty())?;
    Some(OpaqueData(
        json!({ "google": { "thought_signature": sig } }).to_string(),
    ))
}

fn decode_google_extra(opaque: &OpaqueData) -> Result<Value, ProviderError> {
    let err = || invalid("unsupported assistant content or replay metadata");
    let parsed: Value = serde_json::from_str(&opaque.0).map_err(|_| err())?;
    let valid = parsed.as_object().is_some_and(|obj| obj.len() == 1)
        && parsed["google"]
            .as_object()
            .is_some_and(|google| google.len() == 1)
        && encode_thought_signature(Some(&parsed)).is_some();
    valid.then_some(parsed).ok_or_else(err)
}

pub(super) fn reasoning_field(field: &str) -> bool {
    matches!(field, "reasoning_content" | "reasoning" | "reasoning_text")
}

fn image(content: &Content, supported: bool) -> Result<Value, ProviderError> {
    match content {
        Content::Image { mime_type, data } if supported => Ok(json!({
            "type":"image_url", "image_url":{"url":format!("data:{mime_type};base64,{data}")}
        })),
        _ => Err(invalid("selected model does not support images")),
    }
}

fn flush_images(messages: &mut Vec<Value>, images: &mut Vec<Value>) {
    if !images.is_empty() {
        let mut content =
            vec![json!({"type":"text", "text":"Attached image(s) from tool result:"})];
        content.append(images);
        messages.push(json!({"role":"user", "content":content}));
    }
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

fn push_user_message(
    messages: &mut Vec<Value>,
    content: &[Content],
    images: bool,
) -> Result<(), ProviderError> {
    let mut parts = Vec::new();
    for block in content {
        match block {
            Content::Text { text, opaque: None } => {
                if !text.is_empty() {
                    parts.push(json!({"type":"text", "text":text}));
                }
            }
            Content::Image { .. } => parts.push(image(block, images)?),
            _ => return Err(invalid("unsupported user content or replay metadata")),
        }
    }
    if !parts.is_empty() {
        messages.push(json!({"role":"user", "content":parts}));
    }
    Ok(())
}

fn encode_assistant_tool_call(
    call: &ToolCall,
    pending: &mut BTreeSet<String>,
    seen: &mut BTreeSet<String>,
) -> Result<Value, ProviderError> {
    let extra = call.opaque.as_ref().map(decode_google_extra).transpose()?;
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
    let mut item = json!({"id":call.id, "type":"function", "function":{"name":call.name, "arguments":call.arguments.to_string()}});
    if let Some(extra) = extra {
        item["extra_content"] = extra;
    }
    Ok(item)
}

fn attach_assistant_reasoning(
    outgoing: &mut Value,
    thinking: &[&str],
    field: Option<&str>,
    model_reasoning: bool,
    compat: &CompletionsCompat,
) {
    if !thinking.is_empty()
        && let Some(field) = field.or_else(|| {
            compat
                .requires_reasoning_content_on_assistant_messages
                .then_some("reasoning_content")
        })
    {
        outgoing[field] = json!(thinking.join("\n"));
    }
    if model_reasoning
        && compat.requires_reasoning_content_on_assistant_messages
        && outgoing.get("reasoning_content").is_none()
    {
        outgoing["reasoning_content"] = json!("");
    }
}

fn build_assistant_outgoing(
    text: String,
    text_extra: Option<Value>,
    calls: Vec<Value>,
    thinking: &[&str],
    field: Option<&str>,
    model_reasoning: bool,
    compat: &CompletionsCompat,
) -> Option<Value> {
    if text.is_empty() && calls.is_empty() {
        return None;
    }
    let mut outgoing = json!({"role":"assistant", "content":if text.is_empty() { Value::Null } else { json!(text) }});
    if let Some(extra) = text_extra {
        outgoing["extra_content"] = extra;
    }
    if !calls.is_empty() {
        outgoing["tool_calls"] = json!(calls);
    }
    attach_assistant_reasoning(&mut outgoing, thinking, field, model_reasoning, compat);
    Some(outgoing)
}

fn record_assistant_text<'a>(
    text: &'a str,
    opaque: Option<&OpaqueData>,
    text_parts: &mut Vec<&'a str>,
    text_extra: &mut Option<Value>,
) -> Result<(), ProviderError> {
    if let Some(opaque) = opaque {
        *text_extra = Some(decode_google_extra(opaque)?);
    }
    if !text.trim().is_empty() {
        text_parts.push(text);
    }
    Ok(())
}

fn record_assistant_thinking<'a>(
    text: &'a str,
    opaque: Option<&'a OpaqueData>,
    thinking: &mut Vec<&'a str>,
    field: &mut Option<&'a str>,
) -> Result<(), ProviderError> {
    if let Some(opaque) = opaque {
        if !reasoning_field(&opaque.0) {
            return Err(invalid("unsupported thinking replay metadata"));
        }
        field.get_or_insert(opaque.0.as_str());
    }
    if !text.trim().is_empty() {
        thinking.push(text);
    }
    Ok(())
}

fn push_assistant_message(
    messages: &mut Vec<Value>,
    content: &[Content],
    model_reasoning: bool,
    compat: &CompletionsCompat,
    pending: &mut BTreeSet<String>,
    seen: &mut BTreeSet<String>,
) -> Result<(), ProviderError> {
    let mut text_parts = Vec::new();
    let mut text_extra = None;
    let mut thinking = Vec::new();
    let mut field = None;
    let mut calls = Vec::new();
    for block in content {
        match block {
            Content::Text { text, opaque } => {
                record_assistant_text(text, opaque.as_ref(), &mut text_parts, &mut text_extra)?;
            }
            Content::Thinking {
                text,
                redacted: false,
                opaque,
            } => record_assistant_thinking(text, opaque.as_ref(), &mut thinking, &mut field)?,
            Content::ToolCall(call) => {
                calls.push(encode_assistant_tool_call(call, pending, seen)?);
            }
            _ => {
                return Err(invalid("unsupported assistant content or replay metadata"));
            }
        }
    }
    if let Some(outgoing) = build_assistant_outgoing(
        text_parts.concat(),
        text_extra,
        calls,
        &thinking,
        field,
        model_reasoning,
        compat,
    ) {
        messages.push(outgoing);
    }
    Ok(())
}

fn encode_tool_result(
    block: &Content,
    images: bool,
    pending: &mut BTreeSet<String>,
    tool_images: &mut Vec<Value>,
) -> Result<Value, ProviderError> {
    let Content::ToolResult(result) = block else {
        return Err(invalid("tool messages must contain tool results"));
    };
    if !pending.remove(&result.call_id) {
        return Err(invalid("tool result has no pending call or is duplicated"));
    }
    let mut parts = Vec::new();
    let mut has_image = false;
    for block in &result.content {
        match block {
            Content::Text { text, opaque: None } => parts.push(text.as_str()),
            Content::Image { .. } => {
                tool_images.push(image(block, images)?);
                has_image = true;
            }
            _ => {
                return Err(invalid(
                    "unsupported tool-result content or replay metadata",
                ));
            }
        }
    }
    let text = parts.join("\n");
    let text = if !text.trim().is_empty() {
        text.as_str()
    } else if has_image {
        "(see attached image)"
    } else {
        "(no tool output)"
    };
    Ok(json!({"role":"tool", "tool_call_id":result.call_id, "content":text}))
}

fn push_tool_messages(
    messages: &mut Vec<Value>,
    content: &[Content],
    images: bool,
    pending: &mut BTreeSet<String>,
    tool_images: &mut Vec<Value>,
) -> Result<(), ProviderError> {
    for block in content {
        messages.push(encode_tool_result(block, images, pending, tool_images)?);
    }
    Ok(())
}

fn finalize_messages(
    messages: &mut Vec<Value>,
    systems: &[String],
    pending: &BTreeSet<String>,
    tool_images: &mut Vec<Value>,
    model_reasoning: bool,
    compat: &CompletionsCompat,
) -> Result<(), ProviderError> {
    if !pending.is_empty() {
        return Err(invalid("history ends with unresolved tool calls"));
    }
    flush_images(messages, tool_images);
    if messages.is_empty() {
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
        messages.insert(0, json!({"role":role, "content":systems.join("\n\n")}));
    }
    Ok(())
}

fn encode_messages(
    request: &ModelRequest,
    model: &ModelConfig,
    compat: &CompletionsCompat,
) -> Result<(Vec<Value>, bool), ProviderError> {
    let mut messages = Vec::new();
    let mut systems = Vec::new();
    let mut pending = BTreeSet::new();
    let mut seen = BTreeSet::new();
    let mut tool_images = Vec::new();
    for message in &request.messages {
        if message.opaque.is_some() {
            return Err(invalid("unsupported message replay metadata"));
        }
        match message.role {
            Role::System => push_system_message(&mut systems, &message.content),
            Role::User | Role::Assistant if !pending.is_empty() => Err(invalid(
                "tool calls must have results before the next user or assistant message",
            )),
            Role::User => {
                flush_images(&mut messages, &mut tool_images);
                push_user_message(&mut messages, &message.content, model.images)
            }
            Role::Assistant => {
                flush_images(&mut messages, &mut tool_images);
                push_assistant_message(
                    &mut messages,
                    &message.content,
                    model.reasoning,
                    compat,
                    &mut pending,
                    &mut seen,
                )
            }
            Role::Tool => push_tool_messages(
                &mut messages,
                &message.content,
                model.images,
                &mut pending,
                &mut tool_images,
            ),
        }?;
    }
    finalize_messages(
        &mut messages,
        &systems,
        &pending,
        &mut tool_images,
        model.reasoning,
        compat,
    )
    .map(|()| (messages, !seen.is_empty()))
}

fn encode_tool_spec<'a>(
    tool: &'a ToolSpec,
    names: &mut BTreeSet<&'a str>,
    supports_strict_mode: bool,
) -> Result<Value, ProviderError> {
    if tool.name.is_empty() || !names.insert(&tool.name) || !tool.input_schema.is_object() {
        return Err(invalid(
            "tools require unique names and object input schemas",
        ));
    }
    let mut function =
        json!({"name":tool.name, "description":tool.description, "parameters":tool.input_schema});
    if supports_strict_mode {
        function["strict"] = json!(false);
    }
    Ok(json!({"type":"function", "function":function}))
}

fn attach_tools(
    body: &mut Value,
    request: &ModelRequest,
    compat: &CompletionsCompat,
    tool_history: bool,
) -> Result<(), ProviderError> {
    if request.tools.is_empty() && !tool_history {
        return Ok(());
    }
    let mut names = BTreeSet::new();
    let tools = request
        .tools
        .iter()
        .map(|tool| encode_tool_spec(tool, &mut names, compat.supports_strict_mode))
        .collect::<Result<Vec<_>, _>>()?;
    body["tools"] = json!(tools);
    if request.forbid_tools && !request.tools.is_empty() {
        body["tool_choice"] = json!("none");
    }
    Ok(())
}

fn attach_deepseek_thinking(body: &mut Value, request: &ModelRequest, model: &ModelConfig) {
    if request.reasoning.is_some() {
        body["thinking"] = json!({"type":"enabled"});
    } else if !matches!(
        model
            .thinking_levels
            .as_ref()
            .and_then(|map| map.get(&ThinkingLevel::Off)),
        Some(ThinkingLevelValue::Unsupported(_))
    ) {
        body["thinking"] = json!({"type":"disabled"});
    }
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
    if compat.thinking_format == ThinkingFormat::Deepseek {
        attach_deepseek_thinking(body, request, model);
    }
    if compat.supports_reasoning_effort {
        if let Some(level) = request.reasoning {
            body["reasoning_effort"] = json!(mapped.unwrap_or(crate::thinking::effort(level)));
        } else if compat.thinking_format == ThinkingFormat::Openai
            && let Some(mapped) = mapped
        {
            body["reasoning_effort"] = json!(mapped);
        }
    }
}

pub(crate) fn encode(
    request: &ModelRequest,
    model: &ModelConfig,
    compat: &CompletionsCompat,
) -> Result<Value, ProviderError> {
    let (max_output, mapped) = crate::transport::resolve_request_budget(request, model)?;
    let (messages, tool_history) = encode_messages(request, model, compat)?;
    let mut body = json!({"model":model.id, "messages":messages, "stream":true});
    body[match compat.max_tokens_field {
        MaxTokensField::MaxTokens => "max_tokens",
        MaxTokensField::MaxCompletionTokens => "max_completion_tokens",
    }] = json!(max_output);
    if compat.supports_store {
        body["store"] = json!(false);
    }
    if compat.supports_usage_in_streaming {
        body["stream_options"] = json!({"include_usage":true});
    }
    attach_tools(&mut body, request, compat, tool_history)?;
    attach_reasoning(&mut body, request, model, compat, mapped);
    Ok(body)
}
