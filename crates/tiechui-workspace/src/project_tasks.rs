use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tiechui_protocol::ThreadId;
use tiechui_protocol::project_tasks::{
    ProjectTask, ProjectTaskCreateParams, ProjectTaskCreator, ProjectTaskDeleteParams,
    ProjectTaskDeleteResult, ProjectTaskGetParams, ProjectTaskLinkSessionParams,
    ProjectTaskLinkedSession, ProjectTaskListParams, ProjectTaskPriority, ProjectTaskReorderParams,
    ProjectTaskResolvePathsParams, ProjectTaskResolvePathsResult, ProjectTaskSource,
    ProjectTaskStatus, ProjectTaskStep, ProjectTaskStepInput, ProjectTaskUnlinkSessionParams,
    ProjectTaskUpdateParams, validate_project_task_creator, validate_project_task_description,
    validate_project_task_labels, validate_project_task_linked_session,
    validate_project_task_linked_sessions, validate_project_task_step_inputs,
    validate_project_task_title,
};

use crate::bots::write_atomic_file;
use crate::ports::{clean_path, resolve_existing_prefix};
use crate::worktree::{now_ms, random_short_id, with_file_lock, worktree_project_root};

const TASKS_FORMAT_VERSION: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProjectTaskErrorKind {
    InvalidInput,
    NotFound,
    Internal,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectTaskError {
    pub kind: ProjectTaskErrorKind,
    pub message: String,
}

impl ProjectTaskError {
    pub fn invalid(message: impl Into<String>) -> Self {
        Self {
            kind: ProjectTaskErrorKind::InvalidInput,
            message: message.into(),
        }
    }

    pub fn not_found(message: impl Into<String>) -> Self {
        Self {
            kind: ProjectTaskErrorKind::NotFound,
            message: message.into(),
        }
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self {
            kind: ProjectTaskErrorKind::Internal,
            message: message.into(),
        }
    }
}

impl fmt::Display for ProjectTaskError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ProjectTaskError {}

impl From<std::io::Error> for ProjectTaskError {
    fn from(error: std::io::Error) -> Self {
        Self::internal(error.to_string())
    }
}

impl From<serde_json::Error> for ProjectTaskError {
    fn from(error: serde_json::Error) -> Self {
        Self::internal(error.to_string())
    }
}

impl From<crate::Error> for ProjectTaskError {
    fn from(error: crate::Error) -> Self {
        Self::internal(error.0)
    }
}

pub type ProjectTaskResult<T> = std::result::Result<T, ProjectTaskError>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectTaskMutation {
    pub project_path: String,
    pub task: ProjectTask,
    pub tasks: Vec<ProjectTask>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ProjectTasksDiskFile {
    format_version: u32,
    project_path: String,
    next_number: u64,
    #[serde(default)]
    tasks: Vec<ProjectTask>,
}

impl ProjectTasksDiskFile {
    fn empty(project_path: String) -> Self {
        Self {
            format_version: TASKS_FORMAT_VERSION,
            project_path,
            next_number: 1,
            tasks: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct ProjectTaskLookup<'a> {
    pub task_id: Option<&'a str>,
    pub number: Option<u64>,
}

impl<'a> ProjectTaskLookup<'a> {
    pub fn parse_flexible(raw: &'a str) -> ProjectTaskResult<Self> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(ProjectTaskError::invalid("任务标识不能为空"));
        }
        if let Some(num_raw) = trimmed.strip_prefix('#') {
            let n = num_raw
                .parse::<u64>()
                .ok()
                .filter(|&n| n >= 1)
                .ok_or_else(|| ProjectTaskError::invalid(format!("无效的任务编号 {trimmed}")))?;
            return Ok(Self {
                task_id: None,
                number: Some(n),
            });
        }
        if let Ok(n) = trimmed.parse::<u64>() {
            if n == 0 {
                return Err(ProjectTaskError::invalid("任务编号必须从 1 开始"));
            }
            return Ok(Self {
                task_id: None,
                number: Some(n),
            });
        }
        Ok(Self {
            task_id: Some(trimmed),
            number: None,
        })
    }

    fn from_get_params(params: &'a ProjectTaskGetParams) -> ProjectTaskResult<Self> {
        if let Some(0) = params.number {
            return Err(ProjectTaskError::invalid("任务编号必须从 1 开始"));
        }
        match (params.task_id.as_deref(), params.number) {
            (None, None) => Err(ProjectTaskError::invalid("必须提供 task_id 或 number")),
            (Some(raw), None) => Self::parse_flexible(raw),
            (None, Some(n)) => Ok(Self {
                task_id: None,
                number: Some(n),
            }),
            (Some(raw), Some(n)) => {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    return Err(ProjectTaskError::invalid("task_id 不能为空"));
                }
                Ok(Self {
                    task_id: Some(trimmed),
                    number: Some(n),
                })
            }
        }
    }
}

pub struct ProjectTaskStore {
    home: PathBuf,
}

impl ProjectTaskStore {
    pub fn new(home: PathBuf) -> Self {
        Self { home }
    }

    pub fn normalize_project_path(&self, raw: &str) -> ProjectTaskResult<String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(ProjectTaskError::invalid("project_path 不能为空"));
        }
        let path = Path::new(trimmed);
        if !path.is_absolute() {
            return Err(ProjectTaskError::invalid(format!(
                "project_path 必须是绝对路径：{trimmed}"
            )));
        }
        let cleaned = clean_path(path);
        let canonical = worktree_project_root(&self.home, &cleaned)
            .unwrap_or_else(|| resolve_existing_prefix(&cleaned));
        canonical
            .to_str()
            .map(str::to_owned)
            .ok_or_else(|| ProjectTaskError::invalid("project_path 不是有效的 UTF-8 路径"))
    }

    pub fn project_file_path(&self, raw_project_path: &str) -> ProjectTaskResult<PathBuf> {
        let canonical = self.normalize_project_path(raw_project_path)?;
        let root = tasks_root(&self.home)?;
        Ok(project_json_path(&root, &canonical))
    }

    pub fn resolve_paths(
        &self,
        params: &ProjectTaskResolvePathsParams,
    ) -> ProjectTaskResult<ProjectTaskResolvePathsResult> {
        let mut resolved = BTreeMap::new();
        for raw in &params.project_paths {
            let canonical = self.normalize_project_path(raw)?;
            resolved.insert(raw.clone(), canonical);
        }
        Ok(ProjectTaskResolvePathsResult { resolved })
    }

    pub fn list(&self, params: &ProjectTaskListParams) -> ProjectTaskResult<Vec<ProjectTask>> {
        if params.project_path.is_none() && params.project_paths.is_none() {
            return self.list_all_projects();
        }
        let mut raw_paths = Vec::new();
        if let Some(single) = &params.project_path {
            raw_paths.push(single.as_str());
        }
        if let Some(many) = &params.project_paths {
            raw_paths.extend(many.iter().map(String::as_str));
        }
        let mut seen = HashSet::new();
        let mut canonical_paths = Vec::with_capacity(raw_paths.len());
        for raw in raw_paths {
            let canonical = self.normalize_project_path(raw)?;
            let key = project_storage_key(&canonical);
            if seen.insert(key) {
                canonical_paths.push(canonical);
            }
        }
        let mut combined = Vec::new();
        for canonical in canonical_paths {
            combined.extend(self.read_project_tasks_by_canonical(&canonical)?);
        }
        sort_tasks(&mut combined);
        Ok(combined)
    }

    pub fn list_project(
        &self,
        raw_project_path: &str,
    ) -> ProjectTaskResult<(String, Vec<ProjectTask>)> {
        let canonical = self.normalize_project_path(raw_project_path)?;
        let tasks = self.read_project_tasks_by_canonical(&canonical)?;
        Ok((canonical, tasks))
    }

    pub fn get(&self, params: &ProjectTaskGetParams) -> ProjectTaskResult<ProjectTask> {
        let canonical = self.normalize_project_path(&params.project_path)?;
        let lookup = ProjectTaskLookup::from_get_params(params)?;
        self.read_single_task(&canonical, lookup)
    }

    pub fn get_by_ref(
        &self,
        raw_project_path: &str,
        raw_ref: &str,
    ) -> ProjectTaskResult<ProjectTask> {
        let canonical = self.normalize_project_path(raw_project_path)?;
        let lookup = ProjectTaskLookup::parse_flexible(raw_ref)?;
        self.read_single_task(&canonical, lookup)
    }

    pub fn create(
        &self,
        params: &ProjectTaskCreateParams,
    ) -> ProjectTaskResult<ProjectTaskMutation> {
        self.create_at(params, now_ms())
    }

    pub fn create_at(
        &self,
        params: &ProjectTaskCreateParams,
        now: u64,
    ) -> ProjectTaskResult<ProjectTaskMutation> {
        let canonical = self.normalize_project_path(&params.project_path)?;
        let validated = validate_create_fields(params)?;
        self.mutate_project(&canonical, |disk| {
            let number = disk.next_number.max(1);
            disk.next_number = number.saturating_add(1);
            let id = allocate_task_id(&disk.tasks);
            let order = next_order_for_status(&disk.tasks, validated.status);
            let steps = materialize_steps(&validated.steps);
            let task = ProjectTask {
                id,
                number,
                project_path: canonical.clone(),
                order,
                title: validated.title,
                description: validated.description,
                status: validated.status,
                priority: validated.priority,
                labels: validated.labels,
                steps,
                linked_sessions: validated.linked_sessions,
                created_by: validated.created_by,
                source: ProjectTaskSource::Local,
                external_ref: None,
                created_at: now,
                updated_at: now,
            };
            disk.tasks.push(task.clone());
            densify_status_column(&mut disk.tasks, validated.status);
            sort_tasks(&mut disk.tasks);
            let updated_task = disk
                .tasks
                .iter()
                .find(|item| item.id == task.id)
                .cloned()
                .ok_or_else(|| ProjectTaskError::internal("created task missing after sort"))?;
            Ok((updated_task, true))
        })
    }

    pub fn update(
        &self,
        params: &ProjectTaskUpdateParams,
    ) -> ProjectTaskResult<ProjectTaskMutation> {
        self.update_at(params, now_ms())
    }

    pub fn update_at(
        &self,
        params: &ProjectTaskUpdateParams,
        now: u64,
    ) -> ProjectTaskResult<ProjectTaskMutation> {
        let canonical = self.normalize_project_path(&params.project_path)?;
        let lookup = ProjectTaskLookup::parse_flexible(&params.task_id)?;
        let patch = validate_update_fields(params)?;
        self.mutate_existing_project(&canonical, |disk| {
            let idx = find_task_index(&disk.tasks, lookup)?;
            let task_id = disk.tasks[idx].id.clone();
            let old_status = disk.tasks[idx].status;
            let mut changed = apply_metadata_patch(&mut disk.tasks[idx], &patch);
            if let Some(next_status) = patch.status
                && next_status != old_status
            {
                let next_order = next_order_for_status(&disk.tasks, next_status);
                disk.tasks[idx].status = next_status;
                disk.tasks[idx].order = next_order;
                changed = true;
                densify_status_column(&mut disk.tasks, old_status);
                densify_status_column(&mut disk.tasks, next_status);
            }
            if changed {
                if let Some(task) = disk.tasks.iter_mut().find(|item| item.id == task_id) {
                    task.updated_at = now.max(task.updated_at);
                }
                sort_tasks(&mut disk.tasks);
            }
            let updated_task = disk
                .tasks
                .iter()
                .find(|item| item.id == task_id)
                .cloned()
                .ok_or_else(|| ProjectTaskError::internal("updated task missing after sort"))?;
            Ok((updated_task, changed))
        })
    }

    pub fn reorder(
        &self,
        params: &ProjectTaskReorderParams,
    ) -> ProjectTaskResult<(String, Vec<ProjectTask>)> {
        self.reorder_at(params, now_ms())
    }

    pub fn reorder_at(
        &self,
        params: &ProjectTaskReorderParams,
        now: u64,
    ) -> ProjectTaskResult<(String, Vec<ProjectTask>)> {
        let canonical = self.normalize_project_path(&params.project_path)?;
        let lookups: Vec<ProjectTaskLookup<'_>> = params
            .task_ids
            .iter()
            .map(|raw| ProjectTaskLookup::parse_flexible(raw))
            .collect::<ProjectTaskResult<Vec<_>>>()?;
        let root = tasks_root(&self.home)?;
        let json_path = project_json_path(&root, &canonical);
        if !regular_file_exists(&json_path)? {
            if lookups.is_empty() {
                return Ok((canonical, Vec::new()));
            }
            return Err(not_found_error(lookups[0]));
        }
        let lock_path = project_lock_path(&root, &canonical);
        with_task_file_lock(&lock_path, || {
            let Some(mut disk) = read_tasks_file(&json_path)? else {
                if lookups.is_empty() {
                    return Ok((canonical.clone(), Vec::new()));
                }
                return Err(not_found_error(lookups[0]));
            };
            let changed = apply_reorder(&mut disk.tasks, params.status, &lookups, now)?;
            sort_tasks(&mut disk.tasks);
            if changed {
                write_tasks_file(&json_path, &disk)?;
            }
            Ok((canonical.clone(), disk.tasks))
        })
    }

    pub fn delete(
        &self,
        params: &ProjectTaskDeleteParams,
    ) -> ProjectTaskResult<(ProjectTaskDeleteResult, Vec<ProjectTask>)> {
        let canonical = self.normalize_project_path(&params.project_path)?;
        let lookup = ProjectTaskLookup::parse_flexible(&params.task_id)?;
        let root = tasks_root(&self.home)?;
        let json_path = project_json_path(&root, &canonical);
        if !regular_file_exists(&json_path)? {
            return Err(not_found_error(lookup));
        }
        let lock_path = project_lock_path(&root, &canonical);
        with_task_file_lock(&lock_path, || {
            let mut disk = read_tasks_file(&json_path)?.ok_or_else(|| not_found_error(lookup))?;
            let idx = find_task_index(&disk.tasks, lookup)?;
            let removed = disk.tasks.remove(idx);
            densify_status_column(&mut disk.tasks, removed.status);
            sort_tasks(&mut disk.tasks);
            write_tasks_file(&json_path, &disk)?;
            Ok((
                ProjectTaskDeleteResult {
                    project_path: canonical.clone(),
                    task_id: removed.id,
                    number: removed.number,
                },
                disk.tasks,
            ))
        })
    }

    pub fn link_session(
        &self,
        params: &ProjectTaskLinkSessionParams,
    ) -> ProjectTaskResult<ProjectTaskMutation> {
        self.link_session_at(params, now_ms())
    }

    pub fn link_session_at(
        &self,
        params: &ProjectTaskLinkSessionParams,
        now: u64,
    ) -> ProjectTaskResult<ProjectTaskMutation> {
        let canonical = self.normalize_project_path(&params.project_path)?;
        let lookup = ProjectTaskLookup::parse_flexible(&params.task_id)?;
        let session = validate_project_task_linked_session(&ProjectTaskLinkedSession {
            session_id: params.session_id.clone(),
            worktree_path: params.worktree_path.clone(),
            branch: params.branch.clone(),
        })
        .map_err(ProjectTaskError::invalid)?;
        let advance = params.advance_to_in_progress;
        self.mutate_existing_project(&canonical, |disk| {
            let idx = find_task_index(&disk.tasks, lookup)?;
            let task_id = disk.tasks[idx].id.clone();
            let mut changed = upsert_linked_session(&mut disk.tasks[idx].linked_sessions, session);
            if advance && disk.tasks[idx].status == ProjectTaskStatus::Todo {
                let next_order = next_order_for_status(&disk.tasks, ProjectTaskStatus::InProgress);
                disk.tasks[idx].status = ProjectTaskStatus::InProgress;
                disk.tasks[idx].order = next_order;
                changed = true;
                densify_status_column(&mut disk.tasks, ProjectTaskStatus::Todo);
                densify_status_column(&mut disk.tasks, ProjectTaskStatus::InProgress);
            }
            if changed {
                if let Some(task) = disk.tasks.iter_mut().find(|item| item.id == task_id) {
                    task.updated_at = now.max(task.updated_at);
                }
                sort_tasks(&mut disk.tasks);
            }
            let updated_task = disk
                .tasks
                .iter()
                .find(|item| item.id == task_id)
                .cloned()
                .ok_or_else(|| ProjectTaskError::internal("linked task missing after sort"))?;
            Ok((updated_task, changed))
        })
    }

    pub fn unlink_session(
        &self,
        params: &ProjectTaskUnlinkSessionParams,
    ) -> ProjectTaskResult<ProjectTaskMutation> {
        self.unlink_session_at(params, now_ms())
    }

    pub fn unlink_session_at(
        &self,
        params: &ProjectTaskUnlinkSessionParams,
        now: u64,
    ) -> ProjectTaskResult<ProjectTaskMutation> {
        let canonical = self.normalize_project_path(&params.project_path)?;
        let lookup = ProjectTaskLookup::parse_flexible(&params.task_id)?;
        let session_id = params.session_id.0.trim();
        if session_id.is_empty() {
            return Err(ProjectTaskError::invalid("关联会话的 session_id 不能为空"));
        }
        let target_id = ThreadId(session_id.to_owned());
        self.mutate_existing_project(&canonical, |disk| {
            let idx = find_task_index(&disk.tasks, lookup)?;
            let before = disk.tasks[idx].linked_sessions.len();
            disk.tasks[idx]
                .linked_sessions
                .retain(|item| item.session_id != target_id);
            let changed = disk.tasks[idx].linked_sessions.len() != before;
            if changed {
                disk.tasks[idx].updated_at = now.max(disk.tasks[idx].updated_at);
            }
            let task = disk.tasks[idx].clone();
            Ok((task, changed))
        })
    }

    fn list_all_projects(&self) -> ProjectTaskResult<Vec<ProjectTask>> {
        let root = tasks_root(&self.home)?;
        let entries = match fs::read_dir(&root) {
            Ok(entries) => entries,
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => return Err(err.into()),
        };
        let mut all = Vec::new();
        for entry in entries {
            let entry = entry?;
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            if name_str.starts_with('.') {
                continue;
            }
            let Some(key) = name_str.strip_suffix(".json") else {
                continue;
            };
            let path = entry.path();
            let lock_path = lock_path_for_key(&root, key);
            if let Ok(Some(disk)) = with_task_file_lock(&lock_path, || read_tasks_file(&path)) {
                all.extend(disk.tasks);
            }
        }
        sort_tasks(&mut all);
        Ok(all)
    }

    fn read_project_tasks_by_canonical(
        &self,
        canonical: &str,
    ) -> ProjectTaskResult<Vec<ProjectTask>> {
        let root = tasks_root(&self.home)?;
        let json_path = project_json_path(&root, canonical);
        if !regular_file_exists(&json_path)? {
            return Ok(Vec::new());
        }
        let lock_path = project_lock_path(&root, canonical);
        with_task_file_lock(&lock_path, || {
            let Some(mut disk) = read_tasks_file(&json_path)? else {
                return Ok(Vec::new());
            };
            sort_tasks(&mut disk.tasks);
            Ok(disk.tasks)
        })
    }

    fn read_single_task(
        &self,
        canonical: &str,
        lookup: ProjectTaskLookup<'_>,
    ) -> ProjectTaskResult<ProjectTask> {
        let root = tasks_root(&self.home)?;
        let json_path = project_json_path(&root, canonical);
        if !regular_file_exists(&json_path)? {
            return Err(not_found_error(lookup));
        }
        let lock_path = project_lock_path(&root, canonical);
        with_task_file_lock(&lock_path, || {
            let disk = read_tasks_file(&json_path)?.ok_or_else(|| not_found_error(lookup))?;
            let idx = find_task_index(&disk.tasks, lookup)?;
            Ok(disk.tasks[idx].clone())
        })
    }

    fn mutate_project(
        &self,
        canonical: &str,
        work: impl FnOnce(&mut ProjectTasksDiskFile) -> ProjectTaskResult<(ProjectTask, bool)>,
    ) -> ProjectTaskResult<ProjectTaskMutation> {
        self.mutate_project_inner(canonical, true, work)
    }

    fn mutate_existing_project(
        &self,
        canonical: &str,
        work: impl FnOnce(&mut ProjectTasksDiskFile) -> ProjectTaskResult<(ProjectTask, bool)>,
    ) -> ProjectTaskResult<ProjectTaskMutation> {
        self.mutate_project_inner(canonical, false, work)
    }

    fn mutate_project_inner(
        &self,
        canonical: &str,
        create_if_missing: bool,
        work: impl FnOnce(&mut ProjectTasksDiskFile) -> ProjectTaskResult<(ProjectTask, bool)>,
    ) -> ProjectTaskResult<ProjectTaskMutation> {
        let root = if create_if_missing {
            ensure_tasks_root(&self.home)?
        } else {
            tasks_root(&self.home)?
        };
        let json_path = project_json_path(&root, canonical);
        if !create_if_missing && !regular_file_exists(&json_path)? {
            return Err(ProjectTaskError::not_found(format!(
                "项目 {canonical} 下不存在任务"
            )));
        }
        let lock_path = project_lock_path(&root, canonical);
        with_task_file_lock(&lock_path, || {
            let mut disk = match read_tasks_file(&json_path)? {
                Some(disk) => disk,
                None if create_if_missing => ProjectTasksDiskFile::empty(canonical.to_owned()),
                None => {
                    return Err(ProjectTaskError::not_found(format!(
                        "项目 {canonical} 下不存在任务"
                    )));
                }
            };
            let (task, changed) = work(&mut disk)?;
            if changed {
                write_tasks_file(&json_path, &disk)?;
            }
            Ok(ProjectTaskMutation {
                project_path: canonical.to_owned(),
                task,
                tasks: disk.tasks,
            })
        })
    }
}

