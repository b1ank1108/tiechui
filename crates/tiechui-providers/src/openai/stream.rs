use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};
use tiechui_model::{Content, OpaqueData, StopReason, StreamEvent, ToolCall, Usage};

use crate::error::classify;
use crate::transport::Decoder;
use crate::{ErrorKind, ProviderError, TerminalRejection};

#[derive(Default, Deserialize)]
struct Chunk {
    #[serde(default)]
    choices: Vec<Choice>,
    usage: Option<WireUsage>,
}

#[derive(Deserialize)]
struct Choice {
    delta: Option<Delta>,
    finish_reason: Option<String>,
    usage: Option<WireUsage>,
}

#[derive(Default, Deserialize)]
struct Delta {
    content: Option<String>,
    refusal: Option<String>,
    reasoning_content: Option<String>,
    reasoning: Option<String>,
    reasoning_text: Option<String>,
    tool_calls: Option<Vec<ToolDelta>>,
    extra_content: Option<Value>,
}

#[derive(Deserialize)]
struct ToolDelta {
    index: Option<u32>,
    id: Option<String>,
    function: Option<FunctionDelta>,
    extra_content: Option<Value>,
}

fn update_thought_signature(slot: &mut Option<OpaqueData>, extra: Option<&Value>) {
    if let Some(opaque) = super::request::encode_thought_signature(extra) {
        *slot = Some(opaque);
    }
}

#[derive(Default, Deserialize)]
struct FunctionDelta {
    name: Option<String>,
    arguments: Option<String>,
}

#[derive(Deserialize)]
struct TokenDetails {
    cached_tokens: Option<u64>,
    cache_write_tokens: Option<u64>,
    reasoning_tokens: Option<u64>,
}

#[derive(Deserialize)]
struct WireUsage {
    prompt_tokens: Option<u64>,
    completion_tokens: Option<u64>,
    completion_tokens_details: Option<TokenDetails>,
    prompt_tokens_details: Option<TokenDetails>,
    prompt_cache_hit_tokens: Option<u64>,
    cached_tokens: Option<u64>,
}

impl WireUsage {
    fn neutral(self) -> Usage {
        let cache_read = self
            .prompt_tokens_details
            .as_ref()
            .and_then(|details| details.cached_tokens)
            .or(self.prompt_cache_hit_tokens)
            .or(self.cached_tokens)
            .unwrap_or(0);
        let cache_write = self
            .prompt_tokens_details
            .and_then(|details| details.cache_write_tokens)
            .unwrap_or(0);
        Usage {
            partial: self.prompt_tokens.is_none() || self.completion_tokens.is_none(),
            input: self
                .prompt_tokens
                .unwrap_or(0)
                .saturating_sub(cache_read)
                .saturating_sub(cache_write),
            output: self.completion_tokens.unwrap_or(0),
            cache_read,
            cache_write,
            reasoning: self
                .completion_tokens_details
                .and_then(|details| details.reasoning_tokens)
                .unwrap_or(0),
            ..Usage::default()
        }
    }
}

enum Block {
    Text(String),
    Thinking {
        text: String,
        field: String,
    },
    Tool {
        call: ToolCall,
        fragments: String,
        buffered: Vec<String>,
        started: bool,
        stream_index: Option<u32>,
    },
}

#[derive(Default)]
pub(super) struct State {
    blocks: Vec<Block>,
    text: Option<usize>,
    text_opaque: Option<OpaqueData>,
    thinking: Option<usize>,
    tools: BTreeMap<u32, usize>,
    tool_ids: BTreeMap<String, usize>,
    reason: Option<StopReason>,
    usage: Usage,
    usage_update: Option<Usage>,
    usage_seen: bool,
    finished: bool,
}

impl Delta {
    fn has_content(&self) -> bool {
        self.content.as_ref().is_some_and(|text| !text.is_empty())
            || self.refusal.as_ref().is_some_and(|text| !text.is_empty())
            || self
                .reasoning_content
                .as_ref()
                .is_some_and(|text| !text.is_empty())
            || self.reasoning.as_ref().is_some_and(|text| !text.is_empty())
            || self
                .reasoning_text
                .as_ref()
                .is_some_and(|text| !text.is_empty())
            || self
                .tool_calls
                .as_ref()
                .is_some_and(|calls| !calls.is_empty())
    }

