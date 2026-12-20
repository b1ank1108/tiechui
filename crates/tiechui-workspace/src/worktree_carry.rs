use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::{Result, fail, git, worktree_snapshot};

const MAX_CARRY_FILES: usize = 2_000;
const MAX_CARRY_BYTES: u64 = 200 * 1024 * 1024;

pub(crate) struct CarriedSnapshot {
    _temp_dir: TempIndexDir,
    tree_oid: Option<String>,
    deleted: Vec<String>,
    non_deleted: Vec<String>,
}

pub(crate) struct TempIndexDir {
    pub(crate) path: PathBuf,
}

impl TempIndexDir {
    pub(crate) fn create() -> Result<Self> {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let base = std::env::temp_dir();
        let pid = std::process::id();
        for _ in 0..32 {
            let seq = SEQ.fetch_add(1, Ordering::Relaxed);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
            let candidate = base.join(format!("tiechui-wt-idx-{pid}-{seq}-{nanos}"));
            if !candidate.exists() {
                tiechui_config::private::create_dir_all(&candidate)?;
                return Ok(Self { path: candidate });
            }
        }
        fail("failed to allocate temporary Git index directory")
    }
}

impl Drop for TempIndexDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

pub(crate) fn capture_uncommitted(
    project_root: &Path,
    env: &BTreeMap<String, String>,
) -> Result<CarriedSnapshot> {
    let toplevel = git_toplevel(project_root, env)?;
    let temp_dir = TempIndexDir::create()?;
    let capture_index = temp_dir.path.join("capture.index");
    let idx_env = env_with_index(env, &capture_index)?;
    let read_args = worktree_snapshot::with_no_eol_args(&["read-tree", "HEAD"]);
    git::git(&toplevel, &read_args, &idx_env)?;
    let status_args = worktree_snapshot::with_no_eol_args(&[
        "status",
        "--porcelain=v1",
        "-z",
        "--untracked-files=all",
        "--ignore-submodules=all",
    ]);
    let porcelain = git::git(&toplevel, &status_args, &idx_env)?;
    let (deleted, non_deleted) = collect_status_paths(&toplevel, &porcelain, true)?;
    let tree_oid = stage_carried_tree(&toplevel, &idx_env, &deleted, &non_deleted)?;
    Ok(CarriedSnapshot {
        _temp_dir: temp_dir,
        tree_oid,
        deleted,
        non_deleted,
    })
}

fn stage_carried_tree(
    toplevel: &Path,
    idx_env: &BTreeMap<String, String>,
    deleted: &[String],
    non_deleted: &[String],
) -> Result<Option<String>> {
    if non_deleted.is_empty() {
        return Ok(None);
    }
    worktree_snapshot::stage_raw_changes_with_env(toplevel, idx_env, deleted, non_deleted)?;
    let tree = git::git(toplevel, &["write-tree"], idx_env)?;
    Ok(Some(tree.trim().to_owned()))
}

impl CarriedSnapshot {
    pub(crate) fn replay(&self, wt_path: &Path, env: &BTreeMap<String, String>) -> Result<()> {
        for rel in &self.deleted {
            remove_worktree_path_bytes(wt_path, rel.as_bytes())?;
        }
        let Some(tree_oid) = &self.tree_oid else {
            return Ok(());
        };
        worktree_snapshot::checkout_tree_paths_with_env(wt_path, tree_oid, &self.non_deleted, env)
    }
}

fn git_toplevel(project_root: &Path, env: &BTreeMap<String, String>) -> Result<PathBuf> {
    let raw = git::git(project_root, &["rev-parse", "--show-toplevel"], env)?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return fail(format!(
            "{} is not inside a Git work tree",
            project_root.display()
        ));
    }
    Ok(PathBuf::from(trimmed))
}

pub(crate) fn env_with_index(
    base: &BTreeMap<String, String>,
    index_path: &Path,
) -> Result<BTreeMap<String, String>> {
    let raw = index_path
        .to_str()
        .ok_or_else(|| crate::Error(format!("non-UTF-8 path {}", index_path.display())))?;
    let mut next = base.clone();
    next.insert("GIT_INDEX_FILE".into(), raw.to_owned());
    Ok(next)
}

enum EntryState {
    Skip,
    Deleted,
    Present(u64),
}

fn classify_entry(toplevel: &Path, status: &str, rel: &str) -> Result<EntryState> {
    if status.ends_with('D') {
        return Ok(EntryState::Deleted);
    }
    match fs::symlink_metadata(toplevel.join(rel)) {
        Ok(meta) if meta.is_dir() => Ok(EntryState::Skip),
        Ok(meta) => Ok(EntryState::Present(meta.len())),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(EntryState::Deleted),
        Err(err) => Err(err.into()),
    }
}

fn check_carry_limits(file_count: usize, total_bytes: u64) -> Result<()> {
    if file_count > MAX_CARRY_FILES {
        return fail(format!(
            "uncommitted changes exceed the {MAX_CARRY_FILES}-file limit for worktree carry"
        ));
    }
    if total_bytes > MAX_CARRY_BYTES {
        return fail("uncommitted changes exceed the 200 MiB size limit for worktree carry");
    }
    Ok(())
}

pub(crate) fn collect_status_paths(
    toplevel: &Path,
    porcelain: &str,
    enforce_limits: bool,
) -> Result<(Vec<String>, Vec<String>)> {
    let mut deleted = Vec::new();
    let mut non_deleted = Vec::new();
    let mut counts = (0_usize, 0_u64);
    for record in porcelain.split('\0').filter(|r| r.len() > 3) {
        record_status_entry(
            toplevel,
            &record[..2],
            &record[3..],
            enforce_limits,
            &mut counts,
            &mut deleted,
            &mut non_deleted,
        )?;
    }
    Ok((deleted, non_deleted))
}

