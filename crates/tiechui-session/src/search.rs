//! Read-only full-text session search primitives: raw JSONL prefiltering,
//! newest-first file collection, pasted-attachment stripping, and snippet building.

use std::cmp::Reverse;
use std::collections::HashSet;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

use regex::{Regex, RegexBuilder, bytes};
use tokio_util::sync::CancellationToken;

use crate::{SessionError, browse, check_cancel};

const MAX_SNIPPET_CHARS: usize = 120;
const SNIPPET_CONTEXT_BEFORE: usize = 40;

#[derive(Debug, Clone)]
pub struct SearchScope {
    pub root: String,
    pub cwds: Vec<PathBuf>,
    pub is_bot: bool,
}

#[derive(Debug, Clone)]
pub struct CandidateFile {
    pub path: PathBuf,
    pub root: String,
    pub is_bot: bool,
    pub modified: SystemTime,
}

pub struct SearchQuery {
    words: Vec<Regex>,
    raw_words: Vec<bytes::Regex>,
}

fn json_escape_word(word: &str) -> String {
    let encoded = serde_json::to_string(word).unwrap_or_else(|_| word.to_owned());
    encoded
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(&encoded)
        .to_owned()
}

fn role_marker_regex() -> Option<&'static bytes::Regex> {
    static ROLE_RE: OnceLock<Option<bytes::Regex>> = OnceLock::new();
    ROLE_RE
        .get_or_init(|| bytes::Regex::new(r#""role":"(?:user|assistant)""#).ok())
        .as_ref()
}

impl SearchQuery {
    /// Splits `query` on whitespace and builds case-insensitive matchers for each word.
    /// Returns `None` when `query` has no non-whitespace words.
    pub fn new(query: &str) -> Option<Self> {
        let mut seen = HashSet::new();
        let unique: Vec<&str> = query
            .split_whitespace()
            .filter(|word| seen.insert(*word))
            .collect();
        if unique.is_empty() {
            return None;
        }
        let mut words = Vec::with_capacity(unique.len());
        let mut raw_words = Vec::with_capacity(unique.len());
        for word in unique {
            let word_re = RegexBuilder::new(&regex::escape(word))
                .case_insensitive(true)
                .build()
                .ok()?;
            let escaped = json_escape_word(word);
            let raw_re = bytes::RegexBuilder::new(&regex::escape(&escaped))
                .case_insensitive(true)
                .build()
                .ok()?;
            words.push(word_re);
            raw_words.push(raw_re);
        }
        raw_words.sort_by_key(|re| Reverse(re.as_str().len()));
        Some(Self { words, raw_words })
    }

    pub fn raw_bytes_may_match(&self, raw: &[u8]) -> bool {
        if !self.raw_words.iter().all(|re| re.is_match(raw)) {
            return false;
        }
        let Some(role_re) = role_marker_regex() else {
            return true;
        };
        raw.split(|&b| b == b'\n')
            .any(|line| role_re.is_match(line) && self.raw_words.iter().all(|re| re.is_match(line)))
    }

    /// Reads `path` into `buf` and checks whether any JSONL line may contain a matching user or
    /// assistant message. Unreadable files return `Ok(false)`; cancellation returns `Err`.
    pub fn file_may_match(
        &self,
        path: &Path,
        buf: &mut Vec<u8>,
        cancel: &CancellationToken,
    ) -> Result<bool, SessionError> {
        check_cancel(path, cancel)?;
        buf.clear();
        let Ok(mut file) = File::open(path) else {
            return Ok(false);
        };
        if file.read_to_end(buf).is_err() {
            return Ok(false);
        }
        check_cancel(path, cancel)?;
        Ok(self.raw_bytes_may_match(buf))
    }

    pub fn matches(&self, text: &str) -> bool {
        self.words.iter().all(|re| re.is_match(text))
    }

    /// Builds a single-line snippet of about 120 characters around the first match with UTF-16
    /// highlight ranges covering every occurrence of every query word inside the snippet.
    pub fn snippet(&self, text: &str) -> (String, Vec<(u32, u32)>) {
        let collapsed = collapse_whitespace(text);
        let first_match = self
            .words
            .iter()
            .filter_map(|re| re.find(&collapsed).map(|m| m.start()))
            .min()
            .unwrap_or(0);
        let (slice, cut_start, cut_end) = snippet_window(&collapsed, first_match);
        let mut snippet = String::with_capacity(slice.len() + 6);
        if cut_start {
            snippet.push('…');
        }
        snippet.push_str(slice);
        if cut_end {
            snippet.push('…');
        }
        let ranges = collect_utf16_ranges(&self.words, slice, u32::from(cut_start));
        (snippet, ranges)
    }
}

/// Drops leading `<pasted-text...>` envelopes so pasted attachment contents are excluded from search.
pub fn strip_leading_pasted_attachments(text: &str) -> &str {
    let mut rest = text;
    while let Some((_, next)) = crate::parse_leading_pasted_envelope(rest) {
        rest = next;
    }
    rest
}

/// Collects deduplicated session `.jsonl` files across `scopes`, sorted by modification time
/// newest first. Missing or unreadable directories are skipped; cancellation returns `Err`.
pub fn collect_candidate_files(
    home: &Path,
    scopes: &[SearchScope],
    cancel: &CancellationToken,
) -> Result<Vec<CandidateFile>, SessionError> {
    check_cancel(home, cancel)?;
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for scope in scopes {
        check_cancel(home, cancel)?;
        collect_scope_files(home, scope, cancel, &mut seen, &mut out)?;
    }
    out.sort_by(|a, b| {
        Reverse(a.modified)
            .cmp(&Reverse(b.modified))
            .then_with(|| a.path.cmp(&b.path))
    });
    Ok(out)
}

fn collect_scope_files(
    home: &Path,
    scope: &SearchScope,
    cancel: &CancellationToken,
    seen: &mut HashSet<PathBuf>,
    out: &mut Vec<CandidateFile>,
) -> Result<(), SessionError> {
    let Ok(dirs) = browse::session_dirs_in(home, &scope.cwds) else {
        return Ok(());
    };
    let mut files = Vec::new();
    let mut diagnostics = Vec::new();
    for dir in dirs {
        if let Err(err) = browse::collect_dir_files(&dir, cancel, &mut files, &mut diagnostics) {
            if cancel.is_cancelled() {
                return Err(err);
            }
            continue;
        }
    }
    for (_raw, path) in files {
        check_cancel(&path, cancel)?;
        push_candidate(path, scope, seen, out);
    }
    Ok(())
}

fn push_candidate(
    path: PathBuf,
    scope: &SearchScope,
    seen: &mut HashSet<PathBuf>,
    out: &mut Vec<CandidateFile>,
) {
    if !seen.insert(path.clone()) {
        return;
    }
    let Ok(meta) = fs::metadata(&path) else {
        return;
    };
    let modified = meta.modified().unwrap_or(UNIX_EPOCH);
    out.push(CandidateFile {
        path,
        root: scope.root.clone(),
        is_bot: scope.is_bot,
        modified,
    });
}

fn collapse_whitespace(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for part in text.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(part);
    }
    out
}