    fn take_reasoning(&mut self) -> Option<(&'static str, String)> {
        [
            ("reasoning_content", self.reasoning_content.take()),
            ("reasoning", self.reasoning.take()),
            ("reasoning_text", self.reasoning_text.take()),
        ]
        .into_iter()
        .find_map(|(field, text)| text.filter(|text| !text.is_empty()).map(|t| (field, t)))
    }
}

fn parse_chunk(data: &str, delay: Option<Duration>) -> Result<Chunk, ProviderError> {
    let value: Value =
        serde_json::from_str(data).map_err(|_| ProviderError::stream("invalid SSE event JSON"))?;
    if value.get("error").is_some_and(|error| !error.is_null()) {
        return Err(classify(None, &value, delay));
    }
    serde_json::from_value(value).map_err(|_| ProviderError::stream("invalid completion chunk"))
}

fn parse_finish_reason(reason: &str) -> Result<StopReason, ProviderError> {
    match reason {
        "stop" | "end" => Ok(StopReason::EndTurn),
        "length" => Ok(StopReason::Length),
        "tool_calls" | "function_call" => Ok(StopReason::ToolUse),
        "content_filter" => Err(ProviderError::new(
            ErrorKind::InvalidRequest,
            "provider refused to complete the response",
        )
        .with_terminal_rejection(TerminalRejection::ContentPolicy)),
        _ => Err(ProviderError::stream("unrecognized stop reason")),
    }
}

fn emit_tool_progress(
    index: u32,
    call: &ToolCall,
    buffered: &mut Vec<String>,
    started: &mut bool,
    events: &mut Vec<StreamEvent>,
) {
    if !*started && !call.id.is_empty() && !call.name.is_empty() {
        *started = true;
        events.push(StreamEvent::ToolCallStart {
            index,
            id: call.id.clone(),
            name: call.name.clone(),
        });
    }
    if *started {
        for delta in buffered.drain(..) {
            events.push(StreamEvent::ToolCallArgumentsDelta { index, delta });
        }
    }
}

impl State {
    fn record_usage(&mut self, usage: WireUsage) {
        self.usage_seen = true;
        self.usage = usage.neutral();
        self.usage_update = Some(self.usage);
    }

    fn push_thinking_delta(
        &mut self,
        field: &'static str,
        text: String,
        events: &mut Vec<StreamEvent>,
    ) {
        let index = *self.thinking.get_or_insert_with(|| {
            self.blocks.push(Block::Thinking {
                text: String::new(),
                field: field.into(),
            });
            self.blocks.len() - 1
        });
        if let Block::Thinking { text: full, .. } = &mut self.blocks[index] {
            full.push_str(&text);
        }
        events.push(StreamEvent::ThinkingDelta {
            index: index as u32,
            delta: text,
        });
    }

    fn push_text_deltas(&mut self, parts: [Option<String>; 2], events: &mut Vec<StreamEvent>) {
        for text in parts.into_iter().flatten().filter(|text| !text.is_empty()) {
            let index = *self.text.get_or_insert_with(|| {
                self.blocks.push(Block::Text(String::new()));
                self.blocks.len() - 1
            });
            if let Block::Text(full) = &mut self.blocks[index] {
                full.push_str(&text);
            }
            events.push(StreamEvent::TextDelta {
                index: index as u32,
                delta: text,
            });
        }
    }

    fn resolve_tool_block(&mut self, stream_index: Option<u32>, id: Option<&str>) -> usize {
        // An existing index takes priority; later ids alias its first identity.
        stream_index
            .and_then(|index| self.tools.get(&index).copied())
            .or_else(|| id.and_then(|id| self.tool_ids.get(id).copied()))
            .unwrap_or_else(|| {
                self.blocks.push(Block::Tool {
                    call: ToolCall {
                        id: String::new(),
                        name: String::new(),
                        arguments: json!({}),
                        opaque: None,
                    },
                    fragments: String::new(),
                    buffered: Vec::new(),
                    started: false,
                    stream_index,
                });
                let index = self.blocks.len() - 1;
                if let Some(stream_index) = stream_index {
                    self.tools.insert(stream_index, index);
                }
                index
            })
    }

