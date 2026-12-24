//! Terminal setup and the OSC 10/11 color query.

use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::time::{Duration, Instant};

use crossterm::cursor::SetCursorStyle;
use crossterm::event::{DisableMouseCapture, EnableMouseCapture};
use crossterm::execute;

use crate::palette::Rgb;

pub type Colors = (Option<Rgb>, Option<Rgb>);

/// Track capture separately from the event loop so panic and exit cleanup can release it.
pub(crate) struct MouseCapture {
    active: AtomicBool,
}

impl MouseCapture {
    pub(crate) const fn new() -> Self {
        Self {
            active: AtomicBool::new(false),
        }
    }

    pub(crate) fn is_active(&self) -> bool {
        self.active.load(Ordering::Relaxed)
    }

    pub(crate) fn enable(&self, out: &mut impl Write) -> io::Result<()> {
        // A partial write can enable reporting even when the command returns an error.
        self.active.store(true, Ordering::Relaxed);
        execute!(out, EnableMouseCapture)?;
        #[cfg(windows)]
        {
            // ConPTY needs SGR reports to translate mouse input into console records.
            out.write_all(b"\x1b[?1006h")?;
            out.flush()?;
        }
        Ok(())
    }

    pub(crate) fn disable(&self, out: &mut impl Write) -> io::Result<()> {
        if !self.active.load(Ordering::Relaxed) {
            // On Windows, Crossterm can only restore the mode after capture was enabled.
            return Ok(());
        }
        let result = execute!(out, DisableMouseCapture);
        #[cfg(windows)]
        let result = {
            // Reset the encoding even if restoring the console input mode failed.
            let encoding = out.write_all(b"\x1b[?1006l").and_then(|()| out.flush());
            result.and(encoding)
        };
        if result.is_err() {
            #[cfg(not(windows))]
            for sequence in [
                b"\x1b[?1006l",
                b"\x1b[?1015l",
                b"\x1b[?1003l",
                b"\x1b[?1002l",
                b"\x1b[?1000l",
            ] {
                let _ = out.write_all(sequence);
            }
            let _ = out.flush();
            // Keep capture marked active so later cleanup can retry.
            return result;
        }
        self.active.store(false, Ordering::Relaxed);
        Ok(())
    }
}

const REPLY_QUERY_WINDOW: Duration = Duration::from_secs(2);
const REPLY_ESC_TIMEOUT: Duration = Duration::from_millis(30);
const REPLY_BODY_TIMEOUT: Duration = Duration::from_millis(500);

/// Crossterm exposes OSC as Alt+] (or a split Esc then ]) followed by keys. Keep those replies
/// out of editors, including replies fragmented across event-loop iterations or arriving late.
#[derive(Default)]
pub struct ReplyFilter {
    pending: Vec<crossterm::event::KeyEvent>,
    pending_esc: Option<(crossterm::event::KeyEvent, Instant)>,
    pending_deadline: Option<Instant>,
    query_until: Option<Instant>,
    text: String,
    escape: bool,
}

impl ReplyFilter {
    /// Marks that an OSC 10/11 color query was just sent, enabling split `Esc`+`]` detection.
    pub fn expect_reply(&mut self, now: Instant) {
        self.query_until = Some(now + REPLY_QUERY_WINDOW);
    }

    pub fn has_pending(&self) -> bool {
        self.pending_esc.is_some() || !self.pending.is_empty()
    }

    /// Flushes any buffered ambiguous `Esc` or incomplete OSC prefix whose timeout has elapsed.
    pub fn flush_expired(&mut self, now: Instant) -> Vec<crossterm::event::KeyEvent> {
        if let Some((esc, deadline)) = self.pending_esc
            && now >= deadline
        {
            self.pending_esc = None;
            return vec![esc];
        }
        if !self.pending.is_empty()
            && self
                .pending_deadline
                .is_some_and(|deadline| now >= deadline)
        {
            self.text.clear();
            self.escape = false;
            self.pending_deadline = None;
            return std::mem::take(&mut self.pending);
        }
        Vec::new()
    }

    pub fn key(
        &mut self,
        key: crossterm::event::KeyEvent,
    ) -> (Vec<crossterm::event::KeyEvent>, Option<Colors>) {
        self.key_at(key, Instant::now())
    }

