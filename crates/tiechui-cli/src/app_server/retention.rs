use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use serde::Deserialize;
use tiechui_module_subagents::{
    ArchiveRetentionPolicy, OUTPUT_SUBDIR, PruneReport, prune_output_archives,
};
use tiechui_protocol::{EventKind, SUBAGENTS_EVENT, SubagentsView, ThreadId};
use tokio_util::sync::CancellationToken;

pub(super) const SWEEP_INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);

const SECONDS_PER_DAY: u64 = 86_400;
const BYTES_PER_MIB: u64 = 1024 * 1024;
const DEFAULT_RECENT_WINDOW_DAYS: u32 = 7;
const MAX_NON_OPEN_SESSIONS: usize = 512;
const MAX_BYTES_PER_SESSION: u64 = 32 * 1024 * 1024;
const MAX_TOTAL_SCAN_BYTES: u64 = 128 * 1024 * 1024;
const OUTPUT_MARKERS: [(&str, &str); 3] = [
    ("state/subagents/output/", "/"),
    ("state\\\\subagents\\\\output\\\\", "\\\\"),
    ("state\\subagents\\output\\", "\\"),
];

#[derive(Deserialize)]
struct SessionHeaderId {
    id: String,
}

struct ScanState {
    scanned_paths: HashSet<PathBuf>,
    protected_parent_ids: HashSet<String>,
    protected_archives: HashSet<OsString>,
    remaining_bytes: u64,
    remaining_files: usize,
}

pub(super) fn collect_live_state(
    sessions: &HashMap<ThreadId, Arc<super::Live>>,
) -> (Vec<PathBuf>, HashSet<OsString>) {
    let mut open_paths = Vec::with_capacity(sessions.len());
    let mut live_archives = HashSet::new();
    for live in sessions.values() {
        open_paths.push(live.path.clone());
        let events = super::lock(&live.projection).snapshot();
        for event in &events {
            collect_event_archive_refs(&event.event, &mut live_archives);
        }
    }
    (open_paths, live_archives)
}

fn collect_event_archive_refs(kind: &EventKind, out: &mut HashSet<OsString>) {
    let EventKind::Extension { name, data } = kind else {
        return;
    };
    if name != SUBAGENTS_EVENT {
        return;
    }
    let Ok(view) = serde_json::from_value::<SubagentsView>(data.clone()) else {
        return;
    };
    for task in view.records.iter().flat_map(|record| &record.tasks) {
        for path in [task.output_path.as_deref(), task.thinking_path.as_deref()]
            .into_iter()
            .flatten()
        {
            extract_archive_refs_from_str(path, out);
        }
    }
}

pub(super) fn sweep(
    home: &Path,
    open_sessions: &[PathBuf],
    live_archives: &HashSet<OsString>,
    cancel: &CancellationToken,
) -> Result<PruneReport, String> {
    sweep_at(
        home,
        open_sessions,
        live_archives,
        SystemTime::now(),
        cancel,
    )
}

pub(super) fn sweep_at(
    home: &Path,
    open_sessions: &[PathBuf],
    live_archives: &HashSet<OsString>,
    now: SystemTime,
    cancel: &CancellationToken,
) -> Result<PruneReport, String> {
    let config = crate::setup::user_config(&home.join("config.toml"))?;
    let policy = ArchiveRetentionPolicy {
        enabled: config.retention.enabled,
        max_days: config.retention.subagent_output_max_days,
        max_mb: config.retention.subagent_output_max_mb,
    };
    if !policy.enabled || (policy.max_days == 0 && policy.max_mb == 0) {
        return Ok(PruneReport::default());
    }
    let output_dir = home.join(OUTPUT_SUBDIR);
    if !needs_prune_scan(&output_dir, policy, now)? {
        return Ok(PruneReport::default());
    }
    let protected =
        collect_protected_archives(home, open_sessions, live_archives, policy, now, cancel);
    if cancel.is_cancelled() {
        return Ok(PruneReport::default());
    }
    prune_output_archives(&output_dir, policy, &protected, now).map_err(|error| error.to_string())
}

