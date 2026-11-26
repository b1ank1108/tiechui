//! Immutable file versions and an explicit, recoverable restore transaction.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    path::{Component, Path, PathBuf},
    time::{Duration, Instant},
};
use tiechui_plugin_api::{
    CancellationToken, ToolError,
    protocol::{CheckpointStats, LineStats},
};

type Result<T> = std::result::Result<T, ToolError>;
const LIMIT: u64 = 20 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Version {
    pub hash: String,
    pub mode: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum SnapshotRecord {
    Ready { reference: String, tree: String },
    Missing { reason: String },
}
type Files = BTreeMap<String, Option<Version>>;
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Manifest {
    version: u32,
    root: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    session_id: Option<String>,
    checkpoints: BTreeMap<String, Files>,
    head: Files,
    /// The versions an undone turn had left, by its first anchor.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    undone: BTreeMap<String, Files>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    snapshots: BTreeMap<String, SnapshotRecord>,
    /// The snapshot turns, by their first anchor, that are currently undone.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    reverted_snapshots: BTreeSet<String>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Plan {
    pub target: Files,
    pub current: Files,
    pub stats: CheckpointStats,
}

/// The files a turn changed, as (before, after) the turn.
pub struct Turn {
    pub files: BTreeMap<String, (Option<Version>, Option<Version>)>,
    pub reverted: bool,
}

#[derive(Clone)]
pub struct Store {
    pub root: PathBuf,
    pub directory: PathBuf,
    session_id: String,
}

pub fn check(cancel: &CancellationToken) -> Result<()> {
    if cancel.is_cancelled() {
        Err(ToolError("Operation aborted".into()))
    } else {
        Ok(())
    }
}
fn hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
fn private_dir(path: &Path) -> Result<()> {
    tiechui_plugin_api::private::create_dir_all(path)?;
    Ok(())
}
#[cfg(unix)]
fn open_nofollow(path: &Path) -> std::io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
}
#[cfg(windows)]
fn open_nofollow(path: &Path) -> std::io::Result<File> {
    use std::os::windows::fs::OpenOptionsExt;
    // FILE_FLAG_OPEN_REPARSE_POINT: a symlink opens as itself and fails the regular-file checks.
    OpenOptions::new()
        .read(true)
        .custom_flags(0x0020_0000)
        .open(path)
}
fn create_private(path: &Path) -> std::io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)
}
#[cfg(unix)]
fn identity(stat: &fs::Metadata) -> (u64, u64) {
    use std::os::unix::fs::MetadataExt;
    (stat.dev(), stat.ino())
}
/// Stable Windows file IDs need nightly APIs; size and timestamps stand in.
#[cfg(windows)]
fn identity(stat: &fs::Metadata) -> (u64, u64) {
    use std::os::windows::fs::MetadataExt;
    (stat.creation_time(), stat.last_write_time())
}
#[cfg(unix)]
fn changed(stat: &fs::Metadata) -> (i64, i64, i64) {
    use std::os::unix::fs::MetadataExt;
    (stat.mtime(), stat.mtime_nsec(), stat.ctime_nsec())
}
#[cfg(windows)]
fn changed(stat: &fs::Metadata) -> (i64, i64, i64) {
    use std::os::windows::fs::MetadataExt;
    (
        stat.last_write_time() as i64,
        stat.creation_time() as i64,
        0,
    )
}
#[cfg(unix)]
fn links(stat: &fs::Metadata) -> u64 {
    std::os::unix::fs::MetadataExt::nlink(stat)
}
#[cfg(windows)]
fn links(_: &fs::Metadata) -> u64 {
    1
}
#[cfg(unix)]
fn mode(stat: &fs::Metadata) -> u32 {
    std::os::unix::fs::MetadataExt::mode(stat) & 0o777
}
#[cfg(windows)]
fn mode(stat: &fs::Metadata) -> u32 {
    if stat.permissions().readonly() {
        0o444
    } else {
        0o666
    }
}
#[cfg(unix)]
fn set_mode(file: &File, mode: u32) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    file.set_permissions(fs::Permissions::from_mode(mode))
}
#[cfg(windows)]
fn set_mode(file: &File, mode: u32) -> std::io::Result<()> {
    let mut permissions = file.metadata()?.permissions();
    permissions.set_readonly(mode & 0o222 == 0);
    file.set_permissions(permissions)
}
fn read_json<T: for<'a> Deserialize<'a>>(path: &Path) -> Result<T> {
    serde_json::from_reader(File::open(path)?).map_err(|e| ToolError(e.to_string()))
}

