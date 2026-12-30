//! Client-facing data contracts. Model messages and execution belong to other crates.

mod resources;
pub use resources::*;
mod btw;
mod shells;
mod subagents;
pub use shells::*;
pub use subagents::*;
mod program;
pub use program::*;
mod rewind;
pub use btw::*;
pub use rewind::*;
pub mod app;
pub use app::{BOT_MEMORY_CONSOLIDATED_KIND, BotMemoryConsolidatedData};
pub mod bot_grants;
pub mod bot_worktree;
pub mod project_tasks;
pub use project_tasks::*;
mod context;
pub mod rpc;
mod runtime;
mod runtime_limits;
pub mod session_search;
pub mod usage;
pub mod workspace;
pub use bot_grants::*;
pub use bot_worktree::*;
pub use context::*;
pub use runtime::*;
pub use runtime_limits::*;
pub use session_search::*;
pub use usage::*;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// The session's permission mode as a string: `rules`, `auto` or `yolo`.
pub const PERMISSION_MODE_EVENT: &str = "tiechui.permissions.mode";

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(transparent)]
pub struct ThreadId(pub String);

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(transparent)]
pub struct TurnId(pub String);

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(transparent)]
pub struct ItemId(pub String);

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(transparent)]
pub struct SubmissionId(pub String);

/// The same user input in a queue, in flight and in the delivered transcript.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(transparent)]
pub struct MessageId(pub String);

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(transparent)]
pub struct ApprovalId(pub String);

/// Identifies a session generation so stale asynchronous results can be discarded.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(transparent)]
pub struct SessionEpoch(pub u64);

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum InputContent {
    Text {
        text: String,
    },
    Image {
        mime_type: String,
        /// Base64-encoded image bytes.
        data: String,
    },
    /// Deferred image placeholder emitted in snapshots when `defer_images` is enabled.
    /// Fetch full base64 bytes via `session/read_image { thread_id, item_id, index }`.
    ImageRef {
        mime_type: String,
        /// Decoded image payload size in bytes.
        byte_len: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "typescript", ts(optional))]
        width: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "typescript", ts(optional))]
        height: Option<u32>,
    },
}

/// Steering can start an idle turn directly. Follow-ups respect the queue and its pause state.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum InputDelivery {
    /// Apply the input at the next tool boundary of the current turn.
    Steer,
    /// Run the input after the current turn completes.
    FollowUp,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "lowercase")]
pub enum ThinkingLevel {
    Off,
    Minimal,
    Low,
    Medium,
    High,
    Xhigh,
    Max,
}

