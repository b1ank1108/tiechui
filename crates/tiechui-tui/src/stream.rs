//! Streaming assistant text: newline-complete lines go to scrollback, the rest stays live.

use std::sync::{Arc, Mutex};

use ratatui_core::text::{Line, Span};

use crate::cells;
use crate::markdown;
use crate::theme::Theme;
use crate::wrap;

#[derive(Debug, Clone, Copy)]
struct Fence {
    start: usize,
    ch: u8,
    len: usize,
    quote_depth: usize,
    max_close_indent: usize,
}

#[derive(Debug, Default)]
struct Scanner {
    pos: usize,
    open_fence: Option<Fence>,
    table_start: Option<usize>,
    pending_table: Option<usize>,
    quote_depth: usize,
    list_indent: usize,
    after_blank: bool,
    disable_splits: bool,
    splits: Vec<usize>,
}

#[derive(Debug, Default)]
struct RenderCache {
    layout: Option<(usize, Theme)>,
    frozen_splits: usize,
    frozen_end: usize,
    frozen_lines: Vec<Line<'static>>,
    tail_key: Option<(usize, usize, usize)>,
    tail_lines: Vec<Line<'static>>,
    active_key: Option<(usize, usize)>,
    active_lines: Vec<Line<'static>>,
}

#[derive(Debug, Default)]
pub struct Stream {
    source: String,
    committed_source: usize,
    committed_lines: usize,
    scan: Scanner,
    cache: Mutex<RenderCache>,
}

fn render(source: &str, width: usize, theme: &Theme) -> Vec<Line<'static>> {
    let mut lines = cells::assistant(source, width, theme);
    while lines.last().is_some_and(|line| wrap::line_width(line) == 0) {
        lines.pop();
    }
    lines
}

fn render_chunk(
    source: &str,
    width: usize,
    theme: &Theme,
    first_output: bool,
) -> Vec<Line<'static>> {
    let mut lines = markdown::render(source, width.saturating_sub(2).max(1), theme);
    while lines.last().is_some_and(|line| wrap::line_width(line) == 0) {
        lines.pop();
    }
    lines
        .into_iter()
        .enumerate()
        .map(|(index, mut line)| {
            let prefix = if index == 0 && first_output {
                Span::styled("• ", theme.dim)
            } else if line.spans.is_empty() {
                return line;
            } else {
                Span::raw("  ")
            };
            line.spans.insert(0, prefix);
            line
        })
        .collect()
}

fn same_theme(a: &Theme, b: &Theme) -> bool {
    let same_syntax = match (&a.syntax, &b.syntax) {
        (Some(x), Some(y)) => Arc::ptr_eq(x, y) || x == y,
        (None, None) => true,
        _ => false,
    };
    if !same_syntax {
        return false;
    }
    let styles = |t: &Theme| {
        [
            t.accent,
            t.accent2,
            t.success,
            t.warning,
            t.error,
            t.secondary,
            t.dim,
            t.separator,
            t.table_border,
        ]
    };
    a.palette == b.palette
        && a.user_background == b.user_background
        && a.selection_background == b.selection_background
        && styles(a) == styles(b)
}

fn leading_indent(line: &str) -> usize {
    let mut col = 0;
    for b in line.bytes() {
        match b {
            b' ' => col += 1,
            b'\t' => col += 4 - (col % 4),
            _ => break,
        }
    }
    col
}

fn parse_fence_open(trimmed: &str) -> Option<(u8, usize)> {
    let bytes = trimmed.as_bytes();
    let ch = *bytes.first()?;
    if ch != b'`' && ch != b'~' {
        return None;
    }
    let len = bytes.iter().take_while(|&&b| b == ch).count();
    if len < 3 {
        return None;
    }
    let info = trimmed[len..].trim_end_matches(['\r', '\n']);
    if ch == b'`' && info.contains('`') {
        return None;
    }
    Some((ch, len))
}

fn is_fence_close(trimmed: &str, fence: Fence) -> bool {
    let bytes = trimmed.as_bytes();
    let len = bytes.iter().take_while(|&&b| b == fence.ch).count();
    len >= fence.len
        && trimmed[len..]
            .trim_end_matches(['\r', '\n'])
            .bytes()
            .all(|b| b == b' ' || b == b'\t')
}

