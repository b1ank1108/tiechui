use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use tiechui_model::{Message, ModelId, ReasoningLevel, StopReason, Usage};

use crate::SessionStore;

pub const FORMAT_VERSION: u32 = 1;
pub const PERMISSION_MODE_ENTRY: &str = "permissions.mode";
pub const RUNTIME_SWITCH_ENTRY: &str = "runtime.switch";
pub const RUNTIME_HANDOFF_ENTRY: &str = "runtime.handoff";

pub fn runtime_switch_entry(from: &str, to: &str) -> EntryKind {
    EntryKind::Custom {
        kind: RUNTIME_SWITCH_ENTRY.into(),
        data: serde_json::json!({ "from": from, "to": to }),
    }
}

/// Active runtime on the current branch: the latest `runtime.switch` target, or the session header.
pub fn stored_runtime(store: &SessionStore) -> Option<String> {
    let leaf = store.current_leaf().unwrap_or(&store.header().id);
    if let Ok(path) = store.path_to_root(leaf)
        && let Some(switched) = path.into_iter().rev().find_map(|entry| match &entry.kind {
            EntryKind::Custom { kind, data } if kind == RUNTIME_SWITCH_ENTRY => data
                .get("to")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .map(str::to_owned),
            _ => None,
        })
    {
        return Some(switched);
    }
    store.header().runtime.clone()
}

pub fn normalize_permission_mode(raw: &str) -> Option<&'static str> {
    match raw.trim() {
        "rules" => Some("rules"),
        "auto" => Some("auto"),
        "yolo" => Some("yolo"),
        _ => None,
    }
}

pub fn permission_mode_entry(mode: &str) -> Option<EntryKind> {
    let normalized = normalize_permission_mode(mode)?;
    Some(EntryKind::Custom {
        kind: PERMISSION_MODE_ENTRY.into(),
        data: Value::String(normalized.into()),
    })
}

pub fn stored_permission_mode(store: &SessionStore) -> Option<&'static str> {
    let leaf = store.current_leaf().unwrap_or(&store.header().id);
    store
        .path_to_root(leaf)
        .ok()?
        .into_iter()
        .rev()
        .find_map(|entry| match &entry.kind {
            EntryKind::Custom { kind, data } if kind == PERMISSION_MODE_ENTRY => {
                data.as_str().and_then(normalize_permission_mode)
            }
            _ => None,
        })
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionOrigin {
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Header {
    pub format_version: u32,
    pub id: String,
    pub cwd: std::path::PathBuf,
    /// Unix milliseconds.
    pub created_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_session: Option<std::path::PathBuf>,
    /// The agent runtime that runs the session; absent for the native one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime: Option<String>,
    /// Fixed when the session is created. Pre-visuals sessions are disabled.
    #[serde(default)]
    pub inline_visuals: bool,
    /// Fixed when a session is dispatched from another session; omitted otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<SessionOrigin>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelRef {
    pub provider: String,
    pub model: ModelId,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub id: String,
    /// None attaches this entry to the session header (the implicit tree root).
    pub parent_id: Option<String>,
    /// Unix milliseconds.
    pub timestamp: u64,
    #[serde(flatten)]
    pub kind: EntryKind,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum EntryKind {
    Message {
        message: Message,
        /// This assistant request's final usage, including zero when none was reported.
        /// Absent on older entries; accounting remains in the Usage entries.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        usage: Option<Usage>,
        /// Required for assistant messages; records origin without transforming replay.
        model: Option<ModelRef>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stop_reason: Option<StopReason>,
        /// Requested effort that produced this assistant; absent in older transcripts.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reasoning: Option<ReasoningLevel>,
        /// Tool-result presentation data; never part of model context.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        details: Option<Value>,
    },
    ModelChange {
        model: ModelRef,
    },
    ThinkingChange {
        /// None means thinking is off.
        level: Option<ReasoningLevel>,
    },
    Usage {
        usage: Usage,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<ModelRef>,
        /// First usage entry of this request; later snapshots replace its accounting.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        /// Hash of the system prompt and tool specs that produced this usage snapshot.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prefix: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tail_tokens: Option<u64>,
    },
    Compaction {
        summary: String,
        #[serde(default)]
        tokens_before: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        usage: Option<Usage>,
        /// `restored[].text` is replayed after the summary.
        #[serde(default)]
        details: Value,
        #[serde(default)]
        from_extension: bool,
        /// None, or this compaction's own ID, retains no earlier entries.
        first_kept_entry_id: Option<String>,
        /// Checkpoint of the current system message, before the summary.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        system_message: Option<Message>,
    },
    Label {
        target_id: String,
        label: Option<String>,
    },
    CustomMessage {
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        hidden: bool,
        #[serde(rename = "custom_kind")]
        kind: String,
        #[serde(default)]
        text: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        blocks: Vec<String>,
        details: Value,
    },
    Custom {
        #[serde(rename = "custom_kind")]
        kind: String,
        data: Value,
    },
    // Validation rejects known tags here, so malformed known payloads are errors.
    #[serde(untagged)]
    Unknown {
        kind: String,
        #[serde(flatten)]
        fields: Map<String, Value>,
    },
}

impl EntryKind {
    pub fn context_message(&self) -> Option<(Message, Option<ModelRef>, Option<StopReason>)> {
        match self {
            Self::Message {
                message,
                model,
                stop_reason,
                ..
            } => Some((message.clone(), model.clone(), *stop_reason)),
            Self::CustomMessage { text, blocks, .. } => {
                let mut content: Vec<_> = blocks
                    .iter()
                    .filter(|block| !block.is_empty())
                    .map(|block| tiechui_model::Content::Text {
                        text: block.clone(),
                        opaque: None,
                    })
                    .collect();
                if content.is_empty() {
                    content.push(tiechui_model::Content::Text {
                        text: text.clone(),
                        opaque: None,
                    });
                }
                Some((
                    Message {
                        role: tiechui_model::Role::User,
                        content,
                        opaque: None,
                    },
                    None,
                    None,
                ))
            }
            _ => None,
        }
    }
}
