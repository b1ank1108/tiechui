//! Shared display truncation and bounded streaming accumulation.

use std::collections::HashSet;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::PathBuf;

use serde::Serialize;
use serde_json::{Map, Number, Value};

pub const DEFAULT_MAX_LINES: usize = 2000;
pub const DEFAULT_MAX_BYTES: usize = 50 * 1024;
pub const STRUCTURED_MAX_BYTES: usize = 1024 * 1024;
pub const LOG_LIMIT: usize = 64 * 1024 * 1024;
pub const MAX_HELD_LINE_BYTES: usize = 8 * 1024;
const MAX_AMBIGUOUS_HOLD_BYTES: usize = 64 * 1024;
const STRUCTURED_HALF_BYTES: usize = STRUCTURED_MAX_BYTES / 2;
const MAX_JSON_EQ_DEPTH: usize = 64;
const MAX_EXACT_F64: f64 = 9_007_199_254_740_992.0;
const UTF8_BOM: &[u8] = &[0xef, 0xbb, 0xbf];

pub type FallbackDecodeFn = fn(&[u8]) -> Option<String>;
pub type DbcsLeadFn = fn(u8) -> bool;

/// Platform or test-supplied ANSI fallback codec for lines containing invalid UTF-8.
#[derive(Clone, Copy)]
pub struct FallbackCodec {
    decode: FallbackDecodeFn,
    is_lead_byte: Option<DbcsLeadFn>,
}

impl FallbackCodec {
    pub const fn new(decode: FallbackDecodeFn, is_lead_byte: Option<DbcsLeadFn>) -> Self {
        Self {
            decode,
            is_lead_byte,
        }
    }
}

/// Streaming UTF-8-first line-fallback decoder.
///
/// Strips a leading UTF-8 BOM at start of stream only. Valid UTF-8 lines always decode as UTF-8;
/// only lines with invalid UTF-8 bytes fall back to the configured ANSI codec (or UTF-8 lossy).
pub struct FallbackDecoder {
    pending: Vec<u8>,
    at_start: bool,
    fallback: Option<FallbackCodec>,
}

impl Default for FallbackDecoder {
    fn default() -> Self {
        Self::new()
    }
}

impl FallbackDecoder {
    pub fn new() -> Self {
        Self::with_fallback(platform_fallback_codec())
    }

    pub fn with_fallback(fallback: Option<FallbackCodec>) -> Self {
        Self {
            pending: Vec::new(),
            at_start: true,
            fallback,
        }
    }

    pub fn pending_bytes(&self) -> usize {
        self.pending.len()
    }

    pub fn push(&mut self, data: &[u8]) -> String {
        if data.is_empty() {
            return String::new();
        }
        self.pending.extend_from_slice(data);
        self.consume_start_bom();
        if self.at_start || self.pending.is_empty() {
            return String::new();
        }
        let mut out = String::new();
        if self.fallback.is_none() {
            let cut = complete_utf8_len(&self.pending);
            if cut > 0 {
                out.push_str(&String::from_utf8_lossy(&self.pending[..cut]));
                self.pending.drain(..cut);
            }
            return out;
        }
        self.drain_fallback_chunks(&mut out);
        out
    }

    pub fn finish(&mut self) -> String {
        self.consume_start_bom();
        self.at_start = false;
        if self.pending.is_empty() {
            return String::new();
        }
        let mut out = String::new();
        if self.fallback.is_some() {
            self.drain_fallback_chunks(&mut out);
        }
        if !self.pending.is_empty() {
            let rest = std::mem::take(&mut self.pending);
            decode_segment(&rest, self.fallback, &mut out);
        }
        out
    }

    fn consume_start_bom(&mut self) {
        if !self.at_start || self.pending.is_empty() {
            return;
        }
        if self.pending.starts_with(UTF8_BOM) {
            self.pending.drain(..UTF8_BOM.len());
            self.at_start = false;
        } else if !UTF8_BOM.starts_with(&self.pending) {
            self.at_start = false;
        }
    }

    fn drain_fallback_chunks(&mut self, out: &mut String) {
        let mut consumed = 0;
        loop {
            let rest = &self.pending[consumed..];
            if rest.is_empty() {
                break;
            }
            let ascii = leading_ascii_len(rest);
            if ascii > 0 {
                if let Ok(valid) = std::str::from_utf8(&rest[..ascii]) {
                    out.push_str(valid);
                }
                consumed += ascii;
                continue;
            }
            let search_len = rest.len().min(MAX_HELD_LINE_BYTES + 1);
            if let Some(rel_break) = first_line_break(&rest[..search_len]) {
                let end = rel_break + 1;
                decode_segment(&rest[..end], self.fallback, out);
                consumed += end;
                continue;
            }
            if rest.len() <= MAX_HELD_LINE_BYTES {
                break;
            }
            if let Some(cut) = fixed_segment_cut(&rest[..MAX_HELD_LINE_BYTES], self.fallback) {
                decode_segment(&rest[..cut], self.fallback, out);
                consumed += cut;
                continue;
            }
            let ext_search_len = rest.len().min(MAX_AMBIGUOUS_HOLD_BYTES + 1);
            if let Some(rel_break) = first_line_break(&rest[..ext_search_len]) {
                let end = rel_break + 1;
                decode_segment(&rest[..end], self.fallback, out);
                consumed += end;
                continue;
            }
            if rest.len() > MAX_AMBIGUOUS_HOLD_BYTES {
                let cut = forced_segment_cut(&rest[..MAX_AMBIGUOUS_HOLD_BYTES], self.fallback);
                decode_segment(&rest[..cut], self.fallback, out);
                consumed += cut;
                continue;
            }
            break;
        }
        if consumed > 0 {
            self.pending.drain(..consumed);
        }
    }
}