struct ValidatedCreate {
    title: String,
    description: String,
    status: ProjectTaskStatus,
    priority: ProjectTaskPriority,
    labels: Vec<String>,
    steps: Vec<ProjectTaskStepInput>,
    created_by: ProjectTaskCreator,
    linked_sessions: Vec<ProjectTaskLinkedSession>,
}

struct ValidatedUpdate {
    title: Option<String>,
    description: Option<String>,
    status: Option<ProjectTaskStatus>,
    priority: Option<ProjectTaskPriority>,
    labels: Option<Vec<String>>,
    steps: Option<Vec<ProjectTaskStepInput>>,
}

fn validate_create_fields(params: &ProjectTaskCreateParams) -> ProjectTaskResult<ValidatedCreate> {
    let title = validate_project_task_title(&params.title).map_err(ProjectTaskError::invalid)?;
    let description =
        validate_project_task_description(params.description.as_deref().unwrap_or(""))
            .map_err(ProjectTaskError::invalid)?;
    let labels = match &params.labels {
        Some(raw) => validate_project_task_labels(raw).map_err(ProjectTaskError::invalid)?,
        None => Vec::new(),
    };
    let steps = match &params.steps {
        Some(raw) => validate_project_task_step_inputs(raw).map_err(ProjectTaskError::invalid)?,
        None => Vec::new(),
    };
    let created_by = match &params.created_by {
        Some(raw) => validate_project_task_creator(raw).map_err(ProjectTaskError::invalid)?,
        None => ProjectTaskCreator::User,
    };
    let linked_sessions = match &params.linked_sessions {
        Some(raw) => {
            validate_project_task_linked_sessions(raw).map_err(ProjectTaskError::invalid)?
        }
        None => Vec::new(),
    };
    Ok(ValidatedCreate {
        title,
        description,
        status: params.status.unwrap_or_default(),
        priority: params.priority.unwrap_or_default(),
        labels,
        steps,
        created_by,
        linked_sessions,
    })
}

