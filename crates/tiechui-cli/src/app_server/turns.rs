//! `turn/*` and `session/rewind`: tracked file changes, single-turn patch undo, rewind preflight,
//! and conversation-first session rewind.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::SystemTime;

use serde::Deserialize;
use serde::de::{self, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde_json::Value;
use tiechui_model::Role;
#[cfg(feature = "workspace")]
use tiechui_module_rewind::store::SnapshotRecord;
use tiechui_module_rewind::store::{Store, Turn, Version};
use tiechui_module_rewind::{CONTROL_CHECKPOINT, storage};
use tiechui_protocol::BranchEntry;
#[cfg(feature = "workspace")]
use tiechui_protocol::ThreadId;
use tiechui_protocol::app::*;
use tiechui_session::{Entry, EntryKind, SessionStore};
use tokio_util::sync::CancellationToken;

use super::{starts_turn, user_entry};

const TURN_INDEX_CACHE_LIMIT: usize = 128;
const NATIVE_CHANGES_CACHE_LIMIT: usize = 32;

#[cfg(feature = "workspace")]
pub(super) type LiveSessionList = Vec<tiechui_workspace::LiveSessionCwd>;
#[cfg(not(feature = "workspace"))]
pub(super) type LiveSessionList = Vec<()>;

pub(super) fn handles(method: &str) -> bool {
    matches!(
        method,
        "turn/changes"
            | "turns/changes"
            | "turn/check"
            | "turn/undo"
            | "turn/rewind"
            | "turn/rewind_check"
    )
}

pub(super) fn waits_for_end_snapshot(method: &str) -> bool {
    matches!(
        method,
        "turn/changes" | "turns/changes" | "turn/check" | "turn/undo"
    )
}

/// The session's rewind storage, if it has any.
pub(super) fn storage_of(
    home: &Path,
    session: &Path,
    cancel: &CancellationToken,
) -> Option<PathBuf> {
    if cancel.is_cancelled() {
        return None;
    }
    let header = tiechui_session::read_header(session).ok()?;
    let store = Store::new(&home.join("state/rewind"), &header.cwd, &header.id).ok()?;
    store.directory.exists().then_some(store.directory)
}

#[cfg(feature = "workspace")]
pub(super) fn session_identity(
    session: &Path,
    cancel: &CancellationToken,
) -> Option<(String, PathBuf)> {
    if cancel.is_cancelled() {
        return None;
    }
    let header = tiechui_session::read_header(session).ok()?;
    Some((header.id, header.cwd))
}

pub(super) fn inherit_fork_rewind(
    home: &Path,
    fork: &SessionStore,
    cancel: &CancellationToken,
) -> Result<(), String> {
    let header = fork.header();
    let branch = fork
        .path_to_root(fork.current_leaf().unwrap_or(&header.id))
        .map_err(|e| e.to_string())?;
    let entries = branch_entries(&branch);
    storage(
        &home.join("state/rewind"),
        &header.cwd,
        &header.id,
        header.parent_session.as_deref(),
        &entries,
        cancel,
    )
    .map(|_| ())
    .map_err(|e| e.0)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileStamp {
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
    fn from_metadata(meta: &fs::Metadata) -> Self {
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

    fn of_path(path: &Path) -> Option<Self> {
        fs::metadata(path).ok().map(|m| Self::from_metadata(&m))
    }
}

struct IndexedTurn {
    user_entry_id: String,
    branch_target: String,
    anchor_start: usize,
    anchor_end: usize,
    turn_commands: Vec<String>,
}

struct SessionTurnIndex {
    stamp: FileStamp,
    session_id: String,
    cwd: PathBuf,
    parent_session: Option<PathBuf>,
    external: bool,
    all_anchors: Vec<String>,
    turns: Vec<IndexedTurn>,
    turn_by_id: HashMap<String, usize>,
}

impl SessionTurnIndex {
    fn resolve_turn_index(&self, item: &str) -> Option<usize> {
        self.turn_by_id.get(item).copied().or_else(|| {
            item.rsplit_once('-')
                .and_then(|(id, _)| self.turn_by_id.get(id).copied())
        })
    }

    fn own_anchors(&self, turn: &IndexedTurn) -> &[String] {
        &self.all_anchors[turn.anchor_start..turn.anchor_end]
    }

    fn later_anchors(&self, turn: &IndexedTurn) -> &[String] {
        &self.all_anchors[turn.anchor_end..]
    }

    fn rewind_commands(&self, turn_idx: usize) -> Vec<String> {
        self.turns[turn_idx..]
            .iter()
            .flat_map(|turn| turn.turn_commands.iter().cloned())
            .collect()
    }
}

struct NativeChangesCache {
    session_stamp: FileStamp,
    manifest_stamp: Option<FileStamp>,
    entries: HashMap<String, TurnChanges>,
    last_used: u64,
}

#[derive(Default)]
struct TurnCache {
    clock: u64,
    sessions: HashMap<PathBuf, (u64, Arc<SessionTurnIndex>)>,
    native_changes: HashMap<PathBuf, NativeChangesCache>,
}

impl TurnCache {
    fn next_tick(&mut self) -> u64 {
        self.clock = self.clock.wrapping_add(1);
        self.clock
    }

    fn get_index(&mut self, path: &Path, stamp: FileStamp) -> Option<Arc<SessionTurnIndex>> {
        let tick = self.next_tick();
        let (last_used, index) = self.sessions.get_mut(path)?;
        if index.stamp != stamp {
            return None;
        }
        *last_used = tick;
        Some(Arc::clone(index))
    }

    fn put_index(&mut self, path: PathBuf, index: Arc<SessionTurnIndex>) {
        let tick = self.next_tick();
        self.sessions.insert(path, (tick, index));
        if self.sessions.len() > TURN_INDEX_CACHE_LIMIT
            && let Some(oldest) = self
                .sessions
                .iter()
                .min_by_key(|(_, (used, _))| *used)
                .map(|(k, _)| k.clone())
        {
            self.sessions.remove(&oldest);
        }
    }

    fn get_changes(
        &mut self,
        path: &Path,
        session_stamp: FileStamp,
        manifest_stamp: Option<FileStamp>,
        user_entry_id: &str,
    ) -> Option<TurnChanges> {
        let tick = self.next_tick();
        let cache = self.native_changes.get_mut(path)?;
        if cache.session_stamp != session_stamp || cache.manifest_stamp != manifest_stamp {
            return None;
        }
        cache.last_used = tick;
        cache.entries.get(user_entry_id).cloned()
    }

    fn put_changes(
        &mut self,
        path: PathBuf,
        session_stamp: FileStamp,
        manifest_stamp: Option<FileStamp>,
        user_entry_id: String,
        value: TurnChanges,
    ) {
        let tick = self.next_tick();
        let entry = self
            .native_changes
            .entry(path)
            .or_insert_with(|| NativeChangesCache {
                session_stamp,
                manifest_stamp,
                entries: HashMap::new(),
                last_used: tick,
            });
        if entry.session_stamp != session_stamp || entry.manifest_stamp != manifest_stamp {
            entry.session_stamp = session_stamp;
            entry.manifest_stamp = manifest_stamp;
            entry.entries.clear();
        }
        entry.last_used = tick;
        entry.entries.insert(user_entry_id, value);
        if self.native_changes.len() > NATIVE_CHANGES_CACHE_LIMIT
            && let Some(oldest) = self
                .native_changes
                .iter()
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(k, _)| k.clone())
        {
            self.native_changes.remove(&oldest);
        }
    }
}

fn turn_cache() -> &'static Mutex<TurnCache> {
    static CACHE: OnceLock<Mutex<TurnCache>> = OnceLock::new();
    CACHE.get_or_init(Default::default)
}

#[derive(Deserialize)]
struct SteerDetails {
    #[serde(rename = "runtime.steer", default)]
    steer: Option<bool>,
}

struct BashCallPart(Option<String>);

#[derive(Default)]
struct BashCallFields {
    is_call: Option<bool>,
    is_bash: Option<bool>,
    command: Option<String>,
}

fn extract_bash_command(value: &Value) -> Option<String> {
    value.get("command")?.as_str().map(str::to_owned)
}

impl BashCallFields {
    fn can_read_arguments(&self) -> bool {
        self.is_call != Some(false) && self.is_bash != Some(false)
    }

    fn read_field<'de, A: MapAccess<'de>>(
        &mut self,
        key: &str,
        map: &mut A,
    ) -> Result<(), A::Error> {
        match key {
            "kind" => {
                let kind: Cow<'de, str> = map.next_value()?;
                self.is_call = Some(kind == "tool_call");
            }
            "name" => {
                let name: Cow<'de, str> = map.next_value()?;
                self.is_bash = Some(name == "bash");
            }
            "arguments" if self.can_read_arguments() => {
                let value: Value = map.next_value()?;
                self.command = extract_bash_command(&value);
            }
            _ => {
                let _ = map.next_value::<IgnoredAny>()?;
            }
        }
        Ok(())
    }

    fn into_command(self) -> Option<String> {
        (self.is_call == Some(true) && self.is_bash == Some(true))
            .then_some(self.command)
            .flatten()
    }
}

impl<'de> Deserialize<'de> for BashCallPart {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct PartVisitor;
        impl<'de> Visitor<'de> for PartVisitor {
            type Value = BashCallPart;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a content part")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut fields = BashCallFields::default();
                while let Some(key) = map.next_key::<Cow<'de, str>>()? {
                    fields.read_field(key.as_ref(), &mut map)?;
                }
                Ok(BashCallPart(fields.into_command()))
            }
        }
        deserializer.deserialize_map(PartVisitor)
    }
}

