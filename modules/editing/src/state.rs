use std::collections::{BTreeMap, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use sha2::{Digest, Sha256};
use tiechui_plugin_api::tools::ToolError;

use crate::edit::lf;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Version {
    pub key: PathBuf,
    pub target: PathBuf,
    pub stamp: Vec<i128>,
}
/// File identity for change detection. Index 5 is the link count and 6..9 mode/uid/gid.
#[cfg(unix)]
pub(crate) fn stamp(m: &fs::Metadata) -> Vec<i128> {
    use std::os::unix::fs::MetadataExt;
    vec![
        m.dev() as i128,
        m.ino() as i128,
        m.size() as i128,
        m.mtime() as i128 * 1_000_000_000 + m.mtime_nsec() as i128,
        m.ctime() as i128 * 1_000_000_000 + m.ctime_nsec() as i128,
        m.nlink() as i128,
        m.mode() as i128,
        m.uid() as i128,
        m.gid() as i128,
    ]
}
#[cfg(windows)]
pub(crate) fn stamp(m: &fs::Metadata) -> Vec<i128> {
    use std::os::windows::fs::MetadataExt;
    vec![
        0,
        0,
        m.file_size() as i128,
        m.last_write_time() as i128,
        m.creation_time() as i128,
        1,
        i128::from(m.permissions().readonly()),
        0,
        0,
    ]
}
pub(crate) fn version(path: &Path) -> Result<Version, ToolError> {
    let target = fs::canonicalize(path)?;
    let mut stamp = stamp(&fs::symlink_metadata(&target)?);
    stamp.truncate(5);
    Ok(Version {
        key: path.into(),
        target,
        stamp,
    })
}
fn logical(text: &str) -> String {
    lf(text.strip_prefix('\u{feff}').unwrap_or(text))
}
fn hash_bytes(bytes: &[u8]) -> Vec<u8> {
    Sha256::digest(bytes).to_vec()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ContentHash {
    Logical(Vec<u8>),
    Raw(Vec<u8>),
}

impl ContentHash {
    fn logical(text: &str) -> Self {
        Self::Logical(hash_bytes(text.as_bytes()))
    }
    pub(crate) fn raw(bytes: &[u8]) -> Self {
        Self::Raw(hash_bytes(bytes))
    }
    fn matches(&self, raw_bytes: &[u8]) -> bool {
        match self {
            Self::Logical(expected) => {
                let text = logical(&String::from_utf8_lossy(raw_bytes));
                *expected == hash_bytes(text.as_bytes())
            }
            Self::Raw(expected) => *expected == hash_bytes(raw_bytes),
        }
    }
}

pub(crate) enum RecordKind {
    Read { call_id: String, full: bool },
    Write,
    Edit,
}

impl RecordKind {
    pub(crate) fn for_mutation(is_edit: bool) -> Self {
        if is_edit { Self::Edit } else { Self::Write }
    }
}

fn not_read_error(path: &Path) -> ToolError {
    ToolError(format!(
        "File has not been read yet: {}. No changes were written. Call read on the file before overwriting it with write.",
        path.display()
    ))
}

fn identity_changed(old: &Version, current: &Version) -> bool {
    if old.target != current.target {
        return true;
    }
    #[cfg(unix)]
    if old.stamp.get(..2) != current.stamp.get(..2) {
        return true;
    }
    false
}

fn is_stale(old: &Observation, version: &Version, bytes: &[u8]) -> bool {
    if identity_changed(&old.version, version) {
        return true;
    }
    match &old.hash {
        Some(expected) => !expected.matches(bytes),
        None => old.version.stamp != version.stamp,
    }
}

fn trim_views(views: &mut Vec<View>, text: String, call_id: Option<String>, retain: bool) {
    if retain && !text.is_empty() && text.encode_utf16().count() <= 128_000 {
        views.retain(|v| v.text != text);
        views.push(View { text, call_id });
    }
    while views
        .iter()
        .map(|v| v.text.encode_utf16().count())
        .sum::<usize>()
        > 128_000
    {
        views.remove(0);
    }
}

fn prune_files(files: &mut VecDeque<Observation>) {
    while files.len() > 128
        || files
            .iter()
            .flat_map(|o| &o.views)
            .map(|v| v.text.encode_utf16().count())
            .sum::<usize>()
            > 1_000_000
    {
        files.pop_front();
    }
}

struct View {
    text: String,
    call_id: Option<String>,
}
struct Observation {
    version: Version,
    views: Vec<View>,
    hash: Option<ContentHash>,
    can_overwrite: bool,
}
#[derive(Default)]
struct Inner {
    generation: u64,
    files: VecDeque<Observation>,
}
impl Inner {
    fn find_observation(&self, version: &Version) -> Option<&Observation> {
        self.files
            .iter()
            .rev()
            .find(|o| o.version.key == version.key)
            .or_else(|| {
                self.files
                    .iter()
                    .rev()
                    .find(|o| o.version.target == version.target)
            })
    }

    fn take_key(&mut self, key: &Path) -> Option<Observation> {
        self.files
            .iter()
            .position(|o| o.version.key == key)
            .and_then(|at| self.files.remove(at))
    }

    fn finish_record(
        &mut self,
        version: Version,
        views: Vec<View>,
        hash: Option<ContentHash>,
        old_can_overwrite: bool,
        mutated: bool,
        grants_overwrite: bool,
    ) {
        let inherited = old_can_overwrite
            || self
                .files
                .iter()
                .any(|o| o.version.target == version.target && o.can_overwrite);
        refresh_target_aliases(
            &mut self.files,
            &version,
            hash.as_ref(),
            mutated,
            grants_overwrite,
        );
        self.files.push_back(Observation {
            version,
            views,
            hash,
            can_overwrite: grants_overwrite || inherited,
        });
        prune_files(&mut self.files);
    }
}

fn refresh_target_aliases(
    files: &mut VecDeque<Observation>,
    version: &Version,
    new_hash: Option<&ContentHash>,
    mutated: bool,
    grants_overwrite: bool,
) {
    for other in files.iter_mut() {
        if other.version.target != version.target {
            continue;
        }
        let changed = mutated
            || other.version.stamp != version.stamp
            || other
                .hash
                .as_ref()
                .zip(new_hash)
                .is_some_and(|(a, b)| a != b);
        if changed {
            other.version.stamp = version.stamp.clone();
            other.views.clear();
            other.hash = new_hash.cloned();
        } else if other.hash.is_none() {
            other.hash = new_hash.cloned();
        }
        if grants_overwrite {
            other.can_overwrite = true;
        }
    }
}

/// Session-local evidence. This is not a permission grant or a cross-process lock.
#[derive(Default)]
pub struct EditingState {
    inner: Mutex<Inner>,
}
impl EditingState {
    pub fn clear(&self) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.generation += 1;
        inner.files.clear();
    }
    pub fn retain_visible_reads(&self, results: &BTreeMap<String, String>) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        for observation in &mut inner.files {
            observation.views.retain(|view| {
                view.call_id.as_ref().is_none_or(|id| {
                    results
                        .get(id)
                        .is_some_and(|text| logical(text).contains(&view.text))
                })
            });
        }
    }
    pub(crate) fn generation(&self) -> u64 {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .generation
    }
    pub(crate) fn record(&self, version: Version, text: &str, generation: u64, kind: RecordKind) {
        let (call_id, full, retain, mutated, grants_overwrite) = match kind {
            RecordKind::Read { call_id, full } => (Some(call_id), full, true, false, true),
            RecordKind::Write => (None, true, true, true, true),
            RecordKind::Edit => (None, true, false, true, false),
        };
        let text = logical(text);
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if generation != inner.generation {
            return;
        }
        let old = inner.take_key(&version.key);
        let old_can_overwrite = old
            .as_ref()
            .is_some_and(|o| o.version.target == version.target && o.can_overwrite);
        let mut views = old
            .filter(|o| o.version == version)
            .map(|o| o.views)
            .unwrap_or_default();
        let new_hash = full.then(|| ContentHash::logical(&text));
        trim_views(&mut views, text, call_id, retain);
        inner.finish_record(
            version,
            views,
            new_hash,
            old_can_overwrite,
            mutated,
            grants_overwrite,
        );
    }
    pub(crate) fn record_raw(&self, version: Version, hash: ContentHash, generation: u64) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if generation != inner.generation {
            return;
        }
        let _ = inner.take_key(&version.key);
        inner.finish_record(version, Vec::new(), Some(hash), false, false, true);
    }
    pub(crate) fn check_overwrite_eligible(&self, version: &Version) -> Result<(), ToolError> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner
            .find_observation(version)
            .is_some_and(|old| old.can_overwrite)
        {
            Ok(())
        } else {
            Err(not_read_error(&version.key))
        }
    }
    pub(crate) fn check(
        &self,
        version: &Version,
        bytes: &[u8],
        require_overwrite: bool,
    ) -> Result<Vec<String>, ToolError> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let Some(old) = inner.find_observation(version) else {
            return if require_overwrite {
                Err(not_read_error(&version.key))
            } else {
                Ok(Vec::new())
            };
        };
        if require_overwrite && !old.can_overwrite {
            return Err(not_read_error(&version.key));
        }
        if is_stale(old, version, bytes) {
            return Err(ToolError(format!(
                "File changed since it was read: {}. No changes were written. Read the current region and retry.",
                version.key.display()
            )));
        }
        Ok(old.views.iter().map(|v| v.text.clone()).collect())
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn generations_and_visible_result_identity_bound_recovery_evidence() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("a");
        fs::write(&path, "first\nsecond").unwrap();
        let state = EditingState::default();
        let version = version(&path).unwrap();
        let generation = state.generation();
        state.clear();
        state.record(
            version.clone(),
            "first\nsecond",
            generation,
            RecordKind::Read {
                call_id: "old".into(),
                full: true,
            },
        );
        assert!(
            state
                .check(&version, b"different", false)
                .unwrap()
                .is_empty()
        );
        assert!(
            state
                .check(&version, b"different", true)
                .unwrap_err()
                .0
                .contains("not been read")
        );
        let generation = state.generation();
        state.record(
            version.clone(),
            "first\nsecond",
            generation,
            RecordKind::Read {
                call_id: "old".into(),
                full: true,
            },
        );
        state.record(
            version.clone(),
            "first\nsecond",
            generation,
            RecordKind::Read {
                call_id: "new".into(),
                full: true,
            },
        );
        state.retain_visible_reads(&BTreeMap::from([("new".into(), "first\nsecond".into())]));
        assert_eq!(
            state.check(&version, b"first\nsecond", true).unwrap(),
            ["first\nsecond"]
        );
        state.retain_visible_reads(&BTreeMap::new());
        assert!(
            state
                .check(&version, b"first\nsecond", true)
                .unwrap()
                .is_empty()
        );
        assert!(
            state
                .check(&version, b"changed", true)
                .unwrap_err()
                .0
                .contains("changed since it was read")
        );
    }
}
