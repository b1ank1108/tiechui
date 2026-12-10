use std::collections::VecDeque;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};
use serde_json::json;
use tiechui_protocol::app::ResumeMode;
use tiechui_protocol::workspace::{
    TerminalAttached, TerminalCreateParams, TerminalExit, TerminalOutput,
};

use crate::ports::{clean_path, resolve_existing_prefix};
use crate::{Result, Sink, lock};

const KEEP: usize = 64 << 10;
const MAX_PENDING_ESCAPE: usize = 4 << 10;

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum EscapeState {
    #[default]
    Ground,
    Escape,
    EscapeIntermediate,
    Csi,
    Osc,
    OscEsc,
    StringSeq,
    StringEsc,
}

fn is_ignored_c0(byte: u8) -> bool {
    byte < 0x20 && !matches!(byte, 0x18 | 0x1A | 0x1B)
}

fn step_from_escape(byte: u8) -> EscapeState {
    match byte {
        b'[' => EscapeState::Csi,
        b']' => EscapeState::Osc,
        b'P' | b'X' | b'^' | b'_' => EscapeState::StringSeq,
        0x20..=0x2F => EscapeState::EscapeIntermediate,
        0x1B => EscapeState::Escape,
        b if is_ignored_c0(b) => EscapeState::Escape,
        _ => EscapeState::Ground,
    }
}

fn step_escape_intermediate(byte: u8) -> EscapeState {
    if (0x20..=0x2F).contains(&byte) || is_ignored_c0(byte) {
        EscapeState::EscapeIntermediate
    } else if byte == 0x1B {
        EscapeState::Escape
    } else {
        EscapeState::Ground
    }
}

fn step_csi(byte: u8) -> EscapeState {
    if (0x20..=0x3F).contains(&byte) || is_ignored_c0(byte) {
        EscapeState::Csi
    } else if byte == 0x1B {
        EscapeState::Escape
    } else {
        EscapeState::Ground
    }
}

fn step_osc(byte: u8) -> EscapeState {
    if matches!(byte, 0x07 | 0x18 | 0x1A) {
        EscapeState::Ground
    } else if byte == 0x1B {
        EscapeState::OscEsc
    } else {
        EscapeState::Osc
    }
}

fn step_string_seq(byte: u8) -> EscapeState {
    if matches!(byte, 0x18 | 0x1A) {
        EscapeState::Ground
    } else if byte == 0x1B {
        EscapeState::StringEsc
    } else {
        EscapeState::StringSeq
    }
}

impl EscapeState {
    fn step(self, byte: u8) -> Self {
        match self {
            Self::Ground => {
                if byte == 0x1B {
                    Self::Escape
                } else {
                    Self::Ground
                }
            }
            Self::Escape => step_from_escape(byte),
            Self::EscapeIntermediate => step_escape_intermediate(byte),
            Self::Csi => step_csi(byte),
            Self::Osc => step_osc(byte),
            Self::StringSeq => step_string_seq(byte),
            Self::OscEsc | Self::StringEsc => {
                if byte == b'\\' {
                    Self::Ground
                } else {
                    step_from_escape(byte)
                }
            }
        }
    }
}

fn skip_partial_leading_escape(bytes: &[u8], mut state: EscapeState) -> usize {
    if state == EscapeState::Ground {
        return 0;
    }
    for (idx, &byte) in bytes.iter().enumerate() {
        state = state.step(byte);
        if state == EscapeState::Ground {
            return idx + 1;
        }
    }
    bytes.len()
}

fn unterminated_escape_start(bytes: &[u8]) -> Option<usize> {
    let mut state = EscapeState::Ground;
    let mut esc_start = None;
    for (idx, &byte) in bytes.iter().enumerate() {
        let prev = state;
        state = prev.step(byte);
        if prev == EscapeState::Ground && state != EscapeState::Ground {
            esc_start = Some(idx);
        } else if state == EscapeState::Ground {
            esc_start = None;
        }
    }
    if state == EscapeState::Ground {
        None
    } else {
        esc_start
    }
}

#[derive(Default)]
struct Output {
    buffer: VecDeque<u8>,
    head_state: EscapeState,
    /// Bytes sent so far.
    seq: u64,
    exit: Option<i32>,
}

