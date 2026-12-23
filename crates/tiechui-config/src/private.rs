//! Private profile storage. Permission repairs operate on owned, opened inodes.

use std::ffi::{OsStr, OsString};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryKind {
    File,
    Dir,
    Symlink,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FileIdentity {
    pub volume: u64,
    pub file_id: u128,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EntryInfo {
    pub kind: EntryKind,
    pub owned_by_current_user: bool,
    pub link_count: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EntryStat {
    pub kind: EntryKind,
    pub owned_by_current_user: bool,
    pub link_count: u64,
    pub size: u64,
    pub modified: Option<SystemTime>,
    pub identity: FileIdentity,
}

/// An opened private directory handle anchoring child operations to the verified inode.
pub struct PrivateDir {
    inner: platform::DirHandle,
}

impl PrivateDir {
    /// Opens an existing private directory without following symlinks or reparse points.
    pub fn open_existing(path: &Path) -> io::Result<Option<Self>> {
        platform::DirHandle::open_existing(path, true).map(|opt| opt.map(|inner| Self { inner }))
    }

    /// Opens an existing ancestor directory without requiring a private ACL on the ancestor itself.
    pub fn open_existing_parent(path: &Path) -> io::Result<Option<Self>> {
        platform::DirHandle::open_existing(path, false).map(|opt| opt.map(|inner| Self { inner }))
    }

    /// Ensures the directory exists privately and returns its opened handle.
    pub fn open_or_create_root(path: &Path) -> io::Result<Self> {
        platform::DirHandle::open_or_create_root(path).map(|inner| Self { inner })
    }

    /// Opens a direct child subdirectory relative to this handle without following links.
    pub fn open_subdir(&self, name: &str) -> io::Result<Option<Self>> {
        self.inner
            .open_subdir(name, true)
            .map(|opt| opt.map(|inner| Self { inner }))
    }

    /// Opens a direct child ancestor subdirectory without requiring a private ACL on the child itself.
    pub fn open_parent_subdir(&self, name: &str) -> io::Result<Option<Self>> {
        self.inner
            .open_subdir_os(OsStr::new(name), false)
            .map(|opt| opt.map(|inner| Self { inner }))
    }

    /// Opens a direct child ancestor subdirectory by OS filename without following links.
    pub fn open_parent_subdir_os(&self, name: &OsStr) -> io::Result<Option<Self>> {
        self.inner
            .open_subdir_os(name, false)
            .map(|opt| opt.map(|inner| Self { inner }))
    }

    /// Creates or tightens a direct child subdirectory relative to this handle.
    pub fn ensure_subdir(&self, name: &str) -> io::Result<Self> {
        self.inner.ensure_subdir(name).map(|inner| Self { inner })
    }

    /// Tightens permissions on this already-opened directory handle.
    pub fn tighten(&self) -> io::Result<()> {
        self.inner.tighten()
    }

    /// Identity of the opened directory, even if its name has since been reused.
    pub fn identity(&self) -> io::Result<FileIdentity> {
        self.inner.identity()
    }

    /// Opens an existing regular child file read-only, rejecting symlinks and hardlinks.
    pub fn open_read(&self, name: &str) -> io::Result<Option<File>> {
        self.inner.open_read(name)
    }

    /// Opens or creates a private regular child file for read/write, rejecting links.
    pub fn open_read_write(&self, name: &str) -> io::Result<File> {
        self.inner.open_read_write(name)
    }

    /// Opens an existing lock file without creating it, rejecting symlinks and hardlinks.
    pub fn open_existing_lock(&self, name: &str) -> io::Result<Option<File>> {
        self.inner.open_existing_lock(name)
    }

    /// Creates a brand-new private temporary file relative to this directory handle.
    pub fn create_temp(&self, name: &str) -> io::Result<File> {
        self.inner.create_temp(name)
    }

    /// Atomically renames a direct child entry within this directory handle.
    pub fn rename_entry(&self, from: &str, to: &str) -> io::Result<()> {
        self.inner.rename_entry(from, to)
    }

    /// Removes a regular file entry relative to this directory handle.
    pub fn unlink_file(&self, name: &OsStr) -> io::Result<()> {
        self.inner.unlink_file(name)
    }

    /// Removes an empty child subdirectory relative to this directory handle.
    pub fn remove_subdir(&self, name: &str) -> io::Result<()> {
        self.inner.remove_subdir(name)
    }

    /// Flushes directory metadata to durable storage where supported by the OS.
    pub fn sync(&self) -> io::Result<()> {
        self.inner.sync()
    }

    /// Lists direct child entry names bound to this opened directory handle.
    pub fn entry_names(&self) -> io::Result<Vec<OsString>> {
        self.inner.entry_names()
    }

    /// Opens an existing regular child file read-only without following links or blocking on FIFOs.
    /// Does not require a protected DACL on Windows; intended for read-only inspection.
    pub fn open_regular_read(&self, name: &OsStr) -> io::Result<Option<(File, EntryStat)>> {
        self.inner.open_regular_read(name)
    }

    /// Removes a regular file entry relative to this directory handle only if it is still a
    /// single-link regular file owned by the current user matching `expected_identity` and
    /// (when supplied) `expected_modified`.
    pub fn unlink_verified_file(
        &self,
        name: &OsStr,
        expected_identity: FileIdentity,
        expected_modified: Option<SystemTime>,
    ) -> io::Result<bool> {
        self.inner
            .unlink_verified_file(name, expected_identity, expected_modified)
    }

    /// Inspects a direct child entry without following symlinks or reparse points.
    pub fn inspect_entry(&self, name: &OsStr) -> io::Result<EntryInfo> {
        self.inner.inspect_entry(name)
    }

    /// Returns detailed metadata and file identity for a direct child entry without following links.
    pub fn stat_entry(&self, name: &OsStr) -> io::Result<EntryStat> {
        self.inner.stat_entry(name)
    }
}

/// Opens a regular file read-only without following symlinks/reparse points or blocking on FIFOs.
pub fn open_regular_read_nonblocking(path: &Path) -> io::Result<(File, EntryStat)> {
    platform::open_regular_read_nonblocking(path)
}

/// Creates missing parents privately and tightens the requested directory.
/// Existing ancestors are left alone: they may be outside the profile.
pub fn create_dir_all(path: &Path) -> io::Result<()> {
    platform::create_dir_all(path)
}

/// Opens a persistent lock inode without truncating it or following a symlink.
pub fn open_lock(path: &Path) -> io::Result<File> {
    platform::open_lock(path)
}

/// Opens an existing regular profile file read-only without following a symlink.
pub fn open_read(path: &Path) -> io::Result<File> {
    platform::open_read(path)
}

/// Creates a new private temporary file without following a symlink.
pub fn create_temp(path: &Path) -> io::Result<File> {
    platform::create_temp(path)
}

static ATOMIC_WRITE_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempFileGuard(Option<PathBuf>);

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self(Some(path))
    }

    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = fs::remove_file(path);
        }
    }
}

fn open_unique_atomic_temp(
    parent: &Path,
    file_name: &str,
    #[cfg_attr(not(unix), allow(unused_variables))] unix_mode: Option<u32>,
) -> io::Result<(PathBuf, File)> {
    let pid = std::process::id();
    for _ in 0..64 {
        let seq = ATOMIC_WRITE_SEQ.fetch_add(1, Ordering::Relaxed);
        let temp_path = parent.join(format!(".{file_name}.tmp.{pid}.{seq}"));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NOFOLLOW);
            if let Some(mode) = unix_mode {
                options.mode(mode);
            }
        }
        match options.open(&temp_path) {
            Ok(file) => {
                #[cfg(unix)]
                if let Some(mode) = unix_mode {
                    use std::os::unix::fs::PermissionsExt;
                    if let Err(err) = file.set_permissions(fs::Permissions::from_mode(mode)) {
                        drop(file);
                        let _ = fs::remove_file(&temp_path);
                        return Err(err);
                    }
                }
                return Ok((temp_path, file));
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "could not allocate unique temporary file for atomic write",
    ))
}