struct BashCalls(Vec<String>);

impl<'de> Deserialize<'de> for BashCalls {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct SeqVisitor;
        impl<'de> Visitor<'de> for SeqVisitor {
            type Value = Vec<String>;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a content array")
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut cmds = Vec::new();
                while let Some(part) = seq.next_element::<BashCallPart>()? {
                    if let Some(cmd) = part.0 {
                        cmds.push(cmd);
                    }
                }
                Ok(cmds)
            }
        }
        deserializer.deserialize_seq(SeqVisitor).map(BashCalls)
    }
}

struct TurnScanMessage {
    role: Role,
    bash_commands: Vec<String>,
}

fn read_turn_message_field<'de, A: MapAccess<'de>>(
    key: &str,
    map: &mut A,
    role: &mut Option<Role>,
    bash_commands: &mut Option<Vec<String>>,
) -> Result<(), A::Error> {
    match key {
        "role" => *role = Some(map.next_value()?),
        "content" if role.is_some_and(|r| r != Role::Assistant) => {
            let _ = map.next_value::<IgnoredAny>()?;
        }
        "content" => *bash_commands = Some(map.next_value::<BashCalls>()?.0),
        _ => {
            let _ = map.next_value::<IgnoredAny>()?;
        }
    }
    Ok(())
}

impl<'de> Deserialize<'de> for TurnScanMessage {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct MsgVisitor;
        impl<'de> Visitor<'de> for MsgVisitor {
            type Value = TurnScanMessage;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a message object")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut role: Option<Role> = None;
                let mut bash_commands: Option<Vec<String>> = None;
                while let Some(key) = map.next_key::<Cow<'de, str>>()? {
                    read_turn_message_field(key.as_ref(), &mut map, &mut role, &mut bash_commands)?;
                }
                let role = role.ok_or_else(|| de::Error::missing_field("role"))?;
                let bash_commands = if role == Role::Assistant {
                    bash_commands.unwrap_or_default()
                } else {
                    Vec::new()
                };
                Ok(TurnScanMessage {
                    role,
                    bash_commands,
                })
            }
        }
        deserializer.deserialize_map(MsgVisitor)
    }
}

#[derive(Deserialize)]
struct TurnScanLine {
    id: String,
    #[serde(default)]
    parent_id: Option<String>,
    kind: String,
    #[serde(default)]
    custom_kind: Option<String>,
    #[serde(default)]
    data: Option<Value>,
    #[serde(default)]
    details: Option<SteerDetails>,
    #[serde(default)]
    message: Option<TurnScanMessage>,
}

