use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};
use tiechui_model::{Content, ModelId, OpaqueData, StopReason, StreamEvent, ToolCall, Usage};

use crate::error::classify;
use crate::{ErrorKind, ProviderError, TerminalRejection};

#[derive(Deserialize, Default)]
struct WireUsage {
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    cache_read_input_tokens: Option<u64>,
    cache_creation_input_tokens: Option<u64>,
    cache_creation: Option<CacheCreation>,
    output_tokens_details: Option<OutputDetails>,
}

#[derive(Deserialize)]
struct CacheCreation {
    ephemeral_1h_input_tokens: Option<u64>,
}

#[derive(Deserialize)]
struct OutputDetails {
    thinking_tokens: Option<u64>,
}

impl WireUsage {
    fn update(self, usage: &mut Usage) {
        if let Some(value) = self.input_tokens {
            usage.input = value;
        }
        if let Some(value) = self.output_tokens {
            usage.output = value;
        }
        if let Some(value) = self.cache_read_input_tokens {
            usage.cache_read = value;
        }
        if let Some(value) = self.cache_creation_input_tokens {
            usage.cache_write = value;
        }
        if let Some(value) = self
            .cache_creation
            .and_then(|details| details.ephemeral_1h_input_tokens)
        {
            usage.cache_write_1h = value;
        }
        if let Some(value) = self
            .output_tokens_details
            .and_then(|details| details.thinking_tokens)
        {
            usage.reasoning = value;
        }
    }
}

#[derive(Deserialize)]
struct StartMessage {
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    usage: Option<WireUsage>,
}

