use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::io;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::sys;

pub const PYTHONIOENCODING_ENV: &str = "PYTHONIOENCODING";
pub const DEFAULT_PYTHONIOENCODING: &str = "utf-8:surrogateescape";

fn is_python_io_encoding_key(key: &OsStr) -> bool {
    key.to_str()
        .is_some_and(|name| name.eq_ignore_ascii_case(PYTHONIOENCODING_ENV))
}

/// Returns `true` when `PYTHONIOENCODING` is neither present in `inherited` nor explicitly
/// configured or removed in `overrides` (ASCII case-insensitive).
pub fn should_default_python_io_encoding<'a, 'b>(
    inherited: impl IntoIterator<Item = &'a OsStr>,
    overrides: impl IntoIterator<Item = (&'b OsStr, Option<&'b OsStr>)>,
) -> bool {
    if overrides
        .into_iter()
        .any(|(key, _)| is_python_io_encoding_key(key))
    {
        return false;
    }
    !inherited.into_iter().any(is_python_io_encoding_key)
}

/// Applies the Windows default `PYTHONIOENCODING=utf-8:surrogateescape` to `command` when
/// neither `inherited` nor `command`'s explicit environment overrides configure or remove it.
pub fn apply_windows_python_io_encoding_default<'a>(
    command: &mut std::process::Command,
    inherited: impl IntoIterator<Item = &'a OsStr>,
) {
    if should_default_python_io_encoding(inherited, command.get_envs()) {
        command.env(PYTHONIOENCODING_ENV, DEFAULT_PYTHONIOENCODING);
    }
}

/// Controls whether a command whose inherited environment was cleared via `Command::env_clear()`
/// receives the Windows default `PYTHONIOENCODING`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PythonIoEncodingPolicy {
    /// Inject `PYTHONIOENCODING=utf-8:surrogateescape` when not set on the command.
    #[default]
    DefaultIfUnset,
    /// Caller explicitly removed `PYTHONIOENCODING` after `env_clear()`; keep it unset.
    ExplicitlyRemoved,
}

/// Applies the Windows default `PYTHONIOENCODING` to a cleared-environment command while honoring
/// an explicit post-clear `env_remove("PYTHONIOENCODING")` policy.
pub fn apply_windows_python_io_encoding_default_cleared(
    command: &mut std::process::Command,
    policy: PythonIoEncodingPolicy,
) {
    if policy == PythonIoEncodingPolicy::ExplicitlyRemoved {
        let keys: Vec<std::ffi::OsString> = command
            .get_envs()
            .filter(|&(k, _)| is_python_io_encoding_key(k))
            .map(|(k, _)| k.to_os_string())
            .collect();
        for key in keys {
            command.env_remove(key);
        }
        return;
    }
    apply_windows_python_io_encoding_default(command, std::iter::empty());
}

/// Returns `true` when a Windows named-pipe path from `FileNameInfo` identifies an MSYS/Git Bash
/// or Cygwin PTY (such as `\msys-<id>-pty0-from-master` or `\cygwin-<id>-pty0-from-master`),
/// whose terminal echo cannot be suppressed via Win32 console APIs.
pub fn is_msys_or_cygwin_pty_pipe_name(pipe_name: &str) -> bool {
    let lower = pipe_name.to_ascii_lowercase();
    (lower.contains("msys-") || lower.contains("cygwin-")) && lower.contains("-pty")
}

/// Fallback check when querying a Windows pipe's kernel name fails: returns `true` when the
/// environment indicates an MSYS/Git Bash/Cygwin session.
pub fn is_msys_or_cygwin_pty_env(lookup: impl Fn(&str) -> Option<String>) -> bool {
    ["MSYSTEM", "CYGWIN"]
        .into_iter()
        .any(|key| lookup(key).is_some_and(|val| !val.trim().is_empty()))
}

/// Wrapper around `std::process::Command` with `env_clear()` that preserves explicit
/// `env_remove("PYTHONIOENCODING")` intent across Rust's cleared-environment representation.
pub struct ClearedCommand {
    inner: std::process::Command,
    policy: PythonIoEncodingPolicy,
}

impl ClearedCommand {
    pub fn new(program: impl AsRef<OsStr>) -> Self {
        let mut inner = std::process::Command::new(program);
        inner.env_clear();
        Self {
            inner,
            policy: PythonIoEncodingPolicy::DefaultIfUnset,
        }
    }

