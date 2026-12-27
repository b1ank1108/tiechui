use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

fn hooks() -> &'static Mutex<HashMap<PathBuf, io::ErrorKind>> {
    static HOOKS: OnceLock<Mutex<HashMap<PathBuf, io::ErrorKind>>> = OnceLock::new();
    HOOKS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn canonical_key(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_owned())
}

pub struct WriteFailureGuard {
    path: PathBuf,
}

impl Drop for WriteFailureGuard {
    fn drop(&mut self) {
        hooks()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.path);
    }
}

pub(crate) fn fail_writes_at(path: &Path, kind: io::ErrorKind) -> WriteFailureGuard {
    let key = canonical_key(path);
    hooks()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(key.clone(), kind);
    WriteFailureGuard { path: key }
}

pub(crate) fn injected_write_error(path: &Path) -> io::Result<()> {
    let key = canonical_key(path);
    let kind = hooks()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&key)
        .copied();
    match kind {
        Some(kind) => Err(io::Error::from(kind)),
        None => Ok(()),
    }
}
