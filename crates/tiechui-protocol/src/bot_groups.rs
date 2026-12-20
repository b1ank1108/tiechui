use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::app::{LiveState, is_valid_bot_slug, validate_bot_name_str};
use crate::{InputContent, RuntimeHandoff, SubmissionId, ThreadId, Turn, TurnId};

pub const BOT_GROUP_MIN_MEMBERS: usize = 2;
pub const BOT_GROUP_MAX_MEMBERS: usize = 16;
pub const BOT_GROUP_CONTEXT_MAX_CHARS: usize = 24_000;

pub fn is_valid_bot_group_slug(slug: &str) -> bool {
    is_valid_bot_slug(slug)
}

pub fn validate_bot_group_name_str(raw: &str) -> Result<String, String> {
    validate_bot_name_str(raw).map_err(|err| err.replace("bot name", "bot group name"))
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BotGroupReplyMode {
    Bot { bot_id: String },
    All,
    Mentions,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BotGroupMember {
    pub bot_id: String,
    pub session_id: ThreadId,
    pub session_path: String,
    #[serde(default)]
    pub stopped_through_seq: u64,
    #[serde(default)]
    pub cursor_event_seq: u64,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BotGroupLatest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author_name: Option<String>,
    pub text: String,
    pub at: u64,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BotGroupMemberLive {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<String>,
    pub bot_id: String,
    pub status: LiveState,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BotGroupWaitingMember {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<String>,
    pub bot_id: String,
    pub bot_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar: Option<String>,
    pub session_id: ThreadId,
    pub session_path: String,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BotGroupThread {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub members: Vec<BotGroupMember>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub former_session_ids: Vec<ThreadId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest: Option<BotGroupLatest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub live_status: Option<LiveState>,
    pub created_at: u64,
    pub updated_at: u64,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BotGroupModelOverride {
    pub runtime: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BotGroupRecord {
    pub id: String,
    pub name: String,
    pub slug: String,
    /// Computed dynamically from `$TIECHUI_HOME/bot-groups/<slug>`.
    pub path: PathBuf,
    pub members: Vec<BotGroupMember>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub model_overrides: BTreeMap<String, BotGroupModelOverride>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub former_session_ids: Vec<ThreadId>,
    #[serde(default)]
    pub threads: Vec<BotGroupThread>,
    pub reply_mode: BotGroupReplyMode,
    #[serde(default)]
    pub sidebar_order: i64,
    pub revision: u64,
    #[serde(default)]
    pub event_seq: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest: Option<BotGroupLatest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub live_status: Option<LiveState>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub waiting_members: Vec<BotGroupWaitingMember>,
    #[serde(default)]
    pub member_live: Vec<BotGroupMemberLive>,
    pub created_at: u64,
    pub updated_at: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BotGroupDiskThread {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub members: Vec<BotGroupMember>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub former_session_ids: Vec<ThreadId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest: Option<BotGroupLatest>,
    pub created_at: u64,
    pub updated_at: u64,
}

impl BotGroupDiskThread {
    fn from_thread(thread: &BotGroupThread) -> Self {
        Self {
            id: thread.id.clone(),
            title: thread.title.clone(),
            members: thread.members.clone(),
            former_session_ids: thread.former_session_ids.clone(),
            latest: thread.latest.clone(),
            created_at: thread.created_at,
            updated_at: thread.updated_at,
        }
    }

    fn into_thread(self) -> BotGroupThread {
        BotGroupThread {
            id: self.id,
            title: self.title,
            members: self.members,
            former_session_ids: self.former_session_ids,
            latest: self.latest,
            live_status: None,
            created_at: self.created_at,
            updated_at: self.updated_at,
        }
    }
}

/// On-disk `group.json` schema inside `$TIECHUI_HOME/bot-groups/<slug>/group.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BotGroupDiskRecord {
    pub id: String,
    pub name: String,
    pub slug: String,
    pub members: Vec<BotGroupMember>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub model_overrides: BTreeMap<String, BotGroupModelOverride>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub former_session_ids: Vec<ThreadId>,
    #[serde(default)]
    pub threads: Vec<BotGroupDiskThread>,
    pub reply_mode: BotGroupReplyMode,
    #[serde(default)]
    pub sidebar_order: i64,
    pub revision: u64,
    #[serde(default)]
    pub event_seq: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest: Option<BotGroupLatest>,
    pub created_at: u64,
    pub updated_at: u64,
}

impl BotGroupDiskRecord {
    pub fn from_record(record: &BotGroupRecord) -> Self {
        Self {
            id: record.id.clone(),
            name: record.name.clone(),
            slug: record.slug.clone(),
            members: record.members.clone(),
            model_overrides: record.model_overrides.clone(),
            former_session_ids: record.former_session_ids.clone(),
            threads: record
                .threads
                .iter()
                .map(BotGroupDiskThread::from_thread)
                .collect(),
            reply_mode: record.reply_mode.clone(),
            sidebar_order: record.sidebar_order,
            revision: record.revision,
            event_seq: record.event_seq,
            latest: record.latest.clone(),
            created_at: record.created_at,
            updated_at: record.updated_at,
        }
    }

    pub fn into_record(self, path: PathBuf) -> BotGroupRecord {
        BotGroupRecord {
            id: self.id,
            name: self.name,
            slug: self.slug,
            path,
            members: self.members,
            model_overrides: self.model_overrides,
            former_session_ids: self.former_session_ids,
            threads: self
                .threads
                .into_iter()
                .map(BotGroupDiskThread::into_thread)
                .collect(),
            reply_mode: self.reply_mode,
            sidebar_order: self.sidebar_order,
            revision: self.revision,
            event_seq: self.event_seq,
            latest: self.latest,
            live_status: None,
            waiting_members: Vec::new(),
            member_live: Vec::new(),
            created_at: self.created_at,
            updated_at: self.updated_at,
        }
    }

    pub fn validate(&self, expected_slug: &str) -> Result<(), String> {
        validate_group_id_and_slug(&self.id, &self.slug, expected_slug)?;
        validate_bot_group_name_str(&self.name)?;
        if self.revision == 0 {
            return Err("bot group revision must be positive".into());
        }
        let member_ids = validate_group_members(&self.members, true)?;
        if let BotGroupReplyMode::Bot { bot_id } = &self.reply_mode
            && !member_ids.contains(bot_id.as_str())
        {
            return Err(format!("reply_mode bot {bot_id} is not a group member"));
        }
        validate_group_threads(&self.threads)?;
        Ok(())
    }
}

fn validate_group_id_and_slug(id: &str, slug: &str, expected_slug: &str) -> Result<(), String> {
    if id.trim().is_empty() || id.chars().any(char::is_control) {
        return Err("invalid bot group id".into());
    }
    if slug != expected_slug || !is_valid_bot_group_slug(slug) {
        return Err("bot group slug does not match directory".into());
    }
    Ok(())
}

fn validate_group_members(
    members: &[BotGroupMember],
    enforce_min: bool,
) -> Result<HashSet<&str>, String> {
    if enforce_min && members.len() < BOT_GROUP_MIN_MEMBERS {
        return Err(format!(
            "bot group requires at least {BOT_GROUP_MIN_MEMBERS} members"
        ));
    }
    if members.len() > BOT_GROUP_MAX_MEMBERS {
        return Err(format!(
            "bot group supports at most {BOT_GROUP_MAX_MEMBERS} members"
        ));
    }
    let mut seen = HashSet::with_capacity(members.len());
    for member in members {
        if member.bot_id.trim().is_empty()
            || member.session_id.0.trim().is_empty()
            || member.session_path.trim().is_empty()
        {
            return Err("invalid bot group member entry".into());
        }
        if !seen.insert(member.bot_id.as_str()) {
            return Err(format!("duplicate bot group member {}", member.bot_id));
        }
    }
    Ok(seen)
}

fn validate_group_threads(threads: &[BotGroupDiskThread]) -> Result<(), String> {
    let mut seen = HashSet::with_capacity(threads.len());
    for thread in threads {
        if thread.id.trim().is_empty()
            || thread.id.chars().any(char::is_control)
            || thread.id.contains('/')
            || thread.id.contains('\\')
        {
            return Err("invalid bot group thread id".into());
        }
        if !seen.insert(thread.id.as_str()) {
            return Err(format!("duplicate bot group thread {}", thread.id));
        }
        validate_group_members(&thread.members, false)?;
    }
    Ok(())
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BotGroupAuthor {
    User,
    System,
    Bot {
        bot_id: String,
        bot_name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        avatar: Option<String>,
    },
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum BotGroupTurnStatus {
    Queued,
    Held,
    Running,
    Waiting,
    Completed,
    Silent,
    Interrupted,
    Failed,
}

/// A resolved `@member` or `@all` mention span in a group message or reply,
/// using UTF-16 code unit indices (`start` inclusive, `end` exclusive).
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BotGroupMentionSpan {
    Member {
        start: usize,
        end: usize,
        bot_id: String,
    },
    All {
        start: usize,
        end: usize,
    },
}

/// A resolved `#seq` with UTF-16 offsets, start inclusive and end exclusive.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BotGroupRefSpan {
    pub start: usize,
    pub end: usize,
    pub seq: u64,
}

/// A member turn takes a room sequence number only when it posts a reply.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BotGroupTurn {
    pub operation_id: String,
    pub bot_id: String,
    pub bot_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar: Option<String>,
    pub runtime: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub session_id: ThreadId,
    pub session_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_turn_id: Option<TurnId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub submission_id: Option<SubmissionId>,
    pub status: BotGroupTurnStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub handed_off: Vec<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub revoked: bool,
    #[serde(default)]
    pub snapshot_event_seq: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_event_seq: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frozen_turn: Option<Turn>,
    /// Computed on read/event for `reply` (never persisted to disk).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mention_spans: Vec<BotGroupMentionSpan>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seq: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub refs: Vec<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ref_spans: Vec<BotGroupRefSpan>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub handoff: Option<RuntimeHandoff>,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BotGroupHandoffSource {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mention_offset: Option<usize>,
    pub bot_id: String,
    pub bot_name: String,
    pub target_bot_id: String,
    pub target_bot_name: String,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum BotGroupIntent {
    Ask,
    Handoff,
    Done,
    Blocked,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub enum BotGroupHistoryQuery {
    Seqs { seqs: Vec<u64> },
    AncestorsOf { ancestors_of: u64 },
    Since { since: u64 },
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "scope", rename_all = "snake_case")]
pub enum BotGroupRequestStop {
    Room { through_seq: u64 },
    Member { through_seq: u64 },
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum BotGroupRequestStatus {
    Open,
    Answered,
    Done,
    Blocked,
    Unanswered,
    Canceled,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BotGroupRequestView {
    pub status: BotGroupRequestStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub late: bool,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum BotGroupWorktreeEvent {
    Completed,
    Waiting,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum BotGroupBudgetState {
    Paused,
    Continued,
    Stopped,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BotGroupNotice {
    PeerResults {
        bot_id: String,
        bot_name: String,
        request_ids: Vec<String>,
    },
    Worktree {
        bot_id: String,
        bot_name: String,
        worker_session_id: ThreadId,
        branch: String,
        event: BotGroupWorktreeEvent,
        status: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
    },
    BudgetPaused {
        limit: u32,
        state: BotGroupBudgetState,
    },
}

/// For ask and handoff messages, `to` is the target bot ID.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BotGroupMessage {
    pub id: String,
    pub group_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<String>,
    pub seq: u64,
    #[serde(default)]
    pub event_seq: u64,
    pub author: BotGroupAuthor,
    pub content: Vec<InputContent>,
    pub text: String,
    pub created_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root_message_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root_seq: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handoff_from: Option<BotGroupHandoffSource>,
    pub turns: Vec<BotGroupTurn>,
    /// Computed on read/event for `text` (never persisted to disk).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mention_spans: Vec<BotGroupMentionSpan>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub refs: Vec<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub intent: Option<BotGroupIntent>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ref_spans: Vec<BotGroupRefSpan>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_view: Option<BotGroupRequestView>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_stop: Option<BotGroupRequestStop>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub worktree_session_ids: Vec<ThreadId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notice: Option<BotGroupNotice>,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "typescript", ts(type = "Record<string, never>"))]
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct BotGroupListParams {}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BotGroupCreateParams {
    pub name: String,
    pub member_bot_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_mode: Option<BotGroupReplyMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sidebar_order: Option<i64>,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BotGroupReadParams {
    pub group_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before_seq: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BotGroupReadResult {
    pub group: BotGroupRecord,
    pub messages: Vec<BotGroupMessage>,
    pub has_earlier: bool,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BotGroupUpdateParams {
    pub group_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub member_bot_ids: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_mode: Option<BotGroupReplyMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sidebar_order: Option<i64>,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BotGroupSetModelParams {
    pub group_id: String,
    pub bot_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BotGroupCreateThreadParams {
    pub group_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BotGroupCreateThreadResult {
    pub group: BotGroupRecord,
    pub thread: BotGroupThread,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BotGroupDeleteThreadParams {
    pub group_id: String,
    pub thread_id: String,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BotGroupRenameThreadParams {
    pub group_id: String,
    pub thread_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BotGroupPreviewAudienceParams {
    pub group_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<String>,
    pub text: String,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum BotGroupAudienceStatus {
    Ok,
    Invalid,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum BotGroupAudienceSource {
    Mention,
    ReplyMode,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum BotGroupInvalidMentionReason {
    Unknown,
    Ambiguous,
}

/// The range in the draft is half-open and measured in UTF-16 code units.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BotGroupInvalidMention {
    pub start: usize,
    pub end: usize,
    pub text: String,
    pub reason: BotGroupInvalidMentionReason,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BotGroupAudiencePreview {
    pub status: BotGroupAudienceStatus,
    pub source: BotGroupAudienceSource,
    pub everyone: bool,
    pub targets: Vec<String>,
    pub wake: Vec<String>,
    pub paused: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub invalid: Vec<BotGroupInvalidMention>,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BotGroupSendParams {
    pub group_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_wake: Option<Vec<String>>,
    pub content: Vec<InputContent>,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BotGroupSendResult {
    pub group: BotGroupRecord,
    pub message: BotGroupMessage,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BotGroupStopParams {
    pub group_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot_id: Option<String>,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BotGroupContinueParams {
    pub group_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<String>,
    pub root_message_id: String,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BotGroupContinueResult {
    pub group: BotGroupRecord,
    pub resumed: u32,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BotGroupRetryTurnParams {
    pub group_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<String>,
    pub operation_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BotGroupRetryTurnResult {
    pub group: BotGroupRecord,
    pub message: BotGroupMessage,
    pub turn: BotGroupTurn,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BotGroupDeleteParams {
    pub group_id: String,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BotGroupDeleteResult {
    pub group_id: String,
    pub path: PathBuf,
}

/// The `bots/groups_changed` notification.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BotGroupsChanged {
    pub groups: Vec<BotGroupRecord>,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BotGroupEventKind {
    MessageUpserted {
        group: Box<BotGroupRecord>,
        message: Box<BotGroupMessage>,
    },
    GroupUpdated {
        group: Box<BotGroupRecord>,
    },
    GroupDeleted {
        group_id: String,
    },
}

/// The `bots/group_event` notification.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BotGroupEvent {
    pub group_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<String>,
    pub event: BotGroupEventKind,
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::path::PathBuf;

    use serde_json::json;

    use super::*;

    fn sample_member(bot_id: &str, sess: &str) -> BotGroupMember {
        BotGroupMember {
            bot_id: bot_id.into(),
            session_id: ThreadId(sess.into()),
            session_path: format!("/tmp/sessions/{sess}.jsonl"),
            stopped_through_seq: 0,
            cursor_event_seq: 0,
        }
    }

    fn sample_record() -> BotGroupRecord {
        BotGroupRecord {
            id: "bg-1".into(),
            name: "核心架构群".into(),
            slug: "core-arch".into(),
            path: PathBuf::from("/tmp/bot-groups/core-arch"),
            members: vec![sample_member("b-1", "s-1"), sample_member("b-2", "s-2")],
            model_overrides: BTreeMap::new(),
            former_session_ids: vec![],
            threads: vec![BotGroupThread {
                id: "gt-1".into(),
                title: Some("排查泄漏".into()),
                members: vec![sample_member("b-1", "s-3"), sample_member("b-2", "s-4")],
                former_session_ids: vec![],
                latest: None,
                live_status: Some(LiveState::Running),
                created_at: 100,
                updated_at: 120,
            }],
            reply_mode: BotGroupReplyMode::Bot {
                bot_id: "b-1".into(),
            },
            sidebar_order: 2,
            revision: 1,
            event_seq: 3,
            latest: Some(BotGroupLatest {
                author_name: Some("架构师".into()),
                text: "已确认方案".into(),
                at: 130,
            }),
            live_status: Some(LiveState::Waiting),
            waiting_members: vec![BotGroupWaitingMember {
                thread_id: None,
                bot_id: "b-1".into(),
                bot_name: "架构师".into(),
                avatar: Some("mascot:owl".into()),
                session_id: ThreadId("s-1".into()),
                session_path: "/tmp/sessions/s-1.jsonl".into(),
            }],
            member_live: vec![BotGroupMemberLive {
                thread_id: None,
                bot_id: "b-1".into(),
                status: LiveState::Waiting,
            }],
            created_at: 100,
            updated_at: 130,
        }
    }

    #[test]
    fn reply_mode_serde_roundtrip() {
        for (mode, expected) in [
            (
                BotGroupReplyMode::Bot {
                    bot_id: "b-1".into(),
                },
                json!({ "kind": "bot", "bot_id": "b-1" }),
            ),
            (BotGroupReplyMode::All, json!({ "kind": "all" })),
            (BotGroupReplyMode::Mentions, json!({ "kind": "mentions" })),
        ] {
            let val = serde_json::to_value(&mode).unwrap();
            assert_eq!(val, expected);
            let parsed: BotGroupReplyMode = serde_json::from_value(val).unwrap();
            assert_eq!(parsed, mode);
        }
    }

    #[test]
    fn disk_record_validates_bounds_uniqueness_and_moderator() {
        let rec = sample_record();
        let disk = BotGroupDiskRecord::from_record(&rec);
        disk.validate("core-arch").unwrap();

        let restored = disk.clone().into_record(rec.path.clone());
        assert_eq!(restored.id, rec.id);
        assert_eq!(restored.live_status, None);
        assert!(restored.waiting_members.is_empty());
        assert!(restored.member_live.is_empty());

        assert!(disk.validate("wrong-slug").is_err());

        let mut too_few = disk.clone();
        too_few.members.pop();
        assert!(too_few.validate("core-arch").is_err());

        let mut dup = disk.clone();
        dup.members.push(sample_member("b-1", "s-9"));
        assert!(dup.validate("core-arch").is_err());

        let mut bad_mod = disk.clone();
        bad_mod.reply_mode = BotGroupReplyMode::Bot {
            bot_id: "b-missing".into(),
        };
        assert!(bad_mod.validate("core-arch").is_err());

        let mut too_many = disk;
        too_many.members = (0..17)
            .map(|idx| sample_member(&format!("b-{idx}"), &format!("s-{idx}")))
            .collect();
        assert!(too_many.validate("core-arch").is_err());
    }

    #[test]
    fn group_message_and_event_serde_roundtrip() {
        let rec = sample_record();
        let msg = BotGroupMessage {
            id: "gm-1".into(),
            group_id: rec.id.clone(),
            thread_id: None,
            seq: 2,
            event_seq: 4,
            author: BotGroupAuthor::Bot {
                bot_id: "b-2".into(),
                bot_name: "审计员".into(),
                avatar: Some("mascot:fox".into()),
            },
            content: vec![InputContent::Text {
                text: "审计员 点名 架构师".into(),
            }],
            text: "审计员 点名 架构师".into(),
            refs: vec![1],
            intent: None,
            to: None,
            ref_spans: vec![],
            request_view: None,
            created_at: 200,
            root_message_id: Some("gm-0".into()),
            root_seq: Some(1),
            request_stop: None,
            worktree_session_ids: vec![],
            notice: None,
            handoff_from: Some(BotGroupHandoffSource {
                mention_offset: None,
                bot_id: "b-2".into(),
                bot_name: "审计员".into(),
                target_bot_id: "b-1".into(),
                target_bot_name: "架构师".into(),
            }),
            turns: vec![BotGroupTurn {
                operation_id: "op-1".into(),
                bot_id: "b-1".into(),
                bot_name: "架构师".into(),
                avatar: Some("mascot:owl".into()),
                runtime: "chui".into(),
                model: Some("local/mock-model".into()),
                session_id: ThreadId("s-1".into()),
                session_path: "/tmp/sessions/s-1.jsonl".into(),
                session_turn_id: Some(TurnId("t-1".into())),
                submission_id: Some(SubmissionId("sub-1".into())),
                status: BotGroupTurnStatus::Silent,
                seq: None,
                refs: vec![],
                ref_spans: vec![],
                reply: None,
                error: None,
                handed_off: vec![],
                revoked: false,
                snapshot_event_seq: 3,
                completed_event_seq: Some(5),
                completed_at: Some(250),
                frozen_turn: None,
                mention_spans: vec![],
                handoff: None,
            }],
            mention_spans: vec![],
        };

        let evt = BotGroupEvent {
            group_id: rec.id.clone(),
            thread_id: None,
            event: BotGroupEventKind::MessageUpserted {
                group: Box::new(rec.clone()),
                message: Box::new(msg.clone()),
            },
        };
        let encoded = serde_json::to_string(&evt).unwrap();
        assert!(!encoded.contains("mention_spans"));
        assert!(encoded.contains("\"completed_at\":250"));
        let decoded: BotGroupEvent = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, evt);

        let mut without_completed_at = serde_json::to_value(&msg.turns[0]).unwrap();
        without_completed_at
            .as_object_mut()
            .unwrap()
            .remove("completed_at");
        let parsed_legacy: BotGroupTurn = serde_json::from_value(without_completed_at).unwrap();
        assert_eq!(parsed_legacy.completed_at, None);

        let retry_params = BotGroupRetryTurnParams {
            group_id: rec.id.clone(),
            thread_id: Some("gt-1".into()),
            operation_id: "op-1".into(),
            runtime: Some("fake".into()),
            model: Some("fake-small".into()),
        };
        let encoded_params = serde_json::to_string(&retry_params).unwrap();
        let decoded_params: BotGroupRetryTurnParams =
            serde_json::from_str(&encoded_params).unwrap();
        assert_eq!(decoded_params, retry_params);

        let retry_result = BotGroupRetryTurnResult {
            group: rec,
            message: msg.clone(),
            turn: msg.turns[0].clone(),
        };
        let encoded_result = serde_json::to_string(&retry_result).unwrap();
        let decoded_result: BotGroupRetryTurnResult =
            serde_json::from_str(&encoded_result).unwrap();
        assert_eq!(decoded_result, retry_result);

        let mut with_spans = msg;
        with_spans.mention_spans = vec![
            BotGroupMentionSpan::Member {
                start: 0,
                end: 4,
                bot_id: "b-1".into(),
            },
            BotGroupMentionSpan::All { start: 5, end: 9 },
        ];
        let span_val = serde_json::to_value(&with_spans.mention_spans).unwrap();
        assert_eq!(
            span_val,
            json!([
                { "kind": "member", "start": 0, "end": 4, "bot_id": "b-1" },
                { "kind": "all", "start": 5, "end": 9 }
            ])
        );
        let parsed_spans: Vec<BotGroupMentionSpan> = serde_json::from_value(span_val).unwrap();
        assert_eq!(parsed_spans, with_spans.mention_spans);

        let mut legacy_with_item_event = serde_json::to_value(&with_spans).unwrap();
        legacy_with_item_event.as_object_mut().unwrap().insert(
            "item_event".into(),
            json!({ "bot_id": "b-1", "item_id": "i-1", "number": 1, "kind": "comment" }),
        );
        let parsed_legacy_msg: BotGroupMessage =
            serde_json::from_value(legacy_with_item_event).unwrap();
        assert_eq!(parsed_legacy_msg.id, with_spans.id);
    }
}