fn list_marker_bytes(trimmed: &str) -> Option<usize> {
    let bytes = trimmed.as_bytes();
    let &first = bytes.first()?;
    if matches!(first, b'-' | b'*' | b'+') {
        return bytes
            .get(1)
            .is_none_or(|b| matches!(b, b' ' | b'\t' | b'\r' | b'\n'))
            .then_some(1);
    }
    let digits = bytes.iter().take_while(|b| b.is_ascii_digit()).count();
    let valid = (1..=9).contains(&digits)
        && matches!(bytes.get(digits), Some(b'.' | b')'))
        && bytes
            .get(digits + 1)
            .is_none_or(|b| matches!(b, b' ' | b'\t' | b'\r' | b'\n'));
    valid.then_some(digits + 1)
}

fn is_list_start(trimmed: &str) -> bool {
    list_marker_bytes(trimmed).is_some()
}

fn list_marker_advance(trimmed: &str) -> Option<(usize, usize)> {
    let marker_len = list_marker_bytes(trimmed)?;
    let rest = trimmed[marker_len..].trim_end_matches(['\r', '\n']);
    let pad = if rest.is_empty() {
        1
    } else {
        let col = leading_indent(rest);
        if (1..=4).contains(&col) { col } else { 1 }
    };
    Some((marker_len, marker_len + pad))
}

fn strip_one_quote(line: &str) -> Option<&str> {
    if leading_indent(line) > 3 {
        return None;
    }
    let rest = line.trim_start_matches([' ', '\t']).strip_prefix('>')?;
    Some(
        rest.strip_prefix(' ')
            .or_else(|| rest.strip_prefix('\t'))
            .unwrap_or(rest),
    )
}

fn strip_quotes(mut line: &str) -> (usize, &str) {
    let mut depth = 0;
    while let Some(rest) = strip_one_quote(line) {
        depth += 1;
        line = rest;
    }
    (depth, line)
}

fn strip_n_quotes(mut line: &str, count: usize) -> Option<&str> {
    for _ in 0..count {
        line = strip_one_quote(line)?;
    }
    Some(line)
}

fn contains_unescaped_pipe(text: &str) -> bool {
    let mut escaped = false;
    for b in text.bytes() {
        if escaped {
            escaped = false;
        } else if b == b'\\' {
            escaped = true;
        } else if b == b'|' {
            return true;
        }
    }
    false
}

fn is_delimiter_cell(cell: &str) -> bool {
    let cell = cell.trim();
    let cell = cell.strip_prefix(':').unwrap_or(cell);
    let cell = cell.strip_suffix(':').unwrap_or(cell);
    !cell.is_empty() && cell.bytes().all(|b| b == b'-')
}

fn is_table_delimiter(trimmed: &str) -> bool {
    let s = trimmed.trim_end_matches(['\r', '\n']).trim();
    if !contains_unescaped_pipe(s) {
        return false;
    }
    let inner = s.strip_prefix('|').unwrap_or(s);
    let inner = if inner.ends_with('|') && !inner.ends_with("\\|") {
        &inner[..inner.len() - 1]
    } else {
        inner
    };
    !inner.is_empty() && inner.split('|').all(is_delimiter_cell)
}

fn is_table_header_candidate(rel_indent: usize, content: &str) -> bool {
    rel_indent <= 3 && !content.starts_with('#') && contains_unescaped_pipe(content)
}

fn line_disables_splits(indent: usize, trimmed: &str) -> bool {
    indent <= 3
        && (trimmed.starts_with('<') || (trimmed.starts_with('[') && trimmed.contains("]:")))
}

fn tail_disables_splits(tail: &str) -> bool {
    let (_, after_quotes) = strip_quotes(tail);
    line_disables_splits(leading_indent(after_quotes), after_quotes.trim_start())
}

impl Scanner {
    fn advance(&mut self, source: &str) {
        let Some(rel_nl) = source[self.pos..].rfind('\n') else {
            return;
        };
        let end = self.pos + rel_nl + 1;
        let mut offset = self.pos;
        for line in source[self.pos..end].split_inclusive('\n') {
            self.scan_line(offset, line);
            offset += line.len();
        }
        self.pos = end;
    }