struct RawTurnEntry {
    id: String,
    parent_id: Option<String>,
    starts_turn: bool,
    is_control_anchor: bool,
    bash_commands: Vec<String>,
}

fn is_control_checkpoint(custom_kind: Option<&str>, data: Option<&Value>) -> bool {
    let Some(kind) = custom_kind else {
        return false;
    };
    let Some(data) = data else {
        return false;
    };
    kind == CONTROL_CHECKPOINT
        && data["version"] == 1
        && data["text"]
            .as_str()
            .is_some_and(|text| !text.trim().is_empty())
}

struct ScannedTurns {
    entries: Vec<RawTurnEntry>,
    by_id: HashMap<String, usize>,
    leaf: Option<String>,
}

fn parse_turn_line(
    path: &Path,
    number: usize,
    line: &[u8],
) -> Result<Option<TurnScanLine>, String> {
    match serde_json::from_slice::<TurnScanLine>(line) {
        Ok(parsed) => Ok(Some(parsed)),
        Err(_) if !line.ends_with(b"\n") => Ok(None),
        Err(error) => Err(format!("{}:{number}: {error}", path.display())),
    }
}

fn raw_turn_entry(
    path: &Path,
    number: usize,
    header_id: &str,
    by_id: &HashMap<String, usize>,
    parsed: TurnScanLine,
) -> Result<RawTurnEntry, String> {
    if parsed.id.is_empty() || parsed.id == header_id || by_id.contains_key(&parsed.id) {
        return Err(format!(
            "{}:{number}: empty or duplicate entry ID",
            path.display()
        ));
    }
    if parsed
        .parent_id
        .as_deref()
        .is_some_and(|parent| !by_id.contains_key(parent))
    {
        return Err(format!(
            "{}:{number}: parent must name an earlier entry",
            path.display()
        ));
    }
    let steered = parsed.details.as_ref().and_then(|d| d.steer) == Some(true);
    let (starts_turn, bash_commands) = match (parsed.kind.as_str(), parsed.message) {
        ("message", Some(msg)) => (msg.role == Role::User && !steered, msg.bash_commands),
        _ => (false, Vec::new()),
    };
    let is_control_anchor = parsed.kind == "custom"
        && is_control_checkpoint(parsed.custom_kind.as_deref(), parsed.data.as_ref());
    Ok(RawTurnEntry {
        id: parsed.id,
        parent_id: parsed.parent_id,
        starts_turn,
        is_control_anchor,
        bash_commands,
    })
}

fn scan_turn_entries(
    path: &Path,
    header_id: &str,
    reader: &mut BufReader<&File>,
    cancel: &CancellationToken,
) -> Result<ScannedTurns, String> {
    let mut entries = Vec::new();
    let mut by_id = HashMap::new();
    let mut leaf = None;
    let mut line = Vec::new();
    let mut number = 1usize;
    loop {
        if cancel.is_cancelled() {
            return Err("operation cancelled".into());
        }
        line.clear();
        let count = reader
            .read_until(b'\n', &mut line)
            .map_err(|e| e.to_string())?;
        if count == 0 {
            break;
        }
        number += 1;
        let Some(parsed) = parse_turn_line(path, number, &line)? else {
            break;
        };
        let raw = raw_turn_entry(path, number, header_id, &by_id, parsed)?;
        by_id.insert(raw.id.clone(), entries.len());
        leaf = Some(raw.id.clone());
        entries.push(raw);
    }
    Ok(ScannedTurns {
        entries,
        by_id,
        leaf,
    })
}

fn build_turn_index(
    header: tiechui_session::Header,
    stamp: FileStamp,
    scanned: ScannedTurns,
) -> SessionTurnIndex {
    let ScannedTurns {
        entries,
        by_id,
        leaf,
    } = scanned;
    let mut branch_indices = Vec::new();
    let mut next = leaf.as_deref();
    while let Some(id) = next {
        let idx = by_id[id];
        branch_indices.push(idx);
        next = entries[idx].parent_id.as_deref();
    }
    branch_indices.reverse();

    let mut all_anchors = Vec::new();
    let mut turns: Vec<IndexedTurn> = Vec::new();
    let mut turn_by_id = HashMap::new();
    for idx in branch_indices {
        let entry = &entries[idx];
        if entry.starts_turn {
            if let Some(prev) = turns.last_mut() {
                prev.anchor_end = all_anchors.len();
            }
            let anchor_start = all_anchors.len();
            all_anchors.push(entry.id.clone());
            let branch_target = entry.parent_id.clone().unwrap_or_else(|| header.id.clone());
            let turn_idx = turns.len();
            turn_by_id.insert(entry.id.clone(), turn_idx);
            turns.push(IndexedTurn {
                user_entry_id: entry.id.clone(),
                branch_target,
                anchor_start,
                anchor_end: all_anchors.len(),
                turn_commands: Vec::new(),
            });
        } else {
            if entry.is_control_anchor {
                all_anchors.push(entry.id.clone());
            }
            if let Some(current) = turns.last_mut() {
                current.anchor_end = all_anchors.len();
                current
                    .turn_commands
                    .extend(entry.bash_commands.iter().cloned());
            }
        }
    }
    if let Some(last) = turns.last_mut() {
        last.anchor_end = all_anchors.len();
    }
    let external = header
        .runtime
        .as_deref()
        .is_some_and(|runtime| runtime != "chui");
    SessionTurnIndex {
        stamp,
        session_id: header.id,
        cwd: header.cwd,
        parent_session: header.parent_session,
        external,
        all_anchors,
        turns,
        turn_by_id,
    }
}

fn read_index_header(
    canonical_path: &Path,
    reader: &mut BufReader<&File>,
) -> Result<tiechui_session::Header, String> {
    let mut header_line = Vec::new();
    reader
        .read_until(b'\n', &mut header_line)
        .map_err(|e| format!("{}: {e}", canonical_path.display()))?;
    let header: tiechui_session::Header = serde_json::from_slice(&header_line)
        .map_err(|e| format!("{}:1: {e}", canonical_path.display()))?;
    if header.format_version != tiechui_session::FORMAT_VERSION
        || header.id.is_empty()
        || !header.cwd.is_absolute()
    {
        return Err(format!(
            "{}:1: invalid header or unsupported format_version",
            canonical_path.display()
        ));
    }
    Ok(header)
}