    pub fn arg(&mut self, arg: impl AsRef<OsStr>) -> &mut Self {
        self.inner.arg(arg);
        self
    }

    pub fn args<I, S>(&mut self, args: I) -> &mut Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.inner.args(args);
        self
    }

    pub fn env(&mut self, key: impl AsRef<OsStr>, val: impl AsRef<OsStr>) -> &mut Self {
        if is_python_io_encoding_key(key.as_ref()) {
            self.policy = PythonIoEncodingPolicy::DefaultIfUnset;
        }
        self.inner.env(key, val);
        self
    }

    pub fn env_remove(&mut self, key: impl AsRef<OsStr>) -> &mut Self {
        if is_python_io_encoding_key(key.as_ref()) {
            self.policy = PythonIoEncodingPolicy::ExplicitlyRemoved;
            let matching: Vec<std::ffi::OsString> = self
                .inner
                .get_envs()
                .filter(|&(k, _)| is_python_io_encoding_key(k))
                .map(|(k, _)| k.to_os_string())
                .collect();
            for existing in matching {
                self.inner.env_remove(existing);
            }
        } else {
            self.inner.env_remove(key);
        }
        self
    }

    pub fn policy(&self) -> PythonIoEncodingPolicy {
        self.policy
    }

    pub fn apply_windows_python_io_encoding_default(&mut self) -> &mut Self {
        apply_windows_python_io_encoding_default_cleared(&mut self.inner, self.policy);
        self
    }

    pub fn as_command(&self) -> &std::process::Command {
        &self.inner
    }

    pub fn as_command_mut(&mut self) -> &mut std::process::Command {
        &mut self.inner
    }

    pub fn into_command(self) -> std::process::Command {
        self.inner
    }
}

#[cfg(windows)]
pub const WINDOWS_CP_UTF8: u32 = crate::sys::CP_UTF8;

#[cfg(windows)]
pub fn windows_ansi_code_page() -> u32 {
    crate::sys::ansi_code_page()
}

