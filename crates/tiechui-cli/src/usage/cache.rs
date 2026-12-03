//! Incremental scan cache persistence (`$TIECHUI_HOME/state/usage-cache.json`).

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::UNIX_EPOCH;

use super::types::{FileFingerprint, USAGE_CACHE_PROJECTION_VERSION, UsageCacheFile};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

impl FileFingerprint {
    /// Build a cross-platform cache fingerprint from a file's path and filesystem metadata.
    pub fn from_path_and_meta(path: &Path, meta: &fs::Metadata) -> Self {
        let (mtime_secs, mtime_nanos) = extract_mtime(meta);
        let byte_len = meta.len();

        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let _ = path;
            Self {
                byte_len,
                mtime_secs,
                mtime_nanos,
                dev: Some(meta.dev()),
                ino: Some(meta.ino()),
                canonical_path: None,
            }
        }
        #[cfg(not(unix))]
        {
            let canonical = path
                .canonicalize()
                .unwrap_or_else(|_| path.to_path_buf())
                .to_string_lossy()
                .into_owned();
            Self {
                byte_len,
                mtime_secs,
                mtime_nanos,
                dev: None,
                ino: None,
                canonical_path: Some(canonical),
            }
        }
    }
}

/// Physical file identity key used to deduplicate hardlinked/symlinked paths during discovery.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum PhysicalFileId {
    #[cfg(unix)]
    Unix { dev: u64, ino: u64 },
    #[cfg(not(unix))]
    Path(String),
}

impl PhysicalFileId {
    pub(crate) fn from_path_and_meta(path: &Path, meta: &fs::Metadata) -> Self {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let _ = path;
            Self::Unix {
                dev: meta.dev(),
                ino: meta.ino(),
            }
        }
        #[cfg(not(unix))]
        {
            let canonical = path
                .canonicalize()
                .unwrap_or_else(|_| path.to_path_buf())
                .to_string_lossy()
                .into_owned();
            Self::Path(canonical)
        }
    }
}

fn extract_mtime(meta: &fs::Metadata) -> (i64, u32) {
    let Ok(modified) = meta.modified() else {
        return (0, 0);
    };
    match modified.duration_since(UNIX_EPOCH) {
        Ok(dur) => (
            i64::try_from(dur.as_secs()).unwrap_or(i64::MAX),
            dur.subsec_nanos(),
        ),
        Err(err) => {
            let dur = err.duration();
            let secs = i64::try_from(dur.as_secs()).unwrap_or(i64::MAX);
            (-secs, dur.subsec_nanos())
        }
    }
}

/// Load the incremental scan cache from `path`.
///
/// Returns `(cache, invalidated)` where `invalidated` is `true` if the cache file did not exist,
/// could not be parsed, or had a mismatched `projection_version`.
pub fn load_cache(path: &Path) -> (UsageCacheFile, bool) {
    let Ok(bytes) = fs::read(path) else {
        return (UsageCacheFile::default(), true);
    };
    let Ok(cache) = serde_json::from_slice::<UsageCacheFile>(&bytes) else {
        return (UsageCacheFile::default(), true);
    };
    if cache.projection_version != USAGE_CACHE_PROJECTION_VERSION {
        return (UsageCacheFile::default(), true);
    }
    (cache, false)
}

/// Atomically persist the incremental scan cache with `0600` permissions on Unix.
pub fn save_cache_atomic(path: &Path, cache: &UsageCacheFile) -> Result<(), String> {
    if let Ok(meta) = fs::symlink_metadata(path)
        && meta.file_type().is_symlink()
    {
        return Err(format!(
            "refusing to overwrite symlink cache file {}",
            path.display()
        ));
    }
    let parent = path
        .parent()
        .ok_or_else(|| format!("usage cache path {} has no parent", path.display()))?;
    tiechui_config::private::create_dir_all(parent)
        .map_err(|err| format!("create cache dir {}: {err}", parent.display()))?;

    let bytes = serde_json::to_vec(cache).map_err(|err| format!("serialize usage cache: {err}"))?;
    let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(
        ".usage-cache.json.tmp.{}.{seq}",
        std::process::id()
    ));
    let _ = fs::remove_file(&tmp);

    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(&tmp)
        .map_err(|err| format!("open temp cache {}: {err}", tmp.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o600))
            .map_err(|err| format!("chmod temp cache {}: {err}", tmp.display()))?;
    }

    if let Err(err) = file.write_all(&bytes).and_then(|()| file.sync_all()) {
        drop(file);
        let _ = fs::remove_file(&tmp);
        return Err(format!("write temp cache {}: {err}", tmp.display()));
    }
    drop(file);

    if let Err(err) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(format!(
            "rename temp cache {} to {}: {err}",
            tmp.display(),
            path.display()
        ));
    }
    Ok(())
}
