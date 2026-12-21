use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime};

use serde::Deserialize;
use tiechui_config::private::{
    EntryKind, EntryStat, FileIdentity, PrivateDir, open_regular_read_nonblocking,
};
use tiechui_module_subagents::{
    ArchiveRetentionPolicy, PruneAction, PruneReport, ScannedArchive, delete_verified_archive,
    normalize_archive_name, open_output_dir, prune_output_archives_in_dir, scan_output_dir,
};
use tiechui_protocol::{SUBAGENTS_EVENT, ThreadId};
use tokio_util::sync::CancellationToken;

pub(super) const SWEEP_INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);

const SECONDS_PER_DAY: u64 = 86_400;
const BYTES_PER_MIB: u64 = 1024 * 1024;
const DEFAULT_RECENT_WINDOW_DAYS: u32 = 7;
const MAX_META_BYTES: u64 = 256 * 1024;
const MAX_HEADER_LINE_BYTES: usize = 64 * 1024;
const STREAM_CHUNK_BYTES: usize = 64 * 1024;
const STREAM_OVERLAP_BYTES: usize = 256;

const OUTPUT_BYTE_MARKERS: [(&[u8], &[u8]); 5] = [
    (b"state/subagents/output/", b"/"),
    (b"state/subagents/output\\\\", b"\\\\"),
    (b"state/subagents/output\\", b"\\"),
    (b"state\\\\subagents\\\\output\\\\", b"\\\\"),
    (b"state\\subagents\\output\\", b"\\"),
];

#[derive(Deserialize)]
struct SessionHeaderId {
    id: String,
}

#[derive(Clone)]
struct CachedSessionScan {
    identity: FileIdentity,
    modified: SystemTime,
    size: u64,
    header_id: Option<String>,
    refs: Vec<OsString>,
}

#[derive(Default)]
pub(super) struct SessionRefCache {
    entries: HashMap<PathBuf, CachedSessionScan>,
}

impl SessionRefCache {
    fn get(&self, path: &Path, stat: &EntryStat) -> Option<&CachedSessionScan> {
        let modified = stat.modified?;
        let cached = self.entries.get(path)?;
        (cached.identity == stat.identity
            && cached.modified == modified
            && cached.size == stat.size)
            .then_some(cached)
    }

    fn insert(
        &mut self,
        path: PathBuf,
        stat: &EntryStat,
        header_id: Option<String>,
        refs: Vec<OsString>,
    ) {
        if let Some(modified) = stat.modified {
            self.entries.insert(
                path,
                CachedSessionScan {
                    identity: stat.identity,
                    modified,
                    size: stat.size,
                    header_id,
                    refs,
                },
            );
        }
    }

    fn retain_seen(&mut self, seen: &HashSet<PathBuf>) {
        self.entries.retain(|path, _| seen.contains(path));
    }
}

pub(super) struct LiveCoordinator {
    sessions: Arc<Mutex<HashMap<ThreadId, Arc<super::Live>>>>,
    opening_sessions: Mutex<HashMap<PathBuf, usize>>,
    open_gate: Mutex<()>,
    ref_cache: Mutex<SessionRefCache>,
}

pub(super) struct OpeningSessionGuard {
    coordinator: Arc<LiveCoordinator>,
    path: PathBuf,
}

impl Drop for OpeningSessionGuard {
    fn drop(&mut self) {
        let mut opening = super::lock(&self.coordinator.opening_sessions);
        if let Some(count) = opening.get_mut(&self.path) {
            if *count <= 1 {
                opening.remove(&self.path);
            } else {
                *count -= 1;
            }
        }
    }
}

impl LiveCoordinator {
    pub(super) fn new(sessions: Arc<Mutex<HashMap<ThreadId, Arc<super::Live>>>>) -> Self {
        Self {
            sessions,
            opening_sessions: Mutex::default(),
            open_gate: Mutex::new(()),
            ref_cache: Mutex::default(),
        }
    }

    pub(super) fn begin_open(self: &Arc<Self>, path: PathBuf) -> OpeningSessionGuard {
        let _gate = super::lock(&self.open_gate);
        *super::lock(&self.opening_sessions)
            .entry(path.clone())
            .or_insert(0) += 1;
        OpeningSessionGuard {
            coordinator: self.clone(),
            path,
        }
    }

    fn lock_open_gate(&self) -> MutexGuard<'_, ()> {
        super::lock(&self.open_gate)
    }

    fn collect_live_state(&self) -> (Vec<PathBuf>, HashSet<OsString>) {
        // Read `opening_sessions` before `sessions` so a session handing off from
        // `begin_open` -> `sessions.insert` -> `OpeningSessionGuard::drop` cannot be missed.
        let mut paths: Vec<PathBuf> = super::lock(&self.opening_sessions)
            .keys()
            .cloned()
            .collect();
        let mut refs = HashSet::new();
        {
            let sessions = super::lock(&self.sessions);
            paths.reserve(sessions.len());
            for live in sessions.values() {
                paths.push(live.path.clone());
                let projection = super::lock(&live.projection);
                if let Some(data) = projection.extension_data(SUBAGENTS_EVENT) {
                    collect_subagents_json_archive_refs(data, &mut refs);
                }
            }
        }
        (paths, refs)
    }

    fn unscanned_live_paths(&self, scanned: &HashSet<PathBuf>) -> Vec<PathBuf> {
        let mut candidates: Vec<PathBuf> = super::lock(&self.opening_sessions)
            .keys()
            .cloned()
            .collect();
        {
            let sessions = super::lock(&self.sessions);
            candidates.reserve(sessions.len());
            candidates.extend(sessions.values().map(|live| live.path.clone()));
        }
        let mut seen = HashSet::new();
        let mut missing = Vec::new();
        for path in candidates {
            let norm = normalized_scan_path(&path);
            if !scanned.contains(&norm) && seen.insert(norm) {
                missing.push(path);
            }
        }
        missing
    }

    fn live_projection_references(&self, normalized_name: &OsStr) -> bool {
        let sessions = super::lock(&self.sessions);
        let mut refs = HashSet::new();
        for live in sessions.values() {
            let projection = super::lock(&live.projection);
            if let Some(data) = projection.extension_data(SUBAGENTS_EVENT) {
                refs.clear();
                collect_subagents_json_archive_refs(data, &mut refs);
                if refs.contains(normalized_name) {
                    return true;
                }
            }
        }
        false
    }
}

fn collect_subagents_json_archive_refs(data: &serde_json::Value, out: &mut HashSet<OsString>) {
    let Some(records) = data.get("records").and_then(|value| value.as_array()) else {
        return;
    };
    for record in records {
        let Some(tasks) = record.get("tasks").and_then(|value| value.as_array()) else {
            continue;
        };
        for task in tasks {
            for field in ["output_path", "thinking_path"] {
                if let Some(path) = task.get(field).and_then(|value| value.as_str()) {
                    extract_archive_refs_from_str(path, out);
                }
            }
        }
    }
}

struct ScanState<'a> {
    scanned_paths: HashSet<PathBuf>,
    seen_cache_paths: HashSet<PathBuf>,
    protected_parent_ids: HashSet<String>,
    protected_archives: HashSet<OsString>,
    cache: &'a mut SessionRefCache,
    max_uncached_files: Option<usize>,
    uncached_scanned: usize,
    incomplete: bool,
}

struct FileScan {
    header_id: Option<String>,
    refs: Vec<OsString>,
    incomplete: bool,
}

impl FileScan {
    fn incomplete() -> Self {
        Self {
            header_id: None,
            refs: Vec::new(),
            incomplete: true,
        }
    }
}

pub(super) fn sweep_with_coordinator(
    home: &Path,
    coordinator: &LiveCoordinator,
    cancel: &CancellationToken,
) -> Result<PruneReport, String> {
    let empty_archives = HashSet::new();
    sweep_inner(SweepRequest {
        home,
        coordinator: Some(coordinator),
        explicit_open_sessions: &[],
        explicit_live_archives: &empty_archives,
        now: SystemTime::now(),
        max_uncached_files: None,
        cancel,
        on_after_scan: None,
    })
}

#[cfg(test)]
pub(super) fn sweep_at(
    home: &Path,
    open_sessions: &[PathBuf],
    live_archives: &HashSet<OsString>,
    now: SystemTime,
    cancel: &CancellationToken,
) -> Result<PruneReport, String> {
    sweep_inner(SweepRequest {
        home,
        coordinator: None,
        explicit_open_sessions: open_sessions,
        explicit_live_archives: live_archives,
        now,
        max_uncached_files: None,
        cancel,
        on_after_scan: None,
    })
}

