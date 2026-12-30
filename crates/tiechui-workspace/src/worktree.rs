use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tiechui_protocol::ThreadId;
use tiechui_protocol::app::SessionWorktree;
use tiechui_protocol::workspace::{PostCreateResult, WorktreeEntry, WorktreeRemoveResult};

use crate::ports::{clean_path, resolve_existing_prefix};
use crate::{Result, fail, git, lock, worktree_carry, worktree_script};

const LOCK_FILENAME: &str = "tiechui-worktree.lock";
const REGISTRY_FILENAME: &str = "registry.json";
const REGISTRY_LOCK_FILENAME: &str = "registry.lock";
const GIT_INFO_EXCLUDE_ENTRY: &str = "/.tiechui/worktrees/";
const REFTABLE_HEAD_PLACEHOLDER: &str = "ref: refs/heads/.invalid";
const DIRTY_REFUSAL_PREFIX: &str = "worktree has uncommitted changes: ";
const SAFETY_REFUSAL_PREFIX: &str = "cannot remove worktree safely: ";

#[derive(Debug, Clone, Default)]
pub struct CreateWorktreeOptions {
    pub base_branch: Option<String>,
    pub carry_changes: bool,
    pub post_create_timeout: Option<Duration>,
}

#[derive(Clone)]
pub(crate) struct Record {
    pub(crate) name: String,
    pub(crate) path: String,
    pub(crate) project_root: String,
    pub(crate) branch: String,
    pub(crate) base_branch: String,
    pub(crate) created_at: u64,
    pub(crate) post_create: PostCreateResult,
    pub(crate) owner_bot_id: Option<String>,
    pub(crate) coordinator_session_id: Option<ThreadId>,
}

impl Record {
    fn to_json(&self) -> Value {
        let mut obj = json!({
            "name": self.name,
            "path": self.path,
            "project_root": self.project_root,
            "branch": self.branch,
            "base_branch": self.base_branch,
            "created_at": self.created_at,
            "post_create": self.post_create,
        });
        if let Some(map) = obj.as_object_mut() {
            if let Some(owner_bot_id) = &self.owner_bot_id {
                map.insert("owner_bot_id".into(), Value::String(owner_bot_id.clone()));
            }
            if let Some(coord) = &self.coordinator_session_id {
                map.insert(
                    "coordinator_session_id".into(),
                    Value::String(coord.0.clone()),
                );
            }
        }
        obj
    }

    fn from_json(value: &Value) -> Option<Self> {
        let post_create = value
            .get("post_create")
            .and_then(|raw| serde_json::from_value(raw.clone()).ok())
            .unwrap_or_default();
        let owner_bot_id = str_field(value, "owner_bot_id").filter(|s| !s.trim().is_empty());
        let coordinator_session_id = str_field(value, "coordinator_session_id")
            .filter(|s| !s.trim().is_empty())
            .map(ThreadId);
        Some(Self {
            name: str_field(value, "name")?,
            path: str_field(value, "path")?,
            project_root: str_field(value, "project_root")?,
            branch: str_field(value, "branch")?,
            base_branch: str_field(value, "base_branch")?,
            created_at: value.get("created_at")?.as_u64()?,
            post_create,
            owner_bot_id,
            coordinator_session_id,
        })
    }

    pub(crate) fn live_branch(&self) -> String {
        self.live_branch_with_env(&BTreeMap::new())
    }

    pub(crate) fn live_branch_with_env(&self, env: &BTreeMap<String, String>) -> String {
        read_head_branch(Path::new(&self.path), env).unwrap_or_else(|| self.branch.clone())
    }
}

fn str_field(value: &Value, key: &str) -> Option<String> {
    value.get(key)?.as_str().map(str::to_owned)
}

pub fn create_worktree_with_env(
    home: &Path,
    project_root: &Path,
    base_branch: Option<&str>,
    env: &BTreeMap<String, String>,
) -> Result<WorktreeEntry> {
    create_worktree_with_options(
        home,
        project_root,
        CreateWorktreeOptions {
            base_branch: base_branch.map(str::to_owned),
            carry_changes: false,
            post_create_timeout: None,
        },
        env,
    )
}

struct BotOwner {
    bot_id: String,
    coordinator_session_id: ThreadId,
}

pub fn create_worktree_with_options(
    home: &Path,
    project_root: &Path,
    options: CreateWorktreeOptions,
    env: &BTreeMap<String, String>,
) -> Result<WorktreeEntry> {
    create_worktree_inner(home, project_root, options, None, env)
}

pub fn create_bot_worktree_with_options(
    home: &Path,
    project_root: &Path,
    options: CreateWorktreeOptions,
    owner_bot_id: &str,
    coordinator_session_id: &ThreadId,
    env: &BTreeMap<String, String>,
) -> Result<WorktreeEntry> {
    let owner = BotOwner {
        bot_id: owner_bot_id.to_owned(),
        coordinator_session_id: coordinator_session_id.clone(),
    };
    create_worktree_inner(home, project_root, options, Some(owner), env)
}

fn create_worktree_inner(
    home: &Path,
    project_root: &Path,
    options: CreateWorktreeOptions,
    owner: Option<BotOwner>,
    env: &BTreeMap<String, String>,
) -> Result<WorktreeEntry> {
    let clean_project = validate_project_dir(project_root)?;
    let common_dir = git_common_dir(&clean_project, env)?;
    let wt_parent_dir = in_project_worktrees_dir(&clean_project);
    let mut record = with_file_lock(&common_dir.join(LOCK_FILENAME), || {
        create_locked(
            home,
            &clean_project,
            &common_dir,
            &wt_parent_dir,
            &options,
            owner,
            env,
        )
    })?;
    let wt_path = PathBuf::from(&record.path);
    let post_create = worktree_script::run_project_post_create(
        home,
        &clean_project,
        &wt_path,
        options.post_create_timeout,
        env,
    );
    if post_create != PostCreateResult::default() {
        record.post_create = post_create;
        if let Err(err) = update_record_post_create(home, &record) {
            eprintln!(
                "chui: failed to save worktree post-create result for {}: {}",
                record.name, err.0
            );
        }
    }
    let dirty = is_worktree_dirty(&wt_path, env).unwrap_or(false);
    let branch = record.live_branch_with_env(env);
    Ok(WorktreeEntry {
        name: record.name,
        path: record.path,
        project_root: record.project_root,
        branch,
        base_branch: record.base_branch,
        dirty,
        created_at: record.created_at,
        post_create: record.post_create,
        owner_bot_id: record.owner_bot_id,
        coordinator_session_id: record.coordinator_session_id,
    })
}

