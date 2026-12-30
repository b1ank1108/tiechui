use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use tiechui_model::{
    Content, Message, ReasoningLevel, Role, StopReason, StreamEvent, ToolCall, Usage,
};
use tiechui_providers::{ErrorKind, ProviderError};
use tiechui_session::ModelRef;

use super::loop_guard::{LoopGuard, LoopTrip};
use super::provider_error;

#[derive(Default)]
pub(crate) struct Response {
    blocks: BTreeMap<u32, Content>,
    arguments: BTreeMap<u32, String>,
}

#[derive(Clone, Copy)]
pub(crate) struct ThinkingDropRetryContext {
    pub retries: u32,
    pub turn_started: Instant,
}

#[derive(Clone, Copy, Default)]
pub(crate) struct PreCommitBufferPolicy {
    pub silent_thinking_loop: bool,
    pub silent_thinking_drop: Option<ThinkingDropRetryContext>,
}

impl PreCommitBufferPolicy {
    pub fn should_buffer(self) -> bool {
        self.silent_thinking_loop || self.silent_thinking_drop.is_some()
    }
}

pub(crate) struct AttemptOutput {
    pub message: Message,
    pub requested_model: ModelRef,
    pub origin: ModelRef,
    pub usage: Usage,
    pub reasoning: Option<ReasoningLevel>,
    pub silent_drop_retry_delay: Option<Duration>,
}

pub(crate) enum RequestOutcome {
    Finished(StopReason),
    LoopDetected(LoopTrip),
    BudgetTimeout,
    Error(ProviderError),
}

impl RequestOutcome {
    pub fn is_ok(&self) -> bool {
        matches!(self, Self::Finished(_))
    }

    pub fn is_length(&self) -> bool {
        matches!(self, Self::Finished(StopReason::Length))
    }
}

pub(crate) const MAX_PRE_COMMIT_BUFFERED_EVENTS: usize = 2048;
pub(crate) const MAX_PRE_COMMIT_BUFFERED_BYTES: usize = 256 * 1024;

pub(crate) struct StreamState {
    pub response: Response,
    pub guard: LoopGuard,
    pub origin: ModelRef,
    pub accounted: Option<(String, Usage)>,
    pub reported: Option<Usage>,
    pub buffering_pre_commit: bool,
    pub buffer_cap_exceeded: bool,
    pub buffered_bytes: usize,
    pub buffered_events: Vec<StreamEvent>,
}

impl StreamState {
    pub fn new(origin: ModelRef, buffer_pre_commit: bool) -> Self {
        Self {
            response: Response::default(),
            guard: LoopGuard::default(),
            origin,
            accounted: None,
            reported: None,
            buffering_pre_commit: buffer_pre_commit,
            buffer_cap_exceeded: false,
            buffered_bytes: 0,
            buffered_events: Vec::new(),
        }
    }

    pub fn can_discard_pre_commit(&self) -> bool {
        self.buffering_pre_commit && !self.buffer_cap_exceeded && !self.guard.has_visible_output()
    }

    pub fn usage(&self) -> Usage {
        self.accounted
            .as_ref()
            .map(|(_, usage)| *usage)
            .or(self.reported)
            .unwrap_or_else(partial_usage)
    }
}

pub(crate) fn stream_event_buffered_bytes(event: &StreamEvent) -> usize {
    match event {
        StreamEvent::ThinkingDelta { delta, .. }
        | StreamEvent::TextDelta { delta, .. }
        | StreamEvent::ToolCallArgumentsDelta { delta, .. } => delta.len(),
        StreamEvent::ToolCallStart { id, name, .. } => id.len() + name.len(),
        StreamEvent::ContentComplete { content, .. } => match content {
            Content::Text { text, opaque } => text.len() + opaque.as_ref().map_or(0, |o| o.0.len()),
            Content::Thinking { text, opaque, .. } => {
                text.len() + opaque.as_ref().map_or(0, |o| o.0.len())
            }
            Content::Image { mime_type, data } => mime_type.len() + data.len(),
            Content::ToolCall(call) => {
                call.id.len() + call.name.len() + call.opaque.as_ref().map_or(0, |o| o.0.len())
            }
            Content::ToolResult(res) => res.call_id.len(),
        },
        StreamEvent::ResponseModel { model } => model.0.len(),
        StreamEvent::Usage { .. } | StreamEvent::Finish { .. } => 0,
    }
}

pub(crate) fn partial_usage() -> Usage {
    Usage {
        partial: true,
        ..Usage::default()
    }
}

pub(crate) fn finish_outcome(reason: StopReason) -> RequestOutcome {
    match reason {
        StopReason::Cancelled => {
            RequestOutcome::Error(provider_error(ErrorKind::Cancelled, "request cancelled"))
        }
        StopReason::Error => RequestOutcome::Error(provider_error(
            ErrorKind::InvalidRequest,
            "provider ended with an error",
        )),
        other => RequestOutcome::Finished(other),
    }
}

impl Response {
    pub fn indices(&self) -> Vec<u32> {
        self.blocks.keys().copied().collect()
    }
    pub fn apply(&mut self, event: StreamEvent) {
        match event {
            StreamEvent::TextDelta { index, delta } => {
                let block = self.blocks.entry(index).or_insert_with(|| Content::Text {
                    text: String::new(),
                    opaque: None,
                });
                if let Content::Text { text, .. } = block {
                    text.push_str(&delta);
                }
            }
            StreamEvent::ThinkingDelta { index, delta } => {
                let block = self
                    .blocks
                    .entry(index)
                    .or_insert_with(|| Content::Thinking {
                        text: String::new(),
                        redacted: false,
                        opaque: None,
                    });
                if let Content::Thinking { text, .. } = block {
                    text.push_str(&delta);
                }
            }
            StreamEvent::ToolCallStart { index, id, name } => {
                self.blocks.insert(
                    index,
                    Content::ToolCall(ToolCall {
                        id,
                        name,
                        arguments: serde_json::json!({}),
                        opaque: None,
                    }),
                );
            }
            StreamEvent::ToolCallArgumentsDelta { index, delta } => {
                self.arguments.entry(index).or_default().push_str(&delta);
            }
            StreamEvent::ContentComplete { index, content } => {
                self.arguments.remove(&index);
                self.blocks.insert(index, content);
            }
            StreamEvent::ResponseModel { .. }
            | StreamEvent::Finish { .. }
            | StreamEvent::Usage { .. } => {}
        }
    }

    pub fn message(&self) -> Message {
        let mut blocks = self.blocks.clone();
        for (index, raw) in &self.arguments {
            if let Some(Content::ToolCall(call)) = blocks.get_mut(index) {
                call.arguments = serde_json::from_str(raw)
                    .unwrap_or_else(|_| serde_json::Value::String(raw.clone()));
            }
        }
        Message {
            role: Role::Assistant,
            content: blocks.into_values().collect(),
            opaque: None,
        }
    }
}
