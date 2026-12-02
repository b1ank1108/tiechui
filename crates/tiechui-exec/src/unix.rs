use std::ffi::{CString, OsStr};
use std::io;
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::UnixStream;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::ExitStatus;

use tokio::process::{Child, Command};

pub fn resolve_shell() -> io::Result<PathBuf> {
    Ok(resolve_shell_from(
        Path::new("/bin/bash"),
        std::env::var_os("PATH").as_deref(),
    ))
}

fn resolve_shell_from(bin_bash: &Path, path: Option<&OsStr>) -> PathBuf {
    if bin_bash.exists() {
        return bin_bash.into();
    }
    if let Some(path) = path {
        for directory in std::env::split_paths(path) {
            let candidate = directory.join("bash");
            if candidate.is_file()
                && let Ok(path) = CString::new(candidate.as_os_str().as_bytes())
            {
                // access checks executable permission for the current user, including ACLs.
                if unsafe { libc::access(path.as_ptr(), libc::X_OK) } == 0 {
                    return candidate;
                }
            }
        }
    }
    PathBuf::from("sh")
}

/// One socket carries merged stdout/stderr in kernel write order.
pub(crate) async fn output_pipe() -> io::Result<(tokio::net::UnixStream, OwnedFd)> {
    let (reader, writer) = UnixStream::pair()?;
    reader.set_nonblocking(true)?;
    Ok((tokio::net::UnixStream::from_std(reader)?, writer.into()))
}

pub(crate) fn signal(status: &ExitStatus) -> Option<i32> {
    status.signal()
}

