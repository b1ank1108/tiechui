use std::collections::{BTreeMap, HashMap};

use sha2::{Digest, Sha256};
use tiechui_model::{Content, StreamEvent};

pub(crate) const LOOP_WINDOW: usize = 256;
const LOOP_DISTINCT: usize = 16;
const UNIT_MOST: usize = 4096;
const RUN_ON_UNITS: usize = 3;
const RUN_ON_DISTINCT: usize = 8;
const RUN_ON_KEEP_MIN: usize = UNIT_MOST / 8;
const MAX_PERIOD: usize = 64;
const SAMPLE_MAX_CHARS: usize = 40;
const ERROR_MAX_SAMPLES: usize = 6;

const ASCII_STOPS: &str = ".!?";
const CJK_STOPS: &str = "。！？；";
const UNIT_TAIL_CHARS: &str = ".!?。！？,，;；:：…";

const PICTOGRAPH_RANGES: &[(u32, u32)] = &[
    (0x203C, 0x203C),
    (0x2049, 0x2049),
    (0x2122, 0x2122),
    (0x2139, 0x2139),
    (0x2194, 0x2199),
    (0x21A9, 0x21AA),
    (0x231A, 0x231B),
    (0x2328, 0x2328),
    (0x23CF, 0x23CF),
    (0x23E9, 0x23F3),
    (0x23F8, 0x23FA),
    (0x24C2, 0x24C2),
    (0x25AA, 0x25AB),
    (0x25B6, 0x25B6),
    (0x25C0, 0x25C0),
    (0x25FB, 0x25FE),
    (0x2600, 0x26FF),
    (0x2700, 0x27BF),
    (0x2934, 0x2935),
    (0x2B05, 0x2B07),
    (0x2B1B, 0x2B1C),
    (0x2B50, 0x2B50),
    (0x2B55, 0x2B55),
    (0x3030, 0x3030),
    (0x303D, 0x303D),
    (0x3297, 0x3297),
    (0x3299, 0x3299),
    (0x1F000, 0x1FAFF),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum Track {
    Thinking,
    Text,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LoopKind {
    Window { distinct: usize },
    RunOn,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LoopTrip {
    track: Track,
    kind: LoopKind,
    window: usize,
    samples: Vec<String>,
    pub pre_commit_thinking: bool,
}

impl LoopTrip {
    pub fn error_message(&self) -> String {
        let track = match self.track {
            Track::Thinking => "reasoning",
            Track::Text => "text",
        };
        let mut quoted: Vec<String> = self
            .samples
            .iter()
            .take(ERROR_MAX_SAMPLES)
            .map(|unit| serde_json::to_string(unit).unwrap_or_else(|_| format!("{unit:?}")))
            .collect();
        if self.samples.len() > ERROR_MAX_SAMPLES {
            quoted.push("…".into());
        }
        let sample_list = quoted.join(" ");
        match self.kind {
            LoopKind::RunOn => format!(
                "Repetition loop detected in model {track}; stream aborted (last {} characters repeated without a break: {sample_list}).",
                self.window
            ),
            LoopKind::Window { distinct } => format!(
                "Repetition loop detected in model {track}; stream aborted (last {} lines/sentences fell within {distinct} repeated units: {sample_list}).",
                self.window
            ),
        }
    }
}

#[derive(Default)]
struct TrackState {
    live: UnitRun,
    committed: UnitRun,
}

#[derive(Default)]
pub(crate) struct LoopGuard {
    thinking: TrackState,
    text: TrackState,
    visible_output: bool,
    streamed_blocks: BTreeMap<(Track, u32), UnitRun>,
}

impl LoopGuard {
    pub fn feed(&mut self, event: &StreamEvent) -> Option<LoopTrip> {
        match event {
            StreamEvent::ThinkingDelta { index, delta } => {
                if delta.is_empty() {
                    return None;
                }
                self.streamed_blocks
                    .entry((Track::Thinking, *index))
                    .or_default()
                    .add(delta);
                self.feed_track(Track::Thinking, delta)
            }
            StreamEvent::TextDelta { index, delta } => {
                if !delta.is_empty() {
                    self.streamed_blocks
                        .entry((Track::Text, *index))
                        .or_default()
                        .add(delta);
                }
                if !delta.trim().is_empty() {
                    self.visible_output = true;
                }
                self.feed_track(Track::Text, delta)
            }
            StreamEvent::ToolCallStart { .. } | StreamEvent::ToolCallArgumentsDelta { .. } => {
                self.visible_output = true;
                None
            }
            StreamEvent::ContentComplete { index, content } => self.feed_complete(*index, content),
            StreamEvent::ResponseModel { .. }
            | StreamEvent::Usage { .. }
            | StreamEvent::Finish { .. } => None,
        }
    }

    fn feed_complete(&mut self, index: u32, content: &Content) -> Option<LoopTrip> {
        match content {
            Content::Thinking { text, .. } => {
                self.feed_complete_track(Track::Thinking, index, text)
            }
            Content::Text { text, .. } => {
                if !text.trim().is_empty() {
                    self.visible_output = true;
                }
                self.feed_complete_track(Track::Text, index, text)
            }
            Content::ToolCall(_) => {
                self.visible_output = true;
                None
            }
            Content::Image { .. } | Content::ToolResult(_) => None,
        }
    }

    fn feed_complete_track(&mut self, track: Track, index: u32, text: &str) -> Option<LoopTrip> {
        self.streamed_blocks.remove(&(track, index));
        let committed_trip = {
            let state = match track {
                Track::Thinking => &mut self.thinking,
                Track::Text => &mut self.text,
            };
            state
                .committed
                .add(text)
                .or_else(|| state.committed.flush_pending())
        };
        if let Some(trip) = committed_trip {
            return Some(self.make_trip(track, trip));
        }

        let mut rebuilt = match track {
            Track::Thinking => self.thinking.committed.clone(),
            Track::Text => self.text.committed.clone(),
        };
        let open_blocks: Vec<&UnitRun> = self
            .streamed_blocks
            .iter()
            .filter_map(|(&(t, _), open)| (t == track).then_some(open))
            .collect();
        for (idx, open) in open_blocks.iter().enumerate() {
            if let Some(trip) = rebuilt.replay_from(open) {
                return Some(self.make_trip(track, trip));
            }
            if idx + 1 < open_blocks.len()
                && let Some(trip) = rebuilt.flush_pending()
            {
                return Some(self.make_trip(track, trip));
            }
        }
        match track {
            Track::Thinking => self.thinking.live = rebuilt,
            Track::Text => self.text.live = rebuilt,
        }
        None
    }

    fn feed_track(&mut self, track: Track, delta: &str) -> Option<LoopTrip> {
        let unit_trip = match track {
            Track::Thinking => self.thinking.live.add(delta),
            Track::Text => self.text.live.add(delta),
        }?;
        Some(self.make_trip(track, unit_trip))
    }

    fn make_trip(&self, track: Track, unit_trip: UnitTrip) -> LoopTrip {
        LoopTrip {
            track,
            kind: unit_trip.kind,
            window: unit_trip.window,
            samples: unit_trip.samples,
            pre_commit_thinking: track == Track::Thinking && !self.visible_output,
        }
    }

    pub fn has_visible_output(&self) -> bool {
        self.visible_output
    }
}

type UnitDigest = [u8; 32];

struct UnitTrip {
    kind: LoopKind,
    window: usize,
    samples: Vec<String>,
}

#[derive(Clone)]
struct UnitCount {
    count: usize,
    text: String,
    first_seen: usize,
}

#[derive(Clone)]
struct UnitRun {
    cur: String,
    cur_chars: usize,
    stop: bool,
    lettered: bool,
    in_base64_uri: bool,
    ring: Vec<Option<UnitDigest>>,
    total: usize,
    counts: HashMap<UnitDigest, UnitCount>,
    run_on: usize,
}

impl Default for UnitRun {
    fn default() -> Self {
        Self {
            cur: String::new(),
            cur_chars: 0,
            stop: false,
            lettered: false,
            in_base64_uri: false,
            ring: vec![None; LOOP_WINDOW],
            total: 0,
            counts: HashMap::new(),
            run_on: 0,
        }
    }
}

impl UnitRun {
    fn add(&mut self, delta: &str) -> Option<UnitTrip> {
        for c in delta.chars() {
            if let Some(trip) = self.push_char(c) {
                return Some(trip);
            }
        }
        None
    }

    fn update_base64_uri_state(&mut self, c: char) {
        if self.in_base64_uri {
            if !is_base64_char(c) {
                self.in_base64_uri = false;
            }
        } else if c == ',' && ends_with_base64_marker(&self.cur) {
            self.in_base64_uri = true;
        }
    }

    fn push_char(&mut self, c: char) -> Option<UnitTrip> {
        if c == '\n' || (self.stop && c.is_whitespace()) {
            return self.end_unit(true);
        }
        self.cur.push(c);
        self.cur_chars += 1;
        self.update_base64_uri_state(c);
        if ASCII_STOPS.contains(c) {
            self.stop = self.lettered;
        } else if CJK_STOPS.contains(c) {
            return self.end_unit(true);
        } else {
            self.stop = false;
            self.lettered |= c.is_alphabetic();
        }
        if self.cur_chars >= UNIT_MOST {
            return self.finish_long_segment();
        }
        None
    }

    fn flush_pending(&mut self) -> Option<UnitTrip> {
        if self.cur_chars == 0 {
            return None;
        }
        self.end_unit(true)
    }

    fn replay_from(&mut self, other: &UnitRun) -> Option<UnitTrip> {
        let count = other.total.min(LOOP_WINDOW);
        let start = if other.total >= LOOP_WINDOW {
            other.total % LOOP_WINDOW
        } else {
            0
        };
        for offset in 0..count {
            let slot = (start + offset) % LOOP_WINDOW;
            if let Some(key) = other.ring[slot] {
                let sample = other
                    .counts
                    .get(&key)
                    .map_or("", |entry| entry.text.as_str());
                let dst_slot = self.total % LOOP_WINDOW;
                if self.total >= LOOP_WINDOW {
                    self.evict_slot(dst_slot);
                }
                self.record_slot(dst_slot, key, sample);
                if let Some(trip) = self.check_window() {
                    return Some(trip);
                }
            }
        }
        if count > 0 {
            self.run_on = other.run_on;
        }
        if !other.cur.is_empty()
            && let Some(trip) = self.add(&other.cur)
        {
            return Some(trip);
        }
        None
    }

    fn finish_long_segment(&mut self) -> Option<UnitTrip> {
        if is_exempt_base64(&self.cur, self.in_base64_uri) {
            self.cur.clear();
            self.cur_chars = 0;
            self.stop = false;
            self.lettered = false;
            self.run_on = 0;
            return None;
        }
        if let Some(words) = run_on_words(&self.cur, self.in_base64_uri) {
            self.run_on += 1;
            if self.run_on >= RUN_ON_UNITS {
                return Some(UnitTrip {
                    kind: LoopKind::RunOn,
                    window: self.run_on * UNIT_MOST,
                    samples: words,
                });
            }
        } else {
            self.run_on = 0;
        }
        self.end_unit(false)
    }

    fn end_unit(&mut self, boundary: bool) -> Option<UnitTrip> {
        let raw = std::mem::take(&mut self.cur);
        let raw_chars = self.cur_chars;
        let was_base64_uri = self.in_base64_uri;
        self.cur_chars = 0;
        self.stop = false;
        self.lettered = false;
        if boundary {
            self.in_base64_uri = false;
        }
        if raw_chars < UNIT_MOST
            && self.run_on > 0
            && (raw_chars < RUN_ON_KEEP_MIN || run_on_words(&raw, was_base64_uri).is_none())
        {
            self.run_on = 0;
        }
        if is_wrapped_zero_base64_line(&raw) {
            self.run_on = 0;
            return None;
        }
        let key = unit_key(&raw)?;
        let slot = self.total % LOOP_WINDOW;
        if self.total >= LOOP_WINDOW {
            self.evict_slot(slot);
        }
        self.record_slot(slot, key, &raw);
        self.check_window()
    }

    fn evict_slot(&mut self, slot: usize) {
        let Some(old_key) = self.ring[slot].take() else {
            return;
        };
        let remove = if let Some(entry) = self.counts.get_mut(&old_key) {
            entry.count -= 1;
            entry.count == 0
        } else {
            false
        };
        if remove {
            self.counts.remove(&old_key);
        }
    }

    fn record_slot(&mut self, slot: usize, key: UnitDigest, raw: &str) {
        self.ring[slot] = Some(key);
        let first_seen = self.total;
        let entry = self.counts.entry(key).or_insert_with(|| UnitCount {
            count: 0,
            text: truncate_sample(raw, SAMPLE_MAX_CHARS),
            first_seen,
        });
        entry.count += 1;
        self.total += 1;
    }

    fn check_window(&self) -> Option<UnitTrip> {
        if self.total < LOOP_WINDOW || self.counts.len() > LOOP_DISTINCT {
            return None;
        }
        let mut entries: Vec<&UnitCount> = self.counts.values().collect();
        entries.sort_by(|a, b| {
            b.count
                .cmp(&a.count)
                .then_with(|| a.first_seen.cmp(&b.first_seen))
        });
        Some(UnitTrip {
            kind: LoopKind::Window {
                distinct: self.counts.len(),
            },
            window: LOOP_WINDOW,
            samples: entries
                .into_iter()
                .map(|entry| entry.text.clone())
                .collect(),
        })
    }
}

fn ends_with_base64_marker(s: &str) -> bool {
    const MARKER: &[u8] = b";base64,";
    let bytes = s.as_bytes();
    bytes.len() >= MARKER.len() && bytes[bytes.len() - MARKER.len()..].eq_ignore_ascii_case(MARKER)
}

fn is_base64_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '+' | '/' | '=' | '-' | '_')
}

fn is_base64_segment(s: &str) -> bool {
    !s.is_empty() && s.chars().all(is_base64_char)
}

fn is_all_zero_base64(bytes: &[u8], trimmed: &[u8]) -> bool {
    // Standard Base64 encoding of all-zero binary data produces continuous uppercase 'A's.
    (bytes.len().is_multiple_of(4) || trimmed.len() < bytes.len())
        && trimmed.iter().all(|&b| b == b'A')
}

fn is_bare_base64_segment(s: &str) -> bool {
    if s.len() < UNIT_MOST {
        return false;
    }
    let bytes = s.as_bytes();
    let trimmed = bytes
        .strip_suffix(b"==")
        .or_else(|| bytes.strip_suffix(b"="))
        .unwrap_or(bytes);
    if trimmed.is_empty()
        || !trimmed
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/'))
    {
        return false;
    }
    if bytes.iter().any(|&b| b == b'+' || b == b'/')
        && trimmed.iter().any(u8::is_ascii_alphanumeric)
    {
        return true;
    }
    is_all_zero_base64(bytes, trimmed)
}

fn is_wrapped_zero_base64_line(s: &str) -> bool {
    let line = s.trim_end_matches('\r');
    if line.len() < 60 {
        return false;
    }
    let bytes = line.as_bytes();
    let trimmed = bytes
        .strip_suffix(b"==")
        .or_else(|| bytes.strip_suffix(b"="))
        .unwrap_or(bytes);
    !trimmed.is_empty() && is_all_zero_base64(bytes, trimmed)
}

fn is_exempt_base64(s: &str, in_base64_uri: bool) -> bool {
    (in_base64_uri && is_base64_segment(s)) || is_bare_base64_segment(s)
}

fn run_on_words(s: &str, in_base64_uri: bool) -> Option<Vec<String>> {
    if !has_visible_char(s) {
        return None;
    }
    if is_exempt_base64(s, in_base64_uri) {
        return None;
    }
    let chars: Vec<char> = s.chars().collect();
    if let Some(sample) = repeating_period(&chars) {
        return Some(vec![sample]);
    }
    if !has_word_or_emoji(s) {
        return None;
    }
    low_diversity_tokens(s, chars.len())
}

fn repeating_period(chars: &[char]) -> Option<String> {
    let len = chars.len();
    for period in 1..=MAX_PERIOD {
        if 4 * period > len {
            break;
        }
        if (period..len).all(|i| chars[i] == chars[i - period]) {
            let sample_len = (3 * period).min(len);
            let sample: String = chars[..sample_len].iter().collect();
            return Some(truncate_sample(&sample, SAMPLE_MAX_CHARS));
        }
    }
    None
}

fn low_diversity_tokens(s: &str, char_len: usize) -> Option<Vec<String>> {
    let lower = s.to_lowercase();
    let mut counts: HashMap<String, usize> = HashMap::new();
    let mut words = 0usize;
    let mut current = String::new();
    for c in lower.chars() {
        if is_word_char(c) {
            current.push(c);
            continue;
        }
        if !flush_token(&mut current, &mut counts, &mut words) {
            return None;
        }
        if is_pictograph(c) && !record_token(c.to_string(), &mut counts, &mut words) {
            return None;
        }
    }
    if !flush_token(&mut current, &mut counts, &mut words) || words.saturating_mul(32) < char_len {
        return None;
    }
    let mut entries: Vec<(String, usize)> = counts.into_iter().collect();
    entries.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    Some(entries.into_iter().map(|(word, _)| word).collect())
}

fn flush_token(
    current: &mut String,
    counts: &mut HashMap<String, usize>,
    words: &mut usize,
) -> bool {
    if current.is_empty() {
        return true;
    }
    let token = std::mem::take(current);
    record_token(token, counts, words)
}

fn record_token(token: String, counts: &mut HashMap<String, usize>, words: &mut usize) -> bool {
    *words += 1;
    *counts.entry(token).or_insert(0) += 1;
    counts.len() <= RUN_ON_DISTINCT
}

fn unit_key(raw: &str) -> Option<UnitDigest> {
    let trimmed = raw
        .trim()
        .trim_end_matches(|c: char| c.is_whitespace() || UNIT_TAIL_CHARS.contains(c));
    if !has_word_or_emoji(trimmed) {
        return None;
    }
    Some(normalized_digest(trimmed))
}

fn normalized_digest(s: &str) -> UnitDigest {
    let mut hasher = Sha256::new();
    let mut seen_non_ws = false;
    let mut pending_space = false;
    let mut utf8 = [0u8; 4];
    for c in s.to_lowercase().chars() {
        if c.is_whitespace() {
            pending_space = seen_non_ws;
            continue;
        }
        if pending_space {
            hasher.update(b" ");
            pending_space = false;
        }
        hasher.update(c.encode_utf8(&mut utf8).as_bytes());
        seen_non_ws = true;
    }
    hasher.finalize().into()
}

fn truncate_sample(raw: &str, max_chars: usize) -> String {
    let trimmed = raw.trim();
    let mut iter = trimmed.chars();
    let mut prefix: String = iter.by_ref().take(max_chars).collect();
    if iter.next().is_some() {
        prefix.push('…');
    }
    prefix
}

fn has_word_or_emoji(s: &str) -> bool {
    has_word(s) || s.chars().any(is_pictograph)
}

fn has_word(s: &str) -> bool {
    let mut first_non_underscore: Option<char> = None;
    for c in s.chars() {
        if is_word_char(c) {
            if first_non_underscore.is_none() && c != '_' {
                first_non_underscore = Some(c);
            }
            continue;
        }
        if first_non_underscore.is_some_and(char::is_alphabetic) {
            return true;
        }
        first_non_underscore = None;
    }
    first_non_underscore.is_some_and(char::is_alphabetic)
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn has_visible_char(s: &str) -> bool {
    s.chars().any(|c| !c.is_whitespace())
}

fn is_pictograph(c: char) -> bool {
    let cp = c as u32;
    PICTOGRAPH_RANGES
        .iter()
        .any(|&(lo, hi)| (lo..=hi).contains(&cp))
}

#[cfg(test)]
mod tests {
    use tiechui_model::{Content, ToolCall};

    use super::*;

    fn thinking_delta(index: u32, delta: impl Into<String>) -> StreamEvent {
        StreamEvent::ThinkingDelta {
            index,
            delta: delta.into(),
        }
    }

    fn text_delta(index: u32, delta: impl Into<String>) -> StreamEvent {
        StreamEvent::TextDelta {
            index,
            delta: delta.into(),
        }
    }

    #[test]
    fn normal_long_rust_and_ts_code_does_not_trigger() {
        let mut guard = LoopGuard::default();
        for i in 0..400 {
            let rust_line = format!(
                "pub fn compute_step_{i}(input_{i}: usize) -> usize {{\n    let value_{i} = input_{i}.wrapping_mul({});\n    value_{i}.saturating_add({})\n}}\n",
                i + 3,
                i + 7
            );
            assert!(guard.feed(&text_delta(0, rust_line)).is_none());
            let ts_line = format!(
                "export const handler_{i} = (req_{i}: RequestContext_{i}): number => {{\n  return req_{i}.offset + {i};\n}};\n"
            );
            assert!(guard.feed(&thinking_delta(1, ts_line)).is_none());
        }
    }

    #[test]
    fn numeric_tables_and_braces_do_not_trigger() {
        let mut guard = LoopGuard::default();
        for i in 0..500 {
            let row = format!(
                "| {i} | {:.2} | 0x{:08x} | v{} |\n",
                i as f64 * 1.5,
                i * 17,
                i % 4
            );
            assert!(guard.feed(&text_delta(0, row)).is_none());
        }
        for _ in 0..400 {
            assert!(
                guard
                    .feed(&text_delta(0, "{\n}\n---\n0x00 0x01\n"))
                    .is_none()
            );
        }
    }

    #[test]
    fn base64_and_minified_json_payloads_do_not_trigger() {
        let alphabet = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut single_line = String::with_capacity(20_000);
        for _ in 0..20_000 {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let idx = ((state >> 32) as usize) % alphabet.len();
            single_line.push(alphabet[idx] as char);
        }
        let mut guard = LoopGuard::default();
        assert!(guard.feed(&text_delta(0, single_line.clone())).is_none());

        let mut wrapped = String::new();
        for chunk in single_line.as_bytes().chunks(76) {
            wrapped.push_str(std::str::from_utf8(chunk).unwrap());
            wrapped.push('\n');
        }
        let mut wrapped_guard = LoopGuard::default();
        assert!(wrapped_guard.feed(&text_delta(0, wrapped)).is_none());

        let mut json_line = String::from("[");
        for i in 0..1_200 {
            if i > 0 {
                json_line.push(',');
            }
            json_line.push_str(&format!(
                r#"{{"record_{i}":"item_{i}","kind":"entry_{}","count":{i}}}"#,
                i % 37
            ));
        }
        json_line.push(']');
        assert!(json_line.len() > UNIT_MOST * RUN_ON_UNITS);
        let mut json_guard = LoopGuard::default();
        assert!(json_guard.feed(&text_delta(0, json_line)).is_none());
    }

    #[test]
    fn unbroken_brainfuck_does_not_trigger_run_on_marks() {
        let mut state: u64 = 0x1234_5678_9abc_def0;
        let ops = b"+-<>[].,";
        let mut program = String::with_capacity(UNIT_MOST * 4);
        for _ in 0..(UNIT_MOST * 4) {
            state = state
                .wrapping_mul(2862933555777941757)
                .wrapping_add(3037000493);
            let ch = ops[((state >> 40) as usize) % ops.len()] as char;
            program.push(if ch == '.' { '+' } else { ch });
        }
        let mut guard = LoopGuard::default();
        assert!(guard.feed(&text_delta(0, program)).is_none());
    }

    #[test]
    fn mixed_thinking_and_text_below_window_does_not_trigger() {
        let mut guard = LoopGuard::default();
        for _ in 0..200 {
            assert!(guard.feed(&thinking_delta(0, "先再确认一遍。")).is_none());
            assert!(guard.feed(&text_delta(1, "Checking again. ")).is_none());
        }
        assert!(guard.has_visible_output());
    }

    #[test]
    fn triggers_on_300_repeated_chinese_sentences_at_window_boundary() {
        let mut guard = LoopGuard::default();
        let mut triggered_at = None;
        for i in 1..=300 {
            let sentence = match i % 4 {
                0 => "让我再确认一下。",
                1 => "再仔细检查一下；",
                2 => "等一下再想想！",
                _ => "是不是哪里漏了？",
            };
            if let Some(trip) = guard.feed(&thinking_delta(0, sentence)) {
                triggered_at = Some((i, trip));
                break;
            }
        }
        let (index, trip) = triggered_at.expect("Chinese repetition should trigger");
        assert_eq!(index, LOOP_WINDOW);
        assert_eq!(trip.track, Track::Thinking);
        assert_eq!(trip.kind, LoopKind::Window { distinct: 4 });
        assert_eq!(trip.window, LOOP_WINDOW);
        assert!(trip.pre_commit_thinking);
        assert!(trip.error_message().contains("Repetition loop detected"));
    }

    #[test]
    fn triggers_on_300_repeated_english_sentences_at_window_boundary() {
        let mut guard = LoopGuard::default();
        let mut triggered_at = None;
        for i in 1..=300 {
            let sentence = match i % 3 {
                0 => "Now. ",
                1 => "Let me write. ",
                _ => "Wait! ",
            };
            if let Some(trip) = guard.feed(&text_delta(0, sentence)) {
                triggered_at = Some((i, trip));
                break;
            }
        }
        let (index, trip) = triggered_at.expect("English repetition should trigger");
        assert_eq!(index, LOOP_WINDOW);
        assert_eq!(trip.track, Track::Text);
        assert_eq!(trip.kind, LoopKind::Window { distinct: 3 });
        assert!(!trip.pre_commit_thinking);
        assert!(trip.error_message().contains("text"));
    }

    #[test]
    fn triggers_on_run_on_repeating_phrase_without_breaks() {
        let mut guard = LoopGuard::default();
        let phrase = "repeatloop ";
        let mut total_chars = 0usize;
        let mut trip = None;
        while total_chars < UNIT_MOST * (RUN_ON_UNITS + 1) {
            total_chars += phrase.chars().count();
            if let Some(found) = guard.feed(&text_delta(0, phrase)) {
                trip = Some(found);
                break;
            }
        }
        let trip = trip.expect("unbroken repeating phrase should trigger run-on detector");
        assert_eq!(trip.track, Track::Text);
        assert_eq!(trip.kind, LoopKind::RunOn);
        assert_eq!(trip.window, UNIT_MOST * RUN_ON_UNITS);
        assert!(total_chars >= UNIT_MOST * RUN_ON_UNITS);
        assert!(total_chars < UNIT_MOST * RUN_ON_UNITS + 64);
    }

    #[test]
    fn triggers_on_run_on_low_diversity_non_periodic_chunks() {
        let words = ["wait", "check", "think", "retry", "verify"];
        let mut state: u64 = 42;
        let mut text = String::new();
        while text.chars().count() < UNIT_MOST * (RUN_ON_UNITS + 1) {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
            let word = words[((state >> 33) as usize) % words.len()];
            text.push_str(word);
            text.push(' ');
        }
        let mut guard = LoopGuard::default();
        let trip = guard
            .feed(&thinking_delta(0, text))
            .expect("low-diversity unbroken stream should trigger");
        assert_eq!(trip.track, Track::Thinking);
        assert_eq!(trip.kind, LoopKind::RunOn);
        assert!(trip.pre_commit_thinking);
    }

    #[test]
    fn triggers_on_run_on_repeated_marks_and_emoji() {
        let mut mark_guard = LoopGuard::default();
        let marks = "⇒ ".repeat(UNIT_MOST * 2);
        let mark_trip = mark_guard
            .feed(&text_delta(0, marks))
            .expect("repeated marks should trigger");
        assert_eq!(mark_trip.kind, LoopKind::RunOn);

        let mut emoji_guard = LoopGuard::default();
        let emojis = "🤯".repeat(UNIT_MOST * RUN_ON_UNITS + 10);
        let emoji_trip = emoji_guard
            .feed(&text_delta(0, emojis))
            .expect("repeated emoji should trigger");
        assert_eq!(emoji_trip.kind, LoopKind::RunOn);
    }

    #[test]
    fn thinking_loop_after_visible_text_or_tool_call_is_not_pre_commit() {
        let mut after_text = LoopGuard::default();
        assert!(after_text.feed(&text_delta(0, "   \n ")).is_none());
        assert!(!after_text.has_visible_output());
        assert!(after_text.feed(&text_delta(0, "Hello")).is_none());
        assert!(after_text.has_visible_output());
        let trip = after_text
            .feed(&thinking_delta(1, "Wait. ".repeat(LOOP_WINDOW + 10)))
            .expect("thinking loop should trigger");
        assert_eq!(trip.track, Track::Thinking);
        assert!(!trip.pre_commit_thinking);

        let mut after_tool = LoopGuard::default();
        assert!(
            after_tool
                .feed(&StreamEvent::ToolCallStart {
                    index: 0,
                    id: "call-1".into(),
                    name: "read".into(),
                })
                .is_none()
        );
        assert!(after_tool.has_visible_output());
        let trip = after_tool
            .feed(&thinking_delta(1, "再确认一下。".repeat(LOOP_WINDOW + 10)))
            .expect("thinking loop after tool call should trigger");
        assert!(!trip.pre_commit_thinking);
    }

    #[test]
    fn content_complete_does_not_double_count_streamed_block_but_checks_unstreamed_block() {
        let mut guard = LoopGuard::default();
        let repeated = "Repeat sentence. ".repeat(150);
        assert!(guard.feed(&text_delta(0, repeated.clone())).is_none());
        assert!(
            guard
                .feed(&StreamEvent::ContentComplete {
                    index: 0,
                    content: Content::Text {
                        text: repeated,
                        opaque: None,
                    },
                })
                .is_none()
        );

        let mut unstreamed = LoopGuard::default();
        let trip = unstreamed
            .feed(&StreamEvent::ContentComplete {
                index: 2,
                content: Content::Text {
                    text: "Loop again. ".repeat(LOOP_WINDOW + 5),
                    opaque: None,
                },
            })
            .expect("unstreamed ContentComplete loop should trigger");
        assert_eq!(trip.track, Track::Text);
        assert!(!trip.pre_commit_thinking);

        let mut tool_complete = LoopGuard::default();
        assert!(
            tool_complete
                .feed(&StreamEvent::ContentComplete {
                    index: 0,
                    content: Content::ToolCall(ToolCall {
                        id: "c1".into(),
                        name: "read".into(),
                        arguments: serde_json::json!({}),
                        opaque: None,
                    }),
                })
                .is_none()
        );
        assert!(tool_complete.has_visible_output());
    }

    #[test]
    fn normalizes_whitespace_case_and_trailing_punctuation() {
        let mut guard = LoopGuard::default();
        let variants = [
            "  Wait   a  moment... \n",
            "wait a moment!\n",
            "WAIT   A MOMENT；",
            "Wait a moment？",
        ];
        let mut trip = None;
        for i in 0..300 {
            if let Some(found) = guard.feed(&text_delta(0, variants[i % variants.len()])) {
                trip = Some((i + 1, found));
                break;
            }
        }
        let (index, trip) = trip.expect("normalized variants should collapse to 1 unit");
        assert_eq!(index, LOOP_WINDOW);
        assert_eq!(trip.kind, LoopKind::Window { distinct: 1 });
    }

    #[test]
    fn sliding_window_evicts_old_unique_sentences_and_enforces_distinct_threshold() {
        let mut guard = LoopGuard::default();
        for i in 0..100 {
            assert!(
                guard
                    .feed(&thinking_delta(0, format!("Unique setup sentence {i}.\n")))
                    .is_none()
            );
        }
        let mut triggered_at = None;
        for i in 1..=300 {
            if let Some(trip) = guard.feed(&thinking_delta(0, "Repeating thought.\n")) {
                triggered_at = Some((i, trip));
                break;
            }
        }
        let (repeat_count, trip) = triggered_at.expect("should trigger once unique prefix evicts");
        assert_eq!(repeat_count, LOOP_WINDOW - LOOP_DISTINCT + 1);
        assert_eq!(
            trip.kind,
            LoopKind::Window {
                distinct: LOOP_DISTINCT
            }
        );

        let mut seventeen = LoopGuard::default();
        for i in 0..400 {
            let line = format!("Distinct phrase variant {}.\n", i % (LOOP_DISTINCT + 1));
            assert!(seventeen.feed(&text_delta(0, line)).is_none());
        }

        let mut sixteen = LoopGuard::default();
        let mut triggered = false;
        for i in 0..300 {
            let line = format!("Distinct phrase variant {}.\n", i % LOOP_DISTINCT);
            if sixteen.feed(&text_delta(0, line)).is_some() {
                triggered = true;
                break;
            }
        }
        assert!(triggered);
    }

    #[test]
    fn triggers_on_chinese_run_on_without_punctuation_and_ignores_decimal_breaks() {
        let mut decimal_guard = LoopGuard::default();
        for i in 0..300 {
            let line = format!(
                "{i}. Version 1.{i}.0 value {:.2} foo.bar.baz\n",
                i as f64 + 0.5
            );
            assert!(decimal_guard.feed(&text_delta(0, line)).is_none());
        }

        let mut cjk_run_on = LoopGuard::default();
        let phrase = "再确认一下";
        let mut trip = None;
        for _ in 0..3_000 {
            if let Some(found) = cjk_run_on.feed(&thinking_delta(0, phrase)) {
                trip = Some(found);
                break;
            }
        }
        let trip = trip.expect("unbroken Chinese run-on should trigger");
        assert_eq!(trip.track, Track::Thinking);
        assert_eq!(trip.kind, LoopKind::RunOn);
        assert!(trip.pre_commit_thinking);
    }

    #[test]
    fn content_complete_checks_appended_suffix_and_authoritative_rewrites() {
        let mut appended = LoopGuard::default();
        assert!(appended.feed(&text_delta(0, "Prefix ")).is_none());
        let trip = appended
            .feed(&StreamEvent::ContentComplete {
                index: 0,
                content: Content::Text {
                    text: format!("Prefix {}", "Repeat sentence. ".repeat(LOOP_WINDOW + 5)),
                    opaque: None,
                },
            })
            .expect("appended suffix in authoritative completion should trigger");
        assert_eq!(trip.track, Track::Text);
        assert!(!trip.pre_commit_thinking);

        let mut rewritten = LoopGuard::default();
        assert!(
            rewritten
                .feed(&thinking_delta(0, "Initial thought."))
                .is_none()
        );
        let trip = rewritten
            .feed(&StreamEvent::ContentComplete {
                index: 0,
                content: Content::Thinking {
                    text: "让我再检查一下。".repeat(LOOP_WINDOW + 5),
                    redacted: false,
                    opaque: None,
                },
            })
            .expect("rewritten authoritative completion should trigger");
        assert_eq!(trip.track, Track::Thinking);
        assert!(trip.pre_commit_thinking);

        // Two blocks each rewriting a short prefix into 150 repeated sentences must accumulate to 300 and trigger.
        let mut cross_block = LoopGuard::default();
        assert!(cross_block.feed(&text_delta(0, "draft one.\n")).is_none());
        assert!(
            cross_block
                .feed(&StreamEvent::ContentComplete {
                    index: 0,
                    content: Content::Text {
                        text: "Repeat across blocks.\n".repeat(150),
                        opaque: None,
                    },
                })
                .is_none()
        );
        assert!(cross_block.feed(&text_delta(1, "draft two.\n")).is_none());
        let cross_trip = cross_block
            .feed(&StreamEvent::ContentComplete {
                index: 1,
                content: Content::Text {
                    text: "Repeat across blocks.\n".repeat(150),
                    opaque: None,
                },
            })
            .expect("cross-block rewritten completions must accumulate and trigger");
        assert_eq!(cross_trip.track, Track::Text);

        // Rewriting a single block's 150 streamed sentences with a minor edit must NOT double-count to 300.
        let mut no_double = LoopGuard::default();
        let base_150 = "Single block repeat.\n".repeat(150);
        assert!(no_double.feed(&text_delta(0, base_150)).is_none());
        let tweaked_150 = format!(
            "single block repeat.\n{}",
            "Single block repeat.\n".repeat(149)
        );
        assert!(
            no_double
                .feed(&StreamEvent::ContentComplete {
                    index: 0,
                    content: Content::Text {
                        text: tweaked_150,
                        opaque: None,
                    },
                })
                .is_none(),
            "single-block rewrite must replace prior streamed prefix instead of double-counting"
        );

        // Responses batch-completes blocks at stream end: block 1 has a draft delta, then
        // unstreamed block 0 completes with 150 sentences, then block 1 rewrites to 150 sentences.
        // Completing block 1 must preserve block 0's committed 150 sentences and trip at 300.
        let mut out_of_order_complete = LoopGuard::default();
        assert!(
            out_of_order_complete
                .feed(&text_delta(1, "block 1 draft.\n"))
                .is_none()
        );
        assert!(
            out_of_order_complete
                .feed(&StreamEvent::ContentComplete {
                    index: 0,
                    content: Content::Text {
                        text: "Repeat across blocks.\n".repeat(150),
                        opaque: None,
                    },
                })
                .is_none()
        );
        let ooo_trip = out_of_order_complete
            .feed(&StreamEvent::ContentComplete {
                index: 1,
                content: Content::Text {
                    text: "Repeat across blocks.\n".repeat(150),
                    opaque: None,
                },
            })
            .expect("rewriting block 1 after unstreamed block 0 must accumulate and trigger");
        assert_eq!(ooo_trip.track, Track::Text);

        // Concurrent open blocks: block 0 streams 150 sentences, block 1 also has an open draft,
        // then block 0 completes with a minor rewrite. Block 0's draft must NOT be double-counted.
        let mut concurrent_blocks = LoopGuard::default();
        assert!(
            concurrent_blocks
                .feed(&text_delta(0, "Concurrent repeat.\n".repeat(150)))
                .is_none()
        );
        assert!(
            concurrent_blocks
                .feed(&text_delta(1, "open sibling block.\n"))
                .is_none()
        );
        let concurrent_rewrite =
            format!("concurrent repeat.\n{}", "Concurrent repeat.\n".repeat(149));
        assert!(
            concurrent_blocks
                .feed(&StreamEvent::ContentComplete {
                    index: 0,
                    content: Content::Text {
                        text: concurrent_rewrite,
                        opaque: None,
                    },
                })
                .is_none(),
            "rewriting block 0 while block 1 is open must not double-count block 0"
        );
        assert!(
            concurrent_blocks
                .feed(&StreamEvent::ContentComplete {
                    index: 1,
                    content: Content::Text {
                        text: "open sibling block.\n".into(),
                        opaque: None,
                    },
                })
                .is_none()
        );
    }

    #[test]
    fn shared_long_prefix_tables_and_json_records_do_not_false_positive() {
        let shared = "a".repeat(300);
        let mut table_guard = LoopGuard::default();
        for i in 0..320 {
            let row = format!("| {shared} | status_ok | row_{i} |\n");
            assert!(
                table_guard.feed(&text_delta(0, row)).is_none(),
                "distinct table row {i} falsely triggered"
            );
        }

        let mut json_guard = LoopGuard::default();
        for i in 0..320 {
            let line = format!(r#"{{"prefix":"{shared}","kind":"record","id":{i}}}"#);
            assert!(
                json_guard
                    .feed(&text_delta(0, format!("{line}\n")))
                    .is_none(),
                "distinct JSON line {i} falsely triggered"
            );
        }
    }

    #[test]
    fn repeated_alphanumeric_tokens_like_a1_trigger_while_low_entropy_base64_is_allowed() {
        let mut spaced = LoopGuard::default();
        let trip = spaced
            .feed(&text_delta(0, "A1 ".repeat(UNIT_MOST * 2)))
            .expect("repeated 'A1 ' run-on should trigger");
        assert_eq!(trip.kind, LoopKind::RunOn);

        let mut compact = LoopGuard::default();
        let trip = compact
            .feed(&text_delta(0, "A1".repeat(UNIT_MOST * 2)))
            .expect("repeated 'A1' compact run-on should trigger");
        assert_eq!(trip.kind, LoopKind::RunOn);

        let mut lines = LoopGuard::default();
        let mut line_trip = None;
        for _ in 0..300 {
            if let Some(found) = lines.feed(&text_delta(0, "A1\n")) {
                line_trip = Some(found);
                break;
            }
        }
        assert!(line_trip.is_some(), "repeated 'A1\\n' lines should trigger");

        // Legitimate low-entropy data URI Base64 (all-zero payload) is allowed.
        let mut uri_guard = LoopGuard::default();
        let data_uri = format!("data:image/png;base64,{}\n", "A".repeat(20_000));
        assert!(uri_guard.feed(&text_delta(0, data_uri)).is_none());

        // Bare all-zero Base64 payloads (continuous uppercase 'A's, multiple of 4 or '='-padded) are allowed.
        let mut bare_zero = LoopGuard::default();
        assert!(bare_zero.feed(&text_delta(0, "A".repeat(20_000))).is_none());
        let mut bare_zero_padded = LoopGuard::default();
        assert!(
            bare_zero_padded
                .feed(&text_delta(0, format!("{}==\n", "A".repeat(20_002))))
                .is_none()
        );
        let mut huge_bare_zero = LoopGuard::default();
        assert!(
            huge_bare_zero
                .feed(&text_delta(0, "A".repeat(300_000)))
                .is_none()
        );

        // Lowercase runaway 'a's are NOT treated as all-zero Base64 and still trigger.
        let mut lower_runaway = LoopGuard::default();
        assert!(
            lower_runaway
                .feed(&text_delta(0, "a".repeat(UNIT_MOST * RUN_ON_UNITS + 64)))
                .is_some()
        );

        // Line-wrapped all-zero Base64 (76-col MIME and 64-col PEM) is allowed.
        let mut wrapped_76 = LoopGuard::default();
        let line_76 = format!("{}\n", "A".repeat(76));
        for _ in 0..300 {
            assert!(wrapped_76.feed(&text_delta(0, line_76.clone())).is_none());
        }
        assert!(wrapped_76.feed(&text_delta(0, "AAAA==\n")).is_none());

        let mut wrapped_64 = LoopGuard::default();
        let line_64 = format!("{}\r\n", "A".repeat(64));
        for _ in 0..300 {
            assert!(wrapped_64.feed(&text_delta(0, line_64.clone())).is_none());
        }

        // Line-wrapped lowercase 'a' lines and short uppercase 'A' lines still trigger.
        let mut lower_wrapped = LoopGuard::default();
        let lower_line_76 = format!("{}\n", "a".repeat(76));
        assert!(
            (0..300).any(|_| lower_wrapped
                .feed(&text_delta(0, lower_line_76.clone()))
                .is_some()),
            "repeated 76-col lowercase 'a' lines must still trigger"
        );
        let mut short_upper_lines = LoopGuard::default();
        assert!(
            (0..300).any(|_| short_upper_lines.feed(&text_delta(0, "AAAA\n")).is_some()),
            "repeated short 'AAAA' lines must still trigger"
        );

        // Raw single-line low-entropy Base64 containing '+'/'/' is allowed.
        let mut b64_guard = LoopGuard::default();
        assert!(
            b64_guard
                .feed(&text_delta(0, "AAA/AAA+".repeat(2_500)))
                .is_none()
        );
        let mut periodic_b64 = LoopGuard::default();
        assert!(
            periodic_b64
                .feed(&text_delta(0, "AAD/".repeat(5_000)))
                .is_none()
        );

        // A loop that starts after a data URI closes is still caught.
        let mut post_uri_guard = LoopGuard::default();
        let post_uri = format!(
            "\"data:image/png;base64,{}\" {}",
            "A".repeat(16_000),
            "A1 ".repeat(UNIT_MOST * 2)
        );
        assert!(post_uri_guard.feed(&text_delta(0, post_uri)).is_some());
    }
}
