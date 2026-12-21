use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use crate::worktree_script::{WaitOutcome, wait_for_child_until};
use crate::{Result, fail, git, worktree_carry};

pub const DEFAULT_SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(10);
const PIPE_RECV_GRACE: Duration = Duration::from_millis(200);
const CHECKPOINT_REF_PREFIX: &str = "refs/tiechui/checkpoints/";
const HASH_OBJECT_CHUNK: usize = 128;

pub(crate) const NO_EOL_ARGS: [&str; 6] = [
    "-c",
    "core.autocrlf=false",
    "-c",
    "core.eol=lf",
    "-c",
    "core.safecrlf=false",
];

pub(crate) fn with_no_eol_args<'a>(args: &[&'a str]) -> Vec<&'a str> {
    let mut out = Vec::with_capacity(NO_EOL_ARGS.len() + args.len());
    out.extend_from_slice(&NO_EOL_ARGS);
    out.extend_from_slice(args);
    out
}

#[derive(Debug, Clone)]
struct TreeEntry {
    mode: String,
    oid: String,
    path: Vec<u8>,
}

struct SnapshotTreeListing {
    all_paths: BTreeSet<Vec<u8>>,
    checkout_entries: Vec<TreeEntry>,
    gitlinks: Vec<Vec<u8>>,
}

