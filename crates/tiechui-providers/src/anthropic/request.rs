use std::collections::BTreeSet;

use serde_json::{Value, json};
use tiechui_config::{CacheRetention, ModelConfig, Thinking, ThinkingLevelValue};
use tiechui_model::{Content, Message, ModelRequest, OpaqueData, ReasoningLevel, Role, ToolCall};

use crate::{ErrorKind, ProviderError};

fn invalid(message: &str) -> ProviderError {
    ProviderError::new(ErrorKind::InvalidRequest, message)
}

fn cache(retention: CacheRetention) -> Option<Value> {
    match retention {
        CacheRetention::None => None,
        CacheRetention::Short => Some(json!({"type": "ephemeral"})),
        CacheRetention::Long => Some(json!({"type": "ephemeral", "ttl": "1h"})),
    }
}

pub(super) fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

fn text_or_image(content: &Content, images: bool) -> Result<Option<Value>, ProviderError> {
    match content {
        Content::Text { text, opaque: None } => {
            Ok((!text.trim().is_empty()).then(|| json!({"type": "text", "text": text})))
        }
        Content::Image { mime_type, data } if images => Ok(Some(json!({
            "type": "image", "source": {"type": "base64", "media_type": mime_type, "data": data},
        }))),
        Content::Image { .. } => Err(invalid("selected model does not support images")),
        _ => Err(invalid(
            "expected text or image content without extra replay metadata",
        )),
    }
}

/// The last content block encoded so far, as message and block index.
fn last_block(messages: &[Value]) -> Option<(usize, usize)> {
    let message = messages.len().checked_sub(1)?;
    let block = messages[message]["content"]
        .as_array()?
        .len()
        .checked_sub(1)?;
    Some((message, block))
}

fn encode_thinking<'a>(
    request: &ModelRequest,
    model: &'a ModelConfig,
    mapped: Option<&'a str>,
    max_output: &mut u64,
) -> Option<(Value, Option<&'a str>)> {
    if let Some(level) = request.reasoning {
        return Some(match model.thinking {
            Thinking::Adaptive => adaptive_thinking(level, mapped),
            Thinking::Budget => budget_thinking(request, model, level, max_output),
        });
    }
    let off_unsupported = matches!(
        model
            .thinking_levels
            .as_ref()
            .and_then(|map| map.get(&tiechui_config::ThinkingLevel::Off)),
        Some(ThinkingLevelValue::Unsupported(_))
    );
    (model.reasoning && !off_unsupported).then(|| (json!({"type":"disabled"}), None))
}

fn adaptive_thinking(level: ReasoningLevel, mapped: Option<&str>) -> (Value, Option<&str>) {
    let effort = mapped.unwrap_or(match level {
        ReasoningLevel::Minimal | ReasoningLevel::Low => "low",
        ReasoningLevel::Medium => "medium",
        ReasoningLevel::High | ReasoningLevel::Xhigh | ReasoningLevel::Max => "high",
    });
    (
        json!({"type":"adaptive", "display":"summarized"}),
        Some(effort),
    )
}

fn budget_thinking(
    request: &ModelRequest,
    model: &ModelConfig,
    level: ReasoningLevel,
    max_output: &mut u64,
) -> (Value, Option<&'static str>) {
    let budget = match level {
        ReasoningLevel::Minimal => 1024,
        ReasoningLevel::Low => 2048,
        ReasoningLevel::Medium => 8192,
        ReasoningLevel::High | ReasoningLevel::Xhigh | ReasoningLevel::Max => 16384,
    };
    if let Some(cap) = request.max_output {
        *max_output = cap.saturating_add(budget).min(model.max_output);
    }
    *max_output = crate::estimate::clamp(request, model.context_window, *max_output);
    let budget = budget.min(max_output.saturating_sub(1024));
    let budget = if budget == 0 { 1024 } else { budget };
    (
        json!({"type":"enabled", "budget_tokens":budget, "display":"summarized"}),
        None,
    )
}

fn cache_controls(request: &ModelRequest, model: &ModelConfig) -> (Option<Value>, Option<Value>) {
    let retention = if request.disable_cache {
        CacheRetention::None
    } else {
        model.cache_retention
    };
    // Later short-lived sessions reuse the tools and system prompt, never the messages.
    let message_cache = cache(match retention {
        CacheRetention::Long if request.short_cache => CacheRetention::Short,
        retention => retention,
    });
    (cache(retention), message_cache)
}

fn encode_user_blocks(content: &[Content], images: bool) -> Result<Vec<Value>, ProviderError> {
    let mut blocks = Vec::new();
    for block in content {
        if let Some(block) = text_or_image(block, images)? {
            blocks.push(block);
        }
    }
    Ok(blocks)
}

