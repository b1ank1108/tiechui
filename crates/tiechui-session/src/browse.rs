//! Read-only views for choosing a session, as the resume picker reads them: summaries to
//! list and search, and the current branch as conversation parts. Files are opened
//! without the writer lock and never written.

use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::SystemTime;

use serde::Deserialize;
use serde::de::{self, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde_json::Value;
use tiechui_model::{Content, Role};
use tokio_util::sync::CancellationToken;

use crate::storage::{list_in as list_dir, session_dir_lenient};
use crate::{
    EntryKind, FORMAT_VERSION, Header, Meta, SessionError, SessionList, SessionStore, check_cancel,
};

const SUMMARY_CACHE_LIMIT: usize = 2048;
const SUMMARY_CACHE_MAX_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Summary {
    pub path: PathBuf,
    pub header: Header,
    /// Unix milliseconds of the latest user or assistant message.
    pub modified: u64,
    pub first_message: String,
    /// Every user and assistant text, for search.
    pub text: String,
    pub meta: Meta,
    /// Latest `runtime.switch` target scanned from the session file, if any.
    pub switched_runtime: Option<String>,
}

impl Summary {
    /// Effective current runtime: `.meta.json` override, else latest `runtime.switch`, else header.
    pub fn effective_runtime(&self) -> Option<&str> {
        self.meta
            .runtime
            .as_deref()
            .or(self.switched_runtime.as_deref())
            .or(self.header.runtime.as_deref())
            .filter(|value| !value.is_empty())
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Part {
    User(String),
    Assistant(String),
    /// A tool the assistant called.
    Call {
        name: String,
        arguments: Value,
    },
    /// What a tool returned.
    Output(String),
    /// A compaction's summary of the messages it replaced.
    Compaction(String),
    Notice(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileStamp {
    len: u64,
    modified: Option<SystemTime>,
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    #[cfg(unix)]
    ctime: i64,
    #[cfg(unix)]
    ctime_nsec: i64,
}

impl FileStamp {
    pub fn from_metadata(meta: &fs::Metadata) -> Self {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Self {
                len: meta.len(),
                modified: meta.modified().ok(),
                dev: meta.dev(),
                ino: meta.ino(),
                ctime: meta.ctime(),
                ctime_nsec: meta.ctime_nsec(),
            }
        }
        #[cfg(not(unix))]
        {
            Self {
                len: meta.len(),
                modified: meta.modified().ok(),
            }
        }
    }

    pub fn of_path(path: &Path) -> Option<Self> {
        fs::metadata(path).ok().map(|m| Self::from_metadata(&m))
    }
}

struct CachedSummary {
    header: Header,
    modified: u64,
    first_message: String,
    text: Option<Arc<str>>,
    switched_runtime: Option<String>,
}

struct CachedEntry {
    stamp: FileStamp,
    summary: Option<Arc<CachedSummary>>,
    bytes: usize,
    last_used: u64,
}

#[derive(Default)]
struct SummaryCache {
    clock: u64,
    total_bytes: usize,
    entries: HashMap<PathBuf, CachedEntry>,
}

fn entry_approx_bytes(path: &Path, summary: Option<&CachedSummary>) -> usize {
    let base = path.as_os_str().len() + 96;
    let Some(summary) = summary else {
        return base;
    };
    base + summary.header.id.len()
        + summary.header.cwd.as_os_str().len()
        + summary.header.runtime.as_deref().map_or(0, str::len)
        + summary.header.origin.as_ref().map_or(0, |origin| {
            origin.session_id.len() + origin.bot_id.as_deref().map_or(0, str::len)
        })
        + summary.switched_runtime.as_deref().map_or(0, str::len)
        + summary.first_message.len()
        + summary.text.as_deref().map_or(0, str::len)
}

impl SummaryCache {
    fn get(
        &mut self,
        path: &Path,
        stamp: FileStamp,
        include_text: bool,
    ) -> Option<Option<Arc<CachedSummary>>> {
        let entry = self.entries.get_mut(path)?;
        if entry.stamp != stamp {
            return None;
        }
        if include_text
            && entry
                .summary
                .as_ref()
                .is_some_and(|summary| summary.text.is_none())
        {
            return None;
        }
        self.clock = self.clock.wrapping_add(1);
        entry.last_used = self.clock;
        Some(entry.summary.clone())
    }

    fn insert(&mut self, path: PathBuf, stamp: FileStamp, summary: Option<Arc<CachedSummary>>) {
        self.insert_with_limits(
            path,
            stamp,
            summary,
            SUMMARY_CACHE_LIMIT,
            SUMMARY_CACHE_MAX_BYTES,
        );
    }

    fn insert_with_limits(
        &mut self,
        path: PathBuf,
        stamp: FileStamp,
        summary: Option<Arc<CachedSummary>>,
        max_entries: usize,
        max_bytes: usize,
    ) {
        if let Some(prev) = self.entries.remove(&path) {
            self.total_bytes = self.total_bytes.saturating_sub(prev.bytes);
        }
        let bytes = entry_approx_bytes(&path, summary.as_deref());
        if bytes > max_bytes || max_entries == 0 {
            return;
        }
        self.clock = self.clock.wrapping_add(1);
        let used = self.clock;
        self.total_bytes = self.total_bytes.saturating_add(bytes);
        self.entries.insert(
            path,
            CachedEntry {
                stamp,
                summary,
                bytes,
                last_used: used,
            },
        );
        self.evict_to_limits(max_entries, max_bytes);
    }

    fn evict_to_limits(&mut self, max_entries: usize, max_bytes: usize) {
        while self.entries.len() > max_entries || self.total_bytes > max_bytes {
            let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(key, _)| key.clone())
            else {
                break;
            };
            if let Some(removed) = self.entries.remove(&oldest) {
                self.total_bytes = self.total_bytes.saturating_sub(removed.bytes);
            }
        }
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries.len()
    }

    #[cfg(test)]
    fn total_bytes(&self) -> usize {
        self.total_bytes
    }
}

fn summary_cache() -> &'static Mutex<SummaryCache> {
    static CACHE: OnceLock<Mutex<SummaryCache>> = OnceLock::new();
    CACHE.get_or_init(Default::default)
}

/// Read only the first-line header of a `.jsonl` session file.
pub fn read_header(path: &Path) -> Result<Header, SessionError> {
    let file = File::open(path).map_err(|error| SessionError::new(path, error))?;
    let mut reader = BufReader::new(file);
    let mut line = Vec::new();
    reader
        .read_until(b'\n', &mut line)
        .map_err(|error| SessionError::at_line(path, 1, error))?;
    parse_header_line(path, &line)
}

fn parse_header_line(path: &Path, line: &[u8]) -> Result<Header, SessionError> {
    let header: Header =
        serde_json::from_slice(line).map_err(|error| SessionError::at_line(path, 1, error))?;
    if header.format_version != FORMAT_VERSION || header.id.is_empty() || !header.cwd.is_absolute()
    {
        return Err(SessionError::at_line(
            path,
            1,
            "invalid header or unsupported format_version",
        ));
    }
    Ok(header)
}

/// Sessions with a conversation in `cwd`'s directory or, given none, in every directory.
/// Files that cannot be read are diagnostics; cancellation is an error.
pub fn summaries(
    home: &Path,
    cwd: Option<&Path>,
    cancel: &CancellationToken,
) -> Result<(Vec<Summary>, Vec<SessionError>), SessionError> {
    summaries_opts(home, cwd, cancel, true)
}

/// Like [`summaries`], omitting full transcript `text` concatenation for list-only callers.
pub fn summaries_without_text(
    home: &Path,
    cwd: Option<&Path>,
    cancel: &CancellationToken,
) -> Result<(Vec<Summary>, Vec<SessionError>), SessionError> {
    summaries_opts(home, cwd, cancel, false)
}

/// Summarize one `.jsonl` session file without concatenating full transcript search text.
pub fn summary_without_text(
    path: &Path,
    cancel: &CancellationToken,
) -> Result<Option<Summary>, SessionError> {
    let canonical = path
        .canonicalize()
        .map_err(|error| SessionError::new(path, error))?;
    summary_cached(&canonical, cancel, false)
}

fn summaries_opts(
    home: &Path,
    cwd: Option<&Path>,
    cancel: &CancellationToken,
    include_text: bool,
) -> Result<(Vec<Summary>, Vec<SessionError>), SessionError> {
    match cwd {
        Some(cwd) => summarize_dirs(
            home,
            &[crate::session_dir(home, cwd)?],
            cancel,
            include_text,
        ),
        None => {
            let dirs = all_session_dirs(home, cancel)?;
            summarize_dirs(home, &dirs, cancel, include_text)
        }
    }
}

/// Sessions with a conversation across multiple working directories.
/// The first directory must exist; secondary directories (such as removed worktrees) are
/// resolved best-effort and deduplicated by canonical session directory.
pub fn summaries_in(
    home: &Path,
    cwds: &[PathBuf],
    cancel: &CancellationToken,
) -> Result<(Vec<Summary>, Vec<SessionError>), SessionError> {
    summaries_in_opts(home, cwds, cancel, true)
}

/// Like [`summaries_in`], omitting full transcript `text` concatenation for list-only callers.
pub fn summaries_in_without_text(
    home: &Path,
    cwds: &[PathBuf],
    cancel: &CancellationToken,
) -> Result<(Vec<Summary>, Vec<SessionError>), SessionError> {
    summaries_in_opts(home, cwds, cancel, false)
}

pub(crate) fn session_dirs_in(home: &Path, cwds: &[PathBuf]) -> Result<Vec<PathBuf>, SessionError> {
    let Some((first, rest)) = cwds.split_first() else {
        return Ok(Vec::new());
    };
    let mut dirs = BTreeSet::new();
    dirs.insert(crate::session_dir(home, first)?);
    for extra in rest {
        dirs.insert(session_dir_lenient(home, extra));
    }
    Ok(dirs.into_iter().collect())
}

/// Read only the first-line headers across multiple working directories.
/// The first directory must exist; secondary directories (such as removed worktrees) are
/// resolved best-effort and deduplicated by canonical session directory.
pub fn list_in(
    home: &Path,
    cwds: &[PathBuf],
    cancel: &CancellationToken,
) -> Result<SessionList, SessionError> {
    let dirs = session_dirs_in(home, cwds)?;
    let mut result = SessionList::default();
    for dir in dirs {
        let part = list_dir(&dir, cancel)?;
        result.sessions.extend(part.sessions);
        result.diagnostics.extend(part.diagnostics);
    }
    result
        .sessions
        .sort_by(|left, right| left.path.cmp(&right.path));
    result
        .diagnostics
        .sort_by(|left, right| left.path.cmp(&right.path));
    Ok(result)
}

fn summaries_in_opts(
    home: &Path,
    cwds: &[PathBuf],
    cancel: &CancellationToken,
    include_text: bool,
) -> Result<(Vec<Summary>, Vec<SessionError>), SessionError> {
    let dirs = session_dirs_in(home, cwds)?;
    if dirs.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }
    summarize_dirs(home, &dirs, cancel, include_text)
}

fn read_dir_or_none(path: &Path) -> Result<Option<fs::ReadDir>, SessionError> {
    match fs::read_dir(path) {
        Ok(entries) => Ok(Some(entries)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(SessionError::new(path, error)),
    }
}

fn all_session_dirs(home: &Path, cancel: &CancellationToken) -> Result<Vec<PathBuf>, SessionError> {
    let root = home.join("sessions");
    check_cancel(&root, cancel)?;
    let Some(entries) = read_dir_or_none(&root)? else {
        return Ok(Vec::new());
    };
    let mut dirs = Vec::new();
    for entry in entries {
        check_cancel(&root, cancel)?;
        let entry = entry.map_err(|error| SessionError::new(&root, error))?;
        let is_dir = entry
            .file_type()
            .map_err(|error| SessionError::new(&root, error))?
            .is_dir();
        if is_dir {
            dirs.push(entry.path());
        }
    }
    dirs.sort();
    Ok(dirs)
}

fn summarize_dirs(
    home: &Path,
    dirs: &[PathBuf],
    cancel: &CancellationToken,
    include_text: bool,
) -> Result<(Vec<Summary>, Vec<SessionError>), SessionError> {
    let mut candidates = Vec::new();
    let mut diagnostics = Vec::new();
    for dir in dirs {
        collect_dir_files(dir, cancel, &mut candidates, &mut diagnostics)?;
    }
    candidates.sort_by(|left, right| left.0.cmp(&right.0));
    let mut summaries = Vec::with_capacity(candidates.len());
    for (raw_path, canonical_path) in candidates {
        check_cancel(&raw_path, cancel)?;
        match summary_cached(&canonical_path, cancel, include_text) {
            Ok(Some(summary)) => summaries.push(summary),
            Ok(None) => {}
            Err(error) => diagnostics.push(error),
        }
    }
    diagnostics.sort_by(|left, right| left.path.cmp(&right.path));
    check_cancel(home, cancel)?;
    Ok((summaries, diagnostics))
}

fn collect_jsonl_entry(
    directory: &Path,
    canonical_dir: &Path,
    entry: std::io::Result<fs::DirEntry>,
    candidates: &mut Vec<(PathBuf, PathBuf)>,
    diagnostics: &mut Vec<SessionError>,
) {
    let entry = match entry {
        Ok(entry) => entry,
        Err(error) => {
            diagnostics.push(SessionError::new(directory, error));
            return;
        }
    };
    let path = entry.path();
    if path.extension().is_none_or(|ext| ext != "jsonl") {
        return;
    }
    match entry.file_type() {
        Ok(ft) if ft.is_file() => candidates.push((path, canonical_dir.join(entry.file_name()))),
        Ok(_) => {}
        Err(error) => diagnostics.push(SessionError::new(&path, error)),
    }
}

pub(crate) fn collect_dir_files(
    directory: &Path,
    cancel: &CancellationToken,
    candidates: &mut Vec<(PathBuf, PathBuf)>,
    diagnostics: &mut Vec<SessionError>,
) -> Result<(), SessionError> {
    check_cancel(directory, cancel)?;
    let Some(files) = read_dir_or_none(directory)? else {
        return Ok(());
    };
    let canonical_dir = directory
        .canonicalize()
        .map_err(|error| SessionError::new(directory, error))?;
    for entry in files {
        check_cancel(directory, cancel)?;
        collect_jsonl_entry(directory, &canonical_dir, entry, candidates, diagnostics);
    }
    Ok(())
}

fn summary_cached(
    canonical_path: &Path,
    cancel: &CancellationToken,
    include_text: bool,
) -> Result<Option<Summary>, SessionError> {
    let metadata =
        fs::metadata(canonical_path).map_err(|error| SessionError::new(canonical_path, error))?;
    let stamp = FileStamp::from_metadata(&metadata);
    let cached = {
        let mut guard = summary_cache().lock().unwrap_or_else(|e| e.into_inner());
        guard.get(canonical_path, stamp, include_text)
    };
    let entry = match cached {
        Some(entry) => entry,
        None => {
            let (scanned, final_stamp) = scan_summary_file(canonical_path, cancel, include_text)?;
            let scanned = scanned.map(Arc::new);
            if final_stamp == Some(stamp) {
                let mut guard = summary_cache().lock().unwrap_or_else(|e| e.into_inner());
                guard.insert(canonical_path.to_owned(), stamp, scanned.clone());
            }
            scanned
        }
    };
    let Some(cached) = entry else {
        return Ok(None);
    };
    let text = if include_text {
        cached.text.as_deref().unwrap_or_default().to_owned()
    } else {
        String::new()
    };
    Ok(Some(Summary {
        path: canonical_path.to_owned(),
        header: cached.header.clone(),
        modified: cached.modified,
        first_message: cached.first_message.clone(),
        text,
        meta: crate::meta(canonical_path)?,
        switched_runtime: cached.switched_runtime.clone(),
    }))
}

#[derive(Deserialize)]
struct RoleOnly {
    role: Role,
}

struct TextParts(Vec<String>);

impl<'de> Deserialize<'de> for TextParts {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct SeqVisitor;
        impl<'de> Visitor<'de> for SeqVisitor {
            type Value = Vec<String>;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a content array")
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut parts = Vec::new();
                while let Some(part) = seq.next_element::<ContentTextPart>()? {
                    if let Some(text) = part.0 {
                        parts.push(text);
                    }
                }
                Ok(parts)
            }
        }
        deserializer.deserialize_seq(SeqVisitor).map(TextParts)
    }
}