fn load_turn_index(
    canonical_path: &Path,
    cancel: &CancellationToken,
) -> Result<Arc<SessionTurnIndex>, String> {
    if cancel.is_cancelled() {
        return Err("operation cancelled".into());
    }
    let metadata =
        fs::metadata(canonical_path).map_err(|e| format!("{}: {e}", canonical_path.display()))?;
    let stamp = FileStamp::from_metadata(&metadata);
    if let Some(cached) = turn_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get_index(canonical_path, stamp)
    {
        return Ok(cached);
    }
    let file =
        File::open(canonical_path).map_err(|e| format!("{}: {e}", canonical_path.display()))?;
    let mut reader = BufReader::with_capacity(64 * 1024, &file);
    let header = read_index_header(canonical_path, &mut reader)?;
    let scanned = scan_turn_entries(canonical_path, &header.id, &mut reader, cancel)?;
    let final_stamp = file.metadata().ok().map(|m| FileStamp::from_metadata(&m));
    let index = Arc::new(build_turn_index(header, stamp, scanned));
    if final_stamp == Some(stamp) {
        turn_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .put_index(canonical_path.to_owned(), Arc::clone(&index));
    }
    Ok(index)
}

fn open_rewind_store(
    home: &Path,
    index: &SessionTurnIndex,
    cancel: &CancellationToken,
) -> Result<Store, String> {
    let entries = if index.parent_session.is_some() {
        index
            .all_anchors
            .iter()
            .map(|id| BranchEntry {
                id: id.clone(),
                parent_id: None,
                timestamp: 0,
                content: Some(Vec::new()),
                custom: None,
            })
            .collect()
    } else {
        Vec::new()
    };
    storage(
        &home.join("state/rewind"),
        &index.cwd,
        &index.session_id,
        index.parent_session.as_deref(),
        &entries,
        cancel,
    )
    .map_err(|e| e.0)
}

fn locate_missing_error(session: &Path, item: &str, cancel: &CancellationToken) -> String {
    let store = match SessionStore::open_read_only(session, cancel) {
        Ok(store) => store,
        Err(err) => return err.to_string(),
    };
    if let Err(err) = user_entry(&store, item) {
        return err;
    }
    format!("{item} is not on the current branch")
}

pub(super) struct Located {
    pub(super) store: Store,
    #[cfg(feature = "workspace")]
    pub(super) session_id: String,
    #[cfg(feature = "workspace")]
    pub(super) cwd: PathBuf,
    pub(super) external: bool,
    pub(super) branch_target: String,
    pub(super) own: Vec<String>,
    pub(super) later: Vec<String>,
    pub(super) turn_commands: Vec<String>,
    pub(super) rewind_commands: Vec<String>,
}

pub(super) enum PreparedRewind {
    Proceed {
        at: Box<Located>,
        discarded: Vec<String>,
        snapshot_tree: Option<String>,
    },
    PatchConflicts {
        conflicts: Vec<String>,
        commands: Vec<String>,
    },
}

pub(super) fn handle(
    home: &Path,
    session: &Path,
    method: &str,
    item: &str,
    live_sessions: &LiveSessionList,
    cancel: &CancellationToken,
) -> Result<Value, String> {
    if method == "turn/rewind_check" {
        return rewind_check(home, session, item, live_sessions, cancel).and_then(to_json);
    }
    if method == "turn/changes" {
        return handle_single_changes(home, session, item, cancel).and_then(to_json);
    }
    let at = locate(home, session, item, cancel)?;
    dispatch_turn_op(method, at, cancel)
}

fn resolve_indexed_changes(
    canonical: &Path,
    index: &SessionTurnIndex,
    store: &Store,
    manifest_path: &Path,
    manifest_stamp: Option<FileStamp>,
    turn_idx: usize,
    cancel: &CancellationToken,
) -> Result<TurnChanges, String> {
    if index.external {
        let at = located_from_index(index, turn_idx, store.clone());
        snapshot_changes_only(&at)
    } else {
        native_turn_changes(
            canonical,
            index,
            store,
            manifest_path,
            manifest_stamp,
            &index.turns[turn_idx],
            cancel,
        )
    }
}

fn resolve_batch_item(
    canonical: &Path,
    index: &SessionTurnIndex,
    store: &Store,
    manifest_path: &Path,
    manifest_stamp: Option<FileStamp>,
    item_id: &str,
    cancel: &CancellationToken,
) -> Option<TurnChanges> {
    let turn_idx = index.resolve_turn_index(item_id)?;
    resolve_indexed_changes(
        canonical,
        index,
        store,
        manifest_path,
        manifest_stamp,
        turn_idx,
        cancel,
    )
    .ok()
}

pub(super) fn handle_batch(
    home: &Path,
    session: &Path,
    item_ids: &[String],
    cancel: &CancellationToken,
) -> Result<Value, String> {
    if item_ids.is_empty() {
        return to_json(TurnsChangesResult {
            turns: BTreeMap::new(),
        });
    }
    let canonical = session
        .canonicalize()
        .map_err(|e| format!("{}: {e}", session.display()))?;
    let index = load_turn_index(&canonical, cancel)?;
    let store = open_rewind_store(home, &index, cancel)?;
    let manifest_path = store.directory.join("manifest.json");
    let manifest_stamp = FileStamp::of_path(&manifest_path);
    let mut turns = BTreeMap::new();
    for item_id in item_ids {
        if cancel.is_cancelled() {
            return Err("operation cancelled".into());
        }
        if turns.contains_key(item_id) {
            continue;
        }
        if let Some(result) = resolve_batch_item(
            &canonical,
            &index,
            &store,
            &manifest_path,
            manifest_stamp,
            item_id,
            cancel,
        ) {
            turns.insert(item_id.clone(), result);
        }
    }
    to_json(TurnsChangesResult { turns })
}

