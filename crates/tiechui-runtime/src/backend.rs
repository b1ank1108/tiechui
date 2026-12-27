use std::path::PathBuf;

use async_trait::async_trait;
use tiechui_protocol::{
    ApprovalDecision, ApprovalRequest, ClaudeProjectSettingsEvent, CommandInfo, InputContent,
    ItemId, KnownItem, ModelInfo, QueueError, RuntimeLimitWindow, RuntimeOptions, SessionPlanView,
    SteeringMode, SubagentState, TokenUsage, TurnFailure, TurnStatus,
};
use tokio::sync::mpsc;

pub const BOT_SESSION_FILE_ENV: &str = "CHUI_BOT_SESSION_FILE";
pub const TASK_CREDENTIAL_ENV: &str = "TIECHUI_TASK_CREDENTIAL";
pub const TASK_CHUI_ENV: &str = "TIECHUI_TASK_CHUI";
pub const BUILTIN_MCP_TOKEN_ENV: &str = "TIECHUI_MCP_TOKEN";

/// Built-in local Streamable HTTP MCP server injected by `chui app-server` into external runtimes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuiltinMcpConfig {
    pub name: String,
    pub url: String,
    pub bearer_token: String,
}

/// Monotonic permission rank across runtimes: `rules` < `auto` < `yolo`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum PermissionRank {
    Rules = 0,
    Auto = 1,
    Yolo = 2,
}

impl PermissionRank {
    pub fn parse(mode: Option<&str>) -> Self {
        match mode.map(|m| m.trim().to_ascii_lowercase()).as_deref() {
            Some("yolo" | "full" | "bypasspermissions" | "danger-full-access") => Self::Yolo,
            Some("auto" | "acceptedits" | "accept-edits" | "workspace-write") => Self::Auto,
            _ => Self::Rules,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Rules => "rules",
            Self::Auto => "auto",
            Self::Yolo => "yolo",
        }
    }
}

/// Enforces monotonic permission inheritance: a child runtime can inherit or downgrade relative
/// to its parent's effective mode, never escalate above it.
pub fn clamp_child_permission_mode(parent_mode: Option<&str>, requested: Option<&str>) -> String {
    let parent_rank = PermissionRank::parse(parent_mode);
    let effective = match requested {
        Some(req) => parent_rank.min(PermissionRank::parse(Some(req))),
        None => parent_rank,
    };
    effective.as_str().to_owned()
}

/// Trust decision recorded for the session's working directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProjectTrust {
    Trusted,
    Denied,
    Undecided,
}

/// What `Backend::start` is given.
#[derive(Debug, Clone)]
pub struct StartParams {
    pub cwd: PathBuf,
    /// Execution host profile directory (`$TIECHUI_HOME`), used for private `run/` files.
    pub home: PathBuf,
    /// Output capability from the locked session header.
    pub visuals: Option<tiechui_session::SessionVisuals>,
    /// The model the client asked for, in the runtime's own naming.
    pub model: Option<String>,
    /// The permission mode: `rules`, `auto` or `yolo`.
    pub mode: Option<String>,
    /// The external thread of an earlier run of this session; resume it instead of starting one.
    pub resume: Option<String>,
    /// Last retained turn for drivers that position the thread at startup.
    /// A turn from a different thread is the source of a new fork.
    pub resume_at: Option<crate::NativeTurn>,
    /// Session-scoped environment variables injected into the runtime process.
    pub env: Vec<(String, String)>,
    /// Optional built-in local Streamable HTTP MCP server injected by `chui app-server`.
    pub builtin_mcp: Option<BuiltinMcpConfig>,
    /// Trust decision for `cwd`.
    pub project_trust: ProjectTrust,
}