struct StatusPathChanges {
    deleted: Vec<Vec<u8>>,
    non_deleted: Vec<Vec<u8>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeSnapshot {
    pub reference: String,
    pub tree: String,
}

pub fn checkpoint_session_ref_prefix(session_id: &str) -> String {
    format!(
        "{CHECKPOINT_REF_PREFIX}{}/",
        sanitize_ref_component(session_id)
    )
}

pub fn checkpoint_ref_name(session_id: &str, anchor_id: &str) -> String {
    format!(
        "{}{}",
        checkpoint_session_ref_prefix(session_id),
        sanitize_ref_component(anchor_id)
    )
}

fn sanitize_ref_component(raw: &str) -> String {
    if raw.is_empty() {
        return "_".into();
    }
    let mut out = String::with_capacity(raw.len());
    for byte in raw.bytes() {
        if byte.is_ascii_alphanumeric() || byte == b'-' {
            out.push(byte as char);
        } else {
            use std::fmt::Write as _;
            let _ = write!(out, "_{byte:02x}");
        }
    }
    out
}

pub fn capture_worktree_snapshot(
    worktree_root: &Path,
    session_id: &str,
    anchor_id: &str,
) -> Result<WorktreeSnapshot> {
    capture_worktree_snapshot_with_env(
        worktree_root,
        session_id,
        anchor_id,
        DEFAULT_SNAPSHOT_TIMEOUT,
        &BTreeMap::new(),
    )
}

pub fn capture_worktree_snapshot_with_env(
    worktree_root: &Path,
    session_id: &str,
    anchor_id: &str,
    timeout: Duration,
    env: &BTreeMap<String, String>,
) -> Result<WorktreeSnapshot> {
    capture_worktree_snapshot_cancellable(worktree_root, session_id, anchor_id, timeout, env, None)
}

pub fn capture_worktree_snapshot_cancellable(
    worktree_root: &Path,
    session_id: &str,
    anchor_id: &str,
    timeout: Duration,
    env: &BTreeMap<String, String>,
    is_cancelled: Option<&dyn Fn() -> bool>,
) -> Result<WorktreeSnapshot> {
    let runner = BoundedGit::new(timeout, is_cancelled);
    let toplevel = resolve_toplevel(&runner, worktree_root, env)?;
    let tree = build_snapshot_tree(&runner, &toplevel, env)?;
    let reference = checkpoint_ref_name(session_id, anchor_id);
    runner.run(&toplevel, &["update-ref", &reference, &tree], None, env)?;
    Ok(WorktreeSnapshot { reference, tree })
}

pub fn is_git_worktree(path: &Path) -> bool {
    let runner = BoundedGit::new(DEFAULT_SNAPSHOT_TIMEOUT, None);
    let env = env_without_index(&BTreeMap::new());
    try_resolve_toplevel(&runner, path, &env).is_some()
}

pub fn pin_worktree_snapshot_ref(
    worktree_root: &Path,
    session_id: &str,
    anchor_id: &str,
    tree: &str,
    env: &BTreeMap<String, String>,
) -> Result<WorktreeSnapshot> {
    let runner = BoundedGit::new(DEFAULT_SNAPSHOT_TIMEOUT, None);
    let real_env = env_without_index(env);
    let toplevel = resolve_toplevel(&runner, worktree_root, &real_env)?;
    verify_snapshot_tree(&runner, &toplevel, tree, &real_env)?;
    let reference = checkpoint_ref_name(session_id, anchor_id);
    runner.run(
        &toplevel,
        &["update-ref", &reference, tree],
        None,
        &real_env,
    )?;
    Ok(WorktreeSnapshot {
        reference,
        tree: tree.to_owned(),
    })
}

pub fn delete_worktree_snapshot_refs(
    worktree_root: &Path,
    refs: &[String],
    env: &BTreeMap<String, String>,
) -> Result<usize> {
    let requested: BTreeSet<&str> = refs
        .iter()
        .map(String::as_str)
        .filter(|r| r.starts_with(CHECKPOINT_REF_PREFIX))
        .collect();
    if requested.is_empty() {
        return Ok(0);
    }
    let runner = BoundedGit::new(DEFAULT_SNAPSHOT_TIMEOUT, None);
    let real_env = env_without_index(env);
    let Some(toplevel) = try_resolve_toplevel(&runner, worktree_root, &real_env) else {
        return Ok(0);
    };
    let existing = list_checkpoint_refs(&runner, &toplevel, CHECKPOINT_REF_PREFIX, &real_env)?;
    let to_delete: Vec<String> = existing
        .into_iter()
        .filter(|r| requested.contains(r.as_str()))
        .collect();
    delete_existing_refs(&runner, &toplevel, &to_delete, &real_env)
}

pub fn delete_session_checkpoint_refs(
    worktree_root: &Path,
    session_id: &str,
    env: &BTreeMap<String, String>,
) -> Result<usize> {
    let runner = BoundedGit::new(DEFAULT_SNAPSHOT_TIMEOUT, None);
    let real_env = env_without_index(env);
    let Some(toplevel) = try_resolve_toplevel(&runner, worktree_root, &real_env) else {
        return Ok(0);
    };
    let prefix = checkpoint_session_ref_prefix(session_id);
    let refs = list_checkpoint_refs(&runner, &toplevel, &prefix, &real_env)?;
    delete_existing_refs(&runner, &toplevel, &refs, &real_env)
}

pub fn prune_orphan_checkpoint_refs(
    repo_root: &Path,
    active_session_ids: &BTreeSet<String>,
    env: &BTreeMap<String, String>,
) -> Result<usize> {
    let runner = BoundedGit::new(DEFAULT_SNAPSHOT_TIMEOUT, None);
    let real_env = env_without_index(env);
    let Some(toplevel) = try_resolve_toplevel(&runner, repo_root, &real_env) else {
        return Ok(0);
    };
    let active_sanitized: BTreeSet<String> = active_session_ids
        .iter()
        .map(|id| sanitize_ref_component(id))
        .collect();
    let existing = list_checkpoint_refs(&runner, &toplevel, CHECKPOINT_REF_PREFIX, &real_env)?;
    let orphans: Vec<String> = existing
        .into_iter()
        .filter(|reference| {
            let session_part = reference
                .strip_prefix(CHECKPOINT_REF_PREFIX)
                .and_then(|rest| rest.split('/').next())
                .unwrap_or("");
            !active_sanitized.contains(session_part)
        })
        .collect();
    delete_existing_refs(&runner, &toplevel, &orphans, &real_env)
}

fn try_resolve_toplevel(
    runner: &BoundedGit<'_>,
    path: &Path,
    env: &BTreeMap<String, String>,
) -> Option<PathBuf> {
    path.is_dir()
        .then(|| resolve_toplevel(runner, path, env).ok())
        .flatten()
}

fn list_checkpoint_refs(
    runner: &BoundedGit<'_>,
    toplevel: &Path,
    prefix: &str,
    env: &BTreeMap<String, String>,
) -> Result<Vec<String>> {
    let out = runner.run(
        toplevel,
        &["for-each-ref", "--format=%(refname)", prefix],
        None,
        env,
    )?;
    Ok(out
        .lines()
        .map(str::trim)
        .filter(|line| line.starts_with(CHECKPOINT_REF_PREFIX))
        .map(str::to_owned)
        .collect())
}

fn delete_existing_refs(
    runner: &BoundedGit<'_>,
    toplevel: &Path,
    refs: &[String],
    env: &BTreeMap<String, String>,
) -> Result<usize> {
    if refs.is_empty() {
        return Ok(0);
    }
    let mut stdin = Vec::new();
    for reference in refs {
        stdin.extend_from_slice(b"delete ");
        stdin.extend_from_slice(reference.as_bytes());
        stdin.push(0);
        stdin.push(0);
    }
    runner.run(
        toplevel,
        &["update-ref", "--stdin", "-z"],
        Some(&stdin),
        env,
    )?;
    Ok(refs.len())
}

pub fn has_worktree_snapshot_tree(
    worktree_root: &Path,
    tree: &str,
    env: &BTreeMap<String, String>,
) -> bool {
    if !is_hex_oid(tree) {
        return false;
    }
    let runner = BoundedGit::new(DEFAULT_SNAPSHOT_TIMEOUT, None);
    let real_env = env_without_index(env);
    resolve_toplevel(&runner, worktree_root, &real_env)
        .and_then(|toplevel| verify_snapshot_tree(&runner, &toplevel, tree, &real_env))
        .is_ok()
}

pub fn restore_worktree_snapshot(worktree_root: &Path, tree: &str) -> Result<()> {
    restore_worktree_snapshot_with_env(
        worktree_root,
        tree,
        DEFAULT_SNAPSHOT_TIMEOUT,
        &BTreeMap::new(),
    )
}

pub fn restore_worktree_snapshot_with_env(
    worktree_root: &Path,
    tree: &str,
    timeout: Duration,
    env: &BTreeMap<String, String>,
) -> Result<()> {
    restore_worktree_snapshot_cancellable(worktree_root, tree, timeout, env, None)
}

pub fn restore_worktree_snapshot_cancellable(
    worktree_root: &Path,
    tree: &str,
    timeout: Duration,
    env: &BTreeMap<String, String>,
    is_cancelled: Option<&dyn Fn() -> bool>,
) -> Result<()> {
    let runner = BoundedGit::new(timeout, is_cancelled);
    let real_env = env_without_index(env);
    let toplevel = resolve_toplevel(&runner, worktree_root, &real_env)?;
    verify_snapshot_tree(&runner, &toplevel, tree, &real_env)?;
    let stale_candidates = collect_tracked_and_cached_paths(&runner, &toplevel, &real_env)?;
    let listing = list_snapshot_tree_entries(&runner, &toplevel, tree, &real_env)?;
    materialize_tree_entries(&runner, &toplevel, &listing.checkout_entries, &real_env)?;
    seed_index(&runner, &toplevel, &real_env)?;
    remove_paths_absent_from_tree(&toplevel, &stale_candidates, &listing.all_paths)?;
    prune_untracked_non_ignored(&runner, &toplevel, &listing.all_paths, &real_env)?;
    let refresh_args = with_no_eol_args(&["update-index", "-q", "--refresh"]);
    let _ = runner.run_bytes(&toplevel, &refresh_args, None, &real_env);
    Ok(())
}

/// Writes `paths` from `tree` with their Git modes, symlinks included, leaving the index and
/// every other file alone. Each path must be a file or symlink in `tree`.
pub fn checkout_tree_paths(worktree_root: &Path, tree: &str, paths: &[String]) -> Result<()> {
    checkout_tree_paths_with_env(worktree_root, tree, paths, &BTreeMap::new())
}

pub(crate) fn checkout_tree_paths_with_env(
    worktree_root: &Path,
    tree: &str,
    paths: &[String],
    env: &BTreeMap<String, String>,
) -> Result<()> {
    if paths.is_empty() {
        return Ok(());
    }
    let runner = BoundedGit::new(DEFAULT_SNAPSHOT_TIMEOUT, None);
    let real_env = env_without_index(env);
    let toplevel = resolve_toplevel(&runner, worktree_root, &real_env)?;
    let listing = list_snapshot_tree_entries(&runner, &toplevel, tree, &real_env)?;
    let wanted: BTreeSet<&[u8]> = paths.iter().map(String::as_bytes).collect();
    let selected: Vec<TreeEntry> = listing
        .checkout_entries
        .into_iter()
        .filter(|entry| wanted.contains(entry.path.as_slice()))
        .collect();
    materialize_tree_entries(&runner, &toplevel, &selected, &real_env)
}

pub(crate) fn checkout_full_tree_with_env(
    worktree_root: &Path,
    rev: &str,
    env: &BTreeMap<String, String>,
) -> Result<()> {
    let runner = BoundedGit::new(DEFAULT_SNAPSHOT_TIMEOUT, None);
    let real_env = env_without_index(env);
    let toplevel = resolve_toplevel(&runner, worktree_root, &real_env)?;
    let spec = format!("{rev}^{{tree}}");
    let tree = runner
        .run(
            &toplevel,
            &["rev-parse", "--verify", "-q", &spec],
            None,
            &real_env,
        )?
        .trim()
        .to_owned();
    let listing = list_snapshot_tree_entries(&runner, &toplevel, &tree, &real_env)?;
    materialize_tree_entries(&runner, &toplevel, &listing.checkout_entries, &real_env)?;
    for rel in listing.gitlinks {
        fs::create_dir_all(worktree_carry::safe_join_rel_bytes(&toplevel, &rel)?)?;
    }
    let read_args = with_no_eol_args(&["read-tree", &tree]);
    runner.run(&toplevel, &read_args, None, &real_env)?;
    let refresh_args = with_no_eol_args(&["update-index", "-q", "--refresh"]);
    let _ = runner.run_bytes(&toplevel, &refresh_args, None, &real_env);
    Ok(())
}

pub(crate) fn stage_raw_changes_with_env(
    toplevel: &Path,
    idx_env: &BTreeMap<String, String>,
    deleted: &[String],
    non_deleted: &[String],
) -> Result<()> {
    let runner = BoundedGit::new(DEFAULT_SNAPSHOT_TIMEOUT, None);
    let deleted_bytes: Vec<Vec<u8>> = deleted.iter().map(|s| s.as_bytes().to_vec()).collect();
    let non_deleted_bytes: Vec<Vec<u8>> =
        non_deleted.iter().map(|s| s.as_bytes().to_vec()).collect();
    stage_changes_bytes(
        &runner,
        toplevel,
        idx_env,
        &deleted_bytes,
        &non_deleted_bytes,
    )
}

pub fn diff_worktree_snapshot_with_env(
    worktree_root: &Path,
    tree: &str,
    timeout: Duration,
    env: &BTreeMap<String, String>,
    is_cancelled: Option<&dyn Fn() -> bool>,
) -> Result<Vec<String>> {
    let runner = BoundedGit::new(timeout, is_cancelled);
    let real_env = env_without_index(env);
    let toplevel = resolve_toplevel(&runner, worktree_root, &real_env)?;
    verify_snapshot_tree(&runner, &toplevel, tree, &real_env)?;
    let temp_dir = worktree_carry::TempIndexDir::create()?;
    let idx_env = worktree_carry::env_with_index(&real_env, &temp_dir.path.join("diff.index"))?;
    let read_args = with_no_eol_args(&["read-tree", tree]);
    runner.run(&toplevel, &read_args, None, &idx_env)?;
    let porcelain = read_porcelain_status(&runner, &toplevel, &idx_env)?;
    let paths: BTreeSet<String> = porcelain
        .split(|&b| b == 0)
        .filter(|record| record.len() > 3 && record[1] != b' ')
        .map(|record| String::from_utf8_lossy(&record[3..]).into_owned())
        .collect();
    Ok(paths.into_iter().collect())
}

fn is_hex_oid(raw: &str) -> bool {
    !raw.is_empty() && raw.bytes().all(|b| b.is_ascii_hexdigit())
}

fn env_without_index(env: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    let mut clean = env.clone();
    clean.remove("GIT_INDEX_FILE");
    clean
}

fn verify_snapshot_tree(
    runner: &BoundedGit<'_>,
    toplevel: &Path,
    tree: &str,
    env: &BTreeMap<String, String>,
) -> Result<()> {
    if !is_hex_oid(tree) {
        return fail(format!("invalid snapshot tree oid: {tree}"));
    }
    let spec = format!("{tree}^{{tree}}");
    runner
        .run(toplevel, &["rev-parse", "--verify", "-q", &spec], None, env)
        .map(|_| ())
}

fn collect_tracked_and_cached_paths(
    runner: &BoundedGit<'_>,
    toplevel: &Path,
    env: &BTreeMap<String, String>,
) -> Result<BTreeSet<Vec<u8>>> {
    let cached = runner.run_bytes(toplevel, &["ls-files", "-z", "--cached"], None, env)?;
    let mut paths: BTreeSet<Vec<u8>> = cached
        .split(|&b| b == 0)
        .filter(|entry| !entry.is_empty())
        .map(<[u8]>::to_vec)
        .collect();
    if runner
        .run(
            toplevel,
            &["rev-parse", "--verify", "-q", "HEAD^{tree}"],
            None,
            env,
        )
        .is_ok()
    {
        let head_out = runner.run_bytes(
            toplevel,
            &["ls-tree", "-r", "-z", "--name-only", "HEAD"],
            None,
            env,
        )?;
        paths.extend(
            head_out
                .split(|&b| b == 0)
                .filter(|entry| !entry.is_empty())
                .map(<[u8]>::to_vec),
        );
    }
    Ok(paths)
}

fn list_snapshot_tree_entries(
    runner: &BoundedGit<'_>,
    toplevel: &Path,
    tree: &str,
    env: &BTreeMap<String, String>,
) -> Result<SnapshotTreeListing> {
    let raw = runner.run_bytes(toplevel, &["ls-tree", "-r", "-z", tree], None, env)?;
    Ok(parse_ls_tree_entries(&raw))
}

fn parse_ls_tree_entries(raw: &[u8]) -> SnapshotTreeListing {
    let mut all_paths = BTreeSet::new();
    let mut checkout_entries = Vec::new();
    let mut gitlinks = Vec::new();
    for record in raw.split(|&b| b == 0).filter(|entry| !entry.is_empty()) {
        let Some(tab) = record.iter().position(|&b| b == b'\t') else {
            continue;
        };
        let Ok(meta) = std::str::from_utf8(&record[..tab]) else {
            continue;
        };
        let path = &record[tab + 1..];
        let mut parts = meta.split_whitespace();
        let (Some(mode), Some(_kind), Some(oid)) = (parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        all_paths.insert(path.to_vec());
        if mode == "160000" {
            gitlinks.push(path.to_vec());
        } else {
            checkout_entries.push(TreeEntry {
                mode: mode.to_owned(),
                oid: oid.to_owned(),
                path: path.to_vec(),
            });
        }
    }
    SnapshotTreeListing {
        all_paths,
        checkout_entries,
        gitlinks,
    }
}

const STREAM_COPY_BUF: usize = 64 * 1024;

fn materialize_tree_entries(
    runner: &BoundedGit<'_>,
    toplevel: &Path,
    entries: &[TreeEntry],
    env: &BTreeMap<String, String>,
) -> Result<()> {
    if entries.is_empty() {
        return Ok(());
    }
    for entry in entries {
        worktree_carry::prepare_checkout_target_bytes(toplevel, &entry.path)?;
    }
    let exec_mask = probe_umask_exec_permissions();
    stream_cat_file_batch(runner, toplevel, entries, exec_mask, env)
}

fn build_batch_stdin(entries: &[TreeEntry]) -> Vec<u8> {
    let mut stdin_bytes = Vec::with_capacity(entries.len() * 42);
    for entry in entries {
        stdin_bytes.extend_from_slice(entry.oid.as_bytes());
        stdin_bytes.push(b'\n');
    }
    stdin_bytes
}

fn spawn_batch_stream_worker(
    child: &mut Child,
    toplevel: &Path,
    entries: &[TreeEntry],
    exec_mask: u32,
) -> Result<(PipeRx, Receiver<Result<()>>)> {
    let stdin_bytes = build_batch_stdin(entries);
    if let Some(mut stdin_pipe) = child.stdin.take() {
        std::thread::spawn(move || {
            let _ = stdin_pipe.write_all(&stdin_bytes);
        });
    }
    let stderr_rx = child.stderr.take().map(spawn_pipe_reader);
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| crate::Error("git cat-file stdout unavailable".into()))?;
    let root = toplevel.to_path_buf();
    let owned_entries = entries.to_vec();
    let (stream_tx, stream_rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut reader = BufReader::with_capacity(STREAM_COPY_BUF, stdout);
        let res = stream_entries_from_reader(&mut reader, &root, &owned_entries, exec_mask);
        let _ = stream_tx.send(res);
    });
    Ok((stderr_rx, stream_rx))
}

