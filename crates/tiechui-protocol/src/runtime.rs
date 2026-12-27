//! Agent runtimes: the native `chui` runtime and external ones (Codex, Claude Code, ...) behind
//! the same session protocol. A runtime's static abilities gate the entries only the native
//! runtime implements; sub-agent items and derived turns ride on `Item::Custom`.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{ItemId, KnownItem, Op, ThreadId, TurnId};

/// The runtime of sessions opened without one.
pub const DEFAULT_RUNTIME: &str = "chui";

/// The JSON-RPC error code of `RuntimeUnsupported`.
pub const RUNTIME_UNSUPPORTED_CODE: i64 = -32010;

/// `Item::Custom` kind of an item produced inside a sub-agent; payload `SubagentItem`.
pub const SUBAGENT_ITEM_KIND: &str = "runtime.subagent_item";
/// `Item::Custom` kind of a sub-agent's lifecycle status; payload `SubagentStatus`.
pub const SUBAGENT_STATUS_KIND: &str = "runtime.subagent_status";
/// `Item::Custom` kind of the first item of a derived turn; payload `DerivedTurnMarker`.
pub const DERIVED_TURN_KIND: &str = "runtime.derived_turn";
/// `Item::Custom` kind of a batched background completion notification; payload `BackgroundNotification`.
pub const NOTIFICATION_KIND: &str = "runtime.notification";
/// `Item::Custom` kind of a cross-runtime handoff divider; payload `RuntimeHandoff`.
pub const HANDOFF_KIND: &str = "runtime.handoff";
/// `Item::Custom` kind of a dispatched session record; payload `SessionStarted`.
pub const SESSION_STARTED_KIND: &str = "runtime.session_started";

/// The `Op::RunCommand` name that switches the permission mode.
pub const PERMISSIONS_COMMAND: &str = "permissions";

pub const PROMPT_CACHE_EVENT: &str = "tiechui.prompt_cache";

/// Live Claude request evidence. Times are Unix milliseconds on the execution host.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "source", rename_all = "snake_case")]
pub enum PromptCacheEvent {
    Measured {
        last_request_at: u64,
        context_tokens: u64,
        ttl_secs: u64,
    },
    None {
        last_request_at: u64,
        context_tokens: u64,
    },
    Reset,
}

pub const IDLE_COMPACTION_EVENT: &str = "tiechui.idle_compaction";

pub const DISK_FULL_EVENT: &str = "tiechui.disk_full";

pub const CLAUDE_PROJECT_SETTINGS_EVENT: &str = "tiechui.claude.project_settings";

/// Recorded folder trust state while Claude Code project settings are held.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ClaudeProjectSettingsDecision {
    Undecided,
    Denied,
}

/// Category of an auto-executing project setting held before launching Claude Code.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ClaudeProjectSettingKind {
    Hook,
    Helper,
    Env,
    McpServer,
    Unreadable,
}

/// One held project setting (or unreadable settings file) listed in `tiechui.claude.project_settings`.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ClaudeProjectSettingItem {
    /// Path to the settings file, relative to the session working directory.
    pub source: String,
    pub kind: ClaudeProjectSettingKind,
    /// Hook event/matcher, helper key, MCP server name, or invalid field name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub label: Option<String>,
    /// Command, URL, prompt, env variable name, or read/parse error, clipped to 300 characters.
    pub command: String,
}

/// Payload of `tiechui.claude.project_settings` while project settings are held (`null` when loaded).
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ClaudeProjectSettingsEvent {
    pub decision: ClaudeProjectSettingsDecision,
    pub items: Vec<ClaudeProjectSettingItem>,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct IdleCompactionEvent {
    pub last_request_at: u64,
    pub context_tokens: u64,
    pub at: u64,
    #[serde(flatten)]
    pub outcome: IdleCompactionOutcome,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum IdleCompactionOutcome {
    Scheduled { due_at: u64, expires_at: u64 },
    Skipped { reason: IdleCompactionSkip },
    Sent,
    Succeeded,
    Rejected { reason: String },
    Failed { reason: String },
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum IdleCompactionSkip {
    Disabled,
    ConfigUnavailable,
    NoEvidence,
    ShortTtl,
    BelowThreshold,
    Unsupported,
    Expired,
    Cancelled,
    NewMessage,
    Busy,
    Queued,
    PendingApproval,
    BackgroundWork,
    ModelChanged,
    AccountChanged,
    ContextReset,
    TurnFailed,
}

/// One choice advertised for an external model. Only `value` goes back on the wire.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RuntimeOption {
    pub value: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub description: Option<String>,
}

impl RuntimeOption {
    pub fn new(value: &str) -> Self {
        Self {
            value: value.into(),
            label: value.into(),
            description: None,
        }
    }
}

/// The two independent option lists for one model on the current runtime.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RuntimeModelOptions {
    pub efforts: Vec<RuntimeOption>,
    pub service_tiers: Vec<RuntimeOption>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub default_effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub default_service_tier: Option<String>,
}

/// Raw wire values. In a patch, omitted fields keep their previous selection.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RuntimeOptions {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub service_tier: Option<String>,
}