fn handle_single_changes(
    home: &Path,
    session: &Path,
    item: &str,
    cancel: &CancellationToken,
) -> Result<TurnChanges, String> {
    let canonical = session
        .canonicalize()
        .map_err(|e| format!("{}: {e}", session.display()))?;
    let index = load_turn_index(&canonical, cancel)?;
    let turn_idx = index
        .resolve_turn_index(item)
        .ok_or_else(|| locate_missing_error(&canonical, item, cancel))?;
    let store = open_rewind_store(home, &index, cancel)?;
    if index.external {
        let at = located_from_index(&index, turn_idx, store);
        return snapshot_changes_only(&at);
    }
    let manifest_path = store.directory.join("manifest.json");
    let manifest_stamp = FileStamp::of_path(&manifest_path);
    native_turn_changes(
        &canonical,
        &index,
        &store,
        &manifest_path,
        manifest_stamp,
        &index.turns[turn_idx],
        cancel,
    )
}

fn native_turn_changes(
    canonical_session: &Path,
    index: &SessionTurnIndex,
    store: &Store,
    manifest_path: &Path,
    manifest_stamp: Option<FileStamp>,
    turn: &IndexedTurn,
    cancel: &CancellationToken,
) -> Result<TurnChanges, String> {
    if let Some(cached) = turn_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get_changes(
            canonical_session,
            index.stamp,
            manifest_stamp,
            &turn.user_entry_id,
        )
    {
        return Ok(cached);
    }
    let computed = store
        .turn(index.own_anchors(turn), index.later_anchors(turn), cancel)
        .map_err(|e| e.0)?;
    let result = changes(store, &computed)?;
    if FileStamp::of_path(manifest_path) == manifest_stamp {
        turn_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .put_changes(
                canonical_session.to_owned(),
                index.stamp,
                manifest_stamp,
                turn.user_entry_id.clone(),
                result.clone(),
            );
    }
    Ok(result)
}

fn dispatch_turn_op(
    method: &str,
    at: Located,
    cancel: &CancellationToken,
) -> Result<Value, String> {
    if at.external {
        return snapshot_turn_op(method, &at, cancel);
    }
    let turn = at.store.turn(&at.own, &at.later, cancel).map_err(|e| e.0)?;
    match method {
        "turn/changes" => changes(&at.store, &turn).and_then(to_json),
        "turn/check" => check(&at, &turn, cancel).and_then(to_json),
        "turn/undo" => undo_turn(&at, &turn, cancel).and_then(to_json),
        _ => rewind_files(at, cancel).and_then(to_json),
    }
}

fn rewind_files(at: Located, cancel: &CancellationToken) -> Result<RewindResult, String> {
    let discarded = [at.own, at.later].concat();
    let conflicts = at.store.rewind(&discarded, cancel).map_err(|e| e.0)?;
    Ok(RewindResult { conflicts })
}

fn to_json(val: impl serde::Serialize) -> Result<Value, String> {
    serde_json::to_value(val).map_err(|e| e.to_string())
}

fn undo_turn(at: &Located, turn: &Turn, cancel: &CancellationToken) -> Result<TurnChanges, String> {
    let checked = check(at, turn, cancel)?;
    if !checked.r#unsafe.is_empty() {
        return Err(format!(
            "changed since the turn: {}",
            checked.r#unsafe.join(", ")
        ));
    }
    let toggled = at
        .store
        .toggle(&at.own, &at.later, cancel)
        .map_err(|e| e.0)?;
    changes(&at.store, &toggled)
}

fn rewind_check(
    home: &Path,
    session: &Path,
    item: &str,
    live_sessions: &LiveSessionList,
    cancel: &CancellationToken,
) -> Result<RewindCheck, String> {
    let at = locate(home, session, item, cancel)?;
    let discarded = [at.own.clone(), at.later.clone()].concat();
    #[cfg(feature = "workspace")]
    if tiechui_workspace::session_worktree(home, &at.cwd).is_some() {
        return worktree_rewind_check(home, at, &discarded, live_sessions, cancel);
    }
    let _ = live_sessions;
    #[cfg(feature = "workspace")]
    if at.external
        && let Ok(Ok((reference, _))) = resolve_ready_snapshot(&at)
    {
        return Ok(RewindCheck {
            mode: RewindMode::Snapshot,
            reason: None,
            snapshot_ref: Some(reference),
            conflicting_session: None,
            commands: at.rewind_commands,
            files: vec![],
            safe: vec![],
            r#unsafe: vec![],
        });
    }
    build_patch_rewind_check(&at.store, &discarded, None, at.rewind_commands, cancel)
}

#[cfg(feature = "workspace")]
fn worktree_rewind_check(
    home: &Path,
    at: Located,
    discarded: &[String],
    live_sessions: &LiveSessionList,
    cancel: &CancellationToken,
) -> Result<RewindCheck, String> {
    if let Some(conflict) =
        tiechui_workspace::check_worktree_isolation(home, &at.cwd, &at.session_id, live_sessions)
            .map_err(|e| e.0)?
    {
        return Ok(RewindCheck {
            mode: RewindMode::ChatOnly,
            reason: Some(conflict.reason),
            snapshot_ref: None,
            conflicting_session: Some(RewindConflictSession {
                thread_id: ThreadId(conflict.session_id),
                cwd: conflict.cwd,
                title: conflict.title,
                archived: conflict.archived,
            }),
            commands: at.rewind_commands,
            files: vec![],
            safe: vec![],
            r#unsafe: vec![],
        });
    }
    let fallback_reason = match resolve_ready_snapshot(&at)? {
        Ok((reference, _tree)) => {
            return Ok(RewindCheck {
                mode: RewindMode::Snapshot,
                reason: None,
                snapshot_ref: Some(reference),
                conflicting_session: None,
                commands: at.rewind_commands,
                files: vec![],
                safe: vec![],
                r#unsafe: vec![],
            });
        }
        Err(reason) => Some(reason),
    };
    build_patch_rewind_check(
        &at.store,
        discarded,
        fallback_reason,
        at.rewind_commands,
        cancel,
    )
}

