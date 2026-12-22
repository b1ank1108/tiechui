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
    let mut i = 0;
    while i < bytes.len() {
        let byte = bytes[i];
        if byte == 0x1B
            && let Some(end) = stop_partial_at_esc(bytes, i, state)
        {
            return end;
        }
        state = state.step(byte);
        i += 1;
        if state == EscapeState::Ground {
            return i;
        }
    }
    bytes.len()
}

fn stop_partial_at_esc(bytes: &[u8], idx: usize, state: EscapeState) -> Option<usize> {
    match state {
        EscapeState::Ground => None,
        EscapeState::Escape
        | EscapeState::EscapeIntermediate
        | EscapeState::Csi
        | EscapeState::OscEsc
        | EscapeState::StringEsc => Some(idx),
        EscapeState::Osc | EscapeState::StringSeq => {
            if bytes.get(idx + 1) == Some(&b'\\') {
                Some(idx + 2)
            } else if idx + 1 < bytes.len() {
                Some(idx)
            } else {
                Some(bytes.len())
            }
        }
    }
}

fn strip_device_queries(input: &str) -> String {
    let bytes = input.as_bytes();
    if !bytes.contains(&0x1B) {
        return input.to_owned();
    }
    let mut out = String::with_capacity(input.len());
    let mut copy_from = 0;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != 0x1B {
            i += 1;
            continue;
        }
        match scan_escape_at(bytes, i) {
            Some((end, true)) => {
                out.push_str(&input[copy_from..i]);
                copy_from = end;
                i = end;
            }
            Some((end, false)) => i = end,
            None => break,
        }
    }
    out.push_str(&input[copy_from..]);
    out
}

fn scan_escape_at(bytes: &[u8], start: usize) -> Option<(usize, bool)> {
    let next = *bytes.get(start + 1)?;
    match next {
        b'[' => scan_csi_at(bytes, start),
        b']' => scan_osc_at(bytes, start),
        b'P' => scan_dcs_at(bytes, start),
        b'Z' => Some((start + 2, true)),
        0x1B => Some((start + 1, false)),
        _ => Some((start + 2, false)),
    }
}

fn scan_csi_at(bytes: &[u8], start: usize) -> Option<(usize, bool)> {
    let mut i = start + 2;
    let param_start = i;
    while i < bytes.len() && (0x30..=0x3F).contains(&bytes[i]) {
        i += 1;
    }
    let param_end = i;
    while i < bytes.len() && (0x20..=0x2F).contains(&bytes[i]) {
        i += 1;
    }
    let inter_end = i;
    let final_byte = *bytes.get(i)?;
    if final_byte == 0x1B {
        return Some((i, false));
    }
    if !(0x40..=0x7E).contains(&final_byte) {
        return Some((i + 1, false));
    }
    let strip = is_csi_device_query(
        &bytes[param_start..param_end],
        &bytes[param_end..inter_end],
        final_byte,
    );
    Some((i + 1, strip))
}

fn is_csi_device_query(params: &[u8], intermediates: &[u8], final_byte: u8) -> bool {
    if intermediates == b"$" {
        return matches!(final_byte, b'p' | b'w');
    }
    if !intermediates.is_empty() {
        return false;
    }
    is_plain_csi_query(params, final_byte)
}

fn is_plain_csi_query(params: &[u8], final_byte: u8) -> bool {
    match final_byte {
        b'n' | b'c' => true,
        b't' => is_xtwinops_query(params),
        b'S' => is_xtsmgraphics_query(params),
        _ => is_prefixed_csi_query(params, final_byte),
    }
}

fn is_prefixed_csi_query(params: &[u8], final_byte: u8) -> bool {
    match final_byte {
        b'q' => params.starts_with(b">"),
        b'm' => params.starts_with(b"?"),
        b'u' => params == b"?",
        b'x' => matches!(params, b"" | b"0" | b"1"),
        _ => false,
    }
}

fn is_xtwinops_query(params: &[u8]) -> bool {
    let first = params.split(|&b| b == b';').next().unwrap_or(b"");
    matches!(
        first,
        b"11" | b"13" | b"14" | b"15" | b"16" | b"18" | b"19" | b"20" | b"21"
    )
}

fn is_xtsmgraphics_query(params: &[u8]) -> bool {
    let Some(rest) = params.strip_prefix(b"?") else {
        return false;
    };
    matches!(rest.split(|&b| b == b';').nth(1), Some(b"1" | b"4"))
}