fn is_retention_fallback(diag: &tiechui_config::Diagnostic) -> bool {
    diag.reason == tiechui_config::IgnoredReason::SectionFallback
        && (diag.key == "retention" || diag.key.starts_with("retention."))
}

fn load_retention_policy(home: &Path) -> Result<Option<ArchiveRetentionPolicy>, String> {
    let paths = tiechui_config::ConfigPaths {
        user: home.join("config.toml"),
        project: None,
    };
    let loaded =
        tiechui_config::load(&paths, false, &toml::Table::new()).map_err(|e| e.to_string())?;
    if loaded.diagnostics.iter().any(is_retention_fallback) {
        eprintln!(
            "chui app-server: retention sweep skipped pruning because [retention] config is invalid"
        );
        return Ok(None);
    }
    let retention = loaded.config.retention;
    let policy = ArchiveRetentionPolicy {
        enabled: retention.enabled,
        max_days: retention.subagent_output_max_days,
        max_mb: retention.subagent_output_max_mb,
    };
    if !policy.enabled || (policy.max_days == 0 && policy.max_mb == 0) {
        return Ok(None);
    }
    Ok(Some(policy))
}

struct SweepRequest<'a> {
    home: &'a Path,
    coordinator: Option<&'a LiveCoordinator>,
    explicit_open_sessions: &'a [PathBuf],
    explicit_live_archives: &'a HashSet<OsString>,
    now: SystemTime,
    max_uncached_files: Option<usize>,
    cancel: &'a CancellationToken,
    on_after_scan: Option<Box<dyn FnOnce() + Send>>,
}

struct LiveDeleteContext<'a> {
    home: &'a Path,
    coordinator: Option<&'a LiveCoordinator>,
    cancel: &'a CancellationToken,
    protected: &'a mut HashSet<OsString>,
    scanned_paths: &'a mut HashSet<PathBuf>,
    cache: &'a mut SessionRefCache,
}

struct ArchiveScanRequest<'a> {
    home: &'a Path,
    open_sessions: &'a [PathBuf],
    live_archives: &'a HashSet<OsString>,
    policy: ArchiveRetentionPolicy,
    now: SystemTime,
    max_uncached_files: Option<usize>,
    cancel: &'a CancellationToken,
}

fn sweep_inner(request: SweepRequest<'_>) -> Result<PruneReport, String> {
    let SweepRequest {
        home,
        coordinator,
        explicit_open_sessions,
        explicit_live_archives,
        now,
        max_uncached_files,
        cancel,
        on_after_scan,
    } = request;
    if cancel.is_cancelled() {
        return Ok(PruneReport::default());
    }
    let Some(policy) = load_retention_policy(home)? else {
        return Ok(PruneReport::default());
    };
    let Some(output_dir) = open_output_dir(home).map_err(|error| error.to_string())? else {
        return Ok(PruneReport::default());
    };
    let scanned = scan_output_dir(&output_dir, cancel).map_err(|error| error.to_string())?;
    if cancel.is_cancelled() || !candidates_need_prune(&scanned, policy, now) {
        return Ok(PruneReport::default());
    }
    let (mut open_sessions, mut live_archives) = match coordinator {
        Some(coord) => coord.collect_live_state(),
        None => (Vec::new(), HashSet::new()),
    };
    open_sessions.extend(explicit_open_sessions.iter().cloned());
    for name in explicit_live_archives {
        live_archives.insert(normalize_archive_name(name));
    }

    let mut local_cache = SessionRefCache::default();
    let mut cache_guard = coordinator.map(|coord| super::lock(&coord.ref_cache));
    let cache = match cache_guard.as_deref_mut() {
        Some(shared) => shared,
        None => &mut local_cache,
    };
    let (mut protected, mut scanned_paths, incomplete) = collect_protected_archives(
        ArchiveScanRequest {
            home,
            open_sessions: &open_sessions,
            live_archives: &live_archives,
            policy,
            now,
            max_uncached_files,
            cancel,
        },
        cache,
    );
    if let Some(hook) = on_after_scan {
        hook();
    }
    if cancel.is_cancelled() {
        return Ok(PruneReport::default());
    }
    if incomplete {
        eprintln!("chui app-server: retention sweep skipped pruning after incomplete session scan");
        return Ok(PruneReport::default());
    }
    let initial_protected = protected.clone();
    let mut delete_ctx = LiveDeleteContext {
        home,
        coordinator,
        cancel,
        protected: &mut protected,
        scanned_paths: &mut scanned_paths,
        cache,
    };
    prune_output_archives_in_dir(
        &output_dir,
        scanned,
        policy,
        &initial_protected,
        now,
        cancel,
        |dir, entry| delete_with_live_check(dir, entry, &mut delete_ctx),
    )
    .map_err(|error| error.to_string())
}

fn delete_with_live_check(
    dir: &PrivateDir,
    entry: &ScannedArchive,
    ctx: &mut LiveDeleteContext<'_>,
) -> std::io::Result<PruneAction> {
    let LiveDeleteContext {
        home,
        coordinator,
        cancel,
        protected,
        scanned_paths,
        cache,
    } = ctx;
    let home = *home;
    let coordinator = *coordinator;
    let cancel = *cancel;
    if cancel.is_cancelled() {
        return Ok(PruneAction::Abort);
    }
    if protected.contains(&entry.normalized_name) {
        return Ok(PruneAction::SkippedProtected);
    }
    let Some(coord) = coordinator else {
        return delete_verified_archive(dir, entry);
    };
    loop {
        if cancel.is_cancelled() {
            return Ok(PruneAction::Abort);
        }
        let newly_live = coord.unscanned_live_paths(scanned_paths);
        if !newly_live.is_empty() {
            if !scan_additional_live_paths(
                home,
                &newly_live,
                cancel,
                protected,
                scanned_paths,
                cache,
            ) {
                return Ok(PruneAction::Abort);
            }
            if protected.contains(&entry.normalized_name) {
                return Ok(PruneAction::SkippedProtected);
            }
            continue;
        }
        let _gate = coord.lock_open_gate();
        if cancel.is_cancelled() {
            return Ok(PruneAction::Abort);
        }
        if !coord.unscanned_live_paths(scanned_paths).is_empty() {
            drop(_gate);
            continue;
        }
        if coord.live_projection_references(&entry.normalized_name) {
            protected.insert(entry.normalized_name.clone());
            return Ok(PruneAction::SkippedProtected);
        }
        return delete_verified_archive(dir, entry);
    }
}

fn scan_additional_live_paths(
    home: &Path,
    paths: &[PathBuf],
    cancel: &CancellationToken,
    protected: &mut HashSet<OsString>,
    scanned_paths: &mut HashSet<PathBuf>,
    cache: &mut SessionRefCache,
) -> bool {
    let mut new_parents = HashSet::new();
    for path in paths {
        if cancel.is_cancelled() {
            return false;
        }
        let norm = normalized_scan_path(path);
        if !scanned_paths.insert(norm.clone()) {
            continue;
        }
        let scan = scan_open_session_path(path, &norm, cancel, cache);
        if scan.incomplete {
            return false;
        }
        if let Some(id) = scan.header_id {
            new_parents.insert(id);
        }
        protected.extend(scan.refs);
    }
    if new_parents.is_empty() {
        return true;
    }
    let mut state = ScanState {
        scanned_paths: std::mem::take(scanned_paths),
        seen_cache_paths: HashSet::new(),
        protected_parent_ids: new_parents,
        protected_archives: std::mem::take(protected),
        cache,
        max_uncached_files: None,
        uncached_scanned: 0,
        incomplete: false,
    };
    scan_child_sessions(home, None, cancel, &mut state, true);
    *scanned_paths = state.scanned_paths;
    *protected = state.protected_archives;
    !state.incomplete && !cancel.is_cancelled()
}

fn cutoff_before(now: SystemTime, days: u32) -> Option<SystemTime> {
    (days > 0)
        .then(|| now.checked_sub(Duration::from_secs(u64::from(days) * SECONDS_PER_DAY)))
        .flatten()
}