fn validate_update_fields(params: &ProjectTaskUpdateParams) -> ProjectTaskResult<ValidatedUpdate> {
    let title = params
        .title
        .as_deref()
        .map(validate_project_task_title)
        .transpose()
        .map_err(ProjectTaskError::invalid)?;
    let description = params
        .description
        .as_deref()
        .map(validate_project_task_description)
        .transpose()
        .map_err(ProjectTaskError::invalid)?;
    let labels = params
        .labels
        .as_deref()
        .map(validate_project_task_labels)
        .transpose()
        .map_err(ProjectTaskError::invalid)?;
    let steps = params
        .steps
        .as_deref()
        .map(validate_project_task_step_inputs)
        .transpose()
        .map_err(ProjectTaskError::invalid)?;
    Ok(ValidatedUpdate {
        title,
        description,
        status: params.status,
        priority: params.priority,
        labels,
        steps,
    })
}

fn apply_metadata_patch(task: &mut ProjectTask, patch: &ValidatedUpdate) -> bool {
    let mut changed = false;
    if let Some(title) = &patch.title
        && &task.title != title
    {
        task.title = title.clone();
        changed = true;
    }
    if let Some(description) = &patch.description
        && &task.description != description
    {
        task.description = description.clone();
        changed = true;
    }
    if let Some(priority) = patch.priority
        && task.priority != priority
    {
        task.priority = priority;
        changed = true;
    }
    if let Some(labels) = &patch.labels
        && &task.labels != labels
    {
        task.labels = labels.clone();
        changed = true;
    }
    if let Some(raw_steps) = &patch.steps {
        let next_steps = materialize_steps(raw_steps);
        if task.steps != next_steps {
            task.steps = next_steps;
            changed = true;
        }
    }
    changed
}