fn scan_osc_at(bytes: &[u8], start: usize) -> Option<(usize, bool)> {
    let payload_start = start + 2;
    let mut i = payload_start;
    while i < bytes.len() {
        match bytes[i] {
            0x07 => {
                return Some((i + 1, is_osc_device_query(&bytes[payload_start..i])));
            }
            0x1B => {
                let next = *bytes.get(i + 1)?;
                if next == b'\\' {
                    return Some((i + 2, is_osc_device_query(&bytes[payload_start..i])));
                }
                return Some((i, false));
            }
            0x18 | 0x1A => return Some((i + 1, false)),
            _ => i += 1,
        }
    }
    None
}

fn is_osc_device_query(payload: &[u8]) -> bool {
    let Some(sep) = payload.iter().position(|&b| b == b';') else {
        return false;
    };
    let code = &payload[..sep];
    let rest = &payload[sep + 1..];
    match code {
        b"10" | b"11" | b"12" | b"13" | b"14" | b"15" | b"16" | b"17" | b"18" | b"19" => {
            rest.split(|&b| b == b';').any(|part| part == b"?")
        }
        b"4" => rest
            .split(|&b| b == b';')
            .skip(1)
            .step_by(2)
            .any(|part| part == b"?"),
        b"52" => rest.split(|&b| b == b';').nth(1) == Some(b"?"),
        _ => false,
    }
}

