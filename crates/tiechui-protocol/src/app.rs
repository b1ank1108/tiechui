//! `chui app-server`: JSON-RPC 2.0 methods for desktop clients, one JSON message per line.
//! Each open session's events arrive as `session/event` notifications numbered per session;
//! a snapshot's `seq` is the last number its events include.

use std::collections::BTreeMap;
use std::path::PathBuf;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    ApprovalDecision, ApprovalId, Event, InputContent, Item, ItemId, ModelInfo, Op,
    RuntimeCapabilities, RuntimeOptions, SubmissionId, ThinkingLevel, ThreadId, TurnId, is_false,
};

pub use crate::bot_worktree::*;

pub const APP_PROTOCOL_VERSION: u32 = 1;
pub const APP_MIN_COMPATIBLE_VERSION: u32 = 1;

/// The JSON-RPC error code of `ProtocolIncompatible`.
pub const PROTOCOL_INCOMPATIBLE_CODE: i64 = -32011;
pub const QUEUE_ERROR_CODE: i64 = -32012;
pub const VISUAL_READ_ERROR_CODE: i64 = -32013;
pub const VISUAL_MAX_BYTES: u64 = 512 * 1024;
pub const VISUAL_MAX_PER_REPLY: usize = 8;
/// JSON-RPC error code returned when bots are disabled on the execution host.
pub const BOTS_DISABLED_CODE: i64 = -32048;

fn default_min_compatible_version() -> u32 {
    1
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct InitializeParams {
    pub protocol_version: u32,
    /// Oldest protocol version this client supports. Defaults to `protocol_version` when omitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub min_compatible_version: Option<u32>,
    /// Optional client identifier (for example `tiechui-desktop`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub client_name: Option<String>,
    /// Optional capability names supported or requested by the client.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub capabilities: Option<Vec<String>>,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct InitializeResult {
    pub protocol_version: u32,
    /// Oldest protocol version this server supports.
    #[serde(default = "default_min_compatible_version")]
    pub min_compatible_version: u32,
    pub server_version: String,
    /// The Tiechui home, `$TIECHUI_HOME` or `~/.tiechui`.
    pub home: String,
    /// Optional method groups: `workspace` for `fs/*`, `git/*`, `worktree/*`, `terminal/*` and
    /// `ports/*`.
    pub capabilities: Vec<String>,
}

/// Why `initialize` protocol window negotiation failed.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ProtocolIncompatibleReason {
    ClientTooOld,
    ServerTooOld,
}

/// The `data` of the JSON-RPC error with code `PROTOCOL_INCOMPATIBLE_CODE`.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ProtocolIncompatible {
    pub reason: ProtocolIncompatibleReason,
    pub client_protocol_version: u32,
    pub client_min_compatible_version: u32,
    pub server_protocol_version: u32,
    pub server_min_compatible_version: u32,
    pub server_version: String,
}