struct ContentTextPart(Option<String>);

fn read_content_text_field<'de, A: MapAccess<'de>>(
    key: &str,
    map: &mut A,
    is_text: &mut Option<bool>,
    text: &mut Option<String>,
) -> Result<(), A::Error> {
    match key {
        "kind" => {
            let kind: Cow<'de, str> = map.next_value()?;
            *is_text = Some(kind == "text");
        }
        "text" if *is_text != Some(false) => {
            *text = Some(map.next_value::<String>()?);
        }
        _ => {
            let _ = map.next_value::<IgnoredAny>()?;
        }
    }
    Ok(())
}

impl<'de> Deserialize<'de> for ContentTextPart {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct PartVisitor;
        impl<'de> Visitor<'de> for PartVisitor {
            type Value = ContentTextPart;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a content item")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut is_text: Option<bool> = None;
                let mut text: Option<String> = None;
                while let Some(key) = map.next_key::<Cow<'de, str>>()? {
                    read_content_text_field(key.as_ref(), &mut map, &mut is_text, &mut text)?;
                }
                Ok(ContentTextPart(
                    (is_text == Some(true)).then_some(text).flatten(),
                ))
            }
        }
        deserializer.deserialize_map(PartVisitor)
    }
}

struct ScanMessage {
    role: Role,
    texts: Vec<String>,
}