impl Output {
    fn append(&mut self, data: &str) {
        self.buffer.extend(data.as_bytes());
        let excess = self.buffer.len().saturating_sub(KEEP);
        for byte in self.buffer.drain(..excess) {
            self.head_state = self.head_state.step(byte);
        }
        self.seq += data.len() as u64;
    }

    fn full_slice(&self) -> (String, u64) {
        let bytes: Vec<u8> = self.buffer.iter().copied().collect();
        let after_esc = skip_partial_leading_escape(&bytes, self.head_state);
        // The kept bytes may start inside a character.
        let start = after_esc
            + bytes[after_esc..]
                .iter()
                .position(|byte| byte & 0xC0 != 0x80)
                .unwrap_or(bytes.len() - after_esc);
        let end =
            unterminated_escape_start(&bytes[start..]).map_or(bytes.len(), |offset| start + offset);
        let trimmed_tail = (bytes.len() - end) as u64;
        (
            String::from_utf8_lossy(&bytes[start..end]).into_owned(),
            self.seq.saturating_sub(trimmed_tail),
        )
    }

    fn slice_delta(&self, since_seq: u64) -> Option<String> {
        if since_seq == self.seq {
            return Some(String::new());
        }
        if since_seq > self.seq {
            return None;
        }
        let oldest_seq = self.seq.saturating_sub(self.buffer.len() as u64);
        if since_seq < oldest_seq {
            return None;
        }
        let offset = usize::try_from(since_seq - oldest_seq).ok()?;
        if self.buffer.get(offset).is_none_or(|b| b & 0xC0 == 0x80) {
            return None;
        }
        let bytes: Vec<u8> = self.buffer.iter().skip(offset).copied().collect();
        String::from_utf8(bytes).ok()
    }
}

pub(crate) struct Terminal {
    cwd: PathBuf,
    shell: String,
    resume_token: String,
    master: Mutex<Option<Box<dyn MasterPty + Send>>>,
    writer: Mutex<Box<dyn Write + Send>>,
    child: Mutex<Box<dyn Child + Send + Sync>>,
    output: Arc<Mutex<Output>>,
}

fn size(cols: u16, rows: u16) -> PtySize {
    PtySize {
        rows: rows.max(1),
        cols: cols.max(1),
        pixel_width: 0,
        pixel_height: 0,
    }
}

/// ConPTY asks where the cursor is before the shell starts and waits for the answer.
const STARTUP_QUERY: &[u8] = b"\x1b[6n";

/// Removes the startup query from the front of the output. `None` means the bytes so
/// far could still be the query; `Some(true)` means it was removed and needs an answer.
fn startup_query(pending: &mut Vec<u8>) -> Option<bool> {
    if pending.len() < STARTUP_QUERY.len() && STARTUP_QUERY.starts_with(pending) {
        return None;
    }
    let found = pending.starts_with(STARTUP_QUERY);
    if found {
        pending.drain(..STARTUP_QUERY.len());
    }
    Some(found)
}

fn complete_utf8(bytes: &[u8]) -> usize {
    match std::str::from_utf8(bytes) {
        Ok(_) => bytes.len(),
        Err(error) if error.error_len().is_none() => error.valid_up_to(),
        Err(_) => bytes.len(),
    }
}

/// The longest prefix that is whole UTF-8 and ends outside an unterminated escape
/// sequence (up to `MAX_PENDING_ESCAPE`), leaving split sequences for the next read.
fn complete(bytes: &[u8]) -> usize {
    let utf8_end = complete_utf8(bytes);
    match unterminated_escape_start(&bytes[..utf8_end]) {
        Some(esc_start) if bytes.len() - esc_start <= MAX_PENDING_ESCAPE => esc_start,
        _ => utf8_end,
    }
}

fn build_command(
    spec: &crate::shell::ResolvedShell,
    params: &TerminalCreateParams,
) -> CommandBuilder {
    let mut command = CommandBuilder::new(&spec.path);
    command.args(&spec.args);
    command.cwd(&params.cwd);
    command.env("TERM", "xterm-256color");
    command.env("COLORTERM", "truecolor");
    for (key, value) in &spec.env {
        command.env(key, value);
    }
    if let Some(env) = &params.env {
        for (key, value) in env {
            command.env(key, value);
        }
    }
    command
}