fn candidates_need_prune(
    scanned: &[ScannedArchive],
    policy: ArchiveRetentionPolicy,
    now: SystemTime,
) -> bool {
    let cutoff = cutoff_before(now, policy.max_days);
    let max_bytes =
        (policy.max_mb > 0).then(|| u64::from(policy.max_mb).saturating_mul(BYTES_PER_MIB));
    let mut total_bytes = 0u64;
    for entry in scanned {
        if cutoff.is_some_and(|limit| entry.mtime < limit) {
            return true;
        }
        total_bytes = total_bytes.saturating_add(entry.size);
        if max_bytes.is_some_and(|limit| total_bytes > limit) {
            return true;
        }
    }
    false
}

fn collect_protected_archives(
    request: ArchiveScanRequest<'_>,
    cache: &mut SessionRefCache,
) -> (HashSet<OsString>, HashSet<PathBuf>, bool) {
    let ArchiveScanRequest {
        home,
        open_sessions,
        live_archives,
        policy,
        now,
        max_uncached_files,
        cancel,
    } = request;
    let recent_days = if policy.max_days > 0 {
        policy.max_days
    } else {
        DEFAULT_RECENT_WINDOW_DAYS
    };
    let recent_cutoff = cutoff_before(now, recent_days);
    let mut state = ScanState {
        scanned_paths: HashSet::new(),
        seen_cache_paths: HashSet::new(),
        protected_parent_ids: HashSet::new(),
        protected_archives: live_archives.clone(),
        cache,
        max_uncached_files,
        uncached_scanned: 0,
        incomplete: false,
    };
    scan_open_sessions(open_sessions, cancel, &mut state);
    if !cancel.is_cancelled() && !state.incomplete {
        scan_main_sessions(home, recent_cutoff, cancel, &mut state);
    }
    if !cancel.is_cancelled() && !state.incomplete {
        scan_child_sessions(home, recent_cutoff, cancel, &mut state, false);
    }
    if !cancel.is_cancelled() && !state.incomplete {
        state.cache.retain_seen(&state.seen_cache_paths);
    }
    (
        state.protected_archives,
        state.scanned_paths,
        state.incomplete,
    )
}

impl ScanState<'_> {
    fn record_scan(&mut self, scan: FileScan) {
        if scan.incomplete {
            self.incomplete = true;
            return;
        }
        if let Some(id) = scan.header_id {
            self.protected_parent_ids.insert(id);
        }
        self.protected_archives.extend(scan.refs);
    }

    fn scan_dir_session(
        &mut self,
        dir: &PrivateDir,
        file_name: &OsStr,
        display_path: &Path,
        stat: &EntryStat,
        cancel: &CancellationToken,
    ) {
        let norm = normalized_scan_path(display_path);
        self.seen_cache_paths.insert(norm.clone());
        if !self.scanned_paths.insert(norm.clone()) {
            return;
        }
        if let Some(cached) = self.cache.get(&norm, stat).cloned() {
            self.record_scan(FileScan {
                header_id: cached.header_id,
                refs: cached.refs,
                incomplete: false,
            });
            return;
        }
        if self
            .max_uncached_files
            .is_some_and(|limit| self.uncached_scanned >= limit)
        {
            self.incomplete = true;
            return;
        }
        let scan = match dir.open_regular_read(file_name) {
            Ok(Some((file, opened_stat))) => {
                let result = scan_session_stream(file, cancel);
                if !result.incomplete {
                    self.cache.insert(
                        norm,
                        &opened_stat,
                        result.header_id.clone(),
                        result.refs.clone(),
                    );
                }
                result
            }
            Ok(None) | Err(_) => FileScan::incomplete(),
        };
        self.uncached_scanned += 1;
        self.record_scan(scan);
    }
}

fn scan_open_sessions(
    open_sessions: &[PathBuf],
    cancel: &CancellationToken,
    state: &mut ScanState<'_>,
) {
    for path in open_sessions {
        if cancel.is_cancelled() || state.incomplete {
            break;
        }
        let norm = normalized_scan_path(path);
        state.seen_cache_paths.insert(norm.clone());
        if !state.scanned_paths.insert(norm.clone()) {
            continue;
        }
        let scan = scan_open_session_path(path, &norm, cancel, state.cache);
        state.record_scan(scan);
    }
}

fn scan_open_session_path(
    path: &Path,
    norm: &Path,
    cancel: &CancellationToken,
    cache: &mut SessionRefCache,
) -> FileScan {
    let Ok((file, stat)) = open_regular_read_nonblocking(path) else {
        return FileScan::incomplete();
    };
    if let Some(cached) = cache.get(norm, &stat).cloned() {
        return FileScan {
            header_id: cached.header_id,
            refs: cached.refs,
            incomplete: false,
        };
    }
    let result = scan_session_stream(file, cancel);
    if !result.incomplete {
        cache.insert(
            norm.to_path_buf(),
            &stat,
            result.header_id.clone(),
            result.refs.clone(),
        );
    }
    result
}

fn open_optional_subdir_chain(
    home: &Path,
    components: &[&str],
    incomplete: &mut bool,
) -> Option<PrivateDir> {
    let mut dir = match PrivateDir::open_existing_parent(home) {
        Ok(Some(dir)) => dir,
        Ok(None) => return None,
        Err(_) => {
            *incomplete = true;
            return None;
        }
    };
    for component in components {
        match dir.open_parent_subdir(component) {
            Ok(Some(next)) => dir = next,
            Ok(None) => return None,
            Err(_) => {
                *incomplete = true;
                return None;
            }
        }
    }
    Some(dir)
}

fn scan_main_sessions(
    home: &Path,
    recent_cutoff: Option<SystemTime>,
    cancel: &CancellationToken,
    state: &mut ScanState<'_>,
) {
    let Some(sessions_dir) = open_optional_subdir_chain(home, &["sessions"], &mut state.incomplete)
    else {
        return;
    };
    let Ok(buckets) = sessions_dir.entry_names() else {
        state.incomplete = true;
        return;
    };
    let sessions_root = home.join("sessions");
    for bucket_name in buckets {
        if cancel.is_cancelled() || state.incomplete {
            break;
        }
        let stat = match sessions_dir.stat_entry(&bucket_name) {
            Ok(stat) => stat,
            Err(err) if err.kind() == ErrorKind::NotFound => continue,
            Err(_) => {
                state.incomplete = true;
                break;
            }
        };
        if stat.kind == EntryKind::Symlink {
            state.incomplete = true;
            break;
        }
        if stat.kind != EntryKind::Dir {
            continue;
        }
        let bucket_dir = match sessions_dir.open_parent_subdir_os(&bucket_name) {
            Ok(Some(dir)) => dir,
            Ok(None) => continue,
            Err(_) => {
                state.incomplete = true;
                break;
            }
        };
        scan_main_bucket(
            &bucket_dir,
            &sessions_root.join(&bucket_name),
            recent_cutoff,
            cancel,
            state,
        );
    }
}

fn scan_main_bucket(
    bucket_dir: &PrivateDir,
    bucket_path: &Path,
    recent_cutoff: Option<SystemTime>,
    cancel: &CancellationToken,
    state: &mut ScanState<'_>,
) {
    let Ok(names) = bucket_dir.entry_names() else {
        state.incomplete = true;
        return;
    };
    for name in names {
        if cancel.is_cancelled() || state.incomplete {
            break;
        }
        if Path::new(&name).extension() != Some(OsStr::new("jsonl")) {
            continue;
        }
        let stat = match bucket_dir.stat_entry(&name) {
            Ok(stat) => stat,
            Err(err) if err.kind() == ErrorKind::NotFound => continue,
            Err(_) => {
                state.incomplete = true;
                break;
            }
        };
        if stat.kind != EntryKind::File {
            state.incomplete = true;
            break;
        }
        let Some(mtime) = stat.modified else {
            state.incomplete = true;
            break;
        };
        let archived = match read_meta_archived(bucket_dir, &name, cancel) {
            Ok(archived) => archived,
            Err(()) => {
                state.incomplete = true;
                break;
            }
        };
        if !archived || recent_cutoff.is_none_or(|limit| mtime >= limit) {
            let full_path = bucket_path.join(&name);
            state.scan_dir_session(bucket_dir, &name, &full_path, &stat, cancel);
        }
    }
}