    pub fn key_at(
        &mut self,
        key: crossterm::event::KeyEvent,
        now: Instant,
    ) -> (Vec<crossterm::event::KeyEvent>, Option<Colors>) {
        use crossterm::event::{KeyCode, KeyModifiers};
        if self.pending.is_empty() {
            if let Some((esc, _)) = self.pending_esc.take() {
                if key.code == KeyCode::Char(']') && key.modifiers.is_empty() {
                    self.pending.push(esc);
                    self.pending.push(key);
                    self.text = "\x1b]".into();
                    self.pending_deadline = Some(now + REPLY_BODY_TIMEOUT);
                    return (vec![], None);
                }
                let (mut rest, colors) = self.key_at(key, now);
                let mut out = Vec::with_capacity(1 + rest.len());
                out.push(esc);
                out.append(&mut rest);
                return (out, colors);
            }
            if key.code == KeyCode::Char(']') && key.modifiers == KeyModifiers::ALT {
                self.pending.push(key);
                self.text = "\x1b]".into();
                self.pending_deadline = Some(now + REPLY_BODY_TIMEOUT);
                return (vec![], None);
            }
            if key.code == KeyCode::Esc
                && key.modifiers.is_empty()
                && self.query_until.is_some_and(|until| now <= until)
            {
                self.pending_esc = Some((key, now + REPLY_ESC_TIMEOUT));
                return (vec![], None);
            }
            return (vec![key], None);
        }
        self.pending_deadline = Some(now + REPLY_BODY_TIMEOUT);
        if self.pending.len() < 128 {
            self.pending.push(key);
        }
        if key.code == KeyCode::Esc {
            self.escape = true;
            return (vec![], None);
        }
        let end = (key.code == KeyCode::Char('g') && key.modifiers == KeyModifiers::CONTROL)
            || (key.code == KeyCode::Char('\\')
                && (key.modifiers == KeyModifiers::ALT || self.escape));
        self.escape = false;
        if end {
            self.text.push('\x07');
            let colors = parse_replies(self.text.as_bytes());
            self.pending.clear();
            self.text.clear();
            self.pending_deadline = None;
            return (vec![], Some(colors));
        }
        if let KeyCode::Char(ch) = key.code
            && !key
                .modifiers
                .intersects(KeyModifiers::ALT | KeyModifiers::CONTROL | KeyModifiers::SUPER)
        {
            if self.text.len() < 128 {
                self.text.push(ch);
            }
            let body = &self.text[2..];
            if ["10;", "11;"]
                .iter()
                .any(|prefix| prefix.starts_with(body) || body.starts_with(prefix))
            {
                return (vec![], None);
            }
        }
        self.text.clear();
        self.pending_deadline = None;
        (std::mem::take(&mut self.pending), None)
    }
}

pub fn reflow_cap(env: &dyn Fn(&str) -> Option<String>) -> usize {
    crate::capabilities::TerminalCapabilities::from_env_with(env).reflow_cap()
}

const SCROLL_UNKNOWN: u8 = 0;
const SCROLL_DISABLED: u8 = 1;
const SCROLL_ENABLED: u8 = 2;

/// Tracks DEC private mode `?1007` (alternate scroll) so exit restores the terminal's initial state.
#[derive(Default)]
pub struct AlternateScroll {
    initial: AtomicU8,
    dirty: AtomicBool,
}

impl AlternateScroll {
    pub const fn new() -> Self {
        Self {
            initial: AtomicU8::new(SCROLL_UNKNOWN),
            dirty: AtomicBool::new(false),
        }
    }

    pub fn set_initial(&self, enabled: Option<bool>) {
        let state = match enabled {
            Some(true) => SCROLL_ENABLED,
            Some(false) => SCROLL_DISABLED,
            None => SCROLL_UNKNOWN,
        };
        self.initial.store(state, Ordering::Relaxed);
    }

    pub fn disable(&self, out: &mut impl Write) -> io::Result<()> {
        if self.initial.load(Ordering::Relaxed) != SCROLL_ENABLED {
            return Ok(());
        }
        self.dirty.store(true, Ordering::Relaxed);
        out.write_all(b"\x1b[?1007l")?;
        out.flush()
    }

    pub fn restore(&self, out: &mut impl Write) -> io::Result<()> {
        if !self.dirty.load(Ordering::Relaxed) {
            return Ok(());
        }
        out.write_all(b"\x1b[?1007h")?;
        out.flush()?;
        self.dirty.store(false, Ordering::Relaxed);
        Ok(())
    }
}

/// Preserves the host terminal's cursor shape unless the TUI explicitly overrides it.
#[derive(Default)]
pub struct CursorShape {
    overridden: AtomicBool,
}