fn decode_bytes(bytes: &[u8], fallback: Option<FallbackCodec>, strip_bom: bool) -> String {
    let mut decoder = FallbackDecoder {
        pending: Vec::new(),
        at_start: strip_bom,
        fallback,
    };
    let mut out = decoder.push(bytes);
    out.push_str(&decoder.finish());
    out
}

fn decode_segment(segment: &[u8], fallback: Option<FallbackCodec>, out: &mut String) {
    if let Ok(valid) = std::str::from_utf8(segment) {
        out.push_str(valid);
        return;
    }
    if let Some(codec) = fallback
        && let Some(decoded) = (codec.decode)(segment)
    {
        out.push_str(&decoded);
        return;
    }
    out.push_str(&String::from_utf8_lossy(segment));
}

fn first_line_break(bytes: &[u8]) -> Option<usize> {
    bytes
        .iter()
        .position(|&byte| byte == b'\n' || byte == b'\r')
}

fn leading_ascii_len(bytes: &[u8]) -> usize {
    bytes.iter().take_while(|&&byte| byte < 0x80).count()
}

fn complete_utf8_len(bytes: &[u8]) -> usize {
    let mut offset = bytes.len().saturating_sub(3);
    while offset < bytes.len() && (bytes[offset] & 0xc0) == 0x80 {
        offset += 1;
    }
    while offset < bytes.len() {
        match std::str::from_utf8(&bytes[offset..]) {
            Ok(_) => return bytes.len(),
            Err(error) => {
                offset += error.valid_up_to();
                match error.error_len() {
                    Some(length) => offset += length,
                    None => return offset,
                }
            }
        }
    }
    bytes.len()
}

fn fixed_segment_cut(window: &[u8], fallback: Option<FallbackCodec>) -> Option<usize> {
    let utf8_end = complete_utf8_len(window);
    if utf8_end > 0 && std::str::from_utf8(&window[..utf8_end]).is_ok() {
        if let Some(is_lead) = fallback.and_then(|codec| codec.is_lead_byte) {
            let joint = largest_joint_utf8_dbcs_boundary(&window[..utf8_end], is_lead);
            return (joint > 0).then_some(joint);
        }
        return Some(utf8_end);
    }
    Some(match fallback.and_then(|codec| codec.is_lead_byte) {
        Some(is_lead) => dbcs_complete_len(window, is_lead).max(1),
        None => utf8_end.max(1),
    })
}

fn forced_segment_cut(window: &[u8], fallback: Option<FallbackCodec>) -> usize {
    if let Some(cut) = fixed_segment_cut(window, fallback) {
        return cut;
    }
    complete_utf8_len(window).max(1)
}

fn largest_joint_utf8_dbcs_boundary(valid_utf8: &[u8], is_lead: DbcsLeadFn) -> usize {
    let Ok(text) = std::str::from_utf8(valid_utf8) else {
        return 0;
    };
    let mut index = 0;
    let mut best = 0;
    while index < valid_utf8.len() {
        let step = if is_lead(valid_utf8[index]) { 2 } else { 1 };
        if index + step > valid_utf8.len() {
            break;
        }
        index += step;
        if text.is_char_boundary(index) {
            best = index;
        }
    }
    best
}

fn dbcs_complete_len(bytes: &[u8], is_lead: DbcsLeadFn) -> usize {
    let mut index = 0;
    while index < bytes.len() {
        index += if is_lead(bytes[index]) { 2 } else { 1 };
    }
    if index > bytes.len() {
        bytes.len() - 1
    } else {
        bytes.len()
    }
}