fn stream_cat_file_batch(
    runner: &BoundedGit<'_>,
    toplevel: &Path,
    entries: &[TreeEntry],
    exec_mask: u32,
    env: &BTreeMap<String, String>,
) -> Result<()> {
    runner.check_budget()?;
    let mut child = spawn_git_process(toplevel, &["cat-file", "--batch"], true, env)?;
    let (stderr_rx, stream_rx) =
        spawn_batch_stream_worker(&mut child, toplevel, entries, exec_mask)?;
    match wait_for_child_until(&mut child, runner.deadline, runner.is_cancelled) {
        WaitOutcome::Exited(status) => {
            let stderr = recv_pipe(stderr_rx);
            git::decode_status_bytes(status, &[], &stderr)?;
            stream_rx
                .recv_timeout(Duration::from_secs(5))
                .map_err(|_| crate::Error("git cat-file stream worker did not finish".into()))?
        }
        WaitOutcome::TimedOut => fail(format!(
            "git snapshot timed out after {}ms",
            runner.timeout.as_millis()
        )),
        WaitOutcome::Cancelled => fail("git snapshot cancelled"),
        WaitOutcome::Failed(err) => Err(err.into()),
    }
}

fn stream_entries_from_reader(
    reader: &mut BufReader<impl Read>,
    toplevel: &Path,
    entries: &[TreeEntry],
    exec_mask: u32,
) -> Result<()> {
    let mut header = String::new();
    for entry in entries {
        header.clear();
        let n = reader.read_line(&mut header)?;
        if n == 0 {
            return fail(format!("truncated cat-file header for {}", entry.oid));
        }
        let size = parse_cat_file_header(&header)?;
        stream_one_entry(reader, toplevel, entry, size, exec_mask)?;
        consume_batch_newline(reader)?;
    }
    Ok(())
}