    fn apply_tool_delta(&mut self, tool: ToolDelta, events: &mut Vec<StreamEvent>) {
        let index = self.resolve_tool_block(tool.index, tool.id.as_deref());
        let Block::Tool {
            call,
            fragments,
            buffered,
            started,
            stream_index,
        } = &mut self.blocks[index]
        else {
            unreachable!()
        };
        if stream_index.is_none()
            && let Some(incoming) = tool.index
        {
            *stream_index = Some(incoming);
            self.tools.insert(incoming, index);
        }
        update_thought_signature(&mut call.opaque, tool.extra_content.as_ref());
        if let Some(id) = tool.id.filter(|id| !id.is_empty()) {
            self.tool_ids.insert(id.clone(), index);
            if call.id.is_empty() {
                call.id = id;
            }
        }
        let function = tool.function.unwrap_or_default();
        if let Some(name) = function.name.filter(|name| !name.is_empty())
            && call.name.is_empty()
        {
            call.name = name;
        }
        if let Some(delta) = function.arguments.filter(|text| !text.is_empty()) {
            fragments.push_str(&delta);
            buffered.push(delta);
        }
        emit_tool_progress(index as u32, call, buffered, started, events);
    }

    fn apply_delta(
        &mut self,
        mut delta: Delta,
        events: &mut Vec<StreamEvent>,
    ) -> Result<(), ProviderError> {
        if self.reason.is_some() && delta.has_content() {
            return Err(ProviderError::stream("content after finish_reason"));
        }
        if let Some((field, text)) = delta.take_reasoning() {
            self.push_thinking_delta(field, text, events);
        }
        self.push_text_deltas([delta.content, delta.refusal], events);
        update_thought_signature(&mut self.text_opaque, delta.extra_content.as_ref());
        for tool in delta.tool_calls.unwrap_or_default() {
            self.apply_tool_delta(tool, events);
        }
        Ok(())
    }

    fn apply_choice(
        &mut self,
        choice: Choice,
        has_usage: bool,
    ) -> Result<Vec<StreamEvent>, ProviderError> {
        let mut events = Vec::new();
        if !has_usage && let Some(usage) = choice.usage {
            self.record_usage(usage);
        }
        if let Some(delta) = choice.delta {
            self.apply_delta(delta, &mut events)?;
        }
        if let Some(reason) = choice.finish_reason.filter(|reason| !reason.is_empty()) {
            self.reason = Some(parse_finish_reason(&reason)?);
        }
        Ok(events)
    }

    fn complete(&mut self) -> Result<Vec<StreamEvent>, ProviderError> {
        let reason = self
            .reason
            .ok_or_else(|| ProviderError::stream("stream ended without finish_reason"))?;
        let mut events = Vec::new();
        let mut ids = BTreeSet::new();
        for (index, block) in self.blocks.iter().enumerate() {
            let content = match block {
                Block::Text(text) => Content::Text {
                    text: text.clone(),
                    opaque: self.text_opaque.clone(),
                },
                Block::Thinking { text, field } => Content::Thinking {
                    text: text.clone(),
                    redacted: false,
                    opaque: Some(OpaqueData(field.clone())),
                },
                Block::Tool {
                    call,
                    fragments,
                    started,
                    ..
                } => {
                    if !started || !ids.insert(&call.id) {
                        return Err(ProviderError::stream(
                            "incomplete or duplicate tool-call identity",
                        ));
                    }
                    let arguments = crate::transport::parse_tool_call_arguments(fragments)?;
                    Content::ToolCall(ToolCall {
                        arguments,
                        ..call.clone()
                    })
                }
            };
            events.push(StreamEvent::ContentComplete {
                index: index as u32,
                content,
            });
        }
        self.usage.partial |= !self.usage_seen;
        events.push(StreamEvent::Finish {
            reason,
            usage: self.usage,
        });
        self.finished = true;
        Ok(events)
    }
}

impl Decoder for State {
    fn take_usage(&mut self) -> Option<Usage> {
        self.usage_update.take()
    }
    fn accept(
        &mut self,
        _name: &str,
        data: &str,
        delay: Option<Duration>,
    ) -> Result<Vec<StreamEvent>, ProviderError> {
        if data.trim() == "[DONE]" {
            return self.complete();
        }
        let chunk = parse_chunk(data, delay)?;
        let choice = chunk.choices.into_iter().next();
        let has_usage = chunk.usage.is_some();
        // Usage-only chunks arrive after finish_reason, before the optional [DONE].
        if let Some(usage) = chunk.usage {
            self.record_usage(usage);
        }
        match choice {
            Some(choice) => self.apply_choice(choice, has_usage),
            None => Ok(Vec::new()),
        }
    }

    fn eof(&mut self) -> Result<Vec<StreamEvent>, ProviderError> {
        self.complete()
    }
    fn finished(&self) -> bool {
        self.finished
    }
}
