use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Value, json};
use tiechui_config::{ModelConfig, Thinking, ThinkingLevel, ThinkingLevelValue};
use tiechui_model::{
    Content, Message, ModelRequest, OpaqueData, ReasoningLevel, Role, ToolCall, ToolResult,
    ToolSpec,
};

use crate::{ErrorKind, ProviderError};

fn invalid(message: &str) -> ProviderError {
    ProviderError::new(ErrorKind::InvalidRequest, message)
}

pub(crate) fn encode(request: &ModelRequest, model: &ModelConfig) -> Result<Value, ProviderError> {
    let generation_config = encode_generation_config(request, model)?;
    let (system_parts, contents) = MessageEncoder::encode_all(&request.messages, model.images)?;
    let mut body = json!({
        "contents": contents,
        "generationConfig": generation_config,
    });
    if !system_parts.is_empty() {
        body["systemInstruction"] = json!({ "parts": system_parts });
    }
    if !request.tools.is_empty() {
        attach_tools(&mut body, &request.tools, request.forbid_tools)?;
    }
    Ok(body)
}

fn encode_generation_config(
    request: &ModelRequest,
    model: &ModelConfig,
) -> Result<Value, ProviderError> {
    let raw_max = request.max_output.unwrap_or(model.max_output);
    if raw_max == 0 || raw_max > model.max_output {
        return Err(invalid(
            "max_output must be positive and within the configured model limit",
        ));
    }
    let mut max_output = crate::estimate::clamp(request, model.context_window, raw_max);
    let thinking = encode_thinking(request, model, &mut max_output)?;
    let mut config = json!({ "maxOutputTokens": max_output });
    if let Some(thinking) = thinking {
        config["thinkingConfig"] = thinking;
    }
    Ok(config)
}

enum ThinkingInput<'a> {
    Mapped(&'a str),
    Default(ReasoningLevel),
}

fn encode_unmapped_off_thinking(model: &ModelConfig) -> Option<Value> {
    let off_unsupported = matches!(
        model
            .thinking_levels
            .as_ref()
            .and_then(|map| map.get(&ThinkingLevel::Off)),
        Some(ThinkingLevelValue::Unsupported(_))
    );
    (model.thinking == Thinking::Budget
        && !off_unsupported
        && !crate::presets::is_gemini_2_5_pro(&model.id))
    .then(|| {
        json!({
            "includeThoughts": false,
            "thinkingBudget": 0,
        })
    })
}

fn encode_thinking(
    request: &ModelRequest,
    model: &ModelConfig,
    max_output: &mut u64,
) -> Result<Option<Value>, ProviderError> {
    if !model.reasoning {
        return match request.reasoning {
            Some(_) => Err(invalid("reasoning requires a reasoning model")),
            None => Ok(None),
        };
    }
    let source = match (
        crate::thinking::mapped(model, request.reasoning)?,
        request.reasoning,
    ) {
        (Some(wire), _) => ThinkingInput::Mapped(wire),
        (None, Some(level)) => ThinkingInput::Default(level),
        (None, None) => return Ok(encode_unmapped_off_thinking(model)),
    };
    encode_enabled_thinking(request, model, source, max_output).map(Some)
}

fn encode_enabled_thinking(
    request: &ModelRequest,
    model: &ModelConfig,
    source: ThinkingInput<'_>,
    max_output: &mut u64,
) -> Result<Value, ProviderError> {
    match model.thinking {
        Thinking::Budget => encode_budget_thinking(request, model, source, max_output),
        Thinking::Adaptive => encode_adaptive_thinking(request.reasoning.is_some(), source),
    }
}

fn default_budget(level: ReasoningLevel) -> u64 {
    match level {
        ReasoningLevel::Minimal => 1024,
        ReasoningLevel::Low => 2048,
        ReasoningLevel::Medium => 8192,
        ReasoningLevel::High | ReasoningLevel::Xhigh | ReasoningLevel::Max => 16384,
    }
}

fn parse_budget(wire: &str) -> Result<u64, ProviderError> {
    wire.trim()
        .parse::<u64>()
        .map_err(|_| invalid("thinking budget mapping must be a non-negative integer"))
}

fn fit_budget(
    request: &ModelRequest,
    model: &ModelConfig,
    budget: u64,
    max_output: &mut u64,
) -> u64 {
    if budget == 0 {
        return 0;
    }
    if let Some(cap) = request.max_output {
        let expanded = cap.saturating_add(budget).min(model.max_output);
        *max_output = crate::estimate::clamp(request, model.context_window, expanded);
    }
    let room = max_output.saturating_sub(1024);
    if room == 0 {
        budget.min(1024)
    } else {
        budget.min(room)
    }
}

fn encode_budget_thinking(
    request: &ModelRequest,
    model: &ModelConfig,
    source: ThinkingInput<'_>,
    max_output: &mut u64,
) -> Result<Value, ProviderError> {
    let budget = match source {
        ThinkingInput::Mapped(wire) => parse_budget(wire)?,
        ThinkingInput::Default(level) => default_budget(level),
    };
    let fitted = fit_budget(request, model, budget, max_output);
    Ok(json!({
        "includeThoughts": fitted > 0,
        "thinkingBudget": fitted,
    }))
}