fn parse_cat_file_header(header: &str) -> Result<u64> {
    let parts: Vec<&str> = header.split_whitespace().collect();
    if parts.len() != 3 || parts[1] != "blob" {
        return fail(format!("unexpected cat-file response: {}", header.trim()));
    }
    parts[2]
        .parse::<u64>()
        .map_err(|_| crate::Error(format!("invalid blob size in {}", header.trim())))
}

fn consume_batch_newline(reader: &mut impl Read) -> Result<()> {
    let mut nl = [0_u8; 1];
    reader.read_exact(&mut nl)?;
    if nl[0] != b'\n' {
        return fail("missing trailing newline in cat-file --batch stream");
    }
    Ok(())
}

fn copy_exact_stream(
    reader: &mut impl Read,
    writer: &mut impl Write,
    size: u64,
    oid: &str,
) -> Result<()> {
    let copied = std::io::copy(&mut reader.take(size), writer)?;
    if copied != size {
        return fail(format!("truncated blob body for {oid}"));
    }
    Ok(())
}

fn prepare_entry_file_target(toplevel: &Path, rel_path: &[u8]) -> Result<PathBuf> {
    let target = worktree_carry::safe_join_rel_bytes(toplevel, rel_path)?;
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)?;
    }
    clear_existing_file(&target)?;
    Ok(target)
}

