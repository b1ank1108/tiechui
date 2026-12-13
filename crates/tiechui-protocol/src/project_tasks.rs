use std::collections::{BTreeMap, HashSet};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::ThreadId;

pub const PROJECT_TASK_TITLE_MAX_CHARS: usize = 200;
pub const PROJECT_TASK_DESCRIPTION_MAX_CHARS: usize = 20_000;
pub const PROJECT_TASK_LABELS_MAX_COUNT: usize = 20;
pub const PROJECT_TASK_LABEL_MAX_CHARS: usize = 40;
pub const PROJECT_TASK_STEPS_MAX_COUNT: usize = 50;
pub const PROJECT_TASK_STEP_TITLE_MAX_CHARS: usize = 200;
pub const PROJECT_TASK_STEP_ID_MAX_CHARS: usize = 100;
pub const TASK_SCOPE_ID_MAX_CHARS: usize = 200;

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TaskScope {
    Project { project_path: String },
    Bot { bot_id: String },
    BotGroup { group_id: String },
}

impl TaskScope {
    pub fn project_path(&self) -> Option<&str> {
        match self {
            Self::Project { project_path } => Some(project_path.as_str()),
            Self::Bot { .. } | Self::BotGroup { .. } => None,
        }
    }

    pub fn is_bot_related(&self) -> bool {
        matches!(self, Self::Bot { .. } | Self::BotGroup { .. })
    }

    pub fn sort_key(&self) -> (u8, &str) {
        match self {
            Self::Project { project_path } => (0, project_path.as_str()),
            Self::Bot { bot_id } => (1, bot_id.as_str()),
            Self::BotGroup { group_id } => (2, group_id.as_str()),
        }
    }
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
pub struct TaskGroupOrigin {
    pub group_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub thread_id: Option<String>,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ProjectTaskStatus {
    #[default]
    Todo,
    InProgress,
    InReview,
    Done,
    Canceled,
}

impl ProjectTaskStatus {
    pub const ALL: [Self; 5] = [
        Self::Todo,
        Self::InProgress,
        Self::InReview,
        Self::Done,
        Self::Canceled,
    ];

    pub fn is_open(self) -> bool {
        matches!(self, Self::Todo | Self::InProgress | Self::InReview)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Todo => "todo",
            Self::InProgress => "in_progress",
            Self::InReview => "in_review",
            Self::Done => "done",
            Self::Canceled => "canceled",
        }
    }

