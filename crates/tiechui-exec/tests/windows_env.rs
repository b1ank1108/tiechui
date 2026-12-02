use std::ffi::OsStr;
use std::process::Command;

use tiechui_exec::{
    ClearedCommand, DEFAULT_PYTHONIOENCODING, PYTHONIOENCODING_ENV, PythonIoEncodingPolicy, Tree,
    apply_windows_python_io_encoding_default, apply_windows_python_io_encoding_default_cleared,
    is_msys_or_cygwin_pty_env, is_msys_or_cygwin_pty_pipe_name, should_default_python_io_encoding,
};

#[test]
fn windows_python_io_encoding_defaults_only_when_unset_and_respects_overrides() {
    assert_eq!(PYTHONIOENCODING_ENV, "PYTHONIOENCODING");
    assert_eq!(DEFAULT_PYTHONIOENCODING, "utf-8:surrogateescape");

    fn python_io_entries(command: &Command) -> Vec<(&OsStr, Option<&OsStr>)> {
        command
            .get_envs()
            .filter(|(k, _)| {
                k.to_string_lossy()
                    .eq_ignore_ascii_case(PYTHONIOENCODING_ENV)
            })
            .collect()
    }

    let mut cmd = Command::new("python");
    cmd.env("OTHER", "1");
    apply_windows_python_io_encoding_default(&mut cmd, [OsStr::new("PATH"), OsStr::new("TEMP")]);
    assert_eq!(
        python_io_entries(&cmd),
        vec![(
            OsStr::new(PYTHONIOENCODING_ENV),
            Some(OsStr::new(DEFAULT_PYTHONIOENCODING))
        )]
    );

    for inherited_key in ["PYTHONIOENCODING", "pythonioencoding", "PythonIOEncoding"] {
        assert!(!should_default_python_io_encoding(
            [OsStr::new("PATH"), OsStr::new(inherited_key)],
            std::iter::empty(),
        ));
        let mut cmd = Command::new("python");
        apply_windows_python_io_encoding_default(&mut cmd, [OsStr::new(inherited_key)]);
        assert!(
            python_io_entries(&cmd).is_empty(),
            "should not inject when inherited {inherited_key} is present"
        );
    }

    for override_key in ["PYTHONIOENCODING", "pythonioencoding", "PyThOnIoEnCoDiNg"] {
        let mut cmd = Command::new("python");
        cmd.env(override_key, "cp936");
        apply_windows_python_io_encoding_default(&mut cmd, []);
        assert_eq!(
            python_io_entries(&cmd),
            vec![(OsStr::new(override_key), Some(OsStr::new("cp936")))]
        );
    }

    for remove_key in ["PYTHONIOENCODING", "pythonioencoding"] {
        for inherited in [&[][..], &[OsStr::new("PYTHONIOENCODING")][..]] {
            let mut cmd = Command::new("python");
            cmd.env_remove(remove_key);
            apply_windows_python_io_encoding_default(&mut cmd, inherited.iter().copied());
            assert_eq!(
                python_io_entries(&cmd),
                vec![(OsStr::new(remove_key), None)]
            );
        }
    }
}