fn default_adaptive_level(level: ReasoningLevel) -> &'static str {
    match level {
        ReasoningLevel::Minimal => "MINIMAL",
        ReasoningLevel::Low => "LOW",
        ReasoningLevel::Medium => "MEDIUM",
        ReasoningLevel::High | ReasoningLevel::Xhigh | ReasoningLevel::Max => "HIGH",
    }
}

fn encode_adaptive_thinking(
    include_thoughts: bool,
    source: ThinkingInput<'_>,
) -> Result<Value, ProviderError> {
    let level = match source {
        ThinkingInput::Mapped(wire) => {
            let trimmed = wire.trim();
            if trimmed.is_empty() {
                return Err(invalid("thinking level mapping must not be empty"));
            }
            trimmed.to_ascii_uppercase()
        }
        ThinkingInput::Default(level) => default_adaptive_level(level).to_owned(),
    };
    Ok(json!({
        "includeThoughts": include_thoughts,
        "thinkingLevel": level,
    }))
}

fn encode_image(mime_type: &str, data: &str, supported: bool) -> Result<Value, ProviderError> {
    if !supported {
        return Err(invalid("selected model does not support images"));
    }
    Ok(json!({
        "inlineData": {
            "mimeType": mime_type,
            "data": data,
        }
    }))
}

fn thought_signature(opaque: Option<&OpaqueData>) -> Result<Option<&str>, ProviderError> {
    match opaque {
        None => Ok(None),
        Some(OpaqueData(sig)) if !sig.trim().is_empty() => Ok(Some(sig.as_str())),
        Some(_) => Err(invalid("unsupported assistant content or replay metadata")),
    }
}

fn encode_text_or_thought(
    text: &str,
    thought: bool,
    opaque: Option<&OpaqueData>,
) -> Result<Option<Value>, ProviderError> {
    let sig = thought_signature(opaque)?;
    if text.trim().is_empty() && sig.is_none() {
        return Ok(None);
    }
    let mut part = if thought {
        json!({ "thought": true, "text": text })
    } else {
        json!({ "text": text })
    };
    if let Some(sig) = sig {
        part["thoughtSignature"] = json!(sig);
    }
    Ok(Some(part))
}

fn format_tool_result_text(texts: &[&str], has_image: bool) -> String {
    let joined = texts.join("\n");
    if !joined.trim().is_empty() {
        joined
    } else if has_image {
        "(see attached image)".into()
    } else {
        "(no tool output)".into()
    }
}

fn attach_tools(
    body: &mut Value,
    specs: &[ToolSpec],
    forbid_tools: bool,
) -> Result<(), ProviderError> {
    let mut names = BTreeSet::new();
    let mut declarations = Vec::with_capacity(specs.len());
    for tool in specs {
        if tool.name.is_empty() || !names.insert(&tool.name) || !tool.input_schema.is_object() {
            return Err(invalid(
                "tools require unique names and object input schemas",
            ));
        }
        declarations.push(json!({
            "name": tool.name,
            "description": tool.description,
            "parametersJsonSchema": tool.input_schema,
        }));
    }
    body["tools"] = json!([{ "functionDeclarations": declarations }]);
    if forbid_tools {
        body["toolConfig"] = json!({ "functionCallingConfig": { "mode": "NONE" } });
    }
    Ok(())
}

struct MessageEncoder {
    images: bool,
    system_parts: Vec<Value>,
    contents: Vec<Value>,
    pending: BTreeMap<String, String>,
    seen_calls: BTreeSet<String>,
    tool_parts: Vec<Value>,
    tool_images: Vec<Value>,
}

impl MessageEncoder {
    fn encode_all(
        messages: &[Message],
        images: bool,
    ) -> Result<(Vec<Value>, Vec<Value>), ProviderError> {
        let mut encoder = Self {
            images,
            system_parts: Vec::new(),
            contents: Vec::new(),
            pending: BTreeMap::new(),
            seen_calls: BTreeSet::new(),
            tool_parts: Vec::new(),
            tool_images: Vec::new(),
        };
        for message in messages {
            encoder.push_message(message)?;
        }
        encoder.finish()
    }

    fn push_message(&mut self, message: &Message) -> Result<(), ProviderError> {
        if message.opaque.is_some() {
            return Err(invalid("unsupported message replay metadata"));
        }
        match message.role {
            Role::System => self.push_system(&message.content),
            Role::Tool => self.push_tool(&message.content),
            Role::User => {
                self.flush_tools(false)?;
                self.push_user(&message.content)
            }
            Role::Assistant => {
                self.flush_tools(false)?;
                self.push_assistant(&message.content)
            }
        }
    }