fn cutoff_before(now: SystemTime, days: u32) -> Option<SystemTime> {
    (days > 0)
        .then(|| now.checked_sub(Duration::from_secs(u64::from(days) * SECONDS_PER_DAY)))
        .flatten()
}

fn needs_prune_scan(
    dir: &Path,
    policy: ArchiveRetentionPolicy,
    now: SystemTime,
) -> Result<bool, String> {
    if !is_real_dir(dir)? {
        return Ok(false);
    }
    let cutoff = cutoff_before(now, policy.max_days);
    let max_bytes =
        (policy.max_mb > 0).then(|| u64::from(policy.max_mb).saturating_mul(BYTES_PER_MIB));
    let mut total_bytes = 0u64;
    let entries = fs::read_dir(dir).map_err(|error| error.to_string())?;
    for entry in entries.flatten() {
        if entry_triggers_prune(&entry.path(), cutoff, max_bytes, now, &mut total_bytes) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn is_real_dir(dir: &Path) -> Result<bool, String> {
    match fs::symlink_metadata(dir) {
        Ok(meta) => Ok(!meta.file_type().is_symlink() && meta.is_dir()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.to_string()),
    }
}

fn entry_triggers_prune(
    path: &Path,
    cutoff: Option<SystemTime>,
    max_bytes: Option<u64>,
    now: SystemTime,
    total_bytes: &mut u64,
) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        return false;
    }
    if cutoff.is_some_and(|limit| meta.modified().unwrap_or(now) < limit) {
        return true;
    }
    *total_bytes = total_bytes.saturating_add(meta.len());
    max_bytes.is_some_and(|limit| *total_bytes > limit)
}

fn collect_protected_archives(
    home: &Path,
    open_sessions: &[PathBuf],
    live_archives: &HashSet<OsString>,
    policy: ArchiveRetentionPolicy,
    now: SystemTime,
    cancel: &CancellationToken,
) -> HashSet<OsString> {
    let recent_days = if policy.max_days > 0 {
        policy.max_days
    } else {
        DEFAULT_RECENT_WINDOW_DAYS
    };
    let recent_cutoff = cutoff_before(now, recent_days);
    let mut state = ScanState {
        scanned_paths: HashSet::new(),
        protected_parent_ids: HashSet::new(),
        protected_archives: live_archives.clone(),
        remaining_bytes: MAX_TOTAL_SCAN_BYTES,
        remaining_files: MAX_NON_OPEN_SESSIONS,
    };
    scan_open_sessions(open_sessions, cancel, &mut state);
    if cancel.is_cancelled() {
        return state.protected_archives;
    }
    let main_sessions =
        collect_active_main_sessions(home, recent_cutoff, now, cancel, &state.scanned_paths);
    scan_bounded_sessions(&main_sessions, cancel, &mut state);
    if cancel.is_cancelled() {
        return state.protected_archives;
    }
    let child_sessions = collect_active_child_sessions(
        home,
        recent_cutoff,
        now,
        cancel,
        &state.protected_parent_ids,
        &state.scanned_paths,
    );
    scan_bounded_sessions(&child_sessions, cancel, &mut state);
    state.protected_archives
}

impl ScanState {
    fn scan_once(&mut self, path: &Path, limit: u64, cancel: &CancellationToken) -> Option<u64> {
        if !self.scanned_paths.insert(normalized_scan_path(path)) {
            return None;
        }
        let (read_bytes, header_id) =
            scan_session_file(path, limit, cancel, &mut self.protected_archives);
        if let Some(id) = header_id {
            self.protected_parent_ids.insert(id);
        }
        Some(read_bytes)
    }
}