#[cfg(feature = "workspace")]
fn resolve_ready_snapshot(at: &Located) -> Result<Result<(String, String), String>, String> {
    let Some(anchor) = at.own.first() else {
        return Ok(Err("no checkpoint anchor for this turn".into()));
    };
    ready_snapshot(at, anchor)
}

#[cfg(feature = "workspace")]
fn ready_snapshot(at: &Located, anchor: &str) -> Result<Result<(String, String), String>, String> {
    match at.store.snapshot(anchor).map_err(|e| e.0)? {
        Some(SnapshotRecord::Ready { reference, tree }) => {
            if tiechui_workspace::has_worktree_snapshot_tree(&at.cwd, &tree, &BTreeMap::new()) {
                Ok(Ok((reference, tree)))
            } else {
                Ok(Err(format!("snapshot tree {tree} is missing in Git")))
            }
        }
        Some(SnapshotRecord::Missing { reason }) => Ok(Err(reason)),
        None => Ok(Err("no worktree snapshot recorded for this turn".into())),
    }
}

fn build_patch_rewind_check(
    store: &Store,
    discarded: &[String],
    reason: Option<String>,
    commands: Vec<String>,
    cancel: &CancellationToken,
) -> Result<RewindCheck, String> {
    let (safe, unsafe_files) = store.patch_preview(discarded, cancel).map_err(|e| e.0)?;
    let mut files: Vec<String> = safe.iter().chain(unsafe_files.iter()).cloned().collect();
    files.sort();
    Ok(RewindCheck {
        mode: RewindMode::Patch,
        reason,
        snapshot_ref: None,
        conflicting_session: None,
        commands,
        files,
        safe,
        r#unsafe: unsafe_files,
    })
}

pub(super) fn prepare_session_rewind(
    home: &Path,
    session: &Path,
    item: &str,
    mode: RewindMode,
    live_sessions: &LiveSessionList,
    cancel: &CancellationToken,
) -> Result<PreparedRewind, String> {
    let at = locate(home, session, item, cancel)?;
    let discarded = [at.own.clone(), at.later.clone()].concat();
    match mode {
        RewindMode::ChatOnly => Ok(PreparedRewind::Proceed {
            at: Box::new(at),
            discarded,
            snapshot_tree: None,
        }),
        RewindMode::Patch => prepare_patch_rewind(at, discarded, cancel),
        RewindMode::Snapshot => prepare_snapshot_rewind(home, at, discarded, live_sessions, cancel),
    }
}

fn prepare_patch_rewind(
    at: Located,
    discarded: Vec<String>,
    cancel: &CancellationToken,
) -> Result<PreparedRewind, String> {
    at.store.ensure_ready_for_restore(cancel).map_err(|e| e.0)?;
    let (_safe, conflicts) = at
        .store
        .patch_preview(&discarded, cancel)
        .map_err(|e| e.0)?;
    if !conflicts.is_empty() {
        return Ok(PreparedRewind::PatchConflicts {
            conflicts,
            commands: at.rewind_commands,
        });
    }
    Ok(PreparedRewind::Proceed {
        at: Box::new(at),
        discarded,
        snapshot_tree: None,
    })
}

#[cfg(feature = "workspace")]
fn prepare_snapshot_rewind(
    home: &Path,
    at: Located,
    discarded: Vec<String>,
    live_sessions: &LiveSessionList,
    cancel: &CancellationToken,
) -> Result<PreparedRewind, String> {
    if tiechui_workspace::session_worktree(home, &at.cwd).is_none() {
        return Err("whole-directory snapshot restore requires a managed worktree session".into());
    }
    if let Some(conflict) =
        tiechui_workspace::check_worktree_isolation(home, &at.cwd, &at.session_id, live_sessions)
            .map_err(|e| e.0)?
    {
        return Err(conflict.reason);
    }
    at.store.ensure_ready_for_restore(cancel).map_err(|e| e.0)?;
    let (_reference, tree) = resolve_ready_snapshot(&at)?
        .map_err(|reason| format!("whole-directory snapshot restore unavailable: {reason}"))?;
    Ok(PreparedRewind::Proceed {
        at: Box::new(at),
        discarded,
        snapshot_tree: Some(tree),
    })
}

#[cfg(not(feature = "workspace"))]
fn prepare_snapshot_rewind(
    _home: &Path,
    _at: Located,
    _discarded: Vec<String>,
    _live_sessions: &LiveSessionList,
    _cancel: &CancellationToken,
) -> Result<PreparedRewind, String> {
    Err("workspace support is disabled".into())
}

pub(super) fn apply_session_rewind_files(
    mode: RewindMode,
    at: &Located,
    discarded: &[String],
    snapshot_tree: Option<&str>,
    cancel: &CancellationToken,
) -> Result<Vec<String>, String> {
    match mode {
        RewindMode::ChatOnly => {
            at.store
                .prune_discarded_snapshots(discarded, cancel)
                .map_err(|e| e.0)?;
            Ok(vec![])
        }
        RewindMode::Patch => {
            let conflicts = at.store.rewind(discarded, cancel).map_err(|e| e.0)?;
            at.store
                .prune_discarded_snapshots(discarded, cancel)
                .map_err(|e| e.0)?;
            Ok(conflicts)
        }
        RewindMode::Snapshot => apply_snapshot_restore(at, discarded, snapshot_tree, cancel),
    }
}

#[cfg(feature = "workspace")]
fn apply_snapshot_restore(
    at: &Located,
    discarded: &[String],
    snapshot_tree: Option<&str>,
    cancel: &CancellationToken,
) -> Result<Vec<String>, String> {
    let tree = snapshot_tree.ok_or_else(|| "missing snapshot tree".to_owned())?;
    let is_cancelled = || cancel.is_cancelled();
    tiechui_workspace::restore_worktree_snapshot_cancellable(
        &at.cwd,
        tree,
        tiechui_workspace::DEFAULT_SNAPSHOT_TIMEOUT,
        &BTreeMap::new(),
        Some(&is_cancelled),
    )
    .map_err(|e| e.0)?;
    at.store
        .settle_snapshot_restore(discarded, cancel)
        .map_err(|e| e.0)?;
    Ok(vec![])
}

