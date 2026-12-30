//! Shell execution with process-tree cancellation: process groups on Unix, job objects on Windows.

mod execute;
mod git_bash;
#[cfg(unix)]
#[path = "unix.rs"]
mod sys;
#[cfg(windows)]
#[path = "windows.rs"]
mod sys;

use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// Grace period `Tree::terminate` waits between `SIGTERM` and `SIGKILL` on Unix; Windows
/// terminates immediately.
pub const TERMINATE_GRACE: Duration = Duration::from_millis(250);

/// Protected DACL for Windows child stdio pipes: grants full access only to SYSTEM (`SY`),
/// Built-in Administrators (`BA`), and the pipe owner (`OW`), excluding Everyone/Anonymous.
pub const WINDOWS_OUTPUT_PIPE_SDDL: &str = "D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GA;;;OW)";

/// Encodes an SDDL string as NUL-terminated UTF-16 for Win32 APIs, rejecting interior NULs.
pub fn encode_windows_sddl_wide(sddl: &str) -> io::Result<Vec<u16>> {
    if sddl.contains('\0') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "SDDL string contains interior NUL",
        ));
    }
    Ok(sddl.encode_utf16().chain(std::iter::once(0)).collect())
}

/// Formats a Windows named-pipe path with PID, sequence counter, and a 128-bit lowercase hex suffix.
pub fn format_windows_output_pipe_name(pid: u32, seq: u64, random: u128) -> String {
    format!(r"\\.\pipe\tiechui-exec-{pid}-{seq}-{random:032x}")
}

/// Generates a unique Windows named-pipe path for a child's merged stdio stream.
pub fn next_windows_output_pipe_name() -> io::Result<String> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let seq = NEXT.fetch_add(1, Ordering::Relaxed);
    let random = random_pipe_token()?;
    Ok(format_windows_output_pipe_name(
        std::process::id(),
        seq,
        random,
    ))
}

#[cfg(unix)]
fn random_pipe_token() -> io::Result<u128> {
    use std::io::Read;
    let mut bytes = [0u8; 16];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(u128::from_ne_bytes(bytes))
}

#[cfg(windows)]
fn random_pipe_token() -> io::Result<u128> {
    use windows_sys::Win32::Security::Cryptography::{
        BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom,
    };
    let mut bytes = [0u8; 16];
    // SAFETY: `bytes` is valid for 16 writable bytes and the system RNG needs no algorithm handle.
    let status = unsafe {
        BCryptGenRandom(
            std::ptr::null_mut(),
            bytes.as_mut_ptr(),
            bytes.len() as u32,
            BCRYPT_USE_SYSTEM_PREFERRED_RNG,
        )
    };
    if status < 0 {
        return Err(io::Error::other(format!(
            "BCryptGenRandom failed: {status:#x}"
        )));
    }
    Ok(u128::from_ne_bytes(bytes))
}

pub use execute::*;
pub use git_bash::{
    GIT_BASH_ENV, find_env_case_insensitive, is_wsl_launcher, resolve_git_bash,
    resolve_git_bash_with_env, split_search_paths, split_windows_path_str,
};
#[cfg(windows)]
pub use sys::signal as bash_signal;
pub use sys::{StdinEchoGuard, Tree, resolve_shell};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_output_pipe_names_include_unique_random_hex_suffix() {
        let prefix = format!(r"\\.\pipe\tiechui-exec-{}-", std::process::id());
        let first = next_windows_output_pipe_name().unwrap();
        let second = next_windows_output_pipe_name().unwrap();

        let (seq_a, rand_a) = first
            .strip_prefix(&prefix)
            .and_then(|rest| rest.split_once('-'))
            .unwrap_or_else(|| panic!("expected '<pid>-<seq>-<random>' suffix, got {first:?}"));
        let (seq_b, rand_b) = second
            .strip_prefix(&prefix)
            .and_then(|rest| rest.split_once('-'))
            .unwrap_or_else(|| panic!("expected '<pid>-<seq>-<random>' suffix, got {second:?}"));

        let seq_a: u64 = seq_a.parse().unwrap();
        let seq_b: u64 = seq_b.parse().unwrap();
        assert!(
            seq_b > seq_a,
            "expected increasing sequence: {seq_a} -> {seq_b}"
        );
        for suffix in [rand_a, rand_b] {
            assert_eq!(suffix.len(), 32, "expected 32 hex chars, got {suffix:?}");
            assert!(
                suffix
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
                "expected lowercase hex suffix, got {suffix:?}"
            );
        }
        assert_ne!(rand_a, rand_b);
    }

    #[test]
    fn format_windows_output_pipe_name_formats_pid_seq_and_padded_hex_suffix() {
        assert_eq!(
            format_windows_output_pipe_name(4242, 7, 0x0123_4567_89ab_cdef_fedc_ba98_7654_3210),
            r"\\.\pipe\tiechui-exec-4242-7-0123456789abcdeffedcba9876543210"
        );
        assert_eq!(
            format_windows_output_pipe_name(1, 0, 0xab),
            r"\\.\pipe\tiechui-exec-1-0-000000000000000000000000000000ab"
        );
    }

    #[test]
    fn windows_output_pipe_sddl_restricts_access_to_system_admins_and_owner() {
        assert_eq!(
            WINDOWS_OUTPUT_PIPE_SDDL,
            "D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GA;;;OW)"
        );
        for forbidden in [";;;WD)", ";;;AN)", ";;;AU)", ";;;BU)"] {
            assert!(
                !WINDOWS_OUTPUT_PIPE_SDDL.contains(forbidden),
                "SDDL must not grant access to {forbidden}"
            );
        }
    }

    #[test]
    fn encode_windows_sddl_wide_encodes_nul_terminated_utf16_and_rejects_interior_nul() {
        let wide = encode_windows_sddl_wide(WINDOWS_OUTPUT_PIPE_SDDL).unwrap();
        assert_eq!(wide.last().copied(), Some(0));
        assert!(!wide[..wide.len() - 1].contains(&0));
        assert_eq!(
            String::from_utf16(&wide[..wide.len() - 1]).unwrap(),
            WINDOWS_OUTPUT_PIPE_SDDL
        );

        let err = encode_windows_sddl_wide("D:P(A;;GA;;;SY)\0(A;;GA;;;WD)").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }
}
