//! Contracts for Bot cross-project managed worktree dispatch, lifecycle control, and ownership.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::workspace::WorktreeEntry;
use crate::{
    ApprovalDecision, ApprovalId, RuntimeOptions, SubmissionId, ThinkingLevel, ThreadId, TurnId,
};

/// An open Git project on the same execution host synced from the desktop client.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BotProjectEntry {
    pub id: String,
    pub name: String,
    pub path: String,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BotSyncProjectsParams {
    #[serde(default)]
    pub projects: Vec<BotProjectEntry>,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BotSyncProjectsResult {
    pub projects: Vec<BotProjectEntry>,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BotWorktreeStartParams {
    /// Same-host registered Git project name, id, or absolute path.
    pub project: String,
    pub prompt: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub base_branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub runtime: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub thinking: Option<ThinkingLevel>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub runtime_options: Option<RuntimeOptions>,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BotWorktreeStartResult {
    pub session_id: ThreadId,
    pub project_name: String,
    pub worktree: WorktreeEntry,
    pub runtime: String,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct BotWorktreeListParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub bot_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub project: Option<String>,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BotWorktreeItem {
    pub worktree: WorktreeEntry,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub project_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub session_id: Option<ThreadId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub runtime: Option<String>,
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub pending_approval_id: Option<ApprovalId>,
    pub modified: u64,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BotWorktreeListResult {
    pub worktrees: Vec<BotWorktreeItem>,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BotWorktreeSendParams {
    /// Worktree session id, worktree name, or worktree path.
    pub target: String,
    pub message: String,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BotWorktreeSendResult {
    pub session_id: ThreadId,
    pub worktree_path: String,
    pub delivery: String,
    pub submission_id: SubmissionId,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BotWorktreeStopParams {
    /// Worktree session id, worktree name, or worktree path.
    pub target: String,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BotWorktreeStopResult {
    pub session_id: ThreadId,
    pub turn_id: TurnId,
    pub submission_id: SubmissionId,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BotWorktreeApproveParams {
    /// Worktree session id, worktree name, or worktree path.
    pub target: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub approval_id: Option<ApprovalId>,
    pub decision: ApprovalDecision,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BotWorktreeApproveResult {
    pub session_id: ThreadId,
    pub approval_id: ApprovalId,
    pub submission_id: SubmissionId,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BotWorktreeReleaseParams {
    pub path: String,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BotWorktreeReleaseResult {
    pub path: String,
    pub released: bool,
}

fn default_true() -> bool {
    true
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BotWorktreeAdoptParams {
    pub path: String,
    pub bot_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub goal: Option<String>,
    #[serde(default = "default_true")]
    #[cfg_attr(feature = "typescript", ts(optional, as = "Option<bool>"))]
    pub notify: bool,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BotWorktreeAdoptResult {
    pub path: String,
    pub bot_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub coordinator_session_id: Option<ThreadId>,
    pub adopted: bool,
    pub notified: bool,
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::app::SessionWorktree;
    use crate::workspace::PostCreateResult;

    #[test]
    fn bot_worktree_contracts_round_trip_and_omit_absent_owner_fields() {
        let legacy_wt: SessionWorktree = serde_json::from_value(json!({
            "path": "/repo/.tiechui/worktrees/20261127-abcd1234",
            "name": "20261127-abcd1234",
            "branch": "tiechui/20261127-abcd1234",
            "base_branch": "main",
        }))
        .unwrap();
        assert_eq!(legacy_wt.owner_bot_id, None);
        assert_eq!(legacy_wt.coordinator_session_id, None);
        let reencoded = serde_json::to_value(&legacy_wt).unwrap();
        assert!(reencoded.get("owner_bot_id").is_none());
        assert!(reencoded.get("coordinator_session_id").is_none());

        let owned_entry = WorktreeEntry {
            name: "20261127-abcd1234".into(),
            path: "/repo/.tiechui/worktrees/20261127-abcd1234".into(),
            project_root: "/repo".into(),
            branch: "tiechui/20261127-abcd1234".into(),
            base_branch: "main".into(),
            dirty: false,
            created_at: 1_700_000_000_000,
            post_create: PostCreateResult::default(),
            owner_bot_id: Some("release-bot".into()),
            coordinator_session_id: Some(ThreadId("sess-coord-1".into())),
        };
        let start = BotWorktreeStartResult {
            session_id: ThreadId("sess-worker-1".into()),
            project_name: "sample-repo".into(),
            worktree: owned_entry,
            runtime: "chui".into(),
        };
        let encoded = serde_json::to_value(&start).unwrap();
        assert_eq!(encoded["worktree"]["owner_bot_id"], "release-bot");
        assert_eq!(
            encoded["worktree"]["coordinator_session_id"],
            "sess-coord-1"
        );
        let decoded: BotWorktreeStartResult = serde_json::from_value(encoded).unwrap();
        assert_eq!(decoded, start);
    }
}