impl RuntimeOptions {
    pub fn is_empty(&self) -> bool {
        self.effort.is_none() && self.service_tier.is_none()
    }

    pub fn with_patch(&self, patch: &Self) -> Self {
        Self {
            effort: patch.effort.clone().or_else(|| self.effort.clone()),
            service_tier: patch
                .service_tier
                .clone()
                .or_else(|| self.service_tier.clone()),
        }
    }

    pub fn tool_schema() -> Value {
        serde_json::json!({
            "type": "object",
            "additionalProperties": false,
            "minProperties": 1,
            "properties": {
                "effort": {"type": "string"},
                "service_tier": {"type": "string"}
            }
        })
    }
}

/// What a user input does while a turn runs.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SteeringMode {
    /// Input sent while a turn runs reaches the running turn.
    Inject,
    /// Input waits and starts the next turn once the running one ends.
    Queue,
}

/// What a runtime implements beyond running turns. A client hides the entries a runtime lacks;
/// the server refuses them with `RuntimeUnsupported`.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RuntimeCapabilities {
    pub steering: SteeringMode,
    /// `session/branch` and `Op::Branch`: moving the conversation to an earlier turn.
    pub branch: bool,
    /// `session/fork`: copying a conversation through a turn into a new session.
    pub fork: bool,
    /// `session/rewind`: conversation rewind. `turn/check` and `turn/undo` are not gated.
    pub rewind: bool,
    /// `Op::Retry`: continuing a failed model request.
    pub retry: bool,
    /// `Op::Compact`.
    pub compact: bool,
    /// `btw/*`: the side conversation.
    pub side_chat: bool,
    /// Commands and skills: `Op::RunCommand` (but for `permissions`) and `Op::CommandInput`.
    pub commands: bool,
    /// `Op::RunCommand` named `permissions`: switching the permission mode.
    pub permissions: bool,
    /// `Op::SetThinking`.
    pub thinking: bool,
    /// `Op::SetRuntimeOptions`. The current model lists the available choices.
    #[serde(default)]
    pub runtime_options: bool,
    /// `Op::SetModel`.
    pub model: bool,
    /// `Op::RunShell`: the user's own shell command kept in the model context.
    pub shell: bool,
    /// `Op::SwitchRuntime`: mid-session cross-runtime switching with context handoff.
    #[serde(default)]
    pub handoff: bool,
}

/// A capability that gates entries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Feature {
    Branch,
    Fork,
    Rewind,
    Retry,
    Compact,
    SideChat,
    Commands,
    Permissions,
    Thinking,
    RuntimeOptions,
    Model,
    Shell,
    Handoff,
}

/// The ops `RuntimeCapabilities` gates, by the name `RuntimeUnsupported::feature` reports.
pub const GATED_OPS: [(&str, Feature); 11] = [
    ("branch", Feature::Branch),
    ("retry", Feature::Retry),
    ("compact", Feature::Compact),
    ("run_command", Feature::Commands),
    ("command_input", Feature::Commands),
    ("permissions", Feature::Permissions),
    ("set_thinking", Feature::Thinking),
    ("set_runtime_options", Feature::RuntimeOptions),
    ("set_model", Feature::Model),
    ("run_shell", Feature::Shell),
    ("switch_runtime", Feature::Handoff),
];

fn gated_op_name(op: &Op) -> Option<&'static str> {
    Some(match op {
        Op::Branch { .. } => "branch",
        Op::Retry => "retry",
        Op::Compact { .. } => "compact",
        Op::RunCommand { name, .. } if name == PERMISSIONS_COMMAND => "permissions",
        Op::RunCommand { .. } => "run_command",
        Op::CommandInput { .. } => "command_input",
        Op::SetThinking { .. } => "set_thinking",
        Op::SetRuntimeOptions { .. } => "set_runtime_options",
        Op::SetModel { .. } => "set_model",
        Op::RunShell { .. } => "run_shell",
        Op::SwitchRuntime { .. } => "switch_runtime",
        _ => return None,
    })
}