fn read_scan_message_field<'de, A: MapAccess<'de>>(
    key: &str,
    map: &mut A,
    role: &mut Option<Role>,
    texts: &mut Option<Vec<String>>,
) -> Result<(), A::Error> {
    match key {
        "role" => *role = Some(map.next_value()?),
        "content" if matches!(*role, Some(Role::Tool | Role::System)) => {
            let _ = map.next_value::<IgnoredAny>()?;
        }
        "content" => *texts = Some(map.next_value::<TextParts>()?.0),
        _ => {
            let _ = map.next_value::<IgnoredAny>()?;
        }
    }
    Ok(())
}

impl<'de> Deserialize<'de> for ScanMessage {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct MsgVisitor;
        impl<'de> Visitor<'de> for MsgVisitor {
            type Value = ScanMessage;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a message object")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut role: Option<Role> = None;
                let mut texts: Option<Vec<String>> = None;
                while let Some(key) = map.next_key::<Cow<'de, str>>()? {
                    read_scan_message_field(key.as_ref(), &mut map, &mut role, &mut texts)?;
                }
                let role = role.ok_or_else(|| de::Error::missing_field("role"))?;
                let texts = if matches!(role, Role::User | Role::Assistant) {
                    texts.unwrap_or_default()
                } else {
                    Vec::new()
                };
                Ok(ScanMessage { role, texts })
            }
        }
        deserializer.deserialize_map(MsgVisitor)
    }
}