fn create_locked(
    home: &Path,
    clean_project: &Path,
    common_dir: &Path,
    wt_parent_dir: &Path,
    options: &CreateWorktreeOptions,
    owner: Option<BotOwner>,
    env: &BTreeMap<String, String>,
) -> Result<Record> {
    let (base_label, start_point) =
        resolve_base(clean_project, options.base_branch.as_deref(), env)?;
    let carried = capture_optional_changes(clean_project, options.carry_changes, env)?;
    ensure_git_info_exclude(common_dir)?;
    ensure_private_dirs(home, wt_parent_dir)?;
    let created_at = now_ms();
    let (name, branch, wt_path) =
        pick_worktree_slot(clean_project, wt_parent_dir, created_at, env)?;
    let (owner_bot_id, coordinator_session_id) = match owner {
        Some(o) => (Some(o.bot_id), Some(o.coordinator_session_id)),
        None => (None, None),
    };
    let record = Record {
        name,
        path: path_str(&wt_path)?.to_owned(),
        project_root: clean_project.display().to_string(),
        branch,
        base_branch: base_label,
        created_at,
        post_create: PostCreateResult::default(),
        owner_bot_id,
        coordinator_session_id,
    };
    checkout_and_register(home, &start_point, carried.as_ref(), &record, env)?;
    Ok(record)
}

fn capture_optional_changes(
    clean_project: &Path,
    carry_changes: bool,
    env: &BTreeMap<String, String>,
) -> Result<Option<worktree_carry::CarriedSnapshot>> {
    if !carry_changes {
        return Ok(None);
    }
    worktree_carry::capture_uncommitted(clean_project, env).map(Some)
}

fn checkout_and_register(
    home: &Path,
    start_point: &str,
    carried: Option<&worktree_carry::CarriedSnapshot>,
    record: &Record,
    env: &BTreeMap<String, String>,
) -> Result<()> {
    let clean_project = Path::new(&record.project_root);
    let wt_path = Path::new(&record.path);
    let add_args = crate::worktree_snapshot::with_no_eol_args(&[
        "worktree",
        "add",
        "--no-checkout",
        "-b",
        &record.branch,
        &record.path,
        start_point,
    ]);
    git::git(clean_project, &add_args, env)?;
    let result =
        finish_checkout(wt_path, carried, env).and_then(|()| register_record(home, record.clone()));
    if result.is_err() {
        rollback_checkout(clean_project, wt_path, &record.branch, env);
        prune_empty_worktree_container(wt_path, clean_project);
    }
    result
}

fn finish_checkout(
    wt_path: &Path,
    carried: Option<&worktree_carry::CarriedSnapshot>,
    env: &BTreeMap<String, String>,
) -> Result<()> {
    crate::worktree_snapshot::checkout_full_tree_with_env(wt_path, "HEAD", env)?;
    if let Some(snapshot) = carried {
        snapshot.replay(wt_path, env)?;
    }
    tighten_dirs_recursive(wt_path)
}

pub fn list_worktrees_with_env(
    home: &Path,
    project_root: Option<&Path>,
    env: &BTreeMap<String, String>,
) -> Result<Vec<WorktreeEntry>> {
    let filter_key = match project_root {
        Some(root) => {
            if !root.is_absolute() {
                return fail(format!("{} is not an absolute path", root.display()));
            }
            Some(resolve_existing_prefix(root))
        }
        None => None,
    };
    let records = read_registry_locked(home)?;
    let mut entries = Vec::new();
    for record in records {
        if let Some(expected) = &filter_key
            && !crate::win_path::paths_equal(
                &resolve_existing_prefix(Path::new(&record.project_root)),
                expected,
            )
        {
            continue;
        }
        let wt_path = Path::new(&record.path);
        if !wt_path.is_dir() {
            continue;
        }
        let branch = record.live_branch_with_env(env);
        let dirty = is_worktree_dirty(wt_path, env)?;
        entries.push(WorktreeEntry {
            name: record.name,
            path: record.path,
            project_root: record.project_root,
            branch,
            base_branch: record.base_branch,
            dirty,
            created_at: record.created_at,
            post_create: record.post_create,
            owner_bot_id: record.owner_bot_id,
            coordinator_session_id: record.coordinator_session_id,
        });
    }
    Ok(entries)
}

pub fn remove_worktree_with_env(
    home: &Path,
    path: &Path,
    force: bool,
    env: &BTreeMap<String, String>,
) -> Result<WorktreeRemoveResult> {
    let (target_key, record) = find_managed_record(home, path)?;
    let wt_path = PathBuf::from(&record.path);
    let project_path = PathBuf::from(&record.project_root);
    let lock_path = locate_common_dir(&wt_path, &project_path, env).map(|d| d.join(LOCK_FILENAME));
    with_optional_lock(lock_path.as_deref(), || {
        remove_locked(home, &record, &target_key, force, env)
    })
}

fn find_managed_record(home: &Path, path: &Path) -> Result<(PathBuf, Record)> {
    if !path.is_absolute() {
        return fail(format!("{} is not an absolute path", path.display()));
    }
    let target_key = resolve_existing_prefix(path);
    let record = read_registry_locked(home)?
        .into_iter()
        .find(|item| {
            crate::win_path::paths_equal(
                &resolve_existing_prefix(Path::new(&item.path)),
                &target_key,
            )
        })
        .ok_or_else(|| crate::Error(format!("{} is not a managed worktree", path.display())))?;
    Ok((target_key, record))
}

fn remove_locked(
    home: &Path,
    record: &Record,
    target_key: &Path,
    force: bool,
    env: &BTreeMap<String, String>,
) -> Result<WorktreeRemoveResult> {
    let wt_path = Path::new(&record.path);
    let project_path = Path::new(&record.project_root);
    if wt_path.exists() {
        if !force && let Some(reason) = worktree_dirty_summary(wt_path, env)? {
            return fail(format_removal_refusal(&reason));
        }
        delete_checkout(wt_path, project_path, force, env)?;
    }
    prune_empty_worktree_container(wt_path, project_path);
    if !has_referencing_disk_session(home, wt_path) {
        unregister_record(home, target_key)?;
    }
    Ok(WorktreeRemoveResult {
        path: record.path.clone(),
        branch: record.branch.clone(),
    })
}

fn has_referencing_disk_session(home: &Path, wt_path: &Path) -> bool {
    let wt_norm = crate::worktree_isolation::normalize_dir(wt_path);
    let Ok(headers) = crate::worktree_isolation::list_disk_session_headers(home) else {
        return false;
    };
    headers.into_iter().any(|header| {
        let sess_norm = crate::worktree_isolation::normalize_dir(&header.cwd);
        crate::worktree_isolation::classify_overlap(&wt_norm, &sess_norm).is_some()
    })
}

pub fn prune_orphan_worktree_records(home: &Path) -> Result<()> {
    let wt_dir = worktrees_dir(home);
    if !wt_dir.exists() {
        return Ok(());
    }
    with_file_lock(&wt_dir.join(REGISTRY_LOCK_FILENAME), || {
        let reg_path = wt_dir.join(REGISTRY_FILENAME);
        let mut records = load_registry_file(&reg_path)?;
        let before = records.len();
        records.retain(|item| {
            let path = Path::new(&item.path);
            path.exists() || has_referencing_disk_session(home, path)
        });
        if records.len() != before {
            save_registry_file(&wt_dir, &records)?;
        }
        Ok(())
    })
}

