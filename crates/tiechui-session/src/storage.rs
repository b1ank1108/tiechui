use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use tokio_util::sync::CancellationToken;

use crate::{
    Diagnostic, Entry, FORMAT_VERSION, Header, SessionError, SessionOrigin, SessionStore,
    check_cancel,
};

fn session_options(writable: bool) -> OpenOptions {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(not(windows))]
    options.append(writable);
    #[cfg(windows)]
    options.write(writable);
    options
}

#[cfg(not(windows))]
fn lock_writer(file: &File) -> Result<(), std::fs::TryLockError> {
    file.try_lock()
}

#[cfg(not(windows))]
fn unlock_writer(file: &File) -> std::io::Result<()> {
    file.unlock()
}

#[cfg(windows)]
fn writer_lock_overlapped() -> windows_sys::Win32::System::IO::OVERLAPPED {
    use windows_sys::Win32::System::IO::{OVERLAPPED, OVERLAPPED_0, OVERLAPPED_0_0};

    // Windows locks deny reads too; reserve a byte beyond any session data instead.
    OVERLAPPED {
        Anonymous: OVERLAPPED_0 {
            Anonymous: OVERLAPPED_0_0 {
                Offset: u32::MAX - 1,
                OffsetHigh: i32::MAX as u32,
            },
        },
        ..Default::default()
    }
}

#[cfg(windows)]
fn lock_writer(file: &File) -> std::io::Result<()> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY, LockFileEx,
    };

    let mut overlapped = writer_lock_overlapped();
    // SAFETY: the file handle is valid and the synchronous call borrows `overlapped`.
    if unsafe {
        LockFileEx(
            file.as_raw_handle(),
            LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
            0,
            1,
            0,
            &mut overlapped,
        )
    } == 0
    {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(windows)]
fn unlock_writer(file: &File) -> std::io::Result<()> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::UnlockFileEx;

    let mut overlapped = writer_lock_overlapped();
    // SAFETY: the file handle is valid and the synchronous call borrows `overlapped`.
    if unsafe { UnlockFileEx(file.as_raw_handle(), 0, 1, 0, &mut overlapped) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

impl Drop for SessionStore {
    fn drop(&mut self) {
        if self.writable {
            // Release explicitly: close() alone leaves flock held while a concurrent spawn
            // briefly duplicates the process fd table.
            let _ = unlock_writer(&self.file);
        }
    }
}

/// Percent-encode the canonical cwd, shortening long names with a stable hash.
pub fn session_dir(home: &Path, cwd: &Path) -> Result<PathBuf, SessionError> {
    let cwd = canonical_cwd(cwd)?;
    Ok(encoded_session_dir(home, &cwd))
}

pub(crate) fn session_dir_lenient(home: &Path, cwd: &Path) -> PathBuf {
    home.join("sessions").join(encode_cwd_dir_name(cwd))
}

/// Percent-encode `cwd` (canonicalized best-effort) into its `sessions/` directory name.
pub fn encode_cwd_dir_name(cwd: &Path) -> String {
    let resolved = if let Ok(canon) = cwd.canonicalize() {
        canon
    } else {
        best_effort_canonical(cwd)
    };
    encode_cwd(resolved.as_os_str().as_encoded_bytes())
}

/// Percent-encode raw path bytes into a `sessions/` directory name, shortening long names with FNV-1a.
pub fn encode_cwd_bytes(bytes: &[u8]) -> String {
    encode_cwd(bytes)
}

fn encoded_session_dir(home: &Path, canonical_cwd: &Path) -> PathBuf {
    home.join("sessions")
        .join(encode_cwd(canonical_cwd.as_os_str().as_encoded_bytes()))
}

fn best_effort_canonical(path: &Path) -> PathBuf {
    for ancestor in path.ancestors().skip(1) {
        if ancestor.as_os_str().is_empty() {
            break;
        }
        if let Ok(canon) = ancestor.canonicalize()
            && let Ok(rest) = path.strip_prefix(ancestor)
        {
            return canon.join(rest);
        }
    }
    path.to_owned()
}

fn encode_cwd(bytes: &[u8]) -> String {
    let mut encoded = String::new();
    for &byte in bytes {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.') {
            encoded.push(char::from(byte));
        } else {
            use std::fmt::Write;
            let _ = write!(encoded, "%{byte:02X}");
        }
    }
    if encoded.len() > 120 {
        let mut end = 120;
        if let Some(escape) = encoded[..end].rfind('%')
            && end - escape < 3
        {
            end = escape;
        }
        encoded.truncate(end);
        // FNV-1a is fixed across Rust versions, unlike std's default hasher.
        let mut hash = 0xcbf29ce484222325_u64;
        for &byte in bytes {
            hash = (hash ^ u64::from(byte)).wrapping_mul(0x100000001b3);
        }
        encoded.push_str(&format!("-{hash:016x}"));
    }
    encoded
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionInfo {
    pub path: PathBuf,
    pub header: Header,
}

#[derive(Debug, Default)]
pub struct SessionList {
    pub sessions: Vec<SessionInfo>,
    /// Files that could not be inspected or whose headers could not be read or parsed.
    pub diagnostics: Vec<SessionError>,
}

/// Read only the first line of each JSONL file; missing directories are empty lists.
/// Per-file failures are diagnostics; directory failures and cancellation are errors.
pub fn list(
    home: &Path,
    cwd: &Path,
    cancel: &CancellationToken,
) -> Result<SessionList, SessionError> {
    list_in(&session_dir(home, cwd)?, cancel)
}

/// Resolve dot segments without replacing the user's symlink spelling.
pub fn resolve_cwd(cwd: &Path) -> Result<PathBuf, SessionError> {
    let absolute = std::path::absolute(cwd).map_err(|error| SessionError::new(cwd, error))?;
    let mut resolved = PathBuf::new();
    for component in absolute.components() {
        match component {
            std::path::Component::ParentDir => {
                resolved.pop();
            }
            std::path::Component::CurDir => {}
            component => resolved.push(component.as_os_str()),
        }
    }
    canonical_cwd(&resolved)?;
    Ok(resolved)
}

pub(crate) fn list_in(
    directory: &Path,
    cancel: &CancellationToken,
) -> Result<SessionList, SessionError> {
    check_cancel(directory, cancel)?;
    let files = match fs::read_dir(directory) {
        Ok(files) => files,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(SessionList::default());
        }
        Err(error) => return Err(SessionError::new(directory, error)),
    };
    let mut result = SessionList::default();
    for file in files {
        check_cancel(directory, cancel)?;
        collect_dir_entry(directory, file, &mut result);
    }
    result
        .sessions
        .sort_by(|left, right| left.path.cmp(&right.path));
    result
        .diagnostics
        .sort_by(|left, right| left.path.cmp(&right.path));
    Ok(result)
}