struct SwitchTargetOnly(Option<String>);

impl<'de> Deserialize<'de> for SwitchTargetOnly {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct TargetVisitor;
        impl<'de> Visitor<'de> for TargetVisitor {
            type Value = SwitchTargetOnly;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("any JSON value")
            }
            fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
                Ok(SwitchTargetOnly(None))
            }
            fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
                Ok(SwitchTargetOnly(None))
            }
            fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
                Ok(SwitchTargetOnly(None))
            }
            fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
                Ok(SwitchTargetOnly(None))
            }
            fn visit_str<E>(self, _: &str) -> Result<Self::Value, E> {
                Ok(SwitchTargetOnly(None))
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(SwitchTargetOnly(None))
            }
            fn visit_none<E>(self) -> Result<Self::Value, E> {
                Ok(SwitchTargetOnly(None))
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(SwitchTargetOnly(None))
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut to = None;
                while let Some(key) = map.next_key::<Cow<'de, str>>()? {
                    if key == "to" {
                        to = map.next_value::<Option<String>>()?;
                    } else {
                        let _ = map.next_value::<IgnoredAny>()?;
                    }
                }
                Ok(SwitchTargetOnly(to))
            }
        }
        deserializer.deserialize_any(TargetVisitor)
    }
}

#[derive(Deserialize)]
struct ScanLine {
    id: String,
    #[serde(default)]
    parent_id: Option<String>,
    timestamp: u64,
    kind: String,
    #[serde(default)]
    custom_kind: Option<String>,
    #[serde(default)]
    data: Option<SwitchTargetOnly>,
    #[serde(default)]
    message: Option<ScanMessage>,
    #[serde(default)]
    model: Option<IgnoredAny>,
    #[serde(default)]
    system_message: Option<RoleOnly>,
}