pub fn worktree_project_root(home: &Path, cwd: &Path) -> Option<PathBuf> {
    find_worktree_metadata(home, cwd).map(|(owner, _, _)| owner)
}

pub(crate) fn find_worktree_metadata(home: &Path, cwd: &Path) -> Option<(PathBuf, String, String)> {
    let candidate = resolve_existing_prefix(&clean_path(cwd));
    read_registry_unlocked(home).into_iter().find_map(|item| {
        let wt_key = resolve_existing_prefix(Path::new(&item.path));
        crate::win_path::path_starts_with(&candidate, &wt_key).then(|| {
            let owner = resolve_existing_prefix(Path::new(&item.project_root));
            let branch = item.live_branch();
            (owner, item.path, branch)
        })
    })
}

pub(crate) fn project_worktree_records(
    home: &Path,
    project_root: &Path,
) -> Vec<(PathBuf, String, String)> {
    let expected = resolve_existing_prefix(project_root);
    read_registry_unlocked(home)
        .into_iter()
        .filter(|item| {
            crate::win_path::paths_equal(
                &resolve_existing_prefix(Path::new(&item.project_root)),
                &expected,
            )
        })
        .map(|item| {
            let branch = item.live_branch();
            (PathBuf::from(&item.path), item.path, branch)
        })
        .collect()
}

pub fn ensure_worktree_checkout(
    home: &Path,
    cwd: &Path,
    env: &BTreeMap<String, String>,
) -> Result<Option<PathBuf>> {
    let cleaned = clean_path(cwd);
    let target_key = resolve_existing_prefix(&cleaned);
    let Some(record) = read_registry_locked(home)?.into_iter().find(|item| {
        crate::win_path::path_starts_with(
            &target_key,
            &resolve_existing_prefix(Path::new(&item.path)),
        )
    }) else {
        return Ok(None);
    };
    let wt_path = PathBuf::from(&record.path);
    if wt_path.is_dir() {
        return Ok(Some(resolve_restored_subdir(&wt_path, &cleaned)));
    }
    let project_root = PathBuf::from(&record.project_root);
    if !project_root.is_dir() {
        return Ok(None);
    }
    let lock_path = git_common_dir(&project_root, env)
        .ok()
        .map(|d| d.join(LOCK_FILENAME));
    with_optional_lock(lock_path.as_deref(), || {
        recheckout_locked(home, &record, &project_root, &cleaned, env)
    })
}

fn recheckout_locked(
    home: &Path,
    record: &Record,
    project_root: &Path,
    requested: &Path,
    env: &BTreeMap<String, String>,
) -> Result<Option<PathBuf>> {
    let wt_path = Path::new(&record.path);
    if wt_path.is_dir() {
        return Ok(Some(resolve_restored_subdir(wt_path, requested)));
    }
    if !branch_exists(project_root, &record.branch, env) {
        return Ok(Some(project_root.to_path_buf()));
    }
    exclude_in_project_worktree(project_root, wt_path, env)?;
    if let Some(bucket) = wt_path.parent() {
        ensure_private_dirs(home, bucket)?;
    }
    let _ = git::git(project_root, &["worktree", "prune"], env);
    let add_args = crate::worktree_snapshot::with_no_eol_args(&[
        "worktree",
        "add",
        "--no-checkout",
        &record.path,
        &record.branch,
    ]);
    git::git(project_root, &add_args, env)?;
    crate::worktree_snapshot::checkout_full_tree_with_env(wt_path, "HEAD", env)?;
    tighten_dirs_recursive(wt_path)?;
    Ok(Some(resolve_restored_subdir(wt_path, requested)))
}

fn exclude_in_project_worktree(
    project_root: &Path,
    wt_path: &Path,
    env: &BTreeMap<String, String>,
) -> Result<()> {
    let inside = crate::win_path::path_starts_with(
        &resolve_existing_prefix(wt_path),
        &resolve_existing_prefix(project_root),
    );
    if inside && let Ok(common_dir) = git_common_dir(project_root, env) {
        ensure_git_info_exclude(&common_dir)?;
    }
    Ok(())
}

fn resolve_restored_subdir(wt_path: &Path, requested: &Path) -> PathBuf {
    let wt_resolved = resolve_existing_prefix(&clean_path(wt_path));
    let req_resolved = resolve_existing_prefix(requested);
    if let Some(rel) = crate::win_path::path_strip_prefix(&req_resolved, &wt_resolved)
        && !rel.as_os_str().is_empty()
    {
        let sub = wt_path.join(rel);
        if sub.is_dir() {
            return sub;
        }
    }
    wt_path.to_path_buf()
}

pub fn project_worktree_paths(home: &Path, project_root: &Path) -> Vec<PathBuf> {
    let expected = resolve_existing_prefix(project_root);
    read_registry_unlocked(home)
        .into_iter()
        .filter(|item| {
            crate::win_path::paths_equal(
                &resolve_existing_prefix(Path::new(&item.project_root)),
                &expected,
            )
        })
        .map(|item| PathBuf::from(item.path))
        .collect()
}

pub struct WorktreeRegistrySnapshot {
    paths: Vec<PathBuf>,
}

impl WorktreeRegistrySnapshot {
    pub fn load(home: &Path) -> Self {
        let paths = read_registry_unlocked(home)
            .into_iter()
            .map(|item| resolve_existing_prefix(Path::new(&item.path)))
            .collect();
        Self { paths }
    }

    /// Returns the registered worktree path that contains `cwd`, if any.
    pub fn worktree_path_for_cwd(&self, cwd: &Path) -> Option<&Path> {
        let expected = resolve_existing_prefix(&clean_path(cwd));
        self.paths
            .iter()
            .find(|wt| crate::win_path::path_starts_with(&expected, wt))
            .map(PathBuf::as_path)
    }
}

pub fn session_worktree(home: &Path, cwd: &Path) -> Option<SessionWorktree> {
    let expected = resolve_existing_prefix(&clean_path(cwd));
    let record = read_registry_unlocked(home).into_iter().find(|item| {
        crate::win_path::path_starts_with(
            &expected,
            &resolve_existing_prefix(Path::new(&item.path)),
        )
    })?;
    let branch = record.live_branch();
    Some(SessionWorktree {
        path: record.path,
        name: record.name,
        branch,
        base_branch: record.base_branch,
        owner_bot_id: record.owner_bot_id,
        coordinator_session_id: record.coordinator_session_id,
    })
}

pub fn managed_worktree_with_env(
    home: &Path,
    cwd: &Path,
    env: &BTreeMap<String, String>,
) -> Result<Option<WorktreeEntry>> {
    let expected = resolve_existing_prefix(&clean_path(cwd));
    let Some(record) = read_registry_locked(home)?.into_iter().find(|item| {
        crate::win_path::path_starts_with(
            &expected,
            &resolve_existing_prefix(Path::new(&item.path)),
        )
    }) else {
        return Ok(None);
    };
    let wt_path = Path::new(&record.path);
    let dirty = if wt_path.is_dir() {
        is_worktree_dirty(wt_path, env)?
    } else {
        false
    };
    let branch = record.live_branch_with_env(env);
    Ok(Some(WorktreeEntry {
        name: record.name,
        path: record.path,
        project_root: record.project_root,
        branch,
        base_branch: record.base_branch,
        dirty,
        created_at: record.created_at,
        post_create: record.post_create,
        owner_bot_id: record.owner_bot_id,
        coordinator_session_id: record.coordinator_session_id,
    }))
}

