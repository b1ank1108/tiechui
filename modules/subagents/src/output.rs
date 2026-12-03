use std::{
    collections::{HashMap, HashSet},
    ffi::{OsStr, OsString},
    fs::File,
    io::{self, ErrorKind, Write},
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
    time::{Duration, SystemTime},
};
use tiechui_plugin_api::{
    CancellationToken, ToolError,
    private::{EntryKind, FileIdentity, PrivateDir},
};
use unicode_segmentation::UnicodeSegmentation;

pub const PREVIEW_BYTES: usize = 50 * 1024;
const ARCHIVE_BYTES: usize = 64 * 1024 * 1024;
const SECONDS_PER_DAY: u64 = 86_400;
const BYTES_PER_MIB: u64 = 1024 * 1024;
const SIZE_EVICTION_GRACE: Duration = Duration::from_secs(60 * 60);
const ARCHIVE_PREFIX: &str = "subagent-";
const ARCHIVE_SUFFIX: &str = ".out";

pub const OUTPUT_SUBDIR: &str = "state/subagents/output";

static ACTIVE_ARCHIVE_LEASES: OnceLock<Mutex<HashMap<OsString, usize>>> = OnceLock::new();

fn active_leases() -> &'static Mutex<HashMap<OsString, usize>> {
    ACTIVE_ARCHIVE_LEASES.get_or_init(|| Mutex::new(HashMap::new()))
}

struct ActiveArchiveLease {
    key: OsString,
}

impl Drop for ActiveArchiveLease {
    fn drop(&mut self) {
        let mut guard = active_leases().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(count) = guard.get_mut(&self.key) {
            if *count <= 1 {
                guard.remove(&self.key);
            } else {
                *count -= 1;
            }
        }
    }
}

fn acquire_archive_lease(name: &OsStr) -> ActiveArchiveLease {
    let key = normalize_archive_name(name);
    let mut guard = active_leases().lock().unwrap_or_else(|e| e.into_inner());
    *guard.entry(key.clone()).or_insert(0) += 1;
    ActiveArchiveLease { key }
}

