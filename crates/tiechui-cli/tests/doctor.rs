#![allow(clippy::unwrap_used)]
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

use serde_json::json;
use sha2::{Digest, Sha256};

fn doctor(prefix: &Path, profile: &Path) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_chui"))
        .env_clear()
        .args(["doctor", "--prefix"])
        .arg(prefix)
        .arg("--profile")
        .arg(profile)
        .output()
        .unwrap()
}

#[test]
fn doctor_without_prefix_skips_uninstalled_binary_checks() {
    let root = tempfile::tempdir().unwrap();
    let debug = root.path().join("target/debug");
    fs::create_dir_all(&debug).unwrap();
    let binary = debug.join("chui");
    fs::hard_link(env!("CARGO_BIN_EXE_chui"), &binary).unwrap();
    let profile = root.path().join("profile");
    fs::create_dir(&profile).unwrap();
    fs::set_permissions(&profile, fs::Permissions::from_mode(0o700)).unwrap();

    for healthy in [true, false] {
        if !healthy {
            fs::write(profile.join("config.toml"), "schema_version = 999\n").unwrap();
            let providers = profile.join("providers.toml");
            fs::write(
                &providers,
                "[fixture]\nwire = 'anthropic-messages'\napi_key = 'SENTINEL_DO_NOT_PRINT'\n",
            )
            .unwrap();
            fs::set_permissions(providers, fs::Permissions::from_mode(0o644)).unwrap();
        }
        let result = Command::new(&binary)
            .env_clear()
            .current_dir(&debug)
            .args(["doctor", "--profile"])
            .arg(&profile)
            .output()
            .unwrap();
        assert_eq!(result.status.code(), Some(if healthy { 0 } else { 2 }));
        let output = String::from_utf8(result.stdout).unwrap();
        assert_eq!(
            output
                .lines()
                .filter(|line| *line
                    == "INFO not installed by `cargo xtask install`; binary checks skipped")
                .count(),
            1,
            "{output}"
        );
        assert!(!output.contains("ownership.json"), "{output}");
        if healthy {
            assert!(output.contains("Doctor: OK"), "{output}");
            assert!(!output.contains("FAIL"), "{output}");
        } else {
            assert!(output.contains("invalid config schema"), "{output}");
            assert!(
                output.contains("providers.toml: expected permissions 0600"),
                "{output}"
            );
            assert!(!output.contains("SENTINEL"), "{output}");
        }
    }
}

#[test]
fn doctor_with_explicit_prefix_reports_missing_ownership_record() {
    let root = tempfile::tempdir().unwrap();
    let prefix = root.path().join("prefix");
    let profile = root.path().join("profile");
    fs::create_dir(&profile).unwrap();
    fs::set_permissions(&profile, fs::Permissions::from_mode(0o700)).unwrap();

    for existing_prefix in [false, true] {
        if existing_prefix {
            fs::create_dir_all(prefix.join("bin")).unwrap();
            fs::create_dir(prefix.join(".tiechui-install")).unwrap();
        }
        let result = doctor(&prefix, &profile);
        assert_eq!(result.status.code(), Some(2));
        let output = String::from_utf8(result.stdout).unwrap();
        assert!(
            output.contains(&format!(
                "FAIL {}: missing ownership record for prefix {}",
                prefix.join(".tiechui-install/ownership.json").display(),
                prefix.display()
            )),
            "{output}"
        );
        assert!(!output.contains("os error"), "{output}");
        assert!(!output.contains("binary checks skipped"), "{output}");
    }
}