pub fn release_worktree_bot_owner(home: &Path, path: &Path) -> Result<bool> {
    if !path.is_absolute() {
        return fail(format!("{} is not an absolute path", path.display()));
    }
    let wt_dir = worktrees_dir(home);
    if !wt_dir.exists() {
        return fail(format!("{} is not a managed worktree", path.display()));
    }
    let target_key = resolve_existing_prefix(path);
    with_file_lock(&wt_dir.join(REGISTRY_LOCK_FILENAME), || {
        let mut records = load_registry_file(&wt_dir.join(REGISTRY_FILENAME))?;
        let record = records
            .iter_mut()
            .find(|item| {
                crate::win_path::paths_equal(
                    &resolve_existing_prefix(Path::new(&item.path)),
                    &target_key,
                )
            })
            .ok_or_else(|| crate::Error(format!("{} is not a managed worktree", path.display())))?;
        let changed = record.owner_bot_id.is_some() || record.coordinator_session_id.is_some();
        if changed {
            record.owner_bot_id = None;
            record.coordinator_session_id = None;
            save_registry_file(&wt_dir, &records)?;
        }
        Ok(changed)
    })
}

pub fn adopt_worktree_bot_owner(
    home: &Path,
    path: &Path,
    bot_id: &str,
    coordinator_session_id: Option<ThreadId>,
) -> Result<bool> {
    if !path.is_absolute() {
        return fail(format!("{} is not an absolute path", path.display()));
    }
    let wt_dir = worktrees_dir(home);
    if !wt_dir.exists() {
        return fail(format!("{} is not a managed worktree", path.display()));
    }
    let target_key = resolve_existing_prefix(path);
    with_file_lock(&wt_dir.join(REGISTRY_LOCK_FILENAME), || {
        let mut records = load_registry_file(&wt_dir.join(REGISTRY_FILENAME))?;
        let record = records
            .iter_mut()
            .find(|item| {
                crate::win_path::paths_equal(
                    &resolve_existing_prefix(Path::new(&item.path)),
                    &target_key,
                )
            })
            .ok_or_else(|| crate::Error(format!("{} is not a managed worktree", path.display())))?;
        let next_owner = Some(bot_id.to_owned());
        let changed = record.owner_bot_id != next_owner
            || record.coordinator_session_id != coordinator_session_id;
        if changed {
            record.owner_bot_id = next_owner;
            record.coordinator_session_id = coordinator_session_id;
            save_registry_file(&wt_dir, &records)?;
        }
        Ok(changed)
    })
}

pub fn release_all_bot_worktrees(home: &Path, bot_id: &str) -> Result<usize> {
    let wt_dir = worktrees_dir(home);
    if !wt_dir.exists() {
        return Ok(0);
    }
    with_file_lock(&wt_dir.join(REGISTRY_LOCK_FILENAME), || {
        let mut records = load_registry_file(&wt_dir.join(REGISTRY_FILENAME))?;
        let mut released = 0_usize;
        for record in &mut records {
            if record.owner_bot_id.as_deref() == Some(bot_id) {
                record.owner_bot_id = None;
                record.coordinator_session_id = None;
                released += 1;
            }
        }
        if released > 0 {
            save_registry_file(&wt_dir, &records)?;
        }
        Ok(released)
    })
}

pub fn update_worktree_coordinator(
    home: &Path,
    path: &Path,
    coordinator_session_id: ThreadId,
) -> Result<bool> {
    if !path.is_absolute() {
        return fail(format!("{} is not an absolute path", path.display()));
    }
    let wt_dir = worktrees_dir(home);
    if !wt_dir.exists() {
        return Ok(false);
    }
    let target_key = resolve_existing_prefix(path);
    with_file_lock(&wt_dir.join(REGISTRY_LOCK_FILENAME), || {
        let mut records = load_registry_file(&wt_dir.join(REGISTRY_FILENAME))?;
        let Some(record) = records.iter_mut().find(|item| {
            crate::win_path::paths_equal(
                &resolve_existing_prefix(Path::new(&item.path)),
                &target_key,
            )
        }) else {
            return Ok(false);
        };
        if record.owner_bot_id.is_none() {
            return Ok(false);
        }
        if record.coordinator_session_id.as_ref() == Some(&coordinator_session_id) {
            return Ok(false);
        }
        record.coordinator_session_id = Some(coordinator_session_id);
        save_registry_file(&wt_dir, &records)?;
        Ok(true)
    })
}

fn validate_project_dir(project_root: &Path) -> Result<PathBuf> {
    if !project_root.is_absolute() {
        return fail(format!(
            "{} is not an absolute path",
            project_root.display()
        ));
    }
    if !project_root.is_dir() {
        return fail(format!("{} is not a directory", project_root.display()));
    }
    Ok(clean_path(project_root))
}

pub(crate) fn git_common_dir(root: &Path, env: &BTreeMap<String, String>) -> Result<PathBuf> {
    let out = git::git(
        root,
        &["rev-parse", "--is-inside-work-tree", "--git-common-dir"],
        env,
    )
    .map_err(|_| crate::Error(format!("{} is not a Git repository", root.display())))?;
    let mut lines = out.lines();
    let inside = lines.next().unwrap_or_default().trim();
    let common = lines.next().unwrap_or_default().trim();
    if inside != "true" || common.is_empty() {
        return fail(format!("{} is not inside a Git work tree", root.display()));
    }
    let joined = if Path::new(common).is_absolute() {
        PathBuf::from(common)
    } else {
        root.join(common)
    };
    Ok(crate::win_path::strip_verbatim_path(
        &joined.canonicalize()?,
    ))
}

fn locate_common_dir(
    wt_path: &Path,
    project_path: &Path,
    env: &BTreeMap<String, String>,
) -> Option<PathBuf> {
    if wt_path.is_dir()
        && let Ok(dir) = git_common_dir(wt_path, env)
    {
        return Some(dir);
    }
    if project_path.is_dir()
        && let Ok(dir) = git_common_dir(project_path, env)
    {
        return Some(dir);
    }
    None
}

fn resolve_base(
    project_root: &Path,
    requested: Option<&str>,
    env: &BTreeMap<String, String>,
) -> Result<(String, String)> {
    if let Some(base) = requested.map(str::trim).filter(|s| !s.is_empty()) {
        if base.starts_with('-') {
            return fail(format!("invalid base branch {base}"));
        }
        let rev = format!("{base}^{{commit}}");
        git::git(
            project_root,
            &["rev-parse", "--verify", "--quiet", &rev],
            env,
        )
        .map_err(|_| crate::Error(format!("unknown base branch or revision: {base}")))?;
        return Ok((base.to_owned(), base.to_owned()));
    }
    git::git(
        project_root,
        &["rev-parse", "--verify", "--quiet", "HEAD^{commit}"],
        env,
    )
    .map_err(|_| crate::Error("repository has no commits".into()))?;
    let label = git::git(
        project_root,
        &["symbolic-ref", "--quiet", "--short", "HEAD"],
        env,
    )
    .ok()
    .map(|s| s.trim().to_owned())
    .filter(|s| !s.is_empty())
    .unwrap_or_else(|| "HEAD".into());
    Ok((label, "HEAD".into()))
}