fn signal_group(group: i32, value: i32) -> io::Result<()> {
    // kill has no memory-safety preconditions. A negative PID addresses the process group.
    if unsafe { libc::kill(-group, value) } == 0 {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() == Some(libc::ESRCH) {
        Ok(())
    } else {
        Err(io::Error::new(
            error.kind(),
            format!("signal {value} to process group {group}: {error}"),
        ))
    }
}

// A group holding only zombies can return EPERM; that is not a failure.
fn signal_reaped(group: i32, value: i32) -> io::Result<()> {
    match signal_group(group, value) {
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => Ok(()),
        result => result,
    }
}

/// The process group of a spawned child; dropping it while armed kills the group.
pub struct Tree {
    root: i32,
    armed: bool,
}

impl Tree {
    pub fn spawn(command: &mut Command) -> io::Result<(Child, Self)> {
        let child = command.process_group(0).spawn()?;
        let root = child
            .id()
            .ok_or_else(|| io::Error::other("spawned process has no PID"))?
            as i32;
        Ok((child, Self { root, armed: true }))
    }

    /// Spawns a command whose environment was cleared via `Command::env_clear()`.
    pub fn spawn_cleared(command: &mut Command) -> io::Result<(Child, Self)> {
        Self::spawn_cleared_with_policy(command, crate::PythonIoEncodingPolicy::DefaultIfUnset)
    }

    /// Spawns a cleared-environment command with an explicit `PYTHONIOENCODING` policy.
    pub fn spawn_cleared_with_policy(
        command: &mut Command,
        _policy: crate::PythonIoEncodingPolicy,
    ) -> io::Result<(Child, Self)> {
        Self::spawn(command)
    }

    /// Blocking variant for synchronous callers outside a runtime.
    pub fn spawn_std(
        command: &mut std::process::Command,
    ) -> io::Result<(std::process::Child, Self)> {
        use std::os::unix::process::CommandExt;
        let child = command.process_group(0).spawn()?;
        let root = child.id() as i32;
        Ok((child, Self { root, armed: true }))
    }

    /// Blocking variant for commands whose environment was cleared via `Command::env_clear()`.
    pub fn spawn_std_cleared(
        command: &mut std::process::Command,
    ) -> io::Result<(std::process::Child, Self)> {
        Self::spawn_std_cleared_with_policy(command, crate::PythonIoEncodingPolicy::DefaultIfUnset)
    }

    /// Blocking variant for cleared-environment commands with an explicit `PYTHONIOENCODING` policy.
    pub fn spawn_std_cleared_with_policy(
        command: &mut std::process::Command,
        _policy: crate::PythonIoEncodingPolicy,
    ) -> io::Result<(std::process::Child, Self)> {
        Self::spawn_std(command)
    }

    /// Asks the group to stop.
    pub fn interrupt(&self) -> io::Result<()> {
        signal_reaped(self.root, libc::SIGTERM)
    }

    pub fn kill(&self) -> io::Result<()> {
        signal_reaped(self.root, libc::SIGKILL)
    }

    /// Interrupt, a grace period, then kill.
    pub async fn terminate(&self, child: &mut Child) -> io::Result<()> {
        self.interrupt()?;
        tokio::time::sleep(crate::TERMINATE_GRACE).await;
        // Reap a terminated root before signaling again; zombie-only groups may reject signals.
        child.try_wait()?;
        self.kill()
    }

    /// Call once the root has been reaped and the group must outlive this handle.
    pub fn disarm(&mut self) -> io::Result<()> {
        self.armed = false;
        Ok(())
    }
}

impl Drop for Tree {
    fn drop(&mut self) {
        if self.armed {
            let _ = signal_group(self.root, libc::SIGKILL);
        }
    }
}

/// Disables terminal input echo while alive, restoring the previous termios flags on drop.
pub struct StdinEchoGuard {
    fd: libc::c_int,
    original: libc::termios,
}

impl StdinEchoGuard {
    /// Suppresses echo when stdin is a TTY.
    ///
    /// Returns `Ok(None)` when stdin is not a TTY, `Ok(Some(guard))` when echo was disabled,
    /// and `Err(err)` when stdin is a TTY but disabling echo failed.
    pub fn suppress() -> io::Result<Option<Self>> {
        Self::suppress_fd(libc::STDIN_FILENO)
    }

    pub fn suppress_fd(fd: libc::c_int) -> io::Result<Option<Self>> {
        // SAFETY: `isatty` has no memory-safety preconditions on an integer file descriptor.
        if unsafe { libc::isatty(fd) } != 1 {
            return Ok(None);
        }
        let mut original = std::mem::MaybeUninit::<libc::termios>::zeroed();
        // SAFETY: `original` points to writable storage for `libc::termios`.
        if unsafe { libc::tcgetattr(fd, original.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `tcgetattr` succeeded and initialized `original`.
        let original = unsafe { original.assume_init() };
        let mut updated = original;
        updated.c_lflag &= !libc::ECHO;
        // SAFETY: `updated` is a valid initialized `libc::termios`.
        if unsafe { libc::tcsetattr(fd, libc::TCSANOW, &updated) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Some(Self { fd, original }))
    }
}

impl Drop for StdinEchoGuard {
    fn drop(&mut self) {
        // SAFETY: Restoring the previously saved `termios` on the same file descriptor.
        let _ = unsafe { libc::tcsetattr(self.fd, libc::TCSANOW, &self.original) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    #[allow(clippy::unwrap_used)]
    fn stdin_echo_guard_disables_and_restores_pty_echo() {
        use std::ffi::CStr;
        use std::io::{Read, Write};
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

        let master_fd = unsafe { libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY) };
        assert!(master_fd >= 0, "posix_openpt failed");
        let master = unsafe { OwnedFd::from_raw_fd(master_fd) };
        assert_eq!(unsafe { libc::grantpt(master.as_raw_fd()) }, 0);
        assert_eq!(unsafe { libc::unlockpt(master.as_raw_fd()) }, 0);
        let name_ptr = unsafe { libc::ptsname(master.as_raw_fd()) };
        assert!(!name_ptr.is_null());
        let slave_path = unsafe { CStr::from_ptr(name_ptr) }.to_owned();
        let slave_fd = unsafe { libc::open(slave_path.as_ptr(), libc::O_RDWR | libc::O_NOCTTY) };
        assert!(slave_fd >= 0, "open slave pty failed");
        let slave = unsafe { OwnedFd::from_raw_fd(slave_fd) };

        let echo_enabled = |fd: libc::c_int| -> bool {
            let mut term = std::mem::MaybeUninit::<libc::termios>::zeroed();
            assert_eq!(unsafe { libc::tcgetattr(fd, term.as_mut_ptr()) }, 0);
            let term = unsafe { term.assume_init() };
            (term.c_lflag & libc::ECHO) != 0
        };

        assert!(echo_enabled(slave.as_raw_fd()));
        {
            let _guard = StdinEchoGuard::suppress_fd(slave.as_raw_fd())
                .unwrap()
                .unwrap();
            assert!(!echo_enabled(slave.as_raw_fd()));

            let mut master_file = std::fs::File::from(master.try_clone().unwrap());
            let mut slave_file = std::fs::File::from(slave.try_clone().unwrap());
            master_file
                .write_all(b"http://127.0.0.1:1234/cb?code=SECRET_PTY_CODE\n")
                .unwrap();
            master_file.flush().unwrap();

            let mut line = [0u8; 64];
            let n = slave_file.read(&mut line).unwrap();
            assert!(
                std::str::from_utf8(&line[..n])
                    .unwrap()
                    .contains("SECRET_PTY_CODE")
            );

            // Set non-blocking on master to confirm nothing was echoed back.
            let flags = unsafe { libc::fcntl(master.as_raw_fd(), libc::F_GETFL) };
            assert_eq!(
                unsafe { libc::fcntl(master.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) },
                0
            );
            let mut echoed = [0u8; 64];
            match master_file.read(&mut echoed) {
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => {}
                Ok(count) => {
                    let text = String::from_utf8_lossy(&echoed[..count]);
                    assert!(!text.contains("SECRET_PTY_CODE"), "echoed secret: {text:?}");
                }
                Err(err) => panic!("unexpected read error: {err}"),
            }
        }
        assert!(echo_enabled(slave.as_raw_fd()));

        // Non-TTY file descriptor returns Ok(None) rather than Err.
        let pipe = tempfile::tempfile().unwrap();
        assert!(
            StdinEchoGuard::suppress_fd(pipe.as_raw_fd())
                .unwrap()
                .is_none()
        );
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn shell_resolution_prefers_bin_bash_then_executable_bash_on_path_then_sh() {
        let directory = tempfile::tempdir().unwrap();
        let bin_bash = directory.path().join("bin-bash");
        let first = directory.path().join("first");
        let second = directory.path().join("second");
        std::fs::create_dir(&first).unwrap();
        std::fs::create_dir(&second).unwrap();
        let path = std::env::join_paths([&first, &second]).unwrap();
        assert_eq!(resolve_shell_from(&bin_bash, Some(&path)), Path::new("sh"));
        assert_eq!(resolve_shell_from(&bin_bash, None), Path::new("sh"));
        for location in [&first, &second] {
            std::fs::write(location.join("bash"), "#!/bin/sh\n").unwrap();
        }
        std::fs::set_permissions(first.join("bash"), std::fs::Permissions::from_mode(0o600))
            .unwrap();
        std::fs::set_permissions(second.join("bash"), std::fs::Permissions::from_mode(0o700))
            .unwrap();
        assert_eq!(
            resolve_shell_from(&bin_bash, Some(&path)),
            second.join("bash")
        );
        std::fs::set_permissions(first.join("bash"), std::fs::Permissions::from_mode(0o700))
            .unwrap();
        assert_eq!(
            resolve_shell_from(&bin_bash, Some(&path)),
            first.join("bash")
        );
        std::fs::write(&bin_bash, "").unwrap();
        assert_eq!(resolve_shell_from(&bin_bash, Some(&path)), bin_bash);
    }
}