fn scan_open_sessions(
    open_sessions: &[PathBuf],
    cancel: &CancellationToken,
    state: &mut ScanState,
) {
    for path in open_sessions {
        if cancel.is_cancelled() {
            break;
        }
        let _ = state.scan_once(path, MAX_BYTES_PER_SESSION, cancel);
    }
}

fn scan_bounded_sessions(
    candidates: &[(SystemTime, PathBuf)],
    cancel: &CancellationToken,
    state: &mut ScanState,
) {
    for (_, path) in candidates {
        if cancel.is_cancelled() || state.remaining_files == 0 || state.remaining_bytes == 0 {
            break;
        }
        let limit = state.remaining_bytes.min(MAX_BYTES_PER_SESSION);
        if let Some(read_bytes) = state.scan_once(path, limit, cancel) {
            state.remaining_files -= 1;
            state.remaining_bytes = state.remaining_bytes.saturating_sub(read_bytes);
        }
    }
}

fn collect_active_main_sessions(
    home: &Path,
    recent_cutoff: Option<SystemTime>,
    now: SystemTime,
    cancel: &CancellationToken,
    already_scanned: &HashSet<PathBuf>,
) -> Vec<(SystemTime, PathBuf)> {
    let mut candidates = Vec::new();
    for bucket in real_subdirs(&home.join("sessions"), cancel) {
        for (path, mtime) in real_jsonl_files(&bucket, now, cancel) {
            if already_scanned.contains(&normalized_scan_path(&path)) {
                continue;
            }
            if is_active_or_recent_session(&path, mtime, recent_cutoff) {
                candidates.push((mtime, path));
            }
        }
    }
    sort_newest_first(&mut candidates);
    candidates
}

fn collect_active_child_sessions(
    home: &Path,
    recent_cutoff: Option<SystemTime>,
    now: SystemTime,
    cancel: &CancellationToken,
    protected_parents: &HashSet<String>,
    already_scanned: &HashSet<PathBuf>,
) -> Vec<(SystemTime, PathBuf)> {
    let mut candidates = Vec::new();
    for parent_dir in real_subdirs(&home.join("state/subagents/sessions"), cancel) {
        let parent_protected = parent_dir
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|id| protected_parents.contains(id));
        for (path, mtime) in real_jsonl_files(&parent_dir, now, cancel) {
            if already_scanned.contains(&normalized_scan_path(&path)) {
                continue;
            }
            if parent_protected || recent_cutoff.is_none_or(|limit| mtime >= limit) {
                candidates.push((mtime, path));
            }
        }
    }
    sort_newest_first(&mut candidates);
    candidates
}

fn is_active_or_recent_session(
    path: &Path,
    mtime: SystemTime,
    recent_cutoff: Option<SystemTime>,
) -> bool {
    let archived = tiechui_session::meta(path)
        .ok()
        .and_then(|meta| meta.archived_at)
        .is_some();
    !archived || recent_cutoff.is_none_or(|limit| mtime >= limit)
}

fn real_subdirs(root: &Path, cancel: &CancellationToken) -> Vec<PathBuf> {
    if !is_real_dir(root).unwrap_or(false) {
        return Vec::new();
    }
    let Ok(entries) = fs::read_dir(root) else {
        return Vec::new();
    };
    let mut dirs = Vec::new();
    for entry in entries.flatten() {
        if cancel.is_cancelled() {
            break;
        }
        let path = entry.path();
        if fs::symlink_metadata(&path)
            .is_ok_and(|entry_meta| !entry_meta.file_type().is_symlink() && entry_meta.is_dir())
        {
            dirs.push(path);
        }
    }
    dirs
}

fn real_jsonl_files(
    dir: &Path,
    now: SystemTime,
    cancel: &CancellationToken,
) -> Vec<(PathBuf, SystemTime)> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files = Vec::new();
    for entry in entries.flatten() {
        if cancel.is_cancelled() {
            break;
        }
        let path = entry.path();
        if path.extension().is_none_or(|ext| ext != "jsonl") {
            continue;
        }
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_file() {
            continue;
        }
        files.push((path, meta.modified().unwrap_or(now)));
    }
    files
}