fn worktrees_dir(home: &Path) -> PathBuf {
    clean_path(home).join("worktrees")
}

fn in_project_worktrees_dir(clean_project: &Path) -> PathBuf {
    clean_project.join(".tiechui").join("worktrees")
}

fn ensure_git_info_exclude(common_dir: &Path) -> Result<()> {
    let info_dir = common_dir.join("info");
    fs::create_dir_all(&info_dir)?;
    let exclude_path = info_dir.join("exclude");
    let existing = match fs::read_to_string(&exclude_path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(err) => return Err(err.into()),
    };
    if existing
        .lines()
        .any(|line| line.trim_end_matches('\r') == GIT_INFO_EXCLUDE_ENTRY)
    {
        return Ok(());
    }
    let mut updated = existing;
    if !updated.is_empty() && !updated.ends_with('\n') {
        updated.push('\n');
    }
    updated.push_str(GIT_INFO_EXCLUDE_ENTRY);
    updated.push('\n');
    fs::write(&exclude_path, updated)?;
    Ok(())
}

fn prune_empty_worktree_container(wt_path: &Path, project_path: &Path) {
    let Some(parent) = wt_path.parent() else {
        return;
    };
    let _ = fs::remove_dir(parent);
    if let Some(dot_tiechui) = parent.parent()
        && dot_tiechui.file_name().is_some_and(|n| n == ".tiechui")
        && dot_tiechui.parent().is_some_and(|p| {
            crate::win_path::paths_equal(
                &resolve_existing_prefix(p),
                &resolve_existing_prefix(project_path),
            )
        })
    {
        let _ = fs::remove_dir(dot_tiechui);
    }
}

pub(crate) fn random_short_id(attempt: u32) -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let seq = NEXT.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let mut hasher = Sha256::new();
    hasher.update(nanos.to_le_bytes());
    hasher.update(pid.to_le_bytes());
    hasher.update(seq.to_le_bytes());
    hasher.update(attempt.to_le_bytes());
    let digest = hasher.finalize();
    format!(
        "{:02x}{:02x}{:02x}{:02x}",
        digest[0], digest[1], digest[2], digest[3]
    )
}

fn pick_worktree_slot(
    project_root: &Path,
    bucket_dir: &Path,
    now_millis: u64,
    env: &BTreeMap<String, String>,
) -> Result<(String, String, PathBuf)> {
    let date = utc_yyyymmdd(now_millis);
    for attempt in 0..64_u32 {
        let short_id = random_short_id(attempt);
        let name = format!("{date}-{short_id}");
        let branch = format!("tiechui/{name}");
        let wt_path = bucket_dir.join(&name);
        if !wt_path.exists() && !branch_exists(project_root, &branch, env) {
            return Ok((name, branch, wt_path));
        }
    }
    fail("failed to allocate a unique worktree name")
}

