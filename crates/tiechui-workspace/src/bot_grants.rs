use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tiechui_protocol::app::BotRecord;
use tiechui_protocol::{BotGrant, BotProjectEntry};

use crate::bot_projects::{load_bot_open_projects, read_bot_json_value};
use crate::bots::{
    BOTS_LOCK_FILENAME, BotError, BotResult, bots_root, ensure_bots_root, existing_bots_root,
    list_bots, with_bot_file_lock, write_atomic_file,
};
use crate::ports::{clean_path, resolve_existing_prefix};

const BOT_GRANTS_FILENAME: &str = "grants.json";
const BOT_GRANTS_LABEL: &str = "bots/grants.json";
const BOT_GRANTS_VERSION: u64 = 1;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct BotGrantsFile {
    version: u64,
    projects: Vec<ProjectGrantEntry>,
    sessions: Vec<SessionGrantEntry>,
}

impl Default for BotGrantsFile {
    fn default() -> Self {
        Self {
            version: BOT_GRANTS_VERSION,
            projects: Vec::new(),
            sessions: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProjectGrantEntry {
    bot_id: String,
    project_path: String,
    permission_mode: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SessionGrantEntry {
    bot_id: String,
    session_id: String,
    permission_mode: String,
}

pub(crate) fn is_valid_permission_mode(mode: &str) -> bool {
    matches!(mode, "rules" | "auto" | "yolo")
}

fn validate_mode(mode: &str, suffix: &str) -> BotResult<()> {
    if is_valid_permission_mode(mode) {
        Ok(())
    } else {
        Err(BotError::invalid(format!(
            "invalid permission_mode '{mode}'{suffix}"
        )))
    }
}

fn validate_project_entry(entry: &ProjectGrantEntry) -> BotResult<()> {
    if entry.bot_id.trim().is_empty()
        || entry.project_path.trim().is_empty()
        || !Path::new(&entry.project_path).is_absolute()
    {
        return Err(BotError::invalid(format!(
            "invalid {BOT_GRANTS_LABEL} schema"
        )));
    }
    validate_mode(&entry.permission_mode, &format!(" in {BOT_GRANTS_LABEL}"))
}

fn validate_session_entry(entry: &SessionGrantEntry) -> BotResult<()> {
    if entry.bot_id.trim().is_empty() || entry.session_id.trim().is_empty() {
        return Err(BotError::invalid(format!(
            "invalid {BOT_GRANTS_LABEL} schema"
        )));
    }
    validate_mode(&entry.permission_mode, &format!(" in {BOT_GRANTS_LABEL}"))
}

fn parse_grants_value(root: Value) -> BotResult<BotGrantsFile> {
    if root.get("version").and_then(Value::as_u64) != Some(BOT_GRANTS_VERSION) {
        return Err(BotError::invalid(format!(
            "unsupported {BOT_GRANTS_LABEL} schema version"
        )));
    }
    let file: BotGrantsFile = serde_json::from_value(root)
        .map_err(|_| BotError::invalid(format!("invalid {BOT_GRANTS_LABEL} schema")))?;
    for entry in &file.projects {
        validate_project_entry(entry)?;
    }
    for entry in &file.sessions {
        validate_session_entry(entry)?;
    }
    Ok(file)
}

fn read_grants_file(path: &Path) -> BotResult<Option<BotGrantsFile>> {
    let Some(root) = read_bot_json_value(path, BOT_GRANTS_LABEL)? else {
        return Ok(None);
    };
    parse_grants_value(root).map(Some)
}

fn write_grants_file(path: &Path, file: &BotGrantsFile) -> BotResult<()> {
    let mut bytes = serde_json::to_vec_pretty(file)?;
    bytes.push(b'\n');
    write_atomic_file(path, &bytes, true)?;
    Ok(())
}

fn project_path_key(path: &Path) -> PathBuf {
    resolve_existing_prefix(&clean_path(path))
}

fn matches_project_grant(entry: &ProjectGrantEntry, bot_id: &str, target_key: &Path) -> bool {
    entry.bot_id == bot_id
        && crate::win_path::paths_equal(
            &project_path_key(Path::new(&entry.project_path)),
            target_key,
        )
}

fn normalize_project_path(home: &Path, raw: &Path) -> BotResult<String> {
    let text = raw.to_string_lossy();
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err(BotError::invalid("project_path must not be empty"));
    }
    let path = Path::new(trimmed);
    if !path.is_absolute() {
        return Err(BotError::invalid("project_path must be an absolute path"));
    }
    let cleaned = clean_path(path);
    let root_key = resolve_existing_prefix(&bots_root(home)?);
    if crate::win_path::path_strip_prefix(&project_path_key(&cleaned), &root_key).is_some() {
        return Err(BotError::invalid(
            "project_path must be outside the bots directory",
        ));
    }
    Ok(cleaned.display().to_string())
}

fn ensure_bot_exists(home: &Path, bot_id: &str) -> BotResult<()> {
    if list_bots(home)?.iter().any(|bot| bot.id == bot_id) {
        Ok(())
    } else {
        Err(BotError::invalid(format!("bot {bot_id} does not exist")))
    }
}

fn project_grants_for_bot(file: &BotGrantsFile, bot_id: &str) -> Vec<BotGrant> {
    file.projects
        .iter()
        .filter(|entry| entry.bot_id == bot_id)
        .map(|entry| BotGrant {
            project_path: entry.project_path.clone(),
            permission_mode: entry.permission_mode.clone(),
        })
        .collect()
}

fn push_auto_project_grants(
    out: &mut Vec<ProjectGrantEntry>,
    bot_id: &str,
    open_projects: &[BotProjectEntry],
) {
    for project in open_projects {
        let cleaned = clean_path(Path::new(&project.path));
        let target_key = project_path_key(&cleaned);
        let already = out
            .iter()
            .any(|entry| matches_project_grant(entry, bot_id, &target_key));
        if !already {
            out.push(ProjectGrantEntry {
                bot_id: bot_id.to_owned(),
                project_path: cleaned.display().to_string(),
                permission_mode: "auto".to_owned(),
            });
        }
    }
}

pub fn bot_grants_file_path(home: &Path) -> BotResult<PathBuf> {
    Ok(bots_root(home)?.join(BOT_GRANTS_FILENAME))
}

pub fn validate_bot_grants_file(path: &Path) -> std::result::Result<(), String> {
    read_grants_file(path)
        .map(|_| ())
        .map_err(|err| err.message)
}

pub(crate) fn init_bot_grants_locked(home: &Path, existing_bots: &[BotRecord]) -> BotResult<()> {
    let path = bot_grants_file_path(home)?;
    match fs::symlink_metadata(&path) {
        Ok(_) => return Ok(()),
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(err) => return Err(BotError::internal(format!("{BOT_GRANTS_LABEL}: {err}"))),
    }
    let mut file = BotGrantsFile::default();
    if !existing_bots.is_empty() {
        let open_projects = load_bot_open_projects(home)?;
        for bot in existing_bots {
            push_auto_project_grants(&mut file.projects, &bot.id, &open_projects);
        }
    }
    write_grants_file(&path, &file)
}

pub fn init_bot_grants(home: &Path) -> BotResult<()> {
    let root = ensure_bots_root(home)?;
    with_bot_file_lock(&root.join(BOTS_LOCK_FILENAME), || {
        let existing = list_bots(home)?;
        init_bot_grants_locked(home, &existing)
    })
}

pub fn list_bot_project_grants(home: &Path, bot_id: &str) -> BotResult<Vec<BotGrant>> {
    let path = bot_grants_file_path(home)?;
    let Some(file) = read_grants_file(&path)? else {
        return Ok(Vec::new());
    };
    Ok(project_grants_for_bot(&file, bot_id))
}

pub fn bot_project_grant(
    home: &Path,
    bot_id: &str,
    project_path: &Path,
) -> BotResult<Option<String>> {
    let path = bot_grants_file_path(home)?;
    let Some(file) = read_grants_file(&path)? else {
        return Ok(None);
    };
    let target_key = project_path_key(project_path);
    Ok(file
        .projects
        .iter()
        .find(|entry| matches_project_grant(entry, bot_id, &target_key))
        .map(|entry| entry.permission_mode.clone()))
}

pub fn bot_session_grant(home: &Path, bot_id: &str, session_id: &str) -> BotResult<Option<String>> {
    let path = bot_grants_file_path(home)?;
    let Some(file) = read_grants_file(&path)? else {
        return Ok(None);
    };
    Ok(file
        .sessions
        .iter()
        .find(|entry| entry.bot_id == bot_id && entry.session_id == session_id)
        .map(|entry| entry.permission_mode.clone()))
}

fn apply_project_grant_change(
    file: &mut BotGrantsFile,
    bot_id: &str,
    normalized: String,
    permission_mode: Option<&str>,
) -> bool {
    let target_key = project_path_key(Path::new(&normalized));
    let before_len = file.projects.len();
    file.projects
        .retain(|entry| !matches_project_grant(entry, bot_id, &target_key));
    match permission_mode {
        Some(mode) => {
            file.projects.push(ProjectGrantEntry {
                bot_id: bot_id.to_owned(),
                project_path: normalized,
                permission_mode: mode.to_owned(),
            });
            true
        }
        None => file.projects.len() != before_len,
    }
}

fn mutate_bot_grants<R>(
    home: &Path,
    bot_id: &str,
    permission_mode: Option<&str>,
    apply: impl FnOnce(&mut BotGrantsFile) -> (bool, R),
) -> BotResult<R> {
    if let Some(mode) = permission_mode {
        validate_mode(mode, "")?;
    }
    let root = existing_bots_root(home, bot_id)?;
    with_bot_file_lock(&root.join(BOTS_LOCK_FILENAME), || {
        ensure_bot_exists(home, bot_id)?;
        let path = root.join(BOT_GRANTS_FILENAME);
        let mut file = read_grants_file(&path)?.unwrap_or_default();
        let (changed, result) = apply(&mut file);
        if changed {
            write_grants_file(&path, &file)?;
        }
        Ok(result)
    })
}

pub fn set_bot_project_grant(
    home: &Path,
    bot_id: &str,
    project_path: &Path,
    permission_mode: Option<&str>,
) -> BotResult<Vec<BotGrant>> {
    let normalized = normalize_project_path(home, project_path)?;
    mutate_bot_grants(home, bot_id, permission_mode, |file| {
        let changed = apply_project_grant_change(file, bot_id, normalized, permission_mode);
        (changed, project_grants_for_bot(file, bot_id))
    })
}

fn apply_session_grant_change(
    file: &mut BotGrantsFile,
    bot_id: &str,
    session_id: &str,
    permission_mode: Option<&str>,
) -> bool {
    let before_len = file.sessions.len();
    file.sessions
        .retain(|entry| !(entry.bot_id == bot_id && entry.session_id == session_id));
    match permission_mode {
        Some(mode) => {
            file.sessions.push(SessionGrantEntry {
                bot_id: bot_id.to_owned(),
                session_id: session_id.to_owned(),
                permission_mode: mode.to_owned(),
            });
            true
        }
        None => file.sessions.len() != before_len,
    }
}

pub fn set_bot_session_grant(
    home: &Path,
    bot_id: &str,
    session_id: &str,
    permission_mode: Option<&str>,
) -> BotResult<()> {
    let session_id = session_id.trim();
    if session_id.is_empty() {
        return Err(BotError::invalid("session_id must not be empty"));
    }
    mutate_bot_grants(home, bot_id, permission_mode, |file| {
        let changed = apply_session_grant_change(file, bot_id, session_id, permission_mode);
        (changed, ())
    })
}

fn mutate_existing_grants_locked(
    home: &Path,
    mutate: impl FnOnce(&mut BotGrantsFile) -> bool,
) -> BotResult<()> {
    let path = bot_grants_file_path(home)?;
    let Some(mut file) = read_grants_file(&path)? else {
        return Ok(());
    };
    if mutate(&mut file) {
        write_grants_file(&path, &file)?;
    }
    Ok(())
}

pub fn delete_session_grants(home: &Path, session_id: &str) -> BotResult<()> {
    let root = bots_root(home)?;
    if !root.is_dir() {
        return Ok(());
    }
    with_bot_file_lock(&root.join(BOTS_LOCK_FILENAME), || {
        mutate_existing_grants_locked(home, |file| {
            let before = file.sessions.len();
            file.sessions.retain(|entry| entry.session_id != session_id);
            file.sessions.len() != before
        })
    })
}

pub(crate) fn delete_bot_grants_locked(home: &Path, bot_id: &str) -> BotResult<()> {
    mutate_existing_grants_locked(home, |file| {
        let proj_before = file.projects.len();
        let sess_before = file.sessions.len();
        file.projects.retain(|entry| entry.bot_id != bot_id);
        file.sessions.retain(|entry| entry.bot_id != bot_id);
        file.projects.len() != proj_before || file.sessions.len() != sess_before
    })
}
