use std::path::PathBuf;

use async_trait::async_trait;
use tiechui_protocol::{
    ApprovalDecision, ApprovalRequest, CommandInfo, InputContent, ItemId, KnownItem, ModelInfo,
    SubagentState, ThinkingLevel, TokenUsage, TurnStatus,
};
use tokio::sync::mpsc;

pub const BOT_SESSION_FILE_ENV: &str = "CHUI_BOT_SESSION_FILE";
pub const TASK_CREDENTIAL_ENV: &str = "TIECHUI_TASK_CREDENTIAL";
pub const TASK_CHUI_ENV: &str = "TIECHUI_TASK_CHUI";

/// What `Backend::start` is given.
#[derive(Debug, Clone)]
pub struct StartParams {
    pub cwd: PathBuf,
    /// The model the client asked for, in the runtime's own naming.
    pub model: Option<String>,
    pub thinking: Option<ThinkingLevel>,
    /// The permission mode: `rules`, `auto` or `yolo`.
    pub mode: Option<String>,
    /// The external thread of an earlier run of this session; resume it instead of starting one.
    pub resume: Option<String>,
    /// Session-scoped environment variables injected into the runtime process.
    pub env: Vec<(String, String)>,
}

/// What `Backend::start` reports.
#[derive(Debug, Clone)]
pub struct Started {
    /// The runtime's own id of the thread, saved in the session so a reopen resumes it.
    pub external_id: String,
    /// False when `resume` was given but the runtime started a new thread instead.
    pub resumed: bool,
    pub model: ModelInfo,
    pub thinking: ThinkingLevel,
}

/// The immediate outcome of `Backend::start_turn`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnStart {
    /// The runtime accepted the turn synchronously.
    Started,
    /// The runtime received the start request and will report an async failure, if any, via
    /// `BackendEvent::TurnStartFailed { id, .. }`.
    Pending(u64),
}

/// The resolved outcome of an asynchronous `Backend::steer`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SteerOutcome {
    /// The running turn took the input.
    Accepted,
    /// The runtime could not take it into the running turn; the session queues it to run next.
    Rejected(String),
}

/// The outcome of `Backend::steer`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Steered {
    /// The running turn took the input.
    Accepted,
    /// The runtime cannot take it now (no active turn, a turn the input must not join); the
    /// session queues it to run after the turn.
    Rejected(String),
    /// The runtime accepted the request for delivery and will report its outcome via
    /// `BackendEvent::SteerResolved`.
    Pending(u64),
}

use crate::agents::ScopedItemId;

/// An item produced inside a sub-agent rather than by the root thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChildOf {
    /// The `ToolCall` item that spawned the sub-agent.
    pub parent_call_id: ItemId,
    pub agent_id: String,
}

/// A sub-agent item whose item id(s) are guaranteed by construction to be scoped.
#[derive(Debug, Clone, PartialEq)]
pub enum ScopedKnownItem {
    AssistantMessage {
        id: ScopedItemId,
        text: String,
    },
    Thinking {
        id: ScopedItemId,
        text: String,
    },
    ToolCall {
        id: ScopedItemId,
        name: String,
        arguments: serde_json::Value,
    },
    ToolResult {
        id: ScopedItemId,
        call_id: ScopedItemId,
        output: serde_json::Value,
        is_error: bool,
    },
}

impl ScopedKnownItem {
    pub fn id(&self) -> &ScopedItemId {
        match self {
            Self::AssistantMessage { id, .. }
            | Self::Thinking { id, .. }
            | Self::ToolCall { id, .. }
            | Self::ToolResult { id, .. } => id,
        }
    }

    pub fn into_known(self) -> KnownItem {
        match self {
            Self::AssistantMessage { id, text } => KnownItem::AssistantMessage {
                id: id.into_item_id(),
                text,
            },
            Self::Thinking { id, text } => KnownItem::Thinking {
                id: id.into_item_id(),
                text,
            },
            Self::ToolCall {
                id,
                name,
                arguments,
            } => KnownItem::ToolCall {
                id: id.into_item_id(),
                name,
                arguments,
            },
            Self::ToolResult {
                id,
                call_id,
                output,
                is_error,
            } => KnownItem::ToolResult {
                id: id.into_item_id(),
                call_id: call_id.into_item_id(),
                output,
                is_error,
                deferred: false,
                total_bytes: None,
            },
        }
    }
}

/// An item and where it was produced.
#[derive(Debug, Clone, PartialEq)]
pub enum BackendItem {
    Root(KnownItem),
    Child {
        item: ScopedKnownItem,
        child_of: ChildOf,
    },
}

impl BackendItem {
    pub fn root(item: KnownItem) -> Self {
        Self::Root(item)
    }

    pub fn child(child_of: ChildOf, item: ScopedKnownItem) -> Self {
        Self::Child { item, child_of }
    }
}

/// A sub-agent's lifecycle change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubagentUpdate {
    pub agent_id: String,
    pub parent_call_id: ItemId,
    pub name: Option<String>,
    pub state: SubagentState,
    pub message: Option<String>,
}