fn collect_dir_entry(
    directory: &Path,
    entry: std::io::Result<fs::DirEntry>,
    result: &mut SessionList,
) {
    let entry = match entry {
        Ok(entry) => entry,
        Err(error) => {
            result.diagnostics.push(SessionError::new(directory, error));
            return;
        }
    };
    match read_dir_entry_header(entry) {
        Ok(Some(info)) => result.sessions.push(info),
        Ok(None) => {}
        Err(error) => result.diagnostics.push(error),
    }
}

fn read_dir_entry_header(entry: fs::DirEntry) -> Result<Option<SessionInfo>, SessionError> {
    let path = entry.path();
    if path.extension().is_none_or(|ext| ext != "jsonl") {
        return Ok(None);
    }
    if !entry
        .file_type()
        .map_err(|error| SessionError::new(&path, error))?
        .is_file()
    {
        return Ok(None);
    }
    let mut reader =
        BufReader::new(File::open(&path).map_err(|error| SessionError::new(&path, error))?);
    let mut line = Vec::new();
    reader
        .read_until(b'\n', &mut line)
        .map_err(|error| SessionError::at_line(&path, 1, error))?;
    let header = parse_header(&path, &line)?;
    Ok(Some(SessionInfo { header, path }))
}

fn validate_explicit_path(path: &Path) -> Result<(&Path, &std::ffi::OsStr), SessionError> {
    let valid_name = path.extension().is_some_and(|ext| ext == "jsonl")
        && path.file_stem().is_some_and(|stem| !stem.is_empty());
    if !valid_name {
        return Err(SessionError::new(
            path,
            "session path must be a non-empty .jsonl file name",
        ));
    }
    let directory = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .ok_or_else(|| SessionError::new(path, "missing session directory"))?;
    let file_name = path
        .file_name()
        .ok_or_else(|| SessionError::new(path, "missing session file name"))?;
    Ok((directory, file_name))
}

