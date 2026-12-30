use std::ffi::OsString;
use std::fs::File;
use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::PathBuf;
use std::process::ExitStatus;
use std::ptr::NonNull;

use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};
use tokio::process::{Child, Command};
use windows_sys::Win32::Foundation::{
    ERROR_INVALID_HANDLE, FALSE, HANDLE, INVALID_HANDLE_VALUE, LocalFree,
};
use windows_sys::Win32::Globalization::{CP_UTF8 as WIN32_CP_UTF8, GetACP, MultiByteToWideChar};
use windows_sys::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows_sys::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_TYPE_PIPE, FileNameInfo, GetFileInformationByHandleEx, GetFileType,
};
use windows_sys::Win32::System::Console::{
    ENABLE_ECHO_INPUT, GetConsoleMode, GetStdHandle, STD_INPUT_HANDLE, SetConsoleMode,
};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
    SetInformationJobObject, TerminateJobObject,
};
use windows_sys::Win32::System::Threading::{CREATE_NO_WINDOW, CREATE_SUSPENDED};

#[link(name = "ntdll")]
unsafe extern "system" {
    // Resumes every thread of a process created with CREATE_SUSPENDED.
    fn NtResumeProcess(process: HANDLE) -> i32;
}

pub(crate) const CP_UTF8: u32 = WIN32_CP_UTF8;

pub(crate) fn ansi_code_page() -> u32 {
    unsafe { GetACP() }
}

pub(crate) fn decode_ansi(bytes: &[u8]) -> Option<String> {
    let code_page = ansi_code_page();
    if code_page == 0 || code_page == CP_UTF8 {
        return None;
    }
    decode_code_page(code_page, bytes)
}

pub(crate) fn decode_code_page(code_page: u32, bytes: &[u8]) -> Option<String> {
    if bytes.is_empty() {
        return Some(String::new());
    }
    let input_len = i32::try_from(bytes.len()).ok()?;
    // SAFETY: `bytes.as_ptr()` is valid for `input_len` bytes; null output queries required UTF-16 units.
    let required = unsafe {
        MultiByteToWideChar(
            code_page,
            0,
            bytes.as_ptr(),
            input_len,
            std::ptr::null_mut(),
            0,
        )
    };
    let buf_len = usize::try_from(required).ok().filter(|&len| len > 0)?;
    let mut wide = vec![0u16; buf_len];
    let written = unsafe {
        MultiByteToWideChar(
            code_page,
            0,
            bytes.as_ptr(),
            input_len,
            wide.as_mut_ptr(),
            required,
        )
    };
    let written_len = usize::try_from(written)
        .ok()
        .filter(|&len| len > 0 && len <= wide.len())?;
    wide.truncate(written_len);
    Some(String::from_utf16_lossy(&wide))
}

/// Git for Windows bash; WSL's System32 bash runs a different filesystem view and is skipped.
pub fn resolve_shell() -> io::Result<PathBuf> {
    crate::git_bash::resolve_git_bash()
}

struct PipeSecurityDescriptor(NonNull<std::ffi::c_void>);

impl PipeSecurityDescriptor {
    fn from_sddl(sddl: &str) -> io::Result<Self> {
        let wide = crate::encode_windows_sddl_wide(sddl)?;
        let mut descriptor: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
        // SAFETY: `wide` is NUL-terminated UTF-16 and `descriptor` receives a LocalAlloc buffer.
        let ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                wide.as_ptr(),
                SDDL_REVISION_1,
                &mut descriptor,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        let ptr = NonNull::new(descriptor)
            .ok_or_else(|| io::Error::other("security descriptor conversion returned null"))?;
        Ok(Self(ptr))
    }

    fn security_attributes(&self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.0.as_ptr(),
            bInheritHandle: FALSE,
        }
    }
}

impl Drop for PipeSecurityDescriptor {
    fn drop(&mut self) {
        // SAFETY: `self.0` was allocated via `LocalAlloc` and is freed exactly once on drop.
        unsafe {
            LocalFree(self.0.as_ptr());
        }
    }
}

