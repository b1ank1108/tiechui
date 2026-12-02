use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File, TryLockError};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use tiechui_plugin_api::{
    ToolError, private,
    serde_json::{self, Map, Value, json},
};

const MAX_KEY_BYTES: usize = 256;
pub(crate) const MAX_VALUE_BYTES: usize = 2 * 1024 * 1024;
pub(crate) const MAX_SESSION_BYTES: usize = 8 * 1024 * 1024;
const MAX_SESSION_ID_BYTES: usize = 128;
const STORE_FILENAME: &str = "store.jsonl";
const LOCK_FILENAME: &str = ".lock";
const TEMP_PREFIX: &str = ".store.tmp.";
const LOCK_TIMEOUT: Duration = Duration::from_secs(2);
const LOCK_RETRY_DELAY: Duration = Duration::from_millis(20);

static STORE_LOCK: Mutex<()> = Mutex::new(());
static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Clone)]
pub(crate) struct SessionStore {
    store_root: Option<PathBuf>,
    session_id: String,
}

impl SessionStore {
    pub(crate) fn new(store_root: Option<PathBuf>, session_id: String) -> Self {
        Self {
            store_root,
            session_id,
        }
    }

    fn resolve_root(&self) -> Result<PathBuf, ToolError> {
        match &self.store_root {
            Some(root) => Ok(root.clone()),
            None => default_state_root(),
        }
    }

    pub(crate) fn set(&self, key: &str, raw_json: &str) -> Result<(), ToolError> {
        validate_session_id(&self.session_id)?;
        validate_key(key)?;
        let value = parse_and_check_value(raw_json)?;
        let line = encode_set_record(key, &value)?;
        let state_root = self.resolve_root()?;
        let _guard = STORE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        ensure_state_root(&state_root)?;
        let _file_lock = acquire_state_lock(&state_root)?;
        persist_set(&state_root, &self.session_id, key, value, &line)
    }

    pub(crate) fn get(&self, key: &str) -> Result<Option<String>, ToolError> {
        validate_session_id(&self.session_id)?;
        validate_key(key)?;
        let state_root = self.resolve_root()?;
        let _guard = STORE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let Some((_file_lock, session_dir)) = lock_existing_session(&state_root, &self.session_id)?
        else {
            return Ok(None);
        };
        let Some(store_file) = existing_store_file_in(&session_dir)? else {
            return Ok(None);
        };
        let parsed = read_and_parse(&store_file, false)?;
        parsed
            .entries
            .get(key)
            .map(serialize_json_value)
            .transpose()
    }

    pub(crate) fn keys(&self) -> Result<Vec<String>, ToolError> {
        validate_session_id(&self.session_id)?;
        let state_root = self.resolve_root()?;
        let _guard = STORE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let Some((_file_lock, session_dir)) = lock_existing_session(&state_root, &self.session_id)?
        else {
            return Ok(Vec::new());
        };
        let Some(store_file) = existing_store_file_in(&session_dir)? else {
            return Ok(Vec::new());
        };
        let parsed = read_and_parse(&store_file, false)?;
        Ok(parsed.entries.into_keys().collect())
    }

    pub(crate) fn delete(&self, key: &str) -> Result<bool, ToolError> {
        validate_session_id(&self.session_id)?;
        validate_key(key)?;
        let state_root = self.resolve_root()?;
        let _guard = STORE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let Some((_file_lock, session_dir)) = lock_existing_session(&state_root, &self.session_id)?
        else {
            return Ok(false);
        };
        persist_delete(&state_root, &self.session_id, &session_dir, key)
    }
}

fn serialize_json_value(value: &Value) -> Result<String, ToolError> {
    serde_json::to_string(value)
        .map_err(|err| ToolError(format!("Failed to serialize stored value: {err}")))
}

fn write_mutation(
    session_dir: &Path,
    store_file: &Path,
    parsed: &ParsedStore,
    line: &str,
) -> Result<(), ToolError> {
    let projected = parsed.valid_prefix_len.saturating_add(line.len() as u64);
    if projected <= MAX_SESSION_BYTES as u64 {
        append_line(
            store_file,
            parsed.valid_prefix_len,
            parsed.needs_repair,
            line.as_bytes(),
        )
    } else {
        compact_write(session_dir, store_file, &parsed.entries)
    }
}