pub(crate) fn is_internal_ephemeral_rel_bytes(rel: &[u8]) -> bool {
    let parts: Vec<&[u8]> = rel
        .split(|&b| b == b'/' || (cfg!(windows) && b == b'\\'))
        .filter(|part| !part.is_empty())
        .collect();
    if parts
        .last()
        .is_some_and(|name| name.starts_with(b".tiechui-upload-"))
    {
        return true;
    }
    parts
        .windows(2)
        .any(|w| w[0].eq_ignore_ascii_case(b".tiechui") && w[1].eq_ignore_ascii_case(b"worktrees"))
}

fn record_status_entry(
    toplevel: &Path,
    status: &str,
    rel: &str,
    enforce_limits: bool,
    counts: &mut (usize, u64),
    deleted: &mut Vec<String>,
    non_deleted: &mut Vec<String>,
) -> Result<()> {
    if is_internal_ephemeral_rel_bytes(rel.as_bytes()) {
        return Ok(());
    }
    match classify_entry(toplevel, status, rel)? {
        EntryState::Skip => {}
        EntryState::Deleted => {
            counts.0 += 1;
            if enforce_limits {
                check_carry_limits(counts.0, counts.1)?;
            }
            deleted.push(rel.to_owned());
        }
        EntryState::Present(len) => {
            counts.0 += 1;
            counts.1 = counts.1.saturating_add(len);
            if enforce_limits {
                check_carry_limits(counts.0, counts.1)?;
            }
            non_deleted.push(rel.to_owned());
        }
    }
    Ok(())
}

#[cfg(unix)]
pub(crate) fn bytes_to_os_string(bytes: &[u8]) -> OsString {
    use std::os::unix::ffi::OsStringExt;
    OsString::from_vec(bytes.to_vec())
}

#[cfg(not(unix))]
pub(crate) fn bytes_to_os_string(bytes: &[u8]) -> OsString {
    OsString::from(String::from_utf8_lossy(bytes).into_owned())
}

pub(crate) fn bytes_to_pathbuf(bytes: &[u8]) -> PathBuf {
    PathBuf::from(bytes_to_os_string(bytes))
}

pub(crate) fn encode_nul_paths(paths: &[Vec<u8>]) -> Vec<u8> {
    let mut out = Vec::new();
    for path in paths {
        out.extend_from_slice(path);
        out.push(0);
    }
    out
}

pub(crate) fn safe_join_rel_bytes(wt_path: &Path, rel: &[u8]) -> Result<PathBuf> {
    if rel.is_empty() || rel.contains(&0) {
        return fail(format!(
            "unexpected relative path in Git status: {}",
            String::from_utf8_lossy(rel)
        ));
    }
    let rel_path = bytes_to_pathbuf(rel);
    let mut joined = wt_path.to_path_buf();
    let mut count = 0usize;
    for comp in rel_path.components() {
        match comp {
            Component::Normal(part) => {
                joined.push(part);
                count += 1;
            }
            _ => {
                return fail(format!(
                    "unexpected relative path in Git status: {}",
                    String::from_utf8_lossy(rel)
                ));
            }
        }
    }
    if count == 0 {
        return fail(format!(
            "unexpected relative path in Git status: {}",
            String::from_utf8_lossy(rel)
        ));
    }
    Ok(joined)
}

pub(crate) fn remove_worktree_path_bytes(wt_path: &Path, rel: &[u8]) -> Result<()> {
    let target = safe_join_rel_bytes(wt_path, rel)?;
    if !delete_existing_entry(&target)? {
        return Ok(());
    }
    prune_empty_ancestors(wt_path, target.parent());
    Ok(())
}

fn delete_existing_entry(target: &Path) -> Result<bool> {
    match fs::symlink_metadata(target) {
        Ok(meta) if meta.is_dir() => fs::remove_dir_all(target)
            .map(|()| true)
            .map_err(Into::into),
        Ok(_) => fs::remove_file(target).map(|()| true).map_err(Into::into),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err.into()),
    }
}

fn prune_empty_ancestors(wt_path: &Path, mut current: Option<&Path>) {
    while let Some(dir) = current {
        if dir == wt_path || fs::remove_dir(dir).is_err() {
            break;
        }
        current = dir.parent();
    }
}

pub(crate) fn prepare_checkout_target_bytes(wt_path: &Path, rel: &[u8]) -> Result<()> {
    let target = safe_join_rel_bytes(wt_path, rel)?;
    let rel_path = bytes_to_pathbuf(rel);
    if let Some(parent) = rel_path.parent() {
        clear_non_dir_ancestors(wt_path, parent)?;
    }
    clear_dir_if_exists(&target)
}

fn clear_non_dir_ancestors(wt_path: &Path, rel_parent: &Path) -> Result<()> {
    let mut cursor = wt_path.to_path_buf();
    for comp in rel_parent.components() {
        if let Component::Normal(part) = comp {
            cursor.push(part);
            clear_non_dir_if_exists(&cursor)?;
        }
    }
    Ok(())
}

fn clear_non_dir_if_exists(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if !meta.is_dir() => fs::remove_file(path).map_err(Into::into),
        _ => Ok(()),
    }
}

fn clear_dir_if_exists(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => fs::remove_dir_all(path).map_err(Into::into),
        _ => Ok(()),
    }
}