fn stream_one_entry(
    reader: &mut impl Read,
    toplevel: &Path,
    entry: &TreeEntry,
    size: u64,
    exec_mask: u32,
) -> Result<()> {
    let target = prepare_entry_file_target(toplevel, &entry.path)?;
    if entry.mode == "120000" {
        let mut bytes = Vec::with_capacity(usize::try_from(size).unwrap_or(0));
        copy_exact_stream(reader, &mut bytes, size, &entry.oid)?;
        return write_symlink_target(&target, &bytes);
    }
    let file = File::create(&target)?;
    let mut writer = BufWriter::with_capacity(STREAM_COPY_BUF, file);
    copy_exact_stream(reader, &mut writer, size, &entry.oid)?;
    let file = writer.into_inner().map_err(|err| err.into_error())?;
    set_materialized_mode(&file, &target, &entry.mode, exec_mask)
}

fn clear_existing_file(target: &Path) -> Result<()> {
    match fs::symlink_metadata(target) {
        Ok(meta) => {
            #[cfg(windows)]
            if !meta.file_type().is_symlink() && meta.permissions().readonly() {
                let mut perms = meta.permissions();
                perms.set_readonly(false);
                let _ = fs::set_permissions(target, perms);
            }
            let _ = meta;
            fs::remove_file(target).map_err(Into::into)
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err.into()),
    }
}

#[cfg(unix)]
fn write_symlink_target(target: &Path, bytes: &[u8]) -> Result<()> {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    std::os::unix::fs::symlink(OsStr::from_bytes(bytes), target).map_err(Into::into)
}

#[cfg(not(unix))]
fn write_symlink_target(target: &Path, bytes: &[u8]) -> Result<()> {
    fs::write(target, bytes).map_err(Into::into)
}

#[cfg(unix)]
fn probe_umask_exec_permissions() -> u32 {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    let Ok(temp) = tempfile::tempdir() else {
        return 0o755;
    };
    let probe = temp.path().join("umask-probe");
    if fs::DirBuilder::new().mode(0o777).create(&probe).is_err() {
        return 0o755;
    }
    fs::metadata(&probe)
        .map(|meta| meta.permissions().mode() & 0o777)
        .unwrap_or(0o755)
}

#[cfg(not(unix))]
fn probe_umask_exec_permissions() -> u32 {
    0o755
}

#[cfg(unix)]
fn set_materialized_mode(file: &File, _target: &Path, mode: &str, exec_mask: u32) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let unix_mode = if mode == "100755" {
        exec_mask
    } else {
        exec_mask & 0o666
    };
    file.set_permissions(fs::Permissions::from_mode(unix_mode))
        .map_err(Into::into)
}

#[cfg(not(unix))]
fn set_materialized_mode(_file: &File, _target: &Path, _mode: &str, _exec_mask: u32) -> Result<()> {
    Ok(())
}

fn remove_paths_absent_from_tree(
    toplevel: &Path,
    candidates: &BTreeSet<Vec<u8>>,
    all_tree_paths: &BTreeSet<Vec<u8>>,
) -> Result<()> {
    for rel in candidates {
        if !all_tree_paths.contains(rel) {
            worktree_carry::remove_worktree_path_bytes(toplevel, rel)?;
        }
    }
    Ok(())
}

fn prune_untracked_non_ignored(
    runner: &BoundedGit<'_>,
    toplevel: &Path,
    all_tree_paths: &BTreeSet<Vec<u8>>,
    env: &BTreeMap<String, String>,
) -> Result<()> {
    if remove_other_files_once(runner, toplevel, all_tree_paths, env)? {
        let _ = remove_other_files_once(runner, toplevel, all_tree_paths, env)?;
    }
    Ok(())
}

fn remove_other_files_once(
    runner: &BoundedGit<'_>,
    toplevel: &Path,
    all_tree_paths: &BTreeSet<Vec<u8>>,
    env: &BTreeMap<String, String>,
) -> Result<bool> {
    let others = runner.run_bytes(
        toplevel,
        &["ls-files", "-z", "--others", "--exclude-standard"],
        None,
        env,
    )?;
    let mut removed_gitignore = false;
    for rel in others.split(|&b| b == 0).filter(|entry| !entry.is_empty()) {
        if all_tree_paths.contains(rel) {
            continue;
        }
        if rel == b".gitignore" || rel.ends_with(b"/.gitignore") {
            removed_gitignore = true;
        }
        worktree_carry::remove_worktree_path_bytes(toplevel, rel)?;
    }
    Ok(removed_gitignore)
}