/// Evaluates whether a client protocol window overlaps a server protocol window.
pub fn check_protocol_compatibility(
    client_protocol_version: u32,
    client_min_compatible_version: u32,
    server_protocol_version: u32,
    server_min_compatible_version: u32,
) -> Result<(), ProtocolIncompatibleReason> {
    if client_protocol_version < server_min_compatible_version {
        return Err(ProtocolIncompatibleReason::ClientTooOld);
    }
    if server_protocol_version < client_min_compatible_version {
        return Err(ProtocolIncompatibleReason::ServerTooOld);
    }
    Ok(())
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DaemonStatus {
    pub pid: u32,
    pub server_version: String,
    pub protocol_version: u32,
    pub connected_clients: usize,
    pub busy_sessions: usize,
    pub alive_terminals: usize,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RuntimeModelsParams {
    pub runtime: String,
    #[serde(default, skip_serializing_if = "is_false")]
    #[cfg_attr(feature = "typescript", ts(optional, as = "Option<bool>"))]
    pub refresh: bool,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RuntimeModelsResult {
    pub runtime: String,
    pub models: Vec<ModelInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub default_model: Option<String>,
    /// Unix milliseconds when this catalogue was fetched.
    pub fetched_at: u64,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SessionListParams {
    pub cwd: String,
    /// Include archived sessions.
    #[serde(default)]
    pub archived: bool,
}

/// What an open session is doing.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum LiveState {
    Idle,
    Running,
    /// Waiting for an approval response.
    Waiting,
    /// The last model request failed and can be retried.
    Failed,
}

/// Managed worktree metadata for a session running inside `<project_root>/.tiechui/worktrees/`
/// (or a legacy registered checkout under `$TIECHUI_HOME/worktrees/`).
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SessionWorktree {
    pub path: String,
    pub name: String,
    pub branch: String,
    pub base_branch: String,
    /// Owning Bot id while this worktree belongs to a Bot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub owner_bot_id: Option<String>,
    /// Originating Bot session id notified on background completion or approval wait.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub coordinator_session_id: Option<ThreadId>,
}

/// Client-owned marks persisted beside the session.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct SessionMarks {
    pub pinned: bool,
    pub unread: bool,
}

/// Origin metadata for a dispatched session, with the originator's current display state.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SessionOriginView {
    pub session_id: ThreadId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub bot_id: Option<String>,
    /// Originator's display title (its own title, else its first message); absent when deleted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub title: Option<String>,
    #[serde(default)]
    pub archived: bool,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SessionSummary {
    pub thread_id: ThreadId,
    pub path: String,
    pub cwd: String,
    /// Present when `cwd` is a `chui`-managed session worktree.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<SessionWorktree>,
    /// Unix milliseconds.
    pub created_at: u64,
    /// Unix milliseconds of the latest user or assistant message.
    pub modified: u64,
    pub first_message: String,
    pub title: Option<String>,
    pub archived_at: Option<u64>,
    /// The session file this one was forked from.
    pub parent: Option<String>,
    /// Present while the session is open in this server.
    pub live: Option<LiveState>,
    /// The agent runtime that runs the session. Servers that predate runtimes omit it: `chui`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub runtime: Option<String>,
    /// What the runtime implements. Servers that predate runtimes omit it: the native set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub capabilities: Option<RuntimeCapabilities>,
    /// Client-owned marks persisted beside the session. Older servers omit it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub marks: Option<SessionMarks>,
    /// Origin metadata when this session was dispatched from another session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub origin: Option<SessionOriginView>,
}

/// Whether a `session/open` or `terminal/attach` reply is a full state transfer or an
/// incremental delta from the caller's resume cursor.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ResumeMode {
    Full,
    Delta,
}

/// Opens the session file at `path` or starts a new session in `cwd`.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct SessionOpenParams {
    pub cwd: Option<String>,
    pub path: Option<String>,
    /// Only used for creation in `cwd`. An existing session uses its own header.
    #[serde(default, skip_serializing_if = "is_false")]
    #[cfg_attr(feature = "typescript", ts(optional, as = "Option<bool>"))]
    pub inline_visuals: bool,
    /// `<provider>/<model id>`.
    pub model: Option<String>,
    pub thinking: Option<ThinkingLevel>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub runtime_options: Option<RuntimeOptions>,
    /// `rules`, `auto` or `yolo`; otherwise the configured mode.
    pub mode: Option<String>,
    /// The agent runtime of a new session, one of `runtimes/list`; `chui` when absent. Opening
    /// by `path` uses the runtime the session was created with.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub runtime: Option<String>,
    /// Opaque resume token from an earlier `session/open` or `session/snapshot`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub resume_token: Option<String>,
    /// Last `seq` already applied by the client for `resume_token`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub since_seq: Option<u64>,
    /// Defer oversized tool outputs (>16 KiB) in the returned snapshot.
    #[serde(default, skip_serializing_if = "is_false")]
    #[cfg_attr(feature = "typescript", ts(optional, as = "Option<bool>"))]
    pub defer_outputs: bool,
    /// Replace inline base64 images with `image_ref` placeholders in the returned snapshot.
    #[serde(default, skip_serializing_if = "is_false")]
    #[cfg_attr(feature = "typescript", ts(optional, as = "Option<bool>"))]
    pub defer_images: bool,
}

fn deserialize_patch<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "typescript", ts(type = "Record<string, never>"))]
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct BotListParams {}

/// Persistent named assistant running under `$TIECHUI_HOME/bots/<slug>/`.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BotRecord {
    pub id: String,
    pub name: String,
    pub slug: String,
    pub avatar: Option<String>,
    pub runtime: String,
    pub model: Option<String>,
    pub thinking: Option<ThinkingLevel>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub runtime_options: Option<RuntimeOptions>,
    pub permission_mode: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub paused: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub memory_auto_consolidate: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub first_run: bool,
    pub chat_session_id: Option<ThreadId>,
    /// Computed dynamically from `$TIECHUI_HOME/bots/<slug>`.
    pub path: PathBuf,
    #[serde(default)]
    pub sidebar_order: i64,
    /// Unix milliseconds.
    pub created_at: u64,
    /// Unix milliseconds.
    pub updated_at: u64,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct BotCreateParams {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar: Option<String>,
    /// Optional one-line role description written into the initial `SOUL.md`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking: Option<ThinkingLevel>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub runtime_options: Option<RuntimeOptions>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sidebar_order: Option<i64>,
}