impl RuntimeCapabilities {
    /// The native runtime uses provider thinking levels.
    pub const fn native() -> Self {
        Self {
            steering: SteeringMode::Inject,
            branch: true,
            fork: true,
            rewind: true,
            retry: true,
            compact: true,
            side_chat: true,
            commands: true,
            permissions: true,
            thinking: true,
            runtime_options: false,
            model: true,
            shell: true,
            handoff: true,
        }
    }

    /// A runtime that runs turns, steers by injection and implements nothing else.
    pub const fn minimal() -> Self {
        Self {
            steering: SteeringMode::Inject,
            branch: false,
            fork: false,
            rewind: false,
            retry: false,
            compact: false,
            side_chat: false,
            commands: false,
            permissions: false,
            thinking: false,
            runtime_options: false,
            model: false,
            shell: false,
            handoff: false,
        }
    }

    pub const fn allows(&self, feature: Feature) -> bool {
        match feature {
            Feature::Branch => self.branch,
            Feature::Fork => self.fork,
            Feature::Rewind => self.rewind,
            Feature::Retry => self.retry,
            Feature::Compact => self.compact,
            Feature::SideChat => self.side_chat,
            Feature::Commands => self.commands,
            Feature::Permissions => self.permissions,
            Feature::Thinking => self.thinking,
            Feature::RuntimeOptions => self.runtime_options,
            Feature::Model => self.model,
            Feature::Shell => self.shell,
            Feature::Handoff => self.handoff,
        }
    }

    /// The entry of a gated op the runtime lacks.
    pub fn unsupported_op(&self, op: &Op) -> Option<&'static str> {
        let name = gated_op_name(op)?;
        let (_, feature) = GATED_OPS.iter().find(|(gated, _)| *gated == name)?;
        (!self.allows(*feature)).then_some(name)
    }

    /// The method of a gated JSON-RPC call the runtime lacks.
    pub fn unsupported_method<'a>(&self, method: &'a str) -> Option<&'a str> {
        let feature = match method {
            "session/branch" => Feature::Branch,
            "session/fork" => Feature::Fork,
            "session/rewind" => Feature::Rewind,
            _ if method.starts_with("btw/") => Feature::SideChat,
            _ => return None,
        };
        (!self.allows(feature)).then_some(method)
    }
}

impl Default for RuntimeCapabilities {
    fn default() -> Self {
        Self::native()
    }
}

/// One runtime of `runtimes/list`.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RuntimeInfo {
    pub id: String,
    pub label: String,
    pub available: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub version: Option<String>,
    /// The executable the runtime starts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub path: Option<String>,
    /// Why the runtime is unavailable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub reason: Option<String>,
    pub capabilities: RuntimeCapabilities,
}

/// The `data` of the JSON-RPC error with code `RUNTIME_UNSUPPORTED_CODE`.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RuntimeUnsupported {
    pub runtime: String,
    /// The refused method (`session/branch`, `btw/open`) or op (`retry`, `run_command`).
    pub feature: String,
}

/// An item produced inside a sub-agent, shown under the tool call that spawned it. `id` is the
/// item's own id, unique within the session; completing it again replaces it.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SubagentItem {
    pub id: ItemId,
    /// The `ToolCall` item that spawned the sub-agent.
    pub parent_call_id: ItemId,
    pub agent_id: String,
    pub item: KnownItem,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SubagentState {
    Running,
    Waiting,
    Completed,
    Failed,
    Interrupted,
}

/// A sub-agent's lifecycle, independent of the spawn call, which may complete at once while the
/// sub-agent runs on. One item per sub-agent; each change completes it again, and a client keeps
/// the latest one it saw.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SubagentStatus {
    pub id: ItemId,
    pub parent_call_id: ItemId,
    pub agent_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub name: Option<String>,
    pub state: SubagentState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub message: Option<String>,
}

impl SubagentStatus {
    /// The id of the status item of one sub-agent.
    pub fn item_id(agent_id: &str) -> ItemId {
        ItemId(format!("subagent-status:{agent_id}"))
    }
}

/// What opened a derived turn.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum DerivedReason {
    /// A sub-agent's output after its parent turn ended.
    Subagent,
    /// An approval request after the turn ended.
    Approval,
    /// The runtime started a turn by itself.
    Runtime,
}

