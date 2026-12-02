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
const MAX_JSON_EQ_DEPTH: usize = 64;
const MAX_EXACT_F64: f64 = 9_007_199_254_740_992.0;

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
    pending: Vec<u8>,
    tail: String,
    tail_at_boundary: bool,
    decoded_started: bool,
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
        Self {
            raw: Vec::new(),
            pending: Vec::new(),
            tail: String::new(),
            tail_at_boundary: true,
            decoded_started: false,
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
        self.decode(data, false);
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

    fn decode(&mut self, data: &[u8], finish: bool) {
        self.pending.extend_from_slice(data);
        let mut text = String::new();
        let mut consumed = 0;
        while consumed < self.pending.len() {
            match std::str::from_utf8(&self.pending[consumed..]) {
                Ok(valid) => {
                    text.push_str(valid);
                    consumed = self.pending.len();
                }
                Err(error) => {
                    let valid_end = consumed + error.valid_up_to();
                    // valid_up_to always delimits valid UTF-8.
                    if let Ok(valid) = std::str::from_utf8(&self.pending[consumed..valid_end]) {
                        text.push_str(valid);
                    }
                    consumed = valid_end;
                    match error.error_len() {
                        Some(length) => {
                            text.push('\u{fffd}');
                            consumed += length;
                        }
                        None if finish => {
                            text.push('\u{fffd}');
                            consumed = self.pending.len();
                        }
                        None => break,
                    }
                }
            }
        }
        self.pending.drain(..consumed);
        if !text.is_empty() && !self.decoded_started {
            self.decoded_started = true;
            if text.starts_with('\u{feff}') {
                text.remove(0);
            }
        }
        self.total_bytes += text.len();
        self.completed_lines += text.bytes().filter(|&b| b == b'\n').count();
        self.last_line_bytes = match text.rfind('\n') {
            Some(at) => text.len() - at - 1,
            None => self.last_line_bytes + text.len(),
        };
        self.tail.push_str(&text);
        if self.tail.len() > DEFAULT_MAX_BYTES * 4 {
            let mut start = self.tail.len() - DEFAULT_MAX_BYTES * 2;
            while !self.tail.is_char_boundary(start) {
                start += 1;
            }
            self.tail_at_boundary = self.tail.as_bytes()[start - 1] == b'\n';
            self.tail.drain(..start);
        }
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
            self.decode(&[], true);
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
            let (_, text) = self.retained();
            let mut start = text.len().saturating_sub(max_bytes);
            while !text.is_char_boundary(start) {
                start += 1;
            }
            return Ok((text[start..].to_owned(), true));
        }
        let Some((file, _)) = &mut self.spill else {
            return Ok((decode_full(&self.raw), false));
        };
        let size = file.metadata()?.len() as usize;
        file.seek(SeekFrom::Start(0))?;
        if size <= max_bytes {
            let mut bytes = Vec::with_capacity(size);
            file.read_to_end(&mut bytes)?;
            return Ok((decode_full(&bytes), false));
        }
        let head_bytes = max_bytes / 2;
        let tail_bytes = max_bytes - head_bytes;
        let mut head = vec![0; head_bytes];
        let mut tail = vec![0; tail_bytes];
        file.read_exact(&mut head)?;
        file.seek(SeekFrom::Start((size - tail_bytes) as u64))?;
        file.read_exact(&mut tail)?;
        let mut head_end = head.len();
        // Streaming TextDecoder holds an incomplete final code point back.
        if let Err(error) = std::str::from_utf8(&head) {
            let mut offset = error.valid_up_to();
            while offset < head.len() {
                match std::str::from_utf8(&head[offset..]) {
                    Ok(_) => break,
                    Err(error) => {
                        offset += error.valid_up_to();
                        match error.error_len() {
                            Some(length) => offset += length,
                            None => {
                                head_end = offset;
                                break;
                            }
                        }
                    }
                }
            }
        }
        let tail_start = tail
            .iter()
            .position(|byte| byte & 0xc0 != 0x80)
            .unwrap_or(tail.len());
        Ok((
            format!(
                "{}\n\n[... {} bytes omitted ...]\n\n{}",
                decode_full(&head[..head_end]),
                size - max_bytes,
                decode_full(&tail[tail_start..])
            ),
            true,
        ))
    }
}

fn decode_full(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    text.strip_prefix('\u{feff}').unwrap_or(&text).to_string()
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