impl CursorShape {
    pub const fn new() -> Self {
        Self {
            overridden: AtomicBool::new(false),
        }
    }

    pub fn set(&self, out: &mut impl Write, style: SetCursorStyle) -> io::Result<()> {
        if !self.overridden.load(Ordering::Relaxed) && style == SetCursorStyle::DefaultUserShape {
            return Ok(());
        }
        execute!(out, style)?;
        self.overridden
            .store(style != SetCursorStyle::DefaultUserShape, Ordering::Relaxed);
        Ok(())
    }

    pub fn restore(&self, out: &mut impl Write) -> io::Result<()> {
        if !self.overridden.load(Ordering::Relaxed) {
            return Ok(());
        }
        execute!(out, SetCursorStyle::DefaultUserShape)?;
        self.overridden.store(false, Ordering::Relaxed);
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct StartupProbe {
    pub alternate_scroll: Option<bool>,
    pub keyboard_enhancement: bool,
}

/// Parses a DECRPM response (`CSI ? 1007 ; Ps $ y`) for alternate scroll mode.
pub fn parse_alternate_scroll_report(bytes: &[u8]) -> Option<bool> {
    bytes.windows(11).find_map(|window| match window {
        b"\x1b[?1007;1$y" | b"\x1b[?1007;3$y" => Some(true),
        b"\x1b[?1007;0$y" | b"\x1b[?1007;2$y" | b"\x1b[?1007;4$y" => Some(false),
        _ => None,
    })
}

fn has_csi_private_reply(bytes: &[u8], final_byte: u8, allow_semicolon: bool) -> bool {
    const MAX_CSI_PARAMS: usize = 64;
    bytes.windows(3).enumerate().any(|(idx, prefix)| {
        if prefix != b"\x1b[?" {
            return false;
        }
        let rest = &bytes[idx + 3..];
        let Some(end) = rest
            .iter()
            .take(MAX_CSI_PARAMS)
            .position(|byte| *byte == final_byte)
        else {
            return false;
        };
        end > 0
            && rest[..end]
                .iter()
                .all(|byte| byte.is_ascii_digit() || (allow_semicolon && *byte == b';'))
    })
}

/// Returns whether `bytes` contains a Kitty keyboard protocol query reply (`CSI ? <flags> u`).
pub fn parse_keyboard_enhancement_report(bytes: &[u8]) -> bool {
    has_csi_private_reply(bytes, b'u', false)
}

/// Returns whether `bytes` contains a primary device attributes (`CSI ? ... c`) reply.
pub fn has_primary_device_attributes(bytes: &[u8]) -> bool {
    has_csi_private_reply(bytes, b'c', true)
}

/// Returns whether `bytes` contains a complete Device Status Report (`CSI 0 n` / `CSI 3 n`) reply.
pub fn has_device_status_report(bytes: &[u8]) -> bool {
    bytes.windows(4).any(|w| w == b"\x1b[0n" || w == b"\x1b[3n")
}

#[cfg(unix)]
mod probe_unix {
    use std::io::{self, Write};
    use std::os::fd::{AsFd, AsRawFd, BorrowedFd};
    use std::time::{Duration, Instant};

    use super::{
        StartupProbe, has_device_status_report, has_primary_device_attributes,
        parse_alternate_scroll_report, parse_keyboard_enhancement_report,
    };

    const MAX_PROBE_BYTES: usize = 1024;
    const PROBE_TIMEOUT: Duration = Duration::from_millis(1500);
    const EXIT_DRAIN_TIMEOUT: Duration = Duration::from_millis(50);

    struct NonBlockingFd<'a> {
        fd: BorrowedFd<'a>,
        original_flags: libc::c_int,
    }

    impl<'a> NonBlockingFd<'a> {
        fn new(fd: BorrowedFd<'a>) -> io::Result<Self> {
            let raw = fd.as_raw_fd();
            let original_flags = unsafe { libc::fcntl(raw, libc::F_GETFL) };
            if original_flags == -1 {
                return Err(io::Error::last_os_error());
            }
            if unsafe { libc::fcntl(raw, libc::F_SETFL, original_flags | libc::O_NONBLOCK) } == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(Self { fd, original_flags })
        }
    }

    impl Drop for NonBlockingFd<'_> {
        fn drop(&mut self) {
            let _ = unsafe { libc::fcntl(self.fd.as_raw_fd(), libc::F_SETFL, self.original_flags) };
        }
    }