    fn check_open_fence(&mut self, line: &str) -> bool {
        let Some(fence) = self.open_fence else {
            return false;
        };
        let Some(after_quotes) = strip_n_quotes(line, fence.quote_depth) else {
            self.open_fence = None;
            return false;
        };
        let indent = leading_indent(after_quotes);
        let trimmed = after_quotes.trim_start_matches([' ', '\t']);
        if indent <= fence.max_close_indent && is_fence_close(trimmed, fence) {
            self.open_fence = None;
        }
        true
    }

    fn peel_list_containers<'a>(&mut self, indent: usize, trimmed: &'a str) -> (usize, &'a str) {
        if indent < self.list_indent {
            self.list_indent = 0;
        }
        let mut base = self.list_indent;
        let mut cur_indent = indent;
        let mut cur = trimmed;
        while cur_indent <= base + 3 {
            let Some((marker_bytes, advance)) = list_marker_advance(cur) else {
                break;
            };
            base = cur_indent + advance;
            let rest = &cur[marker_bytes..];
            cur_indent = cur_indent + marker_bytes + leading_indent(rest);
            cur = rest.trim_start_matches([' ', '\t']);
        }
        self.list_indent = base;
        (cur_indent.saturating_sub(base), cur)
    }

    fn scan_line(&mut self, offset: usize, line: &str) {
        if self.check_open_fence(line) {
            return;
        }
        let indent = leading_indent(line);
        let trimmed = line.trim_start();
        if trimmed.is_empty() {
            self.table_start = None;
            self.pending_table = None;
            self.quote_depth = 0;
            self.after_blank = true;
            return;
        }
        let (quote_depth, after_quotes) = strip_quotes(line);
        if quote_depth != self.quote_depth {
            self.table_start = None;
            self.pending_table = None;
            self.list_indent = 0;
            self.quote_depth = quote_depth;
        }
        let q_indent = leading_indent(after_quotes);
        let q_trimmed = after_quotes.trim_start_matches([' ', '\t']);
        if q_trimmed.trim_end_matches(['\r', '\n']).is_empty() {
            self.table_start = None;
            self.pending_table = None;
            self.after_blank = false;
            return;
        }
        let (rel_indent, content) = self.peel_list_containers(q_indent, q_trimmed);
        self.record_split(offset, indent, trimmed, rel_indent, content);
        self.update_block_hold(offset, quote_depth, rel_indent, content);
    }

    fn record_split(
        &mut self,
        offset: usize,
        indent: usize,
        trimmed: &str,
        rel_indent: usize,
        content: &str,
    ) {
        if line_disables_splits(indent, trimmed) || line_disables_splits(rel_indent, content) {
            self.disable_splits = true;
            self.splits.clear();
        } else if !self.disable_splits
            && self.after_blank
            && offset > 0
            && indent == 0
            && !is_list_start(trimmed)
        {
            self.splits.push(offset);
        }
        self.after_blank = false;
    }

    fn update_block_hold(
        &mut self,
        offset: usize,
        quote_depth: usize,
        rel_indent: usize,
        content: &str,
    ) {
        if rel_indent <= 3
            && let Some((ch, len)) = parse_fence_open(content)
        {
            self.open_fence = Some(Fence {
                start: offset,
                ch,
                len,
                quote_depth,
                max_close_indent: self.list_indent + 3,
            });
            self.table_start = None;
            self.pending_table = None;
            return;
        }
        if let Some(header) = self.pending_table.take()
            && rel_indent <= 3
            && is_table_delimiter(content)
        {
            self.table_start = Some(header);
            return;
        }
        if self.table_start.is_none() && is_table_header_candidate(rel_indent, content) {
            self.pending_table = Some(offset);
        }
    }

    fn stable_end(&self) -> usize {
        self.open_fence
            .map(|fence| fence.start)
            .or(self.table_start)
            .or(self.pending_table)
            .unwrap_or(self.pos)
    }
}

impl RenderCache {
    fn ensure_layout(&mut self, width: usize, theme: &Theme) {
        if self
            .layout
            .as_ref()
            .is_some_and(|(w, t)| *w == width && same_theme(t, theme))
        {
            return;
        }
        *self = Self {
            layout: Some((width, theme.clone())),
            ..Self::default()
        };
    }