/// Returns whether an in-process subagent `Output` currently owns a write/read lease on `name`.
pub fn is_archive_leased(name: &OsStr) -> bool {
    let key = normalize_archive_name(name);
    active_leases()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains_key(&key)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArchiveRetentionPolicy {
    pub enabled: bool,
    pub max_days: u32,
    pub max_mb: u32,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PruneReport {
    pub scanned_files: usize,
    pub deleted_files: usize,
    pub deleted_bytes: u64,
    pub skipped_protected: usize,
}

#[derive(Debug, Clone)]
pub struct ScannedArchive {
    pub name: OsString,
    pub normalized_name: OsString,
    pub identity: FileIdentity,
    pub mtime: SystemTime,
    pub size: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PruneAction {
    Deleted,
    SkippedProtected,
    SkippedChanged,
    Abort,
}

struct ArchiveEntry {
    archive: ScannedArchive,
    protected: bool,
    counted_protected: bool,
}

/// Returns whether `name` matches a subagent output archive filename
/// (`subagent-<token>.out` or legacy `.tmp<alnum>`).
pub fn is_archive_filename(name: &OsStr) -> bool {
    let Some(text) = name.to_str() else {
        return false;
    };
    if let Some(stem) = text
        .strip_prefix(ARCHIVE_PREFIX)
        .and_then(|rest| rest.strip_suffix(ARCHIVE_SUFFIX))
    {
        return (6..=64).contains(&stem.len())
            && stem
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    }
    if let Some(suffix) = text.strip_prefix(".tmp") {
        return (6..=32).contains(&suffix.len())
            && suffix.bytes().all(|b| b.is_ascii_alphanumeric());
    }
    false
}

/// Opens `$HOME/state/subagents/output` component-by-component without following symlinks
/// or reparse points, pinning the verified directory handle.
pub fn open_output_dir(home: &Path) -> io::Result<Option<PrivateDir>> {
    let Some(home_dir) = PrivateDir::open_existing_parent(home)? else {
        return Ok(None);
    };
    let Some(state_dir) = home_dir.open_parent_subdir("state")? else {
        return Ok(None);
    };
    let Some(subagents_dir) = state_dir.open_parent_subdir("subagents")? else {
        return Ok(None);
    };
    subagents_dir.open_parent_subdir("output")
}

/// Scans eligible single-link regular archive files directly inside a pinned `PrivateDir`.
/// Fails closed on any directory iteration or entry metadata error.
pub fn scan_output_dir(
    dir: &PrivateDir,
    cancel: &CancellationToken,
) -> io::Result<Vec<ScannedArchive>> {
    let names = dir.entry_names()?;
    let mut entries = Vec::new();
    for name in names {
        if cancel.is_cancelled() {
            return Ok(Vec::new());
        }
        let stat = match dir.stat_entry(&name) {
            Ok(stat) => stat,
            Err(error) if error.kind() == ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        if stat.kind != EntryKind::File
            || !stat.owned_by_current_user
            || stat.link_count != 1
            || !is_archive_filename(&name)
        {
            continue;
        }
        let Some(mtime) = stat.modified else {
            return Err(io::Error::other(
                "Archive entry is missing modification time",
            ));
        };
        entries.push(ScannedArchive {
            normalized_name: normalize_archive_name(&name),
            name,
            identity: stat.identity,
            mtime,
            size: stat.size,
        });
    }
    Ok(entries)
}

/// Deletes expired or over-budget single-link regular archive files directly inside `dir`,
/// skipping symlinks, directories, non-archive filenames, hardlinks, active leases, and protected names.
pub fn prune_output_archives(
    dir: &Path,
    policy: ArchiveRetentionPolicy,
    protected_names: &HashSet<OsString>,
    now: SystemTime,
) -> io::Result<PruneReport> {
    if !policy.enabled || (policy.max_days == 0 && policy.max_mb == 0) {
        return Ok(PruneReport::default());
    }
    let Some(handle) = open_direct_output_dir(dir)? else {
        return Ok(PruneReport::default());
    };
    let cancel = CancellationToken::new();
    let scanned = scan_output_dir(&handle, &cancel)?;
    prune_output_archives_in_dir(
        &handle,
        scanned,
        policy,
        protected_names,
        now,
        &cancel,
        delete_verified_archive,
    )
}

fn open_direct_output_dir(dir: &Path) -> io::Result<Option<PrivateDir>> {
    match PrivateDir::open_existing_parent(dir) {
        Ok(found) => Ok(found),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

/// Prunes pre-scanned archive candidates relative to a pinned `PrivateDir`, invoking
/// `delete_candidate` right before each removal so callers can re-verify live protection.
pub fn prune_output_archives_in_dir<F>(
    dir: &PrivateDir,
    scanned: Vec<ScannedArchive>,
    policy: ArchiveRetentionPolicy,
    protected_names: &HashSet<OsString>,
    now: SystemTime,
    cancel: &CancellationToken,
    mut delete_candidate: F,
) -> io::Result<PruneReport>
where
    F: FnMut(&PrivateDir, &ScannedArchive) -> io::Result<PruneAction>,
{
    if !policy.enabled || (policy.max_days == 0 && policy.max_mb == 0) || cancel.is_cancelled() {
        return Ok(PruneReport::default());
    }
    let normalized_protected: HashSet<OsString> = protected_names
        .iter()
        .map(|name| normalize_archive_name(name))
        .collect();
    let entries: Vec<ArchiveEntry> = scanned
        .into_iter()
        .map(|archive| {
            let protected = normalized_protected.contains(&archive.normalized_name)
                || is_archive_leased(&archive.name);
            ArchiveEntry {
                archive,
                protected,
                counted_protected: false,
            }
        })
        .collect();
    let mut report = PruneReport {
        scanned_files: entries.len(),
        ..PruneReport::default()
    };
    let (remaining, aborted) = prune_expired_entries(
        dir,
        entries,
        policy.max_days,
        now,
        cancel,
        &mut report,
        &mut delete_candidate,
    )?;
    if !aborted && !cancel.is_cancelled() {
        prune_oversized_entries(
            dir,
            remaining,
            policy.max_mb,
            now,
            cancel,
            &mut report,
            &mut delete_candidate,
        )?;
    }
    Ok(report)
}

pub fn delete_verified_archive(
    dir: &PrivateDir,
    entry: &ScannedArchive,
) -> io::Result<PruneAction> {
    if is_archive_leased(&entry.name) {
        return Ok(PruneAction::SkippedProtected);
    }
    if dir.unlink_verified_file(&entry.name, entry.identity, Some(entry.mtime))? {
        Ok(PruneAction::Deleted)
    } else {
        Ok(PruneAction::SkippedChanged)
    }
}

pub fn normalize_archive_name(name: &OsStr) -> OsString {
    #[cfg(any(target_os = "macos", windows))]
    if let Some(text) = name.to_str() {
        return OsString::from(text.to_ascii_lowercase());
    }
    name.to_os_string()
}

fn prune_expired_entries<F>(
    dir: &PrivateDir,
    entries: Vec<ArchiveEntry>,
    max_days: u32,
    now: SystemTime,
    cancel: &CancellationToken,
    report: &mut PruneReport,
    delete_candidate: &mut F,
) -> io::Result<(Vec<ArchiveEntry>, bool)>
where
    F: FnMut(&PrivateDir, &ScannedArchive) -> io::Result<PruneAction>,
{
    let Some(cutoff) = (max_days > 0)
        .then(|| now.checked_sub(Duration::from_secs(u64::from(max_days) * SECONDS_PER_DAY)))
        .flatten()
    else {
        return Ok((entries, false));
    };
    let mut remaining = Vec::with_capacity(entries.len());
    for mut entry in entries {
        if cancel.is_cancelled() {
            return Ok((remaining, true));
        }
        if entry.archive.mtime >= cutoff {
            remaining.push(entry);
            continue;
        }
        if entry.protected {
            entry.counted_protected = true;
            report.skipped_protected += 1;
            remaining.push(entry);
            continue;
        }
        match delete_candidate(dir, &entry.archive) {
            Ok(PruneAction::Deleted) => {
                report.deleted_files += 1;
                report.deleted_bytes = report.deleted_bytes.saturating_add(entry.archive.size);
            }
            Ok(PruneAction::SkippedProtected) => {
                entry.protected = true;
                entry.counted_protected = true;
                report.skipped_protected += 1;
                remaining.push(entry);
            }
            Ok(PruneAction::SkippedChanged) => {
                remaining.push(entry);
            }
            Ok(PruneAction::Abort) => return Ok((remaining, true)),
            Err(_) => remaining.push(entry),
        }
    }
    Ok((remaining, false))
}

fn within_size_eviction_grace(mtime: SystemTime, now: SystemTime) -> bool {
    now.checked_sub(SIZE_EVICTION_GRACE)
        .is_none_or(|cutoff| mtime > cutoff)
}

fn prune_oversized_entries<F>(
    dir: &PrivateDir,
    mut entries: Vec<ArchiveEntry>,
    max_mb: u32,
    now: SystemTime,
    cancel: &CancellationToken,
    report: &mut PruneReport,
    delete_candidate: &mut F,
) -> io::Result<()>
where
    F: FnMut(&PrivateDir, &ScannedArchive) -> io::Result<PruneAction>,
{
    if max_mb == 0 {
        return Ok(());
    }
    let max_bytes = u64::from(max_mb).saturating_mul(BYTES_PER_MIB);
    let mut total_bytes: u64 = entries.iter().map(|entry| entry.archive.size).sum();
    if total_bytes <= max_bytes {
        return Ok(());
    }
    entries.sort_by(|left, right| {
        left.archive
            .mtime
            .cmp(&right.archive.mtime)
            .then_with(|| left.archive.name.cmp(&right.archive.name))
    });
    for entry in entries {
        if total_bytes <= max_bytes || cancel.is_cancelled() {
            break;
        }
        if evict_oversized_entry(dir, entry, now, &mut total_bytes, report, delete_candidate)? {
            break;
        }
    }
    Ok(())
}

fn evict_oversized_entry<F>(
    dir: &PrivateDir,
    entry: ArchiveEntry,
    now: SystemTime,
    total_bytes: &mut u64,
    report: &mut PruneReport,
    delete_candidate: &mut F,
) -> io::Result<bool>
where
    F: FnMut(&PrivateDir, &ScannedArchive) -> io::Result<PruneAction>,
{
    if entry.protected {
        if !entry.counted_protected {
            report.skipped_protected += 1;
        }
        return Ok(false);
    }
    if within_size_eviction_grace(entry.archive.mtime, now) {
        return Ok(false);
    }
    match delete_candidate(dir, &entry.archive) {
        Ok(PruneAction::Deleted) => {
            report.deleted_files += 1;
            report.deleted_bytes = report.deleted_bytes.saturating_add(entry.archive.size);
            *total_bytes = total_bytes.saturating_sub(entry.archive.size);
            Ok(false)
        }
        Ok(PruneAction::SkippedProtected) => {
            if !entry.counted_protected {
                report.skipped_protected += 1;
            }
            Ok(false)
        }
        Ok(PruneAction::SkippedChanged) | Err(_) => Ok(false),
        Ok(PruneAction::Abort) => Ok(true),
    }
}

pub fn prefix(text: &str, bytes: usize) -> String {
    let mut length = 0;
    text.graphemes(true)
        .take_while(|g| {
            length += g.len();
            length <= bytes
        })
        .collect()
}

#[cfg(all(test, unix))]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::PermissionsExt, process::Command};

    #[test]
    fn spill_directories_are_private_with_permissive_umask() {
        if std::env::var_os("TIECHUI_SPILL_UMASK_CHILD").is_none() {
            let result = Command::new("/bin/sh")
                .args(["-c", "umask 000; exec \"$@\"", "test"])
                .arg(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "output::tests::spill_directories_are_private_with_permissive_umask",
                    "--nocapture",
                ])
                .env("TIECHUI_SPILL_UMASK_CHILD", "1")
                .output()
                .unwrap();
            assert!(result.status.success(), "{result:?}");
            return;
        }
        let root = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let directory = root.path().join("profile/state/subagents/output");
        let mut output = Output::new(&directory);
        output.push(&"x".repeat(PREVIEW_BYTES + 1)).unwrap();
        for path in directory.ancestors().take(4) {
            assert_eq!(
                fs::metadata(path).unwrap().permissions().mode() & 0o777,
                0o700,
                "{}",
                path.display()
            );
        }
        assert_eq!(
            fs::metadata(output.path.unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }
}

pub struct Output {
    pub text: String,
    pub path: Option<PathBuf>,
    file: Option<File>,
    _lease: Option<ActiveArchiveLease>,
    bytes: usize,
    directory: PathBuf,
}
impl Output {
    pub fn new(directory: &Path) -> Self {
        Self {
            text: String::new(),
            path: None,
            file: None,
            _lease: None,
            bytes: 0,
            directory: directory.into(),
        }
    }
    pub fn clear(&mut self) {
        self.text.clear();
        self.path = None;
        self.file = None;
        self._lease = None;
        self.bytes = 0;
    }
    fn open_archive(&mut self) -> Result<(), ToolError> {
        tiechui_plugin_api::private::create_dir_all(&self.directory)?;
        let temp = tempfile::Builder::new()
            .prefix(ARCHIVE_PREFIX)
            .suffix(ARCHIVE_SUFFIX)
            .rand_bytes(12)
            .tempfile_in(&self.directory)?;
        let lease = temp.path().file_name().map(acquire_archive_lease);
        let (mut file, path) = temp.keep().map_err(|e| ToolError(e.to_string()))?;
        file.write_all(self.text.as_bytes())?;
        self._lease = lease;
        self.file = Some(file);
        self.path = Some(path);
        Ok(())
    }

    pub fn push(&mut self, text: &str) -> Result<(), ToolError> {
        if self.bytes.saturating_add(text.len()) > ARCHIVE_BYTES {
            return Err(ToolError("Child output archive exceeded 64 MiB".into()));
        }
        if self.file.is_none() && self.bytes + text.len() > PREVIEW_BYTES {
            self.open_archive()?;
        }
        if let Some(file) = &mut self.file {
            file.write_all(text.as_bytes())?;
        }
        if self.text.len() < PREVIEW_BYTES {
            self.text
                .push_str(&prefix(text, PREVIEW_BYTES - self.text.len()));
        }
        self.bytes += text.len();
        Ok(())
    }
    pub fn full(&self) -> Result<String, ToolError> {
        match &self.path {
            Some(path) => Ok(std::fs::read_to_string(path)?),
            None => Ok(self.text.clone()),
        }
    }
}