fn persist_set(
    state_root: &Path,
    session_id: &str,
    key: &str,
    value: Value,
    line: &str,
) -> Result<(), ToolError> {
    let existing = existing_store_file(state_root, session_id)?;
    let session_dir = ensure_session_dir(state_root, session_id)?;
    sweep_stale_temps(&session_dir)?;
    let store_file = session_dir.join(STORE_FILENAME);
    let mut parsed = match existing {
        Some(path) => read_and_parse(&path, false)?,
        None => ParsedStore::default(),
    };
    parsed.entries.insert(key.to_owned(), value);
    write_mutation(&session_dir, &store_file, &parsed, line)
}

fn persist_delete(
    state_root: &Path,
    session_id: &str,
    session_dir: &Path,
    key: &str,
) -> Result<bool, ToolError> {
    let Some(store_file) = existing_store_file_in(session_dir)? else {
        return Ok(false);
    };
    let mut parsed = read_and_parse(&store_file, false)?;
    if parsed.entries.remove(key).is_none() {
        return Ok(false);
    }
    let session_dir = ensure_session_dir(state_root, session_id)?;
    sweep_stale_temps(&session_dir)?;
    let line = encode_del_record(key)?;
    write_mutation(&session_dir, &store_file, &parsed, &line)?;
    Ok(true)
}

pub fn validate_session_id(session_id: &str) -> Result<(), ToolError> {
    if !is_valid_segment_len(session_id)
        || !is_valid_segment_chars(session_id)
        || !is_single_normal_component(session_id)
    {
        return Err(ToolError(format!(
            "Invalid session identifier '{session_id}'"
        )));
    }
    Ok(())
}

pub fn validate_store_file(path: &Path) -> Result<(), ToolError> {
    if !verify_file_slot(path)? {
        return Err(ToolError(format!(
            "PTC store file does not exist: {}",
            path.display()
        )));
    }
    let _ = read_and_parse(path, true)?;
    Ok(())
}

pub fn remove_session_store(state_root: &Path, session_id: &str) -> Result<(), ToolError> {
    validate_session_id(session_id)?;
    let _guard = STORE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let Some((_file_lock, session_dir)) = lock_existing_session(state_root, session_id)? else {
        return Ok(());
    };
    remove_session_dir_contents(&session_dir)?;
    fs::remove_dir(&session_dir).map_err(|err| {
        ToolError(format!(
            "Failed to remove PTC session directory {}: {err}",
            session_dir.display()
        ))
    })
}

pub fn remove_session_store_for_home(home: &Path, session_id: &str) -> Result<(), ToolError> {
    remove_session_store(&home.join("state").join("ptc"), session_id)
}

fn remove_session_dir_contents(session_dir: &Path) -> Result<(), ToolError> {
    let entries = fs::read_dir(session_dir).map_err(|err| {
        ToolError(format!(
            "Failed to list PTC session directory {}: {err}",
            session_dir.display()
        ))
    })?;
    for entry in entries {
        let path = entry
            .map_err(|err| ToolError(format!("Failed to read PTC session entry: {err}")))?
            .path();
        if !verify_file_slot(&path)? {
            continue;
        }
        fs::remove_file(&path).map_err(|err| {
            ToolError(format!(
                "Failed to remove PTC store file {}: {err}",
                path.display()
            ))
        })?;
    }
    Ok(())
}

pub(crate) fn default_state_root() -> Result<PathBuf, ToolError> {
    resolve_state_root_from(
        std::env::var_os("TIECHUI_HOME"),
        tiechui_plugin_api::user_home(),
        std::env::current_dir,
    )
}

pub(crate) fn resolve_state_root_from(
    tiechui_home: Option<OsString>,
    user_home: Option<PathBuf>,
    cwd: impl FnOnce() -> io::Result<PathBuf>,
) -> Result<PathBuf, ToolError> {
    let home = match tiechui_home {
        Some(value) if value.is_empty() => {
            return Err(ToolError("TIECHUI_HOME must not be empty".into()));
        }
        Some(value) => resolve_relative_home(PathBuf::from(value), cwd)?,
        None => user_home
            .ok_or_else(|| ToolError("Unable to resolve TIECHUI_HOME or home directory".into()))?
            .join(".tiechui"),
    };
    Ok(home.join("state").join("ptc"))
}