fn bounded_head(text: &str, max_bytes: usize) -> &str {
    let mut end = text.len().min(max_bytes);
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

fn push_bounded_head(head: &mut String, head_full: &mut bool, piece: &str, max_bytes: usize) {
    if *head_full || piece.is_empty() {
        return;
    }
    let remaining = max_bytes.saturating_sub(head.len());
    if piece.len() <= remaining {
        head.push_str(piece);
        if head.len() == max_bytes {
            *head_full = true;
        }
        return;
    }
    head.push_str(bounded_head(piece, remaining));
    *head_full = true;
}

fn push_bounded_tail(tail: &mut String, piece: &str, max_bytes: usize) {
    if max_bytes == 0 || piece.is_empty() {
        return;
    }
    tail.push_str(piece);
    let cap = max_bytes.saturating_mul(2).max(max_bytes + 4096);
    if tail.len() > cap {
        let mut start = tail.len() - max_bytes;
        while start > 0 && !tail.is_char_boundary(start) {
            start -= 1;
        }
        tail.drain(..start);
    }
}

fn bounded_tail(text: &str, max_bytes: usize) -> String {
    let mut start = text.len().saturating_sub(max_bytes);
    while !text.is_char_boundary(start) {
        start += 1;
    }
    text[start..].to_owned()
}

fn decode_file_head_tail(
    file: &mut File,
    max_bytes: usize,
    fallback: Option<FallbackCodec>,
) -> io::Result<(String, String, usize)> {
    let head_bytes = max_bytes / 2;
    let tail_bytes = max_bytes - head_bytes;
    let mut decoder = FallbackDecoder::with_fallback(fallback);
    let mut head = String::new();
    let mut head_full = head_bytes == 0;
    let mut tail = String::new();
    let mut decoded_total = 0usize;
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        let piece = decoder.push(&buf[..n]);
        decoded_total += piece.len();
        push_bounded_head(&mut head, &mut head_full, &piece, head_bytes);
        push_bounded_tail(&mut tail, &piece, tail_bytes);
    }
    let rest = decoder.finish();
    decoded_total += rest.len();
    push_bounded_head(&mut head, &mut head_full, &rest, head_bytes);
    push_bounded_tail(&mut tail, &rest, tail_bytes);
    Ok((head, bounded_tail(&tail, tail_bytes), decoded_total))
}

#[cfg(windows)]
fn platform_fallback_codec() -> Option<FallbackCodec> {
    let code_page = tiechui_exec::windows_ansi_code_page();
    if code_page == 0 || code_page == tiechui_exec::WINDOWS_CP_UTF8 {
        return None;
    }
    Some(FallbackCodec::new(
        tiechui_exec::decode_windows_ansi,
        dbcs_lead_fn(code_page),
    ))
}

#[cfg(not(windows))]
fn platform_fallback_codec() -> Option<FallbackCodec> {
    None
}

#[cfg(windows)]
fn dbcs_lead_fn(code_page: u32) -> Option<DbcsLeadFn> {
    match code_page {
        932 => Some(is_shift_jis_lead_byte),
        936 | 949 | 950 => Some(is_cjk_dbcs_lead_byte),
        _ => None,
    }
}

#[cfg(windows)]
fn is_shift_jis_lead_byte(byte: u8) -> bool {
    (0x81..=0x9f).contains(&byte) || (0xe0..=0xfc).contains(&byte)
}

#[cfg(windows)]
fn is_cjk_dbcs_lead_byte(byte: u8) -> bool {
    (0x81..=0xfe).contains(&byte)
}

#[derive(Debug, Clone, Copy)]
pub enum Policy {
    Head,
    Tail,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Truncation {
    pub content: String,
    pub truncated: bool,
    pub truncated_by: Option<&'static str>,
    pub total_lines: usize,
    pub total_bytes: usize,
    pub output_lines: usize,
    pub output_bytes: usize,
    pub last_line_partial: bool,
    pub first_line_exceeds_limit: bool,
    pub max_lines: usize,
    pub max_bytes: usize,
}

pub fn truncate(text: &str, policy: Policy, max_lines: usize, max_bytes: usize) -> Truncation {
    let lines: Vec<_> = text.split_terminator('\n').collect();
    let mut result = Truncation {
        content: text.into(),
        truncated: false,
        truncated_by: None,
        total_lines: lines.len(),
        total_bytes: text.len(),
        output_lines: lines.len(),
        output_bytes: text.len(),
        last_line_partial: false,
        first_line_exceeds_limit: false,
        max_lines,
        max_bytes,
    };
    if lines.len() <= max_lines && text.len() <= max_bytes {
        return result;
    }
    result.truncated = true;
    result.truncated_by = Some("lines");
    if matches!(policy, Policy::Head) && lines.first().is_some_and(|line| line.len() > max_bytes) {
        result.content.clear();
        result.output_lines = 0;
        result.output_bytes = 0;
        result.truncated_by = Some("bytes");
        result.first_line_exceeds_limit = true;
        return result;
    }
    let mut selected = Vec::new();
    let mut bytes = 0;
    let ordered: Box<dyn Iterator<Item = &&str>> = match policy {
        Policy::Head => Box::new(lines.iter()),
        Policy::Tail => Box::new(lines.iter().rev()),
    };
    for &line in ordered.take(max_lines) {
        let size = line.len() + usize::from(!selected.is_empty());
        if bytes + size > max_bytes {
            result.truncated_by = Some("bytes");
            if selected.is_empty() {
                match policy {
                    Policy::Head => result.first_line_exceeds_limit = true,
                    Policy::Tail => {
                        let mut start = line.len().saturating_sub(max_bytes);
                        while !line.is_char_boundary(start) {
                            start += 1;
                        }
                        selected.push(&line[start..]);
                        result.last_line_partial = true;
                    }
                }
            }
            break;
        }
        selected.push(line);
        bytes += size;
    }
    // The line limit takes precedence, even for a single partial tail line.
    if selected.len() >= max_lines {
        result.truncated_by = Some("lines");
    }
    if matches!(policy, Policy::Tail) {
        selected.reverse();
    }
    result.content = selected.join("\n");
    result.output_lines = selected.len();
    result.output_bytes = result.content.len();
    result
}

pub fn format_size(bytes: usize) -> String {
    if bytes < 1024 {
        format!("{bytes}B")
    } else {
        let (unit, divisor) = if bytes < 1024 * 1024 {
            ("KB", 1024_u128)
        } else {
            ("MB", 1024_u128 * 1024)
        };
        // JavaScript toFixed rounds exact positive ties up, unlike Rust's formatting.
        let tenths = (bytes as u128 * 10 + divisor / 2) / divisor;
        format!("{}.{}{unit}", tenths / 10, tenths % 10)
    }
}

/// Bounded head collection with complete decoded statistics, shared by file tools.
pub struct TextHead {
    prefix: Vec<u16>,
    bytes: usize,
    newlines: usize,
    ends_in_newline: bool,
    max_lines: usize,
}

impl TextHead {
    pub fn new(max_lines: usize) -> Self {
        Self {
            prefix: Vec::new(),
            bytes: 0,
            newlines: 0,
            ends_in_newline: false,
            max_lines,
        }
    }