fn build_snapshot_tree(
    runner: &BoundedGit<'_>,
    toplevel: &Path,
    env: &BTreeMap<String, String>,
) -> Result<String> {
    let temp_dir = worktree_carry::TempIndexDir::create()?;
    let idx_env = worktree_carry::env_with_index(env, &temp_dir.path.join("capture.index"))?;
    seed_index(runner, toplevel, &idx_env)?;
    let porcelain = read_porcelain_status(runner, toplevel, &idx_env)?;
    let changes = collect_status_paths_bytes(toplevel, &porcelain)?;
    stage_changes_bytes(
        runner,
        toplevel,
        &idx_env,
        &changes.deleted,
        &changes.non_deleted,
    )?;
    Ok(runner
        .run(toplevel, &["write-tree"], None, &idx_env)?
        .trim()
        .to_owned())
}

fn read_porcelain_status(
    runner: &BoundedGit<'_>,
    toplevel: &Path,
    idx_env: &BTreeMap<String, String>,
) -> Result<Vec<u8>> {
    let args = with_no_eol_args(&[
        "status",
        "--porcelain=v1",
        "-z",
        "--no-renames",
        "--untracked-files=all",
        "--ignore-submodules=all",
    ]);
    runner.run_bytes(toplevel, &args, None, idx_env)
}

enum StatusPathKind {
    Skip,
    Deleted,
    Present,
}

fn classify_status_path(toplevel: &Path, status: &[u8], rel: &[u8]) -> Result<StatusPathKind> {
    if worktree_carry::is_internal_ephemeral_rel_bytes(rel) {
        return Ok(StatusPathKind::Skip);
    }
    if status[1] == b'D' {
        return Ok(StatusPathKind::Deleted);
    }
    let full = worktree_carry::safe_join_rel_bytes(toplevel, rel)?;
    match fs::symlink_metadata(&full) {
        Ok(meta) if meta.is_dir() => Ok(StatusPathKind::Skip),
        Ok(_) => Ok(StatusPathKind::Present),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(StatusPathKind::Deleted),
        Err(err) => Err(err.into()),
    }
}

fn collect_status_paths_bytes(toplevel: &Path, porcelain: &[u8]) -> Result<StatusPathChanges> {
    let mut deleted = Vec::new();
    let mut non_deleted = Vec::new();
    for record in porcelain.split(|&b| b == 0).filter(|r| r.len() > 3) {
        let rel = &record[3..];
        match classify_status_path(toplevel, &record[..2], rel)? {
            StatusPathKind::Skip => {}
            StatusPathKind::Deleted => deleted.push(rel.to_vec()),
            StatusPathKind::Present => non_deleted.push(rel.to_vec()),
        }
    }
    Ok(StatusPathChanges {
        deleted,
        non_deleted,
    })
}

fn resolve_toplevel(
    runner: &BoundedGit<'_>,
    worktree_root: &Path,
    env: &BTreeMap<String, String>,
) -> Result<PathBuf> {
    let mut raw = runner.run_bytes(worktree_root, &["rev-parse", "--show-toplevel"], None, env)?;
    while matches!(raw.last(), Some(b'\n' | b'\r')) {
        raw.pop();
    }
    if raw.is_empty() {
        return fail(format!(
            "{} is not inside a Git work tree",
            worktree_root.display()
        ));
    }
    Ok(worktree_carry::bytes_to_pathbuf(&raw))
}

fn seed_index(
    runner: &BoundedGit<'_>,
    toplevel: &Path,
    idx_env: &BTreeMap<String, String>,
) -> Result<()> {
    match runner.run(
        toplevel,
        &["rev-parse", "--verify", "-q", "HEAD^{tree}"],
        None,
        idx_env,
    ) {
        Ok(head_tree) => {
            let trimmed = head_tree.trim();
            let args = with_no_eol_args(&["read-tree", trimmed]);
            runner.run(toplevel, &args, None, idx_env)?;
        }
        Err(_) => {
            let args = with_no_eol_args(&["read-tree", "--empty"]);
            runner.run(toplevel, &args, None, idx_env)?;
        }
    }
    Ok(())
}

fn stage_changes_bytes(
    runner: &BoundedGit<'_>,
    toplevel: &Path,
    idx_env: &BTreeMap<String, String>,
    deleted: &[Vec<u8>],
    non_deleted: &[Vec<u8>],
) -> Result<()> {
    if !deleted.is_empty() {
        let stdin_bytes = worktree_carry::encode_nul_paths(deleted);
        let args = with_no_eol_args(&["update-index", "--force-remove", "-z", "--stdin"]);
        runner.run(toplevel, &args, Some(&stdin_bytes), idx_env)?;
    }
    if non_deleted.is_empty() {
        return Ok(());
    }
    let staged = hash_working_paths(runner, toplevel, idx_env, non_deleted)?;
    if staged.is_empty() {
        return Ok(());
    }
    let mut index_info = Vec::new();
    for (mode, oid, rel) in staged {
        index_info.extend_from_slice(mode.as_bytes());
        index_info.push(b' ');
        index_info.extend_from_slice(oid.as_bytes());
        index_info.push(b'\t');
        index_info.extend_from_slice(&rel);
        index_info.push(0);
    }
    let args = with_no_eol_args(&["update-index", "-z", "--index-info"]);
    runner.run(toplevel, &args, Some(&index_info), idx_env)?;
    Ok(())
}

struct WorkingPaths<'a> {
    regular: Vec<(&'static str, &'a [u8])>,
    symlinks: Vec<&'a [u8]>,
}

fn hash_working_paths(
    runner: &BoundedGit<'_>,
    toplevel: &Path,
    idx_env: &BTreeMap<String, String>,
    non_deleted: &[Vec<u8>],
) -> Result<Vec<(&'static str, String, Vec<u8>)>> {
    let paths = partition_working_paths(toplevel, non_deleted)?;
    let mut out = hash_regular_files(runner, toplevel, idx_env, &paths.regular)?;
    hash_symlink_paths(runner, toplevel, idx_env, &paths.symlinks, &mut out)?;
    Ok(out)
}