fn write_atomic_inner(
    target: &Path,
    unix_mode: Option<u32>,
    #[cfg_attr(unix, allow(unused_variables))] readonly: bool,
    write_fn: impl FnOnce(&mut File) -> io::Result<()>,
) -> io::Result<()> {
    let parent = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let file_name = target.file_name().and_then(OsStr::to_str).unwrap_or("tmp");
    let (temp_path, mut file) = open_unique_atomic_temp(parent, file_name, unix_mode)?;
    let mut guard = TempFileGuard::new(temp_path.clone());
    write_fn(&mut file)?;
    file.sync_data()?;
    drop(file);
    #[cfg(not(unix))]
    if readonly {
        let mut perms = fs::metadata(&temp_path)?.permissions();
        perms.set_readonly(true);
        fs::set_permissions(&temp_path, perms)?;
    }
    #[expect(
        clippy::disallowed_methods,
        reason = "centralized atomic write implementation"
    )]
    fs::rename(&temp_path, target)?;
    guard.disarm();
    Ok(())
}

/// Atomically writes `bytes` to `target` using a unique sibling temporary file
/// (`0600` on Unix), syncing file data before renaming and cleaning up on failure.
pub fn write_atomic(target: &Path, bytes: &[u8]) -> io::Result<()> {
    write_atomic_inner(target, Some(0o600), false, |file| file.write_all(bytes))
}

/// Atomically writes `bytes` to `target` with an optional Unix permission mode
/// (`Some(0o600)` for private files, `None` for the process default umask).
pub fn write_atomic_with_mode(
    target: &Path,
    unix_mode: Option<u32>,
    bytes: &[u8],
) -> io::Result<()> {
    write_atomic_inner(target, unix_mode, false, |file| file.write_all(bytes))
}

/// Atomically writes to `target` via `write_fn` while preserving the file mode (Unix)
/// or read-only attribute (non-Unix) from `meta`.
pub fn write_atomic_preserving_metadata(
    target: &Path,
    meta: &fs::Metadata,
    write_fn: impl FnOnce(&mut File) -> io::Result<()>,
) -> io::Result<()> {
    #[cfg(unix)]
    let (unix_mode, readonly) = {
        use std::os::unix::fs::PermissionsExt;
        (Some(meta.permissions().mode() & 0o7777), false)
    };
    #[cfg(not(unix))]
    let (unix_mode, readonly) = (None, meta.permissions().readonly());
    write_atomic_inner(target, unix_mode, readonly, write_fn)
}

#[cfg(unix)]
mod platform {
    use super::{EntryInfo, EntryKind, EntryStat, FileIdentity};
    use std::ffi::{CStr, CString, OsStr, OsString};
    use std::fs::{self, File, OpenOptions};
    use std::io;
    use std::os::fd::{AsRawFd, FromRawFd, RawFd};
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
    use std::path::Path;
    use std::time::{Duration, SystemTime};

    pub(super) struct DirHandle {
        file: File,
    }

    struct DirStream(*mut libc::DIR);

    impl Drop for DirStream {
        fn drop(&mut self) {
            unsafe {
                libc::closedir(self.0);
            }
        }
    }

    impl DirHandle {
        pub(super) fn open_existing(path: &Path, _require_acl: bool) -> io::Result<Option<Self>> {
            let result = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
                .open(path);
            let file = match result {
                Ok(file) => file,
                Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
                Err(err) => return Err(err),
            };
            verify_dir_handle(&file)?;
            Ok(Some(Self { file }))
        }

        pub(super) fn open_or_create_root(path: &Path) -> io::Result<Self> {
            create_dir_all(path)?;
            let file = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
                .open(path)?;
            verify_dir_handle(&file)?;
            tighten(&file, 0o700)?;
            Ok(Self { file })
        }

        pub(super) fn open_subdir(
            &self,
            name: &str,
            require_acl: bool,
        ) -> io::Result<Option<Self>> {
            self.open_subdir_os(OsStr::new(name), require_acl)
        }

        pub(super) fn open_subdir_os(
            &self,
            name: &OsStr,
            _require_acl: bool,
        ) -> io::Result<Option<Self>> {
            let c_name = validate_entry_name(name)?;
            let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
            let Some(file) = openat_optional(self.fd(), &c_name, flags, 0)? else {
                return Ok(None);
            };
            verify_dir_handle(&file)?;
            Ok(Some(Self { file }))
        }

        pub(super) fn ensure_subdir(&self, name: &str) -> io::Result<Self> {
            let c_name = validate_entry_name(OsStr::new(name))?;
            if unsafe { libc::mkdirat(self.fd(), c_name.as_ptr(), 0o700) } != 0 {
                let err = io::Error::last_os_error();
                if err.kind() != io::ErrorKind::AlreadyExists {
                    return Err(err);
                }
            }
            let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
            let file = openat_file(self.fd(), &c_name, flags, 0)?;
            verify_dir_handle(&file)?;
            tighten(&file, 0o700)?;
            Ok(Self { file })
        }

        pub(super) fn tighten(&self) -> io::Result<()> {
            tighten(&self.file, 0o700)
        }

        pub(super) fn identity(&self) -> io::Result<FileIdentity> {
            Ok(fstat_file(&self.file)?.identity)
        }

        pub(super) fn open_read(&self, name: &str) -> io::Result<Option<File>> {
            let c_name = validate_entry_name(OsStr::new(name))?;
            let flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;
            let Some(file) = openat_optional(self.fd(), &c_name, flags, 0)? else {
                return Ok(None);
            };
            verify_regular_file(&file, "Profile file")?;
            Ok(Some(file))
        }

        pub(super) fn open_read_write(&self, name: &str) -> io::Result<File> {
            let c_name = validate_entry_name(OsStr::new(name))?;
            let flags = libc::O_RDWR
                | libc::O_CREAT
                | libc::O_NOFOLLOW
                | libc::O_NONBLOCK
                | libc::O_CLOEXEC;
            let file = openat_file(self.fd(), &c_name, flags, 0o600)?;
            verify_regular_file(&file, "Profile file")?;
            tighten(&file, 0o600)?;
            Ok(file)
        }

        pub(super) fn open_existing_lock(&self, name: &str) -> io::Result<Option<File>> {
            let c_name = validate_entry_name(OsStr::new(name))?;
            let flags = libc::O_RDWR | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;
            let Some(file) = openat_optional(self.fd(), &c_name, flags, 0)? else {
                return Ok(None);
            };
            verify_regular_file(&file, "Profile lock")?;
            Ok(Some(file))
        }

        pub(super) fn create_temp(&self, name: &str) -> io::Result<File> {
            let c_name = validate_entry_name(OsStr::new(name))?;
            let flags =
                libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC;
            let file = openat_file(self.fd(), &c_name, flags, 0o600)?;
            verify_regular_file(&file, "Profile temp file")?;
            tighten(&file, 0o600)?;
            Ok(file)
        }

        pub(super) fn rename_entry(&self, from: &str, to: &str) -> io::Result<()> {
            let c_from = validate_entry_name(OsStr::new(from))?;
            let c_to = validate_entry_name(OsStr::new(to))?;
            let rc =
                unsafe { libc::renameat(self.fd(), c_from.as_ptr(), self.fd(), c_to.as_ptr()) };
            check_posix(rc)
        }

        pub(super) fn unlink_file(&self, name: &OsStr) -> io::Result<()> {
            let c_name = validate_entry_name(name)?;
            check_posix(unsafe { libc::unlinkat(self.fd(), c_name.as_ptr(), 0) })
        }

