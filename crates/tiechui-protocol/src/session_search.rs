use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{MessageId, ThreadId, TurnId};

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SessionSearchParams {
    pub query: String,
    pub cwds: Vec<String>,
    pub limit: u32,
    /// Optional client-assigned id used by `session/cancel_search` to cancel an in-flight search.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub request_id: Option<String>,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SessionSearchRole {
    User,
    Assistant,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SessionSearchHit {
    /// Entry of `cwds` that contains the session.
    pub root: String,
    pub thread_id: ThreadId,
    pub path: String,
    pub cwd: String,
    pub title: Option<String>,
    pub first_message: String,
    /// Unix milliseconds of the latest user or assistant message.
    pub modified: u64,
    pub archived_at: Option<u64>,
    pub role: SessionSearchRole,
    pub turn_id: TurnId,
    /// Delivery id of the last user message at or before the match, when recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub message_id: Option<MessageId>,
    /// Number of matching messages in this session.
    pub count: u32,
    pub snippet: String,
    /// UTF-16 offsets into `snippet`.
    pub ranges: Vec<(u32, u32)>,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SessionSearchResult {
    pub hits: Vec<SessionSearchHit>,
    pub more: bool,
}