/// Optional patch fields for a Bot's default session runtime, model, thinking, and permission mode.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BotSessionDefaults {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_patch"
    )]
    #[cfg_attr(feature = "typescript", ts(optional = nullable, as = "Option<String>"))]
    #[schemars(with = "Option<String>")]
    pub model: Option<Option<String>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_patch"
    )]
    #[cfg_attr(
        feature = "typescript",
        ts(optional = nullable, as = "Option<ThinkingLevel>")
    )]
    #[schemars(with = "Option<ThinkingLevel>")]
    pub thinking: Option<Option<ThinkingLevel>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_patch"
    )]
    #[cfg_attr(feature = "typescript", ts(optional = nullable, as = "Option<RuntimeOptions>"))]
    #[schemars(with = "Option<RuntimeOptions>")]
    pub runtime_options: Option<Option<RuntimeOptions>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_patch"
    )]
    #[cfg_attr(feature = "typescript", ts(optional = nullable, as = "Option<String>"))]
    #[schemars(with = "Option<String>")]
    pub permission_mode: Option<Option<String>>,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BotUpdateParams {
    pub bot_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_patch"
    )]
    #[cfg_attr(feature = "typescript", ts(optional = nullable, as = "Option<String>"))]
    #[schemars(with = "Option<String>")]
    pub avatar: Option<Option<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sidebar_order: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub paused: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub memory_auto_consolidate: Option<bool>,
    #[serde(flatten)]
    #[cfg_attr(feature = "typescript", ts(flatten))]
    pub defaults: BotSessionDefaults,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_patch"
    )]
    #[cfg_attr(
        feature = "typescript",
        ts(optional = nullable, as = "Option<ThreadId>")
    )]
    #[schemars(with = "Option<ThreadId>")]
    pub chat_session_id: Option<Option<ThreadId>>,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BotResetHomeParams {
    pub bot_id: String,
    #[serde(flatten)]
    #[cfg_attr(feature = "typescript", ts(flatten))]
    pub defaults: BotSessionDefaults,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BotResetHomeResult {
    pub bot: BotRecord,
    pub session: SessionSummary,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_session_id: Option<ThreadId>,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BotDeleteParams {
    pub bot_id: String,
    #[serde(default)]
    pub delete_folder: bool,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BotDeleteResult {
    pub bot_id: String,
    pub deleted_folder: bool,
    pub path: PathBuf,
}

/// Custom entry / `Item::Custom` kind for an automatic Bot memory consolidation summary.
pub const BOT_MEMORY_CONSOLIDATED_KIND: &str = "bot.memory_consolidated";

/// Parameters for `bots/memory_undo`.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BotMemoryUndoParams {
    pub bot_id: String,
    pub consolidation_id: String,
    #[serde(default, skip_serializing_if = "is_false")]
    #[cfg_attr(feature = "typescript", ts(optional, as = "Option<bool>"))]
    pub force: bool,
}

/// Outcome of a `bots/memory_undo` request.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum BotMemoryUndoStatus {
    Restored,
    Conflict,
    NotFound,
}

/// Result of a `bots/memory_undo` request.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BotMemoryUndoResult {
    pub status: BotMemoryUndoStatus,
    pub bot_id: String,
    pub consolidation_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub current_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub expected_hash: Option<String>,
    /// Unix milliseconds when this consolidation was undone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub undone_at: Option<u64>,
}

/// Typed payload of a `bot.memory_consolidated` summary card in a Bot's main chat.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BotMemoryConsolidatedData {
    pub consolidation_id: String,
    pub bot_id: String,
    pub added: u32,
    pub merged: u32,
    pub removed: u32,
    pub summary: String,
    pub model: String,
    /// Unix milliseconds.
    pub created_at: u64,
    #[serde(default)]
    pub undone: bool,
    /// Unix milliseconds when this consolidation was undone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub undone_at: Option<u64>,
}

impl BotMemoryConsolidatedData {
    pub fn item_id(&self) -> ItemId {
        ItemId(format!("memory-consolidation-{}", self.consolidation_id))
    }

    pub fn into_item(&self) -> Item {
        let mut payload = match serde_json::to_value(self) {
            Ok(Value::Object(map)) => map,
            _ => serde_json::Map::new(),
        };
        payload.insert("id".into(), Value::String(self.item_id().0));
        Item::Custom {
            kind: BOT_MEMORY_CONSOLIDATED_KIND.into(),
            payload,
        }
    }

    pub fn from_item(item: &Item) -> Option<Self> {
        let Item::Custom { kind, payload } = item else {
            return None;
        };
        (kind == BOT_MEMORY_CONSOLIDATED_KIND)
            .then(|| serde_json::from_value(Value::Object(payload.clone())).ok())
            .flatten()
    }
}

/// The `bots/changed` notification.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BotsChanged {
    pub bots: Vec<BotRecord>,
    #[serde(default = "default_true")]
    #[cfg_attr(feature = "typescript", ts(optional, as = "Option<bool>"))]
    pub bots_enabled: bool,
}

impl Default for BotsChanged {
    fn default() -> Self {
        Self {
            bots: Vec::new(),
            bots_enabled: true,
        }
    }
}

/// On-disk `bot.json` schema inside `$TIECHUI_HOME/bots/<slug>/bot.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BotDiskRecord {
    pub id: String,
    pub name: String,
    pub slug: String,
    pub avatar: Option<String>,
    pub runtime: String,
    pub model: Option<String>,
    pub thinking: Option<ThinkingLevel>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_options: Option<RuntimeOptions>,
    pub permission_mode: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub paused: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub memory_auto_consolidate: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub first_run: bool,
    pub chat_session_id: Option<ThreadId>,
    #[serde(default)]
    pub sidebar_order: i64,
    pub created_at: u64,
    pub updated_at: u64,
}

impl BotDiskRecord {
    pub fn from_record(record: &BotRecord) -> Self {
        Self {
            id: record.id.clone(),
            name: record.name.clone(),
            slug: record.slug.clone(),
            avatar: record.avatar.clone(),
            runtime: record.runtime.clone(),
            model: record.model.clone(),
            thinking: record.thinking,
            runtime_options: record.runtime_options.clone(),
            permission_mode: record.permission_mode.clone(),
            paused: record.paused,
            memory_auto_consolidate: record.memory_auto_consolidate,
            first_run: record.first_run,
            chat_session_id: record.chat_session_id.clone(),
            sidebar_order: record.sidebar_order,
            created_at: record.created_at,
            updated_at: record.updated_at,
        }
    }

