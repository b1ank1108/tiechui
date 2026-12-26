//! Contracts for Bot project sync and managed worktree ownership handoff.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::ThreadId;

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
mod tests {
    use serde_json::json;

    use super::*;
    use crate::app::SessionWorktree;
    use crate::workspace::{PostCreateResult, WorktreeEntry};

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
        let encoded = serde_json::to_value(&owned_entry).unwrap();
        assert_eq!(encoded["owner_bot_id"], "release-bot");
        assert_eq!(encoded["coordinator_session_id"], "sess-coord-1");
        let decoded: WorktreeEntry = serde_json::from_value(encoded).unwrap();
        assert_eq!(decoded, owned_entry);

        let adopt: BotWorktreeAdoptParams = serde_json::from_value(json!({
            "path": owned_entry.path,
            "bot_id": "release-bot",
        }))
        .unwrap();
        assert!(adopt.notify);
        let adopt_res = BotWorktreeAdoptResult {
            path: adopt.path,
            bot_id: adopt.bot_id,
            coordinator_session_id: Some(ThreadId("sess-coord-1".into())),
            adopted: true,
            notified: true,
        };
        let encoded_adopt = serde_json::to_value(&adopt_res).unwrap();
        let decoded_adopt: BotWorktreeAdoptResult = serde_json::from_value(encoded_adopt).unwrap();
        assert_eq!(decoded_adopt, adopt_res);
    }
}