struct SummaryAccumulator {
    include_text: bool,
    modified: Option<u64>,
    first_message: Option<String>,
    text: String,
    switched_runtime: Option<String>,
    seen_ids: HashSet<String>,
}

impl SummaryAccumulator {
    fn new(include_text: bool) -> Self {
        Self {
            include_text,
            modified: None,
            first_message: None,
            text: String::new(),
            switched_runtime: None,
            seen_ids: HashSet::new(),
        }
    }

    fn append_text(&mut self, parts: &[String]) {
        if !self.include_text {
            return;
        }
        let joined = parts.join(" ");
        if joined.is_empty() {
            return;
        }
        if !self.text.is_empty() {
            self.text.push(' ');
        }
        self.text.push_str(&joined);
    }

    fn apply(&mut self, header_id: &str, entry: ScanLine) -> Result<(), &'static str> {
        validate_scan_line(header_id, &self.seen_ids, &entry)?;
        self.seen_ids.insert(entry.id);
        if entry.kind == "custom"
            && entry.custom_kind.as_deref() == Some(crate::RUNTIME_SWITCH_ENTRY)
        {
            if let Some(to) = entry
                .data
                .and_then(|d| d.0)
                .filter(|value| !value.is_empty())
            {
                self.switched_runtime = Some(to);
            }
            return Ok(());
        }
        if entry.kind != "message" {
            return Ok(());
        }
        let message = entry.message.ok_or("message entry missing message")?;
        self.apply_message(entry.timestamp, &message);
        Ok(())
    }

    fn apply_message(&mut self, timestamp: u64, message: &ScanMessage) {
        if !matches!(message.role, Role::User | Role::Assistant) {
            return;
        }
        self.modified = self.modified.max(Some(timestamp));
        if message.texts.iter().all(String::is_empty) {
            return;
        }
        if message.role == Role::User && self.first_message.is_none() {
            self.first_message = first_message_from_parts(&message.texts);
        }
        self.append_text(&message.texts);
    }
}

