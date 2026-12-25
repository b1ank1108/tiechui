//! Client-owned session attributes, kept beside the session file so they can change while
//! the session's writer holds its lock and without adding entries to the tree.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use serde::{Deserialize, Serialize};

use crate::SessionError;

static META_LOCK: Mutex<()> = Mutex::new(());

fn meta_guard() -> MutexGuard<'static, ()> {
    META_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Meta {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Unix milliseconds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub archived_at: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub runtime: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub github: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub pinned: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub unread: bool,
    /// Unix milliseconds when the session was restored from archive.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub restored_at: Option<u64>,
}

fn meta_path(session: &Path) -> PathBuf {
    session.with_extension("meta.json")
}

/// A missing file is the default; an unreadable one is an error.
pub fn meta(session: &Path) -> Result<Meta, SessionError> {
    let path = meta_path(session);
    match fs::read(&path) {
        Ok(bytes) => {
            serde_json::from_slice(&bytes).map_err(|error| SessionError::new(&path, error))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Meta::default()),
        Err(error) => Err(SessionError::new(&path, error)),
    }
}

/// Replaces the file atomically; the default removes it.
pub fn save_meta(session: &Path, meta: &Meta) -> Result<(), SessionError> {
    let path = meta_path(session);
    if *meta == Meta::default() {
        return match fs::remove_file(&path) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                Err(SessionError::new(&path, error))
            }
            _ => Ok(()),
        };
    }
    let bytes = serde_json::to_vec(meta).map_err(|error| SessionError::new(&path, error))?;
    tiechui_config::private::write_atomic(&path, &bytes)
        .map_err(|error| SessionError::new(&path, error))
}

/// Moves the session file and its attributes under `<home>/trash/`, keeping the
/// per-directory grouping. Returns the new session path.
pub fn trash(home: &Path, session: &Path) -> Result<PathBuf, SessionError> {
    let _guard = meta_guard();
    let (Some(name), Some(group)) = (
        session.file_name(),
        session.parent().and_then(Path::file_name),
    ) else {
        return Err(SessionError::new(session, "not a session file"));
    };
    let trash_root = home.join("trash");
    let directory = trash_root.join(group);
    for path in [home, trash_root.as_path(), directory.as_path()] {
        tiechui_config::private::create_dir_all(path)
            .map_err(|error| SessionError::new(path, error))?;
    }
    let target = directory.join(name);
    #[expect(clippy::disallowed_methods, reason = "moving session file to trash")]
    fs::rename(session, &target).map_err(|error| SessionError::new(session, error))?;
    let meta = meta_path(session);
    if meta.exists() {
        #[expect(
            clippy::disallowed_methods,
            reason = "moving session metadata file to trash"
        )]
        fs::rename(&meta, meta_path(&target)).map_err(|error| SessionError::new(&meta, error))?;
    }
    Ok(target)
}

/// Atomically updates session attributes under the in-process metadata lock.
pub fn update_meta(session: &Path, change: impl FnOnce(&mut Meta)) -> Result<(), SessionError> {
    let _guard = meta_guard();
    let mut current = meta(session)?;
    change(&mut current);
    save_meta(session, &current)
}

/// Sets `title` only when the session still exists on disk and has no title yet.
pub fn set_initial_title(session: &Path, title: &str) -> Result<bool, SessionError> {
    let _guard = meta_guard();
    if !session.exists() {
        return Ok(false);
    }
    let mut current = meta(session)?;
    if current.title.is_some() {
        return Ok(false);
    }
    current.title = Some(title.to_owned());
    save_meta(session, &current)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn set_initial_title_respects_existing_rename_and_missing_session() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing.jsonl");
        assert!(!set_initial_title(&missing, "Ghost").unwrap());
        assert!(!meta_path(&missing).exists());

        let session = dir.path().join("s1.jsonl");
        fs::write(&session, "{}\n").unwrap();
        assert!(set_initial_title(&session, "Generated Title").unwrap());
        assert_eq!(
            meta(&session).unwrap().title.as_deref(),
            Some("Generated Title")
        );

        assert!(!set_initial_title(&session, "Second Attempt").unwrap());
        assert_eq!(
            meta(&session).unwrap().title.as_deref(),
            Some("Generated Title")
        );

        let renamed = dir.path().join("s2.jsonl");
        fs::write(&renamed, "{}\n").unwrap();
        update_meta(&renamed, |m| m.title = Some("User Custom".into())).unwrap();
        assert!(!set_initial_title(&renamed, "AI Title").unwrap());
        assert_eq!(
            meta(&renamed).unwrap().title.as_deref(),
            Some("User Custom")
        );
    }

    #[test]
    fn auto_archive_meta_marks_and_restored_at_omit_defaults_and_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let session = dir.path().join("s.jsonl");
        fs::write(&session, "{}\n").unwrap();

        update_meta(&session, |m| m.title = Some("Named".into())).unwrap();
        let raw = fs::read_to_string(meta_path(&session)).unwrap();
        assert!(!raw.contains("pinned"));
        assert!(!raw.contains("unread"));
        assert!(!raw.contains("restored_at"));

        update_meta(&session, |m| {
            m.pinned = true;
            m.unread = true;
            m.restored_at = Some(123_456);
        })
        .unwrap();
        let loaded = meta(&session).unwrap();
        assert!(loaded.pinned);
        assert!(loaded.unread);
        assert_eq!(loaded.restored_at, Some(123_456));

        update_meta(&session, |m| {
            m.title = None;
            m.pinned = false;
            m.unread = false;
            m.restored_at = None;
        })
        .unwrap();
        assert!(!meta_path(&session).exists());
        assert_eq!(meta(&session).unwrap(), Meta::default());

        fs::write(meta_path(&session), r#"{"title":"Legacy"}"#).unwrap();
        let legacy = meta(&session).unwrap();
        assert_eq!(legacy.title.as_deref(), Some("Legacy"));
        assert!(!legacy.pinned);
        assert!(!legacy.unread);
        assert_eq!(legacy.restored_at, None);
    }
}