/// A named pipe carries merged stdout/stderr; the child gets a synchronous write handle.
pub(crate) async fn output_pipe() -> io::Result<(NamedPipeServer, File)> {
    let name = OsString::from(crate::next_windows_output_pipe_name()?);
    let server = {
        let security = PipeSecurityDescriptor::from_sddl(crate::WINDOWS_OUTPUT_PIPE_SDDL)?;
        let mut attrs = security.security_attributes();
        // SAFETY: `attrs` points to a valid `SECURITY_ATTRIBUTES` whose descriptor stays live
        // through `CreateNamedPipeW`; `security` drops before `.await` so the future stays `Send`.
        unsafe {
            ServerOptions::new()
                .first_pipe_instance(true)
                .max_instances(1)
                .reject_remote_clients(true)
                .access_outbound(false)
                .create_with_security_attributes_raw(
                    &name,
                    (&raw mut attrs).cast::<std::ffi::c_void>(),
                )?
        }
    };
    let writer = std::fs::OpenOptions::new().write(true).open(&name)?;
    server.connect().await?;
    Ok((server, writer))
}

/// Decode the signal status returned by Git for Windows Bash to native parents.
pub fn signal(status: &ExitStatus) -> Option<i32> {
    let code = status.code()? as u32;
    let signal = ((code >> 8) & 0x7f) as i32;
    (code != 0 && code & 0xff == 0 && (1..=64).contains(&signal)).then_some(signal)
}

fn job() -> io::Result<OwnedHandle> {
    // SAFETY: null attributes and name create an anonymous job owned by the returned handle.
    let raw = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
    if raw.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `raw` is a fresh, valid handle that nothing else owns.
    let job = unsafe { OwnedHandle::from_raw_handle(raw) };
    job_limits(&job, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE)?;
    Ok(job)
}