    pub fn append(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        self.bytes += text.len();
        self.newlines += text.bytes().filter(|&byte| byte == b'\n').count();
        self.ends_in_newline = text.ends_with('\n');
        let available = (DEFAULT_MAX_BYTES + 1).saturating_sub(self.prefix.len());
        self.prefix.extend(text.encode_utf16().take(available));
    }

    pub fn finish(&self) -> Truncation {
        let mut result = truncate(
            &String::from_utf16_lossy(&self.prefix),
            Policy::Head,
            self.max_lines,
            DEFAULT_MAX_BYTES,
        );
        result.total_bytes = self.bytes;
        result.total_lines = if self.bytes == 0 {
            0
        } else {
            self.newlines + usize::from(!self.ends_in_newline)
        };
        result
    }
}

pub struct Snapshot {
    pub truncation: Truncation,
    pub full_output_path: Option<PathBuf>,
    pub last_line_bytes: usize,
    /// False once the log reached its size limit; the file then holds only the start.
    pub log_complete: bool,
}

impl Snapshot {
    pub fn text(&self, empty: &str) -> String {
        let t = &self.truncation;
        let mut text = if t.content.is_empty() {
            empty.into()
        } else {
            t.content.clone()
        };
        if t.truncated
            && let Some(path) = &self.full_output_path
        {
            let start = t.total_lines - t.output_lines + 1;
            let end = t.total_lines;
            let notice = if t.last_line_partial {
                format!(
                    "Showing last {} of line {end} (line is {})",
                    format_size(t.output_bytes),
                    format_size(self.last_line_bytes)
                )
            } else if t.truncated_by == Some("lines") {
                format!("Showing lines {start}-{end} of {}", t.total_lines)
            } else {
                format!(
                    "Showing lines {start}-{end} of {} ({} limit)",
                    t.total_lines,
                    format_size(t.max_bytes)
                )
            };
            let log = if self.log_complete {
                "Full output".into()
            } else {
                format!("Output log (first {})", format_size(LOG_LIMIT))
            };
            text.push_str(&format!("\n\n[{notice}. {log}: {}]", path.display()));
        }
        text
    }

    pub fn details(&self) -> Option<serde_json::Value> {
        self.truncation.truncated.then(|| {
            serde_json::json!({
                "truncation": self.truncation,
                "fullOutputPath": self.full_output_path,
            })
        })
    }
}

pub struct OutputAccumulator {
    raw: Vec<u8>,
    decoder: FallbackDecoder,
    tail: String,
    tail_at_boundary: bool,
    structured_head: String,
    structured_tail: String,
    structured_overflowed: bool,
    total_bytes: usize,
    completed_lines: usize,
    last_line_bytes: usize,
    spill: Option<(File, PathBuf)>,
    logged: usize,
    log_limit: Option<usize>,
    finished: bool,
}

impl Default for OutputAccumulator {
    fn default() -> Self {
        Self::new()
    }
}

impl OutputAccumulator {
    pub fn new() -> Self {
        Self::with_fallback(platform_fallback_codec())
    }

    pub fn with_fallback(fallback: Option<FallbackCodec>) -> Self {
        Self {
            raw: Vec::new(),
            decoder: FallbackDecoder::with_fallback(fallback),
            tail: String::new(),
            tail_at_boundary: true,
            structured_head: String::new(),
            structured_tail: String::new(),
            structured_overflowed: false,
            total_bytes: 0,
            completed_lines: 0,
            last_line_bytes: 0,
            spill: None,
            logged: 0,
            log_limit: None,
            finished: false,
        }
    }

    /// Caps the spill file at [`LOG_LIMIT`] for output of unbounded duration.
    pub fn bounded() -> Self {
        Self {
            log_limit: Some(LOG_LIMIT),
            ..Self::new()
        }
    }

    pub fn total_bytes(&self) -> usize {
        self.total_bytes
    }

    /// Decoded text still held in memory and its offset in the decoded stream.
    pub fn retained(&self) -> (usize, &str) {
        (self.total_bytes - self.tail.len(), &self.tail)
    }

    fn log_complete(&self) -> bool {
        self.log_limit.is_none_or(|limit| self.logged <= limit)
    }

    fn total_lines(&self) -> usize {
        self.completed_lines + usize::from(self.last_line_bytes > 0)
    }