fn resolve_relative_home(
    path: PathBuf,
    cwd: impl FnOnce() -> io::Result<PathBuf>,
) -> Result<PathBuf, ToolError> {
    if path.is_absolute() {
        Ok(path)
    } else {
        Ok(cwd()
            .map_err(|err| ToolError(format!("Failed to resolve current directory: {err}")))?
            .join(path))
    }
}

fn is_valid_segment_len(raw: &str) -> bool {
    !raw.is_empty() && raw.len() <= MAX_SESSION_ID_BYTES && !raw.starts_with('.')
}

fn is_valid_segment_chars(raw: &str) -> bool {
    !raw.contains(['/', '\\', '\0']) && !raw.chars().any(char::is_control)
}

fn is_single_normal_component(raw: &str) -> bool {
    let mut components = Path::new(raw).components();
    matches!(components.next(), Some(Component::Normal(_))) && components.next().is_none()
}

fn validate_key(key: &str) -> Result<(), ToolError> {
    if key.is_empty() || key.len() > MAX_KEY_BYTES {
        return Err(ToolError(format!(
            "Store key must be 1..={MAX_KEY_BYTES} UTF-8 bytes"
        )));
    }
    if key.chars().any(char::is_control) {
        return Err(ToolError(
            "Store key must not contain control characters".into(),
        ));
    }
    Ok(())
}

fn parse_and_check_value(raw_json: &str) -> Result<Value, ToolError> {
    if raw_json.len() > MAX_VALUE_BYTES {
        return Err(ToolError(format!(
            "Store value exceeds maximum size of {MAX_VALUE_BYTES} bytes"
        )));
    }
    let value: Value = serde_json::from_str(raw_json)
        .map_err(|err| ToolError(format!("Store value must be valid JSON: {err}")))?;
    let serialized = serde_json::to_string(&value)
        .map_err(|err| ToolError(format!("Failed to serialize store value: {err}")))?;
    if serialized.len() > MAX_VALUE_BYTES {
        return Err(ToolError(format!(
            "Store value exceeds maximum size of {MAX_VALUE_BYTES} bytes"
        )));
    }
    Ok(value)
}

fn encode_set_record(key: &str, value: &Value) -> Result<String, ToolError> {
    let mut line = serde_json::to_string(&json!({ "op": "set", "key": key, "value": value }))
        .map_err(|err| ToolError(format!("Failed to encode store record: {err}")))?;
    line.push('\n');
    Ok(line)
}

fn encode_del_record(key: &str) -> Result<String, ToolError> {
    let mut line = serde_json::to_string(&json!({ "op": "del", "key": key }))
        .map_err(|err| ToolError(format!("Failed to encode store delete record: {err}")))?;
    line.push('\n');
    Ok(line)
}

enum Record {
    Set { key: String, value: Value },
    Del { key: String },
}

#[derive(Default)]
struct ParsedStore {
    entries: BTreeMap<String, Value>,
    valid_prefix_len: u64,
    needs_repair: bool,
}

fn read_and_parse(path: &Path, strict: bool) -> Result<ParsedStore, ToolError> {
    let file = open_read_nofollow(path)?;
    let mut bytes = Vec::new();
    file.take(MAX_SESSION_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|err| {
            ToolError(format!(
                "Failed to read PTC store {}: {err}",
                path.display()
            ))
        })?;
    if bytes.len() > MAX_SESSION_BYTES {
        return Err(ToolError(format!(
            "Invalid PTC store JSONL: file exceeds limit of {MAX_SESSION_BYTES} bytes"
        )));
    }
    parse_store_bytes(&bytes, strict)
}

fn parse_store_bytes(bytes: &[u8], strict: bool) -> Result<ParsedStore, ToolError> {
    if bytes.is_empty() {
        return Ok(ParsedStore::default());
    }
    let (complete, trailing_len) = match bytes.iter().rposition(|&b| b == b'\n') {
        Some(last_nl) => (&bytes[..=last_nl], bytes.len() - (last_nl + 1)),
        None => (&[][..], bytes.len()),
    };
    if strict && trailing_len > 0 {
        return Err(ToolError(
            "Invalid PTC store JSONL: unterminated trailing line".into(),
        ));
    }
    let entries = parse_complete_lines(complete, strict)?;
    Ok(ParsedStore {
        entries,
        valid_prefix_len: complete.len() as u64,
        needs_repair: trailing_len > 0,
    })
}