/// What `Backend::start` reports.
#[derive(Debug, Clone)]
pub struct Started {
    /// The runtime's own id of the thread, saved in the session so a reopen resumes it.
    pub external_id: String,
    /// False when `resume` was given but the runtime started a new thread instead.
    pub resumed: bool,
    pub model: ModelInfo,
    pub runtime_options: RuntimeOptions,
    /// Project settings held on startup, or `None` when project settings were loaded.
    pub held_project_settings: Option<ClaudeProjectSettingsEvent>,
}

/// A native operation either succeeded or requires a fresh thread with handoff context.
/// A failed native call returns `Err` and must not be retried as a handoff.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NativeOutcome<T> {
    Native(T),
    Handoff,
}

/// The immediate outcome of `Backend::start_turn`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnStart {
    /// The runtime accepted the turn synchronously.
    Started,
    /// The driver will report whether this request opened a turn.
    Pending(u64),
    /// The transport failed before acceptance could be established.
    Unconfirmed(String),
}

/// The resolved outcome of an asynchronous `Backend::steer`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SteerOutcome {
    /// The running turn took the input.
    Accepted,
    /// The runtime explicitly declined the input.
    Rejected(String),
    /// The runtime cancelled the unread steer; return it to the draft.
    Withdrawn,
    /// The request was dispatched but its receipt is still missing.
    Unconfirmed(String),
}

