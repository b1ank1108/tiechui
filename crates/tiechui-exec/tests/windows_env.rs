use std::ffi::OsStr;
use std::process::Command;

use tiechui_exec::{
    DEFAULT_PYTHONIOENCODING, PYTHONIOENCODING_ENV, apply_windows_python_io_encoding_default,
    apply_windows_python_io_encoding_default_cleared, should_default_python_io_encoding,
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
    apply_windows_python_io_encoding_default_cleared(&mut cleared_default);
    let out = cleared_default.output().unwrap();
    assert!(out.status.success());
    assert_eq!(
        String::from_utf8(out.stdout).unwrap().trim(),
        DEFAULT_PYTHONIOENCODING
    );

    let mut cleared_override = make_shell(true);
    cleared_override.env(PYTHONIOENCODING_ENV, "cp936");
    apply_windows_python_io_encoding_default_cleared(&mut cleared_override);
    let out = cleared_override.output().unwrap();
    assert!(out.status.success());
    assert_eq!(String::from_utf8(out.stdout).unwrap().trim(), "cp936");

    let mut inherited_removed = make_shell(false);
    inherited_removed.env_remove(PYTHONIOENCODING_ENV);
    apply_windows_python_io_encoding_default(&mut inherited_removed, []);
    let out = inherited_removed.output().unwrap();
    assert!(out.status.success());
    assert_eq!(String::from_utf8(out.stdout).unwrap().trim(), "__UNSET__");
}