        pub(super) fn remove_subdir(&self, name: &str) -> io::Result<()> {
            let c_name = validate_entry_name(OsStr::new(name))?;
            let rc = unsafe { libc::unlinkat(self.fd(), c_name.as_ptr(), libc::AT_REMOVEDIR) };
            check_posix(rc)
        }

        pub(super) fn sync(&self) -> io::Result<()> {
            self.file.sync_all()
        }

        pub(super) fn entry_names(&self) -> io::Result<Vec<OsString>> {
            let dup_fd = unsafe { libc::fcntl(self.fd(), libc::F_DUPFD_CLOEXEC, 0) };
            if dup_fd < 0 {
                return Err(io::Error::last_os_error());
            }
            let raw = unsafe { libc::fdopendir(dup_fd) };
            if raw.is_null() {
                let err = io::Error::last_os_error();
                unsafe {
                    libc::close(dup_fd);
                }
                return Err(err);
            }
            let stream = DirStream(raw);
            unsafe {
                libc::rewinddir(stream.0);
            }
            read_dir_stream(stream.0)
        }

        pub(super) fn open_regular_read(
            &self,
            name: &OsStr,
        ) -> io::Result<Option<(File, EntryStat)>> {
            let c_name = validate_entry_name(name)?;
            let flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;
            let Some(file) = openat_optional(self.fd(), &c_name, flags, 0)? else {
                return Ok(None);
            };
            let stat = fstat_file(&file)?;
            if stat.kind != EntryKind::File {
                return Err(io::Error::other("Profile entry is not a regular file"));
            }
            Ok(Some((file, stat)))
        }

        pub(super) fn unlink_verified_file(
            &self,
            name: &OsStr,
            expected_identity: FileIdentity,
            expected_modified: Option<SystemTime>,
        ) -> io::Result<bool> {
            let c_name = validate_entry_name(name)?;
            let stat = match self.stat_entry(name) {
                Ok(stat) => stat,
                Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
                Err(err) => return Err(err),
            };
            if !matches_verified_file(&stat, expected_identity, expected_modified) {
                return Ok(false);
            }
            match check_posix(unsafe { libc::unlinkat(self.fd(), c_name.as_ptr(), 0) }) {
                Ok(()) => Ok(true),
                Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
                Err(err) => Err(err),
            }
        }

        pub(super) fn inspect_entry(&self, name: &OsStr) -> io::Result<EntryInfo> {
            let stat = self.stat_entry(name)?;
            Ok(EntryInfo {
                kind: stat.kind,
                owned_by_current_user: stat.owned_by_current_user,
                link_count: stat.link_count,
            })
        }

        pub(super) fn stat_entry(&self, name: &OsStr) -> io::Result<EntryStat> {
            let c_name = validate_entry_name(name)?;
            let mut st: libc::stat = unsafe { std::mem::zeroed() };
            let rc = unsafe {
                libc::fstatat(
                    self.fd(),
                    c_name.as_ptr(),
                    &mut st,
                    libc::AT_SYMLINK_NOFOLLOW,
                )
            };
            check_posix(rc)?;
            Ok(stat_to_entry_stat(&st))
        }

        fn fd(&self) -> RawFd {
            self.file.as_raw_fd()
        }
    }

    pub(super) fn create_dir_all(path: &Path) -> io::Result<()> {
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true).mode(0o700);
        builder.create(path)?;
        let directory = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(path)?;
        verify_dir_handle(&directory)?;
        tighten(&directory, 0o700)
    }

    pub(super) fn open_lock(path: &Path) -> io::Result<File> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(path)?;
        verify_regular_file(&file, "Profile lock")?;
        tighten(&file, 0o600)?;
        Ok(file)
    }

    pub(super) fn open_read(path: &Path) -> io::Result<File> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(path)?;
        verify_regular_file(&file, "Profile file")?;
        Ok(file)
    }

    pub(super) fn open_regular_read_nonblocking(path: &Path) -> io::Result<(File, EntryStat)> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(path)?;
        let stat = fstat_file(&file)?;
        if stat.kind != EntryKind::File {
            return Err(io::Error::other("Profile entry is not a regular file"));
        }
        Ok((file, stat))
    }

    pub(super) fn create_temp(path: &Path) -> io::Result<File> {
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(path)?;
        verify_regular_file(&file, "Profile temp file")?;
        tighten(&file, 0o600)?;
        Ok(file)
    }

    fn validate_entry_name(name: &OsStr) -> io::Result<CString> {
        let bytes = name.as_bytes();
        if bytes.is_empty()
            || bytes == b"."
            || bytes == b".."
            || bytes.contains(&b'/')
            || bytes.contains(&0)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Private directory entry name must be a single path component",
            ));
        }
        CString::new(bytes).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "Private directory entry name contains interior NUL",
            )
        })
    }

    fn openat_file(
        dir_fd: RawFd,
        name: &CStr,
        flags: libc::c_int,
        mode: libc::mode_t,
    ) -> io::Result<File> {
        let fd = unsafe { libc::openat(dir_fd, name.as_ptr(), flags, mode as libc::c_uint) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(unsafe { File::from_raw_fd(fd) })
    }

    fn openat_optional(
        dir_fd: RawFd,
        name: &CStr,
        flags: libc::c_int,
        mode: libc::mode_t,
    ) -> io::Result<Option<File>> {
        match openat_file(dir_fd, name, flags, mode) {
            Ok(file) => Ok(Some(file)),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err),
        }
    }

    fn check_posix(rc: libc::c_int) -> io::Result<()> {
        if rc == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    fn verify_dir_handle(file: &File) -> io::Result<()> {
        let meta = file.metadata()?;
        if !meta.is_dir() {
            return Err(io::Error::other("Profile path is not a directory"));
        }
        verify_owner(&meta, "Profile directory")
    }

    fn verify_regular_file(file: &File, label: &str) -> io::Result<()> {
        let meta = file.metadata()?;
        if !meta.is_file() {
            return Err(io::Error::other(format!("{label} is not a regular file")));
        }
        verify_owner(&meta, label)?;
        if meta.nlink() != 1 {
            return Err(io::Error::other(format!(
                "{label} has unexpected hard link count ({})",
                meta.nlink()
            )));
        }
        Ok(())
    }

    fn matches_verified_file(
        stat: &EntryStat,
        expected_identity: FileIdentity,
        expected_modified: Option<SystemTime>,
    ) -> bool {
        stat.kind == EntryKind::File
            && stat.owned_by_current_user
            && stat.link_count == 1
            && stat.identity == expected_identity
            && expected_modified.is_none_or(|exp| stat.modified == Some(exp))
    }

    fn verify_owner(meta: &fs::Metadata, label: &str) -> io::Result<()> {
        if meta.uid() != current_euid() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("{label} is not owned by the current user"),
            ));
        }
        Ok(())
    }

    fn current_euid() -> u32 {
        unsafe { libc::geteuid() }
    }

    fn tighten(file: &File, mode: u32) -> io::Result<()> {
        let metadata = file.metadata()?;
        if metadata.uid() == current_euid() && metadata.permissions().mode() & 0o7777 != mode {
            file.set_permissions(fs::Permissions::from_mode(mode))?;
        }
        Ok(())
    }

    fn fstat_file(file: &File) -> io::Result<EntryStat> {
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        check_posix(unsafe { libc::fstat(file.as_raw_fd(), &mut st) })?;
        Ok(stat_to_entry_stat(&st))
    }

    #[allow(clippy::unnecessary_cast)]
    fn stat_mtime(st: &libc::stat) -> Option<SystemTime> {
        let secs = st.st_mtime as i64;
        let nsecs = st.st_mtime_nsec as i64;
        if !(0..1_000_000_000).contains(&nsecs) {
            return None;
        }
        if secs >= 0 {
            SystemTime::UNIX_EPOCH.checked_add(Duration::new(secs as u64, nsecs as u32))
        } else {
            let base =
                SystemTime::UNIX_EPOCH.checked_sub(Duration::from_secs(secs.unsigned_abs()))?;
            base.checked_add(Duration::from_nanos(nsecs as u64))
        }
    }

    #[allow(clippy::unnecessary_cast)]
    fn stat_to_entry_stat(st: &libc::stat) -> EntryStat {
        let kind = match st.st_mode & libc::S_IFMT {
            libc::S_IFREG => EntryKind::File,
            libc::S_IFDIR => EntryKind::Dir,
            libc::S_IFLNK => EntryKind::Symlink,
            _ => EntryKind::Other,
        };
        EntryStat {
            kind,
            owned_by_current_user: st.st_uid == current_euid(),
            link_count: st.st_nlink as u64,
            size: u64::try_from(st.st_size).unwrap_or(0),
            modified: stat_mtime(st),
            identity: FileIdentity {
                volume: st.st_dev as u64,
                file_id: st.st_ino as u128,
            },
        }
    }

    fn read_dir_stream(dir: *mut libc::DIR) -> io::Result<Vec<OsString>> {
        let mut names = Vec::new();
        loop {
            clear_errno();
            let entry = unsafe { libc::readdir(dir) };
            if entry.is_null() {
                let err = io::Error::last_os_error();
                if err.raw_os_error().is_some_and(|code| code != 0) {
                    return Err(err);
                }
                return Ok(names);
            }
            let bytes = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()).to_bytes() };
            if bytes != b"." && bytes != b".." {
                names.push(OsString::from_vec(bytes.to_vec()));
            }
        }
    }

    fn clear_errno() {
        #[cfg(any(
            target_os = "macos",
            target_os = "ios",
            target_os = "freebsd",
            target_os = "dragonfly"
        ))]
        unsafe {
            *libc::__error() = 0;
        }
        #[cfg(any(target_os = "linux", target_os = "android"))]
        unsafe {
            *libc::__errno_location() = 0;
        }
        #[cfg(any(target_os = "netbsd", target_os = "openbsd"))]
        unsafe {
            *libc::__errno() = 0;
        }
    }
}