fn parse_complete_lines(
    complete: &[u8],
    strict: bool,
) -> Result<BTreeMap<String, Value>, ToolError> {
    let mut entries = BTreeMap::new();
    let mut pos = 0;
    while pos < complete.len() {
        let line_len = complete[pos..]
            .iter()
            .position(|&b| b == b'\n')
            .unwrap_or(complete.len() - pos);
        let line = std::str::from_utf8(&complete[pos..pos + line_len])
            .map_err(|err| ToolError(format!("Invalid PTC store JSONL: {err}")))?;
        let record = parse_record(line)?;
        apply_record(&mut entries, record, strict)?;
        pos += line_len + 1;
    }
    Ok(entries)
}

fn apply_record(
    entries: &mut BTreeMap<String, Value>,
    record: Record,
    strict: bool,
) -> Result<(), ToolError> {
    match record {
        Record::Set { key, value } => {
            if strict {
                check_value_size(&value)?;
            }
            entries.insert(key, value);
        }
        Record::Del { key } => {
            entries.remove(&key);
        }
    }
    Ok(())
}

fn check_value_size(value: &Value) -> Result<(), ToolError> {
    let serialized = serde_json::to_string(value)
        .map_err(|err| ToolError(format!("Invalid PTC store JSONL: {err}")))?;
    if serialized.len() > MAX_VALUE_BYTES {
        return Err(ToolError(format!(
            "Invalid PTC store JSONL: value exceeds {MAX_VALUE_BYTES} bytes"
        )));
    }
    Ok(())
}

fn parse_record(line: &str) -> Result<Record, ToolError> {
    let Value::Object(mut map) = serde_json::from_str::<Value>(line)
        .map_err(|err| ToolError(format!("Invalid PTC store JSONL: {err}")))?
    else {
        return Err(ToolError(
            "Invalid PTC store JSONL: record must be a JSON object".into(),
        ));
    };
    let op = take_string_field(&mut map, "op")?;
    let key = take_string_field(&mut map, "key")?;
    validate_key(&key).map_err(|err| ToolError(format!("Invalid PTC store JSONL: {err}")))?;
    parse_record_op(&op, key, map)
}

fn take_string_field(map: &mut Map<String, Value>, field: &str) -> Result<String, ToolError> {
    match map.remove(field) {
        Some(Value::String(text)) => Ok(text),
        _ => Err(ToolError(format!(
            "Invalid PTC store JSONL: missing string field '{field}'"
        ))),
    }
}

fn parse_record_op(
    op: &str,
    key: String,
    mut map: Map<String, Value>,
) -> Result<Record, ToolError> {
    match op {
        "set" => {
            let value = map.remove("value").ok_or_else(|| {
                ToolError("Invalid PTC store JSONL: set record missing 'value'".into())
            })?;
            ensure_no_extra_fields(&map)?;
            Ok(Record::Set { key, value })
        }
        "del" => {
            ensure_no_extra_fields(&map)?;
            Ok(Record::Del { key })
        }
        _ => Err(ToolError(format!(
            "Invalid PTC store JSONL: unknown op '{op}'"
        ))),
    }
}

fn ensure_no_extra_fields(map: &Map<String, Value>) -> Result<(), ToolError> {
    if map.is_empty() {
        Ok(())
    } else {
        Err(ToolError(
            "Invalid PTC store JSONL: unexpected fields in record".into(),
        ))
    }
}

enum EntryState {
    Missing,
    Dir,
    File,
}

fn inspect_no_symlink(path: &Path) -> Result<EntryState, ToolError> {
    match fs::symlink_metadata(path) {
        Ok(meta) => classify_metadata(path, &meta),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(EntryState::Missing),
        Err(err) => Err(ToolError(format!(
            "Failed to inspect PTC store path {}: {err}",
            path.display()
        ))),
    }
}