fn sort_newest_first(items: &mut [(SystemTime, PathBuf)]) {
    items.sort_by(|left, right| right.0.cmp(&left.0).then_with(|| left.1.cmp(&right.1)));
}

fn normalized_scan_path(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn scan_session_file(
    path: &Path,
    byte_limit: u64,
    cancel: &CancellationToken,
    protected: &mut HashSet<OsString>,
) -> (u64, Option<String>) {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return (0, None);
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        return (0, None);
    }
    let Ok(file) = File::open(path) else {
        return (0, None);
    };
    let mut reader = BufReader::new(file.take(byte_limit));
    let mut buf = Vec::new();
    let mut bytes_read = 0u64;
    let mut header_id = None;
    let mut first_line = true;
    loop {
        if cancel.is_cancelled() {
            break;
        }
        buf.clear();
        let Ok(count) = reader.read_until(b'\n', &mut buf) else {
            break;
        };
        if count == 0 {
            break;
        }
        bytes_read = bytes_read.saturating_add(count as u64);
        if first_line {
            first_line = false;
            header_id = parse_header_id(&buf);
        }
        let line = String::from_utf8_lossy(&buf);
        extract_archive_refs_from_str(&line, protected);
    }
    (bytes_read, header_id)
}

fn parse_header_id(line: &[u8]) -> Option<String> {
    serde_json::from_slice::<SessionHeaderId>(line)
        .ok()
        .map(|header| header.id)
        .filter(|id| !id.is_empty())
}

fn extract_archive_refs_from_str(text: &str, out: &mut HashSet<OsString>) {
    if !text.contains("output") {
        return;
    }
    for (marker, subdir_sep) in OUTPUT_MARKERS {
        let mut rest = text;
        while let Some(pos) = rest.find(marker) {
            rest = &rest[pos + marker.len()..];
            let (name, tail) = split_archive_filename(rest);
            if !tail.starts_with(subdir_sep) && is_valid_archive_filename(name) {
                out.insert(OsString::from(name));
            }
        }
    }
}

fn split_archive_filename(rest: &str) -> (&str, &str) {
    let end = rest
        .find(|c: char| {
            c.is_ascii_whitespace()
                || c.is_ascii_control()
                || matches!(
                    c,
                    '"' | '\'' | '`' | '\\' | '/' | ')' | ']' | '}' | '>' | ',' | ';'
                )
        })
        .unwrap_or(rest.len());
    (&rest[..end], &rest[end..])
}