fn branch_exists(project_root: &Path, branch: &str, env: &BTreeMap<String, String>) -> bool {
    let full_ref = format!("refs/heads/{branch}");
    git::git(
        project_root,
        &["show-ref", "--verify", "--quiet", &full_ref],
        env,
    )
    .is_ok()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HeadState {
    Attached,
    ReftablePlaceholder,
    Detached,
}

fn is_worktree_dirty(wt_path: &Path, env: &BTreeMap<String, String>) -> Result<bool> {
    worktree_dirty_summary(wt_path, env).map(|summary| summary.is_some())
}

fn format_removal_refusal(reason: &str) -> String {
    if reason.starts_with("存在未提交改动") {
        format!("{DIRTY_REFUSAL_PREFIX}{reason}")
    } else {
        format!("{SAFETY_REFUSAL_PREFIX}{reason}")
    }
}

pub(crate) fn extract_removal_refusal_reason(err: &crate::Error) -> Option<String> {
    if let Some(reason) = err
        .0
        .strip_prefix(DIRTY_REFUSAL_PREFIX)
        .or_else(|| err.0.strip_prefix(SAFETY_REFUSAL_PREFIX))
    {
        return Some(reason.to_owned());
    }
    err.0
        .contains("uncommitted changes")
        .then(|| "存在未提交改动".into())
}

pub(crate) fn worktree_dirty_summary(
    wt_path: &Path,
    env: &BTreeMap<String, String>,
) -> Result<Option<String>> {
    let git_dir = resolve_git_dir_no_follow(wt_path)
        .ok_or_else(|| crate::Error("无法校验 worktree 的 Git 目录状态".into()))?;
    let head_state = inspect_head_state(&git_dir)?;
    let is_reftable = head_state == HeadState::ReftablePlaceholder;
    if let Some(reason) = check_autostash_state(wt_path, &git_dir, is_reftable, env)? {
        return Ok(Some(reason));
    }
    if let Some(reason) = check_in_progress_operation(wt_path, &git_dir, is_reftable, env)? {
        return Ok(Some(reason));
    }
    if let Some(reason) = check_status_dirty(wt_path, env)? {
        return Ok(Some(reason));
    }
    check_detached_head_orphan(wt_path, head_state, env)
}

fn inspect_head_state(git_dir: &Path) -> Result<HeadState> {
    let head =
        crate::fs::read_bounded_no_follow(&git_dir.join("HEAD"), crate::fs::MAX_GIT_MARKER_BYTES)
            .map_err(|_| crate::Error("无法校验 worktree 的 HEAD 状态".into()))?;
    let trimmed = head.trim();
    if trimmed == REFTABLE_HEAD_PLACEHOLDER {
        Ok(HeadState::ReftablePlaceholder)
    } else if trimmed.starts_with("ref: ") {
        Ok(HeadState::Attached)
    } else {
        Ok(HeadState::Detached)
    }
}

fn reftable_ref_exists(
    wt_path: &Path,
    ref_name: &str,
    env: &BTreeMap<String, String>,
) -> Result<bool> {
    let out = git::command("git", wt_path, &["show-ref", "--exists", ref_name], env).output()?;
    if out.status.success() {
        return Ok(true);
    }
    if out.status.code() == Some(2) {
        return Ok(false);
    }
    Err(
        git::decode_status_bytes(out.status, &out.stdout, &out.stderr)
            .err()
            .unwrap_or_else(|| crate::Error(format!("无法校验引用 {ref_name}"))),
    )
}

fn check_autostash_state(
    wt_path: &Path,
    git_dir: &Path,
    is_reftable: bool,
    env: &BTreeMap<String, String>,
) -> Result<Option<String>> {
    const MARKERS: &[&str] = &[
        "rebase-merge/autostash",
        "rebase-apply/autostash",
        "MERGE_AUTOSTASH",
    ];
    for &marker in MARKERS {
        match crate::fs::read_bounded_no_follow(
            &git_dir.join(marker),
            crate::fs::MAX_GIT_MARKER_BYTES,
        ) {
            Ok(_) => return Ok(Some(format!("存在未恢复的 autostash（{marker}）"))),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Ok(Some(format!("无法校验 autostash 标记（{marker}）"))),
        }
    }
    if is_reftable && reftable_ref_exists(wt_path, "MERGE_AUTOSTASH", env)? {
        return Ok(Some("存在未恢复的 autostash（MERGE_AUTOSTASH）".into()));
    }
    Ok(None)
}

fn check_in_progress_operation(
    wt_path: &Path,
    git_dir: &Path,
    is_reftable: bool,
    env: &BTreeMap<String, String>,
) -> Result<Option<String>> {
    if let Some(reason) = in_progress_dir_marker(git_dir) {
        return Ok(Some(reason));
    }
    in_progress_ref_marker(wt_path, git_dir, is_reftable, env)
}

fn in_progress_dir_marker(git_dir: &Path) -> Option<String> {
    if git_dir.join("rebase-merge").symlink_metadata().is_ok() {
        return Some("存在进行中的变基操作（rebase）".into());
    }
    let apply = git_dir.join("rebase-apply");
    if apply.symlink_metadata().is_ok() {
        let msg = if apply.join("applying").symlink_metadata().is_ok() {
            "存在进行中的 git am 操作"
        } else {
            "存在进行中的变基操作（rebase）"
        };
        return Some(msg.into());
    }
    if git_dir.join("sequencer/todo").symlink_metadata().is_ok() {
        let msg = match git::sequencer_operation_in_dir(git_dir) {
            Some(tiechui_protocol::workspace::GitOperation::CherryPick) => {
                "存在进行中的 cherry-pick 操作"
            }
            Some(tiechui_protocol::workspace::GitOperation::Revert) => "存在进行中的 revert 操作",
            _ => "存在进行中的 cherry-pick/revert 操作",
        };
        return Some(msg.into());
    }
    None
}

fn in_progress_ref_marker(
    wt_path: &Path,
    git_dir: &Path,
    is_reftable: bool,
    env: &BTreeMap<String, String>,
) -> Result<Option<String>> {
    const REF_OPS: &[(&str, &str)] = &[
        ("MERGE_HEAD", "存在进行中的合并操作（merge）"),
        ("CHERRY_PICK_HEAD", "存在进行中的 cherry-pick 操作"),
        ("REVERT_HEAD", "存在进行中的 revert 操作"),
    ];
    for &(ref_name, reason) in REF_OPS {
        if git_dir.join(ref_name).symlink_metadata().is_ok()
            || (is_reftable && reftable_ref_exists(wt_path, ref_name, env)?)
        {
            return Ok(Some(reason.into()));
        }
    }
    Ok(None)
}

fn check_status_dirty(wt_path: &Path, env: &BTreeMap<String, String>) -> Result<Option<String>> {
    let out = git::git(
        wt_path,
        &[
            "-c",
            "core.checkStat=default",
            "-c",
            "core.trustctime=true",
            "status",
            "--porcelain",
            "--untracked-files=all",
        ],
        env,
    )?;
    let lines: Vec<&str> = out.lines().filter(|line| !line.trim().is_empty()).collect();
    if lines.is_empty() {
        return Ok(None);
    }
    let untracked = lines.iter().filter(|line| line.starts_with("?? ")).count();
    let tracked = lines.len().saturating_sub(untracked);
    Ok(Some(format_dirty_reason(tracked, untracked)))
}

fn is_reftable_head_detached(wt_path: &Path, env: &BTreeMap<String, String>) -> Result<bool> {
    let out = git::command("git", wt_path, &["symbolic-ref", "--quiet", "HEAD"], env).output()?;
    if out.status.success() {
        return Ok(false);
    }
    if out.status.code() == Some(1) {
        return Ok(true);
    }
    Err(
        git::decode_status_bytes(out.status, &out.stdout, &out.stderr)
            .err()
            .unwrap_or_else(|| crate::Error("无法校验 worktree 的 HEAD 分支状态".into())),
    )
}

fn check_detached_head_orphan(
    wt_path: &Path,
    head_state: HeadState,
    env: &BTreeMap<String, String>,
) -> Result<Option<String>> {
    let detached = match head_state {
        HeadState::Attached => false,
        HeadState::Detached => true,
        HeadState::ReftablePlaceholder => is_reftable_head_detached(wt_path, env)?,
    };
    if detached && git::has_unreferenced_detached_head_commits(wt_path, env)? {
        return Ok(Some("分离 HEAD 上有不属于任何分支或标签的孤立提交".into()));
    }
    Ok(None)
}

fn format_dirty_reason(tracked: usize, untracked: usize) -> String {
    match (tracked > 0, untracked > 0) {
        (true, true) => {
            format!("存在未提交改动（{tracked} 处已跟踪修改，{untracked} 个未忽略新文件）")
        }
        (true, false) => format!("存在未提交改动（{tracked} 处已跟踪修改）"),
        (false, true) => format!("存在未提交改动（{untracked} 个未忽略新文件）"),
        (false, false) => "存在未提交改动".into(),
    }
}

#[cfg(windows)]
fn delete_checkout(
    wt_path: &Path,
    project_path: &Path,
    _force: bool,
    env: &BTreeMap<String, String>,
) -> Result<()> {
    remove_worktree_dir_safely(wt_path)?;
    if project_path.is_dir() {
        let removed = wt_path.to_str().is_some_and(|wt_str| {
            git::git(
                project_path,
                &["worktree", "remove", "--force", "--force", "--", wt_str],
                env,
            )
            .is_ok()
        });
        if !removed {
            let _ = git::git(project_path, &["worktree", "prune"], env);
        }
    }
    Ok(())
}

#[cfg(not(windows))]
fn delete_checkout(
    wt_path: &Path,
    project_path: &Path,
    force: bool,
    env: &BTreeMap<String, String>,
) -> Result<()> {
    let anchor = if project_path.is_dir() {
        project_path
    } else {
        wt_path
    };
    if !force {
        return delete_checkout_unforced(anchor, wt_path, project_path, env);
    }
    if let Some(wt_str) = wt_path.to_str() {
        let _ = git::git(
            anchor,
            &["worktree", "remove", "--force", "--", wt_str],
            env,
        );
    }
    if wt_path.exists() {
        remove_worktree_dir_safely(wt_path)?;
        if project_path.is_dir() {
            let _ = git::git(project_path, &["worktree", "prune"], env);
        }
    }
    Ok(())
}

#[cfg(not(windows))]
fn delete_checkout_unforced(
    anchor: &Path,
    wt_path: &Path,
    project_path: &Path,
    env: &BTreeMap<String, String>,
) -> Result<()> {
    let wt_str = path_str(wt_path)?;
    let mut remove_env = env.clone();
    remove_env.insert("LC_ALL".into(), "C".into());
    remove_env.insert("LANGUAGE".into(), String::new());
    match git::git(
        anchor,
        &[
            "-c",
            "core.checkStat=default",
            "-c",
            "core.trustctime=true",
            "-c",
            "status.showUntrackedFiles=normal",
            "worktree",
            "remove",
            "--",
            wt_str,
        ],
        &remove_env,
    ) {
        Ok(_) => Ok(()),
        Err(_) if !wt_path.exists() => {
            if project_path.is_dir() {
                let _ = git::git(project_path, &["worktree", "prune"], env);
            }
            Ok(())
        }
        Err(err) if err.0.contains("modified or untracked files") => {
            fail(format!("{DIRTY_REFUSAL_PREFIX}{}", err.0))
        }
        Err(err) => Err(err),
    }
}

pub(crate) fn remove_worktree_dir_safely(wt_path: &Path) -> std::io::Result<()> {
    remove_tree_entry(wt_path, true)
}

fn remove_tree_entry(path: &Path, defer_dot_git: bool) -> std::io::Result<()> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err),
    };
    if is_link_or_reparse(&meta) || !meta.is_dir() {
        return unlink_single_entry(path, &meta);
    }
    clear_readonly(path, &meta);
    unlink_dir_children(path, defer_dot_git)?;
    remove_with_readonly_retry(path, true)
}