fn apply_reorder(
    tasks: &mut [ProjectTask],
    target_status: ProjectTaskStatus,
    lookups: &[ProjectTaskLookup<'_>],
    now: u64,
) -> ProjectTaskResult<bool> {
    let mut selected_indices = Vec::with_capacity(lookups.len());
    let mut selected_set = HashSet::with_capacity(lookups.len());
    for &lookup in lookups {
        let idx = find_task_index(tasks, lookup)?;
        if !selected_set.insert(idx) {
            return Err(ProjectTaskError::invalid(format!(
                "排序列表中存在重复任务：{}",
                tasks[idx].id
            )));
        }
        selected_indices.push(idx);
    }

    let mut remaining_in_target: Vec<usize> = tasks
        .iter()
        .enumerate()
        .filter(|(idx, task)| task.status == target_status && !selected_set.contains(idx))
        .map(|(idx, _)| idx)
        .collect();
    remaining_in_target.sort_by(|&a, &b| task_column_cmp(&tasks[a], &tasks[b]));

    let mut touched_source_statuses = HashSet::new();
    let mut changed = false;

    for (pos, &idx) in selected_indices.iter().enumerate() {
        let new_order = pos as u64;
        let prev_status = tasks[idx].status;
        if prev_status != target_status {
            touched_source_statuses.insert(prev_status);
            tasks[idx].status = target_status;
            tasks[idx].order = new_order;
            tasks[idx].updated_at = now.max(tasks[idx].updated_at);
            changed = true;
        } else if tasks[idx].order != new_order {
            tasks[idx].order = new_order;
            tasks[idx].updated_at = now.max(tasks[idx].updated_at);
            changed = true;
        }
    }

    for (offset, &idx) in remaining_in_target.iter().enumerate() {
        let new_order = (selected_indices.len() + offset) as u64;
        if tasks[idx].order != new_order {
            tasks[idx].order = new_order;
            changed = true;
        }
    }

    for status in touched_source_statuses {
        densify_status_column(tasks, status);
    }
    Ok(changed)
}

fn upsert_linked_session(
    sessions: &mut Vec<ProjectTaskLinkedSession>,
    incoming: ProjectTaskLinkedSession,
) -> bool {
    if let Some(existing) = sessions
        .iter_mut()
        .find(|item| item.session_id == incoming.session_id)
    {
        let mut changed = false;
        if let Some(wt) = incoming.worktree_path
            && existing.worktree_path.as_deref() != Some(wt.as_str())
        {
            existing.worktree_path = Some(wt);
            changed = true;
        }
        if let Some(br) = incoming.branch
            && existing.branch.as_deref() != Some(br.as_str())
        {
            existing.branch = Some(br);
            changed = true;
        }
        return changed;
    }
    sessions.push(incoming);
    true
}

fn materialize_steps(inputs: &[ProjectTaskStepInput]) -> Vec<ProjectTaskStep> {
    let mut used_ids: HashSet<String> = inputs.iter().filter_map(|s| s.id.clone()).collect();
    let mut out = Vec::with_capacity(inputs.len());
    for input in inputs {
        let id = match &input.id {
            Some(existing) => existing.clone(),
            None => allocate_step_id(&mut used_ids),
        };
        out.push(ProjectTaskStep {
            id,
            title: input.title.clone(),
            done: input.done,
        });
    }
    out
}

fn allocate_step_id(used_ids: &mut HashSet<String>) -> String {
    let mut attempt = 0_u32;
    loop {
        let candidate = format!("step-{}", random_short_id(attempt));
        if used_ids.insert(candidate.clone()) {
            return candidate;
        }
        attempt = attempt.saturating_add(1);
    }
}

fn allocate_task_id(existing: &[ProjectTask]) -> String {
    let mut attempt = 0_u32;
    loop {
        let candidate = format!(
            "task-{}{}",
            random_short_id(attempt),
            random_short_id(attempt.saturating_add(1))
        );
        if !existing.iter().any(|item| item.id == candidate) {
            return candidate;
        }
        attempt = attempt.saturating_add(2);
    }
}

fn find_task_index(
    tasks: &[ProjectTask],
    lookup: ProjectTaskLookup<'_>,
) -> ProjectTaskResult<usize> {
    tasks
        .iter()
        .position(|item| match (lookup.task_id, lookup.number) {
            (Some(id), Some(num)) => item.id == id && item.number == num,
            (Some(id), None) => item.id == id,
            (None, Some(num)) => item.number == num,
            (None, None) => false,
        })
        .ok_or_else(|| not_found_error(lookup))
}

fn not_found_error(lookup: ProjectTaskLookup<'_>) -> ProjectTaskError {
    match (lookup.task_id, lookup.number) {
        (Some(id), Some(num)) => ProjectTaskError::not_found(format!("任务 #{num} ({id}) 不存在")),
        (Some(id), None) => ProjectTaskError::not_found(format!("任务 {id} 不存在")),
        (None, Some(num)) => ProjectTaskError::not_found(format!("任务 #{num} 不存在")),
        (None, None) => ProjectTaskError::invalid("必须提供 task_id 或 number"),
    }
}

fn next_order_for_status(tasks: &[ProjectTask], status: ProjectTaskStatus) -> u64 {
    tasks
        .iter()
        .filter(|task| task.status == status)
        .map(|task| task.order)
        .max()
        .map_or(0, |max| max.saturating_add(1))
}

fn densify_status_column(tasks: &mut [ProjectTask], status: ProjectTaskStatus) {
    let mut indices: Vec<usize> = tasks
        .iter()
        .enumerate()
        .filter(|(_, task)| task.status == status)
        .map(|(idx, _)| idx)
        .collect();
    indices.sort_by(|&a, &b| task_column_cmp(&tasks[a], &tasks[b]));
    for (pos, idx) in indices.into_iter().enumerate() {
        tasks[idx].order = pos as u64;
    }
}

fn task_column_cmp(a: &ProjectTask, b: &ProjectTask) -> std::cmp::Ordering {
    a.order
        .cmp(&b.order)
        .then_with(|| a.created_at.cmp(&b.created_at))
        .then_with(|| a.number.cmp(&b.number))
}

fn sort_tasks(tasks: &mut [ProjectTask]) {
    tasks.sort_by(|a, b| {
        a.project_path
            .cmp(&b.project_path)
            .then_with(|| a.status.sort_rank().cmp(&b.status.sort_rank()))
            .then_with(|| task_column_cmp(a, b))
    });
}

fn tasks_root(home: &Path) -> ProjectTaskResult<PathBuf> {
    let abs = if home.is_absolute() {
        home.to_path_buf()
    } else {
        std::path::absolute(home)?
    };
    Ok(clean_path(&abs).join("tasks"))
}

fn ensure_tasks_root(home: &Path) -> ProjectTaskResult<PathBuf> {
    let root = tasks_root(home)?;
    tiechui_config::private::create_dir_all(home)?;
    tiechui_config::private::create_dir_all(&root)?;
    Ok(root)
}

fn project_storage_key(canonical_project_path: &str) -> String {
    let key_path = crate::win_path::path_key(Path::new(canonical_project_path));
    format!(
        "{:x}",
        Sha256::digest(key_path.to_string_lossy().as_bytes())
    )
}

fn project_json_path(root: &Path, canonical_project_path: &str) -> PathBuf {
    root.join(format!(
        "{}.json",
        project_storage_key(canonical_project_path)
    ))
}

fn lock_path_for_key(root: &Path, key: &str) -> PathBuf {
    root.join(format!(".{key}.lock"))
}

fn project_lock_path(root: &Path, canonical_project_path: &str) -> PathBuf {
    lock_path_for_key(root, &project_storage_key(canonical_project_path))
}

fn with_task_file_lock<T>(
    lock_path: &Path,
    action: impl FnOnce() -> ProjectTaskResult<T>,
) -> ProjectTaskResult<T> {
    let mut inner: Option<ProjectTaskResult<T>> = None;
    with_file_lock(lock_path, || {
        inner = Some(action());
        Ok(())
    })?;
    inner.ok_or_else(|| ProjectTaskError::internal("task file lock callback did not run"))?
}

fn regular_file_exists(path: &Path) -> ProjectTaskResult<bool> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_file() => Err(
            ProjectTaskError::invalid(format!("{} 必须是普通文件", path.display())),
        ),
        Ok(_) => Ok(true),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err.into()),
    }
}