/// Returns `None` when the active Windows ANSI code page is UTF-8 (`65001`), zero, or conversion fails.
#[cfg(windows)]
pub fn decode_windows_ansi(bytes: &[u8]) -> Option<String> {
    crate::sys::decode_ansi(bytes)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason {
    Exited,
    Cancelled,
    TimedOut,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProcessResult {
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
    pub reason: StopReason,
}

// The idle grace preserves active output without waiting forever for inherited stdio.
const POST_EXIT_IDLE: Duration = Duration::from_millis(100);

async fn drain_output(
    reader: &mut (impl AsyncRead + Unpin),
    on_data: &mut (impl FnMut(&[u8]) -> io::Result<()> + Send),
) -> io::Result<()> {
    let mut buffer = [0; 8192];
    loop {
        tokio::select! {
            biased;
            // A delayed executor may see both ready data and an expired timer.
            // Buffered output must win; only a pending read counts as idle.
            result = reader.read(&mut buffer) => {
                let length = result?;
                if length == 0 { return Ok(()); }
                on_data(&buffer[..length])?;
            }
            _ = tokio::time::sleep(POST_EXIT_IDLE) => return Ok(()),
        }
    }
}

/// Stream merged stdout/stderr in kernel write order. The callback must not block.
/// After shell exit, drain until EOF or 100 ms idle, resetting on each read.
/// Buffered output takes precedence over idle expiry; later descendant output is not guaranteed.
/// Cancellation and the command timeout remain active during the drain.
/// `on_spawn` runs once the process exists, before any output.
#[allow(clippy::too_many_arguments)]
pub async fn execute_with_env(
    shell: &Path,
    command_text: &str,
    cwd: &Path,
    env: &BTreeMap<String, String>,
    timeout: Option<Duration>,
    cancel: CancellationToken,
    on_spawn: impl FnOnce() + Send,
    mut on_data: impl FnMut(&[u8]) -> io::Result<()> + Send,
) -> io::Result<ProcessResult> {
    if cancel.is_cancelled() {
        return Ok(ProcessResult {
            exit_code: None,
            signal: None,
            reason: StopReason::Cancelled,
        });
    }
    let (mut reader, writer) = sys::output_pipe().await?;
    let mut command = Command::new(shell);
    command
        .arg("-c")
        .arg(command_text)
        .current_dir(cwd)
        .envs(env)
        .stdin(Stdio::null())
        .stdout(Stdio::from(writer.try_clone()?))
        .stderr(Stdio::from(writer));
    let (mut child, mut tree) = sys::Tree::spawn(&mut command)?;
    on_spawn();
    // Release the parent's copies of the write end so EOF follows the last writer.
    drop(command);
    let deadline = timeout.map(|duration| Instant::now() + duration);
    let timer = async {
        match deadline {
            Some(at) => tokio::time::sleep_until(at).await,
            None => std::future::pending().await,
        }
    };
    tokio::pin!(timer);
    let mut buffer = [0; 8192];
    let mut eof = false;
    let mut reason = StopReason::Exited;
    let status = loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => { reason = StopReason::Cancelled; break None; }
            _ = &mut timer => { reason = StopReason::TimedOut; break None; }
            status = child.wait() => { break Some(status?); }
            result = reader.read(&mut buffer), if !eof => {
                let length = result?;
                if length == 0 { eof = true; } else { on_data(&buffer[..length])?; }
            }
        }
    };
    let status = match status {
        Some(status) => status,
        None => {
            tree.terminate(&mut child).await?;
            child.wait().await?
        }
    };
    if !eof {
        let drain = drain_output(&mut reader, &mut on_data);
        tokio::pin!(drain);
        loop {
            tokio::select! {
                biased;
                _ = cancel.cancelled(), if reason == StopReason::Exited => {
                    reason = StopReason::Cancelled;
                    tree.terminate(&mut child).await?;
                }
                _ = &mut timer, if reason == StopReason::Exited => {
                    reason = StopReason::TimedOut;
                    tree.terminate(&mut child).await?;
                }
                result = &mut drain => { result?; break; }
            }
        }
    }
    tree.disarm()?;
    let signal = sys::signal(&status);
    Ok(ProcessResult {
        exit_code: if signal.is_some() {
            None
        } else {
            status.code()
        },
        signal,
        reason,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::Future;
    use std::task::{Context, Waker};
    use tokio::io::AsyncWriteExt;

    #[tokio::test(start_paused = true)]
    async fn post_exit_output_is_drained_until_idle() {
        let (mut reader, mut writer) = tokio::io::duplex(4096);
        let mut output = Vec::new();
        let mut context = Context::from_waker(Waker::noop());
        {
            let mut on_data = |bytes: &[u8]| {
                output.extend_from_slice(bytes);
                Ok(())
            };
            let drain = drain_output(&mut reader, &mut on_data);
            tokio::pin!(drain);
            assert!(drain.as_mut().poll(&mut context).is_pending());
            for _ in 0..12 {
                // Virtual time covers 20 ms gaps over more than one idle window.
                tokio::time::advance(Duration::from_millis(20)).await;
                writer.write_all(b"chunk").await.unwrap();
                assert!(drain.as_mut().poll(&mut context).is_pending());
            }
            tokio::time::advance(Duration::from_millis(99)).await;
            assert!(drain.as_mut().poll(&mut context).is_pending());
            tokio::time::advance(Duration::from_millis(2)).await;
            assert!(matches!(
                drain.as_mut().poll(&mut context),
                std::task::Poll::Ready(Ok(()))
            ));
        }
        assert_eq!(output, b"chunk".repeat(12));
        // The writer is still open: completion was idle expiry, not EOF.
        drop(writer);
    }

    #[tokio::test(start_paused = true)]
    async fn post_exit_buffered_output_wins_over_expired_idle_timer() {
        let (mut reader, mut writer) = tokio::io::duplex(4096);
        let mut output = Vec::new();
        let mut context = Context::from_waker(Waker::noop());
        {
            let mut on_data = |bytes: &[u8]| {
                output.extend_from_slice(bytes);
                Ok(())
            };
            let drain = drain_output(&mut reader, &mut on_data);
            tokio::pin!(drain);
            assert!(drain.as_mut().poll(&mut context).is_pending());
            writer.write_all(b"buffered").await.unwrap();
            // Simulate the executor being descheduled until both branches are ready.
            tokio::time::advance(POST_EXIT_IDLE + Duration::from_millis(1)).await;
            assert!(drain.as_mut().poll(&mut context).is_pending());
            drop(writer);
            assert!(matches!(
                drain.as_mut().poll(&mut context),
                std::task::Poll::Ready(Ok(()))
            ));
        }
        assert_eq!(output, b"buffered");
    }
}