fn partition_working_paths<'a>(
    toplevel: &Path,
    non_deleted: &'a [Vec<u8>],
) -> Result<WorkingPaths<'a>> {
    let mut regular = Vec::new();
    let mut symlinks = Vec::new();
    for rel in non_deleted {
        let full = worktree_carry::safe_join_rel_bytes(toplevel, rel)?;
        let Ok(meta) = fs::symlink_metadata(&full) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            symlinks.push(rel.as_slice());
        } else if meta.is_file() {
            regular.push((file_git_mode(&meta), rel.as_slice()));
        }
    }
    Ok(WorkingPaths { regular, symlinks })
}

fn hash_symlink_paths(
    runner: &BoundedGit<'_>,
    toplevel: &Path,
    idx_env: &BTreeMap<String, String>,
    symlinks: &[&[u8]],
    out: &mut Vec<(&'static str, String, Vec<u8>)>,
) -> Result<()> {
    for &rel in symlinks {
        let full = worktree_carry::safe_join_rel_bytes(toplevel, rel)?;
        let link_bytes = fs::read_link(&full)?.into_os_string().into_encoded_bytes();
        let oid = runner
            .run(
                toplevel,
                &["hash-object", "-w", "--stdin"],
                Some(&link_bytes),
                idx_env,
            )?
            .trim()
            .to_owned();
        out.push(("120000", oid, rel.to_vec()));
    }
    Ok(())
}

fn hash_regular_files(
    runner: &BoundedGit<'_>,
    toplevel: &Path,
    idx_env: &BTreeMap<String, String>,
    files: &[(&'static str, &[u8])],
) -> Result<Vec<(&'static str, String, Vec<u8>)>> {
    let mut out = Vec::with_capacity(files.len());
    for chunk in files.chunks(HASH_OBJECT_CHUNK) {
        let path_args: Vec<OsString> = chunk
            .iter()
            .map(|(_, rel)| worktree_carry::bytes_to_os_string(rel))
            .collect();
        let mut args: Vec<&OsStr> = vec![
            OsStr::new("hash-object"),
            OsStr::new("-w"),
            OsStr::new("--no-filters"),
            OsStr::new("--"),
        ];
        args.extend(path_args.iter().map(OsString::as_os_str));
        let raw_bytes = runner.run_bytes_os(toplevel, &args, None, idx_env)?;
        let raw = String::from_utf8(raw_bytes)
            .map_err(|_| crate::Error("non-UTF-8 output from git hash-object".into()))?;
        let oids: Vec<&str> = raw
            .lines()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();
        if oids.len() != chunk.len() {
            return fail(format!(
                "git hash-object returned {} oids for {} files",
                oids.len(),
                chunk.len()
            ));
        }
        for ((mode, rel), oid) in chunk.iter().zip(oids) {
            out.push((*mode, oid.to_owned(), (*rel).to_vec()));
        }
    }
    Ok(out)
}

#[cfg(unix)]
fn file_git_mode(meta: &fs::Metadata) -> &'static str {
    use std::os::unix::fs::PermissionsExt;
    if meta.permissions().mode() & 0o111 != 0 {
        "100755"
    } else {
        "100644"
    }
}

#[cfg(not(unix))]
fn file_git_mode(_meta: &fs::Metadata) -> &'static str {
    "100644"
}

struct BoundedGit<'a> {
    deadline: Instant,
    timeout: Duration,
    is_cancelled: Option<&'a dyn Fn() -> bool>,
}

impl<'a> BoundedGit<'a> {
    fn new(timeout: Duration, is_cancelled: Option<&'a dyn Fn() -> bool>) -> Self {
        Self {
            deadline: Instant::now() + timeout,
            timeout,
            is_cancelled,
        }
    }

    fn run(
        &self,
        root: &Path,
        args: &[&str],
        stdin_bytes: Option<&[u8]>,
        env: &BTreeMap<String, String>,
    ) -> Result<String> {
        let bytes = self.run_bytes(root, args, stdin_bytes, env)?;
        String::from_utf8(bytes)
            .map_err(|_| crate::Error("non-UTF-8 output from git command".into()))
    }

    fn check_budget(&self) -> Result<()> {
        if self.is_cancelled.is_some_and(|cancelled| cancelled()) {
            return fail("git snapshot cancelled");
        }
        if Instant::now() >= self.deadline {
            return fail(format!(
                "git snapshot timed out after {}ms",
                self.timeout.as_millis()
            ));
        }
        Ok(())
    }

    fn run_bytes(
        &self,
        root: &Path,
        args: &[&str],
        stdin_bytes: Option<&[u8]>,
        env: &BTreeMap<String, String>,
    ) -> Result<Vec<u8>> {
        let os_args: Vec<&OsStr> = args.iter().map(OsStr::new).collect();
        self.run_bytes_os(root, &os_args, stdin_bytes, env)
    }

    fn run_bytes_os(
        &self,
        root: &Path,
        args: &[&OsStr],
        stdin_bytes: Option<&[u8]>,
        env: &BTreeMap<String, String>,
    ) -> Result<Vec<u8>> {
        self.check_budget()?;
        let mut child = spawn_git_process_os(root, args, stdin_bytes.is_some(), env)?;
        let (stdout_rx, stderr_rx) = attach_child_io(&mut child, stdin_bytes);
        match wait_for_child_until(&mut child, self.deadline, self.is_cancelled) {
            WaitOutcome::Exited(status) => {
                let stdout = recv_pipe(stdout_rx);
                let stderr = recv_pipe(stderr_rx);
                git::decode_status_bytes(status, &stdout, &stderr)
            }
            WaitOutcome::TimedOut => fail(format!(
                "git snapshot timed out after {}ms",
                self.timeout.as_millis()
            )),
            WaitOutcome::Cancelled => fail("git snapshot cancelled"),
            WaitOutcome::Failed(err) => Err(err.into()),
        }
    }
}

fn spawn_git_process(
    root: &Path,
    args: &[&str],
    piped_stdin: bool,
    env: &BTreeMap<String, String>,
) -> Result<Child> {
    let os_args: Vec<&OsStr> = args.iter().map(OsStr::new).collect();
    spawn_git_process_os(root, &os_args, piped_stdin, env)
}