fn read_tasks_file(path: &Path) -> ProjectTaskResult<Option<ProjectTasksDiskFile>> {
    if !regular_file_exists(path)? {
        return Ok(None);
    }
    let bytes = fs::read(path)?;
    let disk: ProjectTasksDiskFile = serde_json::from_slice(&bytes)
        .map_err(|err| ProjectTaskError::internal(format!("解析任务文件失败：{err}")))?;
    if disk.format_version != TASKS_FORMAT_VERSION {
        return Err(ProjectTaskError::internal(format!(
            "不支持的任务文件版本：{}",
            disk.format_version
        )));
    }
    Ok(Some(disk))
}

pub fn validate_tasks_disk_file(path: &Path) -> std::result::Result<(), String> {
    let bytes = fs::read(path).map_err(|err| err.to_string())?;
    let disk: ProjectTasksDiskFile =
        serde_json::from_slice(&bytes).map_err(|_| "invalid project tasks schema".to_owned())?;
    if disk.format_version != TASKS_FORMAT_VERSION
        || disk.project_path.trim().is_empty()
        || !Path::new(&disk.project_path).is_absolute()
        || disk.next_number == 0
    {
        return Err("invalid project tasks schema".into());
    }
    Ok(())
}

fn write_tasks_file(path: &Path, disk: &ProjectTasksDiskFile) -> ProjectTaskResult<()> {
    let mut bytes = serde_json::to_vec_pretty(disk)?;
    bytes.push(b'\n');
    write_atomic_file(path, &bytes, true)?;
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::collections::BTreeMap;
    use std::process::Command;

    use tiechui_protocol::project_tasks::{
        PROJECT_TASK_DESCRIPTION_MAX_CHARS, PROJECT_TASK_LABEL_MAX_CHARS,
        PROJECT_TASK_LABELS_MAX_COUNT, PROJECT_TASK_STEP_TITLE_MAX_CHARS,
        PROJECT_TASK_STEPS_MAX_COUNT, PROJECT_TASK_TITLE_MAX_CHARS,
    };

    use super::*;
    use crate::worktree::create_worktree_with_env;

    #[cfg(unix)]
    fn assert_mode(path: &Path, expected: u32) {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(path).unwrap().permissions().mode() & 0o7777;
        assert_eq!(
            mode,
            expected,
            "unexpected mode {mode:04o} on {}",
            path.display()
        );
    }

    fn init_git_repo(dir: &Path) {
        fs::create_dir_all(dir).unwrap();
        let run = |args: &[&str]| {
            let status = Command::new("git")
                .current_dir(dir)
                .args(args)
                .env("GIT_AUTHOR_NAME", "Tester")
                .env("GIT_AUTHOR_EMAIL", "test@example.com")
                .env("GIT_COMMITTER_NAME", "Tester")
                .env("GIT_COMMITTER_EMAIL", "test@example.com")
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?} failed");
        };
        run(&["init", "-b", "main"]);
        fs::write(dir.join("README.md"), "# repo\n").unwrap();
        run(&["add", "README.md"]);
        run(&["commit", "-m", "init"]);
    }

    #[test]
    fn project_task_store_crud_monotonic_numbers_and_permissions() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let project = tmp.path().join("repo");
        fs::create_dir_all(&project).unwrap();
        let store = ProjectTaskStore::new(home.clone());

        assert!(
            store
                .list(&ProjectTaskListParams::default())
                .unwrap()
                .is_empty()
        );
        assert!(!home.join("tasks").exists());

        let m1 = store
            .create_at(
                &ProjectTaskCreateParams {
                    project_path: project.display().to_string(),
                    title: "  实现任务面板存储  ".into(),
                    description: Some("详细说明".into()),
                    status: None,
                    priority: Some(ProjectTaskPriority::High),
                    labels: Some(vec!["backend".into(), "storage".into()]),
                    steps: Some(vec![
                        ProjectTaskStepInput {
                            id: None,
                            title: "定义协议".into(),
                            done: true,
                        },
                        ProjectTaskStepInput {
                            id: Some("s-custom".into()),
                            title: "写单测".into(),
                            done: false,
                        },
                    ]),
                    created_by: None,
                    linked_sessions: None,
                },
                1000,
            )
            .unwrap();
        assert_eq!(m1.task.number, 1);
        assert_eq!(m1.task.order, 0);
        assert_eq!(m1.task.title, "实现任务面板存储");
        assert_eq!(m1.task.status, ProjectTaskStatus::Todo);
        assert_eq!(m1.task.priority, ProjectTaskPriority::High);
        assert_eq!(m1.task.source, ProjectTaskSource::Local);
        assert_eq!(m1.task.external_ref, None);
        assert_eq!(m1.task.created_by, ProjectTaskCreator::User);
        assert_eq!(m1.task.steps.len(), 2);
        assert!(m1.task.steps[0].id.starts_with("step-"));
        assert_eq!(m1.task.steps[1].id, "s-custom");

        #[cfg(unix)]
        {
            assert_mode(&home.join("tasks"), 0o700);
            let task_file = store
                .project_file_path(&project.display().to_string())
                .unwrap();
            assert_mode(&task_file, 0o600);
        }
        assert_eq!(fs::read_dir(&project).unwrap().count(), 0);

        let fetched_by_id = store
            .get(&ProjectTaskGetParams {
                project_path: project.display().to_string(),
                task_id: Some(m1.task.id.clone()),
                number: None,
            })
            .unwrap();
        assert_eq!(fetched_by_id, m1.task);
        let fetched_by_num = store
            .get(&ProjectTaskGetParams {
                project_path: project.display().to_string(),
                task_id: None,
                number: Some(1),
            })
            .unwrap();
        assert_eq!(fetched_by_num, m1.task);

        let updated = store
            .update_at(
                &ProjectTaskUpdateParams {
                    project_path: project.display().to_string(),
                    task_id: "#1".into(),
                    title: Some("实现任务存储 v2".into()),
                    description: Some(String::new()),
                    status: Some(ProjectTaskStatus::InProgress),
                    priority: Some(ProjectTaskPriority::Urgent),
                    labels: Some(vec!["p0".into()]),
                    steps: Some(vec![ProjectTaskStepInput {
                        id: Some("s-custom".into()),
                        title: "写单测".into(),
                        done: true,
                    }]),
                },
                2000,
            )
            .unwrap();
        assert_eq!(updated.task.title, "实现任务存储 v2");
        assert_eq!(updated.task.description, "");
        assert_eq!(updated.task.status, ProjectTaskStatus::InProgress);
        assert_eq!(updated.task.priority, ProjectTaskPriority::Urgent);
        assert_eq!(updated.task.labels, vec!["p0"]);
        assert_eq!(updated.task.steps.len(), 1);
        assert!(updated.task.steps[0].done);
        assert_eq!(updated.task.updated_at, 2000);

        let (deleted, remaining) = store
            .delete(&ProjectTaskDeleteParams {
                project_path: project.display().to_string(),
                task_id: m1.task.id.clone(),
            })
            .unwrap();
        assert_eq!(deleted.number, 1);
        assert!(remaining.is_empty());

        let m2 = store
            .create_at(
                &ProjectTaskCreateParams {
                    project_path: project.display().to_string(),
                    title: "第二条任务".into(),
                    description: None,
                    status: None,
                    priority: None,
                    labels: None,
                    steps: None,
                    created_by: None,
                    linked_sessions: None,
                },
                3000,
            )
            .unwrap();
        assert_eq!(m2.task.number, 2);
    }

    #[test]
    fn project_task_store_rejects_field_limits_without_truncating() {
        let tmp = tempfile::tempdir().unwrap();
        let store = ProjectTaskStore::new(tmp.path().join("home"));
        let project = tmp.path().join("repo");
        fs::create_dir_all(&project).unwrap();
        let proj = project.display().to_string();

        let base = |title: String| ProjectTaskCreateParams {
            project_path: proj.clone(),
            title,
            description: None,
            status: None,
            priority: None,
            labels: None,
            steps: None,
            created_by: None,
            linked_sessions: None,
        };

        assert!(store.create(&base("   ".into())).is_err());
        assert!(
            store
                .create(&base("a".repeat(PROJECT_TASK_TITLE_MAX_CHARS + 1)))
                .is_err()
        );

        let mut bad_desc = base("ok".into());
        bad_desc.description = Some("d".repeat(PROJECT_TASK_DESCRIPTION_MAX_CHARS + 1));
        assert!(store.create(&bad_desc).is_err());

        let mut too_many_labels = base("ok".into());
        too_many_labels.labels = Some(
            (0..=PROJECT_TASK_LABELS_MAX_COUNT)
                .map(|i| format!("l{i}"))
                .collect(),
        );
        assert!(store.create(&too_many_labels).is_err());

        let mut long_label = base("ok".into());
        long_label.labels = Some(vec!["x".repeat(PROJECT_TASK_LABEL_MAX_CHARS + 1)]);
        assert!(store.create(&long_label).is_err());

        let mut too_many_steps = base("ok".into());
        too_many_steps.steps = Some(
            (0..=PROJECT_TASK_STEPS_MAX_COUNT)
                .map(|i| ProjectTaskStepInput {
                    id: None,
                    title: format!("s{i}"),
                    done: false,
                })
                .collect(),
        );
        assert!(store.create(&too_many_steps).is_err());

        let mut long_step = base("ok".into());
        long_step.steps = Some(vec![ProjectTaskStepInput {
            id: None,
            title: "s".repeat(PROJECT_TASK_STEP_TITLE_MAX_CHARS + 1),
            done: false,
        }]);
        assert!(store.create(&long_step).is_err());

        assert!(
            store
                .list(&ProjectTaskListParams::default())
                .unwrap()
                .is_empty()
        );

        let created = store.create(&base("原始标题".into())).unwrap().task;
        let err = store
            .update(&ProjectTaskUpdateParams {
                project_path: proj.clone(),
                task_id: created.id.clone(),
                title: Some("新标题".into()),
                description: Some("z".repeat(PROJECT_TASK_DESCRIPTION_MAX_CHARS + 1)),
                ..Default::default()
            })
            .unwrap_err();
        assert_eq!(err.kind, ProjectTaskErrorKind::InvalidInput);
        let unchanged = store.get_by_ref(&proj, &created.id).unwrap();
        assert_eq!(unchanged.title, "原始标题");
    }

    #[test]
    fn project_task_store_ordering_and_cross_column_reorder() {
        let tmp = tempfile::tempdir().unwrap();
        let store = ProjectTaskStore::new(tmp.path().join("home"));
        let project = tmp.path().join("repo");
        fs::create_dir_all(&project).unwrap();
        let proj = project.display().to_string();

        let mk = |title: &str, status: ProjectTaskStatus, now: u64| {
            store
                .create_at(
                    &ProjectTaskCreateParams {
                        project_path: proj.clone(),
                        title: title.into(),
                        description: None,
                        status: Some(status),
                        priority: None,
                        labels: None,
                        steps: None,
                        created_by: None,
                        linked_sessions: None,
                    },
                    now,
                )
                .unwrap()
                .task
        };

        let a = mk("A", ProjectTaskStatus::Todo, 100);
        let b = mk("B", ProjectTaskStatus::Todo, 200);
        let c = mk("C", ProjectTaskStatus::Todo, 300);
        let d = mk("D", ProjectTaskStatus::InProgress, 400);
        let e = mk("E", ProjectTaskStatus::InProgress, 500);
        assert_eq!(e.order, 1);

        let (_, reordered) = store
            .reorder_at(
                &ProjectTaskReorderParams {
                    project_path: proj.clone(),
                    status: ProjectTaskStatus::Todo,
                    task_ids: vec![c.id.clone(), a.id.clone(), b.id.clone()],
                },
                600,
            )
            .unwrap();
        let todo_titles: Vec<&str> = reordered
            .iter()
            .filter(|t| t.status == ProjectTaskStatus::Todo)
            .map(|t| t.title.as_str())
            .collect();
        assert_eq!(todo_titles, vec!["C", "A", "B"]);

        let (_, moved) = store
            .reorder_at(
                &ProjectTaskReorderParams {
                    project_path: proj.clone(),
                    status: ProjectTaskStatus::InProgress,
                    task_ids: vec![b.id.clone(), d.id.clone()],
                },
                700,
            )
            .unwrap();
        let in_prog: Vec<(&str, u64)> = moved
            .iter()
            .filter(|t| t.status == ProjectTaskStatus::InProgress)
            .map(|t| (t.title.as_str(), t.order))
            .collect();
        assert_eq!(in_prog, vec![("B", 0), ("D", 1), ("E", 2)]);
        let todo_after: Vec<(&str, u64)> = moved
            .iter()
            .filter(|t| t.status == ProjectTaskStatus::Todo)
            .map(|t| (t.title.as_str(), t.order))
            .collect();
        assert_eq!(todo_after, vec![("C", 0), ("A", 1)]);

        assert!(
            store
                .reorder(&ProjectTaskReorderParams {
                    project_path: proj.clone(),
                    status: ProjectTaskStatus::Done,
                    task_ids: vec![a.id.clone(), a.id.clone()],
                })
                .is_err()
        );
        assert!(
            store
                .reorder(&ProjectTaskReorderParams {
                    project_path: proj,
                    status: ProjectTaskStatus::Done,
                    task_ids: vec!["task-missing".into()],
                })
                .is_err()
        );
    }

    #[test]
    fn project_task_store_normalizes_managed_worktree_and_symlinks_to_original_root() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let repo = tmp.path().join("project-main");
        init_git_repo(&repo);
        let wt = create_worktree_with_env(&home, &repo, None, &BTreeMap::new()).unwrap();
        let wt_subdir = PathBuf::from(&wt.path).join("nested/sub");
        fs::create_dir_all(&wt_subdir).unwrap();

        let store = ProjectTaskStore::new(home);
        let canonical_repo = resolve_existing_prefix(&clean_path(&repo))
            .display()
            .to_string();

        let t1 = store
            .create(&ProjectTaskCreateParams {
                project_path: repo.display().to_string(),
                title: "主仓库任务".into(),
                description: None,
                status: None,
                priority: None,
                labels: None,
                steps: None,
                created_by: None,
                linked_sessions: None,
            })
            .unwrap()
            .task;
        let t2 = store
            .create(&ProjectTaskCreateParams {
                project_path: wt.path.clone(),
                title: "Worktree 根目录任务".into(),
                description: None,
                status: None,
                priority: None,
                labels: None,
                steps: None,
                created_by: Some(ProjectTaskCreator::Agent {
                    session_id: ThreadId("sess-wt".into()),
                    runtime: "chui".into(),
                }),
                linked_sessions: None,
            })
            .unwrap()
            .task;
        let t3 = store
            .create(&ProjectTaskCreateParams {
                project_path: wt_subdir.display().to_string(),
                title: "Worktree 子目录任务".into(),
                description: None,
                status: None,
                priority: None,
                labels: None,
                steps: None,
                created_by: None,
                linked_sessions: None,
            })
            .unwrap()
            .task;

        assert_eq!(t1.project_path, canonical_repo);
        assert_eq!(t2.project_path, canonical_repo);
        assert_eq!(t3.project_path, canonical_repo);
        assert_eq!((t1.number, t2.number, t3.number), (1, 2, 3));

        #[cfg(unix)]
        {
            let link_path = tmp.path().join("project-symlink");
            std::os::unix::fs::symlink(&repo, &link_path).unwrap();
            let listed_via_link = store
                .list(&ProjectTaskListParams {
                    project_path: Some(link_path.display().to_string()),
                    project_paths: None,
                })
                .unwrap();
            assert_eq!(listed_via_link.len(), 3);
        }

        let listed_via_wt = store
            .list(&ProjectTaskListParams {
                project_path: Some(wt.path),
                project_paths: None,
            })
            .unwrap();
        assert_eq!(listed_via_wt.len(), 3);
    }

    #[test]
    fn project_task_store_links_and_unlinks_sessions_and_advances_todo_only() {
        let tmp = tempfile::tempdir().unwrap();
        let store = ProjectTaskStore::new(tmp.path().join("home"));
        let project = tmp.path().join("repo");
        fs::create_dir_all(&project).unwrap();
        let proj = project.display().to_string();

        let task = store
            .create_at(
                &ProjectTaskCreateParams {
                    project_path: proj.clone(),
                    title: "关联会话测试".into(),
                    description: None,
                    status: Some(ProjectTaskStatus::Todo),
                    priority: None,
                    labels: None,
                    steps: None,
                    created_by: None,
                    linked_sessions: None,
                },
                100,
            )
            .unwrap()
            .task;

        let linked_no_advance = store
            .link_session_at(
                &ProjectTaskLinkSessionParams {
                    project_path: proj.clone(),
                    task_id: task.id.clone(),
                    session_id: ThreadId("s-1".into()),
                    worktree_path: Some("/tmp/wt-1".into()),
                    branch: None,
                    advance_to_in_progress: false,
                },
                200,
            )
            .unwrap()
            .task;
        assert_eq!(linked_no_advance.status, ProjectTaskStatus::Todo);
        assert_eq!(linked_no_advance.linked_sessions.len(), 1);

        let linked_dedup_advance = store
            .link_session_at(
                &ProjectTaskLinkSessionParams {
                    project_path: proj.clone(),
                    task_id: task.id.clone(),
                    session_id: ThreadId("s-1".into()),
                    worktree_path: None,
                    branch: Some("tiechui/wt-1".into()),
                    advance_to_in_progress: true,
                },
                300,
            )
            .unwrap()
            .task;
        assert_eq!(linked_dedup_advance.status, ProjectTaskStatus::InProgress);
        assert_eq!(linked_dedup_advance.linked_sessions.len(), 1);
        assert_eq!(
            linked_dedup_advance.linked_sessions[0]
                .worktree_path
                .as_deref(),
            Some("/tmp/wt-1")
        );
        assert_eq!(
            linked_dedup_advance.linked_sessions[0].branch.as_deref(),
            Some("tiechui/wt-1")
        );

        let moved_review = store
            .update_at(
                &ProjectTaskUpdateParams {
                    project_path: proj.clone(),
                    task_id: task.id.clone(),
                    status: Some(ProjectTaskStatus::InReview),
                    ..Default::default()
                },
                400,
            )
            .unwrap()
            .task;
        assert_eq!(moved_review.status, ProjectTaskStatus::InReview);

        let second_link = store
            .link_session_at(
                &ProjectTaskLinkSessionParams {
                    project_path: proj.clone(),
                    task_id: task.id.clone(),
                    session_id: ThreadId("s-2".into()),
                    worktree_path: None,
                    branch: None,
                    advance_to_in_progress: true,
                },
                500,
            )
            .unwrap()
            .task;
        assert_eq!(second_link.status, ProjectTaskStatus::InReview);
        assert_eq!(second_link.linked_sessions.len(), 2);

        let unlinked = store
            .unlink_session_at(
                &ProjectTaskUnlinkSessionParams {
                    project_path: proj,
                    task_id: task.id,
                    session_id: ThreadId("s-1".into()),
                },
                600,
            )
            .unwrap()
            .task;
        assert_eq!(unlinked.linked_sessions.len(), 1);
        assert_eq!(
            unlinked.linked_sessions[0].session_id,
            ThreadId("s-2".into())
        );
    }

    #[test]
    fn project_task_store_lists_across_multiple_projects() {
        let tmp = tempfile::tempdir().unwrap();
        let store = ProjectTaskStore::new(tmp.path().join("home"));
        let p1 = tmp.path().join("alpha");
        let p2 = tmp.path().join("beta");
        fs::create_dir_all(&p1).unwrap();
        fs::create_dir_all(&p2).unwrap();

        let _ = store
            .create(&ProjectTaskCreateParams {
                project_path: p1.display().to_string(),
                title: "Alpha 1".into(),
                description: None,
                status: None,
                priority: None,
                labels: None,
                steps: None,
                created_by: None,
                linked_sessions: None,
            })
            .unwrap();
        let _ = store
            .create(&ProjectTaskCreateParams {
                project_path: p2.display().to_string(),
                title: "Beta 1".into(),
                description: None,
                status: None,
                priority: None,
                labels: None,
                steps: None,
                created_by: None,
                linked_sessions: None,
            })
            .unwrap();

        let all = store.list(&ProjectTaskListParams::default()).unwrap();
        assert_eq!(all.len(), 2);

        let subset = store
            .list(&ProjectTaskListParams {
                project_path: None,
                project_paths: Some(vec![p1.display().to_string(), p1.display().to_string()]),
            })
            .unwrap();
        assert_eq!(subset.len(), 1);
        assert_eq!(subset[0].title, "Alpha 1");

        let empty = store
            .list(&ProjectTaskListParams {
                project_path: None,
                project_paths: Some(vec![]),
            })
            .unwrap();
        assert!(empty.is_empty());
    }

    #[test]
    fn project_task_store_concurrent_writes_preserve_monotonic_numbers() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let project = tmp.path().join("concurrent-repo");
        fs::create_dir_all(&project).unwrap();
        let proj = project.display().to_string();

        let handles: Vec<_> = (0..8)
            .map(|idx| {
                let home = home.clone();
                let proj = proj.clone();
                std::thread::spawn(move || {
                    let store = ProjectTaskStore::new(home);
                    store
                        .create(&ProjectTaskCreateParams {
                            project_path: proj,
                            title: format!("并发任务 {idx}"),
                            description: None,
                            status: None,
                            priority: None,
                            labels: None,
                            steps: None,
                            created_by: None,
                            linked_sessions: None,
                        })
                        .unwrap()
                        .task
                })
            })
            .collect();

        let mut numbers: Vec<u64> = handles
            .into_iter()
            .map(|h| h.join().unwrap().number)
            .collect();
        numbers.sort_unstable();
        assert_eq!(numbers, vec![1, 2, 3, 4, 5, 6, 7, 8]);

        let store = ProjectTaskStore::new(home);
        let persisted = store
            .list(&ProjectTaskListParams {
                project_path: Some(proj),
                project_paths: None,
            })
            .unwrap();
        assert_eq!(persisted.len(), 8);
    }

    #[cfg(unix)]
    #[test]
    fn project_task_store_rejects_symlink_storage_file() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let project = tmp.path().join("repo");
        let decoy = tmp.path().join("decoy.json");
        fs::create_dir_all(&project).unwrap();
        fs::write(&decoy, "{}\n").unwrap();

        let store = ProjectTaskStore::new(home);
        let proj = project.display().to_string();
        let target = store.project_file_path(&proj).unwrap();
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&decoy, &target).unwrap();

        assert!(
            store
                .list(&ProjectTaskListParams {
                    project_path: Some(proj.clone()),
                    project_paths: None,
                })
                .is_err()
        );
        assert!(
            store
                .create(&ProjectTaskCreateParams {
                    project_path: proj,
                    title: "不应写入符号链接".into(),
                    description: None,
                    status: None,
                    priority: None,
                    labels: None,
                    steps: None,
                    created_by: None,
                    linked_sessions: None,
                })
                .is_err()
        );
    }

    #[test]
    fn project_task_store_list_all_locks_and_skips_invalid_project_files() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let store = ProjectTaskStore::new(home.clone());

        let good_project = tmp.path().join("good-repo");
        let corrupt_project = tmp.path().join("corrupt-repo");
        let future_project = tmp.path().join("future-repo");
        fs::create_dir_all(&good_project).unwrap();
        fs::create_dir_all(&corrupt_project).unwrap();
        fs::create_dir_all(&future_project).unwrap();

        let good_proj = good_project.display().to_string();
        let corrupt_proj = corrupt_project.display().to_string();
        let future_proj = future_project.display().to_string();

        let created = store
            .create(&ProjectTaskCreateParams {
                project_path: good_proj,
                title: "正常项目任务".into(),
                description: None,
                status: None,
                priority: None,
                labels: None,
                steps: None,
                created_by: None,
                linked_sessions: None,
            })
            .unwrap()
            .task;

        let root = tasks_root(&home).unwrap();
        let good_lock = project_lock_path(&root, &created.project_path);
        fs::remove_file(&good_lock).unwrap();
        assert!(!good_lock.exists());

        let corrupt_file = store.project_file_path(&corrupt_proj).unwrap();
        fs::write(&corrupt_file, "{ not valid json").unwrap();

        let future_file = store.project_file_path(&future_proj).unwrap();
        let canonical_future = store.normalize_project_path(&future_proj).unwrap();
        fs::write(
            &future_file,
            serde_json::json!({
                "format_version": TASKS_FORMAT_VERSION + 1,
                "project_path": canonical_future,
                "next_number": 1,
                "tasks": []
            })
            .to_string(),
        )
        .unwrap();

        fs::create_dir_all(root.join("directory-entry.json")).unwrap();

        #[cfg(unix)]
        let symlink_proj = {
            let symlink_project = tmp.path().join("symlink-repo");
            let decoy = tmp.path().join("decoy.json");
            fs::create_dir_all(&symlink_project).unwrap();
            fs::write(&decoy, "{}\n").unwrap();
            let proj = symlink_project.display().to_string();
            let symlink_file = store.project_file_path(&proj).unwrap();
            std::os::unix::fs::symlink(&decoy, &symlink_file).unwrap();
            proj
        };

        let listed = store.list(&ProjectTaskListParams::default()).unwrap();
        assert_eq!(listed, vec![created]);
        assert!(good_lock.exists());

        let corrupt_err = store
            .list(&ProjectTaskListParams {
                project_path: Some(corrupt_proj.clone()),
                project_paths: None,
            })
            .unwrap_err();
        assert_eq!(corrupt_err.kind, ProjectTaskErrorKind::Internal);
        assert_eq!(
            store.get_by_ref(&corrupt_proj, "#1").unwrap_err().kind,
            ProjectTaskErrorKind::Internal
        );

        let future_err = store
            .list(&ProjectTaskListParams {
                project_path: Some(future_proj),
                project_paths: None,
            })
            .unwrap_err();
        assert_eq!(future_err.kind, ProjectTaskErrorKind::Internal);

        #[cfg(unix)]
        {
            let symlink_err = store
                .list(&ProjectTaskListParams {
                    project_path: Some(symlink_proj),
                    project_paths: None,
                })
                .unwrap_err();
            assert_eq!(symlink_err.kind, ProjectTaskErrorKind::InvalidInput);
        }
    }

    #[test]
    fn project_task_store_resolve_paths_normalizes_symlinks_and_worktrees() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let repo = tmp.path().join("resolve-main");
        init_git_repo(&repo);
        let wt = create_worktree_with_env(&home, &repo, None, &BTreeMap::new()).unwrap();
        let wt_sub = PathBuf::from(&wt.path).join("src/deep");
        fs::create_dir_all(&wt_sub).unwrap();

        let store = ProjectTaskStore::new(home.clone());
        let canonical_repo = resolve_existing_prefix(&clean_path(&repo))
            .display()
            .to_string();

        let mut inputs = vec![
            repo.display().to_string(),
            wt.path.clone(),
            wt_sub.display().to_string(),
        ];
        #[cfg(unix)]
        let link_str = {
            let link = tmp.path().join("resolve-link");
            std::os::unix::fs::symlink(&repo, &link).unwrap();
            let s = link.display().to_string();
            inputs.push(s.clone());
            s
        };

        let result = store
            .resolve_paths(&ProjectTaskResolvePathsParams {
                project_paths: inputs,
            })
            .unwrap();
        assert_eq!(result.resolved[&repo.display().to_string()], canonical_repo);
        assert_eq!(result.resolved[&wt.path], canonical_repo);
        assert_eq!(
            result.resolved[&wt_sub.display().to_string()],
            canonical_repo
        );
        #[cfg(unix)]
        assert_eq!(result.resolved[&link_str], canonical_repo);
        assert!(!home.join("tasks").exists());

        let invalid = store
            .resolve_paths(&ProjectTaskResolvePathsParams {
                project_paths: vec!["not/absolute".into()],
            })
            .unwrap_err();
        assert_eq!(invalid.kind, ProjectTaskErrorKind::InvalidInput);
    }
}