fn scan_dcs_at(bytes: &[u8], start: usize) -> Option<(usize, bool)> {
    let payload_start = start + 2;
    let mut i = payload_start;
    while i < bytes.len() {
        match bytes[i] {
            0x1B => {
                let next = *bytes.get(i + 1)?;
                if next == b'\\' {
                    let payload = &bytes[payload_start..i];
                    let strip = payload.starts_with(b"+q") || payload.starts_with(b"$q");
                    return Some((i + 2, strip));
                }
                return Some((i, false));
            }
            0x18 | 0x1A => return Some((i + 1, false)),
            _ => i += 1,
        }
    }
    None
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

    fn full_buffer(&self) -> String {
        let bytes: Vec<u8> = self.buffer.iter().copied().collect();
        let after_esc = skip_partial_leading_escape(&bytes, self.head_state);
        // The kept bytes may start inside a character.
        let start = after_esc
            + bytes[after_esc..]
                .iter()
                .position(|byte| byte & 0xC0 != 0x80)
                .unwrap_or(bytes.len() - after_esc);
        let raw = String::from_utf8_lossy(&bytes[start..]);
        strip_device_queries(&raw)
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
        let raw = String::from_utf8(bytes).ok()?;
        Some(strip_device_queries(&raw))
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

/// The longest prefix that is whole UTF-8, leaving a split character for the next read.
fn complete(bytes: &[u8]) -> usize {
    let mut offset = 0;
    while offset < bytes.len() {
        match std::str::from_utf8(&bytes[offset..]) {
            Ok(_) => return bytes.len(),
            Err(error) => match error.error_len() {
                None => return offset + error.valid_up_to(),
                Some(len) => offset += error.valid_up_to() + len,
            },
        }
    }
    bytes.len()
}

fn publish_output_chunk(output: &Mutex<Output>, sink: &Sink, id: &str, data: String) {
    let mut output = lock(output);
    output.append(&data);
    sink(
        "terminal/output",
        json!(TerminalOutput {
            id: id.to_owned(),
            seq: output.seq,
            data,
        }),
    );
}

fn publish_exit(output: &Mutex<Output>, sink: &Sink, id: String, code: i32) {
    let mut output = lock(output);
    output.exit = Some(code);
    sink("terminal/exit", json!(TerminalExit { id, code }));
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

fn handle_startup_query(
    pending: &mut Vec<u8>,
    startup: &mut bool,
    weak: &std::sync::Weak<Terminal>,
) -> bool {
    if !*startup {
        return true;
    }
    let Some(found) = startup_query(pending) else {
        return false;
    };
    *startup = false;
    if found && let Some(terminal) = weak.upgrade() {
        // A new pseudoconsole starts at the top left.
        let _ = terminal.write(b"\x1b[1;1R");
    }
    !pending.is_empty()
}

fn drive_pty_reader(
    mut reader: Box<dyn Read + Send>,
    output: Arc<Mutex<Output>>,
    sink: Sink,
    id: String,
    weak: std::sync::Weak<Terminal>,
) {
    let mut chunk = [0; 8192];
    let mut pending = Vec::new();
    // Clients attach late or more than once, so the server answers the query
    // and keeps it out of the replay; later queries still reach the client.
    let mut startup = cfg!(windows);
    while let Ok(n @ 1..) = reader.read(&mut chunk) {
        pending.extend_from_slice(&chunk[..n]);
        if !handle_startup_query(&mut pending, &mut startup, &weak) {
            continue;
        }
        let end = complete(&pending);
        if end == 0 {
            continue;
        }
        let data = String::from_utf8_lossy(&pending[..end]).into_owned();
        pending.drain(..end);
        publish_output_chunk(&output, &sink, &id, data);
    }
    if !pending.is_empty() {
        let data = String::from_utf8_lossy(&pending).into_owned();
        publish_output_chunk(&output, &sink, &id, data);
    }
    let code = weak.upgrade().map_or(0, |terminal| {
        lock(&terminal.child)
            .wait()
            .map_or(-1, |status| status.exit_code() as i32)
    });
    publish_exit(&output, &sink, id, code);
}

fn spawn_configured_shell(
    slave: &dyn portable_pty::SlavePty,
    configured_shell: Option<&str>,
    params: &TerminalCreateParams,
) -> Result<(Box<dyn portable_pty::Child + Send + Sync>, String)> {
    let (primary, fallback) = crate::shell::resolve_shell(configured_shell);
    match slave.spawn_command(build_command(&primary, params)) {
        Ok(child) => Ok((child, primary.name)),
        Err(_) if primary != fallback => Ok((
            slave.spawn_command(build_command(&fallback, params))?,
            fallback.name,
        )),
        Err(err) => Err(err.into()),
    }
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
        let (child, launched_name) =
            spawn_configured_shell(&*pair.slave, configured_shell, params)?;
        drop(pair.slave);
        let reader = pair.master.try_clone_reader()?;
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
        std::thread::spawn(move || drive_pty_reader(reader, output, sink, id, weak));
        Ok(terminal)
    }

    pub(crate) fn attached_since_with<R>(
        &self,
        resume_token: Option<&str>,
        since_seq: Option<u64>,
        emit: impl FnOnce(TerminalAttached) -> R,
    ) -> R {
        let output = lock(&self.output);
        let delta = match (resume_token, since_seq) {
            (Some(token), Some(since)) if token == self.resume_token => output.slice_delta(since),
            _ => None,
        };
        let attached = match delta {
            Some(buffer) => TerminalAttached {
                buffer,
                seq: output.seq,
                exit: output.exit,
                shell: Some(self.shell.clone()),
                mode: Some(ResumeMode::Delta),
                resume_token: Some(self.resume_token.clone()),
            },
            None => TerminalAttached {
                buffer: output.full_buffer(),
                seq: output.seq,
                exit: output.exit,
                shell: Some(self.shell.clone()),
                mode: Some(ResumeMode::Full),
                resume_token: Some(self.resume_token.clone()),
            },
        };
        emit(attached)
    }

    pub(crate) fn attached_since(
        &self,
        resume_token: Option<&str>,
        since_seq: Option<u64>,
    ) -> TerminalAttached {
        self.attached_since_with(resume_token, since_seq, |attached| attached)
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
    fn full_buffer_skips_partial_leading_csi_osc_dcs_and_preserves_unterminated_tail() {
        let mut out = Output::default();
        let osc = "\x1b]8;;https://example.com/very/long/url\x07CLICK\x1b]8;;\x07\r\n";
        out.append(osc);
        out.append(&"x".repeat(KEEP - osc.len() + 10));
        let buf = out.full_buffer();
        assert!(
            buf.starts_with("CLICK\x1b]8;;\x07\r\n"),
            "expected OSC prefix skipped, got: {:?}",
            &buf[..buf.len().min(60)]
        );

        let mut out_st = Output::default();
        let osc_st = "\x1b]8;;https://example.com/st-path\x1b\\LINK\x1b]8;;\x1b\\\r\n";
        out_st.append(osc_st);
        out_st.append(&"y".repeat(KEEP - osc_st.len() + 12));
        let buf_st = out_st.full_buffer();
        assert!(
            buf_st.starts_with("LINK\x1b]8;;\x1b\\\r\n"),
            "expected ST-terminated OSC skipped, got: {:?}",
            &buf_st[..buf_st.len().min(60)]
        );

        let mut out_csi = Output::default();
        let csi = "\x1b[38;2;255;128;64mCOLORED\x1b[0m\r\n";
        out_csi.append(csi);
        out_csi.append(&"z".repeat(KEEP - csi.len() + 8));
        let buf_csi = out_csi.full_buffer();
        assert!(
            buf_csi.starts_with("COLORED\x1b[0m\r\n"),
            "expected CSI skipped, got: {:?}",
            &buf_csi[..buf_csi.len().min(60)]
        );

        let mut out_dcs = Output::default();
        let dcs = "\x1bP1$rpayload\x07more\x1b\\AFTER_DCS\r\n";
        out_dcs.append(dcs);
        out_dcs.append(&"w".repeat(KEEP - dcs.len() + 6));
        let buf_dcs = out_dcs.full_buffer();
        assert!(
            buf_dcs.starts_with("AFTER_DCS\r\n"),
            "expected DCS skipped, got: {:?}",
            &buf_dcs[..buf_dcs.len().min(60)]
        );

        let mut out_tail = Output::default();
        out_tail.append("hello\x1b[38;5;196");
        let buf_tail = out_tail.full_buffer();
        let seq_tail = out_tail.seq;
        assert_eq!(buf_tail, "hello\x1b[38;5;196");
        assert_eq!(seq_tail, 15);
        out_tail.append("mRED\x1b[0m");
        let continuation = out_tail.slice_delta(seq_tail).unwrap();
        assert_eq!(continuation, "mRED\x1b[0m");
        assert_eq!(
            format!("{buf_tail}{continuation}"),
            "hello\x1b[38;5;196mRED\x1b[0m"
        );
    }

    #[test]
    fn complete_only_splits_incomplete_utf8_and_never_holds_escapes() {
        assert_eq!(complete(b"hello\x1b[31"), 9);
        assert_eq!(complete(b"hello\x1b]8;;https://ex"), 20);
        assert_eq!(complete(b"hello\x1bP1$r"), 10);
        let partial_utf8 = b"hello\xe4\xb8";
        assert_eq!(complete(partial_utf8), 5);
    }

    #[test]
    fn complete_skips_earlier_invalid_utf8_without_releasing_trailing_incomplete_sequence() {
        let decode_chunks = |chunks: &[&[u8]]| -> String {
            let mut pending = Vec::new();
            let mut out = String::new();
            for chunk in chunks {
                pending.extend_from_slice(chunk);
                let ready = complete(&pending);
                if ready > 0 {
                    out.push_str(&String::from_utf8_lossy(&pending[..ready]));
                    pending.drain(..ready);
                }
            }
            if !pending.is_empty() {
                out.push_str(&String::from_utf8_lossy(&pending));
            }
            out
        };

        assert_eq!(complete(b"\xff\xe4\xb8"), 1);
        assert_eq!(complete(b"\xe4\xb8\xff"), 3);
        assert_eq!(complete(b"\xff"), 1);
        assert_eq!(decode_chunks(&[b"\xff\xe4\xb8", b"\xad"]), "\u{FFFD}中");
        assert_eq!(
            decode_chunks(&[b"a\xffb\xfe\xf0\x9f\x98", b"\x80z"]),
            "a\u{FFFD}b\u{FFFD}\u{1f600}z"
        );
    }

    #[test]
    fn skip_partial_leading_escape_stops_at_new_esc_and_preserves_complete_sequences() {
        assert_eq!(
            skip_partial_leading_escape(b"12\x1b[31mRED", EscapeState::Csi),
            2
        );
        assert_eq!(
            skip_partial_leading_escape(b"\x1b[32mGREEN", EscapeState::Escape),
            0
        );
        assert_eq!(
            skip_partial_leading_escape(b" \x1b[33mY", EscapeState::EscapeIntermediate),
            1
        );
        assert_eq!(
            skip_partial_leading_escape(b"payload\x1b[34mB", EscapeState::Osc),
            7
        );
        assert_eq!(
            skip_partial_leading_escape(b"payload\x1b\\AFTER", EscapeState::Osc),
            9
        );
        assert_eq!(
            skip_partial_leading_escape(b"payload\x1b[35mM", EscapeState::StringSeq),
            7
        );
        assert_eq!(
            skip_partial_leading_escape(b"payload\x1b\\AFTER", EscapeState::StringSeq),
            9
        );
        assert_eq!(
            skip_partial_leading_escape(b"\x1b[36mC", EscapeState::OscEsc),
            0
        );

        let mut out = Output::default();
        let leading = "\x1b[38;2\x1b[31mRED\x1b[0m\r\n";
        out.append(leading);
        out.append(&"a".repeat(KEEP - leading.len() + 3));
        let buf = out.full_buffer();
        assert!(
            buf.starts_with("\x1b[31mRED\x1b[0m\r\n"),
            "new ESC sequence should be preserved, got: {:?}",
            &buf[..buf.len().min(40)]
        );
    }

    #[test]
    fn replay_strips_device_queries_and_preserves_state_sequences() {
        let mut out = Output::default();
        let keep_prefix = "\x1b[38;2;255;128;64mCOLOR\x1b[0m\x1b[1;1H\x1b[?25l\x1b[?2026h\
            \x1b[>1u\x1b[<u\x1b[u\x1b[2 q\x1b[8;24;80t\
            \x1b]0;title?\x07\x1b]2;what?\x1b\\\x1b]8;;https://example.com/?a=1\x07\
            \x1b]11;rgb:0000/0000/0000\x07\x1b]52;c;YWJj\x07\x1bP1$r0m\x1b\\";
        out.append(keep_prefix);
        let mark = out.seq;

        let queries = concat!(
            "\x1b[6n",
            "\x1b[5n",
            "\x1b[?6n",
            "\x1b[?996n",
            "\x1b[c",
            "\x1b[0c",
            "\x1b[>c",
            "\x1b[>0c",
            "\x1b[=0c",
            "\x1b[>0q",
            "\x1b[?2026$p",
            "\x1b[4$p",
            "\x1b[?u",
            "\x1b[14t",
            "\x1b[18t",
            "\x1b[21t",
            "\x1b[?1;1;0S",
            "\x1b[?2;4;0S",
            "\x1b[?4m",
            "\x1b[0x",
            "\x1b[1$w",
            "\x1b]4;0;?\x07",
            "\x1b]10;?\x07",
            "\x1b]11;?\x1b\\",
            "\x1b]12;?\x07",
            "\x1b]52;c;?\x07",
            "\x1bP+q544e\x1b\\",
            "\x1bP$qm\x1b\\",
            "\x1bZ",
        );
        out.append(queries);
        out.append("SPLIT:\x1b[6");
        out.append("nOK\x1b]11;");
        out.append("?\x07TAIL\x1b[38;5;196");

        assert_eq!(
            out.full_buffer(),
            format!("{keep_prefix}SPLIT:OKTAIL\x1b[38;5;196")
        );
        assert_eq!(
            out.slice_delta(mark).as_deref(),
            Some("SPLIT:OKTAIL\x1b[38;5;196")
        );
    }

    #[derive(Debug)]
    enum AttachTestFrame {
        Output(u64),
        Exit,
        Attach(u64, Option<i32>),
    }

    fn assert_attach_order(log: &[AttachTestFrame], idx: usize, seq: u64, exit: Option<i32>) {
        for before in &log[..idx] {
            match *before {
                AttachTestFrame::Output(s) => assert!(s <= seq, "output {s} > attach {seq}"),
                AttachTestFrame::Exit => assert!(exit.is_some(), "exit preceded attach exit=None"),
                AttachTestFrame::Attach(_, _) => {}
            }
        }
        for after in &log[idx + 1..] {
            if let AttachTestFrame::Output(s) = *after {
                assert!(s > seq, "stale output {s} <= attach {seq} after attach");
            }
        }
    }

    #[test]
    fn attach_snapshot_and_broadcast_ordering_never_interleaves() {
        let output = Arc::new(Mutex::new(Output::default()));
        let frames = Arc::new(Mutex::new(Vec::<AttachTestFrame>::new()));
        let sink_frames = Arc::clone(&frames);
        let sink: Sink = Arc::new(move |method, params| {
            let mut log = lock(&sink_frames);
            match method {
                "terminal/output" => {
                    log.push(AttachTestFrame::Output(params["seq"].as_u64().unwrap()));
                }
                "terminal/exit" => log.push(AttachTestFrame::Exit),
                _ => {}
            }
        });

        std::thread::scope(|scope| {
            let writer_out = Arc::clone(&output);
            let writer_sink = Arc::clone(&sink);
            scope.spawn(move || {
                for i in 0..200 {
                    publish_output_chunk(&writer_out, &writer_sink, "t", format!("line-{i}\n"));
                }
                publish_exit(&writer_out, &writer_sink, "t".into(), 0);
            });

            for _ in 0..100 {
                let state = lock(&output);
                lock(&frames).push(AttachTestFrame::Attach(state.seq, state.exit));
                drop(state);
                std::thread::yield_now();
            }
        });

        let log = lock(&frames);
        for (idx, frame) in log.iter().enumerate() {
            if let AttachTestFrame::Attach(seq, exit) = *frame {
                assert_attach_order(&log, idx, seq, exit);
            }
        }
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

#[cfg(test)]
mod proptests {
    use proptest::prelude::*;

    use super::*;

    fn config() -> ProptestConfig {
        ProptestConfig {
            cases: 256,
            failure_persistence: None,
            ..ProptestConfig::default()
        }
    }

    const RAW_BYTE_ATOMS: &[&[u8]] = &[
        b"a",
        b"hello ",
        b"\r\n",
        "中".as_bytes(),
        "世界".as_bytes(),
        "🚀".as_bytes(),
        b"\x1b[31m",
        b"\x1b[38;2;255;128;64m",
        b"\x1b[38;5;196",
        b"m",
        b"\x1b[6n",
        b"\x1b[?2026$p",
        b"\x1b]8;;https://example.com/\x07",
        b"\x1b]11;?\x1b\\",
        b"\x1b]0;\xe6\xa0\x87\xe9\xa2\x98",
        b"\x07",
        b"\x1b\\",
        b"\x1bP1$rpayload\x1b\\",
        b"\x1bP+q544e\x1b\\",
        b"\x1bP1$r",
        b"\x1b(B",
        b"\x1b(",
        b"B",
        b"\x1b",
        b"\x1bZ",
        b"\x18",
        b"\x1a",
        b"\x08",
        b"\xff",
        b"\xfe",
        b"\x80",
        b"\xc0\xaf",
        b"\xe4\xb8",
        b"\xf0\x9f\x98",
        b"\xed\xa0\x80",
    ];

    const MIXED_STR_ATOMS: &[&str] = &[
        "a",
        "中",
        "🚀",
        "\r\n",
        "\x1b[31m",
        "\x1b[38;2;255;128;64m",
        "\x1b[38;5;196",
        "m",
        "\x1b[6n",
        "\x1b[?2026$p",
        "\x1b]8;;https://example.com/p\x07",
        "\x1b]2;标题\x1b\\",
        "\x1b]8;;https://example.com/",
        "\x1b]11;?\x07",
        "\x07",
        "\x1b\\",
        "\x1bP1$rpay\x1b\\",
        "\x1bP+q544e\x1b\\",
        "\x1bP1$r",
        "\x1b(B",
        "\x1b(",
        "B",
        "\x1b",
        "\x1bZ",
        "\x18",
        "\x1a",
        "\x08",
    ];

    // Atoms whose arbitrary concatenations cannot form CSI/OSC/DCS/ESC-Z device queries.
    const QUERY_FREE_ATOMS: &[&str] = &[
        "a",
        "b",
        "中",
        "🚀",
        "\r\n",
        "\x1b[31m",
        "\x1b[38;2;255;128;64m",
        "\x1b[38;5;196",
        "m",
        "\x1b]8;;https://ex/p\x07",
        "\x1b]2;标题\x1b\\",
        "\x1b]8;;https://ex/",
        "\x07",
        "\x1b\\",
        "\x1bP1$rpay\x1b\\",
        "\x1bP1$r",
        "\x1b(B",
        "\x1b(",
        "B",
        "\x1b",
        "\x18",
        "\x1a",
        "\x08",
    ];

    fn raw_byte_stream() -> impl Strategy<Value = Vec<u8>> {
        prop::collection::vec(prop::sample::select(RAW_BYTE_ATOMS), 0..70).prop_map(|parts| {
            let mut bytes = Vec::new();
            for part in parts {
                bytes.extend_from_slice(part);
            }
            bytes
        })
    }

    fn str_from_atoms(
        atoms: &'static [&'static str],
        len: std::ops::Range<usize>,
    ) -> impl Strategy<Value = String> {
        prop::collection::vec(prop::sample::select(atoms), len)
            .prop_map(|parts| parts.into_iter().collect())
    }

    fn feed_pty_bytes(bytes: &[u8], cuts: &[usize]) -> (String, Output, usize) {
        let mut pending = Vec::new();
        let mut decoded = String::new();
        let mut out = Output::default();
        let mut max_held = 0;
        let mut prev = 0;

        let mut push_chunk = |chunk: &[u8]| {
            pending.extend_from_slice(chunk);
            let end = complete(&pending);
            assert!(end <= pending.len());
            max_held = max_held.max(pending.len() - end);
            if end > 0 {
                let data = String::from_utf8_lossy(&pending[..end]).into_owned();
                pending.drain(..end);
                out.append(&data);
                decoded.push_str(&data);
            }
        };

        for &cut in cuts {
            let clamped = cut.min(bytes.len());
            if clamped > prev {
                push_chunk(&bytes[prev..clamped]);
                prev = clamped;
            }
        }
        if prev < bytes.len() {
            push_chunk(&bytes[prev..]);
        }
        if !pending.is_empty() {
            let data = String::from_utf8_lossy(&pending).into_owned();
            out.append(&data);
            decoded.push_str(&data);
        }
        (decoded, out, max_held)
    }

    fn append_in_chunks(stream: &str, raw_cuts: &[usize]) -> Output {
        let mut cuts: Vec<usize> = raw_cuts
            .iter()
            .map(|c| {
                let mut pos = c % (stream.len() + 1);
                while pos > 0 && !stream.is_char_boundary(pos) {
                    pos -= 1;
                }
                pos
            })
            .collect();
        cuts.sort_unstable();
        cuts.dedup();
        let mut out = Output::default();
        let mut prev = 0;
        for cut in cuts {
            if cut > prev {
                out.append(&stream[prev..cut]);
                prev = cut;
            }
        }
        if prev < stream.len() {
            out.append(&stream[prev..]);
        }
        out
    }

    fn escape_state_of(bytes: &[u8]) -> EscapeState {
        bytes
            .iter()
            .fold(EscapeState::Ground, |state, &byte| state.step(byte))
    }

    fn replay_start_in_stream(stream: &str, out: &Output) -> usize {
        let dropped = stream.len().saturating_sub(KEEP);
        let kept = &stream.as_bytes()[dropped..];
        let after_esc = skip_partial_leading_escape(kept, out.head_state);
        let rel_start = after_esc
            + kept[after_esc..]
                .iter()
                .position(|byte| byte & 0xC0 != 0x80)
                .unwrap_or(kept.len() - after_esc);
        dropped + rel_start
    }

    proptest! {
        #![proptest_config(config())]

        #[test]
        fn complete_and_output_are_invariant_to_arbitrary_byte_chunking(
            mut bytes in raw_byte_stream(),
            overflow in any::<bool>(),
            raw_cuts in prop::collection::vec(any::<usize>(), 0..24),
            probe_offsets in prop::collection::vec(any::<usize>(), 0..16),
        ) {
            if overflow {
                bytes.extend(std::iter::repeat_n(b'x', KEEP));
            }
            let mut cuts: Vec<usize> = raw_cuts
                .into_iter()
                .map(|c| c % (bytes.len() + 1))
                .collect();
            cuts.sort_unstable();

            let (whole_decoded, whole_out, whole_held) = feed_pty_bytes(&bytes, &[]);
            let (chunked_decoded, chunked_out, chunked_held) = feed_pty_bytes(&bytes, &cuts);

            prop_assert!(whole_held <= 3);
            prop_assert!(chunked_held <= 3);
            prop_assert_eq!(&whole_decoded, &String::from_utf8_lossy(&bytes));
            prop_assert_eq!(&whole_decoded, &chunked_decoded);
            prop_assert_eq!(whole_out.seq, chunked_out.seq);
            prop_assert_eq!(whole_out.seq, whole_decoded.len() as u64);
            prop_assert_eq!(whole_out.full_buffer(), chunked_out.full_buffer());

            prop_assert_eq!(whole_out.slice_delta(whole_out.seq), Some(String::new()));
            prop_assert_eq!(whole_out.slice_delta(whole_out.seq + 1), None);
            prop_assert_eq!(
                whole_out.slice_delta(0),
                chunked_out.slice_delta(0),
            );

            let oldest_seq = whole_out.seq.saturating_sub(whole_out.buffer.len() as u64);
            for raw_off in probe_offsets {
                let since = (raw_off % (whole_decoded.len() + 3)) as u64;
                let whole_delta = whole_out.slice_delta(since);
                let chunked_delta = chunked_out.slice_delta(since);
                prop_assert_eq!(&whole_delta, &chunked_delta);
                if since > whole_out.seq || since < oldest_seq {
                    prop_assert_eq!(whole_delta, None);
                } else if !whole_decoded.is_char_boundary(since as usize) {
                    prop_assert_eq!(whole_delta, None);
                }
            }
        }

        #[test]
        fn full_buffer_starts_outside_partial_escapes_and_on_utf8_boundaries(
            head in str_from_atoms(MIXED_STR_ATOMS, 1..40),
            tail in str_from_atoms(MIXED_STR_ATOMS, 0..20),
            overflow in any::<bool>(),
            cut_offset_raw in 0usize..512,
            cuts in prop::collection::vec(any::<usize>(), 0..16),
        ) {
            let mut stream = head.clone();
            if overflow {
                let cut_offset = cut_offset_raw % (head.len() + 16).max(1);
                let filler_len = (KEEP + cut_offset).saturating_sub(head.len() + tail.len());
                stream.extend(std::iter::repeat_n('x', filler_len));
            }
            stream.push_str(&tail);

            let mut whole = Output::default();
            whole.append(&stream);
            let chunked = append_in_chunks(&stream, &cuts);

            prop_assert_eq!(whole.seq, stream.len() as u64);
            prop_assert_eq!(whole.seq, chunked.seq);
            prop_assert!(whole.head_state == chunked.head_state);
            prop_assert_eq!(whole.full_buffer(), chunked.full_buffer());

            let dropped = stream.len().saturating_sub(KEEP);
            let expected_head_state = escape_state_of(&stream.as_bytes()[..dropped]);
            prop_assert!(whole.head_state == expected_head_state);

            let abs_start = replay_start_in_stream(&stream, &whole);
            prop_assert!(stream.is_char_boundary(abs_start));

            if abs_start < stream.len() {
                let state_before = escape_state_of(&stream.as_bytes()[..abs_start]);
                let starts_fresh_esc = stream.as_bytes()[abs_start] == 0x1B
                    && !(matches!(state_before, EscapeState::Osc | EscapeState::StringSeq)
                        && (abs_start + 1 >= stream.len()
                            || stream.as_bytes()[abs_start + 1] == b'\\'));
                prop_assert!(
                    state_before == EscapeState::Ground || starts_fresh_esc,
                    "replay started mid-escape at abs_start={abs_start} (dropped={dropped})"
                );
            }

            prop_assert_eq!(
                whole.full_buffer(),
                strip_device_queries(&stream[abs_start..]),
            );
        }

        #[test]
        fn full_buffer_plus_slice_delta_reconstructs_stream(
            head in str_from_atoms(QUERY_FREE_ATOMS, 1..40),
            overflow_before_snap in any::<bool>(),
            cut_offset_raw in 0usize..256,
            suffix1 in str_from_atoms(QUERY_FREE_ATOMS, 0..25),
            suffix2 in str_from_atoms(QUERY_FREE_ATOMS, 0..25),
            overflow_after_snap in any::<bool>(),
            cuts in prop::collection::vec(any::<usize>(), 0..16),
        ) {
            let mut prefix = head.clone();
            if overflow_before_snap {
                let cut_offset = cut_offset_raw % (head.len() + 16).max(1);
                let filler_len = (KEEP + cut_offset).saturating_sub(head.len());
                prefix.extend(std::iter::repeat_n('x', filler_len));
            }
            let mut full_suffix2 = suffix2;
            if overflow_after_snap {
                full_suffix2.extend(std::iter::repeat_n('y', KEEP + 16));
            }

            let mut out = append_in_chunks(&prefix, &cuts);
            let snap_fb = out.full_buffer();
            let snap_seq = out.seq;
            let snap_len = prefix.len();

            prop_assert!(prefix.ends_with(&snap_fb));
            let snap_start = snap_len - snap_fb.len();
            prop_assert!(prefix.is_char_boundary(snap_start));

            out.append(&suffix1);
            let mid_seq = out.seq;
            let delta1 = out.slice_delta(snap_seq);
            prop_assert_eq!(delta1.as_deref(), Some(suffix1.as_str()));

            out.append(&full_suffix2);
            let full_stream = format!("{prefix}{suffix1}{full_suffix2}");
            prop_assert_eq!(out.seq, full_stream.len() as u64);

            let oldest_seq = out.seq.saturating_sub(out.buffer.len() as u64);
            if snap_seq < oldest_seq {
                prop_assert_eq!(out.slice_delta(snap_seq), None);
            } else {
                let delta2 = out.slice_delta(mid_seq);
                prop_assert_eq!(delta2.as_deref(), Some(full_suffix2.as_str()));
                let combined = out.slice_delta(snap_seq);
                let expected_combined = format!("{suffix1}{full_suffix2}");
                prop_assert_eq!(combined.as_deref(), Some(expected_combined.as_str()));
                let reconstructed = format!("{snap_fb}{}{}", delta1.unwrap(), delta2.unwrap());
                prop_assert!(full_stream.ends_with(&reconstructed));
                prop_assert_eq!(full_stream.len() - reconstructed.len(), snap_start);
            }
        }
    }
}