    pub fn append(&mut self, data: &[u8]) -> io::Result<()> {
        if self.finished {
            return Err(io::Error::other(
                "Cannot append to a finished output accumulator",
            ));
        }
        let text = self.decoder.push(data);
        self.record_decoded(&text);
        if self.spill.is_none()
            && (self.raw.len() + data.len() > DEFAULT_MAX_BYTES || self.is_truncated())
        {
            self.spill()?;
        }
        let room = self
            .log_limit
            .map_or(data.len(), |limit| limit.saturating_sub(self.logged));
        match &mut self.spill {
            Some((file, _)) => file.write_all(&data[..room.min(data.len())])?,
            None => self.raw.extend_from_slice(data),
        }
        self.logged += data.len();
        Ok(())
    }

    fn record_decoded(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        self.total_bytes += text.len();
        self.completed_lines += text.bytes().filter(|&b| b == b'\n').count();
        self.last_line_bytes = match text.rfind('\n') {
            Some(at) => text.len() - at - 1,
            None => self.last_line_bytes + text.len(),
        };
        self.tail.push_str(text);
        if self.tail.len() > DEFAULT_MAX_BYTES * 4 {
            let mut start = self.tail.len() - DEFAULT_MAX_BYTES * 2;
            while !self.tail.is_char_boundary(start) {
                start += 1;
            }
            self.tail_at_boundary = self.tail.as_bytes()[start - 1] == b'\n';
            self.tail.drain(..start);
        }
        self.record_structured(text);
    }

    fn record_structured(&mut self, text: &str) {
        if !self.structured_overflowed {
            if self.structured_head.len() + text.len() <= STRUCTURED_MAX_BYTES {
                self.structured_head.push_str(text);
                return;
            }
            self.structured_overflowed = true;
            let tail_seed_start = self
                .structured_head
                .len()
                .saturating_sub(STRUCTURED_HALF_BYTES);
            let mut seed_at = tail_seed_start;
            while seed_at > 0 && !self.structured_head.is_char_boundary(seed_at) {
                seed_at -= 1;
            }
            self.structured_tail
                .push_str(&self.structured_head[seed_at..]);
            push_bounded_tail(&mut self.structured_tail, text, STRUCTURED_HALF_BYTES);
            if self.structured_head.len() < STRUCTURED_HALF_BYTES {
                let mut full = false;
                push_bounded_head(
                    &mut self.structured_head,
                    &mut full,
                    text,
                    STRUCTURED_HALF_BYTES,
                );
            } else {
                let keep = bounded_head(&self.structured_head, STRUCTURED_HALF_BYTES).len();
                self.structured_head.truncate(keep);
            }
            return;
        }
        push_bounded_tail(&mut self.structured_tail, text, STRUCTURED_HALF_BYTES);
    }

    fn is_truncated(&self) -> bool {
        self.total_bytes > DEFAULT_MAX_BYTES || self.total_lines() > DEFAULT_MAX_LINES
    }

    fn spill(&mut self) -> io::Result<()> {
        if self.spill.is_some() {
            return Ok(());
        }
        let temp = tempfile::Builder::new()
            .prefix("tc-bash-")
            .suffix(".log")
            .tempfile()?;
        let (mut file, path) = temp.keep().map_err(|error| error.error)?;
        file.write_all(&self.raw)?;
        self.raw.clear();
        self.spill = Some((file, path));
        Ok(())
    }

    pub fn finish(&mut self) -> io::Result<()> {
        if !self.finished {
            let text = self.decoder.finish();
            self.record_decoded(&text);
            self.finished = true;
            if self.is_truncated() {
                self.spill()?;
            }
        }
        Ok(())
    }

    pub fn snapshot(&self) -> Snapshot {
        let text = if self.tail_at_boundary {
            &self.tail
        } else {
            self.tail
                .find('\n')
                .map_or(self.tail.as_str(), |at| &self.tail[at + 1..])
        };
        let mut truncation = truncate(text, Policy::Tail, DEFAULT_MAX_LINES, DEFAULT_MAX_BYTES);
        truncation.truncated = self.is_truncated();
        truncation.truncated_by = if truncation.truncated {
            truncation
                .truncated_by
                .or(Some(if self.total_bytes > DEFAULT_MAX_BYTES {
                    "bytes"
                } else {
                    "lines"
                }))
        } else {
            None
        };
        truncation.total_lines = self.total_lines();
        truncation.total_bytes = self.total_bytes;
        Snapshot {
            truncation,
            full_output_path: self.spill.as_ref().map(|(_, path)| path.clone()),
            last_line_bytes: self.last_line_bytes,
            log_complete: self.log_complete(),
        }
    }

