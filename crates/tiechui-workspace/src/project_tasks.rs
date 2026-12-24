use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tiechui_protocol::ThreadId;
use tiechui_protocol::project_tasks::{
    PROJECT_TASK_DESCRIPTION_MAX_CHARS, PROJECT_TASK_TITLE_MAX_CHARS, ProjectTask,
    ProjectTaskCreateParams, ProjectTaskCreator, ProjectTaskDeleteParams, ProjectTaskDeleteResult,
    ProjectTaskExternalRef, ProjectTaskGetParams, ProjectTaskLinkSessionParams,
    ProjectTaskLinkedSession, ProjectTaskListParams, ProjectTaskPriority, ProjectTaskReorderParams,
    ProjectTaskResolvePathsParams, ProjectTaskResolvePathsResult, ProjectTaskSource,
    ProjectTaskStatus, ProjectTaskStep, ProjectTaskStepInput, ProjectTaskUnlinkSessionParams,
    ProjectTaskUpdateParams, TaskScope, validate_project_task_creator,
    validate_project_task_description, validate_project_task_labels,
    validate_project_task_linked_session, validate_project_task_linked_sessions,
    validate_project_task_step_inputs, validate_project_task_title, validate_task_scope,
};

use crate::bots::write_atomic_file;
use crate::ports::{clean_path, resolve_existing_prefix};
use crate::worktree::{now_ms, random_short_id, with_file_lock, worktree_project_root};