/// The outcome of `Backend::steer`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Steered {
    /// The running turn took the input.
    Accepted,
    /// The runtime cannot take this input into the current turn.
    Rejected(String),
    /// The runtime accepted the request for delivery and will report its outcome via
    /// `BackendEvent::SteerResolved`.
    Pending(u64),
    /// A transport failure left the request's delivery in doubt.
    Unconfirmed { id: u64, reason: String },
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
    /// Text to display after applying the command's events.
    Output(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum TurnActivity {
    Running,
    Waiting(WaitReason),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub enum WaitReason {
    Approval,
    UserInput,
    Sleep { duration_ms: u64 },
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
    Plan(SessionPlanView),
    PromptCache(tiechui_protocol::PromptCacheEvent),
    PromptCacheInvalidated(tiechui_protocol::IdleCompactionSkip),
    IdleCompactionRejected(String),
    /// Usage of one model request; send it once per request.
    Usage(TokenUsage),
    /// The model's context window in tokens, when the runtime learns it after `Started`.
    ContextWindow(u64),
    Commands(Vec<CommandInfo>),
    Models(Vec<ModelInfo>),
    OptionsNotRestored {
        model: String,
        requested: RuntimeOptions,
        applied: RuntimeOptions,
    },
    Extension {
        name: &'static str,
        data: serde_json::Value,
    },
    Approval {
        id: String,
        request: ApprovalRequest,
    },
    /// The runtime no longer waits for the approval.
    ApprovalWithdrawn {
        id: String,
    },
    Subagent(SubagentUpdate),
    TurnActivity(TurnActivity),
    /// Replaces the open turn's native id when the root thread reports a new resume point.
    NativeTurnId(Option<String>),
    Retry {
        attempt: u32,
        max_retries: Option<u32>,
        delay_ms: Option<u64>,
        message: String,
        failure: Option<TurnFailure>,
    },
    CompactionStarted,
    CompactionEnded {
        error: Option<String>,
    },
    Limits(Vec<RuntimeLimitWindow>),
    /// The root thread's turn ended. Nothing else ends a turn.
    TurnCompleted {
        status: TurnStatus,
        error: Option<String>,
        failure: Option<TurnFailure>,
    },
    /// Settings reported by the runtime for a pending or running root turn.
    TurnSettings {
        id: u64,
        options: RuntimeOptions,
    },
    /// The runtime opened the root turn requested by `TurnStart::Pending(id)`.
    TurnStartAccepted {
        id: u64,
    },
    /// An asynchronously started root turn failed before the runtime opened it.
    TurnStartFailed {
        id: u64,
        error: String,
        /// The server rejected the request, as opposed to a transport or decoding failure.
        rejected: bool,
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

    /// Forks through the last retained turn and returns the new thread id. A runtime
    /// without turn ids may still be able to copy the entire thread at its tip.
    async fn fork_thread(
        &mut self,
        _last_turn_id: Option<&str>,
        _at_tip: bool,
    ) -> Result<NativeOutcome<String>, String> {
        Ok(NativeOutcome::Handoff)
    }

    /// Reverts before the first discarded turn. Some runtimes resume at the last retained turn.
    async fn revert_thread(
        &mut self,
        _before_turn_id: &str,
        _last_turn_id: Option<&str>,
    ) -> Result<NativeOutcome<()>, String> {
        Ok(NativeOutcome::Handoff)
    }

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

    /// Checks the current connection before offering input to an active turn.
    fn check_steering(&self, mode: SteeringMode) -> Result<(), QueueError> {
        match mode {
            SteeringMode::Inject => Ok(()),
            SteeringMode::Queue => Err(QueueError::CannotSteer),
        }
    }

    /// Adds input to the running turn.
    async fn steer(&mut self, input: &[InputContent]) -> Result<Steered, String>;

    /// Returns true only if the steer was cancelled before dispatch.
    fn cancel_steer(&mut self, _steer_id: u64) -> bool {
        false
    }

    /// Whether background sub-agents, autonomous turns or approvals remain active outside a root turn.
    fn has_background_work(&self) -> bool {
        false
    }

    fn idle_compaction_available(&self) -> bool {
        false
    }

    /// Enqueues compaction on the current connection. The id identifies the pending write.
    fn start_idle_compaction(&mut self) -> Result<u64, String> {
        Err("idle compaction is not supported".into())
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

    /// Applies a validated selection and returns the runtime's effective options.
    async fn set_runtime_options(
        &mut self,
        _options: &RuntimeOptions,
    ) -> Result<RuntimeOptions, String> {
        Err("runtime options are not supported".into())
    }

    /// Flushes any buffered output of an open derived turn before a new root turn closes it.
    async fn finish_derived(&mut self) {}

    /// Stops the runtime and everything it started, and returns once they are gone.
    async fn shutdown(&mut self);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "fake-runtime")]
    #[tokio::test]
    async fn backends_without_native_history_operations_request_handoff() {
        let mut backend = crate::fake::backend_for_script(serde_json::json!({}), None);
        assert_eq!(
            backend.fork_thread(Some("second"), false).await,
            Ok(NativeOutcome::Handoff)
        );
        assert_eq!(
            backend.revert_thread("third", Some("second")).await,
            Ok(NativeOutcome::Handoff)
        );
    }

    #[test]
    fn permission_rank_is_monotonic_and_never_escalates() {
        assert!(PermissionRank::Rules < PermissionRank::Auto);
        assert!(PermissionRank::Auto < PermissionRank::Yolo);
        assert_eq!(
            clamp_child_permission_mode(Some("rules"), Some("yolo")),
            "rules"
        );
        assert_eq!(
            clamp_child_permission_mode(Some("rules"), Some("auto")),
            "rules"
        );
        assert_eq!(
            clamp_child_permission_mode(Some("auto"), Some("yolo")),
            "auto"
        );
        assert_eq!(
            clamp_child_permission_mode(Some("auto"), Some("rules")),
            "rules"
        );
        assert_eq!(
            clamp_child_permission_mode(Some("yolo"), Some("auto")),
            "auto"
        );
        assert_eq!(
            clamp_child_permission_mode(Some("yolo"), Some("yolo")),
            "yolo"
        );
        assert_eq!(clamp_child_permission_mode(Some("auto"), None), "auto");
        assert_eq!(
            clamp_child_permission_mode(Some("workspace-write"), Some("bypassPermissions")),
            "auto"
        );
        assert_eq!(
            clamp_child_permission_mode(Some("danger-full-access"), Some("acceptEdits")),
            "auto"
        );
        assert_eq!(clamp_child_permission_mode(None, Some("yolo")), "rules");
    }
}