fn validate_entry_ids(
    header_id: &str,
    seen_ids: &HashSet<String>,
    entry: &ScanLine,
) -> Result<(), &'static str> {
    if entry.id.is_empty() || entry.id == header_id || seen_ids.contains(&entry.id) {
        return Err("empty or duplicate entry ID");
    }
    if entry
        .parent_id
        .as_deref()
        .is_some_and(|parent| !seen_ids.contains(parent))
    {
        return Err("parent must name an earlier entry");
    }
    Ok(())
}

fn validate_scan_line(
    header_id: &str,
    seen_ids: &HashSet<String>,
    entry: &ScanLine,
) -> Result<(), &'static str> {
    validate_entry_ids(header_id, seen_ids, entry)?;
    if entry.kind == "message"
        && entry
            .message
            .as_ref()
            .is_some_and(|msg| msg.role == Role::Assistant && entry.model.is_none())
    {
        return Err("assistant message requires an originating model");
    }
    if entry.kind == "compaction"
        && entry
            .system_message
            .as_ref()
            .is_some_and(|msg| msg.role != Role::System)
    {
        return Err("compaction checkpoint must be a system message");
    }
    Ok(())
}

fn parse_scan_line(
    path: &Path,
    number: usize,
    line: &[u8],
) -> Result<Option<ScanLine>, SessionError> {
    match serde_json::from_slice::<ScanLine>(line) {
        Ok(entry) => Ok(Some(entry)),
        Err(_) if !line.ends_with(b"\n") => Ok(None),
        Err(error) => Err(SessionError::at_line(path, number, error)),
    }
}

fn scan_summary_entries(
    path: &Path,
    header_id: &str,
    reader: &mut BufReader<&File>,
    cancel: &CancellationToken,
    include_text: bool,
) -> Result<SummaryAccumulator, SessionError> {
    let mut acc = SummaryAccumulator::new(include_text);
    let mut line = Vec::new();
    let mut number = 1usize;
    loop {
        check_cancel(path, cancel)?;
        line.clear();
        let count = reader
            .read_until(b'\n', &mut line)
            .map_err(|error| SessionError::new(path, error))?;
        if count == 0 {
            break;
        }
        number += 1;
        let Some(entry) = parse_scan_line(path, number, &line)? else {
            break;
        };
        acc.apply(header_id, entry)
            .map_err(|message| SessionError::at_line(path, number, message))?;
    }
    Ok(acc)
}