    fn reset_frozen(&mut self) {
        self.frozen_splits = 0;
        self.frozen_end = 0;
        self.frozen_lines.clear();
        self.active_key = None;
        self.active_lines.clear();
    }

    fn freeze_up_to(
        &mut self,
        source: &str,
        splits: &[usize],
        limit: usize,
        width: usize,
        theme: &Theme,
    ) {
        if limit < self.frozen_end {
            self.reset_frozen();
        }
        while let Some(&split) = splits.get(self.frozen_splits) {
            if split > limit {
                break;
            }
            let chunk = render_chunk(
                &source[self.frozen_end..split],
                width,
                theme,
                self.frozen_lines.is_empty(),
            );
            if !chunk.is_empty() {
                if !self.frozen_lines.is_empty() {
                    self.frozen_lines.push(Line::default());
                }
                self.frozen_lines.extend(chunk);
            }
            self.frozen_end = split;
            self.frozen_splits += 1;
            self.active_key = None;
            self.active_lines.clear();
        }
    }

    fn active_slice(
        &mut self,
        source: &str,
        limit: usize,
        width: usize,
        theme: &Theme,
    ) -> &[Line<'static>] {
        if self.frozen_end == limit {
            return &[];
        }
        let key = (self.frozen_end, limit);
        if self.active_key != Some(key) {
            self.active_lines = render_chunk(
                &source[self.frozen_end..limit],
                width,
                theme,
                self.frozen_lines.is_empty(),
            );
            self.active_key = Some(key);
        }
        &self.active_lines
    }

    fn slice_rendered(
        frozen: &[Line<'static>],
        active: &[Line<'static>],
        from_line: usize,
    ) -> (usize, Vec<Line<'static>>) {
        let sep = usize::from(!frozen.is_empty() && !active.is_empty());
        let total = frozen.len() + sep + active.len();
        if from_line >= total {
            return (total, Vec::new());
        }
        let mut out = Vec::with_capacity(total - from_line);
        if from_line < frozen.len() {
            out.extend_from_slice(&frozen[from_line..]);
        }
        if sep == 1 && from_line <= frozen.len() {
            out.push(Line::default());
        }
        let active_start = from_line.saturating_sub(frozen.len() + sep);
        if active_start < active.len() {
            out.extend_from_slice(&active[active_start..]);
        }
        (total, out)
    }
}

impl Stream {
    pub fn push(&mut self, delta: &str) {
        self.source.push_str(delta);
        if delta.contains('\n') {
            self.scan.advance(&self.source);
        }
    }

    pub fn source(&self) -> &str {
        &self.source
    }

    fn render_prefix_slice(
        &self,
        cache: &mut RenderCache,
        limit: usize,
        from_line: usize,
        width: usize,
        theme: &Theme,
    ) -> (usize, Vec<Line<'static>>) {
        cache.ensure_layout(width, theme);
        let tail = &self.source[self.scan.pos.min(limit)..limit];
        if self.scan.disable_splits || tail_disables_splits(tail) {
            let rendered = render(&self.source[..limit], width, theme);
            let out = rendered
                .get(from_line.min(rendered.len())..)
                .map(<[_]>::to_vec)
                .unwrap_or_default();
            return (rendered.len(), out);
        }
        cache.freeze_up_to(&self.source, &self.scan.splits, limit, width, theme);
        let _ = cache.active_slice(&self.source, limit, width, theme);
        let active = if cache.frozen_end == limit {
            &[][..]
        } else {
            &cache.active_lines[..]
        };
        RenderCache::slice_rendered(&cache.frozen_lines, active, from_line)
    }

    /// Source newlines are line breaks, so lines before the last newline no longer change.
    pub fn commit(&mut self, width: usize, theme: &Theme) -> Vec<Line<'static>> {
        let end = self.scan.stable_end();
        if end <= self.committed_source {
            return Vec::new();
        }
        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        let (total, out) =
            self.render_prefix_slice(&mut cache, end, self.committed_lines, width, theme);
        self.committed_source = end;
        self.committed_lines = self.committed_lines.max(total);
        if self.committed_source == self.source.len() {
            cache.tail_key = Some((
                self.source.len(),
                self.committed_source,
                self.committed_lines,
            ));
            cache.tail_lines.clear();
        } else {
            cache.tail_key = None;
            cache.tail_lines.clear();
        }
        out
    }

    pub fn tail(&self, width: usize, theme: &Theme) -> Vec<Line<'static>> {
        let key = (
            self.source.len(),
            self.committed_source,
            self.committed_lines,
        );
        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        cache.ensure_layout(width, theme);
        if cache.tail_key == Some(key) {
            return cache.tail_lines.clone();
        }
        let (_, out) = self.render_prefix_slice(
            &mut cache,
            self.source.len(),
            self.committed_lines,
            width,
            theme,
        );
        cache.tail_key = Some(key);
        cache.tail_lines = out.clone();
        out
    }