#[cfg(windows)]
mod platform {
    use super::{EntryInfo, EntryKind, EntryStat, FileIdentity};
    use std::ffi::{OsStr, OsString};
    use std::fs::{self, File, OpenOptions};
    use std::io;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle};
    use std::path::{Path, PathBuf};
    use std::time::{Duration, SystemTime};

    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_INSUFFICIENT_BUFFER, FILETIME, GENERIC_READ, GENERIC_WRITE, HANDLE,
        INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::Security::{
        ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, ACL_REVISION, ACL_SIZE_INFORMATION,
        AclSizeInformation, AddAccessAllowedAce, CreateWellKnownSid, DACL_SECURITY_INFORMATION,
        EqualSid, GetAce, GetAclInformation, GetKernelObjectSecurity, GetLengthSid,
        GetSecurityDescriptorControl, GetSecurityDescriptorDacl, GetSecurityDescriptorOwner,
        GetTokenInformation, InitializeAcl, InitializeSecurityDescriptor,
        OWNER_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION, PSID, SE_DACL_PRESENT,
        SE_DACL_PROTECTED, SECURITY_DESCRIPTOR, SECURITY_MAX_SID_SIZE, SetKernelObjectSecurity,
        SetSecurityDescriptorControl, SetSecurityDescriptorDacl, TOKEN_OWNER, TOKEN_QUERY,
        TOKEN_USER, TokenOwner, TokenUser, WinLocalSystemSid,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, CreateFileW, DELETE, DeleteFileW, FILE_ALL_ACCESS,
        FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_DISPOSITION_INFO,
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_LIST_DIRECTORY,
        FILE_NAME_NORMALIZED, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ,
        FILE_SHARE_WRITE, FILE_TYPE_DISK, FileDispositionInfo, GetFileInformationByHandle,
        GetFileType, GetFinalPathNameByHandleW, MOVEFILE_REPLACE_EXISTING, MoveFileExW,
        OPEN_EXISTING, READ_CONTROL, RemoveDirectoryW, SYNCHRONIZE, SetFileInformationByHandle,
        VOLUME_NAME_DOS, WRITE_DAC,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    const SECURITY_DESCRIPTOR_REVISION: u32 = 1;
    const ACCESS_ALLOWED_ACE_TYPE: u8 = 0;

    struct OwnedHandle(HANDLE);

    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
                unsafe {
                    CloseHandle(self.0);
                }
            }
        }
    }

    pub(super) struct DirHandle {
        _file: File,
        path: PathBuf,
    }

    impl DirHandle {
        pub(super) fn open_existing(path: &Path, require_acl: bool) -> io::Result<Option<Self>> {
            let access = FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES | READ_CONTROL | SYNCHRONIZE;
            let Some(file) = open_dir_file(path, access)? else {
                return Ok(None);
            };
            verify_dir_info(&file)?;
            if require_acl {
                verify_private_dacl(&file)?;
            } else {
                verify_owner(&file)?;
            }
            let pinned = final_path_for_handle(&file)?;
            Ok(Some(Self {
                _file: file,
                path: pinned,
            }))
        }

        pub(super) fn open_or_create_root(path: &Path) -> io::Result<Self> {
            create_dir_all(path)?;
            open_and_tighten_dir(path)
        }

        pub(super) fn open_subdir(
            &self,
            name: &str,
            require_acl: bool,
        ) -> io::Result<Option<Self>> {
            self.open_subdir_os(OsStr::new(name), require_acl)
        }

        pub(super) fn open_subdir_os(
            &self,
            name: &OsStr,
            require_acl: bool,
        ) -> io::Result<Option<Self>> {
            validate_entry_name(name)?;
            let dir_path = final_path_for_handle(&self._file)?;
            Self::open_existing(&dir_path.join(name), require_acl)
        }

        pub(super) fn ensure_subdir(&self, name: &str) -> io::Result<Self> {
            validate_entry_name(OsStr::new(name))?;
            let child = self.path.join(name);
            if let Err(err) = fs::create_dir(&child)
                && err.kind() != io::ErrorKind::AlreadyExists
            {
                return Err(err);
            }
            open_and_tighten_dir(&child)
        }

        pub(super) fn tighten(&self) -> io::Result<()> {
            verify_private_dacl(&self._file)
        }

        pub(super) fn identity(&self) -> io::Result<FileIdentity> {
            Ok(file_handle_stat(&self._file)?.identity)
        }

        pub(super) fn open_read(&self, name: &str) -> io::Result<Option<File>> {
            validate_entry_name(OsStr::new(name))?;
            match open_read(&self.path.join(name)) {
                Ok(file) => Ok(Some(file)),
                Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
                Err(err) => Err(err),
            }
        }

        pub(super) fn open_read_write(&self, name: &str) -> io::Result<File> {
            validate_entry_name(OsStr::new(name))?;
            open_lock(&self.path.join(name))
        }

        pub(super) fn open_existing_lock(&self, name: &str) -> io::Result<Option<File>> {
            validate_entry_name(OsStr::new(name))?;
            let result = OpenOptions::new()
                .read(true)
                .write(true)
                .access_mode(GENERIC_READ | GENERIC_WRITE | READ_CONTROL)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
                .open(self.path.join(name));
            let file = match result {
                Ok(file) => file,
                Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
                Err(err) => return Err(err),
            };
            verify_regular_file_info(&file, "Profile lock")?;
            verify_private_dacl(&file)?;
            Ok(Some(file))
        }

        pub(super) fn create_temp(&self, name: &str) -> io::Result<File> {
            validate_entry_name(OsStr::new(name))?;
            create_temp(&self.path.join(name))
        }

        pub(super) fn rename_entry(&self, from: &str, to: &str) -> io::Result<()> {
            validate_entry_name(OsStr::new(from))?;
            validate_entry_name(OsStr::new(to))?;
            let src = encode_wide_path(&self.path.join(from))?;
            let dst = encode_wide_path(&self.path.join(to))?;
            check_win32(unsafe {
                MoveFileExW(src.as_ptr(), dst.as_ptr(), MOVEFILE_REPLACE_EXISTING)
            })
        }

        pub(super) fn unlink_file(&self, name: &OsStr) -> io::Result<()> {
            validate_entry_name(name)?;
            let info = self.inspect_entry(name)?;
            if info.kind != EntryKind::File || !info.owned_by_current_user || info.link_count != 1 {
                return Err(io::Error::other(
                    "Refusing to unlink unverified profile file",
                ));
            }
            let wide = encode_wide_path(&self.path.join(name))?;
            check_win32(unsafe { DeleteFileW(wide.as_ptr()) })
        }

        pub(super) fn remove_subdir(&self, name: &str) -> io::Result<()> {
            validate_entry_name(OsStr::new(name))?;
            let info = self.inspect_entry(OsStr::new(name))?;
            if info.kind != EntryKind::Dir || !info.owned_by_current_user {
                return Err(io::Error::other(
                    "Refusing to remove unverified profile directory",
                ));
            }
            let wide = encode_wide_path(&self.path.join(name))?;
            check_win32(unsafe { RemoveDirectoryW(wide.as_ptr()) })
        }

        pub(super) fn sync(&self) -> io::Result<()> {
            Ok(())
        }

        pub(super) fn entry_names(&self) -> io::Result<Vec<OsString>> {
            let dir_path = final_path_for_handle(&self._file)?;
            let mut names = Vec::new();
            for entry in fs::read_dir(&dir_path)? {
                names.push(entry?.file_name());
            }
            Ok(names)
        }

        pub(super) fn open_regular_read(
            &self,
            name: &OsStr,
        ) -> io::Result<Option<(File, EntryStat)>> {
            validate_entry_name(name)?;
            let dir_path = final_path_for_handle(&self._file)?;
            match open_regular_read_nonblocking(&dir_path.join(name)) {
                Ok(found) => Ok(Some(found)),
                Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
                Err(err) => Err(err),
            }
        }

        pub(super) fn unlink_verified_file(
            &self,
            name: &OsStr,
            expected_identity: FileIdentity,
            expected_modified: Option<SystemTime>,
        ) -> io::Result<bool> {
            validate_entry_name(name)?;
            let dir_path = final_path_for_handle(&self._file)?;
            let access = DELETE | FILE_READ_ATTRIBUTES | READ_CONTROL;
            let Some(file) = open_no_follow_existing(&dir_path.join(name), access, 0)? else {
                return Ok(false);
            };
            let stat = file_handle_stat(&file)?;
            let same_parent = final_path_for_handle(&file)
                .ok()
                .and_then(|p| p.parent().map(Path::to_path_buf))
                .is_some_and(|parent| parent == dir_path);
            if stat.kind != EntryKind::File
                || !stat.owned_by_current_user
                || stat.link_count != 1
                || stat.identity != expected_identity
                || expected_modified.is_some_and(|exp| stat.modified != Some(exp))
                || !same_parent
            {
                return Ok(false);
            }
            let disp = FILE_DISPOSITION_INFO { DeleteFile: true };
            check_win32(unsafe {
                SetFileInformationByHandle(
                    file.as_raw_handle() as HANDLE,
                    FileDispositionInfo,
                    (&disp as *const FILE_DISPOSITION_INFO).cast(),
                    std::mem::size_of::<FILE_DISPOSITION_INFO>() as u32,
                )
            })?;
            Ok(true)
        }

        pub(super) fn inspect_entry(&self, name: &OsStr) -> io::Result<EntryInfo> {
            let stat = self.stat_entry(name)?;
            Ok(EntryInfo {
                kind: stat.kind,
                owned_by_current_user: stat.owned_by_current_user,
                link_count: stat.link_count,
            })
        }

        pub(super) fn stat_entry(&self, name: &OsStr) -> io::Result<EntryStat> {
            validate_entry_name(name)?;
            let dir_path = final_path_for_handle(&self._file)?;
            let access = FILE_READ_ATTRIBUTES | READ_CONTROL;
            let Some(file) = open_dir_file(&dir_path.join(name), access)? else {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    "Private directory entry does not exist",
                ));
            };
            file_handle_stat(&file)
        }
    }

    pub(super) fn create_dir_all(path: &Path) -> io::Result<()> {
        let mut missing = Vec::new();
        let mut cur = path;
        loop {
            match fs::symlink_metadata(cur) {
                Ok(_) => break,
                Err(err) if err.kind() == io::ErrorKind::NotFound => {
                    missing.push(cur.to_path_buf());
                    match cur.parent() {
                        Some(parent) if !parent.as_os_str().is_empty() && parent != cur => {
                            cur = parent;
                        }
                        _ => break,
                    }
                }
                Err(err) => return Err(err),
            }
        }
        for dir in missing.into_iter().rev() {
            if let Err(err) = fs::create_dir(&dir)
                && err.kind() != io::ErrorKind::AlreadyExists
            {
                return Err(err);
            }
            let _ = open_and_tighten_dir(&dir)?;
        }
        let _ = open_and_tighten_dir(path)?;
        Ok(())
    }

    pub(super) fn open_lock(path: &Path) -> io::Result<File> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .access_mode(GENERIC_READ | GENERIC_WRITE | READ_CONTROL | WRITE_DAC)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)?;
        verify_regular_file_info(&file, "Profile lock")?;
        verify_owner(&file)?;
        ensure_private_dacl(&file)?;
        Ok(file)
    }

    pub(super) fn open_read(path: &Path) -> io::Result<File> {
        let file = OpenOptions::new()
            .read(true)
            .access_mode(GENERIC_READ | READ_CONTROL)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)?;
        verify_regular_file_info(&file, "Profile file")?;
        verify_private_dacl(&file)?;
        Ok(file)
    }

    pub(super) fn open_regular_read_nonblocking(path: &Path) -> io::Result<(File, EntryStat)> {
        let access = GENERIC_READ | FILE_READ_ATTRIBUTES | READ_CONTROL;
        let file = open_no_follow_existing(path, access, 0)?.ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, "Profile entry does not exist")
        })?;
        let stat = file_handle_stat(&file)?;
        if stat.kind != EntryKind::File {
            return Err(io::Error::other("Profile entry is not a regular file"));
        }
        Ok((file, stat))
    }

    fn open_no_follow_existing(
        path: &Path,
        access: u32,
        extra_flags: u32,
    ) -> io::Result<Option<File>> {
        let wide = encode_wide_path(path)?;
        let share = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;
        let flags = FILE_FLAG_OPEN_REPARSE_POINT | extra_flags;
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                access,
                share,
                std::ptr::null(),
                OPEN_EXISTING,
                flags,
                std::ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::NotFound {
                return Ok(None);
            }
            return Err(err);
        }
        Ok(Some(unsafe { File::from_raw_handle(handle as _) }))
    }

    fn filetime_to_system_time(ft: FILETIME) -> Option<SystemTime> {
        const WINDOWS_EPOCH_OFFSET_100NS: u64 = 116_444_736_000_000_000;
        let ticks = (u64::from(ft.dwHighDateTime) << 32) | u64::from(ft.dwLowDateTime);
        if ticks == 0 {
            return None;
        }
        if let Some(since_unix) = ticks.checked_sub(WINDOWS_EPOCH_OFFSET_100NS) {
            let secs = since_unix / 10_000_000;
            let nanos = ((since_unix % 10_000_000) * 100) as u32;
            SystemTime::UNIX_EPOCH.checked_add(Duration::new(secs, nanos))
        } else {
            let before_unix = WINDOWS_EPOCH_OFFSET_100NS - ticks;
            let secs = before_unix / 10_000_000;
            let nanos = ((before_unix % 10_000_000) * 100) as u32;
            SystemTime::UNIX_EPOCH.checked_sub(Duration::new(secs, nanos))
        }
    }

    fn file_handle_stat(file: &File) -> io::Result<EntryStat> {
        let info = handle_file_info(file)?;
        let file_type = unsafe { GetFileType(file.as_raw_handle() as HANDLE) };
        let kind = if (info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            EntryKind::Symlink
        } else if (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY) != 0 {
            EntryKind::Dir
        } else if file_type == FILE_TYPE_DISK {
            EntryKind::File
        } else {
            EntryKind::Other
        };
        let size = (u64::from(info.nFileSizeHigh) << 32) | u64::from(info.nFileSizeLow);
        let file_id = (u128::from(info.nFileIndexHigh) << 32) | u128::from(info.nFileIndexLow);
        Ok(EntryStat {
            kind,
            owned_by_current_user: verify_owner(file).is_ok(),
            link_count: u64::from(info.nNumberOfLinks),
            size,
            modified: filetime_to_system_time(info.ftLastWriteTime),
            identity: FileIdentity {
                volume: u64::from(info.dwVolumeSerialNumber),
                file_id,
            },
        })
    }

    pub(super) fn create_temp(path: &Path) -> io::Result<File> {
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .access_mode(GENERIC_WRITE | READ_CONTROL | WRITE_DAC)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)?;
        verify_regular_file_info(&file, "Profile temp file")?;
        verify_owner(&file)?;
        ensure_private_dacl(&file)?;
        Ok(file)
    }

    fn open_and_tighten_dir(path: &Path) -> io::Result<DirHandle> {
        let access =
            FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES | READ_CONTROL | WRITE_DAC | SYNCHRONIZE;
        let file = open_dir_file(path, access)?.ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, "Profile directory does not exist")
        })?;
        verify_dir_info(&file)?;
        verify_owner(&file)?;
        ensure_private_dacl(&file)?;
        let pinned = final_path_for_handle(&file)?;
        Ok(DirHandle {
            _file: file,
            path: pinned,
        })
    }

    fn open_dir_file(path: &Path, access: u32) -> io::Result<Option<File>> {
        let wide = encode_wide_path(path)?;
        let share = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;
        let flags = FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT;
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                access,
                share,
                std::ptr::null(),
                OPEN_EXISTING,
                flags,
                std::ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::NotFound {
                return Ok(None);
            }
            return Err(err);
        }
        Ok(Some(unsafe { File::from_raw_handle(handle as _) }))
    }

    fn validate_entry_name(name: &OsStr) -> io::Result<()> {
        let units: Vec<u16> = name.encode_wide().collect();
        let dot = [u16::from(b'.')];
        let dotdot = [u16::from(b'.'), u16::from(b'.')];
        if units.is_empty()
            || units == dot
            || units == dotdot
            || units.iter().any(|&u| {
                u == 0 || u == u16::from(b'/') || u == u16::from(b'\\') || u == u16::from(b':')
            })
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Private directory entry name must be a single path component",
            ));
        }
        Ok(())
    }

    fn encode_wide_path(path: &Path) -> io::Result<Vec<u16>> {
        const VERBATIM_PREFIX: [u16; 4] = [b'\\' as u16, b'\\' as u16, b'?' as u16, b'\\' as u16];
        const DEVICE_PREFIX: [u16; 4] = [b'\\' as u16, b'\\' as u16, b'.' as u16, b'\\' as u16];
        const UNC_PREFIX: [u16; 2] = [b'\\' as u16, b'\\' as u16];

        let mut raw: Vec<u16> = path.as_os_str().encode_wide().collect();
        if raw.starts_with(&VERBATIM_PREFIX) || raw.starts_with(&DEVICE_PREFIX) || raw.len() < 248 {
            raw.push(0);
            return Ok(raw);
        }
        let abs = std::path::absolute(path)?;
        let mut abs_units: Vec<u16> = abs
            .as_os_str()
            .encode_wide()
            .map(|u| if u == b'/' as u16 { b'\\' as u16 } else { u })
            .collect();
        if abs_units.starts_with(&VERBATIM_PREFIX) || abs_units.starts_with(&DEVICE_PREFIX) {
            abs_units.push(0);
            return Ok(abs_units);
        }
        let mut wide = Vec::with_capacity(abs_units.len() + 9);
        if abs_units.starts_with(&UNC_PREFIX) {
            wide.extend(r"\\?\UNC\".encode_utf16());
            wide.extend_from_slice(&abs_units[2..]);
        } else {
            wide.extend(r"\\?\".encode_utf16());
            wide.extend_from_slice(&abs_units);
        }
        wide.push(0);
        Ok(wide)
    }

    fn check_win32(ok: i32) -> io::Result<()> {
        if ok != 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    fn handle_file_info(file: &File) -> io::Result<BY_HANDLE_FILE_INFORMATION> {
        let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
        check_win32(unsafe {
            GetFileInformationByHandle(file.as_raw_handle() as HANDLE, &mut info)
        })?;
        Ok(info)
    }

    fn verify_dir_info(file: &File) -> io::Result<()> {
        let info = handle_file_info(file)?;
        if (info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return Err(io::Error::other(
                "Refusing reparse point in private profile directory",
            ));
        }
        if (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY) == 0 {
            return Err(io::Error::other("Profile path is not a directory"));
        }
        Ok(())
    }

    fn verify_regular_file_info(file: &File, label: &str) -> io::Result<()> {
        let info = handle_file_info(file)?;
        if (info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return Err(io::Error::other(format!(
                "Refusing reparse point for {label}"
            )));
        }
        if (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY) != 0 {
            return Err(io::Error::other(format!("{label} is not a regular file")));
        }
        if info.nNumberOfLinks != 1 {
            return Err(io::Error::other(format!(
                "{label} has unexpected hard link count ({})",
                info.nNumberOfLinks
            )));
        }
        Ok(())
    }

    fn final_path_for_handle(file: &File) -> io::Result<PathBuf> {
        let flags = FILE_NAME_NORMALIZED | VOLUME_NAME_DOS;
        let needed = unsafe {
            GetFinalPathNameByHandleW(
                file.as_raw_handle() as HANDLE,
                std::ptr::null_mut(),
                0,
                flags,
            )
        };
        if needed == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut buf = vec![0u16; needed as usize];
        let written = unsafe {
            GetFinalPathNameByHandleW(
                file.as_raw_handle() as HANDLE,
                buf.as_mut_ptr(),
                needed,
                flags,
            )
        };
        if written == 0 || written >= needed {
            return Err(io::Error::last_os_error());
        }
        Ok(PathBuf::from(OsString::from_wide(&buf[..written as usize])))
    }

    fn open_process_token() -> io::Result<OwnedHandle> {
        let mut raw_token: HANDLE = std::ptr::null_mut();
        check_win32(unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw_token) })?;
        Ok(OwnedHandle(raw_token))
    }

    fn query_token_info(token: HANDLE, class: i32) -> io::Result<Vec<usize>> {
        let mut needed = 0u32;
        let _ = unsafe { GetTokenInformation(token, class, std::ptr::null_mut(), 0, &mut needed) };
        if needed == 0 {
            return Err(io::Error::last_os_error());
        }
        let word_len = (needed as usize).div_ceil(std::mem::size_of::<usize>());
        let mut buf = vec![0usize; word_len];
        let byte_len = (buf.len() * std::mem::size_of::<usize>()) as u32;
        check_win32(unsafe {
            GetTokenInformation(token, class, buf.as_mut_ptr().cast(), byte_len, &mut needed)
        })?;
        Ok(buf)
    }

    fn current_user_sid() -> io::Result<Vec<u32>> {
        let token = open_process_token()?;
        let buf = query_token_info(token.0, TokenUser)?;
        let user = unsafe { &*(buf.as_ptr().cast::<TOKEN_USER>()) };
        copy_sid_words(user.User.Sid)
    }

    fn current_owner_sid() -> io::Result<Vec<u32>> {
        let token = open_process_token()?;
        let buf = query_token_info(token.0, TokenOwner)?;
        let owner = unsafe { &*(buf.as_ptr().cast::<TOKEN_OWNER>()) };
        copy_sid_words(owner.Owner)
    }

    fn copy_sid_words(sid: PSID) -> io::Result<Vec<u32>> {
        if sid.is_null() {
            return Err(io::Error::other("Missing Windows SID"));
        }
        let sid_len = unsafe { GetLengthSid(sid) } as usize;
        if sid_len == 0 {
            return Err(io::Error::other("Invalid Windows SID length"));
        }
        let mut words = vec![0u32; sid_len.div_ceil(4)];
        unsafe {
            std::ptr::copy_nonoverlapping(sid.cast::<u8>(), words.as_mut_ptr().cast(), sid_len);
        }
        Ok(words)
    }

    fn local_system_sid() -> io::Result<Vec<u32>> {
        let mut len = SECURITY_MAX_SID_SIZE;
        let mut words = vec![0u32; (len as usize).div_ceil(4)];
        check_win32(unsafe {
            CreateWellKnownSid(
                WinLocalSystemSid,
                std::ptr::null_mut(),
                words.as_mut_ptr().cast(),
                &mut len,
            )
        })?;
        Ok(words)
    }

    fn read_security_descriptor(file: &File, info: u32) -> io::Result<Vec<usize>> {
        let handle = file.as_raw_handle() as HANDLE;
        let mut needed = 0u32;
        let first =
            unsafe { GetKernelObjectSecurity(handle, info, std::ptr::null_mut(), 0, &mut needed) };
        if first != 0 {
            return Err(io::Error::other("Unexpected empty security descriptor"));
        }
        let err = io::Error::last_os_error();
        if err.raw_os_error() != Some(ERROR_INSUFFICIENT_BUFFER as i32) || needed == 0 {
            return Err(err);
        }
        let words = (needed as usize).div_ceil(std::mem::size_of::<usize>());
        let mut buf = vec![0usize; words];
        let byte_len = (buf.len() * std::mem::size_of::<usize>()) as u32;
        check_win32(unsafe {
            GetKernelObjectSecurity(handle, info, buf.as_mut_ptr().cast(), byte_len, &mut needed)
        })?;
        Ok(buf)
    }

    fn verify_owner(file: &File) -> io::Result<()> {
        let mut user_sid = current_user_sid()?;
        let mut owner_sid = current_owner_sid()?;
        let mut sd = read_security_descriptor(file, OWNER_SECURITY_INFORMATION)?;
        verify_owner_sid(
            sd.as_mut_ptr().cast(),
            user_sid.as_mut_ptr().cast(),
            owner_sid.as_mut_ptr().cast(),
        )
    }

    fn verify_owner_sid(
        sd: *mut core::ffi::c_void,
        user_sid: PSID,
        token_owner_sid: PSID,
    ) -> io::Result<()> {
        let mut owner: PSID = std::ptr::null_mut();
        let mut defaulted = 0;
        check_win32(unsafe { GetSecurityDescriptorOwner(sd, &mut owner, &mut defaulted) })?;
        let matches = !owner.is_null()
            && unsafe { EqualSid(owner, user_sid) != 0 || EqualSid(owner, token_owner_sid) != 0 };
        if !matches {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Profile entry is not owned by the current user",
            ));
        }
        Ok(())
    }

    fn ensure_private_dacl(file: &File) -> io::Result<()> {
        if verify_private_dacl(file).is_err() {
            set_private_dacl(file)?;
            verify_private_dacl(file)?;
        }
        Ok(())
    }

    fn set_private_dacl(file: &File) -> io::Result<()> {
        let mut user_sid = current_user_sid()?;
        let sid_ptr: PSID = user_sid.as_mut_ptr().cast();
        let sid_len = unsafe { GetLengthSid(sid_ptr) } as usize;
        let acl_bytes = std::mem::size_of::<ACL>() + std::mem::size_of::<ACCESS_ALLOWED_ACE>()
            - std::mem::size_of::<u32>()
            + sid_len;
        let acl_aligned = (acl_bytes + 3) & !3;
        let mut acl_buf = vec![0u32; acl_aligned / 4];
        let acl_ptr = acl_buf.as_mut_ptr().cast::<ACL>();
        check_win32(unsafe { InitializeAcl(acl_ptr, acl_aligned as u32, ACL_REVISION) })?;
        check_win32(unsafe {
            AddAccessAllowedAce(acl_ptr, ACL_REVISION, FILE_ALL_ACCESS, sid_ptr)
        })?;
        let mut sd = SECURITY_DESCRIPTOR::default();
        let sd_ptr = (&mut sd as *mut SECURITY_DESCRIPTOR).cast();
        check_win32(unsafe { InitializeSecurityDescriptor(sd_ptr, SECURITY_DESCRIPTOR_REVISION) })?;
        check_win32(unsafe { SetSecurityDescriptorDacl(sd_ptr, 1, acl_ptr, 0) })?;
        check_win32(unsafe {
            SetSecurityDescriptorControl(sd_ptr, SE_DACL_PROTECTED, SE_DACL_PROTECTED)
        })?;
        let info = DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION;
        check_win32(unsafe {
            SetKernelObjectSecurity(file.as_raw_handle() as HANDLE, info, sd_ptr)
        })
    }

    fn verify_private_dacl(file: &File) -> io::Result<()> {
        let mut user_sid = current_user_sid()?;
        let mut owner_sid = current_owner_sid()?;
        let mut system_sid = local_system_sid()?;
        let info = OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION;
        let mut sd = read_security_descriptor(file, info)?;
        let sd_ptr = sd.as_mut_ptr().cast();
        verify_owner_sid(
            sd_ptr,
            user_sid.as_mut_ptr().cast(),
            owner_sid.as_mut_ptr().cast(),
        )?;
        let dacl = extract_protected_dacl(sd_ptr)?;
        verify_dacl_aces(
            dacl,
            user_sid.as_mut_ptr().cast(),
            system_sid.as_mut_ptr().cast(),
        )
    }

    fn extract_protected_dacl(sd_ptr: *mut core::ffi::c_void) -> io::Result<*const ACL> {
        let mut control = 0u16;
        let mut revision = 0u32;
        check_win32(unsafe { GetSecurityDescriptorControl(sd_ptr, &mut control, &mut revision) })?;
        if (control & SE_DACL_PRESENT) == 0 || (control & SE_DACL_PROTECTED) == 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Profile entry does not have a protected DACL",
            ));
        }
        let mut present = 0;
        let mut defaulted = 0;
        let mut dacl: *mut ACL = std::ptr::null_mut();
        check_win32(unsafe {
            GetSecurityDescriptorDacl(sd_ptr, &mut present, &mut dacl, &mut defaulted)
        })?;
        if present == 0 || dacl.is_null() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Profile entry has an unrestricted DACL",
            ));
        }
        Ok(dacl)
    }

    fn verify_dacl_aces(dacl: *const ACL, user_sid: PSID, system_sid: PSID) -> io::Result<()> {
        let mut size_info = ACL_SIZE_INFORMATION::default();
        check_win32(unsafe {
            GetAclInformation(
                dacl,
                (&mut size_info as *mut ACL_SIZE_INFORMATION).cast(),
                std::mem::size_of::<ACL_SIZE_INFORMATION>() as u32,
                AclSizeInformation,
            )
        })?;
        for idx in 0..size_info.AceCount {
            let mut ace_ptr: *mut core::ffi::c_void = std::ptr::null_mut();
            check_win32(unsafe { GetAce(dacl, idx, &mut ace_ptr) })?;
            verify_single_ace(ace_ptr, user_sid, system_sid)?;
        }
        Ok(())
    }

    fn verify_single_ace(
        ace_ptr: *const core::ffi::c_void,
        user_sid: PSID,
        system_sid: PSID,
    ) -> io::Result<()> {
        let header = unsafe { *(ace_ptr.cast::<ACE_HEADER>()) };
        if header.AceType != ACCESS_ALLOWED_ACE_TYPE {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Unexpected ACE type in profile DACL",
            ));
        }
        let ace = unsafe { &*(ace_ptr.cast::<ACCESS_ALLOWED_ACE>()) };
        let ace_sid: PSID = (&ace.SidStart as *const u32 as *mut u32).cast();
        let allowed =
            unsafe { EqualSid(ace_sid, user_sid) != 0 || EqualSid(ace_sid, system_sid) != 0 };
        if !allowed {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Profile DACL grants access to another principal",
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::{Read, Write};

    #[test]
    fn open_read_and_create_temp_handle_regular_files_and_reject_non_files() {
        let dir = tempfile::tempdir().unwrap();
        let temp_path = dir.path().join("tmp.file");
        let mut created = create_temp(&temp_path).unwrap();
        created.write_all(b"hello").unwrap();
        drop(created);

        assert_eq!(
            create_temp(&temp_path).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );

        let mut reader = open_read(&temp_path).unwrap();
        let mut body = String::new();
        reader.read_to_string(&mut body).unwrap();
        assert_eq!(body, "hello");

        let subdir = dir.path().join("sub");
        create_dir_all(&subdir).unwrap();
        assert!(open_read(&subdir).is_err());

        #[cfg(unix)]
        {
            use std::os::unix::fs::{PermissionsExt, symlink};
            let mode = fs::symlink_metadata(&temp_path)
                .unwrap()
                .permissions()
                .mode()
                & 0o7777;
            assert_eq!(mode, 0o600);

            let link = dir.path().join("link.file");
            symlink(&temp_path, &link).unwrap();
            assert!(open_read(&link).is_err());
            assert!(create_temp(&link).is_err());
        }
    }

    #[cfg(unix)]
    #[test]
    fn private_dir_and_helpers_reject_hardlinks_and_operate_relative_to_handle() {
        let dir = tempfile::tempdir().unwrap();
        let root_path = dir.path().join("root");
        let root = PrivateDir::open_or_create_root(&root_path).unwrap();
        assert!(root.open_existing_lock(".lock").unwrap().is_none());
        assert!(!root_path.join(".lock").exists());

        let child = root.ensure_subdir("child").unwrap();
        let mut tmp = child.create_temp(".tmp.1").unwrap();
        tmp.write_all(b"payload").unwrap();
        drop(tmp);
        child.rename_entry(".tmp.1", "data.txt").unwrap();

        let mut reader = child.open_read("data.txt").unwrap().unwrap();
        let mut content = String::new();
        reader.read_to_string(&mut content).unwrap();
        assert_eq!(content, "payload");

        let outside = dir.path().join("outside.txt");
        fs::write(&outside, "secret").unwrap();
        let linked = root_path.join("child").join("linked.txt");
        fs::hard_link(&outside, &linked).unwrap();
        assert!(child.open_read("linked.txt").is_err());
        assert!(child.open_read_write("linked.txt").is_err());
        assert!(open_read(&linked).is_err());
        assert!(open_lock(&linked).is_err());
        let info = child.inspect_entry(OsStr::new("linked.txt")).unwrap();
        assert_eq!(info.kind, EntryKind::File);
        assert_eq!(info.link_count, 2);
        assert_eq!(fs::read_to_string(&outside).unwrap(), "secret");

        child.unlink_file(OsStr::new("linked.txt")).unwrap();
        child.unlink_file(OsStr::new("data.txt")).unwrap();
        drop(child);
        root.remove_subdir("child").unwrap();
        assert!(!root_path.join("child").exists());
    }

    #[test]
    fn open_parent_subdir_allows_shared_ancestor_and_rejects_links() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        fs::create_dir(&home).unwrap();
        let home_dir = PrivateDir::open_existing_parent(&home).unwrap().unwrap();
        assert!(home_dir.open_parent_subdir("state").unwrap().is_none());

        let state = home.join("state");
        fs::create_dir(&state).unwrap();
        let state_dir = home_dir.open_parent_subdir("state").unwrap().unwrap();
        assert!(state_dir.open_subdir("ptc").unwrap().is_none());

        #[cfg(windows)]
        assert!(home_dir.open_subdir("state").is_err());

        #[cfg(unix)]
        {
            use std::os::unix::fs::{PermissionsExt, symlink};
            let outside = dir.path().join("outside");
            fs::create_dir(&outside).unwrap();
            symlink(&outside, home.join("linked")).unwrap();
            assert!(home_dir.open_parent_subdir("linked").is_err());

            let private_root = PrivateDir::open_or_create_root(&dir.path().join("priv")).unwrap();
            let sub = private_root.ensure_subdir("sub").unwrap();
            let sub_path = dir.path().join("priv").join("sub");
            let moved_path = dir.path().join("priv").join("sub-moved");
            fs::set_permissions(&sub_path, fs::Permissions::from_mode(0o755)).unwrap();
            #[expect(
                clippy::disallowed_methods,
                reason = "test moves directory to verify handle-bound tighten"
            )]
            fs::rename(&sub_path, &moved_path).unwrap();
            sub.tighten().unwrap();
            let mode = fs::symlink_metadata(&moved_path)
                .unwrap()
                .permissions()
                .mode()
                & 0o7777;
            assert_eq!(mode, 0o700);
        }
    }

    #[test]
    fn write_atomic_handles_concurrent_writers_permissions_and_cleans_up_on_error() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("state.json");

        std::thread::scope(|scope| {
            for idx in 0..16 {
                let target = &target;
                scope.spawn(move || {
                    let payload = format!(r#"{{"writer":{idx},"padding":"{}"}}"#, "x".repeat(256));
                    write_atomic(target, payload.as_bytes()).unwrap();
                });
            }
        });

        let final_text = fs::read_to_string(&target).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&final_text).unwrap();
        assert!(parsed.get("writer").and_then(|v| v.as_u64()).is_some());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::symlink_metadata(&target).unwrap().permissions().mode() & 0o7777;
            assert_eq!(mode, 0o600);
        }

        // Rename onto an existing directory fails and must clean up the temporary file.
        let dir_target = dir.path().join("as-dir");
        fs::create_dir(&dir_target).unwrap();
        assert!(write_atomic(&dir_target, b"cannot overwrite dir").is_err());

        // Write closure failure must also clean up the temporary file.
        let failed_target = dir.path().join("failed.json");
        let err = write_atomic_inner(&failed_target, Some(0o600), false, |_| {
            Err(io::Error::other("simulated write error"))
        });
        assert!(err.is_err());
        assert!(!failed_target.exists());

        let leftovers: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp."))
            .collect();
        assert!(leftovers.is_empty(), "leaked temp files: {leftovers:?}");
    }
}