fn inspect_not_symlink(path: &Path, label: &str) -> Result<Option<fs::Metadata>, SessionError> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(SessionError::new(
            path,
            format!("{label} must not be a symlink"),
        )),
        Ok(meta) => Ok(Some(meta)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(SessionError::new(path, err)),
    }
}

fn open_new_session_file(path: &Path) -> Result<File, SessionError> {
    let mut options = session_options(true);
    options.create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options
        .open(path)
        .map_err(|error| SessionError::new(path, error))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o600))
            .map_err(|error| SessionError::new(path, error))?;
    }
    Ok(file)
}

fn write_initial_header(
    directory: &Path,
    path: &Path,
    file: &mut File,
    header: &Header,
) -> Result<u64, SessionError> {
    lock_writer(file)
        .map_err(|error| SessionError::new(path, format!("cannot acquire writer lock: {error}")))?;
    let result = write_header_bytes(directory, path, file, header);
    if result.is_err() {
        let _ = unlock_writer(file);
    }
    result
}

fn write_header_bytes(
    directory: &Path,
    path: &Path,
    file: &mut File,
    header: &Header,
) -> Result<u64, SessionError> {
    let mut line = serde_json::to_vec(header).map_err(|error| SessionError::new(path, error))?;
    line.push(b'\n');
    file.write_all(&line)
        .and_then(|()| file.sync_all())
        .map_err(|error| SessionError::new(path, error))?;
    #[cfg(unix)]
    File::open(directory)
        .and_then(|dir| dir.sync_all())
        .map_err(|error| SessionError::new(directory, error))?;
    #[cfg(not(unix))]
    let _ = directory;
    Ok(line.len() as u64)
}

fn init_created_store(
    directory: &Path,
    path: PathBuf,
    header: Header,
) -> Result<SessionStore, SessionError> {
    let mut file = open_new_session_file(&path)?;
    let len = match write_initial_header(directory, &path, &mut file, &header) {
        Ok(len) => len,
        Err(error) => {
            drop(file);
            fs::remove_file(&path).map_err(|cleanup| {
                SessionError::new(
                    &path,
                    format!("{error}; failed to remove incomplete session: {cleanup}"),
                )
            })?;
            return Err(error);
        }
    };
    Ok(SessionStore {
        path,
        file,
        writable: true,
        header,
        entries: Vec::new(),
        lines: Vec::new(),
        by_id: HashMap::new(),
        leaf: None,
        diagnostics: Vec::new(),
        file_len: len,
        valid_len: len,
        needs_newline: false,
        write_failed: false,
    })
}

impl SessionStore {
    pub(crate) fn create_in(
        directory: &Path,
        cwd: &Path,
        parent_session: Option<PathBuf>,
        runtime: Option<String>,
        inline_visuals: bool,
        origin: Option<SessionOrigin>,
        cancel: &CancellationToken,
    ) -> Result<Self, SessionError> {
        check_cancel(directory, cancel)?;
        let cwd = resolve_cwd(cwd)?;
        tiechui_config::private::create_dir_all(directory)
            .map_err(|error| SessionError::new(directory, error))?;
        let directory = directory
            .canonicalize()
            .map_err(|error| SessionError::new(directory, error))?;
        let id = new_id();
        let path = directory.join(format!("{id}.jsonl"));
        let header = Header {
            format_version: FORMAT_VERSION,
            id,
            cwd,
            created_at: now_ms(),
            parent_session,
            runtime,
            inline_visuals,
            origin,
        };
        init_created_store(&directory, path, header)
    }

    pub(crate) fn create_at_path(
        path: &Path,
        cwd: &Path,
        runtime: Option<String>,
        cancel: &CancellationToken,
    ) -> Result<Self, SessionError> {
        check_cancel(path, cancel)?;
        let (directory, file_name) = validate_explicit_path(path)?;
        inspect_not_symlink(directory, "session directory")?;
        if inspect_not_symlink(path, "session file")?.is_some() {
            return Err(SessionError::new(path, "session file already exists"));
        }
        let cwd = resolve_cwd(cwd)?;
        tiechui_config::private::create_dir_all(directory)
            .map_err(|error| SessionError::new(directory, error))?;
        let canonical_dir = directory
            .canonicalize()
            .map_err(|error| SessionError::new(directory, error))?;
        let full_path = canonical_dir.join(file_name);
        let header = Header {
            format_version: FORMAT_VERSION,
            id: new_id(),
            cwd,
            created_at: now_ms(),
            parent_session: None,
            runtime,
            inline_visuals: false,
            origin: None,
        };
        init_created_store(&canonical_dir, full_path, header)
    }

