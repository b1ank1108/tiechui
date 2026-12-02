use std::ffi::OsStr;
use std::process::Command;

use tiechui_exec::{
    DEFAULT_PYTHONIOENCODING, PYTHONIOENCODING_ENV, apply_windows_python_io_encoding_default,
    should_default_python_io_encoding,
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