fn spawn_git_process_os(
    root: &Path,
    args: &[&OsStr],
    piped_stdin: bool,
    env: &BTreeMap<String, String>,
) -> Result<Child> {
    let mut cmd = git::command("git", root, &["-c", "core.useReplaceRefs=false"], env);
    cmd.args(args);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    if piped_stdin {
        cmd.stdin(Stdio::piped());
    }
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    Ok(cmd.spawn()?)
}

type PipeRx = Option<Receiver<Vec<u8>>>;

fn attach_child_io(child: &mut Child, stdin_bytes: Option<&[u8]>) -> (PipeRx, PipeRx) {
    if let (Some(mut stdin_pipe), Some(bytes)) = (child.stdin.take(), stdin_bytes) {
        let payload = bytes.to_vec();
        std::thread::spawn(move || {
            let _ = stdin_pipe.write_all(&payload);
        });
    }
    (
        child.stdout.take().map(spawn_pipe_reader),
        child.stderr.take().map(spawn_pipe_reader),
    )
}

fn spawn_pipe_reader(mut pipe: impl Read + Send + 'static) -> Receiver<Vec<u8>> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = pipe.read_to_end(&mut buf);
        let _ = tx.send(buf);
    });
    rx
}

fn recv_pipe(rx: PipeRx) -> Vec<u8> {
    rx.and_then(|ch| ch.recv_timeout(PIPE_RECV_GRACE).ok())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use std::process::Command;

    use super::*;

    #[test]
    fn parse_ls_tree_and_porcelain_preserve_non_utf8_path_bytes() {
        let bad_path = b"dir/non_utf8_\xff_\xfe.txt";
        let mut ls_tree_raw = Vec::new();
        ls_tree_raw.extend_from_slice(b"100644 blob 1111111111111111111111111111111111111111\t");
        ls_tree_raw.extend_from_slice(bad_path);
        ls_tree_raw.push(0);

        let listing = parse_ls_tree_entries(&ls_tree_raw);
        assert!(listing.gitlinks.is_empty());
        assert!(listing.all_paths.contains(bad_path.as_slice()));
        assert_eq!(listing.checkout_entries.len(), 1);
        assert_eq!(listing.checkout_entries[0].path, bad_path);

        let dir = tempfile::tempdir().unwrap();
        let mut porcelain = Vec::new();
        porcelain.extend_from_slice(b" D ");
        porcelain.extend_from_slice(bad_path);
        porcelain.push(0);
        porcelain.extend_from_slice(b"?? .tiechui/worktrees/wt/ignored\0");
        porcelain.extend_from_slice(b"?? sub/.tiechui-upload-123\0");

        let changes = collect_status_paths_bytes(dir.path(), &porcelain).unwrap();
        assert_eq!(changes.deleted, vec![bad_path.to_vec()]);
        assert!(changes.non_deleted.is_empty());

        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            let joined = worktree_carry::safe_join_rel_bytes(dir.path(), bad_path).unwrap();
            assert_eq!(
                joined.file_name().unwrap().as_bytes(),
                b"non_utf8_\xff_\xfe.txt"
            );
            assert!(worktree_carry::safe_join_rel_bytes(dir.path(), b"../escape").is_err());
            assert!(worktree_carry::safe_join_rel_bytes(dir.path(), b"/abs").is_err());
            assert!(worktree_carry::safe_join_rel_bytes(dir.path(), b"").is_err());
        }
    }

    #[test]
    fn list_snapshot_tree_entries_preserves_non_utf8_bytes_from_real_git_tree() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let run_git = |args: &[&str], stdin: Option<&[u8]>| -> Vec<u8> {
            let mut cmd = Command::new("git");
            cmd.current_dir(root)
                .args(args)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            if stdin.is_some() {
                cmd.stdin(Stdio::piped());
            }
            let mut child = cmd.spawn().unwrap();
            if let (Some(mut pipe), Some(bytes)) = (child.stdin.take(), stdin) {
                pipe.write_all(bytes).unwrap();
            }
            let out = child.wait_with_output().unwrap();
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            out.stdout
        };

        run_git(&["init", "-q", "-b", "main"], None);
        let blob_oid = String::from_utf8(run_git(&["hash-object", "-w", "--stdin"], Some(b"hi\n")))
            .unwrap()
            .trim()
            .to_owned();
        let bad_name = b"bad_\xff_\xfe.txt";
        let mut mktree_input = Vec::new();
        mktree_input.extend_from_slice(format!("100644 blob {blob_oid}\t").as_bytes());
        mktree_input.extend_from_slice(bad_name);
        mktree_input.push(0);
        let tree_oid = String::from_utf8(run_git(&["mktree", "-z"], Some(&mktree_input)))
            .unwrap()
            .trim()
            .to_owned();

        let runner = BoundedGit::new(DEFAULT_SNAPSHOT_TIMEOUT, None);
        let env = BTreeMap::new();
        let listing = list_snapshot_tree_entries(&runner, root, &tree_oid, &env).unwrap();
        assert!(listing.all_paths.contains(bad_name.as_slice()));
        assert_eq!(listing.checkout_entries.len(), 1);
        assert_eq!(listing.checkout_entries[0].path, bad_name);

        // On filesystems that allow raw non-UTF-8 filenames (e.g., Linux ext4/tmpfs),
        // also prove full capture + restore round-trip without byte corruption.
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            let raw_path = root.join(OsStr::from_bytes(bad_name));
            if fs::write(&raw_path, b"raw-bytes\n").is_ok() {
                let snap = capture_worktree_snapshot(root, "sess", "a1").unwrap();
                fs::remove_file(&raw_path).unwrap();
                assert!(!raw_path.exists());
                restore_worktree_snapshot(root, &snap.tree).unwrap();
                assert_eq!(fs::read(&raw_path).unwrap(), b"raw-bytes\n");
            }
        }
    }
}