fn unlink_dir_children(dir: &Path, defer_dot_git: bool) -> std::io::Result<()> {
    let mut deferred_dot_git = false;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if defer_dot_git && entry.file_name() == ".git" {
            deferred_dot_git = true;
            continue;
        }
        remove_tree_entry(&entry.path(), false)?;
    }
    if deferred_dot_git {
        remove_tree_entry(&dir.join(".git"), false)?;
    }
    Ok(())
}

pub(crate) fn is_link_or_reparse(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
            || meta.file_type().is_symlink()
    }
    #[cfg(not(windows))]
    {
        meta.file_type().is_symlink()
    }
}

fn unlink_single_entry(path: &Path, meta: &fs::Metadata) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_DIRECTORY;
        let is_dir_entry = (meta.file_attributes() & FILE_ATTRIBUTE_DIRECTORY) != 0;
        remove_with_readonly_retry(path, is_dir_entry)
    }
    #[cfg(not(windows))]
    {
        let _ = meta;
        remove_with_readonly_retry(path, false)
    }
}

#[cfg(windows)]
fn is_transient_windows_lock_error(err: &std::io::Error) -> bool {
    matches!(err.raw_os_error(), Some(5 | 32 | 33 | 145))
}

fn remove_with_readonly_retry(path: &Path, is_dir: bool) -> std::io::Result<()> {
    let remove = || {
        if is_dir {
            fs::remove_dir(path)
        } else {
            fs::remove_file(path)
        }
    };
    match remove() {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(_) => {
            if let Ok(meta) = fs::symlink_metadata(path) {
                clear_readonly(path, &meta);
            }
            #[cfg_attr(not(windows), allow(unused_mut))]
            let mut last_err = match remove() {
                Ok(()) => return Ok(()),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
                Err(err) => err,
            };
            #[cfg(windows)]
            for delay_ms in [25_u64, 50, 100, 200, 400, 800, 1500] {
                if !is_transient_windows_lock_error(&last_err) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(delay_ms));
                if let Ok(meta) = fs::symlink_metadata(path) {
                    clear_readonly(path, &meta);
                }
                match remove() {
                    Ok(()) => return Ok(()),
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
                    Err(err) => last_err = err,
                }
            }
            Err(last_err)
        }
    }
}

pub(crate) fn clear_readonly(path: &Path, meta: &fs::Metadata) {
    #[cfg(windows)]
    if !is_link_or_reparse(meta) {
        use std::os::windows::ffi::OsStrExt;
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_READONLY, SetFileAttributesW,
        };
        let attrs = meta.file_attributes();
        if (attrs & FILE_ATTRIBUTE_READONLY) != 0 {
            let next = attrs & !FILE_ATTRIBUTE_READONLY;
            let next = if next == 0 {
                FILE_ATTRIBUTE_NORMAL
            } else {
                next
            };
            let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
            // SAFETY: `wide` is a null-terminated UTF-16 buffer valid for the duration of the call.
            unsafe {
                let _ = SetFileAttributesW(wide.as_ptr(), next);
            }
        }
    }
    #[cfg(not(windows))]
    let _ = (path, meta);
}

fn rollback_checkout(
    project_root: &Path,
    wt_path: &Path,
    branch: &str,
    env: &BTreeMap<String, String>,
) {
    let _ = delete_checkout(wt_path, project_root, true, env);
    let _ = git::git(project_root, &["branch", "-D", branch], env);
}

fn ensure_private_dirs(home: &Path, bucket_dir: &Path) -> Result<()> {
    tiechui_config::private::create_dir_all(home)?;
    tiechui_config::private::create_dir_all(&worktrees_dir(home))?;
    tiechui_config::private::create_dir_all(bucket_dir)?;
    Ok(())
}

#[cfg_attr(not(unix), allow(unused_variables))]
fn tighten_dirs_recursive(dir: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let meta = fs::symlink_metadata(dir)?;
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Ok(());
        }
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
        for entry in fs::read_dir(dir)? {
            let child = entry?.path();
            tighten_dirs_recursive(&child)?;
        }
    }
    Ok(())
}

fn register_record(home: &Path, record: Record) -> Result<()> {
    let wt_dir = worktrees_dir(home);
    tiechui_config::private::create_dir_all(&wt_dir)?;
    with_file_lock(&wt_dir.join(REGISTRY_LOCK_FILENAME), || {
        let mut records = load_registry_file(&wt_dir.join(REGISTRY_FILENAME))?;
        let key = resolve_existing_prefix(Path::new(&record.path));
        records.retain(|item| {
            !crate::win_path::paths_equal(&resolve_existing_prefix(Path::new(&item.path)), &key)
        });
        records.push(record);
        save_registry_file(&wt_dir, &records)
    })
}

fn update_record_post_create(home: &Path, updated: &Record) -> Result<()> {
    let wt_dir = worktrees_dir(home);
    if !wt_dir.exists() {
        return Ok(());
    }
    with_file_lock(&wt_dir.join(REGISTRY_LOCK_FILENAME), || {
        let mut records = load_registry_file(&wt_dir.join(REGISTRY_FILENAME))?;
        let key = resolve_existing_prefix(Path::new(&updated.path));
        if let Some(slot) = records.iter_mut().find(|item| {
            crate::win_path::paths_equal(&resolve_existing_prefix(Path::new(&item.path)), &key)
        }) {
            slot.post_create = updated.post_create.clone();
            save_registry_file(&wt_dir, &records)?;
        }
        Ok(())
    })
}

fn unregister_record(home: &Path, target_key: &Path) -> Result<()> {
    let wt_dir = worktrees_dir(home);
    with_file_lock(&wt_dir.join(REGISTRY_LOCK_FILENAME), || {
        let reg_path = wt_dir.join(REGISTRY_FILENAME);
        let mut records = load_registry_file(&reg_path)?;
        records.retain(|item| {
            !crate::win_path::paths_equal(
                &resolve_existing_prefix(Path::new(&item.path)),
                target_key,
            )
        });
        save_registry_file(&wt_dir, &records)
    })
}

