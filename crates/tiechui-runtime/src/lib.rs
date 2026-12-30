//! External agent runtimes behind the session protocol: the registry of runtimes, the actor that
//! runs an external thread as a session, and what drivers share to run an external CLI.
//!
//! A driver implements `Backend`; `open_session` returns the `SessionHandle` the app-server
//! already consumes for native sessions.

pub mod acp;
pub mod agents;
pub mod agy;
mod backend;
mod claude;
mod codex;
#[cfg(feature = "fake-runtime")]
pub mod fake;
pub mod handoff;
mod history;
mod options;
pub mod plan;
mod process;
pub(crate) mod redact;
mod registry;
mod rpc;
mod session;
pub mod visuals;

pub use agents::ScopedItemId;
pub use agy::AgyDriver;
pub use backend::{
    BOT_SESSION_FILE_ENV, BUILTIN_MCP_TOKEN_ENV, Backend, BackendEvent, BackendItem,
    BuiltinMcpConfig, ChildOf, CommandAction, NativeOutcome, PermissionRank, ProjectTrust,
    ScopedKnownItem, StartParams, Started, Steered, SubagentUpdate, TASK_CHUI_ENV,
    TASK_CREDENTIAL_ENV, TurnActivity, TurnStart, WaitReason, clamp_child_permission_mode,
};
pub use claude::ClaudeDriver;
pub use codex::CodexDriver;
pub use history::{
    DERIVED_ENTRY, ITEM_ENTRY, NativeTurn, THREAD_ENTRY, external_id, external_id_for,
    handoff_entry, item_id, native_turn_for, read_external_id_for, runtime_options_entry, turns,
};
pub use process::{DeltaCoalescer, Frame, FrameReader, MAX_FRAME, Process, overridable};
pub use registry::{
    Driver, Launch, ModelCatalogue, PROBE_TIMEOUT, Probe, Registry, at_least, capabilities_of,
    parse_version, probe_binary, resolve_in_path,
};
pub use session::{
    BackgroundWork, EnvHook, INTERRUPT_WINDOW, IdleCompactionPolicy, LimitsHook, McpHook,
    McpPlanRequest, Open, Opened, SessionConfig, SessionHistory, SessionOrigin, SnapshotWaiter,
    open_session, starts_turn,
};

/// A tool result's `output` in the shape native tools use, so every client renders it alike.
pub fn tool_output(text: &str, is_error: bool, details: serde_json::Value) -> serde_json::Value {
    serde_json::json!({
        "content": [{ "kind": "text", "text": text }],
        "is_error": is_error,
        "details": details,
    })
}
