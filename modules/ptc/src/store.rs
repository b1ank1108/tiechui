use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use tiechui_module_api::{
    CancellationToken, ToolError,
    private::{self, EntryInfo, EntryKind, PrivateDir},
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

#[derive(Clone, Default)]
pub(crate) struct StoreWait {
    pub(crate) cancel: CancellationToken,
    pub(crate) deadline: Option<Instant>,
}

impl StoreWait {
    pub(crate) fn check(&self) -> Result<(), ToolError> {
        if self
            .deadline
            .is_some_and(|deadline| Instant::now() >= deadline)
        {
            return Err(ToolError("Wall-clock timeout exceeded".into()));
        }
        if self.cancel.is_cancelled() {
            return Err(ToolError("Operation aborted".into()));
        }
        Ok(())
    }

    fn lock_deadline(&self) -> Instant {
        let budget = Instant::now() + LOCK_TIMEOUT;
        match self.deadline {
            Some(deadline) if deadline < budget => deadline,
            _ => budget,
        }
    }

    fn check_lock_budget(&self, lock_deadline: Instant, lock_label: &str) -> Result<(), ToolError> {
        self.check()?;
        if Instant::now() >= lock_deadline {
            return Err(ToolError(format!(
                "PTC store is locked ({lock_label}); another process may be accessing it"
            )));
        }
        Ok(())
    }

    fn sleep_step(&self, lock_deadline: Instant) {
        let remaining = lock_deadline.saturating_duration_since(Instant::now());
        let delay = LOCK_RETRY_DELAY.min(remaining);
        if !delay.is_zero() {
            std::thread::sleep(delay);
        }
    }
}

struct StoreLockGuard {
    _mem: MutexGuard<'static, ()>,
    _file: File,
}

/// Active read-only inspection lock held by `chui doctor` over `state/ptc`.
pub struct DoctorLockGuard {
    _mem: MutexGuard<'static, ()>,
    _file: File,
}

/// Result of attempting to lock an existing `state/ptc` directory for inspection without creating `.lock`.
pub enum DoctorStateLock {
    NoLockFile,
    Acquired(DoctorLockGuard),
    Busy,
}

/// Pre-validated session store cleanup holding the state lock and directory handles until commit.
pub struct PreparedSessionStoreCleanup {
    _lock: StoreLockGuard,
    ptc_dir: PrivateDir,
    session_dir: PrivateDir,
    session_id: String,
    files: Vec<String>,
}

impl PreparedSessionStoreCleanup {
    /// Removes the pre-validated store files, removes the session directory, and syncs `state/ptc`.
    pub fn commit(self) -> Result<(), ToolError> {
        for name in &self.files {
            self.session_dir
                .unlink_file(OsStr::new(name))
                .map_err(|err| {
                    ToolError(format!("Failed to remove PTC store file '{name}': {err}"))
                })?;
        }
        drop(self.session_dir);
        self.ptc_dir
            .remove_subdir(&self.session_id)
            .map_err(|err| {
                ToolError(format!(
                    "Failed to remove PTC session directory '{}': {err}",
                    self.session_id
                ))
            })?;
        self.ptc_dir
            .sync()
            .map_err(|err| ToolError(format!("Failed to sync PTC state directory: {err}")))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StoreEntrySummary {
    pub(crate) key: String,
    pub(crate) value_type: &'static str,
    pub(crate) bytes: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StoreSummary {
    pub(crate) entries: Vec<StoreEntrySummary>,
    pub(crate) total_bytes: u64,
}

#[derive(Clone)]
pub(crate) struct SessionStore {
    store_root: Option<PathBuf>,
    session_id: String,
    session_path: Option<PathBuf>,
}

impl SessionStore {
    pub(crate) fn new(
        store_root: Option<PathBuf>,
        session_id: String,
        session_path: Option<PathBuf>,
    ) -> Self {
        Self {
            store_root,
            session_id,
            session_path,
        }
    }

    fn resolve_root(&self) -> Result<PathBuf, ToolError> {
        match &self.store_root {
            Some(root) => Ok(root.clone()),
            None => default_state_root(),
        }
    }

    fn normalized_owner(&self) -> Result<Option<String>, ToolError> {
        self.session_path
            .as_deref()
            .map(normalize_session_path)
            .transpose()
    }

    pub(crate) fn set(&self, key: &str, raw_json: &str, wait: &StoreWait) -> Result<(), ToolError> {
        let prepared = self.prepare_set_inputs(key, raw_json, wait)?;
        let (_lock, ptc_dir) = self.acquire_write_state(wait)?;
        let req = SetRequest {
            session_id: &self.session_id,
            owner_path: prepared.owner_path.as_deref(),
            owner_line: prepared.owner_line.as_deref(),
            key,
            value: prepared.value,
            line: &prepared.line,
            wait,
        };
        persist_set(&ptc_dir, req)
    }

    fn prepare_set_inputs(
        &self,
        key: &str,
        raw_json: &str,
        wait: &StoreWait,
    ) -> Result<PreparedSet, ToolError> {
        wait.check()?;
        validate_session_id(&self.session_id)?;
        validate_key(key)?;
        let value = parse_and_check_value(raw_json)?;
        let line = encode_and_verify_set_record(key, &value)?;
        let owner_path = self.normalized_owner()?;
        let owner_line = owner_path
            .as_deref()
            .map(encode_and_verify_owner_record)
            .transpose()?;
        Ok(PreparedSet {
            value,
            line,
            owner_path,
            owner_line,
        })
    }

    fn acquire_write_state(
        &self,
        wait: &StoreWait,
    ) -> Result<(StoreLockGuard, PrivateDir), ToolError> {
        let state_root = self.resolve_root()?;
        let lock_deadline = wait.lock_deadline();
        let ptc_dir = ensure_state_root(&state_root)?;
        let lock = acquire_state_lock(&ptc_dir, &state_root, wait, lock_deadline)?;
        wait.check()?;
        Ok((lock, ptc_dir))
    }

    fn lock_existing(&self, wait: &StoreWait) -> Result<Option<LockedSession>, ToolError> {
        wait.check()?;
        let owner_path = self.normalized_owner()?;
        let state_root = self.resolve_root()?;
        let lock_deadline = wait.lock_deadline();
        let Some((lock, ptc_dir, session_dir)) =
            lock_existing_session(&state_root, &self.session_id, wait, lock_deadline)?
        else {
            return Ok(None);
        };
        Ok(Some(LockedSession {
            _lock: lock,
            ptc_dir,
            session_dir,
            owner_path,
        }))
    }

    fn read_store_if_exists(&self, wait: &StoreWait) -> Result<Option<ParsedStore>, ToolError> {
        let Some(locked) = self.lock_existing(wait)? else {
            return Ok(None);
        };
        read_owned_store(
            &self.session_id,
            &locked.session_dir,
            locked.owner_path.as_deref(),
        )
    }

    pub(crate) fn get(&self, key: &str, wait: &StoreWait) -> Result<Option<String>, ToolError> {
        validate_session_id(&self.session_id)?;
        validate_key(key)?;
        let Some(parsed) = self.read_store_if_exists(wait)? else {
            return Ok(None);
        };
        parsed
            .entries
            .get(key)
            .map(serialize_json_value)
            .transpose()
    }

    pub(crate) fn keys(&self, wait: &StoreWait) -> Result<Vec<String>, ToolError> {
        validate_session_id(&self.session_id)?;
        let Some(parsed) = self.read_store_if_exists(wait)? else {
            return Ok(Vec::new());
        };
        Ok(parsed.entries.into_keys().collect())
    }

    pub(crate) fn summary(&self, wait: &StoreWait) -> Result<Option<StoreSummary>, ToolError> {
        let Some(parsed) = self.read_store_readonly(wait)? else {
            return Ok(None);
        };
        summarize_entries(parsed.entries)
    }

    fn read_store_readonly(&self, wait: &StoreWait) -> Result<Option<ParsedStore>, ToolError> {
        wait.check()?;
        validate_session_id(&self.session_id)?;
        let owner_path = self.normalized_owner()?;
        let state_root = self.resolve_root()?;
        read_session_store_readonly(&state_root, &self.session_id, owner_path.as_deref(), wait)
    }

    pub(crate) fn delete(&self, key: &str, wait: &StoreWait) -> Result<bool, ToolError> {
        validate_session_id(&self.session_id)?;
        validate_key(key)?;
        let line = encode_and_verify_del_record(key)?;
        let Some(locked) = self.lock_existing(wait)? else {
            return Ok(false);
        };
        persist_delete(&locked, &self.session_id, key, &line, wait)
    }
}

fn read_session_store_readonly(
    state_root: &Path,
    session_id: &str,
    owner_path: Option<&str>,
    wait: &StoreWait,
) -> Result<Option<ParsedStore>, ToolError> {
    let Some(ptc_dir) = open_existing_state_root(state_root)? else {
        return Ok(None);
    };
    let _lock = lock_existing_lock_if_present(&ptc_dir, state_root, wait)?;
    let Some(session_dir) = open_existing_subdir(&ptc_dir, session_id)? else {
        return Ok(None);
    };
    read_owned_store(session_id, &session_dir, owner_path)
}

fn lock_existing_lock_if_present(
    ptc_dir: &PrivateDir,
    state_root: &Path,
    wait: &StoreWait,
) -> Result<Option<StoreLockGuard>, ToolError> {
    let lock_label = state_root.join(LOCK_FILENAME).display().to_string();
    let Some(lock_file) = ptc_dir
        .open_existing_lock(LOCK_FILENAME)
        .map_err(|err| ToolError(format!("Failed to open PTC store lock {lock_label}: {err}")))?
    else {
        return Ok(None);
    };
    acquire_lock_guard(lock_file, &lock_label, wait, wait.lock_deadline()).map(Some)
}

fn summarize_entries(entries: BTreeMap<String, Value>) -> Result<Option<StoreSummary>, ToolError> {
    if entries.is_empty() {
        return Ok(None);
    }
    let mut items = Vec::with_capacity(entries.len());
    let mut total_bytes = 0u64;
    for (key, value) in entries {
        let bytes = serialized_json_len(&value)?;
        total_bytes = total_bytes.saturating_add(bytes as u64);
        items.push(StoreEntrySummary {
            key,
            value_type: value_type(&value),
            bytes,
        });
    }
    Ok(Some(StoreSummary {
        entries: items,
        total_bytes,
    }))
}

fn value_type(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

struct ByteCounter(usize);

impl Write for ByteCounter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0 = self.0.saturating_add(buf.len());
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn serialized_json_len(value: &Value) -> Result<usize, ToolError> {
    let mut counter = ByteCounter(0);
    serde_json::to_writer(&mut counter, value)
        .map_err(|err| ToolError(format!("Failed to measure stored value: {err}")))?;
    Ok(counter.0)
}

struct PreparedSet {
    value: Value,
    line: String,
    owner_path: Option<String>,
    owner_line: Option<String>,
}

struct LockedSession {
    _lock: StoreLockGuard,
    ptc_dir: PrivateDir,
    session_dir: PrivateDir,
    owner_path: Option<String>,
}

struct SetRequest<'a> {
    session_id: &'a str,
    owner_path: Option<&'a str>,
    owner_line: Option<&'a str>,
    key: &'a str,
    value: Value,
    line: &'a str,
    wait: &'a StoreWait,
}

fn read_owned_store(
    session_id: &str,
    session_dir: &PrivateDir,
    owner_path: Option<&str>,
) -> Result<Option<ParsedStore>, ToolError> {
    let Some(file) = open_store_read(session_dir)? else {
        return Ok(None);
    };
    let parsed = read_and_parse(&file, false)?;
    verify_store_ownership(session_id, &parsed, owner_path)?;
    Ok(Some(parsed))
}

fn serialize_json_value(value: &Value) -> Result<String, ToolError> {
    serde_json::to_string(value)
        .map_err(|err| ToolError(format!("Failed to serialize stored value: {err}")))
}

fn write_mutation(
    session_dir: &PrivateDir,
    parsed: &ParsedStore,
    payload: &str,
    is_new_file: bool,
) -> Result<(), ToolError> {
    let projected = parsed.valid_prefix_len.saturating_add(payload.len() as u64);
    if projected <= MAX_SESSION_BYTES as u64 {
        append_line(
            session_dir,
            parsed.valid_prefix_len,
            parsed.needs_repair,
            payload.as_bytes(),
            is_new_file,
        )
    } else {
        compact_write(session_dir, parsed.owner.as_deref(), &parsed.entries)
    }
}

struct LoadedSetTarget {
    session_dir: Option<PrivateDir>,
    parsed: ParsedStore,
    is_new_file: bool,
}

fn load_existing_for_set(
    ptc_dir: &PrivateDir,
    session_id: &str,
) -> Result<LoadedSetTarget, ToolError> {
    let Some(session_dir) = open_existing_subdir(ptc_dir, session_id)? else {
        return Ok(LoadedSetTarget {
            session_dir: None,
            parsed: ParsedStore::default(),
            is_new_file: true,
        });
    };
    let (parsed, is_new_file) = match open_store_read(&session_dir)? {
        Some(file) => (read_and_parse(&file, false)?, false),
        None => (ParsedStore::default(), true),
    };
    Ok(LoadedSetTarget {
        session_dir: Some(session_dir),
        parsed,
        is_new_file,
    })
}

fn persist_set(ptc_dir: &PrivateDir, req: SetRequest<'_>) -> Result<(), ToolError> {
    let target = load_existing_for_set(ptc_dir, req.session_id)?;
    persist_set_target(ptc_dir, target, req)
}

fn persist_set_target(
    ptc_dir: &PrivateDir,
    mut target: LoadedSetTarget,
    req: SetRequest<'_>,
) -> Result<(), ToolError> {
    verify_store_ownership(req.session_id, &target.parsed, req.owner_path)?;
    req.wait.check()?;
    let session_dir = match target.session_dir {
        Some(dir) => {
            tighten_dir(&dir, req.session_id)?;
            dir
        }
        None => ensure_subdir(ptc_dir, req.session_id)?,
    };
    sweep_stale_temps(&session_dir)?;
    let payload = prepare_set_payload(&mut target.parsed, req.owner_path, req.owner_line, req.line);
    target.parsed.entries.insert(req.key.to_owned(), req.value);
    write_mutation(&session_dir, &target.parsed, &payload, target.is_new_file)
}

fn prepare_set_payload(
    parsed: &mut ParsedStore,
    owner_path: Option<&str>,
    owner_line: Option<&str>,
    line: &str,
) -> String {
    if parsed.owner.is_none()
        && let (Some(path), Some(header)) = (owner_path, owner_line)
    {
        parsed.owner = Some(path.to_owned());
        return format!("{header}{line}");
    }
    line.to_owned()
}

fn persist_delete(
    locked: &LockedSession,
    session_id: &str,
    key: &str,
    line: &str,
    wait: &StoreWait,
) -> Result<bool, ToolError> {
    let Some(mut parsed) = read_owned_store(
        session_id,
        &locked.session_dir,
        locked.owner_path.as_deref(),
    )?
    else {
        return Ok(false);
    };
    if parsed.entries.remove(key).is_none() {
        return Ok(false);
    }
    wait.check()?;
    write_delete_mutation(
        &locked.ptc_dir,
        &locked.session_dir,
        session_id,
        &parsed,
        line,
    )?;
    Ok(true)
}

fn write_delete_mutation(
    ptc_dir: &PrivateDir,
    session_dir: &PrivateDir,
    session_id: &str,
    parsed: &ParsedStore,
    line: &str,
) -> Result<(), ToolError> {
    tighten_dir(ptc_dir, "ptc")?;
    tighten_dir(session_dir, session_id)?;
    sweep_stale_temps(session_dir)?;
    write_mutation(session_dir, parsed, line, false)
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
    let file = private::open_read(path).map_err(|err| {
        ToolError(format!(
            "Failed to open PTC store {}: {err}",
            path.display()
        ))
    })?;
    let _ = read_and_parse(&file, true)?;
    Ok(())
}

/// Attempts to acquire the existing `state/ptc/.lock` without creating it, for read-only diagnostics.
pub fn try_lock_existing_state_for_doctor(ptc_dir: &Path) -> Result<DoctorStateLock, ToolError> {
    let Some(dir) = open_existing_state_root(ptc_dir)? else {
        return Ok(DoctorStateLock::NoLockFile);
    };
    let Some(file) = dir
        .open_existing_lock(LOCK_FILENAME)
        .map_err(|err| ToolError(format!("Failed to inspect PTC store lock: {err}")))?
    else {
        return Ok(DoctorStateLock::NoLockFile);
    };
    let Some(mem) = try_mem_lock() else {
        return Ok(DoctorStateLock::Busy);
    };
    match file.try_lock() {
        Ok(()) => Ok(DoctorStateLock::Acquired(DoctorLockGuard {
            _mem: mem,
            _file: file,
        })),
        Err(std::fs::TryLockError::WouldBlock) => Ok(DoctorStateLock::Busy),
        Err(std::fs::TryLockError::Error(err)) => Err(ToolError(format!(
            "Failed to lock PTC store for inspection: {err}"
        ))),
    }
}

/// Locks `state/ptc`, validates every entry in `<session_id>`, and verifies session ownership
/// before the caller trashes the session file.
pub fn prepare_session_store_cleanup(
    home: &Path,
    session_id: &str,
    session_path: &Path,
    cancel: &CancellationToken,
) -> Result<Option<PreparedSessionStoreCleanup>, ToolError> {
    let wait = StoreWait {
        cancel: cancel.clone(),
        deadline: None,
    };
    wait.check()?;
    validate_session_id(session_id)?;
    if is_symlink_path(session_path)? {
        return Ok(None);
    }
    let expected_owner = normalize_session_path(session_path)?;
    let state_root = home.join("state").join("ptc");
    prepare_cleanup_inner(&state_root, session_id, Some(&expected_owner), &wait)
}

fn is_symlink_path(path: &Path) -> Result<bool, ToolError> {
    match fs::symlink_metadata(path) {
        Ok(meta) => Ok(meta.file_type().is_symlink()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(ToolError(format!(
            "Failed to inspect session path {}: {err}",
            path.display()
        ))),
    }
}

pub fn remove_session_store(state_root: &Path, session_id: &str) -> Result<(), ToolError> {
    validate_session_id(session_id)?;
    let wait = StoreWait::default();
    if let Some(cleanup) = prepare_cleanup_inner(state_root, session_id, None, &wait)? {
        cleanup.commit()?;
    }
    Ok(())
}

pub fn remove_session_store_for_home(home: &Path, session_id: &str) -> Result<(), ToolError> {
    remove_session_store(&home.join("state").join("ptc"), session_id)
}

fn prepare_cleanup_inner(
    state_root: &Path,
    session_id: &str,
    expected_owner: Option<&str>,
    wait: &StoreWait,
) -> Result<Option<PreparedSessionStoreCleanup>, ToolError> {
    let lock_deadline = wait.lock_deadline();
    let Some((lock, ptc_dir, session_dir)) =
        lock_existing_session(state_root, session_id, wait, lock_deadline)?
    else {
        return Ok(None);
    };
    let files = inspect_claimed_session_entries(&session_dir)?;
    if !cleanup_owner_matches(&session_dir, &files, expected_owner)? {
        return Ok(None);
    }
    wait.check()?;
    Ok(Some(PreparedSessionStoreCleanup {
        _lock: lock,
        ptc_dir,
        session_dir,
        session_id: session_id.to_owned(),
        files,
    }))
}

fn cleanup_owner_matches(
    session_dir: &PrivateDir,
    files: &[String],
    expected_owner: Option<&str>,
) -> Result<bool, ToolError> {
    let Some(expected) = expected_owner else {
        return Ok(true);
    };
    if !files.iter().any(|name| name == STORE_FILENAME) {
        return Ok(true);
    }
    let Some(file) = open_store_read(session_dir)? else {
        return Ok(true);
    };
    let parsed = read_and_parse(&file, false)?;
    Ok(parsed.owner.as_deref() == Some(expected))
}

fn inspect_claimed_session_entries(session_dir: &PrivateDir) -> Result<Vec<String>, ToolError> {
    let raw_names = session_dir
        .entry_names()
        .map_err(|err| ToolError(format!("Failed to list PTC session directory: {err}")))?;
    let mut claimed = Vec::with_capacity(raw_names.len());
    for raw_name in raw_names {
        let name = raw_name.to_str().ok_or_else(|| {
            ToolError("Unexpected non-UTF-8 entry in PTC session directory".into())
        })?;
        if !is_claimed_session_entry(name) {
            return Err(ToolError(format!(
                "Refusing to remove unexpected entry '{name}' in PTC session directory"
            )));
        }
        let info = session_dir.inspect_entry(&raw_name).map_err(|err| {
            ToolError(format!(
                "Failed to inspect PTC session entry '{name}': {err}"
            ))
        })?;
        validate_claimed_entry_info(name, info)?;
        claimed.push(name.to_owned());
    }
    Ok(claimed)
}

fn validate_claimed_entry_info(name: &str, info: EntryInfo) -> Result<(), ToolError> {
    if info.kind == EntryKind::Symlink {
        return Err(ToolError(format!(
            "Refusing symlink '{name}' in PTC session directory"
        )));
    }
    if info.kind != EntryKind::File {
        return Err(ToolError(format!(
            "Refusing non-regular entry '{name}' in PTC session directory"
        )));
    }
    if !info.owned_by_current_user {
        return Err(ToolError(format!(
            "Refusing unowned entry '{name}' in PTC session directory"
        )));
    }
    if info.link_count != 1 {
        return Err(ToolError(format!(
            "Refusing hardlinked entry '{name}' in PTC session directory"
        )));
    }
    Ok(())
}

fn is_ptc_temp_filename(name: &str) -> bool {
    let Some(rest) = name.strip_prefix(TEMP_PREFIX) else {
        return false;
    };
    let Some((pid, seq)) = rest.split_once('.') else {
        return false;
    };
    is_ascii_digits(pid)
        && pid.parse::<u32>().is_ok()
        && is_ascii_digits(seq)
        && seq.parse::<u64>().is_ok()
}

fn is_ascii_digits(raw: &str) -> bool {
    !raw.is_empty() && raw.bytes().all(|byte| byte.is_ascii_digit())
}

fn is_claimed_session_entry(name: &str) -> bool {
    name == STORE_FILENAME || is_ptc_temp_filename(name)
}

pub(crate) fn default_state_root() -> Result<PathBuf, ToolError> {
    resolve_state_root_from(
        std::env::var_os("TIECHUI_HOME"),
        tiechui_module_api::user_home(),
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

fn normalize_session_path(path: &Path) -> Result<String, ToolError> {
    let canonical = match fs::canonicalize(path) {
        Ok(resolved) => resolved,
        Err(err) if err.kind() == io::ErrorKind::NotFound => canonicalize_missing_leaf(path)?,
        Err(err) => {
            return Err(ToolError(format!(
                "Failed to resolve session path {}: {err}",
                path.display()
            )));
        }
    };
    if !canonical.is_absolute() {
        return Err(ToolError(format!(
            "Session path must be absolute: {}",
            canonical.display()
        )));
    }
    let text = canonical
        .to_str()
        .ok_or_else(|| ToolError("Session path must be valid UTF-8".into()))?;
    validate_owner_path(text)?;
    Ok(text.to_owned())
}

fn canonicalize_missing_leaf(path: &Path) -> Result<PathBuf, ToolError> {
    let parent = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .ok_or_else(|| {
            ToolError(format!(
                "Session path has no parent directory: {}",
                path.display()
            ))
        })?;
    let name = path
        .file_name()
        .ok_or_else(|| ToolError(format!("Session path has no file name: {}", path.display())))?;
    let canonical_parent = fs::canonicalize(parent).map_err(|err| {
        ToolError(format!(
            "Failed to resolve session parent {}: {err}",
            parent.display()
        ))
    })?;
    Ok(canonical_parent.join(name))
}

fn validate_owner_path(path: &str) -> Result<(), ToolError> {
    if path.is_empty() || path.chars().any(char::is_control) || !Path::new(path).is_absolute() {
        return Err(ToolError(
            "Invalid PTC store JSONL: owner path must be a non-empty absolute path".into(),
        ));
    }
    Ok(())
}

fn verify_store_ownership(
    session_id: &str,
    parsed: &ParsedStore,
    caller_owner: Option<&str>,
) -> Result<(), ToolError> {
    match (caller_owner, parsed.owner.as_deref()) {
        (Some(caller), Some(recorded)) if caller == recorded => Ok(()),
        (Some(_), Some(_)) => Err(ToolError(format!(
            "PTC store for session '{session_id}' belongs to a different session file"
        ))),
        (Some(_), None) if parsed.has_records => Err(ToolError(format!(
            "PTC store for session '{session_id}' has no verified session ownership"
        ))),
        (Some(_), None) => Ok(()),
        (None, Some(_)) => Err(ToolError(format!(
            "PTC store for session '{session_id}' requires verified session ownership"
        ))),
        (None, None) => Ok(()),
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
    check_value_size(&value)?;
    Ok(value)
}

fn encode_owner_record(path: &str) -> Result<String, ToolError> {
    let mut line = serde_json::to_string(&json!({ "op": "owner", "path": path }))
        .map_err(|err| ToolError(format!("Failed to encode store owner record: {err}")))?;
    line.push('\n');
    Ok(line)
}

fn encode_and_verify_owner_record(path: &str) -> Result<String, ToolError> {
    let line = encode_owner_record(path)?;
    match parse_record(line.trim_end_matches('\n'))? {
        Record::Owner { .. } => Ok(line),
        _ => Err(ToolError(
            "Encoded PTC store owner record failed verification".into(),
        )),
    }
}

fn encode_set_record(key: &str, value: &Value) -> Result<String, ToolError> {
    let mut line = serde_json::to_string(&json!({ "op": "set", "key": key, "value": value }))
        .map_err(|err| ToolError(format!("Failed to encode store record: {err}")))?;
    line.push('\n');
    Ok(line)
}

fn encode_and_verify_set_record(key: &str, value: &Value) -> Result<String, ToolError> {
    let line = encode_set_record(key, value)?;
    match parse_record(line.trim_end_matches('\n'))? {
        Record::Set { value, .. } => {
            check_value_size(&value)?;
            Ok(line)
        }
        _ => Err(ToolError(
            "Encoded PTC store record failed verification".into(),
        )),
    }
}

fn encode_del_record(key: &str) -> Result<String, ToolError> {
    let mut line = serde_json::to_string(&json!({ "op": "del", "key": key }))
        .map_err(|err| ToolError(format!("Failed to encode store delete record: {err}")))?;
    line.push('\n');
    Ok(line)
}

fn encode_and_verify_del_record(key: &str) -> Result<String, ToolError> {
    let line = encode_del_record(key)?;
    match parse_record(line.trim_end_matches('\n'))? {
        Record::Del { .. } => Ok(line),
        _ => Err(ToolError(
            "Encoded PTC store delete record failed verification".into(),
        )),
    }
}

enum Record {
    Owner { path: String },
    Set { key: String, value: Value },
    Del { key: String },
}

#[derive(Default)]
struct ParsedStore {
    owner: Option<String>,
    entries: BTreeMap<String, Value>,
    valid_prefix_len: u64,
    needs_repair: bool,
    has_records: bool,
}

fn read_and_parse(file: &File, strict: bool) -> Result<ParsedStore, ToolError> {
    let mut bytes = Vec::new();
    file.take(MAX_SESSION_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|err| ToolError(format!("Failed to read PTC store: {err}")))?;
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
    let (owner, entries) = parse_complete_lines(complete)?;
    Ok(ParsedStore {
        owner,
        entries,
        valid_prefix_len: complete.len() as u64,
        needs_repair: trailing_len > 0,
        has_records: !complete.is_empty(),
    })
}

fn parse_complete_lines(
    complete: &[u8],
) -> Result<(Option<String>, BTreeMap<String, Value>), ToolError> {
    let mut owner = None;
    let mut entries = BTreeMap::new();
    let mut pos = 0;
    let mut line_index = 0usize;
    while pos < complete.len() {
        let line_len = complete[pos..]
            .iter()
            .position(|&b| b == b'\n')
            .unwrap_or(complete.len() - pos);
        let line = std::str::from_utf8(&complete[pos..pos + line_len])
            .map_err(|err| ToolError(format!("Invalid PTC store JSONL: {err}")))?;
        let record = parse_record(line)?;
        apply_record(&mut owner, &mut entries, record, line_index)?;
        pos += line_len + 1;
        line_index += 1;
    }
    Ok((owner, entries))
}

fn apply_record(
    owner: &mut Option<String>,
    entries: &mut BTreeMap<String, Value>,
    record: Record,
    line_index: usize,
) -> Result<(), ToolError> {
    match record {
        Record::Owner { path } => {
            if line_index != 0 || owner.is_some() {
                return Err(ToolError(
                    "Invalid PTC store JSONL: owner record must appear only as the first line"
                        .into(),
                ));
            }
            *owner = Some(path);
        }
        Record::Set { key, value } => {
            check_value_size(&value)?;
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
    if op == "owner" {
        return parse_owner_record(map);
    }
    let key = take_string_field(&mut map, "key")?;
    validate_key(&key).map_err(|err| ToolError(format!("Invalid PTC store JSONL: {err}")))?;
    parse_mutation_record(&op, key, map)
}

fn parse_owner_record(mut map: Map<String, Value>) -> Result<Record, ToolError> {
    let path = take_string_field(&mut map, "path")?;
    validate_owner_path(&path)?;
    ensure_no_extra_fields(&map)?;
    Ok(Record::Owner { path })
}

fn take_string_field(map: &mut Map<String, Value>, field: &str) -> Result<String, ToolError> {
    match map.remove(field) {
        Some(Value::String(text)) => Ok(text),
        _ => Err(ToolError(format!(
            "Invalid PTC store JSONL: missing string field '{field}'"
        ))),
    }
}

fn parse_mutation_record(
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

fn home_for_state_ptc(state_root: &Path) -> Option<&Path> {
    if state_root.file_name() != Some(OsStr::new("ptc")) {
        return None;
    }
    let state_dir = state_root.parent()?;
    if state_dir.file_name() != Some(OsStr::new("state")) {
        return None;
    }
    state_dir
        .parent()
        .filter(|home| !home.as_os_str().is_empty())
}

fn open_existing_state_root(state_root: &Path) -> Result<Option<PrivateDir>, ToolError> {
    if let Some(home) = home_for_state_ptc(state_root) {
        let Some(home_dir) = PrivateDir::open_existing_parent(home).map_err(|err| {
            ToolError(format!(
                "Failed to open PTC home directory {}: {err}",
                home.display()
            ))
        })?
        else {
            return Ok(None);
        };
        let Some(state_dir) = open_existing_parent_subdir(&home_dir, "state")? else {
            return Ok(None);
        };
        return open_existing_subdir(&state_dir, "ptc");
    }
    PrivateDir::open_existing(state_root).map_err(|err| {
        ToolError(format!(
            "Failed to open PTC state directory {}: {err}",
            state_root.display()
        ))
    })
}

fn ensure_state_root(state_root: &Path) -> Result<PrivateDir, ToolError> {
    if let Some(home) = home_for_state_ptc(state_root) {
        let home_dir = match PrivateDir::open_existing_parent(home).map_err(|err| {
            ToolError(format!(
                "Failed to open PTC home directory {}: {err}",
                home.display()
            ))
        })? {
            Some(dir) => dir,
            None => PrivateDir::open_or_create_root(home).map_err(|err| {
                ToolError(format!(
                    "Failed to create private PTC home directory {}: {err}",
                    home.display()
                ))
            })?,
        };
        let state_dir = ensure_subdir(&home_dir, "state")?;
        return ensure_subdir(&state_dir, "ptc");
    }
    PrivateDir::open_or_create_root(state_root).map_err(|err| {
        ToolError(format!(
            "Failed to create private PTC state directory {}: {err}",
            state_root.display()
        ))
    })
}

fn open_existing_subdir(parent: &PrivateDir, name: &str) -> Result<Option<PrivateDir>, ToolError> {
    parent.open_subdir(name).map_err(|err| {
        ToolError(format!(
            "Failed to open PTC directory component '{name}': {err}"
        ))
    })
}

fn open_existing_parent_subdir(
    parent: &PrivateDir,
    name: &str,
) -> Result<Option<PrivateDir>, ToolError> {
    parent.open_parent_subdir(name).map_err(|err| {
        ToolError(format!(
            "Failed to open PTC directory component '{name}': {err}"
        ))
    })
}

fn ensure_subdir(parent: &PrivateDir, name: &str) -> Result<PrivateDir, ToolError> {
    parent.ensure_subdir(name).map_err(|err| {
        ToolError(format!(
            "Failed to create private PTC directory component '{name}': {err}"
        ))
    })
}

fn tighten_dir(dir: &PrivateDir, name: &str) -> Result<(), ToolError> {
    dir.tighten().map_err(|err| {
        ToolError(format!(
            "Failed to tighten private PTC directory component '{name}': {err}"
        ))
    })
}

fn open_store_read(session_dir: &PrivateDir) -> Result<Option<File>, ToolError> {
    session_dir
        .open_read(STORE_FILENAME)
        .map_err(|err| ToolError(format!("Failed to open PTC store: {err}")))
}

fn try_mem_lock() -> Option<MutexGuard<'static, ()>> {
    match STORE_LOCK.try_lock() {
        Ok(guard) => Some(guard),
        Err(std::sync::TryLockError::Poisoned(err)) => Some(err.into_inner()),
        Err(std::sync::TryLockError::WouldBlock) => None,
    }
}

fn acquire_state_lock(
    ptc_dir: &PrivateDir,
    state_root: &Path,
    wait: &StoreWait,
    lock_deadline: Instant,
) -> Result<StoreLockGuard, ToolError> {
    let lock_label = state_root.join(LOCK_FILENAME).display().to_string();
    let file = ptc_dir
        .open_read_write(LOCK_FILENAME)
        .map_err(|err| ToolError(format!("Failed to open PTC store lock {lock_label}: {err}")))?;
    acquire_lock_guard(file, &lock_label, wait, lock_deadline)
}

fn open_session_lock_file(
    ptc_dir: &PrivateDir,
    session_id: &str,
    lock_label: &str,
) -> Result<Option<File>, ToolError> {
    let existing = ptc_dir
        .open_existing_lock(LOCK_FILENAME)
        .map_err(|err| ToolError(format!("Failed to open PTC store lock {lock_label}: {err}")))?;
    if existing.is_some() {
        return Ok(existing);
    }
    if open_existing_subdir(ptc_dir, session_id)?.is_none() {
        return Ok(None);
    }
    ptc_dir
        .open_read_write(LOCK_FILENAME)
        .map(Some)
        .map_err(|err| ToolError(format!("Failed to open PTC store lock {lock_label}: {err}")))
}

fn lock_existing_session(
    state_root: &Path,
    session_id: &str,
    wait: &StoreWait,
    lock_deadline: Instant,
) -> Result<Option<(StoreLockGuard, PrivateDir, PrivateDir)>, ToolError> {
    let Some(ptc_dir) = open_existing_state_root(state_root)? else {
        return Ok(None);
    };
    let lock_label = state_root.join(LOCK_FILENAME).display().to_string();
    let Some(lock_file) = open_session_lock_file(&ptc_dir, session_id, &lock_label)? else {
        return Ok(None);
    };
    let lock = acquire_lock_guard(lock_file, &lock_label, wait, lock_deadline)?;
    let Some(session_dir) = open_existing_subdir(&ptc_dir, session_id)? else {
        return Ok(None);
    };
    Ok(Some((lock, ptc_dir, session_dir)))
}

fn acquire_lock_guard(
    file: File,
    lock_label: &str,
    wait: &StoreWait,
    lock_deadline: Instant,
) -> Result<StoreLockGuard, ToolError> {
    loop {
        wait.check_lock_budget(lock_deadline, lock_label)?;
        let Some(mem) = try_mem_lock() else {
            wait.sleep_step(lock_deadline);
            continue;
        };
        match file.try_lock() {
            Ok(()) => {
                wait.check()?;
                return Ok(StoreLockGuard {
                    _mem: mem,
                    _file: file,
                });
            }
            Err(std::fs::TryLockError::WouldBlock) => {
                drop(mem);
                wait.sleep_step(lock_deadline);
            }
            Err(std::fs::TryLockError::Error(err)) => {
                return Err(ToolError(format!(
                    "Failed to lock PTC store {lock_label}: {err}"
                )));
            }
        }
    }
}

fn sweep_stale_temps(session_dir: &PrivateDir) -> Result<(), ToolError> {
    let entries = session_dir
        .entry_names()
        .map_err(|err| ToolError(format!("Failed to list PTC session directory: {err}")))?;
    for raw_name in entries {
        let Some(name) = raw_name.to_str() else {
            continue;
        };
        if !is_ptc_temp_filename(name) {
            continue;
        }
        let info = session_dir.inspect_entry(&raw_name).map_err(|err| {
            ToolError(format!(
                "Failed to inspect stale PTC temp file '{name}': {err}"
            ))
        })?;
        validate_claimed_entry_info(name, info)?;
        session_dir.unlink_file(&raw_name).map_err(|err| {
            ToolError(format!(
                "Failed to remove stale PTC temp file '{name}': {err}"
            ))
        })?;
    }
    Ok(())
}

fn append_line(
    session_dir: &PrivateDir,
    offset: u64,
    needs_repair: bool,
    bytes: &[u8],
    is_new_file: bool,
) -> Result<(), ToolError> {
    let mut file = session_dir
        .open_read_write(STORE_FILENAME)
        .map_err(|err| ToolError(format!("Failed to open PTC store for writing: {err}")))?;
    if needs_repair {
        file.set_len(offset)
            .map_err(|err| ToolError(format!("Failed to repair torn PTC store: {err}")))?;
    }
    if let Err(err) = write_at_offset(&mut file, offset, bytes) {
        let _ = file.set_len(offset);
        return Err(ToolError(format!("Failed to write PTC store: {err}")));
    }
    if is_new_file {
        session_dir
            .sync()
            .map_err(|err| ToolError(format!("Failed to sync PTC session directory: {err}")))?;
    }
    Ok(())
}

fn write_at_offset(file: &mut File, offset: u64, bytes: &[u8]) -> io::Result<()> {
    file.seek(SeekFrom::Start(offset))?;
    file.write_all(bytes)?;
    file.sync_data()
}

fn serialize_compacted(
    owner: Option<&str>,
    entries: &BTreeMap<String, Value>,
) -> Result<Vec<u8>, ToolError> {
    let mut out = Vec::new();
    if let Some(owner_path) = owner {
        let owner_line = encode_and_verify_owner_record(owner_path)?;
        append_compacted_line(&mut out, &owner_line)?;
    }
    for (key, value) in entries {
        let line = encode_and_verify_set_record(key, value)?;
        append_compacted_line(&mut out, &line)?;
    }
    Ok(out)
}

fn append_compacted_line(out: &mut Vec<u8>, line: &str) -> Result<(), ToolError> {
    if out.len().saturating_add(line.len()) > MAX_SESSION_BYTES {
        return Err(ToolError(format!(
            "PTC session store capacity exceeded (limit {MAX_SESSION_BYTES} bytes)"
        )));
    }
    out.extend_from_slice(line.as_bytes());
    Ok(())
}

fn compact_write(
    session_dir: &PrivateDir,
    owner: Option<&str>,
    entries: &BTreeMap<String, Value>,
) -> Result<(), ToolError> {
    let compacted = serialize_compacted(owner, entries)?;
    let (mut tmp_file, tmp_name) = create_private_temp(session_dir)?;
    let mut guard = TempFileGuard::new(session_dir, tmp_name.clone());
    tmp_file
        .write_all(&compacted)
        .and_then(|()| tmp_file.sync_all())
        .map_err(|err| ToolError(format!("Failed to write compacted PTC store: {err}")))?;
    drop(tmp_file);
    session_dir
        .rename_entry(&tmp_name, STORE_FILENAME)
        .map_err(|err| ToolError(format!("Failed to replace PTC store: {err}")))?;
    guard.disarm();
    session_dir
        .sync()
        .map_err(|err| ToolError(format!("Failed to sync PTC session directory: {err}")))
}

struct TempFileGuard<'a> {
    dir: &'a PrivateDir,
    name: Option<String>,
}

impl<'a> TempFileGuard<'a> {
    fn new(dir: &'a PrivateDir, name: String) -> Self {
        Self {
            dir,
            name: Some(name),
        }
    }
    fn disarm(&mut self) {
        self.name = None;
    }
}

impl Drop for TempFileGuard<'_> {
    fn drop(&mut self) {
        if let Some(name) = self.name.take() {
            let _ = self.dir.unlink_file(OsStr::new(&name));
        }
    }
}

fn create_private_temp(session_dir: &PrivateDir) -> Result<(File, String), ToolError> {
    for _ in 0..64 {
        let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let name = format!("{TEMP_PREFIX}{}.{seq}", std::process::id());
        match session_dir.create_temp(&name) {
            Ok(file) => return Ok((file, name)),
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

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::tests::TestTempDir;

    #[test]
    fn set_and_delete_reuse_verified_session_dir_handle() {
        let dir = TestTempDir::new();
        let state_root = dir.path().join("state").join("ptc");
        let session_path = dir.path().join("sessions").join("orig.jsonl");
        fs::create_dir_all(session_path.parent().unwrap()).unwrap();
        fs::write(&session_path, "{}\n").unwrap();

        let store = SessionStore::new(
            Some(state_root.clone()),
            "s1".into(),
            Some(session_path.clone()),
        );
        let wait = StoreWait::default();
        store.set("a", "1", &wait).unwrap();

        let decoy_body = "{\"op\":\"set\",\"key\":\"decoy\",\"value\":999}\n";
        let orig_dir = state_root.join("s1");
        let moved_for_set = state_root.join("s1-moved-set");
        let owner = normalize_session_path(&session_path).unwrap();
        let set_line = encode_and_verify_set_record("b", &json!(2)).unwrap();

        {
            let (_lock, ptc_dir) = store.acquire_write_state(&wait).unwrap();
            let target = load_existing_for_set(&ptc_dir, "s1").unwrap();
            #[expect(
                clippy::disallowed_methods,
                reason = "test moves directory to simulate TOCTOU swap"
            )]
            fs::rename(&orig_dir, &moved_for_set).unwrap();
            fs::create_dir(&orig_dir).unwrap();
            fs::write(orig_dir.join(STORE_FILENAME), decoy_body).unwrap();

            let req = SetRequest {
                session_id: "s1",
                owner_path: Some(&owner),
                owner_line: None,
                key: "b",
                value: json!(2),
                line: &set_line,
                wait: &wait,
            };
            persist_set_target(&ptc_dir, target, req).unwrap();
        }

        assert_eq!(
            fs::read_to_string(orig_dir.join(STORE_FILENAME)).unwrap(),
            decoy_body
        );
        let updated_file = private::open_read(&moved_for_set.join(STORE_FILENAME)).unwrap();
        let updated = read_and_parse(&updated_file, true).unwrap();
        assert_eq!(updated.entries.get("a"), Some(&json!(1)));
        assert_eq!(updated.entries.get("b"), Some(&json!(2)));

        fs::remove_dir_all(&orig_dir).unwrap();
        #[expect(
            clippy::disallowed_methods,
            reason = "test restores moved directory between phases"
        )]
        fs::rename(&moved_for_set, &orig_dir).unwrap();
        let moved_for_del = state_root.join("s1-moved-del");
        let del_line = encode_and_verify_del_record("a").unwrap();

        {
            let locked = store.lock_existing(&wait).unwrap().unwrap();
            #[expect(
                clippy::disallowed_methods,
                reason = "test moves directory to simulate TOCTOU swap"
            )]
            fs::rename(&orig_dir, &moved_for_del).unwrap();
            fs::create_dir(&orig_dir).unwrap();
            fs::write(orig_dir.join(STORE_FILENAME), decoy_body).unwrap();

            assert!(persist_delete(&locked, "s1", "a", &del_line, &wait).unwrap());
        }

        assert_eq!(
            fs::read_to_string(orig_dir.join(STORE_FILENAME)).unwrap(),
            decoy_body
        );
        let after_del_file = private::open_read(&moved_for_del.join(STORE_FILENAME)).unwrap();
        let after_del = read_and_parse(&after_del_file, true).unwrap();
        assert!(!after_del.entries.contains_key("a"));
        assert_eq!(after_del.entries.get("b"), Some(&json!(2)));
    }
}