    pub fn full_output(&mut self, max_bytes: usize) -> io::Result<(String, bool)> {
        if !self.log_complete() {
            return Ok((bounded_tail(self.retained().1, max_bytes), true));
        }
        if !self.structured_overflowed {
            if self.total_bytes <= max_bytes {
                return Ok((self.structured_head.clone(), false));
            }
            let head_bytes = max_bytes / 2;
            let tail_bytes = max_bytes - head_bytes;
            let head = bounded_head(&self.structured_head, head_bytes);
            let tail = bounded_tail(&self.structured_head, tail_bytes);
            let omitted = self.total_bytes.saturating_sub(head.len() + tail.len());
            return Ok((
                format!("{head}\n\n[... {omitted} bytes omitted ...]\n\n{tail}"),
                true,
            ));
        }
        if max_bytes <= STRUCTURED_MAX_BYTES {
            let head_bytes = max_bytes / 2;
            let tail_bytes = max_bytes - head_bytes;
            let head = bounded_head(&self.structured_head, head_bytes);
            let tail = bounded_tail(&self.structured_tail, tail_bytes);
            let omitted = self.total_bytes.saturating_sub(head.len() + tail.len());
            return Ok((
                format!("{head}\n\n[... {omitted} bytes omitted ...]\n\n{tail}"),
                true,
            ));
        }
        let fallback = self.decoder.fallback;
        let Some((file, _)) = &mut self.spill else {
            return Ok((decode_bytes(&self.raw, fallback, true), false));
        };
        file.seek(SeekFrom::Start(0))?;
        if self.total_bytes <= max_bytes {
            let mut bytes = Vec::new();
            file.read_to_end(&mut bytes)?;
            return Ok((decode_bytes(&bytes, fallback, true), false));
        }
        let (head, tail, decoded_total) = decode_file_head_tail(file, max_bytes, fallback)?;
        let omitted = decoded_total.saturating_sub(head.len() + tail.len());
        Ok((
            format!("{head}\n\n[... {omitted} bytes omitted ...]\n\n{tail}"),
            true,
        ))
    }
}

/// Compares two JSON values for semantic equivalence, ignoring object key order
/// and exact integer/float differences while distinguishing `-0.0` from `0` and
/// preserving exact decimal precision. Returns `false` above the nesting cap or
/// when an `f64` value has magnitude `>= 2^53` where rounding cannot be ruled out.
pub fn json_equivalent(left: &Value, right: &Value) -> bool {
    json_equivalent_at(left, right, MAX_JSON_EQ_DEPTH)
}

/// Reports whether an MCP `content` array consists of a single plain text block
/// whose raw JSON is semantically equivalent to `structured` under exact decimal
/// comparison without lossy intermediate float parsing.
pub fn is_equivalent_text_fallback(structured: &Value, content: &Value) -> bool {
    let Some([block]) = content.as_array().map(Vec::as_slice) else {
        return false;
    };
    let Some(fields) = block.as_object() else {
        return false;
    };
    if fields.len() != 2 || fields.get("type").and_then(Value::as_str) != Some("text") {
        return false;
    }
    fields
        .get("text")
        .and_then(Value::as_str)
        .is_some_and(|raw| raw_json_matches_value(raw, structured))
}

#[derive(Debug, PartialEq, Eq)]
struct CanonicalDecimal {
    negative: bool,
    digits: String,
    exp10: i128,
}

fn split_number_parts(raw: &str) -> Option<(bool, &str, &str, i128)> {
    let (negative, rest) = raw.strip_prefix('-').map_or((false, raw), |t| (true, t));
    let (mantissa, exp) = match rest.find(['e', 'E']) {
        Some(idx) => (&rest[..idx], rest[idx + 1..].parse::<i128>().ok()?),
        None => (rest, 0),
    };
    let (int_part, frac_part) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    Some((negative, int_part, frac_part, exp))
}

fn canonical_decimal(raw: &str) -> Option<CanonicalDecimal> {
    let (negative, int_part, frac_part, exp) = split_number_parts(raw)?;
    let frac_len = i128::try_from(frac_part.len()).ok()?;
    let mut digits = String::with_capacity(int_part.len() + frac_part.len());
    digits.push_str(int_part);
    digits.push_str(frac_part);
    let trimmed_start = digits.trim_start_matches('0');
    if trimmed_start.is_empty() {
        return Some(CanonicalDecimal {
            negative,
            digits: String::new(),
            exp10: 0,
        });
    }
    let trimmed = trimmed_start.trim_end_matches('0');
    let trailing_zeros = i128::try_from(trimmed_start.len() - trimmed.len()).ok()?;
    let exp10 = exp.checked_sub(frac_len)?.checked_add(trailing_zeros)?;
    Some(CanonicalDecimal {
        negative,
        digits: trimmed.to_owned(),
        exp10,
    })
}

fn canonical_from_number(number: &Number) -> Option<CanonicalDecimal> {
    if number.is_u64() || number.is_i64() {
        return canonical_decimal(&number.to_string());
    }
    let f = number.as_f64()?;
    if !f.is_finite() || f.abs() >= MAX_EXACT_F64 {
        return None;
    }
    canonical_decimal(&number.to_string())
}

fn numbers_equal(left: &Number, right: &Number) -> bool {
    canonical_from_number(left)
        .zip(canonical_from_number(right))
        .is_some_and(|(a, b)| a == b)
}

struct JsonEqReader<'a> {
    raw: &'a str,
    pos: usize,
}

impl<'a> JsonEqReader<'a> {
    fn skip_ws(&mut self) {
        let bytes = self.raw.as_bytes();
        while bytes
            .get(self.pos)
            .is_some_and(|b| matches!(b, b' ' | b'\t' | b'\n' | b'\r'))
        {
            self.pos += 1;
        }
    }