fn classify_metadata(path: &Path, meta: &fs::Metadata) -> Result<EntryState, ToolError> {
    if meta.file_type().is_symlink() {
        return Err(ToolError(format!(
            "Refusing symlink in PTC store path: {}",
            path.display()
        )));
    }
    if meta.is_dir() {
        return Ok(EntryState::Dir);
    }
    if meta.is_file() {
        return Ok(EntryState::File);
    }
    Err(ToolError(format!(
        "Unexpected non-regular entry in PTC store path: {}",
        path.display()
    )))
}

fn state_parent(state_root: &Path) -> Option<&Path> {
    state_root
        .parent()
        .filter(|parent| parent.file_name() == Some(OsStr::new("state")))
}

fn verify_dir_slot(path: &Path) -> Result<bool, ToolError> {
    match inspect_no_symlink(path)? {
        EntryState::Missing => Ok(false),
        EntryState::Dir => Ok(true),
        EntryState::File => Err(ToolError(format!(
            "Expected directory in PTC store path: {}",
            path.display()
        ))),
    }
}

fn verify_file_slot(path: &Path) -> Result<bool, ToolError> {
    match inspect_no_symlink(path)? {
        EntryState::Missing => Ok(false),
        EntryState::File => Ok(true),
        EntryState::Dir => Err(ToolError(format!(
            "Expected regular file in PTC store path: {}",
            path.display()
        ))),
    }
}

fn existing_session_dir(state_root: &Path, session_id: &str) -> Result<Option<PathBuf>, ToolError> {
    if !verify_root_ancestors(state_root)? {
        return Ok(None);
    }
    let session_dir = state_root.join(session_id);
    Ok(verify_dir_slot(&session_dir)?.then_some(session_dir))
}

fn verify_root_ancestors(state_root: &Path) -> Result<bool, ToolError> {
    if let Some(state_dir) = state_parent(state_root)
        && !verify_dir_slot(state_dir)?
    {
        return Ok(false);
    }
    verify_dir_slot(state_root)
}

fn existing_store_file_in(session_dir: &Path) -> Result<Option<PathBuf>, ToolError> {
    let store_file = session_dir.join(STORE_FILENAME);
    Ok(verify_file_slot(&store_file)?.then_some(store_file))
}

fn existing_store_file(state_root: &Path, session_id: &str) -> Result<Option<PathBuf>, ToolError> {
    let Some(session_dir) = existing_session_dir(state_root, session_id)? else {
        return Ok(None);
    };
    existing_store_file_in(&session_dir)
}

fn lock_existing_session(
    state_root: &Path,
    session_id: &str,
) -> Result<Option<(File, PathBuf)>, ToolError> {
    if existing_session_dir(state_root, session_id)?.is_none() {
        return Ok(None);
    }
    let lock = acquire_state_lock(state_root)?;
    Ok(existing_session_dir(state_root, session_id)?.map(|dir| (lock, dir)))
}

fn acquire_state_lock(state_root: &Path) -> Result<File, ToolError> {
    let lock_path = state_root.join(LOCK_FILENAME);
    let file = private::open_lock(&lock_path).map_err(|err| {
        ToolError(format!(
            "Failed to open PTC store lock {}: {err}",
            lock_path.display()
        ))
    })?;
    let deadline = Instant::now() + LOCK_TIMEOUT;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                std::thread::sleep(LOCK_RETRY_DELAY);
            }
            Err(TryLockError::WouldBlock) => {
                return Err(ToolError(format!(
                    "PTC store is locked ({}); another process may be accessing it",
                    lock_path.display()
                )));
            }
            Err(TryLockError::Error(err)) => {
                return Err(ToolError(format!(
                    "Failed to lock PTC store {}: {err}",
                    lock_path.display()
                )));
            }
        }
    }
}

fn ensure_private_dir(path: &Path) -> Result<(), ToolError> {
    verify_dir_slot(path)?;
    private::create_dir_all(path).map_err(|err| {
        ToolError(format!(
            "Failed to create private PTC store directory {}: {err}",
            path.display()
        ))
    })
}

fn ensure_state_root(state_root: &Path) -> Result<(), ToolError> {
    if let Some(state_dir) = state_parent(state_root) {
        ensure_private_dir(state_dir)?;
    }
    ensure_private_dir(state_root)
}

fn ensure_session_dir(state_root: &Path, session_id: &str) -> Result<PathBuf, ToolError> {
    ensure_state_root(state_root)?;
    let session_dir = state_root.join(session_id);
    ensure_private_dir(&session_dir)?;
    Ok(session_dir)
}