/// How a backend handles `Op::RunCommand`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandAction {
    /// Send the text as a normal user turn (or queue it if a turn is already running).
    Prompt(String),
    /// Updated the session's permission mode without opening a turn.
    PermissionMode(String),
}

/// What a backend reports, in order. Root items stream: `ItemStarted`, any number of merged
/// `ItemDelta`s and `ItemCompleted`. Sub-agent items are only ever completed.
#[derive(Debug, Clone, PartialEq)]
pub enum BackendEvent {
    ItemStarted(BackendItem),
    ItemDelta {
        item_id: ItemId,
        delta: String,
    },
    ItemCompleted(BackendItem),
    /// Usage of one model request; send it once per request.
    Usage(TokenUsage),
    /// The model's context window in tokens, when the runtime learns it after `Started`.
    ContextWindow(u64),
    Commands(Vec<CommandInfo>),
    Models(Vec<ModelInfo>),
    Approval {
        id: String,
        request: ApprovalRequest,
    },
    /// The runtime no longer waits for the approval.
    ApprovalWithdrawn {
        id: String,
    },
    Subagent(SubagentUpdate),
    /// The root thread's turn ended. Nothing else ends a turn.
    TurnCompleted {
        status: TurnStatus,
        error: Option<String>,
    },
    /// An asynchronously started root turn failed before the runtime opened it.
    TurnStartFailed {
        id: u64,
        error: String,
    },
    /// Outcome of an asynchronous steer identified by `Steered::Pending(id)`.
    SteerResolved {
        id: u64,
        outcome: SteerOutcome,
    },
    /// Nothing runs any more, neither the root thread nor sub-agents.
    Idle,
    Error(String),
    Exited(String),
}

/// A driver's connection to one external thread. Calls may wait on the runtime but must carry
/// their own timeouts. Dropping the backend must stop whatever it spawned.
#[async_trait]
pub trait Backend: Send {
    /// Starts the runtime, then starts or resumes the thread. Events arrive on the channel;
    /// when it closes the runtime is gone.
    async fn start(
        &mut self,
        params: StartParams,
    ) -> Result<(Started, mpsc::Receiver<BackendEvent>), String>;

    /// Starts a turn on the thread. The turn ends with `BackendEvent::TurnCompleted`.
    async fn start_turn(&mut self, input: &[InputContent]) -> Result<TurnStart, String>;

    /// Starts a turn with optional deterministic cross-runtime handoff context prepended.
    async fn start_turn_with_handoff(
        &mut self,
        input: &[InputContent],
        handoff: Option<&str>,
    ) -> Result<TurnStart, String> {
        let Some(handoff) = handoff.filter(|text| !text.is_empty()) else {
            return self.start_turn(input).await;
        };
        let mut combined = Vec::with_capacity(input.len() + 1);
        combined.push(InputContent::Text {
            text: handoff.to_owned(),
        });
        combined.extend_from_slice(input);
        self.start_turn(&combined).await
    }

    /// Adds input to the running turn.
    async fn steer(&mut self, input: &[InputContent]) -> Result<Steered, String>;

    /// Cancels an asynchronous steer (`Steered::Pending(steer_id)`) before dispatch if still waiting.
    fn cancel_steer(&mut self, steer_id: u64) {
        let _ = steer_id;
    }

    /// Whether background sub-agents, autonomous turns or approvals remain active outside a root turn.
    fn has_background_work(&self) -> bool {
        false
    }

    /// Isolates a stuck runtime after the session abandons an unconfirmed interrupted turn.
    async fn abandon_turn(&mut self) {}

    /// Asks the running turn to stop. The session waits for `TurnCompleted`.
    async fn interrupt(&mut self) -> Result<(), String>;

    /// Answers an approval the backend reported. The session calls it once per approval.
    async fn answer_approval(
        &mut self,
        approval_id: &str,
        decision: ApprovalDecision,
    ) -> Result<(), String>;

    /// Runs a slash or module command when `capabilities.commands` is enabled.
    async fn run_command(&mut self, name: &str, arguments: &str) -> Result<CommandAction, String> {
        let _ = (name, arguments);
        Err("commands are not supported".into())
    }

    /// Delivers interactive command input when `capabilities.commands` is enabled.
    async fn command_input(&mut self, name: &str, data: serde_json::Value) -> Result<(), String> {
        let _ = (name, data);
        Err("command input is not supported".into())
    }

    /// Switches the active model when `capabilities.model` is enabled.
    async fn set_model(&mut self, model: &str) -> Result<ModelInfo, String> {
        let _ = model;
        Err("switching models is not supported".into())
    }

    /// Switches the thinking level when `capabilities.thinking` is enabled and returns the level
    /// now in effect.
    async fn set_thinking(&mut self, level: ThinkingLevel) -> Result<ThinkingLevel, String> {
        let _ = level;
        Err("switching thinking levels is not supported".into())
    }

    /// Flushes any buffered output of an open derived turn before a new root turn closes it.
    async fn finish_derived(&mut self) {}

    /// Stops the runtime and everything it started, and returns once they are gone.
    async fn shutdown(&mut self);
}