    pub(crate) fn open_or_create_path(
        path: &Path,
        cwd: &Path,
        runtime: Option<String>,
        cancel: &CancellationToken,
    ) -> Result<Self, SessionError> {
        check_cancel(path, cancel)?;
        let (directory, _) = validate_explicit_path(path)?;
        inspect_not_symlink(directory, "session directory")?;
        match inspect_not_symlink(path, "session file")? {
            None => Self::create_at_path(path, cwd, runtime, cancel),
            Some(meta) if meta.is_file() => Self::load(path, true, cancel),
            Some(_) => Err(SessionError::new(
                path,
                "session path must be a regular file",
            )),
        }
    }

    pub(crate) fn load(
        path: &Path,
        writable: bool,
        cancel: &CancellationToken,
    ) -> Result<Self, SessionError> {
        check_cancel(path, cancel)?;
        let path = path
            .canonicalize()
            .map_err(|error| SessionError::new(path, error))?;
        let file = session_options(writable)
            .open(&path)
            .map_err(|error| SessionError::new(&path, error))?;
        if writable {
            lock_writer(&file).map_err(|error| {
                SessionError::new(&path, format!("cannot acquire writer lock: {error}"))
            })?;
        }
        let result = Self::load_file(path, &file, writable, cancel);
        if result.is_err() && writable {
            let _ = unlock_writer(&file);
        }
        result
    }

    pub(crate) fn load_file(
        path: PathBuf,
        file: &File,
        writable: bool,
        cancel: &CancellationToken,
    ) -> Result<Self, SessionError> {
        let len = file
            .metadata()
            .map_err(|error| SessionError::new(&path, error))?
            .len();
        let mut reader = BufReader::new(file);
        let mut line = Vec::new();
        reader
            .read_until(b'\n', &mut line)
            .map_err(|error| SessionError::new(&path, error))?;
        let header = parse_header(&path, &line)?;
        let valid_len = line.len() as u64;
        let needs_newline = !line.ends_with(b"\n");
        let mut store = Self {
            path: path.clone(),
            file: file
                .try_clone()
                .map_err(|error| SessionError::new(&path, error))?,
            writable: false,
            header,
            entries: Vec::new(),
            lines: Vec::new(),
            by_id: HashMap::new(),
            leaf: None,
            diagnostics: Vec::new(),
            file_len: len,
            valid_len,
            needs_newline,
            write_failed: false,
        };
        store.read_entries(&mut reader, cancel)?;
        store.writable = writable;
        Ok(store)
    }

    fn read_entries(
        &mut self,
        reader: &mut BufReader<&File>,
        cancel: &CancellationToken,
    ) -> Result<(), SessionError> {
        let mut line = Vec::new();
        let mut number = 1;
        loop {
            check_cancel(&self.path, cancel)?;
            line.clear();
            let count = reader
                .read_until(b'\n', &mut line)
                .map_err(|error| SessionError::new(&self.path, error))?;
            if count == 0 {
                break;
            }
            number += 1;
            if !self.load_entry_line(&line, number)? {
                break;
            }
        }
        Ok(())
    }

    fn load_entry_line(&mut self, line: &[u8], number: usize) -> Result<bool, SessionError> {
        // Only malformed JSON at an unterminated EOF is a recoverable torn line.
        let value = match serde_json::from_slice::<serde_json::Value>(line) {
            Ok(value) => value,
            Err(error) if !line.ends_with(b"\n") => {
                self.diagnostics.push(Diagnostic {
                    line: number,
                    message: format!("ignored torn last line: {error}"),
                });
                return Ok(false);
            }
            Err(error) => return Err(SessionError::at_line(&self.path, number, error)),
        };
        let entry: Entry = serde_json::from_value(value)
            .map_err(|error| SessionError::at_line(&self.path, number, error))?;
        self.validate_entry(&entry)
            .map_err(|error| SessionError::at_line(&self.path, number, error))?;
        self.valid_len += line.len() as u64;
        self.needs_newline = !line.ends_with(b"\n");
        self.remember(entry, line.to_vec());
        Ok(true)
    }