impl ThinkingLevel {
    /// This level when `levels` lists it, else the nearest listed one above it, else the nearest
    /// below. An empty list leaves it as it is.
    pub fn clamp(self, levels: &[ThinkingLevel]) -> ThinkingLevel {
        let above = levels.iter().filter(|level| **level >= self).min();
        let below = levels.iter().filter(|level| **level < self).max();
        above.or(below).copied().unwrap_or(self)
    }
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CompactionReason {
    Manual,
    Threshold,
    Overflow,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CompactionPhase {
    Prepare,
    Summarize,
    Restore,
    Commit,
}

/// A question's exclusive choice; highlighting it does not submit an answer.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct QuestionOption {
    pub label: String,
    pub description: String,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Question {
    pub id: String,
    pub header: String,
    pub question: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub options: Option<Vec<QuestionOption>>,
    /// Whether the answer may be sensitive, such as a token or secret.
    #[serde(default, skip_serializing_if = "is_false")]
    pub secret: bool,
    /// Whether `options` is closed (omit the free-text `Other` choice and notes).
    #[serde(default, skip_serializing_if = "is_false")]
    pub fixed_options: bool,
}

/// What the user is asked; at most one request is open at a time.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ApprovalRequest {
    Information {
        title: String,
        text: String,
    },
    Editor {
        title: String,
        text: String,
    },
    Rewind {
        panel: RewindPanel,
    },
    /// A tool call the permission policy asks about.
    Permission {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        actor: Option<Box<str>>,
        call_id: String,
        tool: String,
        arguments: Value,
        surface: String,
        /// What the rule was matched against, such as the command or the paths.
        values: Vec<String>,
        matched_pattern: Option<String>,
        origin: String,
        /// What allowing for the session grants; empty when it cannot be offered.
        session_patterns: Vec<String>,
        /// For `write` and `edit`, the file before and after the call.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        preview: Option<Box<FilePreview>>,
        /// Optional human-readable explanation of why approval is requested (for example sandbox escalation).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "typescript", ts(optional))]
        reason: Option<String>,
    },
    /// An MCP server's elicitation parameters, as sent.
    Elicitation {
        server: String,
        request: Value,
    },
    Questions {
        questions: Vec<Question>,
    },
    /// A Bot action lacking a grant for the target project or session.
    BotAccess {
        bots: Vec<BotAccessBot>,
        action: BotAccessAction,
        project: String,
        project_path: String,
        subject: String,
        modes: Vec<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
pub struct FilePreview {
    pub before: String,
    pub after: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ApprovalDecision {
    AllowOnce,
    /// Widens a read or write path scope to both directions when set.
    AllowSession {
        both_directions: bool,
    },
    Deny {
        reason: Option<String>,
    },
    /// Elicitation answers.
    Accept {
        content: Option<Value>,
    },
    Decline,
    Cancel,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Op {
    Compact {
        instructions: Option<String>,
    },
    /// Whether the main composer or a blocking picker currently owns user input.
    InputState {
        blocked: bool,
    },
    /// Interrupt idle module work as well as an active turn.
    InterruptIdle,
    /// An action from a module's interactive surface.
    CommandInput {
        name: String,
        data: Value,
    },
    /// Remove persisted refill attachments; ordinary composer edits are not saved.
    ClearDraft,
    /// Continue the most recent failed request, without adding input.
    Retry,
    UserInput {
        content: Vec<InputContent>,
        delivery: InputDelivery,
        /// Client-generated id echoed into this input's user message and queue entry.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "typescript", ts(optional))]
        client_id: Option<String>,
    },
    Interrupt {
        turn_id: TurnId,
    },
    SetModel {
        provider: String,
        model: String,
    },
    SetThinking {
        level: ThinkingLevel,
    },
    SetRuntimeOptions {
        options: RuntimeOptions,
    },
    Branch {
        entry_id: String,
    },
    Reload,
    ApprovalResponse {
        approval_id: ApprovalId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "typescript", ts(optional = nullable))]
        turn_id: Option<TurnId>,
        decision: ApprovalDecision,
    },
    MoveQueued {
        operation_id: String,
        message_id: MessageId,
        anchor_id: MessageId,
        position: QueuePosition,
    },
    EditQueued {
        message_id: MessageId,
        text: String,
    },
    DeleteQueued {
        message_id: MessageId,
    },
    SendQueuedNow {
        message_id: MessageId,
    },
    /// Send the consecutive follow-ups matching the observed head's target as one input.
    SendAllQueued {
        message_id: MessageId,
    },
    /// Steer only if the observed turn and the head of the queue are still current.
    SteerQueuedHead {
        turn_id: TurnId,
        message_id: MessageId,
    },
    SetQueuePaused {
        paused: bool,
    },
    /// Return unconsumed inputs to the composer, in queue order.
    Retract {
        message_ids: Vec<MessageId>,
    },
    /// A module command from `CommandsUpdated`; answered by `CommandOutput`.
    RunCommand {
        name: String,
        arguments: String,
    },
    /// The user's own shell command, run between turns and kept in the model context.
    RunShell {
        command: String,
    },
    /// Switch the session's active agent runtime mid-conversation with context handoff.
    SwitchRuntime {
        runtime: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "typescript", ts(optional))]
        model: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "typescript", ts(optional))]
        thinking: Option<ThinkingLevel>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "typescript", ts(optional))]
        runtime_options: Option<RuntimeOptions>,
    },
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ModelInfo {
    pub provider: String,
    /// The model's own id, without the provider prefix.
    pub id: String,
    /// Zero when the provider does not report it.
    pub context_window: u64,
    pub reasoning: bool,
    /// Native levels only, `off` first. Empty for external models.
    pub thinking_levels: Vec<ThinkingLevel>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub runtime_options: Option<Box<RuntimeModelOptions>>,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CommandInfo {
    pub name: String,
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub argument_hint: Option<String>,
    #[serde(default, skip_serializing_if = "CommandKind::is_command")]
    #[cfg_attr(feature = "typescript", ts(optional, as = "Option<CommandKind>"))]
    pub kind: CommandKind,
}

/// What a `/` menu entry is.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CommandKind {
    #[default]
    Command,
    Skill,
}

