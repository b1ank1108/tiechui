#![allow(dead_code)]

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use tokio::process::Command;

#[path = "../../support/env.rs"]
mod env;

pub mod fake_runtime;

#[cfg(unix)]
fn ensure_warm_shared_gh() -> PathBuf {
    const LAUNCHER: &str = concat!(
        "#!/bin/sh\n",
        "set -eu\n",
        "if [ \"${TC_GH_WARMUP:-}\" = \"1\" ]; then\n",
        "  exit 0\n",
        "fi\n",
        "printf '%s\\n' \"$*\" >> \"$HOME/gh-queries\"\n",
        ". \"$HOME/gh-body.sh\"\n",
    );

    let shared_dir = Path::new(env!("CARGO_BIN_EXE_chui"))
        .parent()
        .unwrap()
        .join("e2e-shims");
    let shared_gh = shared_dir.join("gh");
    let marker = shared_dir.join(".gh.warm");
    let ready = || {
        std::fs::read(&marker).ok().as_deref() == Some(LAUNCHER.as_bytes())
            && std::fs::read(&shared_gh).ok().as_deref() == Some(LAUNCHER.as_bytes())
    };
    if ready() {
        return shared_gh;
    }
    std::fs::create_dir_all(&shared_dir).unwrap();
    let lock_path = shared_dir.join("gh.lock");
    let lock_file = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)
        .unwrap();
    lock_file.lock().unwrap();
    if !ready() {
        let _ = std::fs::remove_file(&marker);
        tiechui_config::private::write_atomic_with_mode(
            &shared_gh,
            Some(0o700),
            LAUNCHER.as_bytes(),
        )
        .unwrap();
        let warm = std::process::Command::new(&shared_gh)
            .env("TC_GH_WARMUP", "1")
            .output()
            .unwrap();
        assert!(warm.status.success(), "shared gh warmup failed: {warm:?}");
        tiechui_config::private::write_atomic(&marker, LAUNCHER.as_bytes()).unwrap();
    }
    shared_gh
}

#[cfg(unix)]
pub fn github_path(root: &Path, body: &str) -> String {
    let bin = root.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::write(root.join("gh-body.sh"), format!("{body}\n")).unwrap();
    let gh = bin.join("gh");
    let _ = std::fs::remove_file(&gh);
    std::os::unix::fs::symlink(ensure_warm_shared_gh(), &gh).unwrap();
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
