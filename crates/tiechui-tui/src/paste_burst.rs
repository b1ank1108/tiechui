//! Deterministic paste-burst state machine for terminals without bracketed paste.

use std::time::{Duration, Instant};

const PASTE_BURST_MIN_CHARS: u16 = 3;

pub const PASTE_BURST_CHAR_INTERVAL: Duration = Duration::from_millis(8);
pub const PASTE_ENTER_SUPPRESS_WINDOW: Duration = Duration::from_millis(120);

#[cfg(not(windows))]
pub const PASTE_BURST_ACTIVE_IDLE_TIMEOUT: Duration = Duration::from_millis(8);
#[cfg(windows)]
pub const PASTE_BURST_ACTIVE_IDLE_TIMEOUT: Duration = Duration::from_millis(60);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CharDecision {
    BeginBuffer { retro_chars: u16 },
    BufferAppend,
    RetainFirstChar,
    BeginBufferFromPending,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FlushResult {
    Paste(String),
    Typed(char),
    None,
}

#[derive(Debug, Clone, Default)]
pub struct PasteBurst {
    last_plain_char_time: Option<Instant>,
    consecutive_plain_char_burst: u16,
    burst_window_until: Option<Instant>,
    buffer: String,
    active: bool,
    pending_first_char: Option<(char, Instant)>,
}

fn within(now: Instant, earlier: Instant, limit: Duration) -> bool {
    now.checked_duration_since(earlier)
        .is_some_and(|elapsed| elapsed <= limit)
}

fn exceeded(now: Instant, earlier: Instant, limit: Duration) -> bool {
    now.checked_duration_since(earlier)
        .is_some_and(|elapsed| elapsed > limit)
}

impl PasteBurst {
    pub fn recommended_flush_delay() -> Duration {
        PASTE_BURST_CHAR_INTERVAL + Duration::from_millis(1)
    }

    pub fn recommended_active_flush_delay() -> Duration {
        PASTE_BURST_ACTIVE_IDLE_TIMEOUT + Duration::from_millis(1)
    }

    pub fn on_plain_char(&mut self, ch: char, now: Instant) -> CharDecision {
        self.note_plain_char(now);
        if self.active {
            self.extend_window(now);
            return CharDecision::BufferAppend;
        }
        if let Some((held, held_at)) = self.pending_first_char
            && within(now, held_at, PASTE_BURST_CHAR_INTERVAL)
        {
            self.active = true;
            self.pending_first_char = None;
            self.buffer.push(held);
            self.extend_window(now);
            return CharDecision::BeginBufferFromPending;
        }
        if self.consecutive_plain_char_burst >= PASTE_BURST_MIN_CHARS {
            return CharDecision::BeginBuffer {
                retro_chars: self.consecutive_plain_char_burst.saturating_sub(1),
            };
        }
        self.pending_first_char = Some((ch, now));
        CharDecision::RetainFirstChar
    }

    pub fn on_plain_char_no_hold(&mut self, now: Instant) -> Option<CharDecision> {
        self.note_plain_char(now);
        if self.active {
            self.extend_window(now);
            return Some(CharDecision::BufferAppend);
        }
        if self.consecutive_plain_char_burst >= 2 {
            return Some(CharDecision::BeginBuffer {
                retro_chars: self.consecutive_plain_char_burst.saturating_sub(1),
            });
        }
        None
    }

    fn note_plain_char(&mut self, now: Instant) {
        self.consecutive_plain_char_burst = self.recent_plain_char_count(now).saturating_add(1);
        self.last_plain_char_time = Some(now);
    }

    pub fn begin_with_retro_grabbed(&mut self, grabbed: String, now: Instant) {
        if !grabbed.is_empty() {
            self.buffer.push_str(&grabbed);
        }
        self.active = true;
        self.extend_window(now);
    }

    pub fn append_char_to_buffer(&mut self, ch: char, now: Instant) {
        self.buffer.push(ch);
        self.extend_window(now);
    }

    pub fn append_control_char_if_active(&mut self, ch: char, now: Instant) -> bool {
        if !self.is_active() {
            return false;
        }
        if let Some((held, _)) = self.pending_first_char.take() {
            self.buffer.push(held);
        }
        self.active = true;
        self.buffer.push(ch);
        self.last_plain_char_time = Some(now);
        self.extend_window(now);
        true
    }

    pub fn flush_if_due(&mut self, now: Instant) -> FlushResult {
        let timeout = if self.is_active_internal() {
            PASTE_BURST_ACTIVE_IDLE_TIMEOUT
        } else {
            PASTE_BURST_CHAR_INTERVAL
        };
        let timed_out = self
            .last_plain_char_time
            .is_some_and(|last| exceeded(now, last, timeout));
        if timed_out {
            self.flush_pending()
        } else {
            FlushResult::None
        }
    }

    pub fn flush_pending(&mut self) -> FlushResult {
        if self.is_active_internal() {
            self.active = false;
            self.last_plain_char_time = None;
            self.consecutive_plain_char_burst = 0;
            FlushResult::Paste(std::mem::take(&mut self.buffer))
        } else if let Some((ch, _)) = self.pending_first_char.take() {
            FlushResult::Typed(ch)
        } else {
            FlushResult::None
        }
    }

    pub fn flush_before_modified_input(&mut self) -> Option<String> {
        if !self.is_active() {
            return None;
        }
        self.active = false;
        let mut out = std::mem::take(&mut self.buffer);
        if let Some((ch, _)) = self.pending_first_char.take() {
            out.push(ch);
        }
        Some(out)
    }

    pub fn newline_should_insert_instead_of_submit(&self, now: Instant) -> bool {
        self.is_active() || self.in_burst_window(now)
    }

    fn in_burst_window(&self, now: Instant) -> bool {
        self.burst_window_until.is_some_and(|until| now <= until)
    }

    pub fn recent_plain_char_count(&self, now: Instant) -> u16 {
        if self
            .last_plain_char_time
            .is_some_and(|last| within(now, last, PASTE_BURST_CHAR_INTERVAL))
        {
            self.consecutive_plain_char_burst
        } else {
            0
        }
    }

    pub fn extend_window(&mut self, now: Instant) {
        self.burst_window_until = Some(now + PASTE_ENTER_SUPPRESS_WINDOW);
    }

    pub fn clear_window_after_non_char(&mut self) {
        self.consecutive_plain_char_burst = 0;
        self.last_plain_char_time = None;
        self.burst_window_until = None;
        self.active = false;
        self.pending_first_char = None;
    }

    pub fn clear_after_explicit_paste(&mut self) {
        self.clear_window_after_non_char();
        self.buffer.clear();
    }

    pub fn is_active(&self) -> bool {
        self.is_active_internal() || self.pending_first_char.is_some()
    }

    fn is_active_internal(&self) -> bool {
        self.active || !self.buffer.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_held_char_flushes_as_typed_after_interval() {
        let mut burst = PasteBurst::default();
        let t0 = Instant::now();
        assert_eq!(burst.on_plain_char('a', t0), CharDecision::RetainFirstChar);
        assert!(burst.is_active());
        assert_eq!(
            burst.flush_if_due(t0 + Duration::from_millis(4)),
            FlushResult::None
        );
        assert_eq!(
            burst.flush_if_due(t0 + PasteBurst::recommended_flush_delay()),
            FlushResult::Typed('a')
        );
        assert!(!burst.is_active());
    }

    #[test]
    fn rapid_multiline_burst_folds_enter_and_tab_into_single_paste() {
        let mut burst = PasteBurst::default();
        let t0 = Instant::now();
        assert_eq!(burst.on_plain_char('a', t0), CharDecision::RetainFirstChar);
        let t1 = t0 + Duration::from_millis(1);
        assert_eq!(
            burst.on_plain_char('b', t1),
            CharDecision::BeginBufferFromPending
        );
        burst.append_char_to_buffer('b', t1);
        let t2 = t0 + Duration::from_millis(2);
        assert!(burst.append_control_char_if_active('\r', t2));
        let t3 = t0 + Duration::from_millis(3);
        assert_eq!(burst.on_plain_char('c', t3), CharDecision::BufferAppend);
        burst.append_char_to_buffer('c', t3);
        let t4 = t0 + Duration::from_millis(4);
        assert!(burst.append_control_char_if_active('\t', t4));
        let t5 = t0 + Duration::from_millis(5);
        assert_eq!(burst.on_plain_char('d', t5), CharDecision::BufferAppend);
        burst.append_char_to_buffer('d', t5);

        let flush_at = t5 + PasteBurst::recommended_active_flush_delay();
        assert_eq!(
            burst.flush_if_due(flush_at),
            FlushResult::Paste("ab\rc\td".into())
        );
        assert!(!burst.is_active());
        assert!(burst.newline_should_insert_instead_of_submit(flush_at));
        assert!(!burst.newline_should_insert_instead_of_submit(
            t5 + PASTE_ENTER_SUPPRESS_WINDOW + Duration::from_millis(1)
        ));
    }

    #[test]
    fn no_hold_path_triggers_retro_grab_on_second_fast_char() {
        let mut burst = PasteBurst::default();
        let t0 = Instant::now();
        assert_eq!(burst.on_plain_char_no_hold(t0), None);
        assert_eq!(
            burst.recent_plain_char_count(t0 + Duration::from_millis(2)),
            1
        );
        assert_eq!(
            burst.recent_plain_char_count(t0 + Duration::from_millis(20)),
            0
        );

        let t1 = t0 + Duration::from_millis(1);
        assert_eq!(
            burst.on_plain_char_no_hold(t1),
            Some(CharDecision::BeginBuffer { retro_chars: 1 })
        );
        burst.begin_with_retro_grabbed("a".into(), t1);
        burst.append_char_to_buffer('b', t1);
        assert!(burst.is_active());
        assert_eq!(burst.flush_before_modified_input(), Some("ab".into()));
        burst.clear_window_after_non_char();
        assert!(!burst.is_active());
        assert!(!burst.newline_should_insert_instead_of_submit(t1));
    }

    #[test]
    fn explicit_paste_and_non_monotonic_timestamps_do_not_suppress_enter() {
        let mut burst = PasteBurst::default();
        let t0 = Instant::now();
        assert_eq!(burst.on_plain_char('a', t0), CharDecision::RetainFirstChar);
        burst.clear_after_explicit_paste();
        assert!(!burst.is_active());
        assert!(!burst.newline_should_insert_instead_of_submit(t0));

        let future = t0 + Duration::from_millis(50);
        assert_eq!(burst.on_plain_char_no_hold(future), None);
        assert_eq!(burst.recent_plain_char_count(t0), 0);
    }
}
