use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::bot_projects::read_bot_json_value;
use crate::bots::{
    BotError, BotResult, extract_memory_fact_lines, is_memory_fact_line, normalize_memory_fact_key,
    with_bot_file_lock, with_existing_bot_file_lock, write_atomic_file,
};
use crate::worktree::now_ms;

pub const BOT_MEMORY_STATE_FILENAME: &str = ".memory-state.json";
pub const BOT_MEMORY_LOCK_FILENAME: &str = ".memory.lock";
pub const BOT_MEMORY_STATE_VERSION: u64 = 1;
pub const MAX_FORGOTTEN_FACTS: usize = 500;
const BOT_MEMORY_STATE_LABEL: &str = ".memory-state.json";

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionMemoryCursor {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_entry_id: Option<String>,
    #[serde(default)]
    pub last_settled_ts: u64,
    #[serde(default)]
    pub mtime: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ForgottenFactSource {
    ExplicitForget,
    ManualDelete,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ForgottenFactEntry {
    pub normalized: String,
    pub text: String,
    pub forgotten_at: u64,
    pub source: ForgottenFactSource,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemoryConsolidationSnapshot {
    pub consolidation_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    pub before_memory: String,
    pub before_hash: String,
    pub after_hash: String,
    pub created_at: u64,
    #[serde(default)]
    pub undone: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub undone_at: Option<u64>,
    pub added: u32,
    pub merged: u32,
    pub removed: u32,
    pub summary: String,
    pub model: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BotMemoryState {
    pub version: u64,
    #[serde(default)]
    pub cursors: BTreeMap<String, SessionMemoryCursor>,
    #[serde(default)]
    pub forgotten_facts: Vec<ForgottenFactEntry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_consolidation_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_snapshot: Option<MemoryConsolidationSnapshot>,
}

impl Default for BotMemoryState {
    fn default() -> Self {
        Self {
            version: BOT_MEMORY_STATE_VERSION,
            cursors: BTreeMap::new(),
            forgotten_facts: Vec::new(),
            last_consolidation_at: None,
            last_snapshot: None,
        }
    }
}

pub fn bot_memory_state_path(bot_dir: &Path) -> PathBuf {
    bot_dir.join(BOT_MEMORY_STATE_FILENAME)
}

pub fn bot_memory_lock_path(bot_dir: &Path) -> PathBuf {
    bot_dir.join(BOT_MEMORY_LOCK_FILENAME)
}

pub fn memory_content_hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn is_valid_sha256_hex(raw: &str) -> bool {
    raw.len() == 64
        && raw
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn invalid_schema() -> BotError {
    BotError::invalid(format!("invalid {BOT_MEMORY_STATE_LABEL} schema"))
}

fn validate_cursor(session_id: &str, cursor: &SessionMemoryCursor) -> BotResult<()> {
    if session_id.trim().is_empty() {
        return Err(invalid_schema());
    }
    if cursor
        .last_entry_id
        .as_deref()
        .is_some_and(|id| id.trim().is_empty())
    {
        return Err(invalid_schema());
    }
    Ok(())
}

fn validate_forgotten_fact(entry: &ForgottenFactEntry) -> BotResult<()> {
    if entry.normalized.trim().is_empty() || entry.text.trim().is_empty() {
        return Err(invalid_schema());
    }
    Ok(())
}

fn validate_snapshot(snapshot: &MemoryConsolidationSnapshot) -> BotResult<()> {
    if snapshot.consolidation_id.trim().is_empty()
        || snapshot
            .session_id
            .as_deref()
            .is_some_and(|id| id.trim().is_empty())
        || snapshot.model.trim().is_empty()
        || !is_valid_sha256_hex(&snapshot.before_hash)
        || !is_valid_sha256_hex(&snapshot.after_hash)
        || (!snapshot.undone && snapshot.undone_at.is_some())
    {
        return Err(invalid_schema());
    }
    Ok(())
}

pub fn validate_bot_memory_state(state: &BotMemoryState) -> BotResult<()> {
    if state.version != BOT_MEMORY_STATE_VERSION {
        return Err(BotError::invalid(format!(
            "unsupported {BOT_MEMORY_STATE_LABEL} schema version"
        )));
    }
    for (session_id, cursor) in &state.cursors {
        validate_cursor(session_id, cursor)?;
    }
    for entry in &state.forgotten_facts {
        validate_forgotten_fact(entry)?;
    }
    if let Some(snapshot) = &state.last_snapshot {
        validate_snapshot(snapshot)?;
    }
    Ok(())
}

fn parse_memory_state_value(root: Value) -> BotResult<BotMemoryState> {
    if root.get("version").and_then(Value::as_u64) != Some(BOT_MEMORY_STATE_VERSION) {
        return Err(BotError::invalid(format!(
            "unsupported {BOT_MEMORY_STATE_LABEL} schema version"
        )));
    }
    let state: BotMemoryState = serde_json::from_value(root).map_err(|_| invalid_schema())?;
    validate_bot_memory_state(&state)?;
    Ok(state)
}

fn read_memory_state_file(path: &Path) -> BotResult<Option<BotMemoryState>> {
    let Some(root) = read_bot_json_value(path, BOT_MEMORY_STATE_LABEL)? else {
        return Ok(None);
    };
    parse_memory_state_value(root).map(Some)
}

pub fn validate_bot_memory_state_file(path: &Path) -> std::result::Result<(), String> {
    read_memory_state_file(path)
        .map(|_| ())
        .map_err(|err| err.message)
}

pub fn with_bot_memory_lock<T>(
    bot_dir: &Path,
    action: impl FnOnce() -> BotResult<T>,
) -> BotResult<T> {
    with_bot_file_lock(&bot_memory_lock_path(bot_dir), action)
}

pub fn with_bot_memory_read_lock<T>(
    bot_dir: &Path,
    action: impl FnOnce() -> BotResult<T>,
) -> BotResult<T> {
    with_existing_bot_file_lock(&bot_memory_lock_path(bot_dir), |_| action())
}

pub fn load_bot_memory_state(bot_dir: &Path) -> BotResult<BotMemoryState> {
    Ok(read_memory_state_file(&bot_memory_state_path(bot_dir))?.unwrap_or_default())
}

pub fn save_bot_memory_state_locked(bot_dir: &Path, state: &BotMemoryState) -> BotResult<()> {
    validate_bot_memory_state(state)?;
    let mut bytes = serde_json::to_vec_pretty(state)?;
    bytes.push(b'\n');
    write_atomic_file(&bot_memory_state_path(bot_dir), &bytes, true)?;
    Ok(())
}

pub fn save_bot_memory_state(bot_dir: &Path, state: &BotMemoryState) -> BotResult<()> {
    with_bot_memory_lock(bot_dir, || save_bot_memory_state_locked(bot_dir, state))
}

pub fn update_bot_memory_state<R>(
    bot_dir: &Path,
    mutate: impl FnOnce(&mut BotMemoryState) -> BotResult<(bool, R)>,
) -> BotResult<R> {
    with_bot_memory_lock(bot_dir, || {
        let mut state = load_bot_memory_state(bot_dir)?;
        let (changed, result) = mutate(&mut state)?;
        if changed {
            save_bot_memory_state_locked(bot_dir, &state)?;
        }
        Ok(result)
    })
}

pub fn append_forgotten_facts(
    state: &mut BotMemoryState,
    facts: &[String],
    source: ForgottenFactSource,
    now: u64,
) -> usize {
    let mut applied = HashSet::new();
    for raw in facts {
        let normalized = normalize_memory_fact_key(raw);
        if normalized.is_empty() {
            continue;
        }
        let text = raw.trim().to_owned();
        let prev_ts = state
            .forgotten_facts
            .iter()
            .position(|entry| entry.normalized == normalized)
            .map(|idx| state.forgotten_facts.remove(idx).forgotten_at)
            .unwrap_or(0);
        state.forgotten_facts.push(ForgottenFactEntry {
            normalized: normalized.clone(),
            text,
            forgotten_at: now.max(prev_ts),
            source,
        });
        applied.insert(normalized);
    }
    if state.forgotten_facts.len() > MAX_FORGOTTEN_FACTS {
        let excess = state.forgotten_facts.len() - MAX_FORGOTTEN_FACTS;
        state.forgotten_facts.drain(..excess);
    }
    applied.len()
}

pub fn record_forgotten_facts(
    bot_dir: &Path,
    facts: &[String],
    source: ForgottenFactSource,
) -> BotResult<usize> {
    let now = now_ms();
    update_bot_memory_state(bot_dir, |state| {
        let count = append_forgotten_facts(state, facts, source, now);
        Ok((count > 0, count))
    })
}

pub fn write_bot_memory_file_locked(bot_dir: &Path, content: &str) -> BotResult<()> {
    write_atomic_file(&bot_dir.join("MEMORY.md"), content.as_bytes(), false)?;
    Ok(())
}

pub(crate) fn record_explicit_forget_locked(
    bot_dir: &Path,
    removed: &[String],
) -> BotResult<usize> {
    if removed.is_empty() {
        return Ok(0);
    }
    let mut state = load_bot_memory_state(bot_dir)?;
    let count = append_forgotten_facts(
        &mut state,
        removed,
        ForgottenFactSource::ExplicitForget,
        now_ms(),
    );
    if count > 0 {
        save_bot_memory_state_locked(bot_dir, &state)?;
    }
    Ok(count)
}

pub fn record_manual_memory_changes_locked(
    bot_dir: &Path,
    before_text: &str,
    after_text: &str,
) -> BotResult<usize> {
    let after_keys: HashSet<String> = extract_memory_fact_lines(after_text)
        .into_iter()
        .map(|line| normalize_memory_fact_key(&line))
        .filter(|key| !key.is_empty())
        .collect();
    let removed: Vec<String> = extract_memory_fact_lines(before_text)
        .into_iter()
        .filter(|line| {
            let key = normalize_memory_fact_key(line);
            !key.is_empty() && !after_keys.contains(&key)
        })
        .collect();
    let mut state = load_bot_memory_state(bot_dir)?;
    let before_len = state.forgotten_facts.len();
    state
        .forgotten_facts
        .retain(|entry| !after_keys.contains(&entry.normalized));
    let unforgotten = state.forgotten_facts.len() != before_len;
    let added = append_forgotten_facts(
        &mut state,
        &removed,
        ForgottenFactSource::ManualDelete,
        now_ms(),
    );
    if added > 0 || unforgotten {
        save_bot_memory_state_locked(bot_dir, &state)?;
    }
    Ok(added)
}

pub fn strip_forgotten_memory_lines(
    candidate: &str,
    before_memory: &str,
    forgotten: &[ForgottenFactEntry],
) -> String {
    if forgotten.is_empty() {
        return candidate.to_owned();
    }
    let before_keys: HashSet<String> = extract_memory_fact_lines(before_memory)
        .into_iter()
        .map(|line| normalize_memory_fact_key(&line))
        .collect();
    let forbidden: HashSet<&str> = forgotten
        .iter()
        .map(|entry| entry.normalized.as_str())
        .filter(|key| !key.is_empty() && !before_keys.contains(*key))
        .collect();
    if forbidden.is_empty() {
        return candidate.to_owned();
    }
    let mut kept = Vec::new();
    let mut in_comment = false;
    for raw in candidate.lines() {
        if is_memory_fact_line(raw, &mut in_comment)
            && forbidden.contains(normalize_memory_fact_key(raw).as_str())
        {
            continue;
        }
        kept.push(raw);
    }
    let joined = kept.join("\n");
    if joined.is_empty() || joined.ends_with('\n') {
        joined
    } else {
        format!("{joined}\n")
    }
}