const TASKS_FORMAT_VERSION: u32 = 1;
const LEGACY_ITEMS_FILENAME: &str = "items.json";
const LEGACY_ITEMS_LOCK_FILENAME: &str = ".items.lock";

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
    pub scope: TaskScope,
    pub project_path: Option<String>,
    pub task: ProjectTask,
    pub tasks: Vec<ProjectTask>,
    pub changed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectTaskReorderResult {
    pub scope: TaskScope,
    pub tasks: Vec<ProjectTask>,
    pub changed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopeReadError {
    pub path: PathBuf,
    pub error: ProjectTaskError,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AllScopesListing {
    pub tasks: Vec<ProjectTask>,
    pub errors: Vec<ScopeReadError>,
}

#[derive(Debug, Clone, Serialize)]
struct ProjectTasksDiskFile {
    format_version: u32,
    scope: TaskScope,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    project_path: Option<String>,
    next_number: u64,
    tasks: Vec<ProjectTask>,
}

impl ProjectTasksDiskFile {
    fn empty(scope: TaskScope) -> Self {
        let project_path = scope.project_path().map(str::to_owned);
        Self {
            format_version: TASKS_FORMAT_VERSION,
            scope,
            project_path,
            next_number: 1,
            tasks: Vec::new(),
        }
    }
}

#[derive(Debug, Deserialize)]
struct RawProjectTask {
    id: String,
    number: u64,
    #[serde(default)]
    scope: Option<TaskScope>,
    #[serde(default)]
    project_path: Option<String>,
    order: u64,
    title: String,
    #[serde(default)]
    description: String,
    status: ProjectTaskStatus,
    priority: ProjectTaskPriority,
    #[serde(default)]
    labels: Vec<String>,
    #[serde(default)]
    steps: Vec<ProjectTaskStep>,
    #[serde(default)]
    linked_sessions: Vec<ProjectTaskLinkedSession>,
    #[serde(default)]
    created_by: ProjectTaskCreator,
    #[serde(default)]
    source: ProjectTaskSource,
    #[serde(default)]
    external_ref: Option<ProjectTaskExternalRef>,
    created_at: u64,
    updated_at: u64,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum RawDiskScope {
    Project {
        project_path: String,
    },
    Bot {
        bot_id: String,
    },
    #[serde(rename = "bot_group")]
    RetiredGroup {
        group_id: String,
    },
}

#[derive(Debug, Deserialize)]
struct RawProjectTasksDiskFile {
    format_version: u32,
    #[serde(default)]
    scope: Option<RawDiskScope>,
    #[serde(default)]
    project_path: Option<String>,
    next_number: u64,
    #[serde(default)]
    tasks: Vec<serde_json::Value>,
}

enum DecodedDiskFile {
    Active(ProjectTasksDiskFile),
    RetiredGroup { next_number: u64 },
}

enum DiskFileRead {
    Missing,
    RetiredGroup,
    Active(ProjectTasksDiskFile),
}

fn validate_disk_scope(scope: &TaskScope) -> Result<TaskScope, String> {
    let cleaned = validate_task_scope(scope)?;
    if let TaskScope::Project { project_path } = &cleaned
        && !Path::new(project_path).is_absolute()
    {
        return Err("project_path must be absolute".into());
    }
    Ok(cleaned)
}

fn decode_raw_disk_scope(
    scope: Option<RawDiskScope>,
    project_path: Option<String>,
) -> Result<Option<TaskScope>, String> {
    match (scope, project_path) {
        (Some(RawDiskScope::RetiredGroup { group_id }), _) => {
            if group_id.trim().is_empty() {
                return Err("任务文件缺少有效的 group_id".into());
            }
            Ok(None)
        }
        (Some(RawDiskScope::Project { project_path }), _) | (None, Some(project_path)) => {
            validate_disk_scope(&TaskScope::Project { project_path }).map(Some)
        }
        (Some(RawDiskScope::Bot { bot_id }), _) => {
            validate_disk_scope(&TaskScope::Bot { bot_id }).map(Some)
        }
        (None, None) => Err("任务文件缺少有效的 scope 或 project_path".into()),
    }
}

fn decode_raw_disk_task(
    entry: serde_json::Value,
    default_scope: &TaskScope,
) -> Result<ProjectTask, String> {
    let raw_task: RawProjectTask =
        serde_json::from_value(entry).map_err(|err| format!("解析任务条目失败：{err}"))?;
    decode_disk_task(raw_task, default_scope)
}

fn decode_disk_file(bytes: &[u8]) -> Result<DecodedDiskFile, String> {
    let raw: RawProjectTasksDiskFile =
        serde_json::from_slice(bytes).map_err(|err| format!("解析任务文件失败：{err}"))?;
    if raw.format_version != TASKS_FORMAT_VERSION {
        return Err(format!("不支持的任务文件版本：{}", raw.format_version));
    }
    let Some(scope) = decode_raw_disk_scope(raw.scope, raw.project_path)? else {
        return Ok(DecodedDiskFile::RetiredGroup {
            next_number: raw.next_number,
        });
    };
    let project_path = scope.project_path().map(str::to_owned);
    let tasks = raw
        .tasks
        .into_iter()
        .map(|entry| decode_raw_disk_task(entry, &scope))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(DecodedDiskFile::Active(ProjectTasksDiskFile {
        format_version: raw.format_version,
        scope,
        project_path,
        next_number: raw.next_number,
        tasks,
    }))
}

fn decode_disk_task(
    raw_task: RawProjectTask,
    default_scope: &TaskScope,
) -> Result<ProjectTask, String> {
    let task_scope = match (raw_task.scope, raw_task.project_path) {
        (Some(s), _) => validate_disk_scope(&s)?,
        (None, Some(p)) if !p.trim().is_empty() => {
            validate_disk_scope(&TaskScope::Project { project_path: p })?
        }
        _ => default_scope.clone(),
    };
    let task_project_path = task_scope.project_path().map(str::to_owned);
    Ok(ProjectTask {
        id: raw_task.id,
        number: raw_task.number,
        scope: task_scope,
        project_path: task_project_path,
        order: raw_task.order,
        title: raw_task.title,
        description: raw_task.description,
        status: raw_task.status,
        priority: raw_task.priority,
        labels: raw_task.labels,
        steps: raw_task.steps,
        linked_sessions: raw_task.linked_sessions,
        created_by: raw_task.created_by,
        source: raw_task.source,
        external_ref: raw_task.external_ref,
        created_at: raw_task.created_at,
        updated_at: raw_task.updated_at,
    })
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
    migration_done: AtomicBool,
}

impl ProjectTaskStore {
    pub fn new(home: PathBuf) -> Self {
        Self {
            home,
            migration_done: AtomicBool::new(false),
        }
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

    pub fn normalize_scope(&self, raw: &TaskScope) -> ProjectTaskResult<TaskScope> {
        let validated = validate_task_scope(raw).map_err(ProjectTaskError::invalid)?;
        match validated {
            TaskScope::Project { project_path } => Ok(TaskScope::Project {
                project_path: self.normalize_project_path(&project_path)?,
            }),
            other => Ok(other),
        }
    }

    pub fn resolve_scope(
        &self,
        scope: Option<&TaskScope>,
        project_path: Option<&str>,
    ) -> ProjectTaskResult<TaskScope> {
        match (scope, project_path) {
            (Some(raw_scope), None) => self.normalize_scope(raw_scope),
            (None, Some(raw_path)) => Ok(TaskScope::Project {
                project_path: self.normalize_project_path(raw_path)?,
            }),
            (Some(raw_scope), Some(raw_path)) => {
                let normalized_scope = self.normalize_scope(raw_scope)?;
                match &normalized_scope {
                    TaskScope::Project { project_path: sp } => {
                        let normalized_path = self.normalize_project_path(raw_path)?;
                        if !crate::win_path::paths_equal(Path::new(sp), Path::new(&normalized_path))
                        {
                            return Err(ProjectTaskError::invalid(
                                "scope.project_path 与 project_path 不一致",
                            ));
                        }
                        Ok(normalized_scope)
                    }
                    TaskScope::Bot { .. } => Err(ProjectTaskError::invalid(
                        "非项目归属 scope 不能同时传入 project_path",
                    )),
                }
            }
            (None, None) => Err(ProjectTaskError::invalid("必须提供 scope 或 project_path")),
        }
    }

    pub fn scope_file_path(&self, raw_scope: &TaskScope) -> ProjectTaskResult<PathBuf> {
        let canonical = self.normalize_scope(raw_scope)?;
        let root = tasks_root(&self.home)?;
        Ok(scope_json_path(&root, &canonical))
    }

    pub fn project_file_path(&self, raw_project_path: &str) -> ProjectTaskResult<PathBuf> {
        let canonical = self.normalize_project_path(raw_project_path)?;
        self.scope_file_path(&TaskScope::Project {
            project_path: canonical,
        })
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

    pub fn migrate_legacy_bot_items(&self) -> ProjectTaskResult<usize> {
        let bots_dir = self.home.join("bots");
        let candidates = collect_legacy_bot_dirs(&bots_dir)?;
        if candidates.is_empty() {
            self.migration_done.store(true, Ordering::Release);
            return Ok(0);
        }
        let mut total_migrated = 0_usize;
        let mut errors = Vec::new();
        for bot_dir in candidates {
            match self.migrate_single_bot_dir(&bot_dir) {
                Ok(count) => total_migrated += count,
                Err(err) => {
                    errors.push(format!("{}: {}", bot_dir.display(), err.message));
                }
            }
        }
        if !errors.is_empty() {
            return Err(ProjectTaskError::internal(format!(
                "迁移部分 Bot 事项失败（已迁移 {total_migrated} 条）：{}",
                errors.join("；")
            )));
        }
        self.migration_done.store(true, Ordering::Release);
        Ok(total_migrated)
    }

    fn migrate_single_bot_dir(&self, bot_dir: &Path) -> ProjectTaskResult<usize> {
        let lock_path = bot_dir.join(LEGACY_ITEMS_LOCK_FILENAME);
        with_task_file_lock(&lock_path, || {
            let items_path = bot_dir.join(LEGACY_ITEMS_FILENAME);
            if !is_regular_non_symlink(&items_path) {
                return Ok(0);
            }
            let bot_json_path = bot_dir.join("bot.json");
            let bot_id = read_legacy_entity_id(&bot_json_path).ok_or_else(|| {
                ProjectTaskError::internal(format!("无效的 {}", bot_json_path.display()))
            })?;
            let bytes = fs::read(&items_path)?;
            let legacy = serde_json::from_slice::<LegacyBotItemsFile>(&bytes).map_err(|err| {
                ProjectTaskError::internal(format!("解析 {} 失败：{err}", items_path.display()))
            })?;
            let migrated_count = self.migrate_legacy_batches(&bot_id, &legacy.items)?;
            let backup_path = next_migrated_backup_path(bot_dir);
            #[expect(
                clippy::disallowed_methods,
                reason = "archiving migrated legacy items.json to backup"
            )]
            fs::rename(&items_path, &backup_path)?;
            Ok(migrated_count)
        })
    }

    fn migrate_legacy_batches(
        &self,
        bot_id: &str,
        items: &[LegacyBotItem],
    ) -> ProjectTaskResult<usize> {
        if items.is_empty() {
            return Ok(0);
        }
        let scope = TaskScope::Bot {
            bot_id: bot_id.to_owned(),
        };
        let mut id_counts: HashMap<String, usize> = HashMap::new();
        let seeds: Vec<MigratedTaskSeed> = items
            .iter()
            .enumerate()
            .map(|(index, item)| convert_legacy_bot_item(bot_id, item, index, &mut id_counts))
            .collect();
        self.append_migrated_tasks(&scope, seeds)
    }

    fn append_migrated_tasks(
        &self,
        scope: &TaskScope,
        seeds: Vec<MigratedTaskSeed>,
    ) -> ProjectTaskResult<usize> {
        let root = ensure_tasks_root(&self.home)?;
        let json_path = scope_json_path(&root, scope);
        let lock_path = scope_lock_path(&root, scope);
        with_task_file_lock(&lock_path, || {
            let mut disk = match read_tasks_file(&json_path)? {
                Some(disk) => disk,
                None => ProjectTasksDiskFile::empty(scope.clone()),
            };
            let mut existing_ids: HashSet<String> =
                disk.tasks.iter().map(|t| t.id.clone()).collect();
            let mut touched_statuses = HashSet::new();
            let mut inserted = 0_usize;
            for seed in seeds {
                if !existing_ids.insert(seed.id.clone()) {
                    continue;
                }
                let number = disk.next_number.max(1);
                disk.next_number = number.saturating_add(1);
                let order = next_order_for_status(&disk.tasks, seed.status);
                touched_statuses.insert(seed.status);
                let task = ProjectTask {
                    id: seed.id,
                    number,
                    scope: scope.clone(),
                    project_path: scope.project_path().map(str::to_owned),
                    order,
                    title: seed.title,
                    description: seed.description,
                    status: seed.status,
                    priority: ProjectTaskPriority::None,
                    labels: Vec::new(),
                    steps: Vec::new(),
                    linked_sessions: seed.linked_sessions,
                    created_by: seed.created_by,
                    source: ProjectTaskSource::Local,
                    external_ref: None,
                    created_at: seed.created_at,
                    updated_at: seed.updated_at,
                };
                disk.tasks.push(task);
                inserted += 1;
            }
            if inserted == 0 {
                return Ok(0);
            }
            for status in touched_statuses {
                densify_status_column(&mut disk.tasks, status);
            }
            sort_tasks(&mut disk.tasks);
            write_tasks_file(&json_path, &disk)?;
            Ok(inserted)
        })
    }

    pub(crate) fn ensure_migrated(&self) {
        if self.migration_done.load(Ordering::Acquire) {
            return;
        }
        if let Err(err) = self.migrate_legacy_bot_items() {
            eprintln!("chui: legacy bot items migration failed: {}", err.message);
        }
    }

    pub fn list(&self, params: &ProjectTaskListParams) -> ProjectTaskResult<Vec<ProjectTask>> {
        self.ensure_migrated();
        let Some(raw_scopes) = collect_raw_list_scopes(params) else {
            return self.list_all_scopes();
        };
        let canonical_scopes = self.dedup_canonical_scopes(&raw_scopes)?;
        let mut combined = Vec::new();
        for canonical in &canonical_scopes {
            combined.extend(self.read_scope_tasks_by_canonical(canonical)?);
        }
        sort_tasks(&mut combined);
        Ok(combined)
    }

    fn dedup_canonical_scopes(
        &self,
        raw_scopes: &[TaskScope],
    ) -> ProjectTaskResult<Vec<TaskScope>> {
        let mut seen = HashSet::new();
        let mut canonical_scopes = Vec::with_capacity(raw_scopes.len());
        for raw in raw_scopes {
            let canonical = self.normalize_scope(raw)?;
            let key = scope_storage_key(&canonical);
            if seen.insert(key) {
                canonical_scopes.push(canonical);
            }
        }
        Ok(canonical_scopes)
    }

    pub fn list_scope(
        &self,
        raw_scope: &TaskScope,
    ) -> ProjectTaskResult<(TaskScope, Vec<ProjectTask>)> {
        self.ensure_migrated();
        let canonical = self.normalize_scope(raw_scope)?;
        let tasks = self.read_scope_tasks_by_canonical(&canonical)?;
        Ok((canonical, tasks))
    }

    pub fn get(&self, params: &ProjectTaskGetParams) -> ProjectTaskResult<ProjectTask> {
        self.ensure_migrated();
        let canonical =
            self.resolve_scope(params.scope.as_ref(), params.project_path.as_deref())?;
        let lookup = ProjectTaskLookup::from_get_params(params)?;
        self.read_single_task(&canonical, lookup)
    }

    pub fn get_by_ref_in_scope(
        &self,
        raw_scope: &TaskScope,
        raw_ref: &str,
    ) -> ProjectTaskResult<ProjectTask> {
        self.ensure_migrated();
        let canonical = self.normalize_scope(raw_scope)?;
        let lookup = ProjectTaskLookup::parse_flexible(raw_ref)?;
        self.read_single_task(&canonical, lookup)
    }

    pub fn get_by_ref(
        &self,
        raw_project_path: &str,
        raw_ref: &str,
    ) -> ProjectTaskResult<ProjectTask> {
        let canonical = self.normalize_project_path(raw_project_path)?;
        self.get_by_ref_in_scope(
            &TaskScope::Project {
                project_path: canonical,
            },
            raw_ref,
        )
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
        self.ensure_migrated();
        let canonical =
            self.resolve_scope(params.scope.as_ref(), params.project_path.as_deref())?;
        let validated = validate_create_fields(params)?;
        let project_path = canonical.project_path().map(str::to_owned);
        self.mutate_scope(&canonical, |disk| {
            let number = disk.next_number.max(1);
            disk.next_number = number.saturating_add(1);
            let id = allocate_task_id(&disk.tasks);
            let order = next_order_for_status(&disk.tasks, validated.status);
            let steps = materialize_steps(&validated.steps);
            let task = ProjectTask {
                id,
                number,
                scope: canonical.clone(),
                project_path: project_path.clone(),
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
        self.ensure_migrated();
        let canonical =
            self.resolve_scope(params.scope.as_ref(), params.project_path.as_deref())?;
        let lookup = ProjectTaskLookup::parse_flexible(&params.task_id)?;
        let patch = validate_update_fields(params)?;
        self.mutate_existing_scope(&canonical, |disk| {
            let idx = find_task_index(&disk.tasks, lookup)?;
            let task_id = disk.tasks[idx].id.clone();
            let old_status = disk.tasks[idx].status;
            let mut changed = apply_metadata_patch(&mut disk.tasks[idx], &patch);
            if let Some(next_status) = patch.status
                && next_status != old_status
            {
                move_task_to_status(&mut disk.tasks, idx, next_status);
                changed = true;
            }
            finalize_mutated_task(
                &mut disk.tasks,
                &task_id,
                changed,
                now,
                "updated task missing after sort",
            )
        })
    }

    pub fn reorder(
        &self,
        params: &ProjectTaskReorderParams,
    ) -> ProjectTaskResult<ProjectTaskReorderResult> {
        self.reorder_at(params, now_ms())
    }

    pub fn reorder_at(
        &self,
        params: &ProjectTaskReorderParams,
        now: u64,
    ) -> ProjectTaskResult<ProjectTaskReorderResult> {
        self.ensure_migrated();
        let canonical =
            self.resolve_scope(params.scope.as_ref(), params.project_path.as_deref())?;
        let lookups: Vec<ProjectTaskLookup<'_>> = params
            .task_ids
            .iter()
            .map(|raw| ProjectTaskLookup::parse_flexible(raw))
            .collect::<ProjectTaskResult<Vec<_>>>()?;
        let root = tasks_root(&self.home)?;
        let json_path = scope_json_path(&root, &canonical);
        if !regular_file_exists(&json_path)? {
            return missing_reorder_result(canonical, &lookups);
        }
        let lock_path = scope_lock_path(&root, &canonical);
        with_task_file_lock(&lock_path, || {
            reorder_scope_locked(&json_path, &canonical, params.status, &lookups, now)
        })
    }

    pub fn delete(
        &self,
        params: &ProjectTaskDeleteParams,
    ) -> ProjectTaskResult<(ProjectTaskDeleteResult, Vec<ProjectTask>)> {
        self.ensure_migrated();
        let canonical =
            self.resolve_scope(params.scope.as_ref(), params.project_path.as_deref())?;
        let lookup = ProjectTaskLookup::parse_flexible(&params.task_id)?;
        let root = tasks_root(&self.home)?;
        let json_path = scope_json_path(&root, &canonical);
        if !regular_file_exists(&json_path)? {
            return Err(not_found_error(lookup));
        }
        let lock_path = scope_lock_path(&root, &canonical);
        with_task_file_lock(&lock_path, || {
            delete_task_locked(&json_path, &canonical, lookup)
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
        self.ensure_migrated();
        let canonical =
            self.resolve_scope(params.scope.as_ref(), params.project_path.as_deref())?;
        let lookup = ProjectTaskLookup::parse_flexible(&params.task_id)?;
        let session = validate_project_task_linked_session(&ProjectTaskLinkedSession {
            session_id: params.session_id.clone(),
            worktree_path: params.worktree_path.clone(),
            branch: params.branch.clone(),
        })
        .map_err(ProjectTaskError::invalid)?;
        let advance = params.advance_to_in_progress;
        self.mutate_existing_scope(&canonical, |disk| {
            let idx = find_task_index(&disk.tasks, lookup)?;
            let task_id = disk.tasks[idx].id.clone();
            let mut changed = upsert_linked_session(&mut disk.tasks[idx].linked_sessions, session);
            if advance && disk.tasks[idx].status == ProjectTaskStatus::Todo {
                move_task_to_status(&mut disk.tasks, idx, ProjectTaskStatus::InProgress);
                changed = true;
            }
            finalize_mutated_task(
                &mut disk.tasks,
                &task_id,
                changed,
                now,
                "linked task missing after sort",
            )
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
        self.ensure_migrated();
        let canonical =
            self.resolve_scope(params.scope.as_ref(), params.project_path.as_deref())?;
        let lookup = ProjectTaskLookup::parse_flexible(&params.task_id)?;
        let session_id = params.session_id.0.trim();
        if session_id.is_empty() {
            return Err(ProjectTaskError::invalid("关联会话的 session_id 不能为空"));
        }
        let target_id = ThreadId(session_id.to_owned());
        self.mutate_existing_scope(&canonical, |disk| {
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

    pub fn list_all_scopes_with_errors(&self) -> ProjectTaskResult<AllScopesListing> {
        self.ensure_migrated();
        let (listing, _) = self.list_all_scopes_inner()?;
        Ok(listing)
    }

    fn list_all_scopes_inner(&self) -> ProjectTaskResult<(AllScopesListing, usize)> {
        let root = tasks_root(&self.home)?;
        let scope_files = collect_scope_files(&root)?;
        let mut all = Vec::new();
        let mut errors = Vec::new();
        let mut loaded_scopes = 0_usize;
        for (key, path) in scope_files {
            let lock_path = lock_path_for_key(&root, &key);
            match with_task_file_lock(&lock_path, || read_tasks_file_outcome(&path)) {
                Ok(DiskFileRead::Active(disk)) => {
                    loaded_scopes += 1;
                    all.extend(disk.tasks);
                }
                Ok(DiskFileRead::Missing | DiskFileRead::RetiredGroup) => {}
                Err(err) => {
                    eprintln!(
                        "chui: failed to read task scope file {}: {}",
                        path.display(),
                        err.message
                    );
                    errors.push(ScopeReadError { path, error: err });
                }
            }
        }
        sort_tasks(&mut all);
        Ok((AllScopesListing { tasks: all, errors }, loaded_scopes))
    }

    fn list_all_scopes(&self) -> ProjectTaskResult<Vec<ProjectTask>> {
        let (listing, loaded_scopes) = self.list_all_scopes_inner()?;
        if loaded_scopes == 0 && !listing.errors.is_empty() {
            let details: Vec<String> = listing
                .errors
                .iter()
                .map(|item| format!("{}: {}", item.path.display(), item.error.message))
                .collect();
            return Err(ProjectTaskError::internal(format!(
                "读取任务范围文件失败：{}",
                details.join("；")
            )));
        }
        Ok(listing.tasks)
    }

    fn read_scope_tasks_by_canonical(
        &self,
        canonical: &TaskScope,
    ) -> ProjectTaskResult<Vec<ProjectTask>> {
        let root = tasks_root(&self.home)?;
        let json_path = scope_json_path(&root, canonical);
        if !regular_file_exists(&json_path)? {
            return Ok(Vec::new());
        }
        let lock_path = scope_lock_path(&root, canonical);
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
        canonical: &TaskScope,
        lookup: ProjectTaskLookup<'_>,
    ) -> ProjectTaskResult<ProjectTask> {
        let root = tasks_root(&self.home)?;
        let json_path = scope_json_path(&root, canonical);
        if !regular_file_exists(&json_path)? {
            return Err(not_found_error(lookup));
        }
        let lock_path = scope_lock_path(&root, canonical);
        with_task_file_lock(&lock_path, || {
            let disk = read_tasks_file(&json_path)?.ok_or_else(|| not_found_error(lookup))?;
            let idx = find_task_index(&disk.tasks, lookup)?;
            Ok(disk.tasks[idx].clone())
        })
    }

    fn mutate_scope(
        &self,
        canonical: &TaskScope,
        work: impl FnOnce(&mut ProjectTasksDiskFile) -> ProjectTaskResult<(ProjectTask, bool)>,
    ) -> ProjectTaskResult<ProjectTaskMutation> {
        self.mutate_scope_inner(canonical, true, work)
    }

    fn mutate_existing_scope(
        &self,
        canonical: &TaskScope,
        work: impl FnOnce(&mut ProjectTasksDiskFile) -> ProjectTaskResult<(ProjectTask, bool)>,
    ) -> ProjectTaskResult<ProjectTaskMutation> {
        self.mutate_scope_inner(canonical, false, work)
    }

    fn prepare_scope_paths(
        &self,
        canonical: &TaskScope,
        create_if_missing: bool,
    ) -> ProjectTaskResult<(PathBuf, PathBuf)> {
        let root = if create_if_missing {
            ensure_tasks_root(&self.home)?
        } else {
            tasks_root(&self.home)?
        };
        let json_path = scope_json_path(&root, canonical);
        if !create_if_missing && !regular_file_exists(&json_path)? {
            return Err(scope_not_found_error(canonical));
        }
        Ok((json_path, scope_lock_path(&root, canonical)))
    }

    fn mutate_scope_inner(
        &self,
        canonical: &TaskScope,
        create_if_missing: bool,
        work: impl FnOnce(&mut ProjectTasksDiskFile) -> ProjectTaskResult<(ProjectTask, bool)>,
    ) -> ProjectTaskResult<ProjectTaskMutation> {
        let (json_path, lock_path) = self.prepare_scope_paths(canonical, create_if_missing)?;
        with_task_file_lock(&lock_path, || {
            let mut disk = load_scope_for_mutation(&json_path, canonical, create_if_missing)?;
            let (task, changed) = work(&mut disk)?;
            if changed {
                write_tasks_file(&json_path, &disk)?;
            }
            Ok(ProjectTaskMutation {
                scope: canonical.clone(),
                project_path: canonical.project_path().map(str::to_owned),
                task,
                tasks: disk.tasks,
                changed,
            })
        })
    }
}

fn collect_raw_list_scopes(params: &ProjectTaskListParams) -> Option<Vec<TaskScope>> {
    if params.scope.is_none()
        && params.scopes.is_none()
        && params.project_path.is_none()
        && params.project_paths.is_none()
    {
        return None;
    }
    let mut raw_scopes = Vec::new();
    if let Some(single) = &params.scope {
        raw_scopes.push(single.clone());
    }
    if let Some(many) = &params.scopes {
        raw_scopes.extend(many.iter().cloned());
    }
    if let Some(single_path) = &params.project_path {
        raw_scopes.push(TaskScope::Project {
            project_path: single_path.clone(),
        });
    }
    if let Some(many_paths) = &params.project_paths {
        raw_scopes.extend(
            many_paths
                .iter()
                .cloned()
                .map(|project_path| TaskScope::Project { project_path }),
        );
    }
    Some(raw_scopes)
}

fn scope_not_found_error(canonical: &TaskScope) -> ProjectTaskError {
    ProjectTaskError::not_found(format!("归属 {} 下不存在任务", scope_display(canonical)))
}

fn load_scope_for_mutation(
    json_path: &Path,
    canonical: &TaskScope,
    create_if_missing: bool,
) -> ProjectTaskResult<ProjectTasksDiskFile> {
    match read_tasks_file(json_path)? {
        Some(disk) => Ok(disk),
        None if create_if_missing => Ok(ProjectTasksDiskFile::empty(canonical.clone())),
        None => Err(scope_not_found_error(canonical)),
    }
}

fn move_task_to_status(tasks: &mut [ProjectTask], idx: usize, next_status: ProjectTaskStatus) {
    let old_status = tasks[idx].status;
    let next_order = next_order_for_status(tasks, next_status);
    tasks[idx].status = next_status;
    tasks[idx].order = next_order;
    densify_status_column(tasks, old_status);
    densify_status_column(tasks, next_status);
}

fn finalize_mutated_task(
    tasks: &mut [ProjectTask],
    task_id: &str,
    changed: bool,
    now: u64,
    missing_msg: &str,
) -> ProjectTaskResult<(ProjectTask, bool)> {
    if changed {
        if let Some(task) = tasks.iter_mut().find(|item| item.id == task_id) {
            task.updated_at = now.max(task.updated_at);
        }
        sort_tasks(tasks);
    }
    let updated_task = tasks
        .iter()
        .find(|item| item.id == task_id)
        .cloned()
        .ok_or_else(|| ProjectTaskError::internal(missing_msg))?;
    Ok((updated_task, changed))
}

fn missing_reorder_result(
    canonical: TaskScope,
    lookups: &[ProjectTaskLookup<'_>],
) -> ProjectTaskResult<ProjectTaskReorderResult> {
    if lookups.is_empty() {
        Ok(ProjectTaskReorderResult {
            scope: canonical,
            tasks: Vec::new(),
            changed: false,
        })
    } else {
        Err(not_found_error(lookups[0]))
    }
}

fn reorder_scope_locked(
    json_path: &Path,
    canonical: &TaskScope,
    status: ProjectTaskStatus,
    lookups: &[ProjectTaskLookup<'_>],
    now: u64,
) -> ProjectTaskResult<ProjectTaskReorderResult> {
    let Some(mut disk) = read_tasks_file(json_path)? else {
        return missing_reorder_result(canonical.clone(), lookups);
    };
    let changed = apply_reorder(&mut disk.tasks, status, lookups, now)?;
    sort_tasks(&mut disk.tasks);
    if changed {
        write_tasks_file(json_path, &disk)?;
    }
    Ok(ProjectTaskReorderResult {
        scope: canonical.clone(),
        tasks: disk.tasks,
        changed,
    })
}

fn delete_task_locked(
    json_path: &Path,
    canonical: &TaskScope,
    lookup: ProjectTaskLookup<'_>,
) -> ProjectTaskResult<(ProjectTaskDeleteResult, Vec<ProjectTask>)> {
    let mut disk = read_tasks_file(json_path)?.ok_or_else(|| not_found_error(lookup))?;
    let idx = find_task_index(&disk.tasks, lookup)?;
    let removed = disk.tasks.remove(idx);
    densify_status_column(&mut disk.tasks, removed.status);
    sort_tasks(&mut disk.tasks);
    write_tasks_file(json_path, &disk)?;
    Ok((
        ProjectTaskDeleteResult {
            scope: canonical.clone(),
            project_path: canonical.project_path().map(str::to_owned),
            task_id: removed.id,
            number: removed.number,
        },
        disk.tasks,
    ))
}

fn collect_legacy_bot_dirs(bots_dir: &Path) -> ProjectTaskResult<Vec<PathBuf>> {
    let entries = match fs::read_dir(bots_dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err.into()),
    };
    let mut candidates = Vec::new();
    for entry in entries {
        let Ok(entry) = entry else { continue };
        let dir = entry.path();
        if !is_regular_dir_non_symlink(&dir) {
            continue;
        }
        if is_regular_non_symlink(&dir.join(LEGACY_ITEMS_FILENAME))
            && is_regular_non_symlink(&dir.join("bot.json"))
        {
            candidates.push(dir);
        }
    }
    candidates.sort();
    Ok(candidates)
}

fn is_regular_dir_non_symlink(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| !meta.file_type().is_symlink() && meta.is_dir())
}

fn collect_scope_files(root: &Path) -> ProjectTaskResult<Vec<(String, PathBuf)>> {
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err.into()),
    };
    let mut out = Vec::new();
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
        out.push((key.to_owned(), entry.path()));
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

#[derive(Deserialize)]
struct LegacyBotItemsFile {
    #[serde(default)]
    items: Vec<LegacyBotItem>,
}

#[derive(Deserialize)]
struct LegacyBotItem {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    title: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    done_means: Option<String>,
    #[serde(default)]
    status: String,
    #[serde(default)]
    wait_note: Option<String>,
    #[serde(default)]
    chat_session_id: Option<String>,
    #[serde(default)]
    links: Vec<LegacyBotItemLink>,
    #[serde(default)]
    close_note: Option<String>,
    #[serde(default)]
    created_at: u64,
    #[serde(default)]
    updated_at: u64,
}

#[derive(Deserialize)]
struct LegacyBotItemLink {
    #[serde(default)]
    kind: String,
    #[serde(default)]
    target: String,
}

struct MigratedTaskSeed {
    id: String,
    title: String,
    description: String,
    status: ProjectTaskStatus,
    linked_sessions: Vec<ProjectTaskLinkedSession>,
    created_by: ProjectTaskCreator,
    created_at: u64,
    updated_at: u64,
}

fn migrated_task_id(
    bot_id: &str,
    item: &LegacyBotItem,
    index: usize,
    id_counts: &mut HashMap<String, usize>,
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"tiechui-legacy-bot-item-v1\0");
    hasher.update(bot_id.as_bytes());
    hasher.update(b"\0");
    if let Some(legacy_id) = item.id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        let occ = id_counts
            .entry(legacy_id.to_owned())
            .and_modify(|count| *count += 1)
            .or_insert(0);
        hasher.update(b"id:");
        hasher.update(legacy_id.as_bytes());
        if *occ > 0 {
            hasher.update(b"#");
            hasher.update(occ.to_string().as_bytes());
        }
    } else {
        hasher.update(b"idx:");
        hasher.update(index.to_string().as_bytes());
        hasher.update(b"\0");
        hasher.update(item.title.as_bytes());
        hasher.update(b"\0");
        hasher.update(item.created_at.to_le_bytes());
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(16);
    for byte in &digest[..8] {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    format!("task-mig-{hex}")
}

fn is_regular_non_symlink(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| !meta.file_type().is_symlink() && meta.is_file())
}

fn read_legacy_entity_id(path: &Path) -> Option<String> {
    let bytes = fs::read(path).ok()?;
    let value: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    value
        .get("id")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn truncate_chars(raw: &str, max_chars: usize) -> String {
    if raw.chars().count() <= max_chars {
        return raw.to_owned();
    }
    raw.chars().take(max_chars).collect()
}

fn map_legacy_status(raw: &str) -> ProjectTaskStatus {
    match raw.trim() {
        "planned" => ProjectTaskStatus::Todo,
        "working" => ProjectTaskStatus::InProgress,
        "waiting" | "needs_you" => ProjectTaskStatus::InReview,
        "done" => ProjectTaskStatus::Done,
        "canceled" => ProjectTaskStatus::Canceled,
        _ => ProjectTaskStatus::Todo,
    }
}

fn merge_legacy_description(item: &LegacyBotItem) -> String {
    let mut parts = Vec::new();
    if let Some(desc) = item
        .description
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        parts.push(desc.to_owned());
    }
    if let Some(done) = item
        .done_means
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        parts.push(format!("### 完成标准\n{done}"));
    }
    if let Some(wait) = item
        .wait_note
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        parts.push(format!("### 等待说明\n{wait}"));
    }
    if let Some(close) = item
        .close_note
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        parts.push(format!("### 关闭说明\n{close}"));
    }
    truncate_chars(&parts.join("\n\n"), PROJECT_TASK_DESCRIPTION_MAX_CHARS)
}

fn legacy_item_linked_sessions(item: &LegacyBotItem) -> Vec<ProjectTaskLinkedSession> {
    let mut linked_sessions: Vec<ProjectTaskLinkedSession> = Vec::new();
    let mut push_session = |raw_sid: &str| {
        let trimmed = raw_sid.trim();
        if trimmed.is_empty() {
            return;
        }
        let tid = ThreadId(trimmed.to_owned());
        if !linked_sessions.iter().any(|s| s.session_id == tid) {
            linked_sessions.push(ProjectTaskLinkedSession {
                session_id: tid,
                worktree_path: None,
                branch: None,
            });
        }
    };
    if let Some(sid) = item.chat_session_id.as_deref() {
        push_session(sid);
    }
    for link in &item.links {
        if link.kind == "session" {
            push_session(&link.target);
        }
    }
    linked_sessions
}

fn convert_legacy_bot_item(
    bot_id: &str,
    item: &LegacyBotItem,
    index: usize,
    id_counts: &mut HashMap<String, usize>,
) -> MigratedTaskSeed {
    let id = migrated_task_id(bot_id, item, index, id_counts);
    let trimmed_title = item.title.trim();
    let title = if trimmed_title.is_empty() {
        "未命名事项".to_owned()
    } else {
        truncate_chars(trimmed_title, PROJECT_TASK_TITLE_MAX_CHARS)
    };
    let description = merge_legacy_description(item);
    let status = map_legacy_status(&item.status);
    let linked_sessions = legacy_item_linked_sessions(item);
    let created_by = match item
        .chat_session_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(sid) => ProjectTaskCreator::Agent {
            session_id: ThreadId(sid.to_owned()),
            runtime: "chui".to_owned(),
            bot_id: Some(bot_id.to_owned()),
        },
        None => ProjectTaskCreator::User,
    };
    let fallback_now = now_ms();
    let created_at = if item.created_at > 0 {
        item.created_at
    } else {
        fallback_now
    };
    let updated_at = item.updated_at.max(created_at);
    MigratedTaskSeed {
        id,
        title,
        description,
        status,
        linked_sessions,
        created_by,
        created_at,
        updated_at,
    }
}

fn next_migrated_backup_path(bot_dir: &Path) -> PathBuf {
    let base = bot_dir.join("items.json.migrated.bak");
    if fs::symlink_metadata(&base).is_err() {
        return base;
    }
    let ts = now_ms();
    let dated = bot_dir.join(format!("items.json.migrated-{ts}.bak"));
    if fs::symlink_metadata(&dated).is_err() {
        return dated;
    }
    let mut idx = 1_u32;
    loop {
        let candidate = bot_dir.join(format!("items.json.migrated-{ts}-{idx}.bak"));
        if fs::symlink_metadata(&candidate).is_err() {
            return candidate;
        }
        idx = idx.saturating_add(1);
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
    let labels = params
        .labels
        .as_deref()
        .map(validate_project_task_labels)
        .transpose()
        .map_err(ProjectTaskError::invalid)?
        .unwrap_or_default();
    let steps = params
        .steps
        .as_deref()
        .map(validate_project_task_step_inputs)
        .transpose()
        .map_err(ProjectTaskError::invalid)?
        .unwrap_or_default();
    let created_by = params
        .created_by
        .as_ref()
        .map(validate_project_task_creator)
        .transpose()
        .map_err(ProjectTaskError::invalid)?
        .unwrap_or(ProjectTaskCreator::User);
    let linked_sessions = params
        .linked_sessions
        .as_deref()
        .map(validate_project_task_linked_sessions)
        .transpose()
        .map_err(ProjectTaskError::invalid)?
        .unwrap_or_default();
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

fn replace_if_changed<T: PartialEq + Clone>(slot: &mut T, next: Option<&T>) -> bool {
    if let Some(value) = next
        && slot != value
    {
        *slot = value.clone();
        return true;
    }
    false
}

fn apply_metadata_patch(task: &mut ProjectTask, patch: &ValidatedUpdate) -> bool {
    let mut changed = false;
    changed |= replace_if_changed(&mut task.title, patch.title.as_ref());
    changed |= replace_if_changed(&mut task.description, patch.description.as_ref());
    changed |= replace_if_changed(&mut task.priority, patch.priority.as_ref());
    changed |= replace_if_changed(&mut task.labels, patch.labels.as_ref());
    if let Some(raw_steps) = &patch.steps {
        let next_steps = materialize_steps(raw_steps);
        if task.steps != next_steps {
            task.steps = next_steps;
            changed = true;
        }
    }
    changed
}

fn resolve_unique_reorder_indices(
    tasks: &[ProjectTask],
    lookups: &[ProjectTaskLookup<'_>],
) -> ProjectTaskResult<(Vec<usize>, HashSet<usize>)> {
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
    Ok((selected_indices, selected_set))
}

fn apply_selected_reorder(
    tasks: &mut [ProjectTask],
    target_status: ProjectTaskStatus,
    selected_indices: &[usize],
    now: u64,
) -> (HashSet<ProjectTaskStatus>, bool) {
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
    (touched_source_statuses, changed)
}

fn apply_reorder(
    tasks: &mut [ProjectTask],
    target_status: ProjectTaskStatus,
    lookups: &[ProjectTaskLookup<'_>],
    now: u64,
) -> ProjectTaskResult<bool> {
    let (selected_indices, selected_set) = resolve_unique_reorder_indices(tasks, lookups)?;

    let mut remaining_in_target: Vec<usize> = tasks
        .iter()
        .enumerate()
        .filter(|(idx, task)| task.status == target_status && !selected_set.contains(idx))
        .map(|(idx, _)| idx)
        .collect();
    remaining_in_target.sort_by(|&a, &b| task_column_cmp(&tasks[a], &tasks[b]));

    let (touched_source_statuses, mut changed) =
        apply_selected_reorder(tasks, target_status, &selected_indices, now);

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
        a.scope
            .sort_key()
            .cmp(&b.scope.sort_key())
            .then_with(|| a.status.sort_rank().cmp(&b.status.sort_rank()))
            .then_with(|| task_column_cmp(a, b))
    });
}

fn scope_display(scope: &TaskScope) -> String {
    match scope {
        TaskScope::Project { project_path } => format!("项目 {project_path}"),
        TaskScope::Bot { bot_id } => format!("Bot {bot_id}"),
    }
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

fn scope_storage_key(scope: &TaskScope) -> String {
    match scope {
        TaskScope::Project { project_path } => {
            let key_path = crate::win_path::path_key(Path::new(project_path));
            format!(
                "{:x}",
                Sha256::digest(key_path.to_string_lossy().as_bytes())
            )
        }
        TaskScope::Bot { bot_id } => format!("bot-{:x}", Sha256::digest(bot_id.as_bytes())),
    }
}

fn scope_json_path(root: &Path, scope: &TaskScope) -> PathBuf {
    root.join(format!("{}.json", scope_storage_key(scope)))
}

fn lock_path_for_key(root: &Path, key: &str) -> PathBuf {
    root.join(format!(".{key}.lock"))
}

fn scope_lock_path(root: &Path, scope: &TaskScope) -> PathBuf {
    lock_path_for_key(root, &scope_storage_key(scope))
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

fn read_tasks_file_outcome(path: &Path) -> ProjectTaskResult<DiskFileRead> {
    if !regular_file_exists(path)? {
        return Ok(DiskFileRead::Missing);
    }
    let bytes = fs::read(path)?;
    match decode_disk_file(&bytes).map_err(ProjectTaskError::internal)? {
        DecodedDiskFile::Active(disk) => Ok(DiskFileRead::Active(disk)),
        DecodedDiskFile::RetiredGroup { .. } => Ok(DiskFileRead::RetiredGroup),
    }
}

fn read_tasks_file(path: &Path) -> ProjectTaskResult<Option<ProjectTasksDiskFile>> {
    match read_tasks_file_outcome(path)? {
        DiskFileRead::Active(disk) => Ok(Some(disk)),
        DiskFileRead::Missing => Ok(None),
        DiskFileRead::RetiredGroup => Err(ProjectTaskError::internal(format!(
            "{} 是已下线的群聊任务文件",
            path.display()
        ))),
    }
}

pub fn validate_tasks_disk_file(path: &Path) -> std::result::Result<(), String> {
    let bytes = fs::read(path).map_err(|err| err.to_string())?;
    let next_number = match decode_disk_file(&bytes) {
        Ok(DecodedDiskFile::Active(disk)) => disk.next_number,
        Ok(DecodedDiskFile::RetiredGroup { next_number }) => next_number,
        Err(_) => return Err("invalid project tasks schema".into()),
    };
    if next_number == 0 {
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
mod tests {
    use std::collections::BTreeMap;
    use std::process::Command;

    use serde_json::json;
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

    fn project_create(project: &str, title: &str) -> ProjectTaskCreateParams {
        ProjectTaskCreateParams {
            scope: None,
            project_path: Some(project.to_owned()),
            title: title.to_owned(),
            description: None,
            status: None,
            priority: None,
            labels: None,
            steps: None,
            created_by: None,
            linked_sessions: None,
        }
    }

    #[test]
    fn project_task_store_crud_monotonic_numbers_and_permissions() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let project = tmp.path().join("repo");
        fs::create_dir_all(&project).unwrap();
        let store = ProjectTaskStore::new(home.clone());
        let proj = project.display().to_string();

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
                    scope: None,
                    project_path: Some(proj.clone()),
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
        assert_eq!(
            m1.task.scope,
            TaskScope::Project {
                project_path: m1.task.project_path.clone().unwrap()
            }
        );

        #[cfg(unix)]
        {
            assert_mode(&home.join("tasks"), 0o700);
            let task_file = store.project_file_path(&proj).unwrap();
            assert_mode(&task_file, 0o600);
        }
        assert_eq!(fs::read_dir(&project).unwrap().count(), 0);

        let fetched_by_id = store
            .get(&ProjectTaskGetParams {
                scope: None,
                project_path: Some(proj.clone()),
                task_id: Some(m1.task.id.clone()),
                number: None,
            })
            .unwrap();
        assert_eq!(fetched_by_id, m1.task);
        let fetched_by_num = store
            .get(&ProjectTaskGetParams {
                scope: None,
                project_path: Some(proj.clone()),
                task_id: None,
                number: Some(1),
            })
            .unwrap();
        assert_eq!(fetched_by_num, m1.task);

        let updated = store
            .update_at(
                &ProjectTaskUpdateParams {
                    scope: None,
                    project_path: Some(proj.clone()),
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
                scope: None,
                project_path: Some(proj.clone()),
                task_id: m1.task.id.clone(),
            })
            .unwrap();
        assert_eq!(deleted.number, 1);
        assert!(remaining.is_empty());

        let m2 = store
            .create_at(&project_create(&proj, "第二条任务"), 3000)
            .unwrap();
        assert_eq!(m2.task.number, 2);
    }

    #[test]
    fn project_task_store_supports_bot_scope_and_legacy_disk_compat() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let project = tmp.path().join("repo");
        fs::create_dir_all(&project).unwrap();
        let store = ProjectTaskStore::new(home.clone());
        let proj = store
            .normalize_project_path(&project.display().to_string())
            .unwrap();

        let legacy_file = store.project_file_path(&proj).unwrap();
        tiechui_config::private::create_dir_all(legacy_file.parent().unwrap()).unwrap();
        fs::write(
            &legacy_file,
            json!({
                "format_version": 1,
                "project_path": proj,
                "next_number": 2,
                "tasks": [
                    {
                        "id": "task-legacy-1",
                        "number": 1,
                        "project_path": proj,
                        "order": 0,
                        "title": "历史格式项目任务",
                        "description": "不含 scope 字段",
                        "status": "todo",
                        "priority": "medium",
                        "labels": [],
                        "steps": [],
                        "linked_sessions": [],
                        "created_by": { "kind": "user" },
                        "source": "local",
                        "external_ref": null,
                        "created_at": 100,
                        "updated_at": 100
                    }
                ]
            })
            .to_string(),
        )
        .unwrap();
        validate_tasks_disk_file(&legacy_file).unwrap();

        let legacy_loaded = store
            .list(&ProjectTaskListParams {
                project_path: Some(proj.clone()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(legacy_loaded.len(), 1);
        assert_eq!(
            legacy_loaded[0].scope,
            TaskScope::Project {
                project_path: proj.clone()
            }
        );
        assert_eq!(
            legacy_loaded[0].project_path.as_deref(),
            Some(proj.as_str())
        );

        let bot_scope = TaskScope::Bot {
            bot_id: "bot-alpha".into(),
        };
        let bot_mut = store
            .create_at(
                &ProjectTaskCreateParams {
                    scope: Some(bot_scope.clone()),
                    project_path: None,
                    title: "Bot 巡检任务".into(),
                    description: Some("每周检查依赖".into()),
                    status: Some(ProjectTaskStatus::Todo),
                    priority: Some(ProjectTaskPriority::High),
                    labels: None,
                    steps: None,
                    created_by: Some(ProjectTaskCreator::Agent {
                        session_id: ThreadId("sess-bot-1".into()),
                        runtime: "chui".into(),
                        bot_id: Some("bot-alpha".into()),
                    }),
                    linked_sessions: Some(vec![ProjectTaskLinkedSession {
                        session_id: ThreadId("sess-bot-1".into()),
                        worktree_path: None,
                        branch: None,
                    }]),
                },
                500,
            )
            .unwrap();
        assert_eq!(bot_mut.scope, bot_scope);
        assert_eq!(bot_mut.project_path, None);
        assert_eq!(bot_mut.task.scope, bot_scope);
        assert_eq!(bot_mut.task.project_path, None);
        assert_eq!(bot_mut.task.number, 1);

        let bot_file = store.scope_file_path(&bot_scope).unwrap();
        assert!(
            bot_file
                .file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .starts_with("bot-")
        );
        validate_tasks_disk_file(&bot_file).unwrap();

        let all = store.list(&ProjectTaskListParams::default()).unwrap();
        assert_eq!(all.len(), 2);
        let scoped = store
            .list(&ProjectTaskListParams {
                scopes: Some(vec![bot_scope.clone()]),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(scoped.len(), 1);

        let conflicting = store
            .create(&ProjectTaskCreateParams {
                scope: Some(bot_scope),
                project_path: Some(proj),
                title: "冲突参数".into(),
                description: None,
                status: None,
                priority: None,
                labels: None,
                steps: None,
                created_by: None,
                linked_sessions: None,
            })
            .unwrap_err();
        assert_eq!(conflicting.kind, ProjectTaskErrorKind::InvalidInput);
    }

    #[test]
    fn project_task_store_skips_legacy_bot_group_files_and_ignores_group_origin_without_modifying_disk()
     {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let project = tmp.path().join("repo");
        fs::create_dir_all(&project).unwrap();
        let store = ProjectTaskStore::new(home.clone());
        let proj = store
            .normalize_project_path(&project.display().to_string())
            .unwrap();

        let tasks_dir = tasks_root(&home).unwrap();
        tiechui_config::private::create_dir_all(&tasks_dir).unwrap();

        let legacy_group_file = tasks_dir.join("group-legacy-release.json");
        let legacy_group_raw = json!({
            "format_version": 1,
            "scope": { "kind": "bot_group", "group_id": "bg-release" },
            "next_number": 2,
            "tasks": [
                {
                    "id": "task-group-1",
                    "number": 1,
                    "scope": { "kind": "bot_group", "group_id": "bg-release" },
                    "order": 0,
                    "title": "已下线群聊任务",
                    "description": "",
                    "status": "in_progress",
                    "priority": "high",
                    "labels": [],
                    "steps": [],
                    "linked_sessions": [],
                    "group_origin": { "group_id": "bg-release", "thread_id": "gt-1" },
                    "created_by": { "kind": "user" },
                    "source": "local",
                    "external_ref": null,
                    "created_at": 100,
                    "updated_at": 100
                }
            ]
        })
        .to_string();
        fs::write(&legacy_group_file, &legacy_group_raw).unwrap();

        let only_group_listing = store.list_all_scopes_with_errors().unwrap();
        assert!(only_group_listing.tasks.is_empty());
        assert!(only_group_listing.errors.is_empty());
        assert!(
            store
                .list(&ProjectTaskListParams::default())
                .unwrap()
                .is_empty()
        );
        validate_tasks_disk_file(&legacy_group_file).unwrap();

        let proj_file = store.project_file_path(&proj).unwrap();
        let proj_raw = json!({
            "format_version": 1,
            "scope": { "kind": "project", "project_path": proj },
            "project_path": proj,
            "next_number": 2,
            "tasks": [
                {
                    "id": "task-proj-origin-1",
                    "number": 1,
                    "scope": { "kind": "project", "project_path": proj },
                    "project_path": proj,
                    "order": 0,
                    "title": "带历史群来源的项目任务",
                    "description": "",
                    "status": "todo",
                    "priority": "medium",
                    "labels": [],
                    "steps": [],
                    "linked_sessions": [],
                    "group_origin": { "group_id": "bg-release", "thread_id": "gt-1" },
                    "created_by": { "kind": "user" },
                    "source": "local",
                    "external_ref": null,
                    "created_at": 200,
                    "updated_at": 200
                }
            ]
        })
        .to_string();
        fs::write(&proj_file, &proj_raw).unwrap();
        validate_tasks_disk_file(&proj_file).unwrap();

        let bot_scope = TaskScope::Bot {
            bot_id: "bot-alpha".into(),
        };
        let bot_file = store.scope_file_path(&bot_scope).unwrap();
        let bot_raw = json!({
            "format_version": 1,
            "scope": { "kind": "bot", "bot_id": "bot-alpha" },
            "next_number": 2,
            "tasks": [
                {
                    "id": "task-bot-origin-1",
                    "number": 1,
                    "scope": { "kind": "bot", "bot_id": "bot-alpha" },
                    "order": 0,
                    "title": "带历史群来源的 Bot 任务",
                    "description": "",
                    "status": "todo",
                    "priority": "low",
                    "labels": [],
                    "steps": [],
                    "linked_sessions": [],
                    "group_origin": { "group_id": "bg-release" },
                    "created_by": { "kind": "user" },
                    "source": "local",
                    "external_ref": null,
                    "created_at": 300,
                    "updated_at": 300
                }
            ]
        })
        .to_string();
        fs::write(&bot_file, &bot_raw).unwrap();
        validate_tasks_disk_file(&bot_file).unwrap();

        let listed = store.list_all_scopes_with_errors().unwrap();
        assert!(listed.errors.is_empty());
        assert_eq!(listed.tasks.len(), 2);
        assert_eq!(listed.tasks[0].id, "task-proj-origin-1");
        assert_eq!(listed.tasks[0].title, "带历史群来源的项目任务");
        assert_eq!(listed.tasks[1].id, "task-bot-origin-1");
        assert_eq!(listed.tasks[1].title, "带历史群来源的 Bot 任务");

        assert_eq!(
            fs::read_to_string(&legacy_group_file).unwrap(),
            legacy_group_raw
        );
        assert_eq!(fs::read_to_string(&proj_file).unwrap(), proj_raw);
        assert_eq!(fs::read_to_string(&bot_file).unwrap(), bot_raw);
    }

    #[test]
    fn project_task_store_migrates_legacy_bot_items_once_with_backup() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let bot_dir = home.join("bots/helper");
        let empty_bot_dir = home.join("bots/empty-bot");
        fs::create_dir_all(&bot_dir).unwrap();
        fs::create_dir_all(&empty_bot_dir).unwrap();

        fs::write(
            bot_dir.join("bot.json"),
            json!({ "id": "bot-helper", "name": "Helper", "slug": "helper" }).to_string(),
        )
        .unwrap();
        fs::write(
            empty_bot_dir.join("bot.json"),
            json!({ "id": "bot-empty", "name": "Empty", "slug": "empty-bot" }).to_string(),
        )
        .unwrap();

        fs::write(
            empty_bot_dir.join("items.json"),
            json!({ "format_version": 1, "next_number": 1, "next_event_seq": 1, "items": [], "events": [] })
                .to_string(),
        )
        .unwrap();

        let overlong_title = "标".repeat(PROJECT_TASK_TITLE_MAX_CHARS + 20);
        fs::write(
            bot_dir.join("items.json"),
            json!({
                "format_version": 1,
                "next_number": 7,
                "next_event_seq": 10,
                "items": [
                    {
                        "id": "i1",
                        "bot_id": "bot-helper",
                        "number": 1,
                        "title": "   ",
                        "description": "基础描述",
                        "done_means": "全部测试通过",
                        "status": "planned",
                        "wait_note": "等待评审",
                        "close_note": "已结单备注",
                        "chat_session_id": "sess-main-1",
                        "links": [
                            { "kind": "file", "target": "README.md" },
                            { "kind": "session", "target": "sess-sub-1" },
                            { "kind": "session", "target": "sess-main-1" }
                        ],
                        "created_at": 1000,
                        "updated_at": 1500
                    },
                    {
                        "id": "i2",
                        "bot_id": "bot-helper",
                        "number": 2,
                        "title": overlong_title,
                        "status": "working",
                        "created_at": 2000,
                        "updated_at": 2100
                    },
                    {
                        "id": "i3",
                        "bot_id": "bot-helper",
                        "number": 3,
                        "title": "等待外部",
                        "status": "waiting",
                        "wait_note": "等 CI",
                        "group_origin": { "group_id": "bg-deleted", "thread_id": "gt-old" },
                        "created_at": 3000,
                        "updated_at": 3100
                    },
                    {
                        "id": "i4",
                        "bot_id": "bot-helper",
                        "number": 4,
                        "title": "已完成事项",
                        "status": "done",
                        "created_at": 5000,
                        "updated_at": 5500
                    },
                    {
                        "id": "i5",
                        "bot_id": "bot-helper",
                        "number": 5,
                        "title": "已取消事项",
                        "status": "canceled",
                        "close_note": "需求变更",
                        "created_at": 6000,
                        "updated_at": 6200
                    }
                ],
                "events": []
            })
            .to_string(),
        )
        .unwrap();

        let store = ProjectTaskStore::new(home.clone());
        let all = store.list(&ProjectTaskListParams::default()).unwrap();
        assert_eq!(all.len(), 5);
        assert!(!bot_dir.join("items.json").exists());
        assert!(bot_dir.join("items.json.migrated.bak").is_file());
        assert!(!empty_bot_dir.join("items.json").exists());
        assert!(empty_bot_dir.join("items.json.migrated.bak").is_file());

        let bot_tasks = store
            .list(&ProjectTaskListParams {
                scope: Some(TaskScope::Bot {
                    bot_id: "bot-helper".into(),
                }),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(bot_tasks.len(), 5);

        let t_planned = bot_tasks
            .iter()
            .find(|t| t.status == ProjectTaskStatus::Todo)
            .unwrap();
        assert_eq!(t_planned.title, "未命名事项");
        assert!(t_planned.description.contains("基础描述"));
        assert!(t_planned.description.contains("### 完成标准\n全部测试通过"));
        assert!(t_planned.description.contains("### 等待说明\n等待评审"));
        assert!(t_planned.description.contains("### 关闭说明\n已结单备注"));
        assert_eq!(t_planned.created_at, 1000);
        assert_eq!(t_planned.updated_at, 1500);
        assert_eq!(
            t_planned.created_by,
            ProjectTaskCreator::Agent {
                session_id: ThreadId("sess-main-1".into()),
                runtime: "chui".into(),
                bot_id: Some("bot-helper".into()),
            }
        );
        let linked_ids: Vec<&str> = t_planned
            .linked_sessions
            .iter()
            .map(|s| s.session_id.0.as_str())
            .collect();
        assert_eq!(linked_ids, vec!["sess-main-1", "sess-sub-1"]);

        let t_working = bot_tasks
            .iter()
            .find(|t| t.status == ProjectTaskStatus::InProgress)
            .unwrap();
        assert_eq!(
            t_working.title.chars().count(),
            PROJECT_TASK_TITLE_MAX_CHARS
        );
        assert_eq!(t_working.created_by, ProjectTaskCreator::User);

        let t_waiting = bot_tasks
            .iter()
            .find(|t| t.status == ProjectTaskStatus::InReview)
            .unwrap();
        assert_eq!(t_waiting.title, "等待外部");

        assert!(
            bot_tasks
                .iter()
                .any(|t| t.status == ProjectTaskStatus::Done)
        );
        assert!(
            bot_tasks
                .iter()
                .any(|t| t.status == ProjectTaskStatus::Canceled)
        );

        // Second migration call is strictly idempotent.
        assert_eq!(store.migrate_legacy_bot_items().unwrap(), 0);
        let all_again = store.list(&ProjectTaskListParams::default()).unwrap();
        assert_eq!(all_again.len(), 5);
    }

    #[test]
    fn project_task_store_rejects_field_limits_without_truncating() {
        let tmp = tempfile::tempdir().unwrap();
        let store = ProjectTaskStore::new(tmp.path().join("home"));
        let project = tmp.path().join("repo");
        fs::create_dir_all(&project).unwrap();
        let proj = project.display().to_string();

        let base = |title: String| project_create(&proj, &title);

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
                scope: None,
                project_path: Some(proj.clone()),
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
            let mut params = project_create(&proj, title);
            params.status = Some(status);
            store.create_at(&params, now).unwrap().task
        };

        let a = mk("A", ProjectTaskStatus::Todo, 100);
        let b = mk("B", ProjectTaskStatus::Todo, 200);
        let c = mk("C", ProjectTaskStatus::Todo, 300);
        let d = mk("D", ProjectTaskStatus::InProgress, 400);
        let e = mk("E", ProjectTaskStatus::InProgress, 500);
        assert_eq!(e.order, 1);

        let reordered = store
            .reorder_at(
                &ProjectTaskReorderParams {
                    scope: None,
                    project_path: Some(proj.clone()),
                    status: ProjectTaskStatus::Todo,
                    task_ids: vec![c.id.clone(), a.id.clone(), b.id.clone()],
                },
                600,
            )
            .unwrap()
            .tasks;
        let todo_titles: Vec<&str> = reordered
            .iter()
            .filter(|t| t.status == ProjectTaskStatus::Todo)
            .map(|t| t.title.as_str())
            .collect();
        assert_eq!(todo_titles, vec!["C", "A", "B"]);

        let moved = store
            .reorder_at(
                &ProjectTaskReorderParams {
                    scope: None,
                    project_path: Some(proj.clone()),
                    status: ProjectTaskStatus::InProgress,
                    task_ids: vec![b.id.clone(), d.id.clone()],
                },
                700,
            )
            .unwrap()
            .tasks;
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
                    scope: None,
                    project_path: Some(proj.clone()),
                    status: ProjectTaskStatus::Done,
                    task_ids: vec![a.id.clone(), a.id.clone()],
                })
                .is_err()
        );
        assert!(
            store
                .reorder(&ProjectTaskReorderParams {
                    scope: None,
                    project_path: Some(proj),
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
            .create(&project_create(&repo.display().to_string(), "主仓库任务"))
            .unwrap()
            .task;
        let mut p2 = project_create(&wt.path, "Worktree 根目录任务");
        p2.created_by = Some(ProjectTaskCreator::Agent {
            session_id: ThreadId("sess-wt".into()),
            runtime: "chui".into(),
            bot_id: None,
        });
        let t2 = store.create(&p2).unwrap().task;
        let t3 = store
            .create(&project_create(
                &wt_subdir.display().to_string(),
                "Worktree 子目录任务",
            ))
            .unwrap()
            .task;

        assert_eq!(t1.project_path.as_deref(), Some(canonical_repo.as_str()));
        assert_eq!(t2.project_path.as_deref(), Some(canonical_repo.as_str()));
        assert_eq!(t3.project_path.as_deref(), Some(canonical_repo.as_str()));
        assert_eq!((t1.number, t2.number, t3.number), (1, 2, 3));

        #[cfg(unix)]
        {
            let link_path = tmp.path().join("project-symlink");
            std::os::unix::fs::symlink(&repo, &link_path).unwrap();
            let listed_via_link = store
                .list(&ProjectTaskListParams {
                    project_path: Some(link_path.display().to_string()),
                    ..Default::default()
                })
                .unwrap();
            assert_eq!(listed_via_link.len(), 3);
        }

        let listed_via_wt = store
            .list(&ProjectTaskListParams {
                project_path: Some(wt.path),
                ..Default::default()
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

        let mut p = project_create(&proj, "关联会话测试");
        p.status = Some(ProjectTaskStatus::Todo);
        let task = store.create_at(&p, 100).unwrap().task;

        let linked_no_advance = store
            .link_session_at(
                &ProjectTaskLinkSessionParams {
                    scope: None,
                    project_path: Some(proj.clone()),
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
                    scope: None,
                    project_path: Some(proj.clone()),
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
                    scope: None,
                    project_path: Some(proj.clone()),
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
                    scope: None,
                    project_path: Some(proj.clone()),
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
                    scope: None,
                    project_path: Some(proj),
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
            .create(&project_create(&p1.display().to_string(), "Alpha 1"))
            .unwrap();
        let _ = store
            .create(&project_create(&p2.display().to_string(), "Beta 1"))
            .unwrap();

        let all = store.list(&ProjectTaskListParams::default()).unwrap();
        assert_eq!(all.len(), 2);

        let subset = store
            .list(&ProjectTaskListParams {
                project_paths: Some(vec![p1.display().to_string(), p1.display().to_string()]),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(subset.len(), 1);
        assert_eq!(subset[0].title, "Alpha 1");

        let empty = store
            .list(&ProjectTaskListParams {
                project_paths: Some(vec![]),
                ..Default::default()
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
                        .create(&project_create(&proj, &format!("并发任务 {idx}")))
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
                ..Default::default()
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
                    ..Default::default()
                })
                .is_err()
        );
        assert!(
            store
                .create(&project_create(&proj, "不应写入符号链接"))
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
            .create(&project_create(&good_proj, "正常项目任务"))
            .unwrap()
            .task;

        let root = tasks_root(&home).unwrap();
        let good_lock = scope_lock_path(&root, &created.scope);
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
                ..Default::default()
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
                ..Default::default()
            })
            .unwrap_err();
        assert_eq!(future_err.kind, ProjectTaskErrorKind::Internal);

        #[cfg(unix)]
        {
            let symlink_err = store
                .list(&ProjectTaskListParams {
                    project_path: Some(symlink_proj),
                    ..Default::default()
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

    #[test]
    fn migrate_legacy_bot_items_is_idempotent_after_partial_failure() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let bot_dir = home.join("bots/partial");
        fs::create_dir_all(&bot_dir).unwrap();
        fs::write(
            bot_dir.join("bot.json"),
            json!({ "id": "bot-partial", "name": "Partial", "slug": "partial" }).to_string(),
        )
        .unwrap();
        let items_json = json!({
            "format_version": 1,
            "items": [
                {
                    "id": "legacy-1",
                    "title": "Bot 事项一",
                    "status": "planned",
                    "created_at": 100,
                    "updated_at": 110
                },
                {
                    "id": "legacy-2",
                    "title": "Bot 事项二",
                    "status": "working",
                    "created_at": 200,
                    "updated_at": 210
                }
            ]
        })
        .to_string();
        fs::write(bot_dir.join("items.json"), &items_json).unwrap();

        let store = ProjectTaskStore::new(home.clone());
        let bot_scope = TaskScope::Bot {
            bot_id: "bot-partial".into(),
        };
        let blocked_bot_file = store.scope_file_path(&bot_scope).unwrap();
        fs::create_dir_all(&blocked_bot_file).unwrap();

        let first_err = store.migrate_legacy_bot_items().unwrap_err();
        assert_eq!(first_err.kind, ProjectTaskErrorKind::Internal);
        assert!(bot_dir.join("items.json").is_file());

        fs::remove_dir(&blocked_bot_file).unwrap();
        let partial_items = json!({
            "format_version": 1,
            "items": [
                {
                    "id": "legacy-1",
                    "title": "Bot 事项一",
                    "status": "planned",
                    "created_at": 100,
                    "updated_at": 110
                }
            ]
        })
        .to_string();
        fs::write(bot_dir.join("items.json"), &partial_items).unwrap();
        assert_eq!(store.migrate_legacy_bot_items().unwrap(), 1);
        let first_id = store.list_scope(&bot_scope).unwrap().1[0].id.clone();

        fs::write(bot_dir.join("items.json"), &items_json).unwrap();
        let retried = store.migrate_legacy_bot_items().unwrap();
        assert_eq!(retried, 1);
        assert!(!bot_dir.join("items.json").exists());
        assert!(bot_dir.join("items.json.migrated.bak").is_file());

        let bot_tasks_after = store.list_scope(&bot_scope).unwrap().1;
        assert_eq!(bot_tasks_after.len(), 2);
        assert_eq!(bot_tasks_after[0].id, first_id);
        assert_eq!(bot_tasks_after[1].title, "Bot 事项二");
    }

    #[test]
    fn migrate_legacy_bot_items_isolates_failing_bot_and_migrates_remaining_bots() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let bad_dir = home.join("bots/a-bad");
        let good_dir = home.join("bots/b-good");
        fs::create_dir_all(&bad_dir).unwrap();
        fs::create_dir_all(&good_dir).unwrap();

        fs::write(
            bad_dir.join("bot.json"),
            json!({ "id": "bot-bad", "name": "Bad", "slug": "a-bad" }).to_string(),
        )
        .unwrap();
        fs::write(bad_dir.join("items.json"), "{ invalid json").unwrap();

        fs::write(
            good_dir.join("bot.json"),
            json!({ "id": "bot-good", "name": "Good", "slug": "b-good" }).to_string(),
        )
        .unwrap();
        fs::write(
            good_dir.join("items.json"),
            json!({
                "format_version": 1,
                "items": [
                    { "id": "g1", "title": "健康 Bot 任务", "status": "planned", "created_at": 10, "updated_at": 20 }
                ]
            })
            .to_string(),
        )
        .unwrap();

        let store = ProjectTaskStore::new(home);
        let err = store.migrate_legacy_bot_items().unwrap_err();
        assert!(err.message.contains("a-bad"), "{}", err.message);
        assert!(bad_dir.join("items.json").is_file());
        assert!(!good_dir.join("items.json").exists());
        assert!(good_dir.join("items.json.migrated.bak").is_file());

        let good_tasks = store
            .list_scope(&TaskScope::Bot {
                bot_id: "bot-good".into(),
            })
            .unwrap()
            .1;
        assert_eq!(good_tasks.len(), 1);
        assert_eq!(good_tasks[0].title, "健康 Bot 任务");

        fs::write(
            bad_dir.join("items.json"),
            json!({
                "format_version": 1,
                "items": [
                    { "id": "b1", "title": "修复后的任务", "status": "done", "created_at": 30, "updated_at": 40 }
                ]
            })
            .to_string(),
        )
        .unwrap();
        assert_eq!(store.migrate_legacy_bot_items().unwrap(), 1);
        assert!(!bad_dir.join("items.json").exists());
        let all = store.list(&ProjectTaskListParams::default()).unwrap();
        assert_eq!(all.len(), 2);
    }

    #[test]
    fn list_all_scopes_surfaces_errors_instead_of_silently_hiding_corrupt_files() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let store = ProjectTaskStore::new(home.clone());
        let corrupt_repo = tmp.path().join("only-corrupt");
        fs::create_dir_all(&corrupt_repo).unwrap();
        let corrupt_path = store
            .project_file_path(&corrupt_repo.display().to_string())
            .unwrap();
        fs::create_dir_all(corrupt_path.parent().unwrap()).unwrap();
        fs::write(&corrupt_path, "{ broken json").unwrap();

        let err = store.list(&ProjectTaskListParams::default()).unwrap_err();
        assert_eq!(err.kind, ProjectTaskErrorKind::Internal);

        let good_repo = tmp.path().join("healthy");
        fs::create_dir_all(&good_repo).unwrap();
        let created = store
            .create(&project_create(
                &good_repo.display().to_string(),
                "健康任务",
            ))
            .unwrap()
            .task;

        let listing = store.list_all_scopes_with_errors().unwrap();
        assert_eq!(listing.tasks, vec![created]);
        assert_eq!(listing.errors.len(), 1);
        assert_eq!(listing.errors[0].path, corrupt_path);
    }

    #[test]
    fn ensure_migrated_caches_completion_and_noop_mutations_skip_rewrites() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let repo = tmp.path().join("repo");
        fs::create_dir_all(&repo).unwrap();
        let proj = repo.display().to_string();

        let store = ProjectTaskStore::new(home.clone());
        assert!(
            store
                .list(&ProjectTaskListParams::default())
                .unwrap()
                .is_empty()
        );

        let late_bot = home.join("bots/late");
        fs::create_dir_all(&late_bot).unwrap();
        fs::write(
            late_bot.join("bot.json"),
            json!({ "id": "bot-late", "name": "Late", "slug": "late" }).to_string(),
        )
        .unwrap();
        fs::write(
            late_bot.join("items.json"),
            json!({
                "format_version": 1,
                "items": [{ "id": "l1", "title": "不应被重复扫描", "status": "planned", "created_at": 1, "updated_at": 1 }]
            })
            .to_string(),
        )
        .unwrap();

        // Cached migration completion prevents rescanning <home>/bots on subsequent calls.
        let created = store
            .create_at(&project_create(&proj, "任务一"), 100)
            .unwrap();
        assert!(created.changed);
        let _ = store.list(&ProjectTaskListParams::default()).unwrap();
        assert!(
            late_bot.join("items.json").is_file(),
            "cached migration must not rescan <home>/bots/"
        );

        // No-op mutations report changed=false and do not rewrite the scope file.
        let scope_file = store.project_file_path(&proj).unwrap();
        #[cfg(unix)]
        let ino_before = {
            use std::os::unix::fs::MetadataExt;
            fs::metadata(&scope_file).unwrap().ino()
        };

        let noop_update = store
            .update_at(
                &ProjectTaskUpdateParams {
                    scope: None,
                    project_path: Some(proj.clone()),
                    task_id: created.task.id.clone(),
                    title: Some("任务一".into()),
                    ..Default::default()
                },
                200,
            )
            .unwrap();
        assert!(!noop_update.changed);

        let noop_reorder = store
            .reorder_at(
                &ProjectTaskReorderParams {
                    scope: None,
                    project_path: Some(proj.clone()),
                    status: ProjectTaskStatus::Todo,
                    task_ids: vec![created.task.id.clone()],
                },
                210,
            )
            .unwrap();
        assert!(!noop_reorder.changed);

        let noop_unlink = store
            .unlink_session_at(
                &ProjectTaskUnlinkSessionParams {
                    scope: None,
                    project_path: Some(proj),
                    task_id: created.task.id,
                    session_id: ThreadId("nonexistent".into()),
                },
                220,
            )
            .unwrap();
        assert!(!noop_unlink.changed);

        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            assert_eq!(
                fs::metadata(&scope_file).unwrap().ino(),
                ino_before,
                "no-op mutations must not rewrite the scope file"
            );
        }

        // Direct migrate_legacy_bot_items() still performs an explicit scan when requested.
        assert_eq!(store.migrate_legacy_bot_items().unwrap(), 1);
        assert!(!late_bot.join("items.json").exists());
    }
}