#[cfg(not(feature = "workspace"))]
fn apply_snapshot_restore(
    _at: &Located,
    _discarded: &[String],
    _snapshot_tree: Option<&str>,
    _cancel: &CancellationToken,
) -> Result<Vec<String>, String> {
    Err("workspace support is disabled".into())
}

fn located_from_index(index: &SessionTurnIndex, turn_idx: usize, store: Store) -> Located {
    let turn = &index.turns[turn_idx];
    Located {
        external: index.external,
        store,
        #[cfg(feature = "workspace")]
        session_id: index.session_id.clone(),
        #[cfg(feature = "workspace")]
        cwd: index.cwd.clone(),
        branch_target: turn.branch_target.clone(),
        own: index.own_anchors(turn).to_vec(),
        later: index.later_anchors(turn).to_vec(),
        turn_commands: turn.turn_commands.clone(),
        rewind_commands: index.rewind_commands(turn_idx),
    }
}

fn locate(
    home: &Path,
    session: &Path,
    item: &str,
    cancel: &CancellationToken,
) -> Result<Located, String> {
    let canonical = session
        .canonicalize()
        .map_err(|e| format!("{}: {e}", session.display()))?;
    let index = load_turn_index(&canonical, cancel)?;
    let turn_idx = index
        .resolve_turn_index(item)
        .ok_or_else(|| locate_missing_error(&canonical, item, cancel))?;
    let store = open_rewind_store(home, &index, cancel)?;
    Ok(located_from_index(&index, turn_idx, store))
}

fn branch_entries(branch: &[&Entry]) -> Vec<BranchEntry> {
    branch
        .iter()
        .map(|entry| BranchEntry {
            id: entry.id.clone(),
            parent_id: entry.parent_id.clone(),
            timestamp: entry.timestamp,
            content: starts_turn(entry).then(Vec::new),
            custom: match &entry.kind {
                EntryKind::Custom { kind, data } => Some((kind.clone(), data.clone())),
                _ => None,
            },
        })
        .collect()
}

fn changes(store: &Store, turn: &Turn) -> Result<TurnChanges, String> {
    let text = |version: &Option<Version>| {
        version
            .as_ref()
            .map(|_| {
                store
                    .bytes(version)
                    .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
            })
            .transpose()
            .map_err(|e| e.0)
    };
    Ok(TurnChanges {
        changes: turn
            .files
            .iter()
            .map(|(path, (before, after))| {
                Ok(FileChange {
                    path: path.clone(),
                    before: text(before)?,
                    after: text(after)?,
                })
            })
            .collect::<Result<_, String>>()?,
        reverted: turn.reverted,
    })
}

fn check(at: &Located, turn: &Turn, cancel: &CancellationToken) -> Result<UndoCheck, String> {
    let mut check = UndoCheck::default();
    for (file, (before, after)) in &turn.files {
        let expected = if turn.reverted { before } else { after };
        let now = at.store.capture(file, cancel).map_err(|e| e.0)?;
        if now == *expected {
            check.safe.push(file.clone());
        } else {
            check.r#unsafe.push(file.clone());
        }
    }
    if !turn.reverted {
        check.ignored = at.turn_commands.clone();
    }
    Ok(check)
}

#[cfg(feature = "workspace")]
struct SnapshotDiff {
    top: PathBuf,
    start: String,
    end: String,
    files: Vec<String>,
    reverted: bool,
}

#[cfg(feature = "workspace")]
impl SnapshotDiff {
    fn load(at: &Located, anchor: &str) -> Result<Self, String> {
        let (_, start) = resolve_ready_snapshot(at)?
            .map_err(|reason| format!("no worktree snapshot for this turn: {reason}"))?;
        let (_, end) = ready_snapshot(at, &tiechui_module_rewind::end_anchor(anchor))?
            .map_err(|reason| format!("no end-of-turn snapshot for this turn: {reason}"))?;
        let top = git_toplevel(&at.cwd)?;
        Ok(Self {
            files: changed_between(&top, &start, &end)?,
            reverted: at.store.snapshot_reverted(anchor).map_err(|e| e.0)?,
            top,
            start,
            end,
        })
    }

    fn before(&self, path: &str) -> Option<Vec<u8>> {
        tree_file(&self.top, &self.start, path)
    }

    fn after(&self, path: &str) -> Option<Vec<u8>> {
        tree_file(&self.top, &self.end, path)
    }

    fn changes(&self, reverted: bool) -> TurnChanges {
        let text =
            |file: Option<Vec<u8>>| file.map(|bytes| String::from_utf8_lossy(&bytes).into_owned());
        TurnChanges {
            changes: self
                .files
                .iter()
                .map(|path| FileChange {
                    path: path.clone(),
                    before: text(self.before(path)),
                    after: text(self.after(path)),
                })
                .collect(),
            reverted,
        }
    }

    fn check(&self, at: &Located) -> UndoCheck {
        let (mut safe, mut unsafe_files) = (vec![], vec![]);
        for path in &self.files {
            let expected = if self.reverted {
                self.before(path)
            } else {
                self.after(path)
            };
            if expected == current_file(&self.top, path) {
                safe.push(path.clone());
            } else {
                unsafe_files.push(path.clone());
            }
        }
        UndoCheck {
            safe,
            r#unsafe: unsafe_files,
            ignored: if self.reverted {
                vec![]
            } else {
                at.turn_commands.clone()
            },
        }
    }

    fn undo(
        &self,
        at: &Located,
        anchor: &str,
        cancel: &CancellationToken,
    ) -> Result<Value, String> {
        let check = self.check(at);
        if !check.r#unsafe.is_empty() {
            return Err(format!(
                "changed since the turn: {}",
                check.r#unsafe.join(", ")
            ));
        }
        if self.files.is_empty() {
            return Err("the turn changed no files".into());
        }
        let tree = if self.reverted {
            &self.end
        } else {
            &self.start
        };
        let (present, absent): (Vec<String>, Vec<String>) = self
            .files
            .iter()
            .cloned()
            .partition(|path| tree_file(&self.top, tree, path).is_some());
        for path in &absent {
            remove_file(&self.top, path)?;
        }
        tiechui_workspace::checkout_tree_paths(&self.top, tree, &present)
            .map_err(|e| format!("could not restore files: {}", e.0))?;
        at.store
            .set_snapshot_reverted(anchor, !self.reverted, cancel)
            .map_err(|e| e.0)?;
        to_json(self.changes(!self.reverted))
    }
}

