use std::path::{Path, PathBuf};

const FAKE_AGY_MJS: &str =
    include_str!("../../../crates/tiechui-runtime/tests/fixtures/fake-acp-server.mjs");

fn find_node() -> PathBuf {
    let path = std::env::var_os("PATH").expect("PATH is set");
    for dir in std::env::split_paths(&path) {
        let candidate = if cfg!(windows) {
            dir.join("node.exe")
        } else {
            dir.join("node")
        };
        if candidate.is_file() {
            return candidate;
        }
    }
    panic!("node executable not found on PATH");
}

pub fn install_fake_agy(bin_dir: &Path, mjs_path: &Path) {
    std::fs::write(mjs_path, FAKE_AGY_MJS).unwrap();
    let node = find_node();
    #[cfg(unix)]
    let wrapper = {
        use std::os::unix::fs::PermissionsExt;
        let wrapper = bin_dir.join("agy");
        let script = format!(
            "#!/bin/sh\nexec \"{}\" \"{}\" \"$@\"\n",
            node.display(),
            mjs_path.display()
        );
        std::fs::write(&wrapper, script).unwrap();
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
        wrapper
    };
    #[cfg(windows)]
    let wrapper = {
        let wrapper = bin_dir.join("agy.cmd");
        let script = format!(
            "@echo off\r\n\"{}\" \"{}\" %*\r\n",
            node.display(),
            mjs_path.display()
        );
        std::fs::write(&wrapper, script).unwrap();
        wrapper
    };
    let out = std::process::Command::new(&wrapper)
        .arg("--version")
        .env_remove("FAKE_AGY_SCENARIO")
        .env_remove("FAKE_ACP_SCENARIO")
        .env_remove("FAKE_AGY_LOG")
        .env_remove("FAKE_ACP_LOG")
        .output()
        .unwrap();
    assert!(out.status.success(), "warm fake agy failed: {out:?}");
}