#[derive(Deserialize)]
struct MessageDelta {
    stop_reason: Option<String>,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum WireEvent {
    MessageStart {
        message: StartMessage,
    },
    ContentBlockStart {
        index: u32,
        content_block: WireBlock,
    },
    ContentBlockDelta {
        index: u32,
        delta: Value,
    },
    ContentBlockStop {
        index: u32,
    },
    MessageDelta {
        delta: MessageDelta,
        usage: Option<WireUsage>,
    },
    MessageStop,
    Error {
        error: Value,
    },
    #[serde(other)]
    Unknown,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum WireBlock {
    Text {
        #[serde(default)]
        text: String,
    },
    Thinking {
        #[serde(default)]
        thinking: String,
        #[serde(default)]
        signature: String,
    },
    RedactedThinking {
        data: String,
    },
    Fallback,
    ToolUse {
        id: String,
        name: String,
        #[serde(default = "empty_object")]
        input: Value,
    },
    #[serde(other)]
    Unsupported,
}

fn empty_object() -> Value {
    json!({})
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum WireDelta {
    TextDelta {
        text: String,
    },
    ThinkingDelta {
        thinking: String,
    },
    SignatureDelta {
        signature: String,
    },
    InputJsonDelta {
        partial_json: String,
    },
    #[serde(other)]
    Unsupported,
}

enum Block {
    Text(String),
    Thinking { text: String, signature: String },
    RedactedThinking(String),
    Tool { call: ToolCall, fragments: String },
}

#[derive(Default)]
pub(super) struct State {
    pub(super) requested_model: Option<ModelId>,
    started: bool,
    finished: bool,
    seen: BTreeSet<u32>,
    ignored: BTreeSet<u32>,
    blocks: BTreeMap<u32, Block>,
    usage: Usage,
    usage_update: Option<Usage>,
    input_seen: bool,
    output_seen: bool,
    reason: Option<StopReason>,
}

fn is_handled_event(name: &str) -> bool {
    matches!(
        name,
        "message"
            | "message_start"
            | "content_block_start"
            | "content_block_delta"
            | "content_block_stop"
            | "message_delta"
            | "message_stop"
            | "error"
    )
}

fn apply_block_delta(
    index: u32,
    block: &mut Block,
    delta: WireDelta,
) -> Result<Option<StreamEvent>, ProviderError> {
    match (block, delta) {
        (_, WireDelta::Unsupported) => Ok(None),
        (Block::Text(text), WireDelta::TextDelta { text: delta }) => {
            text.push_str(&delta);
            Ok(Some(StreamEvent::TextDelta { index, delta }))
        }
        (Block::Thinking { text, .. }, WireDelta::ThinkingDelta { thinking: delta }) => {
            text.push_str(&delta);
            Ok(Some(StreamEvent::ThinkingDelta { index, delta }))
        }
        (Block::Thinking { signature, .. }, WireDelta::SignatureDelta { signature: delta }) => {
            signature.push_str(&delta);
            Ok(None)
        }
        (
            Block::Tool { fragments, .. },
            WireDelta::InputJsonDelta {
                partial_json: delta,
            },
        ) => {
            fragments.push_str(&delta);
            Ok(Some(StreamEvent::ToolCallArgumentsDelta { index, delta }))
        }
        _ => Err(ProviderError::stream(
            "content delta does not match its block",
        )),
    }
}

fn finish_block(block: Block) -> Result<Content, ProviderError> {
    match block {
        Block::Text(text) => Ok(Content::Text { text, opaque: None }),
        Block::Thinking { text, signature } => Ok(Content::Thinking {
            text,
            redacted: false,
            opaque: (!signature.is_empty()).then_some(OpaqueData(signature)),
        }),
        Block::RedactedThinking(data) => Ok(Content::Thinking {
            text: String::new(),
            redacted: true,
            opaque: Some(OpaqueData(data)),
        }),
        Block::Tool {
            mut call,
            fragments,
        } => {
            if !fragments.is_empty() {
                call.arguments = serde_json::from_str(&fragments)
                    .map_err(|_| ProviderError::stream("invalid completed tool-call JSON"))?;
            }
            if !call.arguments.is_object() {
                return Err(ProviderError::stream(
                    "tool-call arguments must be an object",
                ));
            }
            Ok(Content::ToolCall(call))
        }
    }
}

fn parse_stop_reason(reason: &str) -> Result<StopReason, ProviderError> {
    match reason {
        "end_turn" | "stop_sequence" | "pause_turn" => Ok(StopReason::EndTurn),
        "max_tokens" => Ok(StopReason::Length),
        "tool_use" => Ok(StopReason::ToolUse),
        "refusal" | "sensitive" => Err(ProviderError::new(
            ErrorKind::InvalidRequest,
            "provider refused to complete the response",
        )
        .with_terminal_rejection(TerminalRejection::ContentPolicy)),
        _ => Err(ProviderError::stream("unrecognized stop reason")),
    }
}

impl State {
    pub(super) fn new(model: ModelId) -> Self {
        Self {
            requested_model: Some(model),
            ..Self::default()
        }
    }
    pub(super) fn finished(&self) -> bool {
        self.finished
    }

    fn record_usage(&mut self, usage: WireUsage) {
        self.input_seen |= usage.input_tokens.is_some();
        self.output_seen |= usage.output_tokens.is_some();
        usage.update(&mut self.usage);
        self.usage.partial = !self.input_seen || !self.output_seen;
    }

    fn claim_block_index(&mut self, index: u32) -> Result<(), ProviderError> {
        self.ignored.remove(&index);
        if !self.seen.insert(index) {
            return Err(ProviderError::stream("duplicate content block index"));
        }
        Ok(())
    }

    fn on_message_start(
        &mut self,
        message: StartMessage,
    ) -> Result<Vec<StreamEvent>, ProviderError> {
        if self.started {
            return Err(ProviderError::stream("duplicate message_start"));
        }
        self.started = true;
        let mut events = Vec::new();
        if let Some(model) = message.model.filter(|model| !model.is_empty())
            && let Some((provider, requested)) = self
                .requested_model
                .as_ref()
                .and_then(|id| id.0.split_once('/'))
            && model != requested
        {
            events.push(StreamEvent::ResponseModel {
                model: ModelId(format!("{provider}/{model}")),
            });
        }
        if let Some(usage) = message.usage {
            self.record_usage(usage);
            events.push(StreamEvent::Usage { usage: self.usage });
        }
        Ok(events)
    }

    fn start_text_block(
        &mut self,
        index: u32,
        text: String,
    ) -> Result<Vec<StreamEvent>, ProviderError> {
        self.claim_block_index(index)?;
        let mut events = Vec::new();
        if !text.is_empty() {
            events.push(StreamEvent::TextDelta {
                index,
                delta: text.clone(),
            });
        }
        self.blocks.insert(index, Block::Text(text));
        Ok(events)
    }

    fn start_thinking_block(
        &mut self,
        index: u32,
        thinking: String,
        signature: String,
    ) -> Result<Vec<StreamEvent>, ProviderError> {
        self.claim_block_index(index)?;
        let mut events = Vec::new();
        if !thinking.is_empty() {
            events.push(StreamEvent::ThinkingDelta {
                index,
                delta: thinking.clone(),
            });
        }
        self.blocks.insert(
            index,
            Block::Thinking {
                text: thinking,
                signature,
            },
        );
        Ok(events)
    }

    fn start_tool_block(
        &mut self,
        index: u32,
        id: String,
        name: String,
        input: Value,
    ) -> Result<Vec<StreamEvent>, ProviderError> {
        self.claim_block_index(index)?;
        if !super::request::valid_id(&id) || name.is_empty() || !input.is_object() {
            return Err(ProviderError::stream("invalid tool-call block"));
        }
        let events = vec![StreamEvent::ToolCallStart {
            index,
            id: id.clone(),
            name: name.clone(),
        }];
        self.blocks.insert(
            index,
            Block::Tool {
                call: ToolCall {
                    id,
                    name,
                    arguments: input,
                    opaque: None,
                },
                fragments: String::new(),
            },
        );
        Ok(events)
    }

    fn on_block_start(
        &mut self,
        index: u32,
        content_block: WireBlock,
    ) -> Result<Vec<StreamEvent>, ProviderError> {
        match content_block {
            WireBlock::Fallback if !self.seen.is_empty() => Err(ProviderError::stream(
                "Anthropic performed an unsupported mid-output model fallback",
            )),
            WireBlock::Fallback | WireBlock::Unsupported => {
                self.ignored.insert(index);
                Ok(Vec::new())
            }
            WireBlock::Text { text } => self.start_text_block(index, text),
            WireBlock::Thinking {
                thinking,
                signature,
            } => self.start_thinking_block(index, thinking, signature),
            WireBlock::RedactedThinking { data } => {
                self.claim_block_index(index)?;
                self.blocks.insert(index, Block::RedactedThinking(data));
                Ok(Vec::new())
            }
            WireBlock::ToolUse { id, name, input } => self.start_tool_block(index, id, name, input),
        }
    }

    fn on_block_delta(
        &mut self,
        index: u32,
        delta: Value,
    ) -> Result<Vec<StreamEvent>, ProviderError> {
        if self.ignored.contains(&index) {
            return Ok(Vec::new());
        }
        let block = self
            .blocks
            .get_mut(&index)
            .ok_or_else(|| ProviderError::stream("delta for inactive content block"))?;
        let delta: WireDelta = serde_json::from_value(delta)
            .map_err(|_| ProviderError::stream("invalid content delta"))?;
        Ok(apply_block_delta(index, block, delta)?
            .into_iter()
            .collect())
    }

    fn on_block_stop(&mut self, index: u32) -> Result<Vec<StreamEvent>, ProviderError> {
        if self.ignored.contains(&index) {
            return Ok(Vec::new());
        }
        let block = self
            .blocks
            .remove(&index)
            .ok_or_else(|| ProviderError::stream("stop for inactive content block"))?;
        let content = finish_block(block)?;
        Ok(vec![StreamEvent::ContentComplete { index, content }])
    }

    fn on_message_delta(
        &mut self,
        delta: MessageDelta,
        usage: Option<WireUsage>,
    ) -> Result<Vec<StreamEvent>, ProviderError> {
        if let Some(usage) = usage {
            self.record_usage(usage);
            self.usage_update = Some(self.usage);
        }
        if let Some(reason) = delta.stop_reason {
            self.reason = Some(parse_stop_reason(&reason)?);
        }
        Ok(Vec::new())
    }

    fn on_message_stop(&mut self) -> Result<Vec<StreamEvent>, ProviderError> {
        if !self.blocks.is_empty() {
            return Err(ProviderError::stream(
                "message_stop before all content blocks completed",
            ));
        }
        let reason = self
            .reason
            .ok_or_else(|| ProviderError::stream("message_stop without a stop reason"))?;
        self.finished = true;
        self.usage.partial = !self.input_seen || !self.output_seen;
        Ok(vec![StreamEvent::Finish {
            reason,
            usage: self.usage,
        }])
    }

    fn dispatch(
        &mut self,
        event: WireEvent,
        retry_after: Option<Duration>,
    ) -> Result<Vec<StreamEvent>, ProviderError> {
        match event {
            WireEvent::Error { error } => Err(classify(None, &error, retry_after)),
            WireEvent::Unknown => Ok(Vec::new()),
            WireEvent::MessageStart { message } => self.on_message_start(message),
            WireEvent::ContentBlockStart {
                index,
                content_block,
            } => self.on_block_start(index, content_block),
            WireEvent::ContentBlockDelta { index, delta } => self.on_block_delta(index, delta),
            WireEvent::ContentBlockStop { index } => self.on_block_stop(index),
            WireEvent::MessageDelta { delta, usage } => self.on_message_delta(delta, usage),
            WireEvent::MessageStop => self.on_message_stop(),
        }
    }

    pub(super) fn accept(
        &mut self,
        name: &str,
        data: &str,
        retry_after: Option<Duration>,
    ) -> Result<Vec<StreamEvent>, ProviderError> {
        if !is_handled_event(name) {
            return Ok(Vec::new());
        }
        let event: WireEvent = serde_json::from_str(data)
            .map_err(|_| ProviderError::stream("invalid SSE event JSON"))?;
        if !self.started
            && !matches!(
                event,
                WireEvent::Error { .. } | WireEvent::Unknown | WireEvent::MessageStart { .. }
            )
        {
            return Err(ProviderError::stream("event before message_start"));
        }
        self.dispatch(event, retry_after)
    }
}

impl crate::transport::Decoder for State {
    fn take_usage(&mut self) -> Option<Usage> {
        self.usage_update.take()
    }
    fn accept(
        &mut self,
        name: &str,
        data: &str,
        delay: Option<Duration>,
    ) -> Result<Vec<StreamEvent>, ProviderError> {
        self.accept(name, data, delay)
    }

    fn eof(&mut self) -> Result<Vec<StreamEvent>, ProviderError> {
        Err(ProviderError::stream("stream ended before message_stop"))
    }

    fn finished(&self) -> bool {
        self.finished()
    }
}