    pub fn into_record(self, path: PathBuf) -> BotRecord {
        BotRecord {
            id: self.id,
            name: self.name,
            slug: self.slug,
            path,
            avatar: self.avatar,
            runtime: self.runtime,
            model: self.model,
            thinking: self.thinking,
            runtime_options: self.runtime_options,
            permission_mode: self.permission_mode,
            paused: self.paused,
            memory_auto_consolidate: self.memory_auto_consolidate,
            first_run: self.first_run,
            chat_session_id: self.chat_session_id,
            sidebar_order: self.sidebar_order,
            created_at: self.created_at,
            updated_at: self.updated_at,
        }
    }

    pub fn validate(&self, expected_slug: &str) -> Result<(), String> {
        validate_bot_id_and_slug(&self.id, &self.slug, expected_slug)?;
        validate_bot_name_str(&self.name)?;
        if self.runtime.trim().is_empty() {
            return Err("bot runtime must not be empty".into());
        }
        if let Some(mode) = &self.permission_mode
            && !matches!(mode.as_str(), "rules" | "auto" | "yolo")
        {
            return Err(format!("invalid bot permission_mode {mode}"));
        }
        Ok(())
    }
}

pub fn is_valid_bot_slug(slug: &str) -> bool {
    !slug.is_empty()
        && !slug.starts_with('-')
        && !slug.ends_with('-')
        && slug
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

pub fn validate_bot_name_str(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("bot name must not be empty".into());
    }
    if trimmed.chars().any(char::is_control) {
        return Err("bot name must not contain control characters".into());
    }
    if trimmed.chars().count() > 64 {
        return Err("bot name must be at most 64 characters".into());
    }
    Ok(trimmed.to_owned())
}

fn validate_bot_id_and_slug(id: &str, slug: &str, expected_slug: &str) -> Result<(), String> {
    if id.trim().is_empty() || id.chars().any(char::is_control) {
        return Err("invalid bot id".into());
    }
    if slug != expected_slug || !is_valid_bot_slug(slug) {
        return Err("bot slug does not match directory".into());
    }
    Ok(())
}

/// Events that rebuild the session's current state, as if received from its start.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Snapshot {
    pub thread_id: ThreadId,
    /// Creation-time choice, including in delta snapshots. Absent on older hosts.
    #[serde(default)]
    #[cfg_attr(feature = "typescript", ts(optional, as = "Option<bool>"))]
    pub inline_visuals: bool,
    pub path: String,
    pub cwd: String,
    /// Present when `cwd` is a `chui`-managed session worktree.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<SessionWorktree>,
    pub seq: u64,
    pub events: Vec<Event>,
    /// Whether this reply is a full snapshot or an incremental delta after `since_seq`.
    /// Omitted by older servers, which always return a full snapshot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub mode: Option<ResumeMode>,
    /// Opaque resume token identifying this live session instance and projection generation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub resume_token: Option<String>,
    /// The agent runtime that runs the session. Servers that predate runtimes omit it: `chui`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub runtime: Option<String>,
    /// What the runtime implements. Servers that predate runtimes omit it: the native set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub capabilities: Option<RuntimeCapabilities>,
    /// Effective external options at `seq`, including when a delta contains no session update.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub runtime_options: Option<RuntimeOptions>,
    /// Monotonic item revision for this live session; increments on item mutations and rebuilds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub items_revision: Option<u64>,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ThreadParams {
    pub thread_id: ThreadId,
    /// Defer oversized tool outputs (>16 KiB) in the returned snapshot.
    #[serde(default, skip_serializing_if = "is_false")]
    #[cfg_attr(feature = "typescript", ts(optional, as = "Option<bool>"))]
    pub defer_outputs: bool,
    /// Replace inline base64 images with `image_ref` placeholders in the returned snapshot.
    #[serde(default, skip_serializing_if = "is_false")]
    #[cfg_attr(feature = "typescript", ts(optional, as = "Option<bool>"))]
    pub defer_images: bool,
}