fn exempted_working_dir(parent: &str, rest: &[String]) -> bool {
    matches!(parent, ".tiechui" | ".agents" | ".claude")
        && rest
            .first()
            .is_some_and(|sub| matches!(sub.as_str(), "worktrees" | "plans" | "state"))
        && rest.len() >= 2
}

fn unsafe_metadata_component(path: &Path) -> bool {
    let parts: Vec<String> = path
        .components()
        .filter_map(|part| match part {
            Component::Normal(part) => Some(part.to_string_lossy().to_ascii_lowercase()),
            _ => None,
        })
        .collect();
    parts
        .iter()
        .enumerate()
        .any(|(at, part)| match part.as_str() {
            ".git" | ".pi" => true,
            ".tiechui" | ".agents" | ".claude" => !exempted_working_dir(part, &parts[at + 1..]),
            _ => false,
        })
}

impl Store {
    pub fn new(base: &Path, root: &Path, session: &str) -> Result<Self> {
        let root = fs::canonicalize(root)?;
        let directory = base
            .join(&hash(root.as_os_str().as_encoded_bytes())[..24])
            .join(&hash(session.as_bytes())[..24]);
        Ok(Self {
            root,
            directory,
            session_id: session.to_owned(),
        })
    }
    fn workspace(&self) -> &Path {
        self.directory.parent().unwrap_or(&self.directory)
    }
    pub fn atomic(&self, name: &str, data: &impl Serialize) -> Result<()> {
        private_dir(&self.directory)?;
        let mut file = tempfile::NamedTempFile::new_in(&self.directory)?;
        serde_json::to_writer(&mut file, data).map_err(|e| ToolError(e.to_string()))?;
        file.as_file().sync_all()?;
        file.persist(self.directory.join(name))
            .map_err(|e| ToolError(e.to_string()))?;
        #[cfg(unix)]
        File::open(&self.directory)?.sync_all()?;
        Ok(())
    }
    fn load(&self) -> Result<Manifest> {
        let path = self.directory.join("manifest.json");
        match read_json::<Manifest>(&path) {
            Ok(mut data) if matches!(data.version, 1 | 2) && data.root == self.root => {
                if data.session_id.is_none() {
                    data.session_id = Some(self.session_id.clone());
                }
                Ok(Manifest { version: 2, ..data })
            }
            Ok(_) => Err(ToolError("Invalid rewind manifest".into())),
            Err(_) if !path.try_exists()? => Ok(Manifest {
                version: 2,
                root: self.root.clone(),
                session_id: Some(self.session_id.clone()),
                checkpoints: BTreeMap::new(),
                head: BTreeMap::new(),
                undone: BTreeMap::new(),
                snapshots: BTreeMap::new(),
                reverted_snapshots: BTreeSet::new(),
            }),
            Err(error) => Err(error),
        }
    }
    fn lock(&self, cancel: &CancellationToken) -> Result<File> {
        private_dir(self.workspace())?;
        // The OS releases this workspace lock after a crash; file leases remain explicit.
        let file = tiechui_plugin_api::private::open_lock(&self.workspace().join("writer.lock"))?;
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            check(cancel)?;
            if file.try_lock().is_ok() {
                return Ok(file);
            }
            if Instant::now() >= deadline {
                return Err(ToolError(
                    "Rewind storage is locked. Another process may be using this session.".into(),
                ));
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    pub fn pending(&self) -> Result<bool> {
        Ok(self.directory.join("transaction.json").try_exists()?)
    }
    pub fn record_snapshot(
        &self,
        anchor: &str,
        record: SnapshotRecord,
        cancel: &CancellationToken,
    ) -> Result<()> {
        let _lock = self.lock(cancel)?;
        if self.pending()? {
            return Err(ToolError(
                "An incomplete rewind needs recovery; run /rewind.".into(),
            ));
        }
        let mut data = self.load()?;
        data.snapshots.entry(anchor.into()).or_insert(record);
        self.atomic("manifest.json", &data)
    }
    pub fn snapshot(&self, anchor: &str) -> Result<Option<SnapshotRecord>> {
        Ok(self.load()?.snapshots.get(anchor).cloned())
    }
    /// Whether the snapshot turn anchored at `anchor` is currently undone.
    pub fn snapshot_reverted(&self, anchor: &str) -> Result<bool> {
        Ok(self.load()?.reverted_snapshots.contains(anchor))
    }
    pub fn set_snapshot_reverted(
        &self,
        anchor: &str,
        reverted: bool,
        cancel: &CancellationToken,
    ) -> Result<()> {
        let _lock = self.lock(cancel)?;
        let mut data = self.load()?;
        let changed = if reverted {
            data.reverted_snapshots.insert(anchor.into())
        } else {
            data.reverted_snapshots.remove(anchor)
        };
        if changed {
            self.atomic("manifest.json", &data)?;
        }
        Ok(())
    }
    pub fn snapshots(&self) -> Result<BTreeMap<String, SnapshotRecord>> {
        Ok(self.load()?.snapshots)
    }
    fn ensure_ready_locked(&self, cancel: &CancellationToken) -> Result<File> {
        let lock = self.lock(cancel)?;
        self.no_writers()?;
        if self.pending()? {
            return Err(ToolError(
                "An incomplete rewind needs recovery; run /rewind.".into(),
            ));
        }
        Ok(lock)
    }
    fn validate_plan_locked(&self, plan: &Plan, cancel: &CancellationToken) -> Result<File> {
        if plan.current.keys().ne(plan.target.keys()) {
            return Err(ToolError("Invalid rewind plan".into()));
        }
        let lock = self.ensure_ready_locked(cancel)?;
        for (file, current) in &plan.current {
            if self.capture(file, cancel)? != *current {
                return Err(ToolError(format!("File changed since preview: {file}")));
            }
            self.bytes(&plan.target[file])?;
        }
        Ok(lock)
    }
    pub fn ensure_ready_for_restore(&self, cancel: &CancellationToken) -> Result<()> {
        let _lock = self.ensure_ready_locked(cancel)?;
        Ok(())
    }
    pub fn precheck_plan(&self, plan: &Plan, cancel: &CancellationToken) -> Result<()> {
        let _lock = self.validate_plan_locked(plan, cancel)?;
        Ok(())
    }
    pub fn settle_snapshot_restore(
        &self,
        discarded: &[String],
        cancel: &CancellationToken,
    ) -> Result<()> {
        self.settle_snapshot_restore_with_prune(discarded, true, cancel)
    }
    pub fn settle_snapshot_restore_with_prune(
        &self,
        discarded: &[String],
        prune_snapshots: bool,
        cancel: &CancellationToken,
    ) -> Result<()> {
        let _lock = self.ensure_ready_locked(cancel)?;
        if !self.directory.join("manifest.json").try_exists()? {
            return Ok(());
        }
        let mut data = self.load()?;
        self.refresh_head_after_snapshot(&mut data, discarded, cancel)?;
        reconcile_undone_after_snapshot(&mut data, discarded);
        let removed_refs = if prune_snapshots {
            self.take_discarded_snapshot_refs(&mut data, discarded)
        } else {
            Vec::new()
        };
        self.atomic("manifest.json", &data)?;
        self.delete_snapshot_refs(&removed_refs);
        Ok(())
    }
    pub fn prune_discarded_snapshots(
        &self,
        discarded: &[String],
        cancel: &CancellationToken,
    ) -> Result<()> {
        if discarded.is_empty() {
            return Ok(());
        }
        let _lock = self.lock(cancel)?;
        if !self.directory.join("manifest.json").try_exists()? {
            return Ok(());
        }
        let mut data = self.load()?;
        let before = (data.snapshots.len(), data.reverted_snapshots.len());
        let removed_refs = self.take_discarded_snapshot_refs(&mut data, discarded);
        if (data.snapshots.len(), data.reverted_snapshots.len()) != before {
            self.atomic("manifest.json", &data)?;
        }
        self.delete_snapshot_refs(&removed_refs);
        Ok(())
    }
    fn delete_snapshot_refs(&self, refs: &[String]) {
        if !refs.is_empty() {
            let _ = tiechui_workspace::delete_worktree_snapshot_refs(
                &self.root,
                refs,
                &BTreeMap::new(),
            );
        }
    }
    fn take_discarded_snapshot_refs(
        &self,
        data: &mut Manifest,
        discarded: &[String],
    ) -> Vec<String> {
        let own_prefix = tiechui_workspace::checkpoint_session_ref_prefix(&self.session_id);
        let mut removed = Vec::new();
        for id in discarded {
            data.reverted_snapshots.remove(id);
            for anchor in [id.clone(), crate::end_anchor(id)] {
                if let Some(SnapshotRecord::Ready { reference, .. }) =
                    data.snapshots.remove(&anchor)
                    && reference.starts_with(&own_prefix)
                {
                    removed.push(reference);
                }
            }
        }
        removed
    }
    fn refresh_head_after_snapshot(
        &self,
        data: &mut Manifest,
        discarded: &[String],
        cancel: &CancellationToken,
    ) -> Result<()> {
        let mut tracked: std::collections::BTreeSet<String> = data.head.keys().cloned().collect();
        for id in discarded {
            if let Some(files) = data.checkpoints.get(id) {
                tracked.extend(files.keys().cloned());
            }
        }
        for file in tracked {
            check(cancel)?;
            match self.capture(&file, cancel) {
                Ok(version) => {
                    data.head.insert(file, version);
                }
                Err(_) => {
                    data.head.remove(&file);
                }
            }
        }
        Ok(())
    }
    pub fn patch_preview(
        &self,
        ids: &[String],
        cancel: &CancellationToken,
    ) -> Result<(Vec<String>, Vec<String>)> {
        let data = self.load()?;
        let mut safe = Vec::new();
        let mut unsafe_files = Vec::new();
        for (file, before) in earliest(&data, ids, cancel)? {
            check(cancel)?;
            match self.capture(&file, cancel) {
                Ok(now) if data.head.get(&file) == Some(&now) => {
                    if now != before {
                        safe.push(file);
                    }
                }
                _ => unsafe_files.push(file),
            }
        }
        Ok((safe, unsafe_files))
    }
    pub fn file_key(&self, path: &Path, cwd: &Path) -> Result<String> {
        // A session's cwd may itself be an alias. Keep checking links below it.
        let path = path
            .strip_prefix(cwd)
            .map_or_else(|_| path.to_owned(), |relative| self.root.join(relative));
        #[cfg(target_os = "macos")]
        let path = {
            let mut path = path;
            // macOS exposes these system directories through root-level symlinks.
            for alias in ["/tmp", "/var", "/etc"] {
                if let Ok(relative) = path.strip_prefix(alias) {
                    path = fs::canonicalize(alias)?.join(relative);
                    break;
                }
            }
            path
        };
        path.strip_prefix(&self.root)
            .unwrap_or(&path)
            .to_str()
            .map(str::to_owned)
            .ok_or_else(|| ToolError("Invalid UTF-8 file path".into()))
    }
    pub fn safe_path(&self, file: &str) -> Result<PathBuf> {
        let path = Path::new(file);
        if path.file_name().is_none()
            || path.components().any(|part| match part {
                Component::RootDir | Component::Normal(_) => false,
                Component::Prefix(_) => !path.is_absolute(),
                _ => true,
            })
            || unsafe_metadata_component(path)
        {
            return Err(ToolError(format!("Unsafe rewind path: {file}")));
        }
        if fs::canonicalize(&self.root)? != self.root {
            return Err(ToolError("Workspace root changed".into()));
        }
        let full = self.root.join(path);
        let mut parent = full.parent();
        while let Some(path) = parent.filter(|path| *path != self.root) {
            match fs::symlink_metadata(path) {
                Ok(stat) if stat.is_dir() && !stat.file_type().is_symlink() => {}
                Ok(_) => return Err(ToolError(format!("Linked/non-directory parent: {file}"))),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
            parent = path.parent();
        }
        Ok(full)
    }
    pub fn capture(&self, file: &str, cancel: &CancellationToken) -> Result<Option<Version>> {
        check(cancel)?;
        let full = self.safe_path(file)?;
        let named = match fs::symlink_metadata(&full) {
            Ok(stat) => stat,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        if !named.is_file() || named.file_type().is_symlink() || links(&named) != 1 {
            return Err(ToolError(format!(
                "Linked/non-regular file cannot be checkpointed: {file}"
            )));
        }
        if named.len() > LIMIT {
            return Err(ToolError(format!(
                "File exceeds 20 MiB checkpoint limit: {file}"
            )));
        }
        let mut opened = open_nofollow(&full)?;
        let stat = opened.metadata()?;
        if identity(&stat) != identity(&named) || links(&stat) != 1 {
            return Err(ToolError(format!("File changed during checkpoint: {file}")));
        }
        let mut bytes = Vec::new();
        let mut chunk = [0; 65536];
        loop {
            check(cancel)?;
            let n = opened.read(&mut chunk)?;
            if n == 0 {
                break;
            }
            bytes.extend_from_slice(&chunk[..n]);
            if bytes.len() as u64 > LIMIT {
                return Err(ToolError(format!(
                    "File exceeds 20 MiB checkpoint limit: {file}"
                )));
            }
        }
        let after = opened.metadata()?;
        if stat.len() != after.len() || changed(&stat) != changed(&after) {
            return Err(ToolError(format!("File changed during checkpoint: {file}")));
        }
        let version = Version {
            hash: hash(&bytes),
            mode: mode(&stat),
        };
        private_dir(&self.directory)?;
        private_dir(&self.directory.join("blobs"))?;
        let path = self.directory.join("blobs").join(&version.hash);
        if !path.try_exists()? {
            let mut blob = tempfile::NamedTempFile::new_in(self.directory.join("blobs"))?;
            blob.write_all(&bytes)?;
            blob.as_file().sync_all()?;
            match blob.persist_noclobber(&path) {
                Ok(_) => {}
                Err(error) if error.error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(ToolError(error.to_string())),
            }
        }
        self.bytes(&Some(version.clone()))?;
        Ok(Some(version))
    }
    pub fn bytes(&self, version: &Option<Version>) -> Result<Vec<u8>> {
        let Some(version) = version else {
            return Ok(vec![]);
        };
        if version.hash.len() != 64
            || !version
                .hash
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        {
            return Err(ToolError("Invalid backup hash".into()));
        }
        let mut file = open_nofollow(&self.directory.join("blobs").join(&version.hash))?;
        let metadata = file.metadata()?;
        if !metadata.is_file() || links(&metadata) != 1 || metadata.len() > LIMIT {
            return Err(ToolError("Invalid rewind backup".into()));
        }
        let mut bytes = vec![];
        file.read_to_end(&mut bytes)?;
        if hash(&bytes) != version.hash {
            return Err(ToolError("Corrupt rewind backup".into()));
        }
        Ok(bytes)
    }
    fn lease(&self, file: &str) -> PathBuf {
        self.workspace()
            .join(format!("lease-{}", hash(file.as_bytes())))
    }
    pub fn before(&self, anchor: &str, file: &str, cancel: &CancellationToken) -> Result<()> {
        let _lock = self.lock(cancel)?;
        if self.pending()? {
            return Err(ToolError(
                "An incomplete rewind needs recovery; run /rewind before more edits.".into(),
            ));
        }
        self.safe_path(file)?;
        let mut lease = create_private(&self.lease(file))?;
        serde_json::to_writer(&mut lease, &(std::process::id(), &self.directory, file))
            .map_err(|e| ToolError(e.to_string()))?;
        lease.sync_all()?;
        let result = (|| {
            let mut data = self.load()?;
            let checkpoint = data.checkpoints.entry(anchor.into()).or_default();
            if !checkpoint.contains_key(file) {
                checkpoint.insert(file.into(), self.capture(file, cancel)?);
            }
            self.atomic("manifest.json", &data)
        })();
        if result.is_err() {
            fs::remove_file(self.lease(file))?;
        }
        result
    }
    pub fn after(&self, file: &str, cancel: &CancellationToken) -> Result<()> {
        let _lock = self.lock(cancel)?;
        let claim: (u32, PathBuf, String) = read_json(&self.lease(file))?;
        if claim != (std::process::id(), self.directory.clone(), file.into()) {
            return Err(ToolError(
                "Checkpoint lease belongs to another writer".into(),
            ));
        }
        let mut data = self.load()?;
        data.head.insert(file.into(), self.capture(file, cancel)?);
        self.atomic("manifest.json", &data)?;
        fs::remove_file(self.lease(file))?;
        Ok(())
    }
    fn no_writers(&self) -> Result<()> {
        if self.workspace().try_exists()?
            && fs::read_dir(self.workspace())?.any(|entry| {
                entry.map_or(true, |entry| {
                    entry.file_name().to_string_lossy().starts_with("lease-")
                })
            })
        {
            return Err(ToolError("Another edit is active or interrupted in this workspace. Stop all editing sessions before rewind.".into()));
        }
        Ok(())
    }
    pub fn plan(&self, ids: &[String], cancel: &CancellationToken) -> Result<Plan> {
        let data = self.load()?;
        let mut target = earliest(&data, ids, cancel)?;
        let mut current = Files::new();
        let mut stats = CheckpointStats::default();
        let deadline = Instant::now() + Duration::from_millis(500);
        for file in target.keys().cloned().collect::<Vec<_>>() {
            let now = self.capture(&file, cancel)?;
            if data.head.get(&file) != Some(&now) {
                return Err(ToolError(format!(
                    "External/concurrent modification detected: {file}. Rewind refuses to overwrite it."
                )));
            }
            let before = &target[&file];
            let before_bytes = self.bytes(before)?;
            if before == &now {
                target.remove(&file);
                continue;
            }
            let counts = if Instant::now() < deadline {
                line_stats(&before_bytes, &self.bytes(&now)?)
            } else {
                None
            };
            stats.files.insert(file.clone(), counts);
            current.insert(file, now);
        }
        Ok(Plan {
            target,
            current,
            stats,
        })
    }
    fn put(
        &self,
        file: &str,
        version: &Option<Version>,
        expected: &[Option<Version>],
        cancel: &CancellationToken,
    ) -> Result<()> {
        let bytes = self.bytes(version)?;
        let path = self.safe_path(file)?;
        if !expected.contains(&self.capture(file, cancel)?) {
            return Err(ToolError(format!("File changed before restore: {file}")));
        }
        if let Some(version) = version {
            let parent = path
                .parent()
                .ok_or_else(|| ToolError("Invalid restore parent".into()))?;
            fs::create_dir_all(parent)?;
            self.safe_path(file)?;
            let mut temp = tempfile::NamedTempFile::new_in(parent)?;
            temp.write_all(&bytes)?;
            set_mode(temp.as_file(), version.mode)?;
            temp.as_file().sync_all()?;
            check(cancel)?;
            if !expected.contains(&self.capture(file, cancel)?) {
                return Err(ToolError(format!("File changed before restore: {file}")));
            }
            self.safe_path(file)?;
            temp.persist(&path).map_err(|e| ToolError(e.to_string()))?;
            #[cfg(unix)]
            File::open(parent)?.sync_all()?;
        } else {
            match fs::remove_file(&path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(())
    }
    /// The caller retains this lock until navigation and finish have settled.
    pub fn restore(&self, plan: &Plan, cancel: &CancellationToken) -> Result<File> {
        let lock = self.validate_plan_locked(plan, cancel)?;
        self.atomic("transaction.json", plan)?;
        for (file, target) in &plan.target {
            self.put(file, target, &[plan.current[file].clone()], cancel)?;
        }
        Ok(lock)
    }
    pub fn finish(&self, files: &Files) -> Result<()> {
        self.settle(files, |_| {})
    }
    fn settle(&self, files: &Files, change: impl FnOnce(&mut Manifest)) -> Result<()> {
        let mut data = self.load()?;
        data.head.extend(files.clone());
        change(&mut data);
        self.atomic("manifest.json", &data)?;
        fs::remove_file(self.directory.join("transaction.json"))?;
        #[cfg(unix)]
        File::open(&self.directory)?.sync_all()?;
        Ok(())
    }
    pub fn recover(&self, cancel: &CancellationToken) -> Result<()> {
        let _lock = self.lock(cancel)?;
        self.no_writers()?;
        let plan: Plan = read_json(&self.directory.join("transaction.json"))?;
        if plan.current.keys().ne(plan.target.keys()) {
            return Err(ToolError("Invalid rewind journal".into()));
        }
        for (file, previous) in &plan.current {
            let now = self.capture(file, cancel)?;
            if now != *previous && now != plan.target[file] {
                return Err(ToolError(format!(
                    "File changed after interrupted rewind: {file}"
                )));
            }
            self.bytes(previous)?;
        }
        for (file, previous) in &plan.current {
            self.put(
                file,
                previous,
                &[previous.clone(), plan.target[file].clone()],
                cancel,
            )?;
        }
        self.finish(&plan.current)
    }
    pub fn inherit(&self, source: &Self, ids: &[String], cancel: &CancellationToken) -> Result<()> {
        if self.root != source.root || self.directory == source.directory {
            return Ok(());
        }
        let _lock = self.lock(cancel)?;
        self.no_writers()?;
        if self.pending()? || source.pending()? {
            return Err(ToolError(
                "Recover the interrupted rewind before inheriting checkpoints.".into(),
            ));
        }
        let mut data = self.load()?;
        if !data.checkpoints.is_empty() || !data.snapshots.is_empty() {
            return Ok(());
        }
        let parent = source.load()?;
        for id in ids {
            check(cancel)?;
            self.inherit_anchor(source, &parent, &mut data, id)?;
        }
        self.atomic("manifest.json", &data)
    }
    fn inherit_anchor(
        &self,
        source: &Self,
        parent: &Manifest,
        data: &mut Manifest,
        id: &str,
    ) -> Result<()> {
        for anchor in [id.to_owned(), crate::end_anchor(id)] {
            self.inherit_snapshot(parent, data, &anchor);
        }
        if parent.reverted_snapshots.contains(id) {
            data.reverted_snapshots.insert(id.to_owned());
        }
        if let Some(checkpoint) = parent.checkpoints.get(id) {
            self.inherit_checkpoint(source, parent, data, checkpoint)?;
            data.checkpoints.insert(id.to_owned(), checkpoint.clone());
        }
        Ok(())
    }
    fn inherit_snapshot(&self, parent: &Manifest, data: &mut Manifest, anchor: &str) {
        let Some(snapshot) = parent.snapshots.get(anchor) else {
            return;
        };
        let inherited = match snapshot {
            SnapshotRecord::Ready { tree, .. } => {
                match tiechui_workspace::pin_worktree_snapshot_ref(
                    &self.root,
                    &self.session_id,
                    anchor,
                    tree,
                    &BTreeMap::new(),
                ) {
                    Ok(pinned) => SnapshotRecord::Ready {
                        reference: pinned.reference,
                        tree: pinned.tree,
                    },
                    Err(err) if tiechui_workspace::is_git_worktree(&self.root) => {
                        SnapshotRecord::Missing { reason: err.0 }
                    }
                    Err(_) => SnapshotRecord::Ready {
                        reference: tiechui_workspace::checkpoint_ref_name(&self.session_id, anchor),
                        tree: tree.clone(),
                    },
                }
            }
            SnapshotRecord::Missing { reason } => SnapshotRecord::Missing {
                reason: reason.clone(),
            },
        };
        data.snapshots.insert(anchor.to_owned(), inherited);
    }
    fn inherit_checkpoint(
        &self,
        source: &Self,
        parent: &Manifest,
        data: &mut Manifest,
        checkpoint: &Files,
    ) -> Result<()> {
        for (file, before) in checkpoint {
            self.safe_path(file)?;
            if let Some(head) = parent.head.get(file) {
                data.head.insert(file.clone(), head.clone());
            }
            for version in [Some(before), parent.head.get(file)]
                .into_iter()
                .flatten()
                .flatten()
            {
                self.copy_blob(source, version)?;
            }
        }
        Ok(())
    }
    fn copy_blob(&self, source: &Self, version: &Version) -> Result<()> {
        let bytes = source.bytes(&Some(version.clone()))?;
        private_dir(&self.directory.join("blobs"))?;
        let path = self.directory.join("blobs").join(&version.hash);
        if !path.try_exists()? {
            let mut blob = create_private(&path)?;
            blob.write_all(&bytes)?;
            blob.sync_all()?;
        }
        self.bytes(&Some(version.clone()))?;
        Ok(())
    }
    /// The files tracked under a turn's own anchors, after it as an undo recorded them,
    /// else as the next of the `later` anchors found them, else as last written.
    pub fn turn(
        &self,
        own: &[String],
        later: &[String],
        cancel: &CancellationToken,
    ) -> Result<Turn> {
        let data = self.load()?;
        let undone = own.first().and_then(|id| data.undone.get(id));
        let files = earliest(&data, own, cancel)?
            .into_iter()
            .filter_map(|(file, before)| {
                let after = undone
                    .and_then(|files| files.get(&file))
                    .or_else(|| {
                        later
                            .iter()
                            .find_map(|id| data.checkpoints.get(id)?.get(&file))
                    })
                    .or_else(|| data.head.get(&file))?
                    .clone();
                (after != before).then_some((file, (before, after)))
            })
            .collect();
        Ok(Turn {
            files,
            reverted: undone.is_some(),
        })
    }
    /// Undoes a turn, or reapplies an undone one, if its files are as it left them.
    pub fn toggle(
        &self,
        own: &[String],
        later: &[String],
        cancel: &CancellationToken,
    ) -> Result<Turn> {
        let turn = self.turn(own, later, cancel)?;
        if turn.files.is_empty() {
            return Err(ToolError("The turn changed no tracked files".into()));
        }
        let (current, target) = turn
            .files
            .iter()
            .map(|(file, (before, after))| {
                let (from, to) = if turn.reverted {
                    (before, after)
                } else {
                    (after, before)
                };
                ((file.clone(), from.clone()), (file.clone(), to.clone()))
            })
            .unzip();
        let plan = Plan {
            target,
            current,
            stats: CheckpointStats::default(),
        };
        let _lock = self.restore(&plan, cancel)?;
        self.settle(&plan.target, |data| {
            if turn.reverted {
                data.undone.remove(&own[0]);
            } else {
                data.undone.insert(own[0].clone(), plan.current.clone());
            }
        })?;
        self.turn(own, later, cancel)
    }
    /// Restores what the checkpoints of `ids` track to before the first of them, unless some
    /// files changed since last written; then those are returned and nothing is restored.
    pub fn rewind(&self, ids: &[String], cancel: &CancellationToken) -> Result<Vec<String>> {
        let data = self.load()?;
        let mut conflicts = vec![];
        for file in earliest(&data, ids, cancel)?.into_keys() {
            if data.head.get(&file) != Some(&self.capture(&file, cancel)?) {
                conflicts.push(file);
            }
        }
        if conflicts.is_empty() {
            let plan = self.plan(ids, cancel)?;
            if !plan.target.is_empty() {
                let _lock = self.restore(&plan, cancel)?;
                self.finish(&plan.target)?;
            }
        }
        Ok(conflicts)
    }
}

/// Each file's version at the first of `ids` that tracks it.
fn earliest(data: &Manifest, ids: &[String], cancel: &CancellationToken) -> Result<Files> {
    let mut files = Files::new();
    for id in ids {
        check(cancel)?;
        for (file, version) in data.checkpoints.get(id).into_iter().flatten() {
            files.entry(file.clone()).or_insert_with(|| version.clone());
        }
    }
    Ok(files)
}

fn reconcile_undone_after_snapshot(data: &mut Manifest, discarded: &[String]) {
    for id in discarded {
        data.undone.remove(id);
    }
    data.undone.retain(|_, after_files| {
        !after_files
            .iter()
            .all(|(file, after)| data.head.get(file) == Some(after))
    });
}

pub fn line_stats(before: &[u8], current: &[u8]) -> Option<LineStats> {
    if [before, current]
        .iter()
        .any(|bytes| bytes.len() > 1024 * 1024 || bytes.contains(&0))
    {
        return None;
    }
    let before = std::str::from_utf8(before).ok()?;
    let current = std::str::from_utf8(current).ok()?;
    let started = Instant::now();
    let diff = similar::TextDiff::configure()
        .timeout(Duration::from_millis(50))
        .diff_lines(before, current);
    if started.elapsed() >= Duration::from_millis(50) {
        return None;
    }
    let mut stats = LineStats::default();
    for change in diff.iter_all_changes() {
        match change.tag() {
            similar::ChangeTag::Insert => stats.added += 1,
            similar::ChangeTag::Delete => stats.removed += 1,
            _ => {}
        }
    }
    (stats.added + stats.removed <= 5000).then_some(stats)
}