fn char_to_byte(text: &str, target_char: usize) -> usize {
    text.char_indices()
        .nth(target_char)
        .map_or(text.len(), |(byte, _)| byte)
}

fn snippet_window(collapsed: &str, first_match_byte: usize) -> (&str, bool, bool) {
    let total_chars = collapsed.chars().count();
    if total_chars <= MAX_SNIPPET_CHARS {
        return (collapsed, false, false);
    }
    let match_char = collapsed[..first_match_byte].chars().count();
    let start_char = match_char
        .saturating_sub(SNIPPET_CONTEXT_BEFORE)
        .min(total_chars - MAX_SNIPPET_CHARS);
    let end_char = start_char + MAX_SNIPPET_CHARS;
    let start_byte = char_to_byte(collapsed, start_char);
    let end_byte = char_to_byte(collapsed, end_char);
    let cut_start = start_char > 0;
    let cut_end = end_char < total_chars;
    let mut slice = &collapsed[start_byte..end_byte];
    if cut_start {
        slice = slice.trim_start();
    }
    if cut_end {
        slice = slice.trim_end();
    }
    (slice, cut_start, cut_end)
}

fn merge_byte_ranges(mut ranges: Vec<(usize, usize)>) -> Vec<(usize, usize)> {
    ranges.sort_unstable();
    let mut merged: Vec<(usize, usize)> = Vec::with_capacity(ranges.len());
    for (start, end) in ranges {
        if let Some(last) = merged.last_mut()
            && start <= last.1
        {
            last.1 = last.1.max(end);
        } else {
            merged.push((start, end));
        }
    }
    merged
}