    fn consume_byte(&mut self, expected: u8) -> bool {
        if self.raw.as_bytes().get(self.pos) == Some(&expected) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn consume_literal(&mut self, lit: &str) -> bool {
        if self.raw[self.pos..].starts_with(lit) {
            self.pos += lit.len();
            true
        } else {
            false
        }
    }

    fn consume_digits(&mut self) -> usize {
        let start = self.pos;
        let bytes = self.raw.as_bytes();
        while bytes.get(self.pos).is_some_and(u8::is_ascii_digit) {
            self.pos += 1;
        }
        self.pos - start
    }

    fn consume_number_int(&mut self) -> bool {
        match self.raw.as_bytes().get(self.pos) {
            Some(b'0') => {
                self.pos += 1;
                true
            }
            Some(b'1'..=b'9') => {
                self.consume_digits();
                true
            }
            _ => false,
        }
    }

    fn consume_number_frac(&mut self) -> bool {
        !self.consume_byte(b'.') || self.consume_digits() > 0
    }

    fn consume_number_exp(&mut self) -> bool {
        if !matches!(self.raw.as_bytes().get(self.pos), Some(b'e' | b'E')) {
            return true;
        }
        self.pos += 1;
        if matches!(self.raw.as_bytes().get(self.pos), Some(b'+' | b'-')) {
            self.pos += 1;
        }
        self.consume_digits() > 0
    }

    fn read_number(&mut self) -> Option<&'a str> {
        let start = self.pos;
        self.consume_byte(b'-');
        if !self.consume_number_int() || !self.consume_number_frac() || !self.consume_number_exp() {
            return None;
        }
        Some(&self.raw[start..self.pos])
    }

    fn read_string(&mut self) -> Option<String> {
        let bytes = self.raw.as_bytes();
        if bytes.get(self.pos) != Some(&b'"') {
            return None;
        }
        let start = self.pos;
        let mut i = self.pos + 1;
        while i < bytes.len() {
            match bytes[i] {
                b'"' => {
                    let end = i + 1;
                    let decoded = serde_json::from_str::<String>(&self.raw[start..end]).ok()?;
                    self.pos = end;
                    return Some(decoded);
                }
                b'\\' => i = i.checked_add(2)?,
                0x00..=0x1F => return None,
                _ => i += 1,
            }
        }
        None
    }

    fn matches_number(&mut self, expected: &Number) -> bool {
        let Some(raw) = self.read_number() else {
            return false;
        };
        canonical_from_number(expected)
            .zip(canonical_decimal(raw))
            .is_some_and(|(a, b)| a == b)
    }

    fn matches_array(&mut self, expected: &[Value], depth: usize) -> bool {
        if !self.consume_byte(b'[') {
            return false;
        }
        self.skip_ws();
        if self.consume_byte(b']') {
            return expected.is_empty();
        }
        for (idx, item) in expected.iter().enumerate() {
            if idx > 0 && !self.consume_byte(b',') {
                return false;
            }
            if !self.matches_value(item, depth) {
                return false;
            }
            self.skip_ws();
        }
        self.consume_byte(b']')
    }

    fn matches_object_entry(
        &mut self,
        expected: &Map<String, Value>,
        seen: &mut HashSet<String>,
        depth: usize,
    ) -> bool {
        self.skip_ws();
        let Some(key) = self.read_string() else {
            return false;
        };
        let Some(expected_val) = expected.get(&key) else {
            return false;
        };
        if !seen.insert(key) {
            return false;
        }
        self.skip_ws();
        self.consume_byte(b':') && self.matches_value(expected_val, depth)
    }

    fn matches_object(&mut self, expected: &Map<String, Value>, depth: usize) -> bool {
        if !self.consume_byte(b'{') {
            return false;
        }
        self.skip_ws();
        if self.consume_byte(b'}') {
            return expected.is_empty();
        }
        let mut seen = HashSet::with_capacity(expected.len());
        loop {
            if !self.matches_object_entry(expected, &mut seen, depth) {
                return false;
            }
            self.skip_ws();
            if !self.consume_byte(b',') {
                return self.consume_byte(b'}') && seen.len() == expected.len();
            }
        }
    }

    fn matches_value(&mut self, expected: &Value, depth: usize) -> bool {
        let Some(next) = depth.checked_sub(1) else {
            return false;
        };
        self.skip_ws();
        match expected {
            Value::Null => self.consume_literal("null"),
            Value::Bool(b) => self.consume_literal(if *b { "true" } else { "false" }),
            Value::String(s) => self.read_string().is_some_and(|raw| raw == *s),
            Value::Number(n) => self.matches_number(n),
            Value::Array(items) => self.matches_array(items, next),
            Value::Object(map) => self.matches_object(map, next),
        }
    }
}

fn raw_json_matches_value(raw: &str, expected: &Value) -> bool {
    let mut reader = JsonEqReader { raw, pos: 0 };
    if !reader.matches_value(expected, MAX_JSON_EQ_DEPTH) {
        return false;
    }
    reader.skip_ws();
    reader.pos == raw.len()
}

fn arrays_equivalent(left: &[Value], right: &[Value], depth: usize) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right)
            .all(|(a, b)| json_equivalent_at(a, b, depth))
}