impl CommandKind {
    fn is_command(&self) -> bool {
        *self == Self::Command
    }
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum QueuePosition {
    Before,
    After,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum QueuePauseReason {
    User,
    TurnFailed,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum QueuedInputState {
    Queued,
    Sending,
}

/// Effective settings captured when the actor accepts the input.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct QueueTarget {
    pub runtime: String,
    pub provider: String,
    pub model: String,
    pub runtime_options: RuntimeOptions,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub thinking: Option<ThinkingLevel>,
}

/// JSON-RPC error data for a rejected queue operation.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum QueueError {
    MessageNotFound,
    NotQueueHead,
    AnchorNotFound,
    SameMessage,
    DifferentQueue,
    InFlight,
    InvalidOperationId,
    OperationConflict,
    EmptyMessage,
    TargetMismatch,
    CannotSteer,
    InterruptRequired,
}

impl std::fmt::Display for QueueError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::MessageNotFound => "The message is no longer queued.",
            Self::NotQueueHead => "The message is no longer at the head of the queue.",
            Self::AnchorNotFound => "The neighbouring message is no longer queued.",
            Self::SameMessage => "A message cannot be its own neighbour.",
            Self::DifferentQueue => "The messages have different delivery modes.",
            Self::InFlight => "The message is already being sent.",
            Self::InvalidOperationId => "A move needs a nonempty operation ID.",
            Self::OperationConflict => "This operation ID was used for a different move.",
            Self::EmptyMessage => "A queued message needs text or an attachment.",
            Self::TargetMismatch => "The queued message requires different model settings.",
            Self::CannotSteer => "The active turn cannot accept this message.",
            Self::InterruptRequired => {
                "Sending this message now requires interrupting the active turn."
            }
        })
    }
}