    fn poll_readable(fd: BorrowedFd<'_>, timeout: Duration) -> io::Result<bool> {
        let mut pfd = libc::pollfd {
            fd: fd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let timeout_ms = timeout.as_millis().min(libc::c_int::MAX as u128) as libc::c_int;
        let result = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
        if result > 0 {
            return Ok((pfd.revents & libc::POLLIN) != 0);
        }
        if result == 0 {
            return Ok(false);
        }
        let error = io::Error::last_os_error();
        if error.kind() == io::ErrorKind::Interrupted {
            return Ok(true);
        }
        Err(error)
    }

    fn read_available(guard: &NonBlockingFd<'_>, buf: &mut Vec<u8>) -> io::Result<bool> {
        let mut chunk = [0_u8; 256];
        while buf.len() < MAX_PROBE_BYTES {
            let max_read = chunk.len().min(MAX_PROBE_BYTES - buf.len());
            let count =
                unsafe { libc::read(guard.fd.as_raw_fd(), chunk.as_mut_ptr().cast(), max_read) };
            if count > 0 {
                buf.extend_from_slice(&chunk[..count as usize]);
                continue;
            }
            if count == 0 {
                return Ok(false);
            }
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            if error.kind() == io::ErrorKind::WouldBlock {
                return Ok(true);
            }
            return Err(error);
        }
        Ok(false)
    }

    fn read_probe_bytes(
        fd: BorrowedFd<'_>,
        out: &mut impl Write,
        timeout: Duration,
    ) -> io::Result<Vec<u8>> {
        out.write_all(b"\x1b[?u\x1b[?1007$p\x1b[c")?;
        out.flush()?;
        let guard = NonBlockingFd::new(fd)?;
        let deadline = Instant::now() + timeout;
        let mut buf = Vec::new();
        loop {
            let keep_reading = read_available(&guard, &mut buf)?;
            if has_primary_device_attributes(&buf) || !keep_reading {
                break;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() || !poll_readable(fd, remaining).unwrap_or(false) {
                break;
            }
        }
        Ok(buf)
    }

    /// Queries Kitty keyboard support and DECRQM `?1007` behind a single DA1 (`CSI c`) barrier.
    pub fn probe_startup_fd(
        fd: BorrowedFd<'_>,
        out: &mut impl Write,
        timeout: Duration,
    ) -> StartupProbe {
        let Ok(buf) = read_probe_bytes(fd, out, timeout) else {
            return StartupProbe::default();
        };
        StartupProbe {
            alternate_scroll: parse_alternate_scroll_report(&buf),
            keyboard_enhancement: parse_keyboard_enhancement_report(&buf),
        }
    }

    pub fn probe_startup(out: &mut impl Write) -> StartupProbe {
        match io::stdin().as_fd().try_clone_to_owned() {
            Ok(owned) => probe_startup_fd(owned.as_fd(), out, PROBE_TIMEOUT),
            Err(_) => StartupProbe::default(),
        }
    }

    /// Sends DSR (`CSI 5 n`) and drains in-flight mouse reports until `CSI 0 n` or `timeout`,
    /// so late SGR mouse sequences do not leak to the parent shell after leaving raw mode.
    pub fn drain_exit_reports_fd(
        fd: BorrowedFd<'_>,
        out: &mut impl Write,
        timeout: Duration,
    ) -> bool {
        if out.write_all(b"\x1b[5n").is_err() || out.flush().is_err() {
            return false;
        }
        let Ok(guard) = NonBlockingFd::new(fd) else {
            return false;
        };
        let deadline = Instant::now() + timeout;
        let mut buf = Vec::new();
        loop {
            let Ok(keep_reading) = read_available(&guard, &mut buf) else {
                return false;
            };
            if has_device_status_report(&buf) {
                return true;
            }
            // Keep only a small suffix so a burst of mouse reports cannot cap MAX_PROBE_BYTES.
            let keep = 8;
            if buf.len() > keep {
                let drain = buf.len() - keep;
                buf.drain(..drain);
            }
            if !keep_reading {
                return false;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() || !poll_readable(fd, remaining).unwrap_or(false) {
                return false;
            }
        }
    }

    pub fn drain_exit_reports(out: &mut impl Write) {
        if let Ok(owned) = io::stdin().as_fd().try_clone_to_owned() {
            let _ = drain_exit_reports_fd(owned.as_fd(), out, EXIT_DRAIN_TIMEOUT);
        }
    }
}

#[cfg(unix)]
pub use probe_unix::{drain_exit_reports, drain_exit_reports_fd, probe_startup, probe_startup_fd};

#[cfg(not(unix))]
pub fn drain_exit_reports(_out: &mut impl Write) {}

#[cfg(not(unix))]
pub fn probe_startup(_out: &mut impl Write) -> StartupProbe {
    StartupProbe {
        alternate_scroll: None,
        keyboard_enhancement: crossterm::terminal::supports_keyboard_enhancement().unwrap_or(false),
    }
}

/// Parses `rgb:R/G/B` with 1–4 hex digits per channel, as xterm reports.
fn parse_rgb(value: &str) -> Option<Rgb> {
    let channels: Vec<u8> = value
        .strip_prefix("rgb:")?
        .split('/')
        .map(|part| {
            let digits = u32::try_from(part.len())
                .ok()
                .filter(|d| (1..=4).contains(d))?;
            let raw = u32::from_str_radix(part, 16).ok()?;
            let max = (1u32 << (4 * digits)) - 1;
            Some(((raw * 255 + max / 2) / max) as u8)
        })
        .collect::<Option<_>>()?;
    match channels[..] {
        [r, g, b] => Some(Rgb(r, g, b)),
        _ => None,
    }
}

/// Extracts OSC 10 (foreground) and 11 (background) replies terminated by BEL or ST.
pub fn parse_replies(bytes: &[u8]) -> (Option<Rgb>, Option<Rgb>) {
    let text = String::from_utf8_lossy(bytes);
    let mut foreground = None;
    let mut background = None;
    for reply in text.split("\x1b]").skip(1) {
        let end = reply.find(['\x07', '\x1b']).unwrap_or(reply.len());
        let Some((code, value)) = reply[..end].split_once(';') else {
            continue;
        };
        match code {
            "10" => foreground = parse_rgb(value),
            "11" => background = parse_rgb(value),
            _ => {}
        }
    }
    (foreground, background)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn mouse_capture_cleanup_is_paired_and_retries_partial_failures() -> io::Result<()> {
        struct FailsAfter(usize);
        impl Write for FailsAfter {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                if self.0 == 0 {
                    return Err(io::Error::other("terminal disconnected"));
                }
                let count = self.0.min(bytes.len());
                self.0 -= count;
                Ok(count)
            }
            fn flush(&mut self) -> io::Result<()> {
                Err(io::Error::other("terminal disconnected"))
            }
        }

        let capture = MouseCapture::new();
        let mut output = Vec::new();
        capture.disable(&mut output)?;
        assert!(output.is_empty());
        assert!(capture.enable(&mut FailsAfter(8)).is_err());
        capture.disable(&mut output)?;
        assert!(output.windows(8).any(|bytes| bytes == b"\x1b[?1000l"));
        output.clear();
        capture.disable(&mut output)?;
        assert!(output.is_empty());

        capture.enable(&mut output)?;
        assert!(output.windows(8).any(|bytes| bytes == b"\x1b[?1006h"));
        assert!(capture.disable(&mut FailsAfter(8)).is_err());
        output.clear();
        capture.disable(&mut output)?;
        assert!(output.windows(8).any(|bytes| bytes == b"\x1b[?1006l"));
        output.clear();
        capture.disable(&mut output)?;
        assert!(output.is_empty());
        Ok(())
    }

    #[test]
    fn replies_with_bel_st_and_short_channels_parse() {
        let bytes = b"\x1b]10;rgb:d0d0/d0d0/d0d0\x07\x1b]11;rgb:1e/1e/1e\x1b\\\x1b[?62;22c";
        assert_eq!(
            parse_replies(bytes),
            (Some(Rgb(0xd0, 0xd0, 0xd0)), Some(Rgb(0x1e, 0x1e, 0x1e)))
        );
        assert_eq!(parse_rgb("rgb:f/8/0"), Some(Rgb(255, 136, 0)));
    }

    #[test]
    fn missing_or_malformed_replies_stay_unknown() {
        assert_eq!(parse_replies(b"\x1b[?62c"), (None, None));
        assert_eq!(parse_replies(b"\x1b]11;rgb:zz/00/00\x07"), (None, None));
    }

    #[test]
    fn dsr_detection_ignores_da1_and_partial_sequences() {
        assert!(!has_device_status_report(b"\x1b[?62;22c"));
        assert!(!has_device_status_report(b"\x1b[0"));
        assert!(has_device_status_report(b"\x1b[<35;10;12M\x1b[0n"));
        assert!(has_device_status_report(b"\x1b[3n"));
    }

    #[cfg(unix)]
    #[test]
    fn exit_dsr_drain_consumes_pending_mouse_reports_until_reply() -> io::Result<()> {
        use std::os::fd::{AsFd, FromRawFd, OwnedFd};
        let mut fds = [0 as libc::c_int; 2];
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        let reader = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        let mut writer = unsafe { std::fs::File::from_raw_fd(fds[1]) };
        writer.write_all(b"\x1b[<35;4;8M\x1b[<0;4;8m\x1b[?62c\x1b[0n")?;
        writer.flush()?;
        drop(writer);
        let mut out = Vec::new();
        assert!(drain_exit_reports_fd(
            reader.as_fd(),
            &mut out,
            Duration::from_millis(200)
        ));
        assert_eq!(out, b"\x1b[5n");
        Ok(())
    }

    #[test]
    fn reply_filter_handles_split_esc_bracket_without_swallowing_lone_esc() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let now = Instant::now();
        let mut filter = ReplyFilter::default();

        // Outside a query window, Esc passes through immediately.
        let esc = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
        let (keys, colors) = filter.key_at(esc, now);
        assert_eq!(keys, vec![esc]);
        assert_eq!(colors, None);

        // During a query window, split Esc + ']' + "10;rgb:ffff/0000/8080" + BEL is parsed.
        filter.expect_reply(now);
        assert_eq!(filter.key_at(esc, now).0, vec![]);
        assert!(filter.has_pending());
        assert_eq!(
            filter
                .key_at(
                    KeyEvent::new(KeyCode::Char(']'), KeyModifiers::NONE),
                    now + Duration::from_millis(5)
                )
                .0,
            vec![]
        );
        for ch in "10;rgb:ffff/0000/8080".chars() {
            let (out, colors) = filter.key_at(
                KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
                now + Duration::from_millis(10),
            );
            assert!(out.is_empty());
            assert_eq!(colors, None);
        }
        let (out, colors) = filter.key_at(
            KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL),
            now + Duration::from_millis(12),
        );
        assert!(out.is_empty());
        assert_eq!(colors, Some((Some(Rgb(255, 0, 128)), None)));

        // During a query window, a lone Esc flushes after REPLY_ESC_TIMEOUT.
        assert_eq!(
            filter.key_at(esc, now + Duration::from_millis(20)).0,
            vec![]
        );
        assert!(
            filter
                .flush_expired(now + Duration::from_millis(30))
                .is_empty()
        );
        assert_eq!(
            filter.flush_expired(now + Duration::from_millis(60)),
            vec![esc]
        );

        // During a query window, Esc followed by a normal key flushes both immediately.
        assert_eq!(
            filter.key_at(esc, now + Duration::from_millis(70)).0,
            vec![]
        );
        let k = KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE);
        let (out, _) = filter.key_at(k, now + Duration::from_millis(75));
        assert_eq!(out, vec![esc, k]);
    }

    #[test]
    fn reply_filter_tolerates_slow_fragmented_osc_body_without_leaking() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let now = Instant::now();
        let mut filter = ReplyFilter::default();

        let alt_bracket = KeyEvent::new(KeyCode::Char(']'), KeyModifiers::ALT);
        assert_eq!(filter.key_at(alt_bracket, now).0, vec![]);
        for ch in "11;rgb:1e1e/".chars() {
            let (out, colors) = filter.key_at(
                KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
                now + Duration::from_millis(5),
            );
            assert!(out.is_empty());
            assert_eq!(colors, None);
        }
        assert!(
            filter
                .flush_expired(now + Duration::from_millis(255))
                .is_empty(),
            "slow mid-OSC pause leaked buffered reply bytes"
        );
        for ch in "2f2f/3a3a".chars() {
            let (out, colors) = filter.key_at(
                KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
                now + Duration::from_millis(260),
            );
            assert!(out.is_empty());
            assert_eq!(colors, None);
        }
        let (out, colors) = filter.key_at(
            KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL),
            now + Duration::from_millis(265),
        );
        assert!(out.is_empty());
        assert_eq!(colors, Some((None, Some(Rgb(0x1e, 0x2f, 0x3a)))));

        let plain = KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE);
        assert_eq!(
            filter.key_at(plain, now + Duration::from_millis(270)),
            (vec![plain], None)
        );
        let start = now + Duration::from_millis(300);
        assert_eq!(filter.key_at(alt_bracket, start).0, vec![]);
        assert_eq!(
            filter.flush_expired(start + REPLY_BODY_TIMEOUT),
            vec![alt_bracket]
        );
    }
}