    pub(crate) fn write_entry(
        &mut self,
        entry: Entry,
        line: &[u8],
        cancel: &CancellationToken,
    ) -> Result<(), SessionError> {
        check_cancel(&self.path, cancel)?;
        self.check_writable(&entry)?;
        // An I/O failure may leave a partial commit. Reject further writes from this snapshot.
        self.write_failed = true;
        let written = self.commit_entry_bytes(line)?;
        self.file_len = self.valid_len + written;
        self.valid_len = self.file_len;
        self.needs_newline = false;
        self.write_failed = false;
        self.remember(entry, line.to_vec());
        Ok(())
    }

    fn check_writable(&self, entry: &Entry) -> Result<(), SessionError> {
        if !self.writable {
            return Err(SessionError::new(&self.path, "session is read-only"));
        }
        if self.write_failed {
            return Err(SessionError::new(
                &self.path,
                "previous write failed; reopen before appending",
            ));
        }
        self.validate_entry(entry)
            .map_err(|error| SessionError::new(&self.path, error))?;
        let metadata = self
            .file
            .metadata()
            .map_err(|error| SessionError::new(&self.path, error))?;
        if metadata.len() != self.file_len {
            return Err(SessionError::new(
                &self.path,
                "session changed outside this writer; reopen before appending",
            ));
        }
        Ok(())
    }

    fn commit_entry_bytes(&mut self, line: &[u8]) -> Result<u64, SessionError> {
        if self.valid_len != self.file_len {
            self.file
                .set_len(self.valid_len)
                .map_err(|error| SessionError::from_write_io(&self.path, error))?;
        }
        let mut committed = Vec::new();
        if self.needs_newline {
            committed.push(b'\n');
        }
        committed.extend_from_slice(line);
        if !committed.ends_with(b"\n") {
            committed.push(b'\n');
        }
        #[cfg(windows)]
        {
            use std::io::{Seek, SeekFrom};
            self.file
                .seek(SeekFrom::End(0))
                .map_err(|error| SessionError::from_write_io(&self.path, error))?;
        }
        #[cfg(any(test, feature = "test-support"))]
        crate::test_support::injected_write_error(&self.path)
            .map_err(|error| SessionError::from_write_io(&self.path, error))?;
        self.file
            .write_all(&committed)
            .and_then(|()| self.file.sync_data())
            .map_err(|error| SessionError::from_write_io(&self.path, error))?;
        Ok(committed.len() as u64)
    }
}

pub(crate) fn parse_header(path: &Path, line: &[u8]) -> Result<Header, SessionError> {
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

fn canonical_cwd(cwd: &Path) -> Result<PathBuf, SessionError> {
    let canonical = cwd
        .canonicalize()
        .map_err(|error| SessionError::new(cwd, error))?;
    if !canonical.is_dir() {
        return Err(SessionError::new(cwd, "cwd must be a directory"));
    }
    Ok(canonical)
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX)
}

pub fn new_id() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let time = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    format!(
        "{time:x}-{:x}-{:x}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

#[cfg(test)]
mod tests {
    use super::encode_cwd;

    #[test]
    fn shortened_name_uses_stable_fnv1a_of_full_bytes() {
        assert_eq!(
            encode_cwd(&[b'a'; 121]),
            format!("{}-ea8a536aa68d0114", "a".repeat(120))
        );
        let left = encode_cwd(&[b'a'; 122]);
        let right = encode_cwd(&[b'a'; 123]);
        assert_eq!(&left[..120], &right[..120]);
        assert_ne!(left, right);
    }

    #[test]
    fn shortening_preserves_escape_boundaries_and_short_names() {
        for length in [117, 118, 119, 120] {
            let mut bytes = vec![b'a'; length];
            bytes.push(0);
            let encoded = encode_cwd(&bytes);
            if length == 117 {
                assert_eq!(encoded, format!("{}%00", "a".repeat(length)));
            } else {
                let (prefix, hash) = encoded.rsplit_once('-').unwrap();
                assert_eq!(prefix, "a".repeat(length));
                assert_eq!(hash.len(), 16);
                assert!(hash.bytes().all(|byte| byte.is_ascii_hexdigit()));
            }
        }
        assert_eq!(encode_cwd(&[b'a'; 120]), "a".repeat(120));
        assert_eq!(encode_cwd(b"/a-b"), "%2Fa-b");
        assert_eq!(encode_cwd(b"/a/b"), "%2Fa%2Fb");
    }
}