#[test]
fn doctor_reports_broken_install_profile_and_schemas_without_changes() {
    let root = tempfile::tempdir().unwrap();
    let prefix = root.path().join("prefix");
    let profile = root.path().join("profile");
    fs::create_dir_all(prefix.join("bin")).unwrap();
    fs::create_dir(prefix.join(".tiechui-install")).unwrap();
    let hash = format!("{:x}", Sha256::digest(b"binary"));
    let entry = json!({"sha256": hash, "mode": 493});
    fs::write(
        prefix.join(".tiechui-install/ownership.json"),
        serde_json::to_vec(&json!({
            "schema_version": 1, "files": {"chui": entry, "tiechui": entry}
        }))
        .unwrap(),
    )
    .unwrap();
    for name in ["chui", "tiechui"] {
        let path = prefix.join("bin").join(name);
        fs::write(&path, b"binary").unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }
    fs::create_dir(&profile).unwrap();
    fs::set_permissions(&profile, fs::Permissions::from_mode(0o700)).unwrap();
    assert!(doctor(&prefix, &profile).status.success());
    fs::write(prefix.join("bin/chui"), b"tampered").unwrap();
    fs::remove_file(prefix.join("bin/tiechui")).unwrap();
    fs::write(prefix.join(".tiechui-install/journal.json"), b"{}").unwrap();
    fs::set_permissions(&profile, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(profile.join("config.toml"), "schema_version = 999\n").unwrap();
    fs::write(profile.join("providers.toml"), "[fixture]\nmodels = []\n").unwrap();
    fs::write(profile.join("secrets.env"), "SENTINEL_DO_NOT_PRINT").unwrap();
    fs::set_permissions(
        profile.join("secrets.env"),
        fs::Permissions::from_mode(0o644),
    )
    .unwrap();
    fs::create_dir(profile.join("mcp-oauth")).unwrap();
    fs::write(
        profile.join("mcp-oauth/fixture.json"),
        "SENTINEL_DO_NOT_PRINT",
    )
    .unwrap();
    fs::set_permissions(
        profile.join("mcp-oauth/fixture.json"),
        fs::Permissions::from_mode(0o644),
    )
    .unwrap();
    fs::create_dir(profile.join("sessions")).unwrap();
    fs::write(
        profile.join("sessions/bad.jsonl"),
        r#"{"format_version":999,"id":"test","cwd":"/test","created_at":0}"#,
    )
    .unwrap();
    fs::write(profile.join("trust.json"), r#"{"schema_version":999}"#).unwrap();
    let before: Vec<_> = walk(&profile);
    let result = doctor(&prefix, &profile);
    assert!(!result.status.success());
    let output = String::from_utf8(result.stdout).unwrap();
    for expected in [
        "checksum mismatch",
        "tiechui",
        "interrupted install",
        "0700",
        "0600",
        "config schema",
        "providers schema",
        "format_version",
        "trust.json",
        "mcp-oauth",
    ] {
        assert!(output.contains(expected), "missing {expected}: {output}");
    }
    assert!(!output.contains("SENTINEL"));
    assert_eq!(before, walk(&profile));
    assert_eq!(fs::read(prefix.join("bin/chui")).unwrap(), b"tampered");
}

#[test]
fn doctor_accepts_managed_worktree_user_files_and_symlinks_while_checking_worktrees_boundary() {
    use std::os::unix::fs::symlink;

    let root = tempfile::tempdir().unwrap();
    let debug = root.path().join("target/debug");
    fs::create_dir_all(&debug).unwrap();
    let binary = debug.join("chui");
    fs::hard_link(env!("CARGO_BIN_EXE_chui"), &binary).unwrap();

    let shared_env = root.path().join("shared.env");
    fs::write(&shared_env, "APP_ENV=dev\n").unwrap();

    let profile = root.path().join("profile");
    let worktrees = profile.join("worktrees");
    let bucket = worktrees.join("demo-repo-1234abcd");
    let wt = bucket.join("20261116-ef012345");
    fs::create_dir_all(&wt).unwrap();
    for dir in [&profile, &worktrees, &bucket, &wt] {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).unwrap();
    }

    let registry = worktrees.join("registry.json");
    fs::write(
        &registry,
        serde_json::to_vec_pretty(&json!({
            "version": 1,
            "worktrees": [{
                "name": "20261116-ef012345",
                "path": wt.display().to_string(),
                "project_root": root.path().join("demo-repo").display().to_string(),
                "branch": "tiechui/20261116-ef012345",
                "base_branch": "main",
                "created_at": 1
            }]
        }))
        .unwrap(),
    )
    .unwrap();
    fs::set_permissions(&registry, fs::Permissions::from_mode(0o600)).unwrap();

    let node_bin = wt.join("node_modules/.bin");
    fs::create_dir_all(&node_bin).unwrap();
    fs::set_permissions(wt.join("node_modules"), fs::Permissions::from_mode(0o755)).unwrap();
    fs::set_permissions(&node_bin, fs::Permissions::from_mode(0o755)).unwrap();
    symlink(&shared_env, wt.join(".env")).unwrap();

    let healthy = Command::new(&binary)
        .env_clear()
        .current_dir(&debug)
        .args(["doctor", "--profile"])
        .arg(&profile)
        .output()
        .unwrap();
    let healthy_out = String::from_utf8(healthy.stdout).unwrap();
    assert_eq!(healthy.status.code(), Some(0), "{healthy_out}");
    assert!(healthy_out.contains("Doctor: OK"), "{healthy_out}");

    fs::set_permissions(&worktrees, fs::Permissions::from_mode(0o755)).unwrap();
    fs::set_permissions(&registry, fs::Permissions::from_mode(0o644)).unwrap();
    let broken = Command::new(&binary)
        .env_clear()
        .current_dir(&debug)
        .args(["doctor", "--profile"])
        .arg(&profile)
        .output()
        .unwrap();
    let broken_out = String::from_utf8(broken.stdout).unwrap();
    assert_eq!(broken.status.code(), Some(2), "{broken_out}");
    assert!(
        broken_out.contains("worktrees: expected permissions 0700"),
        "{broken_out}"
    );
    assert!(
        broken_out.contains("registry.json: expected permissions 0600"),
        "{broken_out}"
    );
    assert!(!broken_out.contains("node_modules"), "{broken_out}");
    assert!(!broken_out.contains(".env"), "{broken_out}");
}

#[test]
fn doctor_checks_bots_root_and_entries_while_ignoring_interior_user_files() {
    use std::os::unix::fs::symlink;

    let root = tempfile::tempdir().unwrap();
    let debug = root.path().join("target/debug");
    fs::create_dir_all(&debug).unwrap();
    let binary = debug.join("chui");
    fs::hard_link(env!("CARGO_BIN_EXE_chui"), &binary).unwrap();

    let external_file = root.path().join("external.txt");
    fs::write(&external_file, "hello\n").unwrap();

    let profile = root.path().join("profile");
    let bots = profile.join("bots");
    let active_bot = bots.join("ops-helper");
    let retained_bot = bots.join("retained-helper");
    fs::create_dir_all(active_bot.join("memory")).unwrap();
    fs::create_dir_all(active_bot.join("sub")).unwrap();
    fs::create_dir_all(retained_bot.join("memory")).unwrap();
    for dir in [&profile, &bots, &active_bot, &retained_bot] {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).unwrap();
    }
    fs::set_permissions(active_bot.join("sub"), fs::Permissions::from_mode(0o755)).unwrap();
    fs::set_permissions(
        retained_bot.join("memory"),
        fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    symlink(&external_file, active_bot.join("linked.txt")).unwrap();
    symlink(&external_file, retained_bot.join("linked.txt")).unwrap();
    fs::write(retained_bot.join("SOUL.md"), "retained soul\n").unwrap();
    fs::write(retained_bot.join("MEMORY.md"), "retained memory\n").unwrap();

    let bot_json_path = active_bot.join("bot.json");
    let valid_bot_json = serde_json::to_vec_pretty(&json!({
        "id": "bot-0123abcd",
        "name": "Ops Helper",
        "slug": "ops-helper",
        "avatar": "🛠️",
        "runtime": "chui",
        "model": null,
        "thinking": null,
        "permission_mode": null,
        "chat_session_id": null,
        "sidebar_order": 0,
        "created_at": 1000,
        "updated_at": 1000
    }))
    .unwrap();
    fs::write(&bot_json_path, &valid_bot_json).unwrap();
    fs::set_permissions(&bot_json_path, fs::Permissions::from_mode(0o600)).unwrap();

    let (code, ok_out) = run_doctor_profile(&binary, &profile);
    assert_eq!(code, Some(0), "{ok_out}");
    assert!(ok_out.contains("Doctor: OK"), "{ok_out}");

    fs::set_permissions(&bot_json_path, fs::Permissions::from_mode(0o644)).unwrap();
    let (code, bad_json_mode) = run_doctor_profile(&binary, &profile);
    assert_eq!(code, Some(2), "{bad_json_mode}");
    assert!(
        bad_json_mode.contains("bot.json: expected permissions 0600"),
        "{bad_json_mode}"
    );

    fs::set_permissions(&bot_json_path, fs::Permissions::from_mode(0o600)).unwrap();
    fs::write(&bot_json_path, r#"{"id":"x","slug":"wrong-slug"}"#).unwrap();
    let (code, bad_json_schema) = run_doctor_profile(&binary, &profile);
    assert_eq!(code, Some(2), "{bad_json_schema}");
    assert!(
        bad_json_schema.contains("invalid bot.json schema"),
        "{bad_json_schema}"
    );

    fs::write(&bot_json_path, &valid_bot_json).unwrap();
    fs::set_permissions(&bot_json_path, fs::Permissions::from_mode(0o600)).unwrap();

    fs::set_permissions(&active_bot, fs::Permissions::from_mode(0o755)).unwrap();
    let (code, bad_entry_out) = run_doctor_profile(&binary, &profile);
    assert_eq!(code, Some(2), "{bad_entry_out}");
    assert!(
        bad_entry_out.contains("ops-helper: expected permissions 0700"),
        "{bad_entry_out}"
    );
    assert!(!bad_entry_out.contains("/sub:"), "{bad_entry_out}");
    assert!(!bad_entry_out.contains("linked.txt"), "{bad_entry_out}");

    fs::set_permissions(&active_bot, fs::Permissions::from_mode(0o700)).unwrap();
    fs::set_permissions(&bots, fs::Permissions::from_mode(0o755)).unwrap();
    let (code, bad_root_out) = run_doctor_profile(&binary, &profile);
    assert_eq!(code, Some(2), "{bad_root_out}");
    assert!(
        bad_root_out.contains("bots: expected permissions 0700"),
        "{bad_root_out}"
    );
}

fn make_dir_0700(path: &Path) {
    fs::create_dir_all(path).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

fn setup_deploy_profile(root: &Path) -> (std::path::PathBuf, std::path::PathBuf) {
    let debug = root.join("d");
    fs::create_dir_all(&debug).unwrap();
    let binary = debug.join("chui");
    fs::hard_link(env!("CARGO_BIN_EXE_chui"), &binary).unwrap();

    let profile = root.join("p");
    for rel in [
        "",
        "releases",
        "releases/v1.0.0-abc123",
        "releases/v0.9.0-prev",
        "bin",
        "libexec",
        "libexec/tiechui",
        "run",
    ] {
        make_dir_0700(&profile.join(rel));
    }

    for slot in ["v1.0.0-abc123", "v0.9.0-prev"] {
        let slot_dir = profile.join("releases").join(slot);
        for bin in ["chui", "rg"] {
            let file = slot_dir.join(bin);
            fs::write(&file, bin.as_bytes()).unwrap();
            fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let complete = slot_dir.join(".complete");
        fs::write(&complete, b"").unwrap();
        fs::set_permissions(&complete, fs::Permissions::from_mode(0o600)).unwrap();
    }

    let activation = profile.join("activation.json");
    fs::write(&activation, r#"{"active":"v1.0.0-abc123"}"#).unwrap();
    fs::set_permissions(&activation, fs::Permissions::from_mode(0o600)).unwrap();

    let pid = profile.join("run/app-server.pid");
    fs::write(&pid, "12345\n").unwrap();
    fs::set_permissions(&pid, fs::Permissions::from_mode(0o600)).unwrap();

    (binary, profile)
}

fn run_doctor_profile(binary: &Path, profile: &Path) -> (Option<i32>, String) {
    let out = Command::new(binary)
        .env_clear()
        .current_dir(binary.parent().unwrap())
        .args(["doctor", "--profile"])
        .arg(profile)
        .output()
        .unwrap();
    (out.status.code(), String::from_utf8(out.stdout).unwrap())
}

#[test]
fn doctor_accepts_desktop_ssh_deploy_layout() {
    use std::os::unix::fs::symlink;
    use std::os::unix::net::UnixListener;

    let root = tempfile::Builder::new().prefix("tc-").tempdir().unwrap();
    let (binary, profile) = setup_deploy_profile(root.path());

    symlink("../releases/v1.0.0-abc123/chui", profile.join("bin/chui")).unwrap();
    symlink(
        "../../releases/v1.0.0-abc123/rg",
        profile.join("libexec/tiechui/rg"),
    )
    .unwrap();

    let sock_path = profile.join("run/app-server.sock");
    let listener = UnixListener::bind(&sock_path).unwrap();
    listener.set_nonblocking(true).unwrap();
    fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o600)).unwrap();

    let (code, output) = run_doctor_profile(&binary, &profile);
    assert_eq!(code, Some(0), "{output}");
    assert!(output.contains("Doctor: OK"), "{output}");
    assert!(!output.contains("FAIL"), "{output}");
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock,
        "doctor must not connect to run/app-server.sock"
    );

    drop(listener);
    let (code, stale_output) = run_doctor_profile(&binary, &profile);
    assert_eq!(code, Some(0), "{stale_output}");
    assert!(stale_output.contains("Doctor: OK"), "{stale_output}");
    assert!(!stale_output.contains("FAIL"), "{stale_output}");
}

#[test]
fn doctor_rejects_anomalous_deploy_symlinks() {
    use std::os::unix::fs::symlink;

    let root = tempfile::Builder::new().prefix("tc-").tempdir().unwrap();
    let (binary, profile) = setup_deploy_profile(root.path());

    let outside = root.path().join("outside-chui");
    fs::write(&outside, b"outside").unwrap();

    let dot_slot = profile.join("releases/.staging-1");
    make_dir_0700(&dot_slot);
    fs::write(dot_slot.join("chui"), b"chui").unwrap();
    fs::write(dot_slot.join("rg"), b"rg").unwrap();

    let nested_slot = profile.join("releases/nested/sub");
    make_dir_0700(&profile.join("releases/nested"));
    make_dir_0700(&nested_slot);
    fs::write(nested_slot.join("chui"), b"chui").unwrap();

    let dir_slot = profile.join("releases/dir-target");
    make_dir_0700(&dir_slot);
    make_dir_0700(&dir_slot.join("chui"));

    let sym_slot = profile.join("releases/sym-target");
    make_dir_0700(&sym_slot);
    symlink("../v1.0.0-abc123/chui", sym_slot.join("chui")).unwrap();

    let abs_target = profile
        .join("releases/v1.0.0-abc123/chui")
        .display()
        .to_string();

    let cases: Vec<(&str, &str, &str, &str)> = vec![
        (
            "extra symlink path",
            "bin/extra-link",
            "../releases/v1.0.0-abc123/chui",
            "symlink is not checked",
        ),
        (
            "absolute target",
            "bin/chui",
            &abs_target,
            "invalid deployment symlink",
        ),
        (
            "escape releases via ..",
            "bin/chui",
            "../releases/../etc/passwd",
            "invalid deployment symlink",
        ),
        (
            "escape profile root",
            "bin/chui",
            "../../outside-chui",
            "invalid deployment symlink",
        ),
        (
            "nested escape via slot",
            "bin/chui",
            "../releases/v1.0.0-abc123/../../outside-chui",
            "invalid deployment symlink",
        ),
        (
            "dangling chui",
            "bin/chui",
            "../releases/missing-slot/chui",
            "invalid deployment symlink",
        ),
        (
            "dangling rg",
            "libexec/tiechui/rg",
            "../../releases/missing-slot/rg",
            "invalid deployment symlink",
        ),
        (
            "dot-prefixed slot chui",
            "bin/chui",
            "../releases/.staging-1/chui",
            "invalid deployment symlink",
        ),
        (
            "dot-prefixed slot rg",
            "libexec/tiechui/rg",
            "../../releases/.staging-1/rg",
            "invalid deployment symlink",
        ),
        (
            "dot slot",
            "bin/chui",
            "../releases/./chui",
            "invalid deployment symlink",
        ),
        (
            "dotdot slot",
            "bin/chui",
            "../releases/../chui",
            "invalid deployment symlink",
        ),
        (
            "nested slash slot",
            "bin/chui",
            "../releases/nested/sub/chui",
            "invalid deployment symlink",
        ),
        (
            "double slash slot",
            "bin/chui",
            "../releases//v1.0.0-abc123/chui",
            "invalid deployment symlink",
        ),
        (
            "target is symlink",
            "bin/chui",
            "../releases/sym-target/chui",
            "invalid deployment symlink",
        ),
        (
            "target is directory",
            "bin/chui",
            "../releases/dir-target/chui",
            "invalid deployment symlink",
        ),
        (
            "wrong depth chui shallow",
            "bin/chui",
            "releases/v1.0.0-abc123/chui",
            "invalid deployment symlink",
        ),
        (
            "wrong depth chui deep",
            "bin/chui",
            "../../releases/v1.0.0-abc123/chui",
            "invalid deployment symlink",
        ),
        (
            "wrong depth rg shallow",
            "libexec/tiechui/rg",
            "../releases/v1.0.0-abc123/rg",
            "invalid deployment symlink",
        ),
        (
            "wrong depth rg deep",
            "libexec/tiechui/rg",
            "../../../releases/v1.0.0-abc123/rg",
            "invalid deployment symlink",
        ),
        (
            "wrong binary for chui",
            "bin/chui",
            "../releases/v1.0.0-abc123/rg",
            "invalid deployment symlink",
        ),
        (
            "wrong binary for rg",
            "libexec/tiechui/rg",
            "../../releases/v1.0.0-abc123/chui",
            "invalid deployment symlink",
        ),
    ];

    for (label, rel_link, target, expected_reason) in cases {
        let link_path = profile.join(rel_link);
        symlink(target, &link_path).unwrap();

        let (code, output) = run_doctor_profile(&binary, &profile);
        fs::remove_file(&link_path).unwrap();

        assert_eq!(code, Some(2), "case `{label}` should fail: {output}");
        let expected_line = format!("FAIL {}: {expected_reason}", link_path.display());
        assert!(
            output.lines().any(|line| line == expected_line),
            "case `{label}` missing `{expected_line}`: {output}"
        );
    }

    let link_slot = profile.join("releases/link-slot");
    symlink("v1.0.0-abc123", &link_slot).unwrap();
    let bin_chui = profile.join("bin/chui");
    symlink("../releases/link-slot/chui", &bin_chui).unwrap();
    let (code, output) = run_doctor_profile(&binary, &profile);
    assert_eq!(code, Some(2), "symlinked slot dir should fail: {output}");
    let expected_line = format!("FAIL {}: invalid deployment symlink", bin_chui.display());
    assert!(
        output.lines().any(|line| line == expected_line),
        "symlinked slot dir should fail bin/chui directly: {output}"
    );

    let sym_releases_profile = root.path().join("p-sym-rel");
    make_dir_0700(&sym_releases_profile);
    make_dir_0700(&sym_releases_profile.join("bin"));
    let external_releases = root.path().join("ext-releases/v1");
    make_dir_0700(&external_releases);
    fs::write(external_releases.join("chui"), b"chui").unwrap();
    symlink(
        root.path().join("ext-releases"),
        sym_releases_profile.join("releases"),
    )
    .unwrap();
    let sym_rel_chui = sym_releases_profile.join("bin/chui");
    symlink("../releases/v1/chui", &sym_rel_chui).unwrap();
    let (code, output) = run_doctor_profile(&binary, &sym_releases_profile);
    assert_eq!(
        code,
        Some(2),
        "symlinked releases dir should fail: {output}"
    );
    let expected_line = format!(
        "FAIL {}: invalid deployment symlink",
        sym_rel_chui.display()
    );
    assert!(
        output.lines().any(|line| line == expected_line),
        "symlinked releases dir should fail bin/chui directly: {output}"
    );
}

#[test]
fn doctor_rejects_bad_socket_permissions_and_other_socket_paths() {
    use std::os::unix::fs::symlink;
    use std::os::unix::net::UnixListener;

    let root = tempfile::Builder::new().prefix("tc-").tempdir().unwrap();
    let (binary, profile) = setup_deploy_profile(root.path());

    let sock_path = profile.join("run/app-server.sock");
    let _listener = UnixListener::bind(&sock_path).unwrap();
    for bad_mode in [0o644, 0o700, 0o660] {
        fs::set_permissions(&sock_path, fs::Permissions::from_mode(bad_mode)).unwrap();
        let (code, output) = run_doctor_profile(&binary, &profile);
        assert_eq!(code, Some(2), "mode {bad_mode:04o} should fail: {output}");
        assert!(
            output.contains(&format!(
                "FAIL {}: expected permissions 0600",
                sock_path.display()
            )),
            "mode {bad_mode:04o} output: {output}"
        );
    }
    fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o600)).unwrap();

    for rel_other in ["run/other.sock", "app-server.sock"] {
        let other_sock = profile.join(rel_other);
        let _other_listener = UnixListener::bind(&other_sock).unwrap();
        fs::set_permissions(&other_sock, fs::Permissions::from_mode(0o600)).unwrap();
        let (code, output) = run_doctor_profile(&binary, &profile);
        fs::remove_file(&other_sock).unwrap();
        assert_eq!(code, Some(2), "{rel_other} should fail: {output}");
        assert!(
            output.contains(&format!(
                "FAIL {}: expected a regular profile file",
                other_sock.display()
            )),
            "{rel_other} output: {output}"
        );
    }

    let external_sock = root.path().join("ext.sock");
    let _ext_listener = UnixListener::bind(&external_sock).unwrap();
    fs::set_permissions(&external_sock, fs::Permissions::from_mode(0o600)).unwrap();
    fs::remove_file(&sock_path).unwrap();
    symlink(&external_sock, &sock_path).unwrap();
    let (code, output) = run_doctor_profile(&binary, &profile);
    assert_eq!(code, Some(2), "symlinked socket should fail: {output}");
    assert!(
        output.contains(&format!(
            "FAIL {}: symlink is not checked",
            sock_path.display()
        )),
        "symlinked socket output: {output}"
    );
}

