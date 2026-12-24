#![allow(clippy::unwrap_used)]

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tiechui_workspace::{PathRelocator, relocate_rewind_manifests, relocate_worktree_registry};

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

#[cfg(unix)]
fn get_mode(path: &Path) -> u32 {
    fs::symlink_metadata(path).unwrap().permissions().mode() & 0o7777
}

#[test]
fn relocate_path_matcher_rejects_root_nested_and_handles_same_dir_noop() {
    let temp = tempfile::tempdir().unwrap();
    let old = temp.path().join("old");
    let new = temp.path().join("new");
    let nested = old.join("nested");
    fs::create_dir_all(&nested).unwrap();
    fs::create_dir_all(&new).unwrap();

    let same = PathRelocator::new(&old, &old).unwrap();
    assert!(same.is_noop());
    assert_eq!(same.rewrite_str(&format!("{}/bots/a", old.display())), None);

    assert!(PathRelocator::new(&old, &nested).is_err());

    let fs_root = if cfg!(windows) {
        PathBuf::from(r"C:\")
    } else {
        PathBuf::from("/")
    };
    assert!(PathRelocator::new(&fs_root, &new).is_err());

    assert!(PathRelocator::new(&old, &temp.path().join("missing")).is_err());
}

#[test]
fn relocate_worktree_registry_rewrites_atomically_and_is_idempotent() {
    let temp = tempfile::tempdir().unwrap();
    let old = temp.path().join("old-home");
    let new = temp.path().join("new-home");
    fs::create_dir_all(&old).unwrap();
    fs::create_dir_all(new.join("worktrees")).unwrap();
    let canon_old = fs::canonicalize(&old).unwrap();
    let canon_new = fs::canonicalize(&new).unwrap();

    let reg_path = new.join("worktrees/registry.json");
    let data = json!({
        "version": 1,
        "worktrees": [
            {
                "name": "wt-legacy",
                "path": format!("{}/worktrees/p/wt-legacy", canon_old.display()),
                "project_root": "/ext/project",
                "branch": "tiechui/wt-legacy",
                "base_branch": "main",
                "created_at": 1,
                "post_create": { "status": "none" },
                "owner_bot_id": "bot-1"
            },
            {
                "name": "wt-bot",
                "path": format!("{}/bots/a/.tiechui/worktrees/wt-bot", old.display()),
                "project_root": format!("{}/bots/a", old.display()),
                "branch": "tiechui/wt-bot",
                "base_branch": "main",
                "created_at": 2,
                "post_create": { "status": "none" }
            },
            {
                "name": "wt-sibling",
                "path": format!("{}2/worktrees/p/wt-sibling", canon_old.display()),
                "project_root": format!("{}2/repo", canon_old.display()),
                "branch": "tiechui/wt-sibling",
                "base_branch": "main",
                "created_at": 3,
                "post_create": { "status": "none" }
            }
        ]
    });
    fs::write(&reg_path, serde_json::to_vec_pretty(&data).unwrap()).unwrap();
    #[cfg(unix)]
    set_mode(&reg_path, 0o600);

    let relocator = PathRelocator::new(&old, &new).unwrap();
    let stats = relocate_worktree_registry(&new, &relocator).unwrap();
    assert_eq!(stats.files_rewritten, 1);
    assert_eq!(stats.paths_rewritten, 3);

    #[cfg(unix)]
    assert_eq!(get_mode(&reg_path), 0o600);
    let parsed: Value = serde_json::from_slice(&fs::read(&reg_path).unwrap()).unwrap();
    assert_eq!(
        parsed["worktrees"][0]["path"].as_str().unwrap(),
        canon_new
            .join("worktrees")
            .join("p")
            .join("wt-legacy")
            .display()
            .to_string()
    );
    assert_eq!(parsed["worktrees"][0]["owner_bot_id"], "bot-1");
    assert_eq!(
        parsed["worktrees"][1]["project_root"].as_str().unwrap(),
        relocator
            .target_home()
            .join("bots")
            .join("a")
            .display()
            .to_string()
    );
    assert_eq!(
        parsed["worktrees"][2]["path"].as_str().unwrap(),
        format!("{}2/worktrees/p/wt-sibling", canon_old.display())
    );

    let before_second = fs::read(&reg_path).unwrap();
    let stats2 = relocate_worktree_registry(&new, &relocator).unwrap();
    assert_eq!(stats2.files_rewritten, 0);
    assert_eq!(stats2.paths_rewritten, 0);
    assert_eq!(fs::read(&reg_path).unwrap(), before_second);
}

#[test]
fn relocate_rewind_manifests_updates_root_and_moves_hash_dirs() {
    let temp = tempfile::tempdir().unwrap();
    let old = temp.path().join("old");
    let new = temp.path().join("new");
    fs::create_dir_all(old.join("bots/b1")).unwrap();
    fs::create_dir_all(new.join("bots/b1")).unwrap();
    let canon_old_bot = fs::canonicalize(old.join("bots/b1")).unwrap();
    let canon_new_bot = fs::canonicalize(new.join("bots/b1")).unwrap();

    let hash24 = |s: &str| format!("{:x}", Sha256::digest(s.as_bytes()))[..24].to_owned();
    let old_ws_hash = hash24(canon_old_bot.to_str().unwrap());
    let new_ws_hash = hash24(canon_new_bot.to_str().unwrap());

    let old_ws_dir = new.join("state/rewind").join(&old_ws_hash);
    let sess_dir = old_ws_dir.join("sess-hash-1");
    fs::create_dir_all(&sess_dir).unwrap();
    #[cfg(unix)]
    {
        set_mode(&old_ws_dir, 0o700);
        set_mode(&sess_dir, 0o700);
    }
    fs::write(old_ws_dir.join("writer.lock"), b"").unwrap();
    let manifest_path = sess_dir.join("manifest.json");
    fs::write(
        &manifest_path,
        serde_json::to_vec(&json!({
            "version": 2,
            "root": canon_old_bot.to_str().unwrap(),
            "checkpoints": {},
            "head": {}
        }))
        .unwrap(),
    )
    .unwrap();
    #[cfg(unix)]
    set_mode(&manifest_path, 0o600);

    let ext_ws_dir = new.join("state/rewind/ext-ws/ext-sess");
    fs::create_dir_all(&ext_ws_dir).unwrap();
    let ext_manifest = ext_ws_dir.join("manifest.json");
    let ext_bytes = serde_json::to_vec(&json!({
        "version": 2,
        "root": "/external/repo",
        "checkpoints": {},
        "head": {}
    }))
    .unwrap();
    fs::write(&ext_manifest, &ext_bytes).unwrap();

    let relocator = PathRelocator::new(&old, &new).unwrap();
    let report = relocate_rewind_manifests(&new, &relocator).unwrap();
    assert_eq!(report.files_rewritten, 1);
    assert_eq!(report.paths_rewritten, 1);
    assert_eq!(report.dirs_moved, 1);

    assert!(!old_ws_dir.exists());
    let moved_ws_dir = new.join("state/rewind").join(&new_ws_hash);
    let moved_manifest = moved_ws_dir.join("sess-hash-1/manifest.json");
    assert!(moved_manifest.is_file());
    #[cfg(unix)]
    {
        assert_eq!(get_mode(&moved_ws_dir), 0o700);
        assert_eq!(get_mode(&moved_manifest), 0o600);
    }
    let val: Value = serde_json::from_slice(&fs::read(&moved_manifest).unwrap()).unwrap();
    assert_eq!(
        val["root"].as_str().unwrap(),
        canon_new_bot.to_str().unwrap()
    );
    assert_eq!(fs::read(&ext_manifest).unwrap(), ext_bytes);

    let report2 = relocate_rewind_manifests(&new, &relocator).unwrap();
    assert_eq!(report2.files_rewritten, 0);
    assert_eq!(report2.dirs_moved, 0);
}

#[cfg(unix)]
#[test]
fn relocate_rejects_symlinks_without_following_them() {
    let temp = tempfile::tempdir().unwrap();
    let old = temp.path().join("old");
    let new = temp.path().join("new");
    let outside = temp.path().join("outside.json");
    fs::create_dir_all(&old).unwrap();
    fs::create_dir_all(new.join("worktrees")).unwrap();
    fs::write(&outside, r#"{"version":1,"worktrees":[]}"#).unwrap();
    std::os::unix::fs::symlink(&outside, new.join("worktrees/registry.json")).unwrap();

    let relocator = PathRelocator::new(&old, &new).unwrap();
    assert!(relocate_worktree_registry(&new, &relocator).is_err());
}