    pub fn lines(&self, width: usize, theme: &Theme) -> Vec<Line<'static>> {
        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        let (_, out) = self.render_prefix_slice(&mut cache, self.source.len(), 0, width, theme);
        out
    }

    /// The completed item text is authoritative; only lines not yet in scrollback are returned.
    pub fn finish(self, text: &str, width: usize, theme: &Theme) -> Vec<Line<'static>> {
        if text == self.source {
            return self.tail(width, theme);
        }
        let rendered = render(text, width, theme);
        rendered
            .get(self.committed_lines.min(rendered.len())..)
            .map(<[_]>::to_vec)
            .unwrap_or_default()
    }

    pub fn committed(&self) -> bool {
        self.committed_lines > 0
    }

    pub fn history(&self, width: usize, theme: &Theme) -> Vec<Line<'static>> {
        if self.committed_source == 0 {
            return Vec::new();
        }
        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        let (_, out) = self.render_prefix_slice(&mut cache, self.committed_source, 0, width, theme);
        out
    }

    /// Update the committed boundary before replaying history at the new width.
    pub fn resize(&mut self, width: usize, theme: &Theme) {
        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        cache.ensure_layout(width, theme);
        if self.committed_source > 0 {
            let (total, _) = self.render_prefix_slice(
                &mut cache,
                self.committed_source,
                usize::MAX,
                width,
                theme,
            );
            self.committed_lines = total;
            cache.tail_key = None;
            cache.tail_lines.clear();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::palette::ColorLevel;

    const STREAM_MARKDOWN: &str = "\
# Heading 1

Intro paragraph with **bold**, *italic*, `code`, and [link](https://example.com).
Soft break line with 中文 wide chars.

Paragraph right before a list:

- item one
- item two wrapping past a narrow column width cleanly
  - nested bullet

1. first ordered

2. second loose ordered

   continuation paragraph inside item two

3. third ordered

> quoted line one
> quoted line two

```rust
fn demo(x: usize) -> usize {
    x + 1
}
```

~~~
tilde fenced block
with ``` backticks inside
~~~

| Col A | Col B |
| --- | --- |
| 中文 | 42 |

---

Trailing paragraph.";

    fn verify_stream_chunks(
        doc: &str,
        step: usize,
        width: usize,
        theme: &Theme,
        strict_scrollback_parity: bool,
    ) {
        let mut stream = Stream::default();
        let mut out = Vec::new();
        let mut pos = 0;
        while pos < doc.len() {
            let mut next = (pos + step).min(doc.len());
            while next < doc.len() && !doc.is_char_boundary(next) {
                next += 1;
            }
            stream.push(&doc[pos..next]);
            let prev_committed = stream.committed_lines;
            let committed = stream.commit(width, theme);
            let expected_history = if stream.committed_source == 0 {
                Vec::new()
            } else {
                render(&stream.source[..stream.committed_source], width, theme)
            };
            assert_eq!(stream.history(width, theme), expected_history);
            assert_eq!(
                committed,
                expected_history
                    .get(prev_committed.min(expected_history.len())..)
                    .unwrap_or_default()
            );
            out.extend(committed);

            let expected_full = render(stream.source(), width, theme);
            assert_eq!(stream.lines(width, theme), expected_full);
            let tail = stream.tail(width, theme);
            assert_eq!(
                tail,
                expected_full
                    .get(stream.committed_lines.min(expected_full.len())..)
                    .unwrap_or_default()
            );
            if strict_scrollback_parity {
                let mut combined = out.clone();
                combined.extend(tail);
                assert_eq!(combined, expected_full);
            }
            pos = next;
        }
        out.extend(stream.finish(doc, width, theme));
        if strict_scrollback_parity {
            assert_eq!(out, render(doc, width, theme));
        }
    }

    #[test]
    fn incremental_chunks_match_full_render_across_widths_and_blocks() {
        let dark = Theme::fixture(ColorLevel::TrueColor, false);
        let light = Theme::fixture(ColorLevel::TrueColor, true);
        for (width, theme) in [(80, &dark), (40, &dark), (80, &light)] {
            for step in [13, 37, 128] {
                verify_stream_chunks(STREAM_MARKDOWN, step, width, theme, true);
            }
        }
    }

    #[test]
    fn retroactive_and_fallback_markdown_matches_full_render() {
        let theme = Theme::fixture(ColorLevel::TrueColor, false);
        for doc in [
            "See [spec][ref] here.\n\nMiddle block.\n\n[ref]: https://example.com\n",
            "Before\n\n<div>\n\nstill html\n\n</div>\n\nAfter\n",
            "    indented code line 1\n\n    indented code line 2\n\nAfter\n",
            "Setext Heading\n--------------\n\nAfter\n",
            "\n\nLeading blank lines\n\nSecond block\n",
        ] {
            verify_stream_chunks(doc, 11, 80, &theme, false);
        }
    }

    #[test]
    fn quoted_list_fences_and_pipeless_tables_hold_until_complete() {
        let theme = Theme::fixture(ColorLevel::TrueColor, false);
        for doc in [
            "Intro\n\n> ```rust\n> fn quoted() -> usize {\n>     42\n> }\n> ```\n\nAfter\n",
            "- item one\n  ```rust\n  fn in_list() {}\n\n  fn second() {}\n  ```\n\n10. tenth\n    ~~~\n    fenced inside wide marker\n    ~~~\n",
            "Before\n\nCol A | Col B\n--- | ---\n中文 | 42\nplain | 99\n\nAfter\n",
            "Prose with a | pipe that is not a table\nSecond prose line\n\nAfter\n",
            "> ```rust\n> unclosed inside quote\n\nOutside quote paragraph\n",
        ] {
            for step in [7, 19, 64] {
                verify_stream_chunks(doc, step, 80, &theme, true);
            }
        }

        let mut table_stream = Stream::default();
        table_stream.push("Col A | Col B\n");
        assert!(table_stream.commit(80, &theme).is_empty());
        table_stream.push("--- | ---\n1 | 2\n");
        assert!(table_stream.commit(80, &theme).is_empty());
        table_stream.push("\n");
        assert!(!table_stream.commit(80, &theme).is_empty());
    }

    #[test]
    fn tail_cache_reuses_and_invalidates_on_width_theme_push_and_resize() {
        let dark = Theme::fixture(ColorLevel::TrueColor, false);
        let light = Theme::fixture(ColorLevel::TrueColor, true);
        let mut stream = Stream::default();
        stream.push("First paragraph\n\nSecond paragraph\n");
        let committed = stream.commit(80, &dark);
        assert_eq!(committed, render(stream.source(), 80, &dark));
        assert!(stream.tail(80, &dark).is_empty());
        assert!(stream.tail(80, &dark).is_empty());

        stream.push("Uncommitted tail");
        let tail_80 = stream.tail(80, &dark);
        assert_eq!(tail_80, stream.tail(80, &dark));
        assert!(!tail_80.is_empty());

        let tail_light = stream.tail(80, &light);
        assert_eq!(
            tail_light,
            render(stream.source(), 80, &light)[stream.committed_lines..]
        );

        stream.resize(20, &dark);
        assert_eq!(
            stream.history(20, &dark),
            render(&stream.source[..stream.committed_source], 20, &dark)
        );
        let mut full = stream.history(20, &dark);
        full.extend(stream.tail(20, &dark));
        assert_eq!(full, render(stream.source(), 20, &dark));

        let authoritative = "First paragraph\n\nSecond paragraph\nFinal authoritative text";
        let mut finished = stream.history(20, &dark);
        finished.extend(stream.finish(authoritative, 20, &dark));
        assert_eq!(finished, render(authoritative, 20, &dark));
    }
}