fn read_meta_archived(
    bucket_dir: &PrivateDir,
    jsonl_name: &OsStr,
    cancel: &CancellationToken,
) -> Result<bool, ()> {
    if cancel.is_cancelled() {
        return Err(());
    }
    let meta_path = Path::new(jsonl_name).with_extension("meta.json");
    let Some(meta_name) = meta_path.file_name() else {
        return Err(());
    };
    let (file, stat) = match bucket_dir.open_regular_read(meta_name) {
        Ok(Some(found)) => found,
        Ok(None) => return Ok(false),
        Err(_) => return Err(()),
    };
    if stat.size > MAX_META_BYTES {
        return Err(());
    }
    let mut bytes = Vec::with_capacity(stat.size.min(MAX_META_BYTES) as usize);
    let read_result = file.take(MAX_META_BYTES + 1).read_to_end(&mut bytes);
    if read_result.is_err() || bytes.len() as u64 > MAX_META_BYTES {
        return Err(());
    }
    let meta: tiechui_session::Meta = serde_json::from_slice(&bytes).map_err(|_| ())?;
    Ok(meta.archived_at.is_some())
}

fn scan_child_sessions(
    home: &Path,
    recent_cutoff: Option<SystemTime>,
    cancel: &CancellationToken,
    state: &mut ScanState<'_>,
    only_protected_parents: bool,
) {
    let Some(root_dir) = open_optional_subdir_chain(
        home,
        &["state", "subagents", "sessions"],
        &mut state.incomplete,
    ) else {
        return;
    };
    let Ok(parent_names) = root_dir.entry_names() else {
        state.incomplete = true;
        return;
    };
    let base_path = home.join("state/subagents/sessions");
    for parent_name in parent_names {
        if cancel.is_cancelled() || state.incomplete {
            break;
        }
        let parent_protected = parent_name
            .to_str()
            .is_some_and(|id| state.protected_parent_ids.contains(id));
        if only_protected_parents && !parent_protected {
            continue;
        }
        let stat = match root_dir.stat_entry(&parent_name) {
            Ok(stat) => stat,
            Err(err) if err.kind() == ErrorKind::NotFound => continue,
            Err(_) => {
                state.incomplete = true;
                break;
            }
        };
        if stat.kind == EntryKind::Symlink {
            state.incomplete = true;
            break;
        }
        if stat.kind != EntryKind::Dir {
            continue;
        }
        let parent_dir = match root_dir.open_parent_subdir_os(&parent_name) {
            Ok(Some(dir)) => dir,
            Ok(None) => continue,
            Err(_) => {
                state.incomplete = true;
                break;
            }
        };
        scan_child_parent_dir(
            &parent_dir,
            &base_path.join(&parent_name),
            parent_protected,
            recent_cutoff,
            cancel,
            state,
        );
    }
}

fn scan_child_parent_dir(
    parent_dir: &PrivateDir,
    parent_path: &Path,
    parent_protected: bool,
    recent_cutoff: Option<SystemTime>,
    cancel: &CancellationToken,
    state: &mut ScanState<'_>,
) {
    let Ok(names) = parent_dir.entry_names() else {
        state.incomplete = true;
        return;
    };
    for name in names {
        if cancel.is_cancelled() || state.incomplete {
            break;
        }
        if Path::new(&name).extension() != Some(OsStr::new("jsonl")) {
            continue;
        }
        let stat = match parent_dir.stat_entry(&name) {
            Ok(stat) => stat,
            Err(err) if err.kind() == ErrorKind::NotFound => continue,
            Err(_) => {
                state.incomplete = true;
                break;
            }
        };
        if stat.kind != EntryKind::File {
            state.incomplete = true;
            break;
        }
        let Some(mtime) = stat.modified else {
            state.incomplete = true;
            break;
        };
        if parent_protected || recent_cutoff.is_none_or(|limit| mtime >= limit) {
            let full_path = parent_path.join(&name);
            state.scan_dir_session(parent_dir, &name, &full_path, &stat, cancel);
        }
    }
}