/// Parameters for `session/close`.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SessionCloseParams {
    pub thread_id: ThreadId,
    /// Detaches this client without stopping a busy or waiting session; once idle with no holders,
    /// the server closes the live session automatically.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub keep_running: Option<bool>,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ReadToolOutputParams {
    pub thread_id: ThreadId,
    pub call_id: ItemId,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ReadToolOutputResult {
    pub call_id: ItemId,
    pub output: Value,
    pub is_error: bool,
    pub total_bytes: u64,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ReadImageParams {
    pub thread_id: ThreadId,
    pub item_id: ItemId,
    /// 0-based index among image attachments within `item_id`.
    pub index: u32,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ReadImageResult {
    pub item_id: ItemId,
    pub index: u32,
    pub mime_type: String,
    /// Base64-encoded image bytes.
    pub data: String,
    pub byte_len: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub height: Option<u32>,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct VisualReadParams {
    pub thread_id: ThreadId,
    /// Slash-separated relative HTML path within the session's visual directory.
    pub file: String,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct VisualReadResult {
    pub html: String,
}

/// The JSON-RPC error data for `session/visual_read`.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum VisualReadError {
    NotEnabled,
    InvalidPath,
    NotFound,
    NotFile,
    TooLarge,
    NotText,
    ReadFailed,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SubmitParams {
    pub thread_id: ThreadId,
    pub op: Op,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SubmitResult {
    pub submission_id: SubmissionId,
}

/// Names a turn by the id of its user message item, live or replayed.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TurnParams {
    pub thread_id: ThreadId,
    pub item_id: String,
}

/// Names one subagent of a session for `subagents/read`.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SubagentReadParams {
    pub thread_id: ThreadId,
    pub agent_id: String,
}

/// Sends a direct user message to a subagent (`subagents/send`).
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SubagentSendParams {
    pub thread_id: ThreadId,
    pub agent_id: String,
    pub message: String,
    /// When false (default), user-initiated turns inside a subagent tab do not auto-wake the parent.
    #[serde(default)]
    #[cfg_attr(feature = "typescript", ts(optional, as = "Option<bool>"))]
    pub wake_parent: bool,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SubagentSendResult {
    pub agent_id: String,
    pub status: String,
}

/// Checks whether an external terminal process outside `chui` currently holds this session.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SessionCheckHolderParams {
    pub thread_id: ThreadId,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SessionCheckHolderResult {
    pub held_outside: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub process: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub tty: Option<String>,
}

/// Names multiple turns by the ids of their user message items, live or replayed.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TurnsChangesParams {
    pub thread_id: ThreadId,
    pub item_ids: Vec<String>,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RenameParams {
    pub path: String,
    /// None restores the first message as the title.
    pub title: Option<String>,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ArchiveParams {
    pub path: String,
    pub archived: bool,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct MarkParams {
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub pinned: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub unread: Option<bool>,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PathParams {
    pub path: String,
}

/// How `session/trash` handles a `chui`-managed session worktree when no other session uses it.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TrashWorktreePolicy {
    /// Removes a clean sole worktree; keeps a dirty one on disk.
    #[default]
    Auto,
    /// Removes a clean sole worktree; returns confirmation details without trashing when dirty.
    AskIfDirty,
    /// Trashes the session and leaves the worktree checkout and registry entry intact.
    Keep,
    /// Trashes the session and force-removes the worktree checkout even if dirty.
    ForceRemove,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TrashParams {
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub worktree_policy: Option<TrashWorktreePolicy>,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TrashResult {
    pub path: String,
    #[serde(default)]
    pub trashed: bool,
    #[serde(default)]
    pub needs_worktree_confirm: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<crate::workspace::WorktreeEntry>,
    #[serde(default)]
    pub worktree_removed: bool,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TrustParams {
    pub cwd: String,
    /// None reads the current decision.
    pub allow: Option<bool>,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TrustResult {
    /// None when the directory has no decision.
    pub allowed: Option<bool>,
}

/// A file a turn changed through tracked edits; `None` while the file is absent.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FileChange {
    pub path: String,
    pub before: Option<String>,
    pub after: Option<String>,
}

/// The `turn/changes` and `turn/undo` result.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TurnChanges {
    pub changes: Vec<FileChange>,
    /// Whether the turn has been undone.
    pub reverted: bool,
}

/// The `turns/changes` result: per-turn file changes keyed by requested `item_id`.
/// Items that cannot be resolved (for example an external turn without a snapshot) are omitted.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TurnsChangesResult {
    pub turns: BTreeMap<String, TurnChanges>,
}

/// The `turn/check` result: files still as the turn left them (as before it, once undone),
/// files changed since, and the shell commands the turn ran, which undo does not track.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct UndoCheck {
    pub safe: Vec<String>,
    pub r#unsafe: Vec<String>,
    pub ignored: Vec<String>,
}

/// The `turn/rewind` result. Files are restored to before the turn only when none of them
/// changed since last written by the agent; otherwise those are listed.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RewindResult {
    pub conflicts: Vec<String>,
}

/// How `session/rewind` restores files after branching the conversation.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RewindMode {
    Snapshot,
    Patch,
    ChatOnly,
}

/// Another non-deleted session whose working directory overlaps a managed worktree.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RewindConflictSession {
    pub thread_id: ThreadId,
    pub cwd: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub archived: bool,
}

/// The `turn/rewind_check` result: available rewind mode, fallback or refusal reason, and preview.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RewindCheck {
    pub mode: RewindMode,
    /// Why whole-directory restore was refused (`chat_only`) or fell back to `patch`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conflicting_session: Option<RewindConflictSession>,
    /// Shell commands executed in the target turn and any subsequent turns on the branch.
    pub commands: Vec<String>,
    /// Tracked files that patch rewind would touch (`safe` and `unsafe`).
    pub files: Vec<String>,
    pub safe: Vec<String>,
    pub r#unsafe: Vec<String>,
}

/// The `session/rewind` request.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SessionRewindParams {
    pub thread_id: ThreadId,
    pub item_id: String,
    pub mode: RewindMode,
}

/// The `session/rewind` result.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SessionRewindResult {
    pub mode: RewindMode,
    /// Present when the conversation was branched; `None` when patch conflicts aborted before branching.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub submission_id: Option<SubmissionId>,
    pub conflicts: Vec<String>,
    pub commands: Vec<String>,
}