fn job_limits(job: &OwnedHandle, flags: u32) -> io::Result<()> {
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags = flags;
    // SAFETY: the handle and the correctly sized limits structure remain valid for the call.
    if unsafe {
        SetInformationJobObject(
            job.as_raw_handle(),
            JobObjectExtendedLimitInformation,
            (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
            std::mem::size_of_val(&limits) as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// The child starts suspended so no descendant can escape before it joins the job.
fn start(job: &OwnedHandle, process: HANDLE) -> io::Result<()> {
    // SAFETY: both handles are valid for the duration of the calls.
    if unsafe { AssignProcessToJobObject(job.as_raw_handle(), process) } == 0
        || unsafe { NtResumeProcess(process) } < 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// The job object holding a spawned child; dropping it while armed terminates the job.
pub struct Tree {
    job: OwnedHandle,
    armed: bool,
}

fn apply_default_env(command: &mut std::process::Command) {
    let inherited: Vec<OsString> = std::env::vars_os().map(|(key, _)| key).collect();
    crate::execute::apply_windows_python_io_encoding_default(
        command,
        inherited.iter().map(OsString::as_os_str),
    );
}

impl Tree {
    fn spawn_prepared(command: &mut Command) -> io::Result<(Child, Self)> {
        let job = job()?;
        let mut child = command
            .creation_flags(CREATE_NO_WINDOW | CREATE_SUSPENDED)
            .spawn()?;
        let process = child
            .raw_handle()
            .ok_or_else(|| io::Error::other("spawned process has no handle"))?;
        if let Err(error) = start(&job, process) {
            let _ = child.start_kill();
            return Err(error);
        }
        Ok((child, Self { job, armed: true }))
    }

    pub fn spawn(command: &mut Command) -> io::Result<(Child, Self)> {
        apply_default_env(command.as_std_mut());
        Self::spawn_prepared(command)
    }

    /// Spawns a command whose inherited environment was cleared via `Command::env_clear()`.
    pub fn spawn_cleared(
        command: &mut Command,
        policy: crate::PythonIoEncodingPolicy,
    ) -> io::Result<(Child, Self)> {
        crate::execute::apply_windows_python_io_encoding_default_cleared(
            command.as_std_mut(),
            policy,
        );
        Self::spawn_prepared(command)
    }

    fn spawn_std_prepared(
        command: &mut std::process::Command,
    ) -> io::Result<(std::process::Child, Self)> {
        use std::os::windows::process::CommandExt;
        let job = job()?;
        let mut child = command
            .creation_flags(CREATE_NO_WINDOW | CREATE_SUSPENDED)
            .spawn()?;
        if let Err(error) = start(&job, child.as_raw_handle()) {
            let _ = child.kill();
            return Err(error);
        }
        Ok((child, Self { job, armed: true }))
    }

    /// Blocking variant for synchronous callers outside a runtime.
    pub fn spawn_std(
        command: &mut std::process::Command,
    ) -> io::Result<(std::process::Child, Self)> {
        apply_default_env(command);
        Self::spawn_std_prepared(command)
    }

    /// Blocking variant for commands whose inherited environment was cleared via `Command::env_clear()`.
    pub fn spawn_std_cleared(
        command: &mut std::process::Command,
        policy: crate::PythonIoEncodingPolicy,
    ) -> io::Result<(std::process::Child, Self)> {
        crate::execute::apply_windows_python_io_encoding_default_cleared(command, policy);
        Self::spawn_std_prepared(command)
    }

    /// Blocking variant that preserves `ClearedCommand`'s tracked `PYTHONIOENCODING` policy.
    pub fn spawn_std_cleared_command(
        command: &mut crate::ClearedCommand,
    ) -> io::Result<(std::process::Child, Self)> {
        let policy = command.policy();
        Self::spawn_std_cleared(command.as_command_mut(), policy)
    }

    /// Windows has no graceful group signal; the job is terminated.
    pub fn interrupt(&self) -> io::Result<()> {
        self.kill()
    }

    pub fn kill(&self) -> io::Result<()> {
        // SAFETY: the job handle is owned and valid.
        if unsafe { TerminateJobObject(self.job.as_raw_handle(), 1) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub async fn terminate(&self, _: &mut Child) -> io::Result<()> {
        self.kill()
    }

    /// Call once the root has been reaped and the job must outlive this handle.
    pub fn disarm(&mut self) -> io::Result<()> {
        job_limits(&self.job, 0)?;
        self.armed = false;
        Ok(())
    }
}

impl Drop for Tree {
    fn drop(&mut self) {
        if self.armed {
            let _ = self.kill();
        }
    }
}

/// Disables console input echo while alive, restoring the previous console mode on drop.
pub struct StdinEchoGuard {
    handle: HANDLE,
    original: u32,
}

// SAFETY: Standard input console handles are process-global kernel handles safe to restore on drop.
unsafe impl Send for StdinEchoGuard {}

fn is_msys_or_cygwin_pty_pipe(handle: HANDLE) -> bool {
    // SAFETY: `handle` is a valid non-null stdin handle queried from `GetStdHandle`.
    if unsafe { GetFileType(handle) } != FILE_TYPE_PIPE {
        return false;
    }
    #[repr(C)]
    struct FileNameInfoBuf {
        file_name_length: u32,
        file_name: [u16; 1024],
    }
    let mut info = FileNameInfoBuf {
        file_name_length: 0,
        file_name: [0; 1024],
    };
    let buf_size = u32::try_from(std::mem::size_of::<FileNameInfoBuf>()).unwrap_or(u32::MAX);
    // SAFETY: `info` matches `FILE_NAME_INFO` layout (u32 byte length followed by UTF-16 buffer)
    // and `buf_size` equals its exact size in bytes.
    let ok = unsafe {
        GetFileInformationByHandleEx(handle, FileNameInfo, (&raw mut info).cast(), buf_size)
    };
    if ok != 0 {
        let units = ((info.file_name_length as usize) / 2).min(info.file_name.len());
        let pipe_name = String::from_utf16_lossy(&info.file_name[..units]);
        return crate::execute::is_msys_or_cygwin_pty_pipe_name(&pipe_name);
    }
    crate::execute::is_msys_or_cygwin_pty_env(|key| std::env::var(key).ok())
}

impl StdinEchoGuard {
    /// Suppresses echo when stdin is a console handle.
    ///
    /// Returns `Ok(None)` when stdin is not a console (e.g. a redirected pipe or file),
    /// `Ok(Some(guard))` when echo was disabled, and `Err(err)` when stdin is an interactive
    /// terminal (including an MSYS/Cygwin PTY pipe) whose echo could not be disabled.
    pub fn suppress() -> io::Result<Option<Self>> {
        // SAFETY: `GetStdHandle` has no memory-safety preconditions on `STD_INPUT_HANDLE`.
        let handle = unsafe { GetStdHandle(STD_INPUT_HANDLE) };
        if handle.is_null() {
            return Ok(None);
        }
        if handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        let mut original = 0u32;
        // SAFETY: `handle` is non-null; `GetConsoleMode` returns 0 with `ERROR_INVALID_HANDLE` for pipes/files.
        if unsafe { GetConsoleMode(handle, &mut original) } == 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(ERROR_INVALID_HANDLE as i32) {
                if is_msys_or_cygwin_pty_pipe(handle) {
                    return Err(io::Error::new(
                        io::ErrorKind::Unsupported,
                        "cannot disable terminal echo on MSYS/Cygwin PTY pipe",
                    ));
                }
                return Ok(None);
            }
            return Err(err);
        }
        let updated = original & !ENABLE_ECHO_INPUT;
        // SAFETY: `handle` is a valid console input handle.
        if unsafe { SetConsoleMode(handle, updated) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Some(Self { handle, original }))
    }
}

impl Drop for StdinEchoGuard {
    fn drop(&mut self) {
        // SAFETY: Restoring the previously queried console mode on the same stdin handle.
        let _ = unsafe { SetConsoleMode(self.handle, self.original) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jobs_terminate_on_owner_exit_until_explicitly_disarmed() {
        use windows_sys::Win32::System::JobObjects::QueryInformationJobObject;

        let mut tree = Tree {
            job: job().unwrap(),
            armed: true,
        };
        let flags = |tree: &Tree| {
            let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            // SAFETY: the owned handle and output buffer are valid for the query.
            assert_ne!(
                unsafe {
                    QueryInformationJobObject(
                        tree.job.as_raw_handle(),
                        JobObjectExtendedLimitInformation,
                        (&mut limits as *mut JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                        std::mem::size_of_val(&limits) as u32,
                        std::ptr::null_mut(),
                    )
                },
                0
            );
            limits.BasicLimitInformation.LimitFlags
        };
        assert_ne!(flags(&tree) & JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, 0);
        tree.disarm().unwrap();
        assert_eq!(flags(&tree) & JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, 0);
    }

    #[test]
    fn bash_signal_status_keeps_normal_windows_exit_codes() {
        use std::os::windows::process::ExitStatusExt;
        for (code, expected) in [
            (0, None),
            (3, None),
            (255, None),
            (3840, Some(15)),
            (2304, Some(9)),
            (512, Some(2)),
            (64 << 8, Some(64)),
            (65 << 8, None),
            (0x101, None),
            (0xc000013a, None),
        ] {
            assert_eq!(signal(&ExitStatus::from_raw(code)), expected);
        }
    }

    #[test]
    fn shell_resolution_prefers_override_then_path_then_git_layout() {
        use std::ffi::OsStr;
        use std::path::Path;

        let resolve =
            |explicit: Option<&OsStr>, path: Option<&OsStr>, program_files: Option<&OsStr>| {
                crate::git_bash::resolve_git_bash_from(
                    |name| match name {
                        crate::GIT_BASH_ENV => explicit.map(OsString::from),
                        "PATH" => path.map(OsString::from),
                        "ProgramFiles" => program_files.map(OsString::from),
                        _ => None,
                    },
                    Path::is_file,
                )
            };
        let root = tempfile::tempdir().unwrap();
        let make = |relative: &str| {
            let path = root.path().join(relative);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, "").unwrap();
            path
        };
        let git = make(r"Git\cmd\git.exe");
        let git_bash = make(r"Git\bin\bash.exe");
        let wsl = make(r"Windows\System32\bash.exe");
        let path = std::env::join_paths([wsl.parent().unwrap(), git.parent().unwrap()]).unwrap();
        assert_eq!(resolve(None, Some(&path), None), Some(git_bash.clone()));
        let custom = make(r"custom\bash.exe");
        let path = std::env::join_paths([
            wsl.parent().unwrap(),
            custom.parent().unwrap(),
            git.parent().unwrap(),
        ])
        .unwrap();
        assert_eq!(resolve(None, Some(&path), None), Some(custom.clone()));
        assert_eq!(
            resolve(Some(git_bash.as_os_str()), Some(&path), None),
            Some(git_bash.clone())
        );
        assert_eq!(
            resolve(Some(OsStr::new(r"C:\missing\bash.exe")), Some(&path), None),
            None
        );
        let programs = root.path().as_os_str();
        assert_eq!(resolve(None, None, Some(programs)), Some(git_bash));
        assert_eq!(resolve(None, None, None), None);
    }

    #[test]
    fn win32_code_page_decoder_handles_empty_gbk_cp1252_and_invalid_cp() {
        assert_eq!(decode_code_page(936, b""), Some(String::new()));
        assert_eq!(
            decode_code_page(936, b"\xc4\xe3\xba\xc3"),
            Some("你好".into())
        );
        assert_eq!(decode_code_page(1252, b"caf\xe9"), Some("café".into()));
        assert_eq!(decode_code_page(0xffff_fffe, b"abc"), None);
    }

    #[test]
    fn apply_default_env_respects_explicit_override_and_removal() {
        use std::ffi::OsStr;

        fn python_io_entries(command: &std::process::Command) -> Vec<(&OsStr, Option<&OsStr>)> {
            command
                .get_envs()
                .filter(|(k, _)| {
                    k.to_string_lossy()
                        .eq_ignore_ascii_case(crate::execute::PYTHONIOENCODING_ENV)
                })
                .collect()
        }

        let mut overridden = std::process::Command::new("cmd.exe");
        overridden.env("pythonioencoding", "gbk");
        apply_default_env(&mut overridden);
        assert_eq!(
            python_io_entries(&overridden),
            vec![(OsStr::new("pythonioencoding"), Some(OsStr::new("gbk")))]
        );

        let mut removed = std::process::Command::new("cmd.exe");
        removed.env_remove("PYTHONIOENCODING");
        apply_default_env(&mut removed);
        assert_eq!(
            python_io_entries(&removed),
            vec![(OsStr::new("PYTHONIOENCODING"), None)]
        );
    }

    fn descriptor_dacl_sddl(sd: PSECURITY_DESCRIPTOR) -> String {
        use windows_sys::Win32::Security::Authorization::ConvertSecurityDescriptorToStringSecurityDescriptorW;
        use windows_sys::Win32::Security::DACL_SECURITY_INFORMATION;

        let mut raw_str: *mut u16 = std::ptr::null_mut();
        let mut len: u32 = 0;
        // SAFETY: `sd` is a valid security descriptor and `raw_str` receives a LocalAlloc UTF-16 string.
        let ok = unsafe {
            ConvertSecurityDescriptorToStringSecurityDescriptorW(
                sd,
                SDDL_REVISION_1,
                DACL_SECURITY_INFORMATION,
                &mut raw_str,
                &mut len,
            )
        };
        assert_ne!(
            ok,
            0,
            "ConvertSecurityDescriptorToStringSecurityDescriptorW failed: {}",
            io::Error::last_os_error()
        );
        let _guard = PipeSecurityDescriptor(NonNull::new(raw_str.cast()).unwrap());
        // SAFETY: `raw_str` is valid for `len` UTF-16 code units allocated by Windows.
        let units = unsafe { std::slice::from_raw_parts(raw_str, len as usize) };
        let end = units.iter().position(|&c| c == 0).unwrap_or(units.len());
        String::from_utf16(&units[..end]).unwrap()
    }

    #[test]
    fn pipe_security_descriptor_parses_sddl_and_rejects_invalid_input() {
        let security = PipeSecurityDescriptor::from_sddl(crate::WINDOWS_OUTPUT_PIPE_SDDL).unwrap();
        let attrs = security.security_attributes();
        assert_eq!(
            attrs.nLength,
            std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32
        );
        assert!(!attrs.lpSecurityDescriptor.is_null());
        assert_eq!(attrs.bInheritHandle, FALSE);
        assert_eq!(
            descriptor_dacl_sddl(attrs.lpSecurityDescriptor),
            crate::WINDOWS_OUTPUT_PIPE_SDDL
        );
        assert!(PipeSecurityDescriptor::from_sddl("not-a-valid-sddl").is_err());
    }

    #[tokio::test]
    async fn output_pipe_applies_protected_dacl_and_streams_bytes() {
        use std::io::Write;
        use tokio::io::AsyncReadExt;
        use windows_sys::Win32::Security::Authorization::{GetSecurityInfo, SE_KERNEL_OBJECT};
        use windows_sys::Win32::Security::DACL_SECURITY_INFORMATION;

        fn assert_send<T: Send>(value: T) -> T {
            value
        }

        let (mut server, mut writer) = assert_send(output_pipe()).await.unwrap();
        let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
        // SAFETY: `server` holds a valid kernel pipe handle with READ_CONTROL access.
        let status = unsafe {
            GetSecurityInfo(
                server.as_raw_handle(),
                SE_KERNEL_OBJECT,
                DACL_SECURITY_INFORMATION,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut sd,
            )
        };
        assert_eq!(status, 0, "GetSecurityInfo failed with error {status}");
        let owned_sd = PipeSecurityDescriptor(NonNull::new(sd).unwrap());
        assert_eq!(
            descriptor_dacl_sddl(owned_sd.0.as_ptr()),
            "D:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;FA;;;OW)"
        );

        writer.write_all(b"hello-pipe").unwrap();
        drop(writer);
        let mut received = Vec::new();
        server.read_to_end(&mut received).await.unwrap();
        assert_eq!(received, b"hello-pipe");
    }
}