fn scan_summary_file(
    path: &Path,
    cancel: &CancellationToken,
    include_text: bool,
) -> Result<(Option<CachedSummary>, Option<FileStamp>), SessionError> {
    check_cancel(path, cancel)?;
    let file = File::open(path).map_err(|error| SessionError::new(path, error))?;
    let mut reader = BufReader::with_capacity(64 * 1024, &file);
    let mut line = Vec::new();
    reader
        .read_until(b'\n', &mut line)
        .map_err(|error| SessionError::new(path, error))?;
    let header = parse_header_line(path, &line)?;
    let acc = scan_summary_entries(path, &header.id, &mut reader, cancel, include_text)?;
    let final_stamp = file.metadata().ok().map(|m| FileStamp::from_metadata(&m));
    let summary = acc.modified.map(|modified| CachedSummary {
        header,
        modified,
        first_message: acc.first_message.unwrap_or_default(),
        text: include_text.then(|| Arc::<str>::from(acc.text)),
        switched_runtime: acc.switched_runtime,
    });
    Ok((summary, final_stamp))
}

fn valid_pasted_tag(tag: &str) -> bool {
    match tag.strip_prefix("pasted-text") {
        Some("") => true,
        Some(rest) => rest
            .strip_prefix('-')
            .is_some_and(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())),
        None => false,
    }
}

/// The first pasted attachment's contents and the text after its separator.
pub fn parse_leading_pasted_envelope(input: &str) -> Option<(&str, &str)> {
    let after_lt = input.strip_prefix('<')?;
    let (tag, after_tag) = after_lt.split_once(" label=\"")?;
    if !valid_pasted_tag(tag) {
        return None;
    }
    let (label, after_open) = after_tag.split_once("\">\n")?;
    if label.contains('"') {
        return None;
    }
    let close = format!("\n</{tag}>");
    let end = after_open.find(&close)?;
    let inner = &after_open[..end];
    let after_close = &after_open[end + close.len()..];
    let rest = if after_close.is_empty() {
        ""
    } else {
        after_close.strip_prefix("\n\n")?
    };
    Some((inner, rest))
}

/// Drops leading `<pasted-text...>` envelopes, returning the remaining body text.
pub fn strip_leading_pasted_attachments(text: &str) -> &str {
    let mut rest = text;
    while let Some((_, next)) = parse_leading_pasted_envelope(rest) {
        rest = next;
    }
    rest
}