    pub fn sort_rank(self) -> u8 {
        match self {
            Self::Todo => 0,
            Self::InProgress => 1,
            Self::InReview => 2,
            Self::Done => 3,
            Self::Canceled => 4,
        }
    }
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ProjectTaskPriority {
    #[default]
    None,
    Low,
    Medium,
    High,
    Urgent,
}

impl ProjectTaskPriority {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Urgent => "urgent",
        }
    }
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ProjectTaskSource {
    #[default]
    Local,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ProjectTaskExternalRef {
    pub provider: String,
    pub external_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub url: Option<String>,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ProjectTaskCreator {
    #[default]
    User,
    Agent {
        session_id: ThreadId,
        runtime: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "typescript", ts(optional))]
        bot_id: Option<String>,
    },
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ProjectTaskStep {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub done: bool,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ProjectTaskStepInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub id: Option<String>,
    pub title: String,
    #[serde(default)]
    #[cfg_attr(feature = "typescript", ts(optional, as = "Option<bool>"))]
    pub done: bool,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ProjectTaskLinkedSession {
    pub session_id: ThreadId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub worktree_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub branch: Option<String>,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ProjectTask {
    pub id: String,
    pub number: u64,
    pub scope: TaskScope,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub project_path: Option<String>,
    pub order: u64,
    pub title: String,
    #[serde(default)]
    pub description: String,
    pub status: ProjectTaskStatus,
    pub priority: ProjectTaskPriority,
    #[serde(default)]
    pub labels: Vec<String>,
    #[serde(default)]
    pub steps: Vec<ProjectTaskStep>,
    #[serde(default)]
    pub linked_sessions: Vec<ProjectTaskLinkedSession>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub group_origin: Option<TaskGroupOrigin>,
    #[serde(default)]
    pub created_by: ProjectTaskCreator,
    #[serde(default)]
    pub source: ProjectTaskSource,
    #[serde(default)]
    pub external_ref: Option<ProjectTaskExternalRef>,
    pub created_at: u64,
    pub updated_at: u64,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct ProjectTaskListParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub scope: Option<TaskScope>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub scopes: Option<Vec<TaskScope>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub project_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub project_paths: Option<Vec<String>>,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ProjectTaskGetParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub scope: Option<TaskScope>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub project_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub task_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub number: Option<u64>,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ProjectTaskCreateParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub scope: Option<TaskScope>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub project_path: Option<String>,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub status: Option<ProjectTaskStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub priority: Option<ProjectTaskPriority>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub labels: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub steps: Option<Vec<ProjectTaskStepInput>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub created_by: Option<ProjectTaskCreator>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub linked_sessions: Option<Vec<ProjectTaskLinkedSession>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub group_origin: Option<TaskGroupOrigin>,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ProjectTaskUpdateParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub scope: Option<TaskScope>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub project_path: Option<String>,
    pub task_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub status: Option<ProjectTaskStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub priority: Option<ProjectTaskPriority>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub labels: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub steps: Option<Vec<ProjectTaskStepInput>>,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ProjectTaskReorderParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub scope: Option<TaskScope>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub project_path: Option<String>,
    pub status: ProjectTaskStatus,
    pub task_ids: Vec<String>,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ProjectTaskDeleteParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub scope: Option<TaskScope>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub project_path: Option<String>,
    pub task_id: String,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ProjectTaskDeleteResult {
    pub scope: TaskScope,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub project_path: Option<String>,
    pub task_id: String,
    pub number: u64,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ProjectTaskLinkSessionParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub scope: Option<TaskScope>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub project_path: Option<String>,
    pub task_id: String,
    pub session_id: ThreadId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub worktree_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub branch: Option<String>,
    #[serde(default)]
    #[cfg_attr(feature = "typescript", ts(optional, as = "Option<bool>"))]
    pub advance_to_in_progress: bool,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ProjectTaskUnlinkSessionParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub scope: Option<TaskScope>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub project_path: Option<String>,
    pub task_id: String,
    pub session_id: ThreadId,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct ProjectTaskResolvePathsParams {
    pub project_paths: Vec<String>,
}

/// The `tasks/resolve_paths` result: maps each input path to its canonical project root.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ProjectTaskResolvePathsResult {
    pub resolved: BTreeMap<String, String>,
}

/// The `tasks/changed` notification.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ProjectTasksChanged {
    pub scope: TaskScope,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub project_path: Option<String>,
    pub tasks: Vec<ProjectTask>,
}

pub fn validate_project_task_title(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("任务标题不能为空".into());
    }
    let count = trimmed.chars().count();
    if count > PROJECT_TASK_TITLE_MAX_CHARS {
        return Err(format!(
            "任务标题长度为 {count} 字符，超出上限 {PROJECT_TASK_TITLE_MAX_CHARS} 字符"
        ));
    }
    Ok(trimmed.to_owned())
}

pub fn validate_project_task_description(raw: &str) -> Result<String, String> {
    let count = raw.chars().count();
    if count > PROJECT_TASK_DESCRIPTION_MAX_CHARS {
        return Err(format!(
            "任务说明长度为 {count} 字符，超出上限 {PROJECT_TASK_DESCRIPTION_MAX_CHARS} 字符"
        ));
    }
    Ok(raw.to_owned())
}

pub fn validate_project_task_labels(raw: &[String]) -> Result<Vec<String>, String> {
    if raw.len() > PROJECT_TASK_LABELS_MAX_COUNT {
        return Err(format!(
            "任务标签数量为 {} 个，超出上限 {PROJECT_TASK_LABELS_MAX_COUNT} 个",
            raw.len()
        ));
    }
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(raw.len());
    for entry in raw {
        let trimmed = entry.trim();
        if trimmed.is_empty() {
            return Err("任务标签不能为空".into());
        }
        let count = trimmed.chars().count();
        if count > PROJECT_TASK_LABEL_MAX_CHARS {
            return Err(format!(
                "任务标签「{trimmed}」长度为 {count} 字符，超出上限 {PROJECT_TASK_LABEL_MAX_CHARS} 字符"
            ));
        }
        if seen.insert(trimmed.to_owned()) {
            out.push(trimmed.to_owned());
        }
    }
    Ok(out)
}

pub fn validate_project_task_step_inputs(
    raw: &[ProjectTaskStepInput],
) -> Result<Vec<ProjectTaskStepInput>, String> {
    if raw.len() > PROJECT_TASK_STEPS_MAX_COUNT {
        return Err(format!(
            "子步骤数量为 {} 项，超出上限 {PROJECT_TASK_STEPS_MAX_COUNT} 项",
            raw.len()
        ));
    }
    let mut seen_ids = HashSet::new();
    let mut out = Vec::with_capacity(raw.len());
    for entry in raw {
        let title = entry.title.trim();
        if title.is_empty() {
            return Err("子步骤标题不能为空".into());
        }
        let count = title.chars().count();
        if count > PROJECT_TASK_STEP_TITLE_MAX_CHARS {
            return Err(format!(
                "子步骤标题长度为 {count} 字符，超出上限 {PROJECT_TASK_STEP_TITLE_MAX_CHARS} 字符"
            ));
        }
        let id = match entry.id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(explicit) => {
                let id_len = explicit.chars().count();
                if id_len > PROJECT_TASK_STEP_ID_MAX_CHARS {
                    return Err(format!(
                        "子步骤 ID 长度为 {id_len} 字符，超出上限 {PROJECT_TASK_STEP_ID_MAX_CHARS} 字符"
                    ));
                }
                if !seen_ids.insert(explicit.to_owned()) {
                    return Err(format!("子步骤 ID「{explicit}」重复"));
                }
                Some(explicit.to_owned())
            }
            None => None,
        };
        out.push(ProjectTaskStepInput {
            id,
            title: title.to_owned(),
            done: entry.done,
        });
    }
    Ok(out)
}

fn validate_scope_id(raw: &str, label: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(format!("{label} 不能为空"));
    }
    let count = trimmed.chars().count();
    if count > TASK_SCOPE_ID_MAX_CHARS {
        return Err(format!(
            "{label} 长度为 {count} 字符，超出上限 {TASK_SCOPE_ID_MAX_CHARS} 字符"
        ));
    }
    Ok(trimmed.to_owned())
}

pub fn validate_task_scope(raw: &TaskScope) -> Result<TaskScope, String> {
    match raw {
        TaskScope::Project { project_path } => {
            let trimmed = project_path.trim();
            if trimmed.is_empty() {
                return Err("project_path 不能为空".into());
            }
            Ok(TaskScope::Project {
                project_path: trimmed.to_owned(),
            })
        }
        TaskScope::Bot { bot_id } => Ok(TaskScope::Bot {
            bot_id: validate_scope_id(bot_id, "bot_id")?,
        }),
        TaskScope::BotGroup { group_id } => Ok(TaskScope::BotGroup {
            group_id: validate_scope_id(group_id, "group_id")?,
        }),
    }
}

pub fn validate_task_group_origin(raw: &TaskGroupOrigin) -> Result<TaskGroupOrigin, String> {
    let group_id = validate_scope_id(&raw.group_id, "群来源 group_id")?;
    let thread_id = match &raw.thread_id {
        Some(tid) => Some(validate_scope_id(tid, "群来源 thread_id")?),
        None => None,
    };
    Ok(TaskGroupOrigin {
        group_id,
        thread_id,
    })
}

pub fn validate_project_task_creator(
    raw: &ProjectTaskCreator,
) -> Result<ProjectTaskCreator, String> {
    match raw {
        ProjectTaskCreator::User => Ok(ProjectTaskCreator::User),
        ProjectTaskCreator::Agent {
            session_id,
            runtime,
            bot_id,
        } => {
            let sid = session_id.0.trim();
            if sid.is_empty() {
                return Err("Agent 创建来源缺少有效的 session_id".into());
            }
            let rt = runtime.trim();
            if rt.is_empty() {
                return Err("Agent 创建来源缺少有效的 runtime".into());
            }
            let bot_id = match bot_id {
                Some(raw_bot_id) => Some(validate_scope_id(raw_bot_id, "Agent 创建来源 bot_id")?),
                None => None,
            };
            Ok(ProjectTaskCreator::Agent {
                session_id: ThreadId(sid.to_owned()),
                runtime: rt.to_owned(),
                bot_id,
            })
        }
    }
}

pub fn validate_project_task_linked_session(
    raw: &ProjectTaskLinkedSession,
) -> Result<ProjectTaskLinkedSession, String> {
    let sid = raw.session_id.0.trim();
    if sid.is_empty() {
        return Err("关联会话的 session_id 不能为空".into());
    }
    let worktree_path = raw
        .worktree_path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let branch = raw
        .branch
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    Ok(ProjectTaskLinkedSession {
        session_id: ThreadId(sid.to_owned()),
        worktree_path,
        branch,
    })
}

pub fn validate_project_task_linked_sessions(
    raw: &[ProjectTaskLinkedSession],
) -> Result<Vec<ProjectTaskLinkedSession>, String> {
    let mut out: Vec<ProjectTaskLinkedSession> = Vec::with_capacity(raw.len());
    for entry in raw {
        let cleaned = validate_project_task_linked_session(entry)?;
        if let Some(existing) = out
            .iter_mut()
            .find(|item| item.session_id == cleaned.session_id)
        {
            if cleaned.worktree_path.is_some() {
                existing.worktree_path = cleaned.worktree_path;
            }
            if cleaned.branch.is_some() {
                existing.branch = cleaned.branch;
            }
        } else {
            out.push(cleaned);
        }
    }
    Ok(out)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn project_task_enums_and_creator_serialize_with_exact_wire_names() {
        assert_eq!(
            serde_json::to_value(ProjectTaskStatus::ALL).unwrap(),
            json!(["todo", "in_progress", "in_review", "done", "canceled"])
        );
        assert!(ProjectTaskStatus::Todo.is_open());
        assert!(ProjectTaskStatus::InProgress.is_open());
        assert!(ProjectTaskStatus::InReview.is_open());
        assert!(!ProjectTaskStatus::Done.is_open());
        assert!(!ProjectTaskStatus::Canceled.is_open());

        let priorities = [
            ProjectTaskPriority::None,
            ProjectTaskPriority::Low,
            ProjectTaskPriority::Medium,
            ProjectTaskPriority::High,
            ProjectTaskPriority::Urgent,
        ];
        assert_eq!(
            serde_json::to_value(priorities).unwrap(),
            json!(["none", "low", "medium", "high", "urgent"])
        );

        assert_eq!(
            serde_json::to_value(ProjectTaskSource::Local).unwrap(),
            json!("local")
        );
        assert_eq!(
            serde_json::to_value(ProjectTaskCreator::User).unwrap(),
            json!({ "kind": "user" })
        );
        assert_eq!(
            serde_json::to_value(ProjectTaskCreator::Agent {
                session_id: ThreadId("sess-1".into()),
                runtime: "chui".into(),
                bot_id: None,
            })
            .unwrap(),
            json!({ "kind": "agent", "session_id": "sess-1", "runtime": "chui" })
        );
        assert_eq!(
            serde_json::to_value(ProjectTaskCreator::Agent {
                session_id: ThreadId("sess-2".into()),
                runtime: "chui".into(),
                bot_id: Some("bot-1".into()),
            })
            .unwrap(),
            json!({ "kind": "agent", "session_id": "sess-2", "runtime": "chui", "bot_id": "bot-1" })
        );
        assert_eq!(
            serde_json::to_value(TaskScope::Project {
                project_path: "/repo/a".into(),
            })
            .unwrap(),
            json!({ "kind": "project", "project_path": "/repo/a" })
        );
        assert_eq!(
            serde_json::to_value(TaskScope::Bot {
                bot_id: "bot-1".into(),
            })
            .unwrap(),
            json!({ "kind": "bot", "bot_id": "bot-1" })
        );
        assert_eq!(
            serde_json::to_value(TaskScope::BotGroup {
                group_id: "bg-1".into(),
            })
            .unwrap(),
            json!({ "kind": "bot_group", "group_id": "bg-1" })
        );
        assert_eq!(
            serde_json::to_value(TaskGroupOrigin {
                group_id: "bg-1".into(),
                thread_id: None,
            })
            .unwrap(),
            json!({ "group_id": "bg-1" })
        );
        assert_eq!(
            serde_json::to_value(TaskGroupOrigin {
                group_id: "bg-1".into(),
                thread_id: Some("gt-1".into()),
            })
            .unwrap(),
            json!({ "group_id": "bg-1", "thread_id": "gt-1" })
        );
    }

    #[test]
    fn project_task_validators_reject_invalid_and_overlong_fields_without_truncating() {
        assert!(validate_project_task_title("   ").is_err());
        let exact_title = "任".repeat(PROJECT_TASK_TITLE_MAX_CHARS);
        assert_eq!(
            validate_project_task_title(&exact_title).unwrap(),
            exact_title
        );
        let long_title = "任".repeat(PROJECT_TASK_TITLE_MAX_CHARS + 1);
        assert!(validate_project_task_title(&long_title).is_err());

        let exact_desc = "说".repeat(PROJECT_TASK_DESCRIPTION_MAX_CHARS);
        assert_eq!(
            validate_project_task_description(&exact_desc).unwrap(),
            exact_desc
        );
        let long_desc = "说".repeat(PROJECT_TASK_DESCRIPTION_MAX_CHARS + 1);
        assert!(validate_project_task_description(&long_desc).is_err());

        let too_many_labels: Vec<String> = (0..=PROJECT_TASK_LABELS_MAX_COUNT)
            .map(|i| format!("tag-{i}"))
            .collect();
        assert!(validate_project_task_labels(&too_many_labels).is_err());
        assert!(validate_project_task_labels(&["  ".into()]).is_err());
        assert!(
            validate_project_task_labels(&["标".repeat(PROJECT_TASK_LABEL_MAX_CHARS + 1)]).is_err()
        );
        let deduped =
            validate_project_task_labels(&[" bug ".into(), "ui".into(), "bug".into()]).unwrap();
        assert_eq!(deduped, vec!["bug", "ui"]);

        let too_many_steps: Vec<ProjectTaskStepInput> = (0..=PROJECT_TASK_STEPS_MAX_COUNT)
            .map(|i| ProjectTaskStepInput {
                id: None,
                title: format!("step {i}"),
                done: false,
            })
            .collect();
        assert!(validate_project_task_step_inputs(&too_many_steps).is_err());
        assert!(
            validate_project_task_step_inputs(&[ProjectTaskStepInput {
                id: None,
                title: "  ".into(),
                done: false,
            }])
            .is_err()
        );
        assert!(
            validate_project_task_step_inputs(&[ProjectTaskStepInput {
                id: None,
                title: "步".repeat(PROJECT_TASK_STEP_TITLE_MAX_CHARS + 1),
                done: false,
            }])
            .is_err()
        );
        assert!(
            validate_project_task_step_inputs(&[
                ProjectTaskStepInput {
                    id: Some("dup".into()),
                    title: "one".into(),
                    done: false,
                },
                ProjectTaskStepInput {
                    id: Some("dup".into()),
                    title: "two".into(),
                    done: true,
                },
            ])
            .is_err()
        );

        assert!(
            validate_project_task_creator(&ProjectTaskCreator::Agent {
                session_id: ThreadId("  ".into()),
                runtime: "chui".into(),
                bot_id: None,
            })
            .is_err()
        );
        assert!(
            validate_project_task_creator(&ProjectTaskCreator::Agent {
                session_id: ThreadId("s1".into()),
                runtime: " ".into(),
                bot_id: None,
            })
            .is_err()
        );
        assert!(
            validate_project_task_creator(&ProjectTaskCreator::Agent {
                session_id: ThreadId("s1".into()),
                runtime: "chui".into(),
                bot_id: Some("   ".into()),
            })
            .is_err()
        );
        assert!(
            validate_task_scope(&TaskScope::Project {
                project_path: "  ".into(),
            })
            .is_err()
        );
        assert!(validate_task_scope(&TaskScope::Bot { bot_id: " ".into() }).is_err());
        assert!(
            validate_task_scope(&TaskScope::BotGroup {
                group_id: "".into(),
            })
            .is_err()
        );
        assert!(
            validate_task_scope(&TaskScope::Bot {
                bot_id: "b".repeat(TASK_SCOPE_ID_MAX_CHARS + 1),
            })
            .is_err()
        );
        assert!(
            validate_task_group_origin(&TaskGroupOrigin {
                group_id: " ".into(),
                thread_id: None,
            })
            .is_err()
        );
        assert!(
            validate_task_group_origin(&TaskGroupOrigin {
                group_id: "bg-1".into(),
                thread_id: Some(" ".into()),
            })
            .is_err()
        );
        assert_eq!(
            validate_task_group_origin(&TaskGroupOrigin {
                group_id: " bg-1 ".into(),
                thread_id: Some(" gt-1 ".into()),
            })
            .unwrap(),
            TaskGroupOrigin {
                group_id: "bg-1".into(),
                thread_id: Some("gt-1".into()),
            }
        );

        let sessions = validate_project_task_linked_sessions(&[
            ProjectTaskLinkedSession {
                session_id: ThreadId("s1".into()),
                worktree_path: Some(" /wt/a ".into()),
                branch: None,
            },
            ProjectTaskLinkedSession {
                session_id: ThreadId("s1".into()),
                worktree_path: None,
                branch: Some(" tiechui/wt-a ".into()),
            },
        ])
        .unwrap();
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].worktree_path.as_deref(), Some("/wt/a"));
        assert_eq!(sessions[0].branch.as_deref(), Some("tiechui/wt-a"));
    }

    #[test]
    fn project_task_resolve_paths_serde_roundtrip() {
        let params: ProjectTaskResolvePathsParams = serde_json::from_value(json!({
            "project_paths": ["/tmp/demo", "/Users/dev/link"]
        }))
        .unwrap();
        assert_eq!(params.project_paths, vec!["/tmp/demo", "/Users/dev/link"]);

        let mut resolved = BTreeMap::new();
        resolved.insert("/tmp/demo".into(), "/private/tmp/demo".into());
        let result = ProjectTaskResolvePathsResult { resolved };
        let encoded = serde_json::to_value(&result).unwrap();
        assert_eq!(
            encoded,
            json!({ "resolved": { "/tmp/demo": "/private/tmp/demo" } })
        );
        let decoded: ProjectTaskResolvePathsResult = serde_json::from_value(encoded).unwrap();
        assert_eq!(decoded, result);
    }
}