#[test]
#[allow(clippy::unwrap_used)]
fn real_child_receives_default_override_or_removal_across_cleared_and_inherited_envs() {
    #[cfg(unix)]
    let make_shell = |cleared: bool| {
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", "printf '%s' \"${PYTHONIOENCODING-__UNSET__}\""]);
        if cleared {
            cmd.env_clear();
        }
        cmd
    };
    #[cfg(windows)]
    let make_shell = |cleared: bool| {
        let mut cmd = Command::new("cmd.exe");
        cmd.args([
            "/D",
            "/C",
            "if defined PYTHONIOENCODING (echo %PYTHONIOENCODING%) else (echo __UNSET__)",
        ]);
        if cleared {
            cmd.env_clear();
            if let Some(root) = std::env::var_os("SystemRoot") {
                cmd.env("SystemRoot", root);
            }
        }
        cmd
    };

    let mut cleared_default = make_shell(true);
    apply_windows_python_io_encoding_default_cleared(
        &mut cleared_default,
        PythonIoEncodingPolicy::DefaultIfUnset,
    );
    let out = cleared_default.output().unwrap();
    assert!(out.status.success());
    assert_eq!(
        String::from_utf8(out.stdout).unwrap().trim(),
        DEFAULT_PYTHONIOENCODING
    );

    let mut cleared_override = make_shell(true);
    cleared_override.env(PYTHONIOENCODING_ENV, "cp936");
    apply_windows_python_io_encoding_default_cleared(
        &mut cleared_override,
        PythonIoEncodingPolicy::DefaultIfUnset,
    );
    let out = cleared_override.output().unwrap();
    assert!(out.status.success());
    assert_eq!(String::from_utf8(out.stdout).unwrap().trim(), "cp936");

    let mut inherited_removed = make_shell(false);
    inherited_removed.env_remove(PYTHONIOENCODING_ENV);
    apply_windows_python_io_encoding_default(&mut inherited_removed, []);
    let out = inherited_removed.output().unwrap();
    assert!(out.status.success());
    assert_eq!(String::from_utf8(out.stdout).unwrap().trim(), "__UNSET__");

    // Cleared environment with explicit post-clear removal preserves removal intent (no default injected).
    let mut cleared_removed = make_shell(true);
    cleared_removed.env_remove(PYTHONIOENCODING_ENV);
    apply_windows_python_io_encoding_default_cleared(
        &mut cleared_removed,
        PythonIoEncodingPolicy::ExplicitlyRemoved,
    );
    let out = cleared_removed.output().unwrap();
    assert!(out.status.success());
    assert_eq!(String::from_utf8(out.stdout).unwrap().trim(), "__UNSET__");

    // ClearedCommand tracks case-insensitive env_remove / env precedence after env_clear().
    let make_cleared_shell = || {
        #[cfg(unix)]
        {
            let mut cmd = ClearedCommand::new("/bin/sh");
            cmd.args(["-c", "printf '%s' \"${PYTHONIOENCODING-__UNSET__}\""]);
            cmd
        }
        #[cfg(windows)]
        {
            let mut cmd = ClearedCommand::new("cmd.exe");
            cmd.args([
                "/D",
                "/C",
                "if defined PYTHONIOENCODING (echo %PYTHONIOENCODING%) else (echo __UNSET__)",
            ]);
            if let Some(root) = std::env::var_os("SystemRoot") {
                cmd.env("SystemRoot", root);
            }
            cmd
        }
    };

    let mut tracked_remove = make_cleared_shell();
    tracked_remove
        .env("PythonIOEncoding", "cp936")
        .env_remove("pythonioencoding");
    assert_eq!(
        tracked_remove.policy(),
        PythonIoEncodingPolicy::ExplicitlyRemoved
    );
    tracked_remove.apply_windows_python_io_encoding_default();
    let out = tracked_remove.into_command().output().unwrap();
    assert!(out.status.success());
    assert_eq!(String::from_utf8(out.stdout).unwrap().trim(), "__UNSET__");

    let mut tracked_reoverride = make_cleared_shell();
    tracked_reoverride
        .env_remove("PYTHONIOENCODING")
        .env("PYTHONIOENCODING", "cp936");
    assert_eq!(
        tracked_reoverride.policy(),
        PythonIoEncodingPolicy::DefaultIfUnset
    );
    tracked_reoverride.apply_windows_python_io_encoding_default();
    let out = tracked_reoverride.into_command().output().unwrap();
    assert!(out.status.success());
    assert_eq!(String::from_utf8(out.stdout).unwrap().trim(), "cp936");

    // Tree::spawn_std_cleared_command preserves ClearedCommand's tracked removal policy.
    let mut tree_removed = make_cleared_shell();
    tree_removed
        .env("PythonIOEncoding", "cp936")
        .env_remove("PYTHONIOENCODING");
    tree_removed
        .as_command_mut()
        .stdout(std::process::Stdio::piped());
    let (child, mut tree) = Tree::spawn_std_cleared_command(&mut tree_removed).unwrap();
    let out = child.wait_with_output().unwrap();
    tree.disarm().unwrap();
    assert!(out.status.success());
    assert_eq!(String::from_utf8(out.stdout).unwrap().trim(), "__UNSET__");
}

#[test]
fn msys_and_cygwin_pty_detection_distinguishes_pty_pipes_from_regular_pipes() {
    assert!(is_msys_or_cygwin_pty_pipe_name(
        r"\msys-1888ae32e00d56aa-pty0-from-master"
    ));
    assert!(is_msys_or_cygwin_pty_pipe_name(
        r"\CYGWIN-dd50a72ab4668b33-PTY1-to-master"
    ));
    assert!(!is_msys_or_cygwin_pty_pipe_name(
        r"\msys-1888ae32e00d56aa-pipe-0x1234"
    ));
    assert!(!is_msys_or_cygwin_pty_pipe_name(""));
    assert!(!is_msys_or_cygwin_pty_pipe_name(r"\regular-named-pipe"));

    assert!(is_msys_or_cygwin_pty_env(
        |k| (k == "MSYSTEM").then(|| "MINGW64".to_string())
    ));
    assert!(is_msys_or_cygwin_pty_env(
        |k| (k == "CYGWIN").then(|| "nodosfilewarning".to_string())
    ));
    assert!(!is_msys_or_cygwin_pty_env(
        |k| (k == "MSYSTEM").then(|| "   ".to_string())
    ));
    assert!(!is_msys_or_cygwin_pty_env(|_| None));
}