fn is_valid_archive_filename(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".."
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::fs::{self, File};
    use std::io::Write;
    use tokio::sync::{mpsc, watch};

    use crate::app_server::{Live, Projection, Server, lock};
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
            r#"{"output_path":"/tmp/p/state/subagents/output/active-ref.txt","thinking_path":"/tmp/p/state/subagents/output/.tmpAb12Cd"}"#,
            "\n",
            r#"{"text":"Full output archived at: /tmp/p/state/subagents/output/prose.txt — use read"}"#,
            "\n",
            r#"{"win":"C:\\Users\\a\\.tiechui\\state\\subagents\\output\\win-escaped.txt\nnext"}"#,
            "\n",
            "plain C:\\tiechui\\state\\subagents\\output\\win-plain.txt (retrieve)\n",
            "dir only /tmp/p/state/subagents/output\n",
            "nested /tmp/p/state/subagents/output/sub/ignored.txt\n",
        );
        extract_archive_refs_from_str(sample, &mut found);
        for expected in [
            "active-ref.txt",
            ".tmpAb12Cd",
            "prose.txt",
            "win-escaped.txt",
            "win-plain.txt",
        ] {
            assert!(
                found.contains(&OsString::from(expected)),
                "missing {expected} in {found:?}"
            );
        }
        assert!(!found.contains(&OsString::from("sub")), "{found:?}");
        assert!(!found.contains(&OsString::from("ignored.txt")), "{found:?}");
    }

    #[test]
    fn retention_sweep_protects_active_recent_and_child_session_refs_while_pruning_expired() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("profile");
        let work = root.path().join("work");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&work).unwrap();
        let now = SystemTime::now();

        fs::write(
            home.join("config.toml"),
            "[retention]\nsubagent_output_max_days = 7\nsubagent_output_max_mb = 10\n",
        )
        .unwrap();

        let output_dir = home.join(OUTPUT_SUBDIR);
        for (name, age) in [
            ("expired-unreferenced.txt", 30),
            ("active-ref.txt", 30),
            ("thinking-ref.txt", 30),
            ("child-ref.txt", 30),
            ("recent-archived-ref.txt", 30),
            ("old-archived-ref.txt", 30),
            ("fresh-unreferenced.txt", 1),
        ] {
            write_aged_file(&output_dir.join(name), "payload", now, age);
        }

        let sessions_dir = home.join("sessions/work-bucket");
        let active_jsonl = sessions_dir.join("active.jsonl");
        let active_body = write_session_jsonl(
            &active_jsonl,
            "sess-active",
            &work,
            &[serde_json::json!({
                "id": "e1",
                "kind": "custom",
                "custom_kind": "tiechui.subagents.record",
                "data": {
                    "tasks": [{
                        "output_path": output_dir.join("active-ref.txt"),
                        "thinking_path": output_dir.join("thinking-ref.txt"),
                    }]
                }
            })
            .to_string()],
            now,
            1,
        );

        let child_jsonl = home.join("state/subagents/sessions/sess-active/ag1.jsonl");
        let child_body = write_session_jsonl(
            &child_jsonl,
            "child-1",
            &work,
            &[serde_json::json!({
                "id": "c1",
                "text": format!("read {}", output_dir.join("child-ref.txt").display())
            })
            .to_string()],
            now,
            30,
        );

        let recent_archived_jsonl = sessions_dir.join("recent-archived.jsonl");
        write_session_jsonl(
            &recent_archived_jsonl,
            "sess-recent-arch",
            &work,
            &[format!(
                "{{\"path\":\"{}\"}}",
                output_dir.join("recent-archived-ref.txt").display()
            )],
            now,
            2,
        );
        tiechui_session::update_meta(&recent_archived_jsonl, |m| {
            m.archived_at = Some(1_700_000_000_000)
        })
        .unwrap();

        let old_archived_jsonl = sessions_dir.join("old-archived.jsonl");
        let old_archived_body = write_session_jsonl(
            &old_archived_jsonl,
            "sess-old-arch",
            &work,
            &[format!(
                "{{\"path\":\"{}\"}}",
                output_dir.join("old-archived-ref.txt").display()
            )],
            now,
            30,
        );
        tiechui_session::update_meta(&old_archived_jsonl, |m| {
            m.archived_at = Some(1_600_000_000_000)
        })
        .unwrap();

        let report = sweep_at(&home, &[], &HashSet::new(), now, &CancellationToken::new()).unwrap();
        assert_eq!(report.deleted_files, 2, "{report:?}");
        assert!(!output_dir.join("expired-unreferenced.txt").exists());
        assert!(!output_dir.join("old-archived-ref.txt").exists());
        for kept in [
            "active-ref.txt",
            "thinking-ref.txt",
            "child-ref.txt",
            "recent-archived-ref.txt",
            "fresh-unreferenced.txt",
        ] {
            assert!(output_dir.join(kept).is_file(), "expected {kept} to remain");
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
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("profile");
        let work = root.path().join("work");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&work).unwrap();
        let now = SystemTime::now();

        fs::write(home.join("config.toml"), "[retention]\nenabled = false\n").unwrap();
        let output_dir = home.join(OUTPUT_SUBDIR);
        for name in [
            "expired-orphan.txt",
            "open-disk-ref.txt",
            "live-mem-ref.txt",
        ] {
            write_aged_file(&output_dir.join(name), "data", now, 30);
        }

        let open_jsonl = home.join("sessions/work-bucket/open-archived.jsonl");
        write_session_jsonl(
            &open_jsonl,
            "sess-open",
            &work,
            &[format!(
                "{{\"output_path\":\"{}\"}}",
                output_dir.join("open-disk-ref.txt").display()
            )],
            now,
            30,
        );
        tiechui_session::update_meta(&open_jsonl, |m| m.archived_at = Some(1_600_000_000_000))
            .unwrap();

        let server = Server::new(home.clone());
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
                    background: true,
                    fork: false,
                    started_at: 1,
                    agent: "default".into(),
                    task: "work".into(),
                    state: AgentState::Running,
                    output: String::new(),
                    thinking: String::new(),
                    diagnostic: None,
                    output_path: Some(output_dir.join("live-mem-ref.txt").display().to_string()),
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
            Live::native_for_test(open_jsonl.clone(), work.clone(), tx, projection, started),
        );

        fs::write(
            home.join("config.toml"),
            "[retention]\nsubagent_output_max_days = 7\nsubagent_output_max_mb = 10\n",
        )
        .unwrap();

        let report = server.run_retention_sweep().await.unwrap();
        assert_eq!(report.deleted_files, 1, "{report:?}");
        assert!(!output_dir.join("expired-orphan.txt").exists());
        assert!(output_dir.join("open-disk-ref.txt").is_file());
        assert!(output_dir.join("live-mem-ref.txt").is_file());
        server.shutdown_all().await;
    }

    #[test]
    fn retention_sweep_respects_disabled_policy_and_falls_back_on_invalid_config() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("profile");
        let output_dir = home.join(OUTPUT_SUBDIR);
        let now = SystemTime::now();
        write_aged_file(&output_dir.join("very-old.txt"), "old", now, 45);
        write_aged_file(&output_dir.join("medium-age.txt"), "mid", now, 10);

        fs::write(home.join("config.toml"), "[retention]\nenabled = false\n").unwrap();
        let disabled =
            sweep_at(&home, &[], &HashSet::new(), now, &CancellationToken::new()).unwrap();
        assert_eq!(disabled.deleted_files, 0);
        assert!(output_dir.join("very-old.txt").is_file());

        fs::write(
            home.join("config.toml"),
            "[retention]\nsubagent_output_max_days = 9999\n",
        )
        .unwrap();
        let fallback =
            sweep_at(&home, &[], &HashSet::new(), now, &CancellationToken::new()).unwrap();
        assert_eq!(fallback.deleted_files, 1);
        assert!(!output_dir.join("very-old.txt").exists());
        assert!(output_dir.join("medium-age.txt").is_file());
    }

    #[tokio::test]
    async fn retention_server_startup_runs_initial_sweep_automatically() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("profile");
        let work = root.path().join("work");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&work).unwrap();
        let now = SystemTime::now();

        fs::write(
            home.join("config.toml"),
            "[retention]\nsubagent_output_max_days = 7\nsubagent_output_max_mb = 10\n",
        )
        .unwrap();
        let output_dir = home.join(OUTPUT_SUBDIR);
        write_aged_file(&output_dir.join("expired-old.txt"), "old", now, 30);
        write_aged_file(&output_dir.join("active-ref.txt"), "keep", now, 30);
        write_session_jsonl(
            &home.join("sessions/work-bucket/s1.jsonl"),
            "s1",
            &work,
            &[format!(
                "{{\"output_path\":\"{}\"}}",
                output_dir.join("active-ref.txt").display()
            )],
            now,
            1,
        );

        let server = Server::new(home.clone());
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while output_dir.join("expired-old.txt").exists() && tokio::time::Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        server.shutdown_all().await;

        assert!(!output_dir.join("expired-old.txt").exists());
        assert!(output_dir.join("active-ref.txt").is_file());
    }
}