/// The first item of a derived turn: output that reached the session after the turn it belongs
/// to had ended.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DerivedTurnMarker {
    pub id: ItemId,
    pub derived_from: TurnId,
    pub reason: DerivedReason,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum NotificationSource {
    Subagent,
    Shell,
    Session,
    Access,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum NotificationOutcome {
    Completed,
    Failed,
    Stopped,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct NotificationDetail {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub dispatch_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub command: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub exit_code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub duration_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub turns: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub usage: Option<crate::TokenUsage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub output_preview: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub output_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub diagnostic: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub runtime: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub open_steps: Option<u64>,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct NotificationItem {
    pub source: NotificationSource,
    pub task_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub name: Option<String>,
    pub outcome: NotificationOutcome,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub detail: Option<NotificationDetail>,
    /// Unix milliseconds.
    pub timestamp: u64,
}

/// Typed `Item::Custom` payload (`kind: "runtime.notification"`) for background completion wakeups.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BackgroundNotification {
    pub id: ItemId,
    pub notifications: Vec<NotificationItem>,
}

/// How a cross-runtime handoff selects prior conversation turns.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum HandoffStrategy {
    FullThreadSummary,
    DeltaSinceTargetLastSeen,
}

/// Typed `Item::Custom` payload (`kind: "runtime.handoff"`) recorded at each runtime switch.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RuntimeHandoff {
    pub id: ItemId,
    pub from_runtime: String,
    pub to_runtime: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub from_thread_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub to_thread_id: Option<String>,
    pub strategy: HandoffStrategy,
    pub covered_turns: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub first_entry_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub last_entry_id: Option<String>,
    #[serde(default)]
    pub omitted_items: u32,
    pub text: String,
}

/// Typed `Item::Custom` payload (`kind: "runtime.session_started"`) for a dispatched session.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SessionStarted {
    pub id: ItemId,
    pub session_id: ThreadId,
    pub title: String,
    pub runtime: String,
    pub project: String,
    pub project_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub bot_id: Option<String>,
}

fn custom<T: Serialize>(kind: &str, payload: &T) -> crate::Item {
    let mut map = match serde_json::to_value(payload) {
        Ok(Value::Object(map)) => map,
        _ => Default::default(),
    };
    map.remove("kind");
    crate::Item::Custom {
        kind: kind.into(),
        payload: map,
    }
}

fn payload_of<T: for<'de> Deserialize<'de>>(item: &crate::Item, expected: &str) -> Option<T> {
    let crate::Item::Custom { kind, payload } = item else {
        return None;
    };
    (kind == expected)
        .then(|| serde_json::from_value(Value::Object(payload.clone())).ok())
        .flatten()
}

impl SubagentItem {
    pub fn into_item(self) -> crate::Item {
        custom(SUBAGENT_ITEM_KIND, &self)
    }

    pub fn from_item(item: &crate::Item) -> Option<Self> {
        payload_of(item, SUBAGENT_ITEM_KIND)
    }
}

impl SubagentStatus {
    pub fn into_item(self) -> crate::Item {
        custom(SUBAGENT_STATUS_KIND, &self)
    }

    pub fn from_item(item: &crate::Item) -> Option<Self> {
        payload_of(item, SUBAGENT_STATUS_KIND)
    }
}

impl DerivedTurnMarker {
    pub fn into_item(self) -> crate::Item {
        custom(DERIVED_TURN_KIND, &self)
    }

    pub fn from_item(item: &crate::Item) -> Option<Self> {
        payload_of(item, DERIVED_TURN_KIND)
    }
}

impl BackgroundNotification {
    pub fn into_item(self) -> crate::Item {
        custom(NOTIFICATION_KIND, &self)
    }

    pub fn from_item(item: &crate::Item) -> Option<Self> {
        payload_of(item, NOTIFICATION_KIND)
    }
}

impl RuntimeHandoff {
    pub fn into_item(self) -> crate::Item {
        custom(HANDOFF_KIND, &self)
    }

    pub fn from_item(item: &crate::Item) -> Option<Self> {
        payload_of(item, HANDOFF_KIND)
    }
}

impl SessionStarted {
    pub fn into_item(self) -> crate::Item {
        custom(SESSION_STARTED_KIND, &self)
    }

    pub fn from_item(item: &crate::Item) -> Option<Self> {
        payload_of(item, SESSION_STARTED_KIND)
    }
}
