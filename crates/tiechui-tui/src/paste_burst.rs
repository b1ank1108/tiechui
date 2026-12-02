use std::time::{Duration, Instant};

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
}

#[derive(Debug, Clone, Default)]
pub struct PasteBurst {
    last_plain_char_time: Option<Instant>,
    consecutive_plain_char_burst: u16,
    burst_window_until: Option<Instant>,
    buffer: String,
    active: bool,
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
    pub fn recommended_active_flush_delay() -> Duration {
        PASTE_BURST_ACTIVE_IDLE_TIMEOUT + Duration::from_millis(1)
    }

    pub fn on_plain_char(&mut self, now: Instant) -> Option<CharDecision> {
        self.consecutive_plain_char_burst = self.recent_plain_char_count(now).saturating_add(1);
        self.last_plain_char_time = Some(now);
        if self.active {
            self.extend_window(now);
            return Some(CharDecision::BufferAppend);
        }
        if self.consecutive_plain_char_burst >= 3 {
            return Some(CharDecision::BeginBuffer {
                retro_chars: self.consecutive_plain_char_burst.saturating_sub(1),
            });
        }
        None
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
        self.active = true;
        self.buffer.push(ch);
        self.last_plain_char_time = Some(now);
        self.extend_window(now);
        true
    }

    pub fn flush_if_due(&mut self, now: Instant) -> Option<String> {
        if !self.is_active() {
            return None;
        }
        let timed_out = self
            .last_plain_char_time
            .is_none_or(|last| exceeded(now, last, PASTE_BURST_ACTIVE_IDLE_TIMEOUT));
        if timed_out {
            self.flush_pending()
        } else {
            None
        }
    }

    pub fn flush_pending(&mut self) -> Option<String> {
        if !self.is_active() {
            return None;
        }
        self.active = false;
        self.last_plain_char_time = None;
        self.consecutive_plain_char_burst = 0;
        let text = std::mem::take(&mut self.buffer);
        if !text.contains(['\r', '\n']) && (!text.is_ascii() || text.chars().count() < 16) {
            self.burst_window_until = None;
        }
        Some(text)
    }

    pub fn flush_before_modified_input(&mut self) -> Option<String> {
        if !self.is_active() {
            return None;
        }
        self.active = false;
        Some(std::mem::take(&mut self.buffer))
    }

    pub fn newline_should_insert_instead_of_submit(&self, now: Instant) -> bool {
        self.is_active() || self.burst_window_until.is_some_and(|until| now <= until)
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
    }

    pub fn clear_after_explicit_paste(&mut self) {
        self.clear_window_after_non_char();
        self.buffer.clear();
    }