#[cfg(feature = "workspace")]
fn snapshot_changes_only(at: &Located) -> Result<TurnChanges, String> {
    let anchor = at.own.first().ok_or("no checkpoint anchor for this turn")?;
    let diff = SnapshotDiff::load(at, anchor)?;
    Ok(diff.changes(diff.reverted))
}

#[cfg(not(feature = "workspace"))]
fn snapshot_changes_only(_at: &Located) -> Result<TurnChanges, String> {
    Err("workspace support is disabled".into())
}

#[cfg(feature = "workspace")]
fn snapshot_turn_op(
    method: &str,
    at: &Located,
    cancel: &CancellationToken,
) -> Result<Value, String> {
    let anchor = at.own.first().ok_or("no checkpoint anchor for this turn")?;
    let diff = SnapshotDiff::load(at, anchor)?;
    match method {
        "turn/changes" => to_json(diff.changes(diff.reverted)),
        "turn/check" => to_json(diff.check(at)),
        _ => diff.undo(at, anchor, cancel),
    }
}

#[cfg(not(feature = "workspace"))]
fn snapshot_turn_op(
    _method: &str,
    _at: &Located,
    _cancel: &CancellationToken,
) -> Result<Value, String> {
    Err("workspace support is disabled".into())
}

#[cfg(feature = "workspace")]
fn git_toplevel(cwd: &Path) -> Result<PathBuf, String> {
    let output = std::process::Command::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .current_dir(cwd)
        .output()
        .map_err(|e| e.to_string())?;
    if !output.status.success() {
        return Err("not a Git worktree".into());
    }
    Ok(PathBuf::from(
        String::from_utf8_lossy(&output.stdout).trim(),
    ))
}

#[cfg(feature = "workspace")]
fn changed_between(top: &Path, start: &str, end: &str) -> Result<Vec<String>, String> {
    let output = std::process::Command::new("git")
        .args(["diff-tree", "-r", "-z", "--raw", "--no-renames", start, end])
        .current_dir(top)
        .output()
        .map_err(|e| e.to_string())?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).trim().to_owned());
    }
    // `:<mode> <mode> <oid> <oid> <status>` NUL `<path>` NUL, per file.
    let text = String::from_utf8_lossy(&output.stdout);
    let mut fields = text.split('\0').filter(|field| !field.is_empty());
    let mut files = vec![];
    while let (Some(meta), Some(path)) = (fields.next(), fields.next()) {
        if !meta.contains("160000") {
            files.push(path.to_owned());
        }
    }
    Ok(files)
}

#[cfg(feature = "workspace")]
fn tree_file(top: &Path, tree: &str, path: &str) -> Option<Vec<u8>> {
    let output = std::process::Command::new("git")
        .args(["cat-file", "blob", &format!("{tree}:{path}")])
        .current_dir(top)
        .output()
        .ok()?;
    output.status.success().then_some(output.stdout)
}

#[cfg(feature = "workspace")]
fn current_file(top: &Path, path: &str) -> Option<Vec<u8>> {
    let target = top.join(path);
    // Git keeps a symlink as a blob holding its target.
    if std::fs::symlink_metadata(&target)
        .ok()?
        .file_type()
        .is_symlink()
    {
        return std::fs::read_link(&target)
            .ok()
            .map(|link| link.into_os_string().into_encoded_bytes());
    }
    std::fs::read(target).ok()
}

#[cfg(feature = "workspace")]
fn remove_file(top: &Path, path: &str) -> Result<(), String> {
    match std::fs::remove_file(top.join(path)) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            Err(format!("could not remove {path}: {e}"))
        }
        _ => Ok(()),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn malformed_bash_arguments_do_not_corrupt_turn_scan() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().canonicalize().unwrap();
        let path = cwd.join("session.jsonl");
        let lines = [
            json!({
                "format_version": 1,
                "id": "hdr-1",
                "created_at": 1,
                "cwd": cwd,
            }),
            json!({
                "id": "u1",
                "timestamp": 2,
                "kind": "message",
                "message": {
                    "role": "user",
                    "content": [{"kind": "text", "text": "run command"}],
                }
            }),
            json!({
                "id": "a1",
                "parent_id": "u1",
                "timestamp": 3,
                "kind": "message",
                "model": {"provider": "p", "model": "m"},
                "message": {
                    "role": "assistant",
                    "content": [
                        {
                            "kind": "tool_call",
                            "id": "c1",
                            "name": "bash",
                            "arguments": {"command": 123, "timeout": 5},
                            "opaque": {"nested": [1, 2, 3]}
                        },
                        {
                            "kind": "tool_call",
                            "id": "c2",
                            "name": "bash",
                            "arguments": "not-an-object",
                            "extra": true
                        },
                        {
                            "kind": "tool_call",
                            "id": "c3",
                            "name": "bash",
                            "arguments": {"command": "echo ok", "timeout": 5}
                        }
                    ]
                }
            }),
            json!({
                "id": "u2",
                "parent_id": "a1",
                "timestamp": 4,
                "kind": "message",
                "message": {
                    "role": "user",
                    "content": [{"kind": "text", "text": "second turn"}],
                }
            }),
        ];
        let mut raw = String::new();
        for line in lines {
            raw.push_str(&line.to_string());
            raw.push('\n');
        }
        fs::write(&path, raw).unwrap();

        let index = load_turn_index(&path, &CancellationToken::new()).unwrap();
        assert_eq!(index.turns.len(), 2);
        assert_eq!(index.turns[0].user_entry_id, "u1");
        assert_eq!(index.turns[0].turn_commands, vec!["echo ok"]);
        assert_eq!(index.turns[1].user_entry_id, "u2");
    }
}