fn encode_assistant_thinking(
    text: &str,
    opaque: Option<&OpaqueData>,
    redacted: bool,
) -> Result<Option<Value>, ProviderError> {
    if redacted {
        let data = opaque.ok_or_else(|| invalid("redacted thinking requires replay data"))?;
        return Ok(Some(json!({"type":"redacted_thinking", "data":data.0})));
    }
    if let Some(signature) = opaque.filter(|value| !value.0.trim().is_empty()) {
        Ok(Some(
            json!({"type":"thinking", "thinking":text, "signature":signature.0}),
        ))
    } else if !text.trim().is_empty() {
        Ok(Some(json!({"type":"text", "text":text})))
    } else {
        Ok(None)
    }
}

fn encode_tool_call(
    call: &ToolCall,
    pending: &mut BTreeSet<String>,
    seen_calls: &mut BTreeSet<String>,
) -> Result<Value, ProviderError> {
    if !valid_id(&call.id) || call.name.is_empty() || !call.arguments.is_object() {
        return Err(invalid(
            "tool calls require a valid id, a name, and object arguments",
        ));
    }
    if !seen_calls.insert(call.id.clone()) {
        return Err(invalid("duplicate tool-call id in history"));
    }
    pending.insert(call.id.clone());
    Ok(json!({"type":"tool_use", "id":call.id, "name":call.name, "input":call.arguments}))
}

fn encode_assistant_block(
    block: &Content,
    pending: &mut BTreeSet<String>,
    seen_calls: &mut BTreeSet<String>,
) -> Result<Option<Value>, ProviderError> {
    match block {
        Content::Text { text, opaque: None } => {
            Ok((!text.trim().is_empty()).then(|| json!({"type":"text", "text":text})))
        }
        Content::Thinking {
            text,
            opaque,
            redacted,
        } => encode_assistant_thinking(text, opaque.as_ref(), *redacted),
        Content::ToolCall(call) if call.opaque.is_none() => {
            encode_tool_call(call, pending, seen_calls).map(Some)
        }
        _ => Err(invalid("unsupported assistant content or replay metadata")),
    }
}

fn encode_assistant_blocks(
    content: &[Content],
    pending: &mut BTreeSet<String>,
    seen_calls: &mut BTreeSet<String>,
) -> Result<Vec<Value>, ProviderError> {
    let mut blocks = Vec::new();
    for block in content {
        if let Some(block) = encode_assistant_block(block, pending, seen_calls)? {
            blocks.push(block);
        }
    }
    Ok(blocks)
}

fn encode_tool_result_block(
    block: &Content,
    images: bool,
    pending: &mut BTreeSet<String>,
) -> Result<Value, ProviderError> {
    let Content::ToolResult(result) = block else {
        return Err(invalid("tool messages must contain tool results"));
    };
    if !pending.remove(&result.call_id) {
        return Err(invalid("tool result has no pending call or is duplicated"));
    }
    let mut content = Vec::new();
    for block in &result.content {
        if result.is_error && matches!(block, Content::Image { .. }) {
            return Err(invalid("images in error tool results are not supported"));
        }
        if let Some(block) = text_or_image(block, images)? {
            content.push(block);
        }
    }
    Ok(
        json!({"type":"tool_result", "tool_use_id":result.call_id, "content":content, "is_error":result.is_error}),
    )
}

fn encode_tool_blocks(
    content: &[Content],
    images: bool,
    pending: &mut BTreeSet<String>,
) -> Result<Vec<Value>, ProviderError> {
    content
        .iter()
        .map(|block| encode_tool_result_block(block, images, pending))
        .collect()
}

fn append_message(messages: &mut Vec<Value>, role: Role, blocks: Vec<Value>, previous_tool: bool) {
    if matches!(role, Role::Tool | Role::User) && previous_tool {
        if let Some(content) = messages
            .last_mut()
            .and_then(|message| message.get_mut("content"))
            .and_then(Value::as_array_mut)
        {
            content.extend(blocks);
        }
    } else {
        messages.push(
            json!({"role":if role == Role::Assistant { "assistant" } else { "user" }, "content":blocks}),
        );
    }
}

fn apply_message_cache(
    messages: &mut [Value],
    message_cache: Option<&Value>,
    anchor: Option<(usize, usize)>,
    tail: Option<(usize, usize)>,
    temporary_tail: usize,
) {
    // The anchor hits even when the last step added more blocks than the lookback covers.
    if let Some(cache) = message_cache
        && (tail.is_some() || temporary_tail > 0)
    {
        for (message, block) in anchor.into_iter().chain(tail) {
            messages[message]["content"][block]["cache_control"] = cache.clone();
        }
    }
}

