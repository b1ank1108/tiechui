//! Private profile storage. Permission repairs operate on owned, opened inodes.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::Path;

/// Creates missing parents privately and tightens the requested directory.
/// Existing ancestors are left alone: they may be outside the profile.
pub fn create_dir_all(path: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let directory = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(path)?;
        tighten(&directory, 0o700)?;
    }
    Ok(())
}

/// Opens a persistent lock inode without truncating it or following a symlink.
pub fn open_lock(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("Profile lock is not a regular file"));
    }
    #[cfg(unix)]
    tighten(&file, 0o600)?;
    Ok(file)
}

/// Opens an existing regular profile file read-only without following a symlink.
pub fn open_read(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("Profile file is not a regular file"));
    }
    Ok(file)
}

/// Creates a new private temporary file without following a symlink.
pub fn create_temp(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let file = options.open(path)?;
    #[cfg(unix)]
    tighten(&file, 0o600)?;
    Ok(file)
}

#[cfg(unix)]
fn tighten(file: &File, mode: u32) -> io::Result<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let metadata = file.metadata()?;
    if metadata.uid() == unsafe { libc::geteuid() }
        && metadata.permissions().mode() & 0o7777 != mode
    {
        file.set_permissions(fs::Permissions::from_mode(mode))?;
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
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
}