pub(crate) fn read_registry_locked(home: &Path) -> Result<Vec<Record>> {
    let wt_dir = worktrees_dir(home);
    if !wt_dir.exists() {
        return Ok(Vec::new());
    }
    with_file_lock(&wt_dir.join(REGISTRY_LOCK_FILENAME), || {
        load_registry_file(&wt_dir.join(REGISTRY_FILENAME))
    })
}

pub(crate) fn read_registry_unlocked(home: &Path) -> Vec<Record> {
    load_registry_file(&worktrees_dir(home).join(REGISTRY_FILENAME)).unwrap_or_default()
}

fn load_registry_file(path: &Path) -> Result<Vec<Record>> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err.into()),
    };
    let root: Value = serde_json::from_slice(&bytes)?;
    let items = root
        .get("worktrees")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Record::from_json).collect())
        .unwrap_or_default();
    Ok(items)
}

fn save_registry_file(wt_dir: &Path, records: &[Record]) -> Result<()> {
    let payload = serde_json::to_vec_pretty(&json!({
        "version": 1,
        "worktrees": records.iter().map(Record::to_json).collect::<Vec<_>>(),
    }))?;
    tiechui_config::private::write_atomic(&wt_dir.join(REGISTRY_FILENAME), &payload)?;
    Ok(())
}

fn resolve_git_dir_no_follow(wt_path: &Path) -> Option<PathBuf> {
    let dot_git = wt_path.join(".git");
    let meta = fs::symlink_metadata(&dot_git).ok()?;
    if meta.file_type().is_symlink() {
        return None;
    }
    if meta.is_dir() {
        return Some(dot_git);
    }
    crate::fs::parse_gitdir_file(wt_path)
}

fn read_head_branch(wt_path: &Path, env: &BTreeMap<String, String>) -> Option<String> {
    let git_dir = resolve_git_dir_no_follow(wt_path)?;
    let head =
        crate::fs::read_bounded_no_follow(&git_dir.join("HEAD"), crate::fs::MAX_GIT_MARKER_BYTES)
            .ok()?;
    let trimmed = head.trim();
    if trimmed == REFTABLE_HEAD_PLACEHOLDER {
        return git::git(
            wt_path,
            &["symbolic-ref", "--quiet", "--short", "HEAD"],
            env,
        )
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty() && s != ".invalid");
    }
    trimmed
        .strip_prefix("ref: refs/heads/")
        .filter(|s| !s.is_empty() && *s != ".invalid")
        .map(str::to_owned)
}

fn with_optional_lock<T>(lock_path: Option<&Path>, work: impl FnOnce() -> Result<T>) -> Result<T> {
    match lock_path {
        Some(path) => with_file_lock(path, work),
        None => work(),
    }
}

pub(crate) struct LazyFileLock<'a> {
    path: &'a Path,
    file: Option<fs::File>,
}

impl LazyFileLock<'_> {
    pub(crate) fn ensure_locked(&mut self) -> Result<()> {
        if self.file.is_none() {
            let file = tiechui_config::private::open_lock(self.path)?;
            file.lock()?;
            self.file = Some(file);
        }
        Ok(())
    }
}

impl Drop for LazyFileLock<'_> {
    fn drop(&mut self) {
        if let Some(file) = self.file.take() {
            let _ = file.unlock();
        }
    }
}

pub(crate) fn with_existing_file_lock<T>(
    lock_path: &Path,
    work: impl FnOnce(&mut LazyFileLock<'_>) -> Result<T>,
) -> Result<T> {
    let key = crate::win_path::path_key(&resolve_existing_prefix(lock_path));
    let mutex = process_mutex(&key);
    let _guard = lock(&mutex);
    let mut file_lock = LazyFileLock {
        path: lock_path,
        file: None,
    };
    match fs::symlink_metadata(lock_path) {
        Ok(_) => file_lock.ensure_locked()?,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(err.into()),
    }
    work(&mut file_lock)
}

pub(crate) fn with_file_lock<T>(lock_path: &Path, work: impl FnOnce() -> Result<T>) -> Result<T> {
    let key = crate::win_path::path_key(&resolve_existing_prefix(lock_path));
    let mutex = process_mutex(&key);
    let _guard = lock(&mutex);
    let file = tiechui_config::private::open_lock(lock_path)?;
    file.lock()?;
    let result = work();
    let _ = file.unlock();
    result
}

pub(crate) fn process_mutex(key: &Path) -> Arc<Mutex<()>> {
    static LOCKS: OnceLock<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>> = OnceLock::new();
    let mut locks = lock(LOCKS.get_or_init(Mutex::default));
    locks.retain(|_, mutex| Arc::strong_count(mutex) > 1);
    locks.entry(key.to_path_buf()).or_default().clone()
}

fn path_str(path: &Path) -> Result<&str> {
    path.to_str()
        .ok_or_else(|| crate::Error(format!("non-UTF-8 path {}", path.display())))
}

pub(crate) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX)
}

pub(crate) fn utc_ymd(millis: u64) -> (i64, i64, i64) {
    let days = (millis / 86_400_000) as i64 + 719_468;
    let era = days.div_euclid(146_097);
    let doe = days.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    (year, m, d)
}

fn utc_yyyymmdd(millis: u64) -> String {
    let (year, m, d) = utc_ymd(millis);
    format!("{year:04}{m:02}{d:02}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remove_worktree_dir_safely_unlinks_directory_links_and_readonly_files_without_entering_targets()
     {
        let temp = tempfile::tempdir().unwrap();
        let external = temp.path().join("external-shared");
        fs::create_dir_all(external.join("nested")).unwrap();
        fs::write(external.join("nested/keep.txt"), "do-not-delete\n").unwrap();

        let wt = temp.path().join("fake-wt");
        fs::create_dir_all(wt.join("node_modules")).unwrap();
        fs::write(wt.join(".git"), "gitdir: /tmp/nowhere\n").unwrap();
        let ro_file = wt.join("readonly.dat");
        fs::write(&ro_file, "ro").unwrap();
        let mut perms = fs::metadata(&ro_file).unwrap().permissions();
        perms.set_readonly(true);
        fs::set_permissions(&ro_file, perms).unwrap();

        let link_path = wt.join("node_modules").join("shared-pkg");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&external, &link_path).unwrap();
        #[cfg(windows)]
        {
            let status = std::process::Command::new("cmd")
                .args([
                    "/C",
                    "mklink",
                    "/J",
                    link_path.to_str().unwrap(),
                    external.to_str().unwrap(),
                ])
                .status()
                .unwrap();
            assert!(status.success());
        }

        remove_worktree_dir_safely(&wt).unwrap();
        assert!(!wt.exists());
        assert_eq!(
            fs::read_to_string(external.join("nested/keep.txt")).unwrap(),
            "do-not-delete\n"
        );
    }
}