/// Strip leading `<pasted-text(-\d+)? label="...">...</pasted-text...>` envelopes when
/// computing summaries and title inputs, preferring body text or inner text without XML tags.
pub fn strip_pasted_text_envelopes(raw: &str) -> String {
    if !raw.starts_with("<pasted-text") {
        return raw.to_owned();
    }
    let mut rest = raw;
    let mut inners = Vec::new();
    while let Some((inner, next)) = parse_leading_pasted_envelope(rest) {
        inners.push(inner);
        rest = next;
    }
    if inners.is_empty() {
        return raw.to_owned();
    }
    let body = rest.trim();
    if !body.is_empty() {
        return body.to_owned();
    }
    inners
        .into_iter()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn first_message_from_parts(parts: &[String]) -> Option<String> {
    let candidate = if parts
        .first()
        .is_some_and(|first| first.starts_with("<pasted-text"))
    {
        strip_pasted_text_envelopes(&parts.join("\n\n"))
    } else {
        parts.join(" ")
    };
    (!candidate.is_empty()).then_some(candidate)
}

/// The current branch from the root, including messages a compaction replaced and the
/// compaction's summary. Thinking and provider data are not conversation.
pub fn preview(path: &Path, cancel: &CancellationToken) -> Result<Vec<Part>, SessionError> {
    let store = SessionStore::open_read_only(path, cancel)?;
    let leaf = store.current_leaf().unwrap_or(&store.header().id);
    let mut parts = Vec::new();
    for entry in store.path_to_root(leaf)? {
        append_preview_entry(&mut parts, &entry.kind);
    }
    Ok(parts)
}

fn append_preview_entry(parts: &mut Vec<Part>, kind: &EntryKind) {
    match kind {
        EntryKind::Message { message, .. } => append_message_preview(parts, message),
        EntryKind::Compaction { summary, .. } if !summary.is_empty() => {
            parts.push(Part::Compaction(summary.clone()));
        }
        EntryKind::CustomMessage {
            hidden: false,
            text,
            ..
        } if !text.is_empty() => parts.push(Part::Notice(text.clone())),
        _ => {}
    }
}

fn append_message_preview(parts: &mut Vec<Part>, message: &tiechui_model::Message) {
    let part = match message.role {
        Role::System => return,
        Role::User => Part::User,
        Role::Assistant => Part::Assistant,
        Role::Tool => Part::Output,
    };
    let text = contents(&message.content);
    if !text.is_empty() {
        parts.push(part(text));
    }
    parts.extend(message.content.iter().filter_map(|content| match content {
        Content::ToolCall(call) => Some(Part::Call {
            name: call.name.clone(),
            arguments: call.arguments.clone(),
        }),
        _ => None,
    }));
}

fn contents(parts: &[Content]) -> String {
    parts
        .iter()
        .filter_map(|content| match content {
            Content::Text { text, .. } => Some(text.clone()),
            Content::Image { mime_type, .. } => Some(format!("[image: {mime_type}; data omitted]")),
            Content::ToolResult(result) => {
                Some(contents(&result.content)).filter(|text| !text.is_empty())
            }
            Content::ToolCall(_) | Content::Thinking { .. } => None,
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use tiechui_model::Message;

    fn sample_summary(id: &str, body_len: usize) -> Arc<CachedSummary> {
        Arc::new(CachedSummary {
            header: Header {
                format_version: FORMAT_VERSION,
                id: id.into(),
                created_at: 1,
                cwd: PathBuf::from("/tmp/work"),
                parent_session: None,
                runtime: None,
                inline_visuals: false,
                origin: None,
            },
            modified: 2,
            first_message: "hello".into(),
            text: Some(Arc::<str>::from("x".repeat(body_len))),
            switched_runtime: None,
        })
    }

    #[test]
    fn summary_cache_shares_arc_on_hit_enforces_byte_budget_and_upgrades_text() {
        let dir = tempfile::tempdir().unwrap();
        let meta = fs::metadata(dir.path()).unwrap();
        let stamp = FileStamp::from_metadata(&meta);
        let mut cache = SummaryCache::default();

        let p1 = PathBuf::from("/tmp/s1.jsonl");
        let p2 = PathBuf::from("/tmp/s2.jsonl");
        let s1 = sample_summary("s1", 400);
        let s2 = sample_summary("s2", 400);
        cache.insert_with_limits(p1.clone(), stamp, Some(s1.clone()), 16, 1000);
        let hit = cache.get(&p1, stamp, true).unwrap().unwrap();
        assert!(Arc::ptr_eq(&s1, &hit));

        cache.insert_with_limits(p2.clone(), stamp, Some(s2), 16, 1000);
        assert_eq!(cache.len(), 1);
        assert!(cache.total_bytes() <= 1000);
        assert!(cache.get(&p1, stamp, true).is_none());
        assert!(cache.get(&p2, stamp, true).is_some());

        let cancel = CancellationToken::new();
        let home = dir.path().join("home");
        let work = dir.path().join("work");
        fs::create_dir_all(&work).unwrap();
        let mut store = SessionStore::create(&home, &work, &cancel).unwrap();
        store
            .append(
                EntryKind::Message {
                    message: Message {
                        role: Role::User,
                        content: vec![Content::Text {
                            text: "opening question".into(),
                            opaque: None,
                        }],
                        opaque: None,
                    },
                    usage: None,
                    model: None,
                    stop_reason: None,
                    reasoning: None,
                    details: None,
                },
                &cancel,
            )
            .unwrap();
        let cwds = vec![work];
        let (meta_only, diags) = summaries_in_without_text(&home, &cwds, &cancel).unwrap();
        assert!(diags.is_empty());
        assert_eq!(meta_only[0].first_message, "opening question");
        assert!(meta_only[0].text.is_empty());

        let (full, diags) = summaries_in(&home, &cwds, &cancel).unwrap();
        assert!(diags.is_empty());
        assert_eq!(full[0].text, "opening question");
    }

    #[test]
    fn session_search_strips_leading_pasted_attachments_only() {
        let with_body = "<pasted-text label=\"粘贴文本 #1\">\nsecret\n</pasted-text>\n\nreal body";
        assert_eq!(strip_leading_pasted_attachments(with_body), "real body");
        let only_paste = "<pasted-text-2 label=\"#1\">\nsecret </pasted-text>\n</pasted-text-2>";
        assert_eq!(strip_leading_pasted_attachments(only_paste), "");
        let inline = "keep <pasted-text label=\"x\">\nsecret\n</pasted-text>";
        assert_eq!(strip_leading_pasted_attachments(inline), inline);
    }
}