fn sweep_stale_temps(session_dir: &Path) -> Result<(), ToolError> {
    let entries = fs::read_dir(session_dir).map_err(|err| {
        ToolError(format!(
            "Failed to list PTC session directory {}: {err}",
            session_dir.display()
        ))
    })?;
    for entry in entries {
        let entry =
            entry.map_err(|err| ToolError(format!("Failed to read PTC session entry: {err}")))?;
        let is_temp = entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with(TEMP_PREFIX));
        if !is_temp {
            continue;
        }
        let path = entry.path();
        if verify_file_slot(&path)? {
            fs::remove_file(&path).map_err(|err| {
                ToolError(format!(
                    "Failed to remove stale PTC temp file {}: {err}",
                    path.display()
                ))
            })?;
        }
    }
    Ok(())
}

fn append_line(
    store_file: &Path,
    offset: u64,
    needs_repair: bool,
    bytes: &[u8],
) -> Result<(), ToolError> {
    let mut file = open_write_nofollow(store_file)?;
    if needs_repair {
        file.set_len(offset)
            .map_err(|err| ToolError(format!("Failed to repair torn PTC store: {err}")))?;
    }
    if let Err(err) = write_at_offset(&mut file, offset, bytes) {
        let _ = file.set_len(offset);
        return Err(ToolError(format!("Failed to write PTC store: {err}")));
    }
    Ok(())
}

fn write_at_offset(file: &mut File, offset: u64, bytes: &[u8]) -> io::Result<()> {
    file.seek(SeekFrom::Start(offset))?;
    file.write_all(bytes)?;
    file.flush()
}

fn serialize_compacted(entries: &BTreeMap<String, Value>) -> Result<Vec<u8>, ToolError> {
    let mut out = Vec::new();
    for (key, value) in entries {
        let line = encode_set_record(key, value)?;
        if out.len().saturating_add(line.len()) > MAX_SESSION_BYTES {
            return Err(ToolError(format!(
                "PTC session store capacity exceeded (limit {MAX_SESSION_BYTES} bytes)"
            )));
        }
        out.extend_from_slice(line.as_bytes());
    }
    Ok(out)
}

fn compact_write(
    session_dir: &Path,
    store_file: &Path,
    entries: &BTreeMap<String, Value>,
) -> Result<(), ToolError> {
    let compacted = serialize_compacted(entries)?;
    let (mut tmp_file, tmp_path) = create_private_temp(session_dir)?;
    let mut guard = TempFileGuard::new(tmp_path.clone());
    tmp_file
        .write_all(&compacted)
        .and_then(|()| tmp_file.sync_all())
        .map_err(|err| ToolError(format!("Failed to write compacted PTC store: {err}")))?;
    drop(tmp_file);
    fs::rename(&tmp_path, store_file)
        .map_err(|err| ToolError(format!("Failed to replace PTC store: {err}")))?;
    guard.disarm();
    Ok(())
}

struct TempFileGuard {
    path: Option<PathBuf>,
}

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }
    fn disarm(&mut self) {
        self.path = None;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = fs::remove_file(path);
        }
    }
}

fn create_private_temp(session_dir: &Path) -> Result<(File, PathBuf), ToolError> {
    for _ in 0..64 {
        let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let candidate = session_dir.join(format!("{TEMP_PREFIX}{}.{seq}", std::process::id()));
        match private::create_temp(&candidate) {
            Ok(file) => return Ok((file, candidate)),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(ToolError(format!(
                    "Failed to create PTC store temp file: {err}"
                )));
            }
        }
    }
    Err(ToolError(
        "Failed to allocate unique PTC store temp file".into(),
    ))
}

fn open_read_nofollow(path: &Path) -> Result<File, ToolError> {
    private::open_read(path).map_err(|err| {
        ToolError(format!(
            "Failed to open PTC store {}: {err}",
            path.display()
        ))
    })
}

fn open_write_nofollow(path: &Path) -> Result<File, ToolError> {
    private::open_lock(path).map_err(|err| {
        ToolError(format!(
            "Failed to open PTC store for writing {}: {err}",
            path.display()
        ))
    })
}
