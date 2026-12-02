//! Shell execution with process-tree cancellation: process groups on Unix, job objects on Windows.

mod execute;
mod git_bash;
#[cfg(unix)]
#[path = "unix.rs"]
mod sys;
#[cfg(windows)]
#[path = "windows.rs"]
mod sys;

use std::time::Duration;

/// Grace period `Tree::terminate` waits between `SIGTERM` and `SIGKILL` on Unix; Windows
/// terminates immediately.
pub const TERMINATE_GRACE: Duration = Duration::from_millis(250);

pub use execute::*;
pub use git_bash::{
    GIT_BASH_ENV, find_env_case_insensitive, is_wsl_launcher, resolve_git_bash,
    resolve_git_bash_with_env, split_search_paths, split_windows_path_str,
};
#[cfg(windows)]
pub use sys::signal as bash_signal;
pub use sys::{StdinEchoGuard, Tree, resolve_shell};