fn normalized_scan_path(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn scan_session_stream(mut file: File, cancel: &CancellationToken) -> FileScan {
    let mut buf = vec![0u8; STREAM_OVERLAP_BYTES + STREAM_CHUNK_BYTES];
    let mut carry = 0usize;
    let mut header_buf = Vec::new();
    let mut header_done = false;
    let mut refs = HashSet::new();
    loop {
        if cancel.is_cancelled() {
            return FileScan::incomplete();
        }
        let n = match file.read(&mut buf[carry..carry + STREAM_CHUNK_BYTES]) {
            Ok(n) => n,
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(_) => return FileScan::incomplete(),
        };
        let eof = n == 0;
        let total = carry + n;
        if !header_done && n > 0 {
            capture_header_bytes(&buf[carry..total], &mut header_buf, &mut header_done);
        }
        if total > 0 {
            extract_archive_refs_from_bytes(&buf[..total], eof, &mut refs);
        }
        if eof {
            break;
        }
        let next_carry = total.min(STREAM_OVERLAP_BYTES);
        buf.copy_within(total - next_carry..total, 0);
        carry = next_carry;
    }
    FileScan {
        header_id: parse_header_id(&header_buf),
        refs: refs.into_iter().collect(),
        incomplete: false,
    }
}

fn capture_header_bytes(chunk: &[u8], header_buf: &mut Vec<u8>, header_done: &mut bool) {
    let remaining = MAX_HEADER_LINE_BYTES.saturating_sub(header_buf.len());
    if let Some(nl) = chunk.iter().position(|&b| b == b'\n') {
        header_buf.extend_from_slice(&chunk[..nl.min(remaining)]);
        *header_done = true;
    } else {
        header_buf.extend_from_slice(&chunk[..chunk.len().min(remaining)]);
        if header_buf.len() >= MAX_HEADER_LINE_BYTES {
            *header_done = true;
        }
    }
}

fn parse_header_id(line: &[u8]) -> Option<String> {
    serde_json::from_slice::<SessionHeaderId>(line)
        .ok()
        .map(|header| header.id)
        .filter(|id| !id.is_empty())
}

fn extract_archive_refs_from_str(text: &str, out: &mut HashSet<OsString>) {
    extract_archive_refs_from_bytes(text.as_bytes(), true, out);
}

fn extract_archive_refs_from_bytes(data: &[u8], eof: bool, out: &mut HashSet<OsString>) {
    if find_subslice(data, b"output").is_none() {
        return;
    }
    for (marker, subdir_sep) in OUTPUT_BYTE_MARKERS {
        let mut rest = data;
        while let Some(pos) = find_subslice(rest, marker) {
            rest = &rest[pos + marker.len()..];
            let delim = rest.iter().position(|&b| is_archive_delimiter(b));
            let end = match delim {
                Some(idx) => idx,
                None if eof => rest.len(),
                None => break,
            };
            let (name_bytes, tail) = rest.split_at(end);
            if !tail.starts_with(subdir_sep)
                && let Ok(name) = std::str::from_utf8(name_bytes)
                && is_valid_archive_filename(name)
            {
                out.insert(normalize_archive_name(OsStr::new(name)));
            }
        }
    }
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    let first = *needle.first()?;
    if needle.len() > haystack.len() {
        return None;
    }
    let last_start = haystack.len() - needle.len();
    let mut offset = 0;
    while offset <= last_start {
        let rel = haystack[offset..=last_start]
            .iter()
            .position(|&b| b == first)?;
        let idx = offset + rel;
        if haystack[idx..idx + needle.len()] == *needle {
            return Some(idx);
        }
        offset = idx + 1;
    }
    None
}

fn is_archive_delimiter(b: u8) -> bool {
    b.is_ascii_whitespace()
        || b.is_ascii_control()
        || matches!(
            b,
            b'"' | b'\'' | b'`' | b'\\' | b'/' | b')' | b']' | b'}' | b'>' | b',' | b';'
        )
}

fn is_valid_archive_filename(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".."
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{self, File};
    use std::io::Write;
    use tokio::sync::{mpsc, watch};

    use crate::app_server::{Live, Projection, Server, lock};
    use tiechui_module_subagents::OUTPUT_SUBDIR;
    use tiechui_protocol::{
        AgentDispatch, AgentState, AgentTask, Event, EventKind, SUBAGENTS_EVENT, SessionEpoch,
        SubagentsView, TokenUsage,
    };

    fn write_aged_file(path: &Path, contents: &str, now: SystemTime, age_days: u64) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        let mut file = File::create(path).unwrap();
        file.write_all(contents.as_bytes()).unwrap();
        let mtime = now
            .checked_sub(Duration::from_secs(age_days * 86_400))
            .unwrap();
        file.set_modified(mtime).unwrap();
    }

    fn write_session_jsonl(
        path: &Path,
        session_id: &str,
        cwd: &Path,
        extra_lines: &[String],
        now: SystemTime,
        age_days: u64,
    ) -> String {
        let header = serde_json::json!({
            "format_version": tiechui_session::FORMAT_VERSION,
            "id": session_id,
            "cwd": cwd,
            "created_at": 1_700_000_000_000u64,
        })
        .to_string();
        let mut body = format!("{header}\n");
        for line in extra_lines {
            body.push_str(line);
            body.push('\n');
        }
        write_aged_file(path, &body, now, age_days);
        body
    }

    #[test]
    fn retention_extract_archive_refs_handles_unix_windows_and_escaped_json_paths() {
        let mut found = HashSet::new();
        let sample = concat!(
            r#"{"output_path":"/tmp/p/state/subagents/output/subagent-active01.out","thinking_path":"/tmp/p/state/subagents/output/.tmpAb12Cd"}"#,
            "\n",
            r#"{"text":"Full output archived at: /tmp/p/state/subagents/output/subagent-prose01.out — use read"}"#,
            "\n",
            r#"{"win":"C:\\Users\\a\\.tiechui\\state\\subagents\\output\\subagent-winesc.out\nnext"}"#,
            "\n",
            "plain C:\\tiechui\\state\\subagents\\output\\subagent-winpln.out (retrieve)\n",
            r#"{"winmix":"C:\\Users\\a\\.tiechui\\state/subagents/output\\subagent-winmixesc.out\nnext"}"#,
            "\n",
            "plain C:\\tiechui\\state/subagents/output\\subagent-winmixpln.out (retrieve)\n",
            "dir only /tmp/p/state/subagents/output\n",
            "nested /tmp/p/state/subagents/output/sub/ignored.out\n",
            "nested C:\\tiechui\\state/subagents/output\\sub\\ignored2.out\n",
        );
        extract_archive_refs_from_str(sample, &mut found);
        for expected in [
            "subagent-active01.out",
            ".tmpAb12Cd",
            "subagent-prose01.out",
            "subagent-winesc.out",
            "subagent-winpln.out",
            "subagent-winmixesc.out",
            "subagent-winmixpln.out",
        ] {
            assert!(
                found.contains(&normalize_archive_name(OsStr::new(expected))),
                "missing {expected} in {found:?}"
            );
        }
        for rejected in ["sub", "ignored.out", "ignored2.out"] {
            assert!(
                !found.contains(&normalize_archive_name(OsStr::new(rejected))),
                "{found:?}"
            );
        }
    }

    struct RetentionFixture {
        _root: tempfile::TempDir,
        home: PathBuf,
        work: PathBuf,
        output_dir: PathBuf,
        now: SystemTime,
    }

    impl RetentionFixture {
        fn new(config_toml: &str) -> Self {
            let root = tempfile::tempdir().unwrap();
            let home = root.path().join("profile");
            let work = root.path().join("work");
            fs::create_dir_all(&home).unwrap();
            fs::create_dir_all(&work).unwrap();
            let output_dir = home.join(OUTPUT_SUBDIR);
            let fixture = Self {
                _root: root,
                home,
                work,
                output_dir,
                now: SystemTime::now(),
            };
            fixture.write_config(config_toml);
            fixture
        }

        fn write_config(&self, config_toml: &str) {
            fs::write(self.home.join("config.toml"), config_toml).unwrap();
        }

        fn write_archive(&self, name: &str, contents: &str, age_days: u64) {
            write_aged_file(&self.output_dir.join(name), contents, self.now, age_days);
        }

        fn write_session(
            &self,
            rel_path: &str,
            session_id: &str,
            extra_lines: &[String],
            age_days: u64,
        ) -> (PathBuf, String) {
            let path = self.home.join(rel_path);
            let body = write_session_jsonl(
                &path,
                session_id,
                &self.work,
                extra_lines,
                self.now,
                age_days,
            );
            (path, body)
        }
    }

    #[test]
    fn retention_sweep_protects_active_recent_and_child_session_refs_while_pruning_expired() {
        let fx = RetentionFixture::new(
            "[retention]\nsubagent_output_max_days = 7\nsubagent_output_max_mb = 10\n",
        );
        for (name, age) in [
            ("subagent-expired1.out", 30),
            ("subagent-active01.out", 30),
            (".tmpThink1", 30),
            ("subagent-child001.out", 30),
            ("subagent-recarch1.out", 30),
            ("subagent-oldarch1.out", 30),
            ("subagent-fresh001.out", 1),
        ] {
            fx.write_archive(name, "payload", age);
        }

        let (active_jsonl, active_body) = fx.write_session(
            "sessions/work-bucket/active.jsonl",
            "sess-active",
            &[serde_json::json!({
                "id": "e1",
                "kind": "custom",
                "custom_kind": "tiechui.subagents.record",
                "data": {
                    "tasks": [{
                        "output_path": fx.output_dir.join("subagent-active01.out"),
                        "thinking_path": fx.output_dir.join(".tmpThink1"),
                    }]
                }
            })
            .to_string()],
            1,
        );

        let (child_jsonl, child_body) = fx.write_session(
            "state/subagents/sessions/sess-active/ag1.jsonl",
            "child-1",
            &[serde_json::json!({
                "id": "c1",
                "text": format!("read {}", fx.output_dir.join("subagent-child001.out").display())
            })
            .to_string()],
            30,
        );

        let (recent_archived_jsonl, _) = fx.write_session(
            "sessions/work-bucket/recent-archived.jsonl",
            "sess-recent-arch",
            &[format!(
                "{{\"path\":\"{}\"}}",
                fx.output_dir.join("subagent-recarch1.out").display()
            )],
            2,
        );
        tiechui_session::update_meta(&recent_archived_jsonl, |m| {
            m.archived_at = Some(1_700_000_000_000)
        })
        .unwrap();

        let (old_archived_jsonl, old_archived_body) = fx.write_session(
            "sessions/work-bucket/old-archived.jsonl",
            "sess-old-arch",
            &[format!(
                "{{\"path\":\"{}\"}}",
                fx.output_dir.join("subagent-oldarch1.out").display()
            )],
            30,
        );
        tiechui_session::update_meta(&old_archived_jsonl, |m| {
            m.archived_at = Some(1_600_000_000_000)
        })
        .unwrap();

        let report = sweep_at(
            &fx.home,
            &[],
            &HashSet::new(),
            fx.now,
            &CancellationToken::new(),
        )
        .unwrap();
        assert_eq!(report.deleted_files, 2, "{report:?}");
        assert!(!fx.output_dir.join("subagent-expired1.out").exists());
        assert!(!fx.output_dir.join("subagent-oldarch1.out").exists());
        for kept in [
            "subagent-active01.out",
            ".tmpThink1",
            "subagent-child001.out",
            "subagent-recarch1.out",
            "subagent-fresh001.out",
        ] {
            assert!(
                fx.output_dir.join(kept).is_file(),
                "expected {kept} to remain"
            );
        }
        assert_eq!(fs::read_to_string(&active_jsonl).unwrap(), active_body);
        assert_eq!(fs::read_to_string(&child_jsonl).unwrap(), child_body);
        assert_eq!(
            fs::read_to_string(&old_archived_jsonl).unwrap(),
            old_archived_body
        );
    }

    #[tokio::test]
    async fn retention_sweep_protects_in_memory_open_session_and_projection_refs() {
        let fx = RetentionFixture::new("[retention]\nenabled = false\n");
        for name in [
            "subagent-orphan01.out",
            "subagent-opendisk.out",
            "subagent-livemem1.out",
        ] {
            fx.write_archive(name, "data", 30);
        }

        let (open_jsonl, _) = fx.write_session(
            "sessions/work-bucket/open-archived.jsonl",
            "sess-open",
            &[format!(
                "{{\"output_path\":\"{}\"}}",
                fx.output_dir.join("subagent-opendisk.out").display()
            )],
            30,
        );
        tiechui_session::update_meta(&open_jsonl, |m| m.archived_at = Some(1_600_000_000_000))
            .unwrap();

        let server = Server::new(fx.home.clone());
        let (tx, _rx) = mpsc::channel(4);
        let (_ready_tx, started) = watch::channel(Some(SessionEpoch(1)));
        let projection = Arc::new(std::sync::Mutex::new(Projection::default()));
        let view = SubagentsView {
            records: vec![AgentDispatch {
                id: "d1".into(),
                session_id: "sess-open".into(),
                mode: "single".into(),
                background: true,
                started_at: 1,
                tasks: vec![AgentTask {
                    id: "ag1".into(),
                    name: None,
                    runtime: None,
                    background: true,
                    fork: false,
                    started_at: 1,
                    agent: "default".into(),
                    task: "work".into(),
                    state: AgentState::Running,
                    output: String::new(),
                    thinking: String::new(),
                    diagnostic: None,
                    output_path: Some(
                        fx.output_dir
                            .join("subagent-livemem1.out")
                            .display()
                            .to_string(),
                    ),
                    thinking_path: None,
                    usage: TokenUsage::default(),
                    turns: 1,
                    model: String::new(),
                }],
            }],
            open: false,
            pending_notifications: 0,
        };
        lock(&projection).apply(&Event {
            submission_id: None,
            thread_id: ThreadId("sess-open".into()),
            epoch: SessionEpoch(1),
            event: EventKind::Extension {
                name: SUBAGENTS_EVENT.into(),
                data: serde_json::to_value(view).unwrap(),
            },
        });
        lock(&server.sessions).insert(
            ThreadId("sess-open".into()),
            Live::native_for_test(open_jsonl, fx.work.clone(), tx, projection, started),
        );

        fx.write_config("[retention]\nsubagent_output_max_days = 7\nsubagent_output_max_mb = 10\n");

        let report = server.run_retention_sweep().await.unwrap();
        assert_eq!(report.deleted_files, 1, "{report:?}");
        assert!(!fx.output_dir.join("subagent-orphan01.out").exists());
        assert!(fx.output_dir.join("subagent-opendisk.out").is_file());
        assert!(fx.output_dir.join("subagent-livemem1.out").is_file());
        server.shutdown_all().await;
    }

    #[test]
    fn retention_sweep_respects_disabled_policy_and_fails_closed_on_invalid_retention() {
        let fx = RetentionFixture::new("[retention]\nenabled = false\n");
        fx.write_archive("subagent-veryold1.out", "old", 45);
        fx.write_archive("subagent-medium01.out", "mid", 10);

        let disabled = sweep_at(
            &fx.home,
            &[],
            &HashSet::new(),
            fx.now,
            &CancellationToken::new(),
        )
        .unwrap();
        assert_eq!(disabled.deleted_files, 0);
        assert!(fx.output_dir.join("subagent-veryold1.out").is_file());

        for malformed in [
            "[retention]\nenabled = false\nsubagent_output_max_days = 9999\n",
            "[retention]\nsubagent_output_max_days = 9999\n",
            "retention = \"off\"\n",
        ] {
            fx.write_config(malformed);
            let skipped = sweep_at(
                &fx.home,
                &[],
                &HashSet::new(),
                fx.now,
                &CancellationToken::new(),
            )
            .unwrap();
            assert_eq!(skipped.deleted_files, 0, "{malformed}");
            assert!(
                fx.output_dir.join("subagent-veryold1.out").is_file(),
                "{malformed}"
            );
        }

        fx.write_config("[tui]\nthemex = \"dark\"\n[retention]\nsubagent_output_max_days = 30\n");
        let unaffected = sweep_at(
            &fx.home,
            &[],
            &HashSet::new(),
            fx.now,
            &CancellationToken::new(),
        )
        .unwrap();
        assert_eq!(unaffected.deleted_files, 1);
        assert!(!fx.output_dir.join("subagent-veryold1.out").exists());
        assert!(fx.output_dir.join("subagent-medium01.out").is_file());
    }

    #[test]
    fn retention_sweep_fails_closed_on_missing_open_session_and_supports_incremental_cache_batches()
    {
        let fx = RetentionFixture::new(
            "[retention]\nsubagent_output_max_days = 7\nsubagent_output_max_mb = 10\n",
        );
        fx.write_archive("subagent-expired1.out", "old", 30);
        fx.write_archive("subagent-keptref1.out", "keep", 30);
        fx.write_session("sessions/work-bucket/s1.jsonl", "s1", &[], 1);
        fx.write_session(
            "sessions/work-bucket/s2.jsonl",
            "s2",
            &[format!(
                "{{\"output_path\":\"{}\"}}",
                fx.output_dir.join("subagent-keptref1.out").display()
            )],
            2,
        );

        let missing_open = sweep_at(
            &fx.home,
            &[fx.home.join("sessions/work-bucket/missing.jsonl")],
            &HashSet::new(),
            fx.now,
            &CancellationToken::new(),
        )
        .unwrap();
        assert_eq!(missing_open.deleted_files, 0);
        assert!(fx.output_dir.join("subagent-expired1.out").is_file());

        // Incremental batching with a shared LiveCoordinator cache makes progress across sweeps.
        let coordinator = LiveCoordinator::new(Arc::new(Mutex::default()));
        let empty = HashSet::new();
        let pass1 = sweep_inner(SweepRequest {
            home: &fx.home,
            coordinator: Some(&coordinator),
            explicit_open_sessions: &[],
            explicit_live_archives: &empty,
            now: fx.now,
            max_uncached_files: Some(1),
            cancel: &CancellationToken::new(),
            on_after_scan: None,
        })
        .unwrap();
        assert_eq!(pass1.deleted_files, 0);
        assert!(fx.output_dir.join("subagent-expired1.out").is_file());

        let pass2 = sweep_inner(SweepRequest {
            home: &fx.home,
            coordinator: Some(&coordinator),
            explicit_open_sessions: &[],
            explicit_live_archives: &empty,
            now: fx.now,
            max_uncached_files: Some(1),
            cancel: &CancellationToken::new(),
            on_after_scan: None,
        })
        .unwrap();
        assert_eq!(pass2.deleted_files, 1);
        assert!(!fx.output_dir.join("subagent-expired1.out").exists());
        assert!(fx.output_dir.join("subagent-keptref1.out").is_file());
    }

    #[test]
    fn retention_sweep_handles_over_512_closed_sessions_and_over_32_mib_logs() {
        let fx = RetentionFixture::new(
            "[retention]\nsubagent_output_max_days = 7\nsubagent_output_max_mb = 50\n",
        );
        fx.write_archive("subagent-expired1.out", "old", 30);
        fx.write_archive("subagent-ref520th.out", "keep520", 30);
        fx.write_archive("subagent-refbig33.out", "keep33m", 30);

        for i in 0..520 {
            let extra = if i == 519 {
                vec![format!(
                    "{{\"output_path\":\"{}\"}}",
                    fx.output_dir.join("subagent-ref520th.out").display()
                )]
            } else {
                Vec::new()
            };
            fx.write_session(
                &format!("sessions/work-bucket/closed-{i:04}.jsonl"),
                &format!("sess-{i:04}"),
                &extra,
                1,
            );
        }

        // Write a >32 MiB session log with an archive reference near the very end past 33 MiB.
        let big_path = fx.home.join("sessions/work-bucket/huge-active.jsonl");
        let mut big = File::create(&big_path).unwrap();
        writeln!(
            big,
            "{}",
            serde_json::json!({
                "format_version": tiechui_session::FORMAT_VERSION,
                "id": "sess-big",
                "cwd": fx.work,
                "created_at": 1_700_000_000_000u64,
            })
        )
        .unwrap();
        let pad_line = format!("{{\"pad\":\"{}\"}}\n", "x".repeat(65_500));
        for _ in 0..530 {
            big.write_all(pad_line.as_bytes()).unwrap();
        }
        writeln!(
            big,
            "{{\"output_path\":\"{}\"}}",
            fx.output_dir.join("subagent-refbig33.out").display()
        )
        .unwrap();
        drop(big);
        assert!(fs::metadata(&big_path).unwrap().len() > 33 * 1024 * 1024);

        let coordinator = LiveCoordinator::new(Arc::new(Mutex::default()));
        let empty = HashSet::new();
        let report = sweep_inner(SweepRequest {
            home: &fx.home,
            coordinator: Some(&coordinator),
            explicit_open_sessions: &[],
            explicit_live_archives: &empty,
            now: fx.now,
            max_uncached_files: None,
            cancel: &CancellationToken::new(),
            on_after_scan: None,
        })
        .unwrap();
        assert_eq!(report.deleted_files, 1, "{report:?}");
        assert!(!fx.output_dir.join("subagent-expired1.out").exists());
        assert!(fx.output_dir.join("subagent-ref520th.out").is_file());
        assert!(fx.output_dir.join("subagent-refbig33.out").is_file());
    }

    #[tokio::test]
    async fn retention_sweep_protects_concurrently_reopened_archived_session_and_refreshed_archive()
    {
        let fx = RetentionFixture::new("[retention]\nenabled = false\n");
        fx.write_archive("subagent-reopened.out", "reopened", 30);
        fx.write_archive("subagent-refreshe.out", "refreshed", 30);
        fx.write_archive("subagent-orphan01.out", "orphan", 30);

        let (archived_jsonl, _) = fx.write_session(
            "sessions/work-bucket/old-archived.jsonl",
            "sess-old",
            &[format!(
                "{{\"output_path\":\"{}\"}}",
                fx.output_dir.join("subagent-reopened.out").display()
            )],
            30,
        );
        tiechui_session::update_meta(&archived_jsonl, |m| m.archived_at = Some(1_600_000_000_000))
            .unwrap();

        fx.write_config("[retention]\nsubagent_output_max_days = 7\nsubagent_output_max_mb = 10\n");

        let sessions = Arc::new(Mutex::default());
        let coordinator = Arc::new(LiveCoordinator::new(sessions.clone()));
        let reopen_path = archived_jsonl.clone();
        let reopen_work = fx.work.clone();
        let refresh_path = fx.output_dir.join("subagent-refreshe.out");
        let now = fx.now;

        let empty = HashSet::new();
        let report = sweep_inner(SweepRequest {
            home: &fx.home,
            coordinator: Some(&coordinator),
            explicit_open_sessions: &[],
            explicit_live_archives: &empty,
            now,
            max_uncached_files: None,
            cancel: &CancellationToken::new(),
            on_after_scan: Some(Box::new(move || {
                // Race 1: reopen old soft-archived session right after scan, before delete.
                let (tx, _rx) = mpsc::channel(4);
                let (_ready_tx, started) = watch::channel(Some(SessionEpoch(1)));
                let projection = Arc::new(Mutex::new(Projection::default()));
                lock(&sessions).insert(
                    ThreadId("sess-old".into()),
                    Live::native_for_test(reopen_path, reopen_work, tx, projection, started),
                );
                // Race 2: append/refresh mtime on an archive right after scan, before delete.
                let mut f = File::options().append(true).open(&refresh_path).unwrap();
                f.write_all(b"-updated").unwrap();
                f.set_modified(now).unwrap();
            })),
        })
        .unwrap();

        assert_eq!(report.deleted_files, 1, "{report:?}");
        assert!(!fx.output_dir.join("subagent-orphan01.out").exists());
        assert!(
            fx.output_dir.join("subagent-reopened.out").is_file(),
            "concurrently reopened session archive must be preserved"
        );
        assert!(
            fx.output_dir.join("subagent-refreshe.out").is_file(),
            "concurrently refreshed archive must be preserved"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn retention_sweep_does_not_block_on_fifo_meta_json_and_shutdown_completes() {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;

        let fx = RetentionFixture::new("[retention]\nenabled = false\n");
        fx.write_archive("subagent-expired1.out", "old", 30);
        let (sess_path, _) =
            fx.write_session("sessions/work-bucket/s-fifo.jsonl", "s-fifo", &[], 30);
        let meta_path = sess_path.with_extension("meta.json");
        let c_meta = CString::new(meta_path.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c_meta.as_ptr(), 0o600) }, 0);

        fx.write_config("[retention]\nsubagent_output_max_days = 7\nsubagent_output_max_mb = 10\n");

        let server = Server::new(fx.home.clone());
        let report = tokio::time::timeout(Duration::from_secs(3), server.run_retention_sweep())
            .await
            .expect("retention sweep must not block on FIFO .meta.json")
            .unwrap();
        assert_eq!(report.deleted_files, 0);
        assert!(fx.output_dir.join("subagent-expired1.out").is_file());

        tokio::time::timeout(Duration::from_secs(3), server.shutdown_all())
            .await
            .expect("shutdown_all must not hang on FIFO .meta.json");
    }

    #[cfg(unix)]
    #[test]
    fn retention_sweep_aborts_on_output_dir_scan_error_and_rejects_ancestor_symlink_and_hardlinks()
    {
        use std::os::unix::fs::{PermissionsExt, symlink};

        // 1. Ancestor symlink at state/subagents -> external dir must fail closed and delete nothing.
        let fx_sym = RetentionFixture::new(
            "[retention]\nsubagent_output_max_days = 7\nsubagent_output_max_mb = 10\n",
        );
        let outside = fx_sym._root.path().join("outside-subagents");
        let outside_out = outside.join("output");
        write_aged_file(
            &outside_out.join("subagent-victim01.out"),
            "external",
            fx_sym.now,
            30,
        );
        write_aged_file(&outside_out.join("session.jsonl"), "sess", fx_sym.now, 30);
        fs::create_dir_all(fx_sym.home.join("state")).unwrap();
        symlink(&outside, fx_sym.home.join("state/subagents")).unwrap();
        assert!(
            sweep_at(
                &fx_sym.home,
                &[],
                &HashSet::new(),
                fx_sym.now,
                &CancellationToken::new(),
            )
            .is_err()
        );
        assert!(outside_out.join("subagent-victim01.out").is_file());
        assert!(outside_out.join("session.jsonl").is_file());

        // 2. Non-archive names and hardlinks (nlink > 1) are never deleted.
        let fx = RetentionFixture::new(
            "[retention]\nsubagent_output_max_days = 7\nsubagent_output_max_mb = 10\n",
        );
        fx.write_archive("subagent-expired1.out", "old", 30);
        fx.write_archive("session.jsonl", "not-an-archive", 30);
        fx.write_archive("notes.txt", "not-an-archive", 30);
        let hard_target = fx._root.path().join("external-hard-target");
        write_aged_file(&hard_target, "shared-inode", fx.now, 30);
        fs::hard_link(&hard_target, fx.output_dir.join("subagent-hard0001.out")).unwrap();

        // 3. Output dir entry metadata error (0o400: readdir works, fstatat fails EACCES) aborts with 0 deletions.
        if unsafe { libc::geteuid() } != 0 {
            fs::set_permissions(&fx.output_dir, fs::Permissions::from_mode(0o400)).unwrap();
            let err_res = sweep_at(
                &fx.home,
                &[],
                &HashSet::new(),
                fx.now,
                &CancellationToken::new(),
            );
            fs::set_permissions(&fx.output_dir, fs::Permissions::from_mode(0o700)).unwrap();
            assert!(
                err_res.is_err(),
                "expected metadata scan error to fail closed"
            );
            assert!(fx.output_dir.join("subagent-expired1.out").is_file());
        }

        let report = sweep_at(
            &fx.home,
            &[],
            &HashSet::new(),
            fx.now,
            &CancellationToken::new(),
        )
        .unwrap();
        assert_eq!(report.deleted_files, 1);
        assert!(!fx.output_dir.join("subagent-expired1.out").exists());
        assert!(fx.output_dir.join("session.jsonl").is_file());
        assert!(fx.output_dir.join("notes.txt").is_file());
        assert!(fx.output_dir.join("subagent-hard0001.out").is_file());
        assert!(hard_target.is_file());
    }

    #[tokio::test]
    async fn retention_sweep_honors_server_shutdown_cancellation() {
        let fx = RetentionFixture::new("[retention]\nenabled = false\n");
        fx.write_archive("subagent-expired1.out", "old", 30);
        let server = Server::new(fx.home.clone());
        server.shutdown_all().await;

        fx.write_config("[retention]\nsubagent_output_max_days = 7\nsubagent_output_max_mb = 10\n");
        let report = server.run_retention_sweep().await.unwrap();
        assert_eq!(report, PruneReport::default());
        assert!(fx.output_dir.join("subagent-expired1.out").is_file());
    }

    #[tokio::test]
    async fn retention_server_startup_runs_initial_sweep_automatically() {
        let fx = RetentionFixture::new(
            "[retention]\nsubagent_output_max_days = 7\nsubagent_output_max_mb = 10\n",
        );
        fx.write_archive("subagent-expold01.out", "old", 30);
        fx.write_archive("subagent-active01.out", "keep", 30);
        fx.write_session(
            "sessions/work-bucket/s1.jsonl",
            "s1",
            &[format!(
                "{{\"output_path\":\"{}\"}}",
                fx.output_dir.join("subagent-active01.out").display()
            )],
            1,
        );

        let server = Server::new(fx.home.clone());
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while fx.output_dir.join("subagent-expold01.out").exists()
            && tokio::time::Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        server.shutdown_all().await;

        assert!(!fx.output_dir.join("subagent-expold01.out").exists());
        assert!(fx.output_dir.join("subagent-active01.out").is_file());
    }

    #[test]
    fn retention_live_coordinator_never_misses_opening_to_sessions_handoff() {
        use std::sync::Barrier;

        let fx = RetentionFixture::new("[retention]\nenabled = false\n");
        let (archived_jsonl, _) = fx.write_session(
            "sessions/work-bucket/handoff.jsonl",
            "sess-handoff",
            &[format!(
                "{{\"output_path\":\"{}\"}}",
                fx.output_dir.join("subagent-handoff1.out").display()
            )],
            30,
        );
        fx.write_archive("subagent-handoff1.out", "handoff", 30);
        fx.write_archive("subagent-orphan03.out", "orphan", 30);
        tiechui_session::update_meta(&archived_jsonl, |m| m.archived_at = Some(1_600_000_000_000))
            .unwrap();

        let sessions = Arc::new(Mutex::default());
        let coordinator = Arc::new(LiveCoordinator::new(sessions.clone()));
        let expected_norm = normalized_scan_path(&archived_jsonl);
        let rounds = 256;
        let start_barrier = Arc::new(Barrier::new(2));
        let end_barrier = Arc::new(Barrier::new(2));

        let reader_coord = coordinator.clone();
        let reader_start = start_barrier.clone();
        let reader_end = end_barrier.clone();
        let reader_expected = expected_norm.clone();
        let reader = std::thread::spawn(move || {
            let empty = HashSet::new();
            for iter in 0..rounds {
                reader_start.wait();
                let (live_paths, _) = reader_coord.collect_live_state();
                assert!(
                    live_paths
                        .iter()
                        .any(|p| normalized_scan_path(p) == reader_expected),
                    "collect_live_state missed handoff on iteration {iter}"
                );
                let missing = reader_coord.unscanned_live_paths(&empty);
                assert!(
                    missing
                        .iter()
                        .any(|p| normalized_scan_path(p) == reader_expected),
                    "unscanned_live_paths missed handoff on iteration {iter}"
                );
                reader_end.wait();
            }
        });

        for _ in 0..rounds {
            let guard = coordinator.begin_open(archived_jsonl.clone());
            let (tx, _rx) = mpsc::channel(1);
            let (_ready_tx, started) = watch::channel(Some(SessionEpoch(1)));
            let live = Live::native_for_test(
                archived_jsonl.clone(),
                fx.work.clone(),
                tx,
                Arc::new(Mutex::new(Projection::default())),
                started,
            );
            start_barrier.wait();
            lock(&sessions).insert(ThreadId("sess-handoff".into()), live);
            drop(guard);
            end_barrier.wait();
            lock(&sessions).remove(&ThreadId("sess-handoff".into()));
        }
        reader.join().unwrap();

        fx.write_config("[retention]\nsubagent_output_max_days = 7\nsubagent_output_max_mb = 10\n");
        let handoff_coord = coordinator.clone();
        let handoff_sessions = sessions.clone();
        let handoff_path = archived_jsonl.clone();
        let handoff_work = fx.work.clone();
        let empty = HashSet::new();
        let report = sweep_inner(SweepRequest {
            home: &fx.home,
            coordinator: Some(&coordinator),
            explicit_open_sessions: &[],
            explicit_live_archives: &empty,
            now: fx.now,
            max_uncached_files: None,
            cancel: &CancellationToken::new(),
            on_after_scan: Some(Box::new(move || {
                let guard = handoff_coord.begin_open(handoff_path.clone());
                let (tx, _rx) = mpsc::channel(1);
                let (_ready_tx, started) = watch::channel(Some(SessionEpoch(1)));
                lock(&handoff_sessions).insert(
                    ThreadId("sess-handoff".into()),
                    Live::native_for_test(
                        handoff_path,
                        handoff_work,
                        tx,
                        Arc::new(Mutex::new(Projection::default())),
                        started,
                    ),
                );
                drop(guard);
            })),
        })
        .unwrap();
        assert_eq!(report.deleted_files, 1, "{report:?}");
        assert!(!fx.output_dir.join("subagent-orphan03.out").exists());
        assert!(fx.output_dir.join("subagent-handoff1.out").is_file());
    }

    #[tokio::test]
    async fn retention_sweep_protects_soft_archived_session_across_reload_window() {
        let fx = RetentionFixture::new("[retention]\nenabled = false\n");
        fx.write_archive("subagent-reloaded.out", "keep-on-reload", 30);
        fx.write_archive("subagent-orphan04.out", "orphan", 30);
        let entry = serde_json::to_string(&tiechui_session::Entry {
            id: "e1".into(),
            parent_id: None,
            timestamp: 1_700_000_000_000,
            kind: tiechui_session::EntryKind::Custom {
                kind: "subagents".into(),
                data: serde_json::json!({
                    "records": [{
                        "tasks": [{
                            "output_path": fx.output_dir.join("subagent-reloaded.out").display().to_string()
                        }]
                    }]
                }),
            },
        })
        .unwrap();
        let (archived_jsonl, _) = fx.write_session(
            "sessions/work-bucket/old-reload.jsonl",
            "sess-reload",
            &[entry],
            30,
        );
        tiechui_session::update_meta(&archived_jsonl, |m| m.archived_at = Some(1_600_000_000_000))
            .unwrap();
        fs::write(
            fx.home.join("providers.toml"),
            "[local]\nwire = \"openai-completions\"\nbase_url = \"http://127.0.0.1:1/v1\"\napi_key = \"test-key\"\n\n[[local.models]]\nid = \"m\"\ncontext_window = 128000\nmax_output = 4096\n",
        )
        .unwrap();
        fx.write_config("model = \"local/m\"\n[retention]\nenabled = false\n");

        let server = Server::new(fx.home.clone());
        let (thread, _live) = server
            .start(
                super::super::Options::default(),
                super::super::Open::Path(archived_jsonl.clone()),
                SessionEpoch(1),
                None,
                super::super::AttachHolder::Reload(None),
            )
            .await
            .unwrap();
        fx.write_config(
            "model = \"local/m\"\n[retention]\nsubagent_output_max_days = 7\nsubagent_output_max_mb = 10\n",
        );

        // Deterministic reload gap: guard held while session is force-closed before restart.
        let reload_guard = server
            .retention_coordinator
            .begin_open(archived_jsonl.clone());
        server.force_close(&thread).await;
        assert!(lock(&server.sessions).is_empty());
        let gap_report = server.run_retention_sweep().await.unwrap();
        assert_eq!(gap_report.deleted_files, 1, "{gap_report:?}");
        assert!(!fx.output_dir.join("subagent-orphan04.out").exists());
        assert!(
            fx.output_dir.join("subagent-reloaded.out").is_file(),
            "archive referenced by reloading soft-archived session must be preserved during gap"
        );
        let (thread, _live) = server
            .start(
                super::super::Options::default(),
                super::super::Open::Path(archived_jsonl.clone()),
                SessionEpoch(2),
                None,
                super::super::AttachHolder::Reload(None),
            )
            .await
            .unwrap();
        drop(reload_guard);

        // Real Server::reload_inner concurrent with retention sweeps must neither deadlock nor delete.
        fx.write_archive("subagent-orphan05.out", "orphan-during-reload", 30);
        let sweep_server = server.clone();
        let reload_fut = server.reload_inner(&thread, None, super::super::Options::default());
        let sweep_fut = async move {
            for _ in 0..4 {
                let _ = sweep_server.run_retention_sweep().await.unwrap();
                tokio::task::yield_now().await;
            }
        };
        let (reloaded, ()) = tokio::join!(reload_fut, sweep_fut);
        assert!(reloaded.is_ok(), "{:?}", reloaded.err());
        assert!(
            lock(&server.retention_coordinator.opening_sessions).is_empty(),
            "reload guard must release opening_sessions after reload_inner completes"
        );
        assert!(
            fx.output_dir.join("subagent-reloaded.out").is_file(),
            "archive must survive concurrent real reload_inner + retention sweeps"
        );

        server.shutdown_all().await;
    }
}