    pub fn is_active(&self) -> bool {
        self.active || !self.buffer.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn begin_burst(burst: &mut PasteBurst, retro: &str, ch: char, at: Instant) {
        assert_eq!(
            burst.on_plain_char(at),
            Some(CharDecision::BeginBuffer { retro_chars: 2 })
        );
        burst.begin_with_retro_grabbed(retro.into(), at);
        burst.append_char_to_buffer(ch, at);
        assert!(burst.is_active());
    }

    #[test]
    fn rapid_multiline_burst_folds_cr_lf_and_tab_and_flushes_after_timeout() {
        let mut burst = PasteBurst::default();
        let t0 = Instant::now();
        assert_eq!(burst.on_plain_char(t0), None);
        assert!(!burst.is_active());
        assert_eq!(burst.flush_if_due(t0 + Duration::from_millis(50)), None);

        let t1 = t0 + Duration::from_millis(1);
        assert_eq!(burst.on_plain_char(t1), None);
        assert!(!burst.is_active());

        let t2 = t0 + Duration::from_millis(2);
        begin_burst(&mut burst, "ab", 'c', t2);

        let t3 = t0 + Duration::from_millis(3);
        assert!(burst.append_control_char_if_active('\r', t3));
        let t4 = t0 + Duration::from_millis(4);
        assert_eq!(burst.on_plain_char(t4), Some(CharDecision::BufferAppend));
        burst.append_char_to_buffer('d', t4);
        let t5 = t0 + Duration::from_millis(5);
        assert!(burst.append_control_char_if_active('\n', t5));
        let t6 = t0 + Duration::from_millis(6);
        assert!(burst.append_control_char_if_active('\t', t6));
        let t7 = t0 + Duration::from_millis(7);
        assert_eq!(burst.on_plain_char(t7), Some(CharDecision::BufferAppend));
        burst.append_char_to_buffer('e', t7);

        assert_eq!(burst.flush_if_due(t7 + Duration::from_millis(4)), None);
        let flush_at = t7 + PasteBurst::recommended_active_flush_delay();
        assert_eq!(burst.flush_if_due(flush_at), Some("abc\rd\n\te".into()));
        assert!(!burst.is_active());
        assert!(burst.newline_should_insert_instead_of_submit(flush_at));
        assert!(!burst.newline_should_insert_instead_of_submit(
            t7 + PASTE_ENTER_SUPPRESS_WINDOW + Duration::from_millis(1)
        ));
    }

    #[test]
    fn modified_input_flushes_active_buffer_and_clears_window() {
        let mut burst = PasteBurst::default();
        let t0 = Instant::now();
        assert_eq!(burst.on_plain_char(t0), None);
        assert_eq!(
            burst.recent_plain_char_count(t0 + Duration::from_millis(2)),
            1
        );
        assert_eq!(
            burst.recent_plain_char_count(t0 + Duration::from_millis(20)),
            0
        );
        assert!(!burst.append_control_char_if_active('\r', t0));
        assert_eq!(burst.flush_before_modified_input(), None);

        let t1 = t0 + Duration::from_millis(1);
        assert_eq!(burst.on_plain_char(t1), None);
        let t2 = t0 + Duration::from_millis(2);
        begin_burst(&mut burst, "ab", 'c', t2);
        assert_eq!(burst.flush_before_modified_input(), Some("abc".into()));
        assert!(!burst.is_active());
        burst.clear_window_after_non_char();
        assert!(!burst.newline_should_insert_instead_of_submit(t2));
    }

    #[test]
    fn explicit_paste_and_non_monotonic_timestamps_reset_and_do_not_suppress_enter() {
        let mut burst = PasteBurst::default();
        let t0 = Instant::now();
        assert_eq!(burst.on_plain_char(t0), None);
        let t1 = t0 + Duration::from_millis(1);
        assert_eq!(burst.on_plain_char(t1), None);
        let t2 = t0 + Duration::from_millis(2);
        begin_burst(&mut burst, "ab", 'c', t2);

        burst.clear_after_explicit_paste();
        assert!(!burst.is_active());
        assert_eq!(burst.flush_pending(), None);
        assert!(!burst.newline_should_insert_instead_of_submit(t2));

        let future = t0 + Duration::from_millis(50);
        assert_eq!(burst.on_plain_char(future), None);
        assert_eq!(burst.recent_plain_char_count(t0), 0);
        assert_eq!(burst.on_plain_char(t0), None);
        assert_eq!(burst.flush_if_due(t0), None);
    }

    #[test]
    fn flush_if_due_flushes_buffered_text_when_timestamp_cleared() {
        let mut burst = PasteBurst::default();
        let t0 = Instant::now();
        burst.begin_with_retro_grabbed("ab".into(), t0);
        burst.append_char_to_buffer('c', t0);
        burst.clear_window_after_non_char();
        assert!(burst.is_active());
        assert_eq!(burst.flush_if_due(t0), Some("abc".into()));
        assert!(!burst.is_active());
    }

    #[test]
    fn two_fast_chars_do_not_activate_and_third_activates_with_two_retro_chars() {
        let mut burst = PasteBurst::default();
        let t0 = Instant::now();
        assert_eq!(burst.on_plain_char(t0), None);
        assert!(!burst.is_active());
        assert_eq!(burst.on_plain_char(t0 + Duration::from_millis(1)), None);
        assert!(!burst.is_active());
        assert_eq!(
            burst.on_plain_char(t0 + Duration::from_millis(2)),
            Some(CharDecision::BeginBuffer { retro_chars: 2 })
        );
    }

    #[test]
    fn flush_pending_clears_enter_window_for_cjk_and_short_single_line_only() {
        let t0 = Instant::now();
        let flush_at = t0 + PasteBurst::recommended_active_flush_delay();

        for (text, expect_suppress) in [
            ("你好世界", false),
            ("今天天气真不错我们一起去公园散步吧好不好", false),
            ("hello", false),
            ("0123456789abcdef", true),
            ("你好\n世界", true),
        ] {
            let mut burst = PasteBurst::default();
            burst.begin_with_retro_grabbed(text.into(), t0);
            let _ = burst.on_plain_char(t0);
            assert_eq!(burst.flush_if_due(flush_at), Some(text.into()));
            assert_eq!(
                burst.newline_should_insert_instead_of_submit(flush_at),
                expect_suppress,
                "unexpected enter suppression for {text:?}"
            );
        }
    }
}