fn collect_utf16_ranges(words: &[Regex], slice: &str, prefix_utf16: u32) -> Vec<(u32, u32)> {
    let mut byte_ranges = Vec::new();
    for re in words {
        for m in re.find_iter(slice) {
            if !m.is_empty() {
                byte_ranges.push((m.start(), m.end()));
            }
        }
    }
    let utf16 = |byte_idx: usize| prefix_utf16 + slice[..byte_idx].encode_utf16().count() as u32;
    merge_byte_ranges(byte_ranges)
        .into_iter()
        .map(|(start, end)| (utf16(start), utf16(end)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn slice_utf16(s: &str, start: u32, end: u32) -> String {
        let units: Vec<u16> = s.encode_utf16().collect();
        String::from_utf16(&units[start as usize..end as usize]).unwrap()
    }

    #[test]
    fn session_search_raw_filter_checks_role_and_json_escaping() {
        assert!(SearchQuery::new("   \t\n  ").is_none());

        let q_tool = SearchQuery::new("only_in_tool").unwrap();
        let tool_line = br#"{"id":"1","kind":"message","message":{"role":"tool","content":[{"kind":"tool_result","content":[{"kind":"text","text":"only_in_tool"}]}]}}"#;
        assert!(!q_tool.raw_bytes_may_match(tool_line));

        let q_multi = SearchQuery::new("主题 \"quoted\"").unwrap();
        let split_lines = concat!(
            "{\"id\":\"1\",\"message\":{\"role\":\"user\",\"content\":[{\"kind\":\"text\",\"text\":\"主题\"}]}}\n",
            "{\"id\":\"2\",\"message\":{\"role\":\"assistant\",\"content\":[{\"kind\":\"text\",\"text\":\"\\\"QUOTED\\\"\"}]}}\n",
        );
        assert!(!q_multi.raw_bytes_may_match(split_lines.as_bytes()));

        let same_line = "{\"id\":\"1\",\"message\":{\"role\":\"assistant\",\"content\":[{\"kind\":\"text\",\"text\":\"修复主题和\\\"QUOTED\\\"\"}]}}\n";
        assert!(q_multi.raw_bytes_may_match(same_line.as_bytes()));
    }

    #[test]
    fn session_search_snippet_collapses_windows_merges_and_uses_utf16_offsets() {
        let q = SearchQuery::new("foo obar 主题").unwrap();
        let prefix = "前".repeat(80);
        let suffix = "后".repeat(80);
        let text = format!("{prefix} 🚀\n\tfoobar  主题   FOO {suffix}");
        let (snippet, ranges) = q.snippet(&text);
        assert!(snippet.starts_with('…'));
        assert!(snippet.ends_with('…'));
        assert!(!snippet.contains('\n') && !snippet.contains('\t'));
        assert!(snippet.chars().count() <= MAX_SNIPPET_CHARS + 2);
        let matched: Vec<String> = ranges
            .iter()
            .map(|&(s, e)| slice_utf16(&snippet, s, e))
            .collect();
        assert_eq!(matched, vec!["foobar", "主题", "FOO"]);
    }

    #[test]
    fn session_search_strips_leading_pasted_attachments_only() {
        let with_body = "<pasted-text label=\"粘贴文本 #1\">\nsecret\n</pasted-text>\n\nreal body";
        assert_eq!(strip_leading_pasted_attachments(with_body), "real body");
        let only_paste = "<pasted-text-2 label=\"#1\">\nsecret </pasted-text>\n</pasted-text-2>";
        assert_eq!(strip_leading_pasted_attachments(only_paste), "");
        let inline = "keep <pasted-text label=\"x\">\nsecret\n</pasted-text>";
        assert_eq!(strip_leading_pasted_attachments(inline), inline);
    }
}