/// A user input waiting in the steering or follow-up queue.
/// A confirmed rejection sets `failure` until the user retries the message.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct QueuedInput {
    pub message_id: MessageId,
    pub submission_id: SubmissionId,
    pub state: QueuedInputState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub failure: Option<String>,
    pub target: QueueTarget,
    pub content: Vec<InputContent>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub client_id: Option<String>,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Submission {
    pub id: SubmissionId,
    pub thread_id: ThreadId,
    pub epoch: SessionEpoch,
    pub op: Op,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Thread {
    pub id: ThreadId,
    pub epoch: SessionEpoch,
    pub turns: Vec<Turn>,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Turn {
    pub id: TurnId,
    pub status: TurnStatus,
    pub items: Vec<Item>,
    /// Unix milliseconds; zero in older clients' data.
    #[serde(default)]
    pub started_at: u64,
    /// Unix milliseconds of the turn's last entry, once it has ended.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<u64>,
    /// Failure message when `status` is `Failed`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub error: Option<String>,
    /// Structured failure details when `status` is `Failed`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub failure: Option<TurnFailure>,
    /// Model id used for this turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub model: Option<String>,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TurnStatus {
    InProgress,
    Completed,
    Interrupted,
    Failed,
}

/// Known shapes are decoded first; future kinds or fields retain their complete payload.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum Item {
    Known(KnownItem),
    Custom {
        kind: String,
        /// All object fields except `kind`, including any item id.
        #[serde(flatten)]
        payload: Map<String, Value>,
    },
}

impl Item {
    pub fn id(&self) -> Option<ItemId> {
        match self {
            Self::Known(
                KnownItem::Compaction { id, .. }
                | KnownItem::UserMessage { id, .. }
                | KnownItem::AssistantMessage { id, .. }
                | KnownItem::Thinking { id, .. }
                | KnownItem::ToolCall { id, .. }
                | KnownItem::ToolResult { id, .. },
            ) => Some(id.clone()),
            Self::Custom { payload, .. } => payload
                .get("id")
                .and_then(Value::as_str)
                .map(|id| ItemId(id.into())),
        }
    }
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum KnownItem {
    Compaction {
        id: ItemId,
        summary: String,
        tokens_before: u64,
        /// The summary omits earlier history that did not fit its request.
        #[serde(default, skip_serializing_if = "is_false")]
        degraded: bool,
    },
    UserMessage {
        id: ItemId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "typescript", ts(optional))]
        message_id: Option<MessageId>,
        content: Vec<InputContent>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "typescript", ts(optional))]
        client_id: Option<String>,
    },
    AssistantMessage {
        id: ItemId,
        text: String,
    },
    Thinking {
        id: ItemId,
        text: String,
    },
    ToolCall {
        id: ItemId,
        name: String,
        arguments: Value,
    },
    ToolResult {
        id: ItemId,
        call_id: ItemId,
        output: Value,
        is_error: bool,
        /// When true, `output` is a bounded preview; fetch the full output via
        /// `session/read_tool_output`.
        #[serde(default, skip_serializing_if = "is_false")]
        #[cfg_attr(feature = "typescript", ts(optional, as = "Option<bool>"))]
        deferred: bool,
        /// Original serialized output byte length when `deferred` is true.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "typescript", ts(optional))]
        total_bytes: Option<u64>,
    },
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Event {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub submission_id: Option<SubmissionId>,
    pub thread_id: ThreadId,
    pub epoch: SessionEpoch,
    pub event: EventKind,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TokenUsage {
    /// Uncached input tokens; cache reads and writes are counted separately.
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    /// Reasoning is a subset of output tokens.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub reasoning: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub cache_write_1h: u64,
    /// Estimated USD in billionths; absent when no prices were configured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_nano_usd: Option<u64>,
}

impl TokenUsage {
    pub fn accumulate(&mut self, other: Self) {
        self.input = self.input.saturating_add(other.input);
        self.output = self.output.saturating_add(other.output);
        self.cache_read = self.cache_read.saturating_add(other.cache_read);
        self.cache_write = self.cache_write.saturating_add(other.cache_write);
        self.reasoning = self.reasoning.saturating_add(other.reasoning);
        self.cache_write_1h = self.cache_write_1h.saturating_add(other.cache_write_1h);
        if let Some(cost) = other.cost_nano_usd {
            self.cost_nano_usd = Some(self.cost_nano_usd.unwrap_or(0).saturating_add(cost));
        }
    }
}

pub(crate) fn is_false(value: &bool) -> bool {
    !value
}

fn is_zero(value: &u64) -> bool {
    *value == 0
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum EventKind {
    CompactionStarted {
        reason: CompactionReason,
    },
    /// Retries count re-sent summary requests; shrinks count reductions of the summary input.
    CompactionProgress {
        reason: CompactionReason,
        phase: CompactionPhase,
        retries: u32,
        shrinks: u32,
    },
    CompactionEnded {
        reason: CompactionReason,
        aborted: bool,
        error: Option<String>,
        will_retry: bool,
        /// Why automatic compaction now waits for new input, a model response or `/compact`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        paused: Option<String>,
    },
    /// Recover saved attachments only if the editor is empty.
    ComposerRestored {
        content: Vec<InputContent>,
    },
    ComposerRefilled {
        content: Vec<InputContent>,
    },
    DraftImagesDetached,
    Extension {
        name: String,
        data: Value,
    },
    /// Whether the current branch has an unresolved model request failure.
    RetryAvailable {
        available: bool,
    },
    ThreadStarted {
        thread: Thread,
        /// Replay a changed branch even when the client already shows this session.
        #[serde(default, skip_serializing_if = "is_false")]
        replay: bool,
    },
    TurnStarted {
        turn: Turn,
    },
    /// A retry is waiting when delay_ms is present, and starting when absent.
    RequestRetry {
        turn_id: TurnId,
        attempt: u32,
        max_retries: Option<u32>,
        delay_ms: Option<u64>,
        message: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "typescript", ts(optional))]
        failure: Option<TurnFailure>,
    },
    ItemStarted {
        turn_id: TurnId,
        item: Item,
    },
    ItemDelta {
        turn_id: TurnId,
        item_id: ItemId,
        delta: String,
    },
    ItemCompleted {
        turn_id: TurnId,
        item: Item,
    },
    TokenUsageUpdated {
        turn_id: TurnId,
        /// Token usage for the latest model request.
        last: TokenUsage,
        /// Cumulative token usage for the thread.
        total: TokenUsage,
        /// Cumulative token usage for this turn alone.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "typescript", ts(optional))]
        turn_total: Option<TokenUsage>,
    },
    TurnCompleted {
        turn: Turn,
    },
    /// The next queued request, once the previous one is resolved.
    ApprovalRequested {
        turn_id: Option<TurnId>,
        approval_id: ApprovalId,
        request: ApprovalRequest,
    },
    /// Answered, withdrawn, or cancelled with its thread.
    ApprovalResolved {
        approval_id: ApprovalId,
    },
    Error {
        message: String,
    },
    /// After the thread starts and whenever the model or its options change.
    SessionUpdated {
        model: ModelInfo,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "typescript", ts(optional))]
        thinking: Option<ThinkingLevel>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "typescript", ts(optional))]
        runtime_options: Option<RuntimeOptions>,
        /// The latest request's usage on the current branch, if any.
        context: Option<TokenUsage>,
        /// Cumulative usage for the thread, including inactive branches.
        total: TokenUsage,
    },
    /// The complete queue state after any change, in delivery order.
    QueueUpdated {
        steering: Vec<QueuedInput>,
        follow_up: Vec<QueuedInput>,
        paused: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "typescript", ts(optional))]
        pause_reason: Option<QueuePauseReason>,
    },
    /// Inputs actually removed by `Op::Retract`, in queue order.
    InputRetracted {
        inputs: Vec<QueuedInput>,
    },
    /// Every model the session can switch to, after the thread starts.
    ModelsUpdated {
        models: Vec<ModelInfo>,
    },
    /// Commands contributed by modules, after the thread starts.
    ResourcesUpdated {
        resources: Vec<Resource>,
    },
    CommandsUpdated {
        commands: Vec<CommandInfo>,
    },
    CommandOutput {
        name: String,
        text: String,
    },
    /// A frozen, read-only panel contributed by a command.
    CommandPanel {
        name: String,
        panel: Box<ContextSnapshot>,
        view: ContextView,
        text: String,
    },
}

/// The schema entry point for queued operations, events, and JSON-RPC envelopes.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum ProtocolMessage {
    Submission(Submission),
    Event(Box<Event>),
    JsonRpc(rpc::JsonRpcMessage),
}