fn encode_message_blocks(
    message: &Message,
    images: bool,
    systems: &mut Vec<String>,
    pending: &mut BTreeSet<String>,
    seen_calls: &mut BTreeSet<String>,
) -> Result<Option<Vec<Value>>, ProviderError> {
    if message.opaque.is_some() {
        return Err(invalid("unsupported message replay metadata"));
    }
    match message.role {
        Role::System => {
            let text = crate::transport::system_message_text(&message.content)?;
            if !text.is_empty() {
                systems.push(text);
            }
            Ok(None)
        }
        Role::User | Role::Assistant if !pending.is_empty() => Err(invalid(
            "tool calls must have results before the next user or assistant message",
        )),
        Role::User => encode_user_blocks(&message.content, images).map(Some),
        Role::Assistant => encode_assistant_blocks(&message.content, pending, seen_calls).map(Some),
        Role::Tool => encode_tool_blocks(&message.content, images, pending).map(Some),
    }
}

fn encode_messages(
    request: &ModelRequest,
    model: &ModelConfig,
    message_cache: Option<&Value>,
) -> Result<(Vec<String>, Vec<Value>), ProviderError> {
    let mut systems = Vec::new();
    let mut messages: Vec<Value> = Vec::new();
    let mut pending = BTreeSet::new();
    let mut seen_calls = BTreeSet::new();
    let mut previous_tool = false;
    let durable = request
        .messages
        .len()
        .saturating_sub(request.temporary_tail);
    // Where the next request finds this one, and where this one finds the previous request.
    let mut tail = None;
    let mut anchor = None;
    for (index, message) in request.messages.iter().enumerate() {
        let Some(blocks) = encode_message_blocks(
            message,
            model.images,
            &mut systems,
            &mut pending,
            &mut seen_calls,
        )?
        else {
            continue;
        };
        if blocks.is_empty() {
            continue;
        }
        append_message(&mut messages, message.role, blocks, previous_tool);
        previous_tool = message.role == Role::Tool;
        if index < durable {
            if message.role == Role::Assistant {
                anchor = tail.take().or(anchor);
            } else {
                tail = last_block(&messages);
            }
        }
    }
    if !pending.is_empty() {
        return Err(invalid("history ends with unresolved tool calls"));
    }
    if messages.is_empty() {
        return Err(invalid(
            "at least one user or assistant message is required",
        ));
    }
    apply_message_cache(
        &mut messages,
        message_cache,
        anchor,
        tail,
        request.temporary_tail,
    );
    Ok((systems, messages))
}

fn attach_system(body: &mut Value, systems: &[String], cache: Option<&Value>) {
    if systems.is_empty() {
        return;
    }
    let mut block = json!({"type":"text", "text":systems.join("\n\n")});
    if let Some(cache) = cache {
        block["cache_control"] = cache.clone();
    }
    body["system"] = json!([block]);
}

fn attach_tools(
    body: &mut Value,
    request: &ModelRequest,
    cache: Option<&Value>,
) -> Result<(), ProviderError> {
    if request.tools.is_empty() {
        return Ok(());
    }
    let mut names = BTreeSet::new();
    let mut tools = Vec::new();
    for tool in &request.tools {
        if tool.name.is_empty() || !names.insert(&tool.name) || !tool.input_schema.is_object() {
            return Err(invalid(
                "tools require unique names and object input schemas",
            ));
        }
        tools.push(json!({"name":tool.name, "description":tool.description, "input_schema":tool.input_schema, "eager_input_streaming":true}));
    }
    if let Some(cache) = cache
        && let Some(last) = tools.last_mut()
    {
        last["cache_control"] = cache.clone();
    }
    body["tools"] = Value::Array(tools);
    if request.forbid_tools {
        body["tool_choice"] = json!({"type": "none"});
    }
    Ok(())
}

pub(crate) fn encode(request: &ModelRequest, model: &ModelConfig) -> Result<Value, ProviderError> {
    let (cache, message_cache) = cache_controls(request, model);
    let (mut max_output, mapped) = crate::transport::resolve_request_budget(request, model)?;
    let thinking = encode_thinking(request, model, mapped, &mut max_output);
    let (systems, messages) = encode_messages(request, model, message_cache.as_ref())?;
    let mut body =
        json!({"model":model.id, "messages":messages, "max_tokens":max_output, "stream":true});
    if !model.fallback_models.is_empty() {
        body["fallbacks"] = json!(
            model
                .fallback_models
                .iter()
                .map(|model| json!({"model":model}))
                .collect::<Vec<_>>()
        );
    }
    attach_system(&mut body, &systems, cache.as_ref());
    attach_tools(&mut body, request, cache.as_ref())?;
    if let Some((thinking, effort)) = thinking {
        body["thinking"] = thinking;
        if let Some(effort) = effort {
            body["output_config"] = json!({"effort":effort});
        }
    }
    Ok(body)
}