/// A provider declared in `providers.toml`. Its key is never sent.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ProviderEntry {
    pub name: String,
    /// `anthropic-messages`, `openai-completions`, `openai-responses` or `google-gemini`.
    pub wire: String,
    pub base_url: Option<String>,
    /// Whether a key is written in the file.
    pub api_key: bool,
    pub api_key_env: Option<String>,
    pub models: Vec<ModelEntry>,
}

/// The parts of a declared model a client edits; saving keeps the rest of its table.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ModelEntry {
    pub id: String,
    pub context_window: u64,
    pub max_output: u64,
    /// Levels offered, as in `ModelInfo`; only `off` without reasoning.
    pub levels: Vec<ThinkingLevel>,
    /// The value sent to the provider for a level, where one is configured.
    pub mapping: BTreeMap<ThinkingLevel, String>,
    pub images: bool,
}

/// Declares a provider or updates one.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ProviderSaveParams {
    pub name: String,
    pub wire: String,
    pub base_url: Option<String>,
    /// A key to write in place of `api_key_env`; `None` keeps the current one.
    pub api_key: Option<String>,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ProviderParams {
    pub name: String,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ModelSaveParams {
    pub provider: String,
    /// The id of the model to update; `None` adds the model.
    pub previous: Option<String>,
    pub model: ModelEntry,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ModelParams {
    pub provider: String,
    pub id: String,
}

/// The `providers/presets` request; the result is a `Vec<ModelEntry>` with one entry per
/// recognized id in `ids`.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ModelPresetsParams {
    pub ids: Vec<String>,
}

/// The `providers/test` result of one short request to the model.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ProviderTest {
    /// Why the request failed.
    pub error: Option<String>,
    pub millis: u64,
}

/// Sets one key of the user's `config.toml`: `model`, `lightweight_model`,
/// `permissions.classifier_model`, `thinking`, `network.proxy`, `network.no_proxy`,
/// `network.ca_cert`, `ask.auto_continue_after_sec`, `claude.idle_compaction`, `sessions.archive_after_days`,
/// `terminal.shell`, `worktrees.auto_clean_idle_days` or `worktrees.auto_clean_on_session_delete`;
/// null removes optional keys.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ConfigUpdateParams {
    pub key: String,
    pub value: serde_json::Value,
}

/// The `config/get` result: the user's values for the keys `config/update` sets.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ConfigValues {
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lightweight_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub classifier_model: Option<String>,
    pub thinking: Option<ThinkingLevel>,
    pub proxy: Option<String>,
    pub no_proxy: Option<String>,
    pub ca_cert: Option<String>,
    pub auto_continue_after_sec: Option<u64>,
    pub claude_idle_compaction: bool,
    pub archive_after_days: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_clean_idle_days: Option<u32>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub auto_clean_on_session_delete: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_shell: Option<String>,
    #[serde(default = "default_true")]
    #[cfg_attr(feature = "typescript", ts(optional, as = "Option<bool>"))]
    pub bots_enabled: bool,
}