#[test]
fn doctor_allows_private_mcp_tools_cache_and_rejects_bad_mode_or_schema() {
    let root = tempfile::tempdir().unwrap();
    let debug = root.path().join("target/debug");
    fs::create_dir_all(&debug).unwrap();
    let binary = debug.join("chui");
    fs::hard_link(env!("CARGO_BIN_EXE_chui"), &binary).unwrap();
    let profile = root.path().join("profile");
    let cache_dir = profile.join("cache");
    make_dir_0700(&profile);
    make_dir_0700(&cache_dir);
    let cache_file = cache_dir.join("mcp-tools.json");
    fs::write(&cache_file, r#"{"version":1,"servers":{}}"#).unwrap();
    fs::set_permissions(&cache_file, fs::Permissions::from_mode(0o600)).unwrap();

    let (code, ok_out) = run_doctor_profile(&binary, &profile);
    assert_eq!(code, Some(0), "{ok_out}");
    assert!(ok_out.contains("Doctor: OK"), "{ok_out}");

    fs::set_permissions(&cache_file, fs::Permissions::from_mode(0o644)).unwrap();
    let (code, bad_mode_out) = run_doctor_profile(&binary, &profile);
    assert_eq!(code, Some(2), "{bad_mode_out}");
    assert!(
        bad_mode_out.contains("mcp-tools.json: expected permissions 0600"),
        "{bad_mode_out}"
    );

    fs::set_permissions(&cache_file, fs::Permissions::from_mode(0o600)).unwrap();
    fs::write(&cache_file, r#"{"version":999,"servers":[]}"#).unwrap();
    let (code, bad_schema_out) = run_doctor_profile(&binary, &profile);
    assert_eq!(code, Some(2), "{bad_schema_out}");
    assert!(
        bad_schema_out.contains("invalid MCP tools cache schema"),
        "{bad_schema_out}"
    );
}

#[cfg(unix)]
#[test]
fn doctor_allows_private_bot_session_credentials_and_rejects_bad_mode() {
    let root = tempfile::tempdir().unwrap();
    let debug = root.path().join("target/debug");
    fs::create_dir_all(&debug).unwrap();
    let binary = debug.join("chui");
    fs::hard_link(env!("CARGO_BIN_EXE_chui"), &binary).unwrap();
    let profile = root.path().join("profile");
    let run_dir = profile.join("run");
    make_dir_0700(&profile);
    make_dir_0700(&run_dir);
    let cred_file = run_dir.join("bot-session-s1.json");
    fs::write(
        &cred_file,
        r#"{"version":1,"endpoint":"127.0.0.1:12345","token":"deadbeef","session_id":"s1","bot_id":"bot-1"}"#,
    )
    .unwrap();
    fs::set_permissions(&cred_file, fs::Permissions::from_mode(0o600)).unwrap();

    let (code, ok_out) = run_doctor_profile(&binary, &profile);
    assert_eq!(code, Some(0), "{ok_out}");
    assert!(ok_out.contains("Doctor: OK"), "{ok_out}");

    fs::set_permissions(&cred_file, fs::Permissions::from_mode(0o644)).unwrap();
    let (code, bad_out) = run_doctor_profile(&binary, &profile);
    assert_eq!(code, Some(2), "{bad_out}");
    assert!(
        bad_out.contains("bot-session-s1.json: expected permissions 0600"),
        "{bad_out}"
    );
}

#[test]
fn doctor_flags_degraded_non_security_config_sections_and_passes_valid_config() {
    let root = tempfile::tempdir().unwrap();
    let debug = root.path().join("target/debug");
    fs::create_dir_all(&debug).unwrap();
    let binary = debug.join("chui");
    fs::hard_link(env!("CARGO_BIN_EXE_chui"), &binary).unwrap();
    let profile = root.path().join("profile");
    make_dir_0700(&profile);

    let config = profile.join("config.toml");
    fs::write(&config, "model = \"mock/alpha\"\n[tui]\ntheme = \"dark\"\n").unwrap();
    let (code, ok_out) = run_doctor_profile(&binary, &profile);
    assert_eq!(code, Some(0), "{ok_out}");
    assert!(ok_out.contains("Doctor: OK"), "{ok_out}");
    assert!(!ok_out.contains("FAIL"), "{ok_out}");

    fs::write(
        &config,
        "model = \"mock/alpha\"\n[tui]\nthemex = \"dark\"\n[compaction]\nunknown_opt = 123\n",
    )
    .unwrap();
    let (code, bad_out) = run_doctor_profile(&binary, &profile);
    assert_eq!(code, Some(2), "{bad_out}");
    assert!(!bad_out.contains("Doctor: OK"), "{bad_out}");
    assert!(bad_out.contains("FAIL"), "{bad_out}");
    assert!(bad_out.contains("tui.themex"), "{bad_out}");
    assert!(bad_out.contains("compaction.unknown_opt"), "{bad_out}");
    assert!(bad_out.contains("fell back to defaults"), "{bad_out}");

    fs::write(profile.join("providers.toml"), "[mock]\nmodels = []\n").unwrap();
    let (code, both_bad_out) = run_doctor_profile(&binary, &profile);
    assert_eq!(code, Some(2), "{both_bad_out}");
    assert!(both_bad_out.contains("tui.themex"), "{both_bad_out}");
    assert!(
        both_bad_out.contains("invalid providers schema"),
        "{both_bad_out}"
    );
}

#[test]
fn doctor_reports_mixed_strict_error_with_field_path_and_fallback_diagnostics() {
    let root = tempfile::tempdir().unwrap();
    let debug = root.path().join("target/debug");
    fs::create_dir_all(&debug).unwrap();
    let binary = debug.join("chui");
    fs::hard_link(env!("CARGO_BIN_EXE_chui"), &binary).unwrap();
    let profile = root.path().join("profile");
    make_dir_0700(&profile);

    let config = profile.join("config.toml");
    fs::write(
        &config,
        "[tui]\nthemex = \"dark\"\n[compaction.search]\ndefault_limit = 0\n[[permissions.rules]]\nsurface = \"path_wrote\"\npattern = \"*\"\naction = \"allow\"\n",
    )
    .unwrap();
    let (code, mixed_out) = run_doctor_profile(&binary, &profile);
    assert_eq!(code, Some(2), "{mixed_out}");
    assert!(mixed_out.contains("tui.themex"), "{mixed_out}");
    assert!(
        mixed_out.contains("compaction.search.default_limit"),
        "{mixed_out}"
    );
    assert!(
        mixed_out.contains("invalid config schema (permissions.rules[0].surface:"),
        "{mixed_out}"
    );

    fs::write(&config, "model = \"mock/a\"\n[broken\n").unwrap();
    let (code, syntax_out) = run_doctor_profile(&binary, &profile);
    assert_eq!(code, Some(2), "{syntax_out}");
    assert!(
        syntax_out.contains("invalid config schema (line 2, column"),
        "{syntax_out}"
    );
}

#[test]
fn doctor_bot_grants_checks_mode_and_schema() {
    use std::os::unix::fs::symlink;

    let root = tempfile::tempdir().unwrap();
    let debug = root.path().join("target/debug");
    fs::create_dir_all(&debug).unwrap();
    let binary = debug.join("chui");
    fs::hard_link(env!("CARGO_BIN_EXE_chui"), &binary).unwrap();
    let profile = root.path().join("profile");
    let bots = profile.join("bots");
    make_dir_0700(&profile);
    make_dir_0700(&bots);

    let grants_file = bots.join("grants.json");
    let valid = serde_json::to_string(&json!({
        "version": 1,
        "projects": [{"bot_id": "bot-1", "project_path": "/tmp/demo", "permission_mode": "auto"}],
        "sessions": [{"bot_id": "bot-1", "session_id": "sess-1", "permission_mode": "rules"}]
    }))
    .unwrap();
    fs::write(&grants_file, &valid).unwrap();
    fs::set_permissions(&grants_file, fs::Permissions::from_mode(0o600)).unwrap();

    let (code, ok_out) = run_doctor_profile(&binary, &profile);
    assert_eq!(code, Some(0), "{ok_out}");
    assert!(ok_out.contains("Doctor: OK"), "{ok_out}");

    fs::set_permissions(&grants_file, fs::Permissions::from_mode(0o644)).unwrap();
    let (code, bad_mode) = run_doctor_profile(&binary, &profile);
    assert_eq!(code, Some(2), "{bad_mode}");
    assert!(
        bad_mode.contains("grants.json: expected permissions 0600"),
        "{bad_mode}"
    );

    fs::set_permissions(&grants_file, fs::Permissions::from_mode(0o600)).unwrap();
    for (label, raw) in [
        (
            "unknown version",
            r#"{"version":2,"projects":[],"sessions":[]}"#,
        ),
        (
            "broken schema",
            r#"{"version":1,"projects":"bad","sessions":[]}"#,
        ),
        #[cfg(feature = "workspace")]
        (
            "unknown project mode",
            r#"{"version":1,"projects":[{"bot_id":"b1","project_path":"/tmp/p","permission_mode":"readonly"}],"sessions":[]}"#,
        ),
        #[cfg(feature = "workspace")]
        (
            "relative project path",
            r#"{"version":1,"projects":[{"bot_id":"b1","project_path":"rel/p","permission_mode":"auto"}],"sessions":[]}"#,
        ),
        #[cfg(feature = "workspace")]
        (
            "unknown session mode",
            r#"{"version":1,"projects":[],"sessions":[{"bot_id":"b1","session_id":"s1","permission_mode":"bogus"}]}"#,
        ),
        ("invalid json", "{broken"),
    ] {
        fs::write(&grants_file, raw).unwrap();
        let (code, out) = run_doctor_profile(&binary, &profile);
        assert_eq!(code, Some(2), "case {label} should fail: {out}");
        assert!(out.contains("grants.json"), "case {label}: {out}");
        assert_eq!(fs::read_to_string(&grants_file).unwrap(), raw);
    }

    let external = root.path().join("external-grants.json");
    fs::write(&external, &valid).unwrap();
    fs::remove_file(&grants_file).unwrap();
    symlink(&external, &grants_file).unwrap();
    let (code, link_out) = run_doctor_profile(&binary, &profile);
    assert_eq!(code, Some(2), "{link_out}");
    assert!(
        link_out.contains("grants.json: symlink is not checked"),
        "{link_out}"
    );
}

fn walk(path: &Path) -> Vec<(std::path::PathBuf, Vec<u8>, u32)> {
    let mut result = vec![];
    for entry in fs::read_dir(path).unwrap() {
        let path = entry.unwrap().path();
        let meta = fs::metadata(&path).unwrap();
        if meta.is_dir() {
            result.extend(walk(&path));
        } else {
            result.push((
                path.clone(),
                fs::read(path).unwrap(),
                meta.permissions().mode(),
            ));
        }
    }
    result.sort();
    result
}