    fn flush_tools(&mut self, at_end: bool) -> Result<(), ProviderError> {
        if !self.pending.is_empty() {
            let message = if at_end {
                "history ends with unresolved tool calls"
            } else {
                "tool calls must have results before the next user or assistant message"
            };
            return Err(invalid(message));
        }
        if !self.tool_parts.is_empty() {
            let mut parts = std::mem::take(&mut self.tool_parts);
            parts.append(&mut self.tool_images);
            self.contents
                .push(json!({ "role": "user", "parts": parts }));
        }
        Ok(())
    }

    fn finish(mut self) -> Result<(Vec<Value>, Vec<Value>), ProviderError> {
        self.flush_tools(true)?;
        if self.contents.is_empty() {
            return Err(invalid(
                "at least one user or assistant message is required",
            ));
        }
        Ok((self.system_parts, self.contents))
    }

    fn push_system(&mut self, blocks: &[Content]) -> Result<(), ProviderError> {
        for block in blocks {
            match block {
                Content::Text { text, opaque: None } => {
                    if !text.trim().is_empty() {
                        self.system_parts.push(json!({ "text": text }));
                    }
                }
                _ => return Err(invalid("system messages must contain text only")),
            }
        }
        Ok(())
    }

    fn push_user(&mut self, blocks: &[Content]) -> Result<(), ProviderError> {
        let mut parts = Vec::new();
        for block in blocks {
            match block {
                Content::Text { text, opaque: None } if !text.trim().is_empty() => {
                    parts.push(json!({ "text": text }));
                }
                Content::Text { opaque: None, .. } => {}
                Content::Image { mime_type, data } => {
                    parts.push(encode_image(mime_type, data, self.images)?);
                }
                _ => return Err(invalid("unsupported user content or replay metadata")),
            }
        }
        if !parts.is_empty() {
            self.contents
                .push(json!({ "role": "user", "parts": parts }));
        }
        Ok(())
    }

    fn push_assistant(&mut self, blocks: &[Content]) -> Result<(), ProviderError> {
        let mut parts = Vec::new();
        for block in blocks {
            if let Some(part) = self.encode_assistant_block(block)? {
                parts.push(part);
            }
        }
        if !parts.is_empty() {
            self.contents
                .push(json!({ "role": "model", "parts": parts }));
        }
        Ok(())
    }

    fn encode_assistant_block(&mut self, block: &Content) -> Result<Option<Value>, ProviderError> {
        match block {
            Content::Thinking {
                text,
                redacted: false,
                opaque,
            } => encode_text_or_thought(text, true, opaque.as_ref()),
            Content::Text { text, opaque } => encode_text_or_thought(text, false, opaque.as_ref()),
            Content::ToolCall(call) => self.encode_tool_call(call).map(Some),
            _ => Err(invalid("unsupported assistant content or replay metadata")),
        }
    }

    fn encode_tool_call(&mut self, call: &ToolCall) -> Result<Value, ProviderError> {
        let sig = thought_signature(call.opaque.as_ref())?;
        if call.id.is_empty()
            || call.name.is_empty()
            || !call.arguments.is_object()
            || !self.seen_calls.insert(call.id.clone())
        {
            return Err(invalid(
                "tool calls require unique ids, names, and object arguments",
            ));
        }
        self.pending.insert(call.id.clone(), call.name.clone());
        // Native Gemini Protobuf FunctionCall rejects `id`; tool responses match by `name`.
        let mut part = json!({
            "functionCall": { "name": call.name, "args": call.arguments }
        });
        if let Some(sig) = sig {
            part["thoughtSignature"] = json!(sig);
        }
        Ok(part)
    }

    fn push_tool(&mut self, blocks: &[Content]) -> Result<(), ProviderError> {
        for block in blocks {
            let Content::ToolResult(result) = block else {
                return Err(invalid("tool messages must contain tool results"));
            };
            self.encode_tool_result(result)?;
        }
        Ok(())
    }

    fn encode_tool_result(&mut self, result: &ToolResult) -> Result<(), ProviderError> {
        let Some(name) = self.pending.remove(&result.call_id) else {
            return Err(invalid("tool result has no pending call or is duplicated"));
        };
        let text = self.collect_tool_result_content(&result.content)?;
        let response = if result.is_error {
            json!({ "error": text })
        } else {
            json!({ "output": text })
        };
        self.tool_parts.push(json!({
            "functionResponse": { "name": name, "response": response }
        }));
        Ok(())
    }

    fn collect_tool_result_content(&mut self, blocks: &[Content]) -> Result<String, ProviderError> {
        let mut texts = Vec::new();
        let mut has_image = false;
        for block in blocks {
            match block {
                Content::Text { text, opaque: None } if !text.is_empty() => {
                    texts.push(text.as_str());
                }
                Content::Text { opaque: None, .. } => {}
                Content::Image { mime_type, data } => {
                    self.tool_images
                        .push(encode_image(mime_type, data, self.images)?);
                    has_image = true;
                }
                _ => {
                    return Err(invalid(
                        "unsupported tool-result content or replay metadata",
                    ));
                }
            }
        }
        Ok(format_tool_result_text(&texts, has_image))
    }
}