/// A server of `[mcp_servers]` in the user's `config.toml`, as far as clients edit it; saving
/// keeps its other keys.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct McpServerEntry {
    pub name: String,
    /// Starts a stdio server; otherwise `url` is a Streamable HTTP endpoint.
    pub command: Option<String>,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub url: Option<String>,
    pub http_headers: BTreeMap<String, String>,
    pub tool_timeout_sec: Option<f64>,
    pub enabled: bool,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct McpSaveParams {
    /// The server to update, which takes the new name; `None` adds the server.
    pub previous: Option<String>,
    pub server: McpServerEntry,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct McpParams {
    pub name: String,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum McpState {
    Starting,
    Ready,
    Disabled,
    Failed,
    Stopped,
}

/// A server of `mcp/list` once it has started, from `mcp/status`.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct McpStatus {
    pub name: String,
    pub state: McpState,
    pub tools: Vec<String>,
    pub error: Option<String>,
    /// For HTTP servers that may sign in: `authenticated`, `expired`, `logged_out` or
    /// `invalid_credentials`.
    pub oauth: Option<String>,
}

/// The `mcp/authorize` notification: the page to open for the `mcp/login` waiting on it.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct McpAuthorize {
    pub name: String,
    pub url: String,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SkillsListParams {
    /// The project whose skills a session there adds; without one, the user's alone.
    pub cwd: Option<String>,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SkillList {
    /// `$TIECHUI_HOME/skills`.
    pub dir: String,
    pub skills: Vec<SkillEntry>,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SkillEntry {
    pub name: String,
    pub description: String,
    /// The skill's Markdown file.
    pub path: String,
    /// The skills directory it was found in.
    pub root: String,
    /// `user` or `project`.
    pub source: String,
    /// Loaded only through `$name`, never offered to the model.
    pub manual: bool,
    /// Not named in the user's `skills.disabled`.
    pub enabled: bool,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SkillEnableParams {
    pub name: String,
    pub enabled: bool,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PromptsListParams {
    /// The project whose prompts a session there adds; without one, the user's alone.
    pub cwd: Option<String>,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PromptList {
    /// `$TIECHUI_HOME/prompts`.
    pub dir: String,
    pub prompts: Vec<PromptEntry>,
    /// Unreadable files, names defined twice and untrusted project prompts.
    pub warnings: Vec<String>,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PromptEntry {
    pub name: String,
    pub description: String,
    pub argument_hint: Option<String>,
    /// The template; `$ARGUMENTS` stands for the text after the command.
    pub body: String,
    pub path: String,
    /// `user` or `project`.
    pub source: String,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PromptSaveParams {
    /// Required for the `project` scope.
    pub cwd: Option<String>,
    /// `user` saves to `$TIECHUI_HOME/prompts`, `project` to `<cwd>/.agents/prompts`.
    pub scope: String,
    pub name: String,
    pub description: String,
    pub argument_hint: Option<String>,
    pub body: String,
    /// The file being edited: rewritten in place, or removed when the name or scope changes.
    pub previous: Option<String>,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PromptDeleteParams {
    pub cwd: Option<String>,
    pub path: String,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AgentsListParams {
    /// The project whose agent definitions a dispatch there finds; without one, the user's alone.
    pub cwd: Option<String>,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AgentList {
    /// `$TIECHUI_HOME/agents`.
    pub dir: String,
    /// Definitions by name; a user definition hides a project one.
    pub agents: Vec<AgentEntry>,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AgentEntry {
    pub name: String,
    pub description: String,
    /// The only tools the agent may use; all of them when absent.
    pub tools: Option<Vec<String>>,
    /// `provider/id`; the parent's model when absent.
    pub model: Option<String>,
    /// `off`, `minimal`, `low`, `medium`, `high`, `xhigh`, `max` or `inherit`; the parent's
    /// requested thinking level when absent.
    pub thinking: Option<String>,
    /// Runs in the background by default when `Some(true)`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub background: Option<bool>,
    pub prompt: String,
    pub path: String,
    /// `user` or `project`.
    pub source: String,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AgentSaveParams {
    /// Required for the `project` scope.
    pub cwd: Option<String>,
    /// `user` saves to `$TIECHUI_HOME/agents`, `project` to `<cwd>/.agents/agents`.
    pub scope: String,
    pub name: String,
    pub description: String,
    pub tools: Option<Vec<String>>,
    pub model: Option<String>,
    /// `off`, `minimal`, `low`, `medium`, `high`, `xhigh`, `max` or `inherit`.
    pub thinking: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub background: Option<bool>,
    pub prompt: String,
    /// The file being edited: rewritten in place keeping its other frontmatter, or removed
    /// when the name or scope changes.
    pub previous: Option<String>,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AgentDeleteParams {
    pub cwd: Option<String>,
    pub path: String,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct HooksListParams {
    /// The project whose hooks a session there loads; without one, the user's alone.
    pub cwd: Option<String>,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct HookList {
    /// `$TIECHUI_HOME/hooks.json`.
    pub path: String,
    pub hooks: Vec<HookEntry>,
    /// Files and handlers that could not be loaded.
    pub diagnostics: Vec<String>,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct HookEntry {
    /// Names the handler for `hooks/save`, `hooks/delete` and `hooks/approve`.
    pub key: String,
    pub event: String,
    pub matcher: Option<String>,
    pub command: String,
    /// Arguments `command` runs with directly, without a shell; absent for shell commands.
    pub args: Option<Vec<String>>,
    /// Seconds.
    pub timeout: u64,
    pub path: String,
    /// `user` or `project`.
    pub source: String,
    /// `user` and `trusted` handlers run; `unapproved` and `changed` ones wait for
    /// `hooks/approve`, `untrusted_project` ones for project trust.
    pub trust: String,
    /// Handlers in `hooks.json` files can be saved and deleted.
    pub editable: bool,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct HookSaveParams {
    /// Required for the `project` scope.
    pub cwd: Option<String>,
    /// `user` saves to `$TIECHUI_HOME/hooks.json`, `project` to `<cwd>/.agents/hooks.json`.
    pub scope: String,
    pub event: String,
    pub matcher: Option<String>,
    pub command: String,
    /// Seconds.
    pub timeout: u64,
    /// The key of the handler being edited: changed in place, or moved when the scope, event
    /// or matcher changes.
    pub previous: Option<String>,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct HookDeleteParams {
    pub cwd: Option<String>,
    pub key: String,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct HookApproveParams {
    pub cwd: Option<String>,
    /// Handlers to approve as they are now; others and ones not awaiting approval are left alone.
    pub keys: Vec<String>,
}

/// The `session/event` notification.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SessionEvent {
    pub seq: u64,
    pub event: Event,
}

/// The `session/closed` notification, sent when a session ends without `session/close`.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SessionClosed {
    pub thread_id: ThreadId,
    pub error: Option<String>,
}

/// The `session/resync` notification, sent when buffered session events were dropped and
/// subscribers should re-fetch `session/snapshot`.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SessionResync {
    pub thread_id: ThreadId,
    /// Snapshot sequence number after rebuilding server projection.
    pub seq: u64,
    /// Number of dropped broadcast events that triggered resync.
    pub dropped: u64,
}

fn default_true() -> bool {
    true
}

/// Opens or queries a session's in-memory side conversation.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BtwOpenParams {
    pub thread_id: ThreadId,
    /// Creates a new side conversation from the session's current context when none is open.
    #[serde(default = "default_true")]
    pub create: bool,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BtwAskParams {
    pub thread_id: ThreadId,
    pub content: Vec<InputContent>,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BtwModelParams {
    pub thread_id: ThreadId,
    /// `<provider>/<model id>`.
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub thinking: Option<ThinkingLevel>,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ApprovalParams {
    pub thread_id: ThreadId,
    pub approval_id: ApprovalId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional = nullable))]
    pub turn_id: Option<TurnId>,
    pub decision: ApprovalDecision,
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use serde_json::json;

    use super::{
        BOT_MEMORY_CONSOLIDATED_KIND, BotDiskRecord, BotMemoryConsolidatedData,
        BotMemoryUndoParams, BotMemoryUndoResult, BotMemoryUndoStatus, BotRecord, BotUpdateParams,
        InitializeResult,
    };

    #[test]
    fn initialize_result_defaults_missing_min_compatible_version_to_v1() {
        let parsed: InitializeResult = serde_json::from_value(json!({
            "protocol_version": 3,
            "server_version": "0.1.0",
            "home": "/tmp/tiechui",
            "capabilities": [],
        }))
        .unwrap();
        assert_eq!(parsed.protocol_version, 3);
        assert_eq!(parsed.min_compatible_version, 1);
    }

    #[test]
    fn bot_memory_consolidation_protocol_types_round_trip() {
        let legacy_disk: BotDiskRecord = serde_json::from_value(json!({
            "id": "bot-1",
            "name": "Alpha",
            "slug": "alpha",
            "avatar": null,
            "runtime": "chui",
            "model": null,
            "thinking": null,
            "permission_mode": null,
            "chat_session_id": null,
            "created_at": 100,
            "updated_at": 100,
        }))
        .unwrap();
        assert!(!legacy_disk.memory_auto_consolidate);
        let serialized_false = serde_json::to_value(&legacy_disk).unwrap();
        assert!(serialized_false.get("memory_auto_consolidate").is_none());

        let mut record: BotRecord = legacy_disk.into_record(PathBuf::from("/tmp/bots/alpha"));
        assert!(!record.memory_auto_consolidate);
        record.memory_auto_consolidate = true;
        let round_trip_disk = BotDiskRecord::from_record(&record);
        assert!(round_trip_disk.memory_auto_consolidate);
        assert_eq!(
            serde_json::to_value(&round_trip_disk).unwrap()["memory_auto_consolidate"],
            json!(true)
        );
        assert!(
            round_trip_disk
                .into_record(PathBuf::from("/tmp/bots/alpha"))
                .memory_auto_consolidate
        );

        let update_omit: BotUpdateParams =
            serde_json::from_value(json!({ "bot_id": "bot-1" })).unwrap();
        assert_eq!(update_omit.memory_auto_consolidate, None);
        assert!(
            serde_json::to_value(&update_omit)
                .unwrap()
                .get("memory_auto_consolidate")
                .is_none()
        );
        let update_set: BotUpdateParams = serde_json::from_value(json!({
            "bot_id": "bot-1",
            "memory_auto_consolidate": true,
        }))
        .unwrap();
        assert_eq!(update_set.memory_auto_consolidate, Some(true));

        let undo_params: BotMemoryUndoParams = serde_json::from_value(json!({
            "bot_id": "bot-1",
            "consolidation_id": "mc-1",
        }))
        .unwrap();
        assert!(!undo_params.force);
        let undo_force: BotMemoryUndoParams = serde_json::from_value(json!({
            "bot_id": "bot-1",
            "consolidation_id": "mc-1",
            "force": true,
        }))
        .unwrap();
        assert!(undo_force.force);

        let undo_res = BotMemoryUndoResult {
            status: BotMemoryUndoStatus::Conflict,
            bot_id: "bot-1".into(),
            consolidation_id: "mc-1".into(),
            message: Some("MEMORY.md modified since consolidation".into()),
            current_hash: Some("aaa".into()),
            expected_hash: Some("bbb".into()),
            undone_at: None,
        };
        let undo_json = serde_json::to_value(&undo_res).unwrap();
        assert_eq!(undo_json["status"], json!("conflict"));
        assert!(undo_json.get("undone_at").is_none());
        assert_eq!(
            serde_json::from_value::<BotMemoryUndoResult>(undo_json).unwrap(),
            undo_res
        );
        assert_eq!(
            serde_json::to_value(BotMemoryUndoStatus::Restored).unwrap(),
            json!("restored")
        );
        assert_eq!(
            serde_json::to_value(BotMemoryUndoStatus::NotFound).unwrap(),
            json!("not_found")
        );

        assert_eq!(BOT_MEMORY_CONSOLIDATED_KIND, "bot.memory_consolidated");
        let summary: BotMemoryConsolidatedData = serde_json::from_value(json!({
            "consolidation_id": "mc-1",
            "bot_id": "bot-1",
            "added": 2,
            "merged": 1,
            "removed": 1,
            "summary": "新增 2 条偏好并归并 1 条重复记录",
            "model": "mock/light",
            "created_at": 1_700_000_000_000u64,
        }))
        .unwrap();
        assert!(!summary.undone);
        assert_eq!(summary.undone_at, None);
        let summary_json = serde_json::to_value(&summary).unwrap();
        assert_eq!(summary_json["undone"], json!(false));
        assert!(summary_json.get("undone_at").is_none());
    }
}
