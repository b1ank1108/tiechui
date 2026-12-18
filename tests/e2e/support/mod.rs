#![allow(dead_code)]

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use tokio::process::Command;

#[path = "../../support/env.rs"]
mod env;

pub mod fake_runtime;

#[cfg(unix)]
pub fn github_path(root: &Path, body: &str) -> String {
    use std::os::unix::fs::PermissionsExt;

    let bin = root.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let gh = bin.join("gh");
    std::fs::write(
        &gh,
        format!("#!/bin/sh\nset -eu\nprintf '%s\\n' \"$*\" >> \"$HOME/gh-queries\"\n{body}\n"),
    )
    .unwrap();
    std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o700)).unwrap();
    minimal_search_path(&[&bin]).into_string().unwrap()
}

pub fn minimal_search_path(extra: &[&Path]) -> OsString {
    let mut dirs: Vec<PathBuf> = extra.iter().map(|dir| dir.to_path_buf()).collect();
    #[cfg(unix)]
    {
        dirs.push(PathBuf::from("/usr/bin"));
        dirs.push(PathBuf::from("/bin"));
    }
    #[cfg(windows)]
    {
        if let Some(path) = std::env::var_os("PATH")
            && let Some(git_dir) =
                std::env::split_paths(&path).find(|dir| dir.join("git.exe").is_file())
        {
            dirs.push(git_dir);
        }
        if let Some(sys_root) = std::env::var_os("SYSTEMROOT")
            .or_else(|| std::env::var_os("WINDIR"))
            .filter(|v| !v.is_empty())
        {
            let sys32 = PathBuf::from(sys_root).join("System32");
            if sys32.is_dir() {
                dirs.push(sys32);
            }
        }
    }
    std::env::join_paths(dirs).expect("join minimal search PATH")
}

pub fn command() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_chui"));
    command.env_clear().envs(env::windows_env());
    #[cfg(not(windows))]
    command.env("PATH", "/usr/bin:/bin");
    command
}
