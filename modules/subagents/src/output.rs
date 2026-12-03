use std::{
    collections::HashSet,
    ffi::{OsStr, OsString},
    fs::{self, File},
    io::{self, ErrorKind, Write},
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};
use tiechui_plugin_api::ToolError;
use unicode_segmentation::UnicodeSegmentation;

pub const PREVIEW_BYTES: usize = 50 * 1024;
const ARCHIVE_BYTES: usize = 64 * 1024 * 1024;
const SECONDS_PER_DAY: u64 = 86_400;
const BYTES_PER_MIB: u64 = 1024 * 1024;
const SIZE_EVICTION_GRACE: Duration = Duration::from_secs(60 * 60);

pub const OUTPUT_SUBDIR: &str = "state/subagents/output";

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

struct ArchiveEntry {
    path: PathBuf,
    name: OsString,
    mtime: SystemTime,
    size: u64,
    protected: bool,
    counted_protected: bool,
}

/// Deletes expired or over-budget regular files directly inside `dir`, skipping symlinks,
/// directories, and any file whose exact filename appears in `protected_names`.
pub fn prune_output_archives(
    dir: &Path,
    policy: ArchiveRetentionPolicy,
    protected_names: &HashSet<OsString>,
    now: SystemTime,
) -> io::Result<PruneReport> {
    if !policy.enabled || (policy.max_days == 0 && policy.max_mb == 0) {
        return Ok(PruneReport::default());
    }
    if !is_real_directory(dir)? {
        return Ok(PruneReport::default());
    }
    let normalized_protected: HashSet<OsString> = protected_names
        .iter()
        .map(|name| normalize_archive_name(name))
        .collect();
    let entries = scan_output_entries(dir, &normalized_protected, now)?;
    let mut report = PruneReport {
        scanned_files: entries.len(),
        ..PruneReport::default()
    };
    let remaining = prune_expired_entries(entries, policy.max_days, now, &mut report);
    prune_oversized_entries(remaining, policy.max_mb, now, &mut report);
    Ok(report)
}

fn is_real_directory(dir: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(dir) {
        Ok(meta) => Ok(!meta.file_type().is_symlink() && meta.is_dir()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn normalize_archive_name(name: &OsStr) -> OsString {
    #[cfg(any(target_os = "macos", windows))]
    if let Some(text) = name.to_str() {
        return OsString::from(text.to_ascii_lowercase());
    }
    name.to_os_string()
}

fn scan_output_entries(
    dir: &Path,
    protected: &HashSet<OsString>,
    now: SystemTime,
) -> io::Result<Vec<ArchiveEntry>> {
    let mut entries = Vec::new();
    for entry in fs::read_dir(dir)? {
        let Ok(entry) = entry else {
            continue;
        };
        if let Some(item) = inspect_archive_entry(&entry.path(), entry.file_name(), protected, now)
        {
            entries.push(item);
        }
    }
    Ok(entries)
}

fn inspect_archive_entry(
    path: &Path,
    name: OsString,
    protected: &HashSet<OsString>,
    now: SystemTime,
) -> Option<ArchiveEntry> {
    let meta = fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return None;
    }
    let mtime = meta.modified().unwrap_or(now);
    let is_protected = protected.contains(&normalize_archive_name(&name));
    Some(ArchiveEntry {
        path: path.to_path_buf(),
        name,
        mtime,
        size: meta.len(),
        protected: is_protected,
        counted_protected: false,
    })
}

fn prune_expired_entries(
    entries: Vec<ArchiveEntry>,
    max_days: u32,
    now: SystemTime,
    report: &mut PruneReport,
) -> Vec<ArchiveEntry> {
    let Some(cutoff) = (max_days > 0)
        .then(|| now.checked_sub(Duration::from_secs(u64::from(max_days) * SECONDS_PER_DAY)))
        .flatten()
    else {
        return entries;
    };
    let mut remaining = Vec::with_capacity(entries.len());
    for mut entry in entries {
        if entry.mtime >= cutoff {
            remaining.push(entry);
            continue;
        }
        if entry.protected {
            entry.counted_protected = true;
            report.skipped_protected += 1;
            remaining.push(entry);
            continue;
        }
        match remove_regular_file(&entry.path) {
            Ok(true) => {
                report.deleted_files += 1;
                report.deleted_bytes = report.deleted_bytes.saturating_add(entry.size);
            }
            Ok(false) => {}
            Err(_) => remaining.push(entry),
        }
    }
    remaining
}

fn within_size_eviction_grace(mtime: SystemTime, now: SystemTime) -> bool {
    now.checked_sub(SIZE_EVICTION_GRACE)
        .is_none_or(|cutoff| mtime > cutoff)
}

fn prune_oversized_entries(
    mut entries: Vec<ArchiveEntry>,
    max_mb: u32,
    now: SystemTime,
    report: &mut PruneReport,
) {
    if max_mb == 0 {
        return;
    }
    let max_bytes = u64::from(max_mb).saturating_mul(BYTES_PER_MIB);
    let mut total_bytes: u64 = entries.iter().map(|entry| entry.size).sum();
    if total_bytes <= max_bytes {
        return;
    }
    entries.sort_by(|left, right| {
        left.mtime
            .cmp(&right.mtime)
            .then_with(|| left.name.cmp(&right.name))
    });
    for entry in entries {
        if total_bytes <= max_bytes {
            break;
        }
        evict_oversized_entry(entry, now, &mut total_bytes, report);
    }
}

fn evict_oversized_entry(
    entry: ArchiveEntry,
    now: SystemTime,
    total_bytes: &mut u64,
    report: &mut PruneReport,
) {
    if entry.protected {
        if !entry.counted_protected {
            report.skipped_protected += 1;
        }
        return;
    }
    if within_size_eviction_grace(entry.mtime, now) {
        return;
    }
    match remove_regular_file(&entry.path) {
        Ok(true) => {
            report.deleted_files += 1;
            report.deleted_bytes = report.deleted_bytes.saturating_add(entry.size);
            *total_bytes = total_bytes.saturating_sub(entry.size);
        }
        Ok(false) => {
            *total_bytes = total_bytes.saturating_sub(entry.size);
        }
        Err(_) => {}
    }
}

fn remove_regular_file(path: &Path) -> io::Result<bool> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Ok(false);
    }
    match fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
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
    bytes: usize,
    directory: PathBuf,
}
impl Output {
    pub fn new(directory: &Path) -> Self {
        Self {
            text: String::new(),
            path: None,
            file: None,
            bytes: 0,
            directory: directory.into(),
        }
    }
    pub fn clear(&mut self) {
        self.text.clear();
        self.path = None;
        self.file = None;
        self.bytes = 0;
    }
    fn open_archive(&mut self) -> Result<(), ToolError> {
        tiechui_plugin_api::private::create_dir_all(&self.directory)?;
        let temp = tempfile::NamedTempFile::new_in(&self.directory)?;
        let (mut file, path) = temp.keep().map_err(|e| ToolError(e.to_string()))?;
        file.write_all(self.text.as_bytes())?;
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