fn objects_equivalent(left: &Map<String, Value>, right: &Map<String, Value>, depth: usize) -> bool {
    left.len() == right.len()
        && left.iter().all(|(k, v)| {
            right
                .get(k)
                .is_some_and(|other| json_equivalent_at(v, other, depth))
        })
}

fn json_equivalent_at(left: &Value, right: &Value, depth: usize) -> bool {
    let Some(next) = depth.checked_sub(1) else {
        return false;
    };
    match (left, right) {
        (Value::Null, Value::Null) => true,
        (Value::Bool(a), Value::Bool(b)) => a == b,
        (Value::String(a), Value::String(b)) => a == b,
        (Value::Number(a), Value::Number(b)) => numbers_equal(a, b),
        (Value::Array(a), Value::Array(b)) => arrays_equivalent(a, b, next),
        (Value::Object(a), Value::Object(b)) => objects_equivalent(a, b, next),
        _ => false,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod json_eq_tests {
    use super::*;
    use serde_json::json;

    fn text_block(raw: &str) -> Value {
        json!([{"type": "text", "text": raw}])
    }

    #[test]
    fn json_equivalent_and_text_fallback_handle_edge_cases() {
        assert!(json_equivalent(
            &json!({"b": 2, "a": [1, true, null]}),
            &json!({"a": [1.0, true, null], "b": 2})
        ));
        assert!(!json_equivalent(&json!(-0.0), &json!(0)));
        assert!(!json_equivalent(&json!(-0.0), &json!(0.0)));
        assert!(json_equivalent(&json!(-0.0), &json!(-0.0)));
        assert!(!json_equivalent(
            &json!(9_007_199_254_740_993_u64),
            &json!(9_007_199_254_740_992.0)
        ));
        assert!(is_equivalent_text_fallback(
            &json!({"items": [1, 2]}),
            &text_block(" { \"items\": [1.0, 2] } ")
        ));
        assert!(!is_equivalent_text_fallback(
            &json!({"items": [1, 2]}),
            &json!([{"type": "text", "text": "{\"items\":[1,2]}", "extra": true}])
        ));
    }

    #[test]
    fn exact_decimal_text_fallback_prevents_float_rounding_false_positives() {
        let huge_a: Value = serde_json::from_str("99999999999999999999999999").unwrap();
        assert!(!is_equivalent_text_fallback(
            &huge_a,
            &text_block("99999999999999999999999998")
        ));
        assert!(!is_equivalent_text_fallback(
            &huge_a,
            &text_block("99999999999999999999999999")
        ));
        assert!(!json_equivalent(
            &huge_a,
            &serde_json::from_str::<Value>("99999999999999999999999998").unwrap()
        ));

        assert!(!is_equivalent_text_fallback(
            &json!(0.1),
            &text_block("0.100000000000000000001")
        ));
        assert!(is_equivalent_text_fallback(
            &json!(0.1),
            &text_block("0.10")
        ));
        assert!(is_equivalent_text_fallback(
            &json!(0.1),
            &text_block("1e-1")
        ));
        assert!(is_equivalent_text_fallback(
            &json!(0.1),
            &text_block("100E-3")
        ));

        assert!(is_equivalent_text_fallback(
            &json!(9_007_199_254_740_993_u64),
            &text_block("9007199254740993")
        ));
        assert!(!is_equivalent_text_fallback(
            &json!(9_007_199_254_740_993_u64),
            &text_block("9007199254740992.0")
        ));

        assert!(!is_equivalent_text_fallback(&json!(-0.0), &text_block("0")));
        assert!(!is_equivalent_text_fallback(
            &json!(-0.0),
            &text_block("0.0")
        ));
        assert!(is_equivalent_text_fallback(
            &json!(-0.0),
            &text_block("-0.0")
        ));
        assert!(!is_equivalent_text_fallback(&json!(0), &text_block("-0.0")));
    }

    #[test]
    fn raw_json_fallback_handles_duplicate_keys_unicode_and_syntax_errors() {
        assert!(!is_equivalent_text_fallback(
            &json!({"a": 2}),
            &text_block(r#"{"a":1,"a":2}"#)
        ));
        assert!(!is_equivalent_text_fallback(
            &json!({"a": 2}),
            &text_block(r#"{"a":2,"a":2}"#)
        ));
        assert!(!is_equivalent_text_fallback(
            &json!({"a": 2}),
            &text_block(r#"{"a":2,"\u0061":2}"#)
        ));

        assert!(is_equivalent_text_fallback(
            &json!({"k": "A\u{1F600}"}),
            &text_block(r#"{"k":"\u0041\uD83D\uDE00"}"#)
        ));
        assert!(is_equivalent_text_fallback(
            &json!(null),
            &text_block(" null ")
        ));

        for invalid in [
            "{\"a\":1} trailing",
            "01",
            "1.",
            "1e",
            "1e+",
            "[1,]",
            "{\"a\":1,}",
            "\"\\uD83D\"",
        ] {
            assert!(
                !is_equivalent_text_fallback(&json!(1), &text_block(invalid)),
                "unexpectedly accepted {invalid}"
            );
            assert!(
                !is_equivalent_text_fallback(&json!({"a": 1}), &text_block(invalid)),
                "unexpectedly accepted {invalid}"
            );
        }
    }
}