impl Terminal {
    pub(crate) fn spawn(
        params: &TerminalCreateParams,
        configured_shell: Option<&str>,
        resume_token: String,
        sink: Sink,
    ) -> Result<Arc<Self>> {
        let pair = native_pty_system().openpty(size(params.cols, params.rows))?;
        // Shells inherit an ignore-Ctrl+C flag from launchers such as CI agents and
        // services, which leaves `\x03` in the pseudoconsole interrupting nothing.
        #[cfg(windows)]
        // SAFETY: a null handler only clears this process's inherited ignore flag.
        unsafe {
            windows_sys::Win32::System::Console::SetConsoleCtrlHandler(None, 0);
        }
        let (primary, fallback) = crate::shell::resolve_shell(configured_shell);
        let (child, launched_name) = match pair.slave.spawn_command(build_command(&primary, params))
        {
            Ok(child) => (child, primary.name),
            Err(_) if primary != fallback => (
                pair.slave.spawn_command(build_command(&fallback, params))?,
                fallback.name,
            ),
            Err(err) => return Err(err.into()),
        };
        drop(pair.slave);
        let mut reader = pair.master.try_clone_reader()?;
        let terminal = Arc::new(Self {
            cwd: resolve_existing_prefix(&clean_path(Path::new(&params.cwd))),
            shell: launched_name,
            resume_token,
            writer: Mutex::new(pair.master.take_writer()?),
            master: Mutex::new(Some(pair.master)),
            child: Mutex::new(child),
            output: Arc::default(),
        });
        let id = params.id.clone();
        let output = terminal.output.clone();
        let weak = Arc::downgrade(&terminal);
        #[cfg(windows)]
        {
            let weak = weak.clone();
            std::thread::spawn(move || {
                while let Some(terminal) = weak.upgrade() {
                    let exited = lock(&terminal.child)
                        .try_wait()
                        .map_or(true, |status| status.is_some());
                    if exited {
                        // ConPTY retains its output pipe until the pseudoconsole closes.
                        let master = lock(&terminal.master).take();
                        drop(master);
                        break;
                    }
                    drop(terminal);
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
            });
        }
        std::thread::spawn(move || {
            let mut chunk = [0; 8192];
            let mut pending = Vec::new();
            // Clients attach late or more than once, so the server answers the query
            // and keeps it out of the replay; later queries still reach the client.
            let mut startup = cfg!(windows);
            while let Ok(n @ 1..) = reader.read(&mut chunk) {
                pending.extend_from_slice(&chunk[..n]);
                if startup {
                    let Some(found) = startup_query(&mut pending) else {
                        continue;
                    };
                    startup = false;
                    if found && let Some(terminal) = weak.upgrade() {
                        // A new pseudoconsole starts at the top left.
                        let _ = terminal.write(b"\x1b[1;1R");
                    }
                    if pending.is_empty() {
                        continue;
                    }
                }
                let end = complete(&pending);
                if end == 0 {
                    continue;
                }
                let data = String::from_utf8_lossy(&pending[..end]).into_owned();
                pending.drain(..end);
                let mut output = lock(&output);
                output.append(&data);
                // Sent under the lock, so `attached` falls between two notifications.
                sink(
                    "terminal/output",
                    json!(TerminalOutput {
                        id: id.clone(),
                        seq: output.seq,
                        data,
                    }),
                );
            }
            if !pending.is_empty() {
                let data = String::from_utf8_lossy(&pending).into_owned();
                let mut output = lock(&output);
                output.append(&data);
                sink(
                    "terminal/output",
                    json!(TerminalOutput {
                        id: id.clone(),
                        seq: output.seq,
                        data,
                    }),
                );
            }
            let code = weak.upgrade().map_or(0, |terminal| {
                lock(&terminal.child)
                    .wait()
                    .map_or(-1, |status| status.exit_code() as i32)
            });
            lock(&output).exit = Some(code);
            sink("terminal/exit", json!(TerminalExit { id, code }));
        });
        Ok(terminal)
    }

    pub(crate) fn attached_since(
        &self,
        resume_token: Option<&str>,
        since_seq: Option<u64>,
    ) -> TerminalAttached {
        let output = lock(&self.output);
        let delta = match (resume_token, since_seq) {
            (Some(token), Some(since)) if token == self.resume_token => output.slice_delta(since),
            _ => None,
        };
        match delta {
            Some(buffer) => TerminalAttached {
                buffer,
                seq: output.seq,
                exit: output.exit,
                shell: Some(self.shell.clone()),
                mode: Some(ResumeMode::Delta),
                resume_token: Some(self.resume_token.clone()),
            },
            None => {
                let (buffer, seq) = output.full_slice();
                TerminalAttached {
                    buffer,
                    seq,
                    exit: output.exit,
                    shell: Some(self.shell.clone()),
                    mode: Some(ResumeMode::Full),
                    resume_token: Some(self.resume_token.clone()),
                }
            }
        }
    }

    #[cfg(all(test, windows))]
    pub(crate) fn attached(&self) -> TerminalAttached {
        self.attached_since(None, None)
    }

    pub(crate) fn write(&self, data: &[u8]) -> Result<()> {
        let mut writer = lock(&self.writer);
        writer.write_all(data)?;
        Ok(writer.flush()?)
    }

    pub(crate) fn resize(&self, cols: u16, rows: u16) -> Result<()> {
        let master = lock(&self.master);
        if let Some(master) = master.as_ref() {
            master.resize(size(cols, rows))?;
        }
        Ok(())
    }

    pub(crate) fn is_alive(&self) -> bool {
        lock(&self.output).exit.is_none()
    }

    pub(crate) fn cwd(&self) -> &Path {
        &self.cwd
    }

    pub(crate) fn kill(&self) {
        let mut child = lock(&self.child);
        if child.kill().is_ok() {
            let _ = child.wait();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_leading_cursor_query_is_answered_and_removed() {
        let mut pending = b"\x1b[".to_vec();
        assert_eq!(startup_query(&mut pending), None);
        pending.extend_from_slice(b"6nprompt$ ");
        assert_eq!(startup_query(&mut pending), Some(true));
        assert_eq!(pending, b"prompt$ ");
        for output in [&b"prompt\x1b[6n"[..], b"\x1b[31m", b"\x1b[?25l"] {
            let mut pending = output.to_vec();
            assert_eq!(startup_query(&mut pending), Some(false));
            assert_eq!(pending, output);
        }
    }

    #[test]
    fn terminal_resume_delta_slices_utf8_and_falls_back_on_overflow() {
        let mut out = Output::default();
        out.append("hello ");
        assert_eq!(out.seq, 6);
        assert_eq!(out.slice_delta(6).as_deref(), Some(""));
        assert_eq!(out.slice_delta(0).as_deref(), Some("hello "));
        assert_eq!(out.slice_delta(7), None);

        out.append("世界\n");
        let mid_seq = out.seq;
        assert_eq!(out.slice_delta(6).as_deref(), Some("世界\n"));
        // Byte 7 is inside the 3-byte UTF-8 sequence for '世', so it must fall back to full.
        assert_eq!(out.slice_delta(7), None);

        out.append("TICK1\n");
        assert_eq!(out.slice_delta(mid_seq).as_deref(), Some("TICK1\n"));

        // Overflow the 64 KiB ring past `mid_seq`.
        let big = "a".repeat(KEEP + 128);
        out.append(&big);
        assert_eq!(out.slice_delta(mid_seq), None);
        let tail_start = out.seq - 16;
        assert_eq!(
            out.slice_delta(tail_start).as_deref(),
            Some("aaaaaaaaaaaaaaaa")
        );
    }

    #[test]
    fn full_buffer_skips_partial_leading_csi_osc_dcs_and_trims_unterminated_tail() {
        let mut out = Output::default();
        let osc = "\x1b]8;;https://example.com/very/long/url\x07CLICK\x1b]8;;\x07\r\n";
        out.append(osc);
        out.append(&"x".repeat(KEEP - osc.len() + 10));
        let (buf, seq) = out.full_slice();
        assert_eq!(seq, out.seq);
        assert!(
            buf.starts_with("CLICK\x1b]8;;\x07\r\n"),
            "expected OSC prefix skipped, got: {:?}",
            &buf[..buf.len().min(60)]
        );

        let mut out_st = Output::default();
        let osc_st = "\x1b]8;;https://example.com/st-path\x1b\\LINK\x1b]8;;\x1b\\\r\n";
        out_st.append(osc_st);
        out_st.append(&"y".repeat(KEEP - osc_st.len() + 12));
        let (buf_st, _) = out_st.full_slice();
        assert!(
            buf_st.starts_with("LINK\x1b]8;;\x1b\\\r\n"),
            "expected ST-terminated OSC skipped, got: {:?}",
            &buf_st[..buf_st.len().min(60)]
        );

        let mut out_csi = Output::default();
        let csi = "\x1b[38;2;255;128;64mCOLORED\x1b[0m\r\n";
        out_csi.append(csi);
        out_csi.append(&"z".repeat(KEEP - csi.len() + 8));
        let (buf_csi, _) = out_csi.full_slice();
        assert!(
            buf_csi.starts_with("COLORED\x1b[0m\r\n"),
            "expected CSI skipped, got: {:?}",
            &buf_csi[..buf_csi.len().min(60)]
        );

        let mut out_dcs = Output::default();
        let dcs = "\x1bP1$rpayload\x07more\x1b\\AFTER_DCS\r\n";
        out_dcs.append(dcs);
        out_dcs.append(&"w".repeat(KEEP - dcs.len() + 6));
        let (buf_dcs, _) = out_dcs.full_slice();
        assert!(
            buf_dcs.starts_with("AFTER_DCS\r\n"),
            "expected DCS skipped, got: {:?}",
            &buf_dcs[..buf_dcs.len().min(60)]
        );

        let mut out_tail = Output::default();
        out_tail.append("hello\x1b[38;5;196");
        let (buf_tail, seq_tail) = out_tail.full_slice();
        assert_eq!(buf_tail, "hello");
        assert_eq!(seq_tail, 5);
        out_tail.append("mRED\x1b[0m");
        assert_eq!(
            out_tail.slice_delta(seq_tail).as_deref(),
            Some("\x1b[38;5;196mRED\x1b[0m")
        );
    }

    #[test]
    fn complete_holds_unterminated_escape_for_live_stream_without_dropping() {
        assert_eq!(complete(b"hello\x1b[31m"), 10);
        assert_eq!(complete(b"hello\x1b[31"), 5);
        assert_eq!(complete(b"hello\x1b]8;;https://ex"), 5);
        assert_eq!(complete(b"hello\x1b]8;;https://ex\x1b"), 5);
        assert_eq!(complete(b"hello\x1b]8;;https://ex\x1b\\"), 22);
        assert_eq!(complete(b"hello\x1b]8;;https://ex\x07"), 21);
        assert_eq!(complete(b"hello\x1bP1$r"), 5);
        assert_eq!(complete(b"hello\x1b(B"), 8);
        assert_eq!(complete(b"hello\x1b("), 5);
        assert_eq!(complete(b"hello\x1b7"), 7);
    }

    #[cfg(windows)]
    #[test]
    fn ctrl_c_interrupts_the_foreground_program_under_a_launcher_that_ignores_it() {
        use std::time::{Duration, Instant};

        // SAFETY: a null handler only sets this process's ignore flag, as CI agents do.
        unsafe { windows_sys::Win32::System::Console::SetConsoleCtrlHandler(None, 1) };
        let params = TerminalCreateParams {
            id: "ctrl-c".into(),
            cwd: std::env::temp_dir().to_string_lossy().into_owned(),
            cols: 120,
            rows: 30,
            env: None,
        };
        let terminal =
            Terminal::spawn(&params, Some("cmd"), "t:test:1".into(), Arc::new(|_, _| {})).unwrap();
        let wait_for = |needle: &str| {
            let deadline = Instant::now() + Duration::from_secs(20);
            while !terminal.attached().buffer.contains(needle) {
                let buffer = terminal.attached().buffer;
                assert!(Instant::now() < deadline, "no {needle:?} in {buffer:?}");
                std::thread::sleep(Duration::from_millis(50));
            }
        };
        terminal.write(b"ping -t 127.0.0.1\r").unwrap();
        wait_for("TTL=");
        terminal.write(b"\x03").unwrap();
        std::thread::sleep(Duration::from_secs(1));
        // cmd reads this line only once ping exits; the empty substring keeps the
        // typed text from matching.
        terminal
            .write(b"echo ping%COMSPEC:~0,0%-stopped\r")
            .unwrap();
        wait_for("ping-stopped");
        terminal.kill();
    }
}
