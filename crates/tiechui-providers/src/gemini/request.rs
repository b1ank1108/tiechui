use std::collections::BTreeSet;

use serde_json::{Value, json};
use tiechui_config::{ModelConfig, Thinking, ThinkingLevel, ThinkingLevelValue};
use tiechui_model::{
    Content, Message, ModelRequest, OpaqueData, ReasoningLevel, Role, ToolCall, ToolResult,
    ToolSpec,
};

use crate::{ErrorKind, ProviderError};

pub(crate) const FOREIGN_TOOL_CALL_MARKER: &str = "tiechui:gemini:foreign_tool_call";
const SKIP_THOUGHT_SIGNATURE_VALIDATOR: &str = "skip_thought_signature_validator";

pub(crate) fn requires_thought_signature_migration(model: &ModelConfig) -> bool {
    crate::presets::gemini_major(&model.id).is_some_and(|major| major >= 3)
        || (model.reasoning && model.thinking == Thinking::Adaptive)
}

fn invalid(message: &str) -> ProviderError {
    ProviderError::new(ErrorKind::InvalidRequest, message)
}

fn supports_multimodal_function_response(model_id: &str) -> bool {
    crate::presets::gemini_major(model_id).is_some_and(|major| major >= 3)
}

pub(crate) fn encode(request: &ModelRequest, model: &ModelConfig) -> Result<Value, ProviderError> {
    let generation_config = encode_generation_config(request, model)?;
    let (system_parts, contents) = MessageEncoder::encode_all(
        &request.messages,
        model.images,
        supports_multimodal_function_response(&model.id),
    )?;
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

fn budget_bounds(model_id: &str) -> (u64, Option<u64>) {
    if crate::presets::is_gemini_2_5_pro(model_id) {
        (128, Some(32_768))
    } else if crate::presets::is_gemini_2_5_flash_lite(model_id) {
        (512, Some(24_576))
    } else if crate::presets::is_gemini_2_5_flash(model_id) {
        (1, Some(24_576))
    } else {
        (1, None)
    }
}

fn fit_budget(
    request: &ModelRequest,
    model: &ModelConfig,
    budget: u64,
    max_output: &mut u64,
) -> Result<i64, ProviderError> {
    if budget == 0 {
        if crate::presets::is_gemini_2_5_pro(&model.id) {
            return Err(invalid("gemini-2.5-pro does not support thinkingBudget 0"));
        }
        return Ok(0);
    }
    let (min_budget, max_budget) = budget_bounds(&model.id);
    let mut budget = budget.max(min_budget);
    if let Some(cap) = max_budget {
        budget = budget.min(cap);
    }
    if let Some(cap) = request.max_output {
        let expanded = cap.saturating_add(budget).min(model.max_output);
        *max_output = crate::estimate::clamp(request, model.context_window, expanded);
    }
    let room = max_output.saturating_sub(1024);
    if room >= min_budget {
        Ok(budget.min(room) as i64)
    } else if min_budget > 1 {
        Ok(-1)
    } else {
        Ok(budget.min(1024) as i64)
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
    let fitted = fit_budget(request, model, budget, max_output)?;
    Ok(json!({
        "includeThoughts": fitted != 0,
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

fn strip_base64_padding(bytes: &[u8]) -> Option<&[u8]> {
    if bytes.len() < 2 || bytes.len() % 4 == 1 {
        return None;
    }
    let trimmed = bytes
        .strip_suffix(b"==")
        .or_else(|| bytes.strip_suffix(b"="))
        .unwrap_or(bytes);
    let has_pad = trimmed.len() != bytes.len();
    if has_pad && !bytes.len().is_multiple_of(4) {
        return None;
    }
    Some(trimmed)
}

fn is_base64_body(bytes: &[u8]) -> bool {
    let mut standard = false;
    let mut url_safe = false;
    for &byte in bytes {
        if byte.is_ascii_alphanumeric() {
            continue;
        }
        match byte {
            b'+' | b'/' => standard = true,
            b'-' | b'_' => url_safe = true,
            _ => return false,
        }
    }
    !(standard && url_safe)
}

fn is_valid_base64_signature(sig: &str) -> bool {
    strip_base64_padding(sig.as_bytes()).is_some_and(is_base64_body)
}

fn text_thought_signature(opaque: Option<&OpaqueData>) -> Result<Option<&str>, ProviderError> {
    match opaque {
        None => Ok(None),
        Some(OpaqueData(sig))
            if sig != SKIP_THOUGHT_SIGNATURE_VALIDATOR && is_valid_base64_signature(sig) =>
        {
            Ok(Some(sig.as_str()))
        }
        Some(_) => Err(invalid("unsupported assistant content or replay metadata")),
    }
}

enum ToolCallSignature<'a> {
    None,
    Explicit(&'a str),
    ForeignImported,
}

fn tool_call_thought_signature(
    opaque: Option<&OpaqueData>,
) -> Result<ToolCallSignature<'_>, ProviderError> {
    match opaque {
        None => Ok(ToolCallSignature::None),
        Some(OpaqueData(sig)) if sig == FOREIGN_TOOL_CALL_MARKER => {
            Ok(ToolCallSignature::ForeignImported)
        }
        Some(OpaqueData(sig))
            if sig == SKIP_THOUGHT_SIGNATURE_VALIDATOR || is_valid_base64_signature(sig) =>
        {
            Ok(ToolCallSignature::Explicit(sig.as_str()))
        }
        Some(_) => Err(invalid("unsupported assistant content or replay metadata")),
    }
}

fn encode_text_or_thought(
    text: &str,
    thought: bool,
    opaque: Option<&OpaqueData>,
) -> Result<Option<Value>, ProviderError> {
    let sig = text_thought_signature(opaque)?;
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

fn collect_tool_result_content(
    blocks: &[Content],
    images_supported: bool,
) -> Result<(String, Vec<Value>), ProviderError> {
    let mut texts = Vec::new();
    let mut images = Vec::new();
    for block in blocks {
        match block {
            Content::Text { text, opaque: None } if !text.is_empty() => {
                texts.push(text.as_str());
            }
            Content::Text { opaque: None, .. } => {}
            Content::Image { mime_type, data } => {
                images.push(encode_image(mime_type, data, images_supported)?);
            }
            _ => {
                return Err(invalid(
                    "unsupported tool-result content or replay metadata",
                ));
            }
        }
    }
    let text = format_tool_result_text(&texts, !images.is_empty());
    Ok((text, images))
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

struct PendingCall {
    id: String,
    name: String,
    response: Option<Value>,
    images: Vec<Value>,
}

struct ResolvedCall {
    name: String,
    response: Value,
    images: Vec<Value>,
}

fn resolve_pending_calls(
    calls: Vec<PendingCall>,
    at_end: bool,
) -> Result<Vec<ResolvedCall>, ProviderError> {
    let mut resolved = Vec::with_capacity(calls.len());
    for slot in calls {
        let Some(response) = slot.response else {
            let message = if at_end {
                "history ends with unresolved tool calls"
            } else {
                "tool calls must have results before the next user or assistant message"
            };
            return Err(invalid(message));
        };
        resolved.push(ResolvedCall {
            name: slot.name,
            response,
            images: slot.images,
        });
    }
    Ok(resolved)
}

fn build_tool_response_parts(calls: Vec<ResolvedCall>, multimodal: bool) -> Vec<Value> {
    let mut parts = Vec::with_capacity(calls.len());
    let mut trailing_images = Vec::new();
    for (idx, call) in calls.into_iter().enumerate() {
        let mut response = json!({ "name": call.name, "response": call.response });
        if !call.images.is_empty() {
            if multimodal {
                response["parts"] = Value::Array(call.images);
            } else {
                trailing_images.push((idx + 1, call.name, call.images));
            }
        }
        parts.push(json!({ "functionResponse": response }));
    }
    for (position, name, mut images) in trailing_images {
        parts.push(json!({
            "text": format!("Attached image(s) from function response #{position} ({name}):")
        }));
        parts.append(&mut images);
    }
    parts
}

enum AssistantPart {
    Other(Value),
    ToolCall { part: Value, foreign: bool },
}

struct MessageEncoder {
    images: bool,
    multimodal_tool_response: bool,
    system_parts: Vec<Value>,
    contents: Vec<Value>,
    pending_calls: Vec<PendingCall>,
    seen_calls: BTreeSet<String>,
    current_turn_start: usize,
    foreign_first_calls: Vec<(usize, usize)>,
}

impl MessageEncoder {
    fn encode_all(
        messages: &[Message],
        images: bool,
        multimodal_tool_response: bool,
    ) -> Result<(Vec<Value>, Vec<Value>), ProviderError> {
        let mut encoder = Self {
            images,
            multimodal_tool_response,
            system_parts: Vec::new(),
            contents: Vec::new(),
            pending_calls: Vec::new(),
            seen_calls: BTreeSet::new(),
            current_turn_start: 0,
            foreign_first_calls: Vec::new(),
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
        if self.pending_calls.is_empty() {
            return Ok(());
        }
        let calls = resolve_pending_calls(std::mem::take(&mut self.pending_calls), at_end)?;
        let parts = build_tool_response_parts(calls, self.multimodal_tool_response);
        self.contents
            .push(json!({ "role": "user", "parts": parts }));
        Ok(())
    }

    fn apply_foreign_call_signatures(&mut self) {
        for &(content_idx, part_idx) in &self.foreign_first_calls {
            if content_idx >= self.current_turn_start
                && let Some(part) = self
                    .contents
                    .get_mut(content_idx)
                    .and_then(|entry| entry.get_mut("parts"))
                    .and_then(Value::as_array_mut)
                    .and_then(|parts| parts.get_mut(part_idx))
            {
                part["thoughtSignature"] = json!(SKIP_THOUGHT_SIGNATURE_VALIDATOR);
            }
        }
    }

    fn finish(mut self) -> Result<(Vec<Value>, Vec<Value>), ProviderError> {
        self.flush_tools(true)?;
        if self.contents.is_empty() {
            return Err(invalid(
                "at least one user or assistant message is required",
            ));
        }
        self.apply_foreign_call_signatures();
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
            self.current_turn_start = self.contents.len();
        }
        Ok(())
    }

    fn push_assistant(&mut self, blocks: &[Content]) -> Result<(), ProviderError> {
        let mut parts = Vec::new();
        let mut seen_call = false;
        let mut foreign_first_part = None;
        for block in blocks {
            match self.encode_assistant_block(block)? {
                Some(AssistantPart::ToolCall { part, foreign }) => {
                    if !seen_call {
                        seen_call = true;
                        foreign_first_part = foreign.then_some(parts.len());
                    }
                    parts.push(part);
                }
                Some(AssistantPart::Other(part)) => parts.push(part),
                None => {}
            }
        }
        if !parts.is_empty() {
            if let Some(part_idx) = foreign_first_part {
                self.foreign_first_calls
                    .push((self.contents.len(), part_idx));
            }
            self.contents
                .push(json!({ "role": "model", "parts": parts }));
        }
        Ok(())
    }

    fn encode_assistant_block(
        &mut self,
        block: &Content,
    ) -> Result<Option<AssistantPart>, ProviderError> {
        match block {
            Content::Thinking {
                text,
                redacted: false,
                opaque,
            } => Ok(encode_text_or_thought(text, true, opaque.as_ref())?.map(AssistantPart::Other)),
            Content::Text { text, opaque } => {
                Ok(encode_text_or_thought(text, false, opaque.as_ref())?.map(AssistantPart::Other))
            }
            Content::ToolCall(call) => self.encode_tool_call(call).map(Some),
            _ => Err(invalid("unsupported assistant content or replay metadata")),
        }
    }

    fn encode_tool_call(&mut self, call: &ToolCall) -> Result<AssistantPart, ProviderError> {
        let sig = tool_call_thought_signature(call.opaque.as_ref())?;
        if call.id.is_empty()
            || call.name.is_empty()
            || !call.arguments.is_object()
            || !self.seen_calls.insert(call.id.clone())
        {
            return Err(invalid(
                "tool calls require unique ids, names, and object arguments",
            ));
        }
        self.pending_calls.push(PendingCall {
            id: call.id.clone(),
            name: call.name.clone(),
            response: None,
            images: Vec::new(),
        });
        // Native Gemini Protobuf FunctionCall rejects `id`; tool responses match by `name` and position.
        let mut part = json!({
            "functionCall": { "name": call.name, "args": call.arguments }
        });
        let foreign = match sig {
            ToolCallSignature::None => false,
            ToolCallSignature::Explicit(value) => {
                part["thoughtSignature"] = json!(value);
                false
            }
            ToolCallSignature::ForeignImported => true,
        };
        Ok(AssistantPart::ToolCall { part, foreign })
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
        let Some(slot_idx) = self
            .pending_calls
            .iter()
            .position(|slot| slot.id == result.call_id && slot.response.is_none())
        else {
            return Err(invalid("tool result has no pending call or is duplicated"));
        };
        let (text, images) = collect_tool_result_content(&result.content, self.images)?;
        let response = if result.is_error {
            json!({ "error": text })
        } else {
            json!({ "output": text })
        };
        self.pending_calls[slot_idx].response = Some(response);
        self.pending_calls[slot_idx].images = images;
        Ok(())
    }
}
