//! The transcript pager: the whole conversation expanded on the alternate screen.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui_core::text::{Line, Span};

use crate::sheet;
use crate::theme::Theme;
use crate::wrap;

pub fn page_key(key: KeyEvent) -> KeyCode {
    let control = key.modifiers.contains(KeyModifiers::CONTROL);
    match key.code {
        KeyCode::Char('u') if control => KeyCode::PageUp,
        KeyCode::Char('d') if control => KeyCode::PageDown,
        code => code,
    }
}

#[derive(Debug)]
pub struct Pager {
    offset: usize,
    following: bool,
    height: usize,
    count: usize,
    rows: usize,
}

impl Default for Pager {
    fn default() -> Self {
        Self {
            offset: 0,
            following: true,
            height: 1,
            count: 0,
            rows: 0,
        }
    }
}

impl Pager {
    /// A fixed snapshot starts at its first line rather than following a transcript.
    pub fn from_top() -> Self {
        Self {
            following: false,
            ..Self::default()
        }
    }

    pub fn body_viewport(rows: usize) -> crate::selection::Viewport {
        let rows = rows.max(1);
        let chrome = if rows >= 6 {
            5
        } else if rows >= 3 {
            2
        } else {
            0
        };
        crate::selection::Viewport {
            top: usize::from(chrome > 0),
            height: (rows - chrome).max(1),
            rows,
        }
    }

    pub fn current_viewport(&self, fallback_rows: usize) -> crate::selection::Viewport {
        Self::body_viewport(if self.rows > 0 {
            self.rows
        } else {
            fallback_rows
        })
    }

    pub fn offset(&self) -> usize {
        self.offset
    }

    pub fn sync(&mut self, count: usize, height: usize) {
        self.height = height.max(1);
        self.count = count;
        if self.following {
            self.offset = self.max();
        } else {
            self.offset = self.offset.min(self.max());
            self.following = self.offset >= self.max();
        }
    }

    pub fn freeze(&mut self, count: usize, height: usize) {
        if self.count == 0 {
            self.sync(count, height);
            return;
        }
        self.height = height.max(1);
        self.count = count;
        self.offset = self.offset.min(self.max());
        self.following = self.offset >= self.max();
    }

    /// Shared viewport for alternate-screen inspectors with their own chrome.
    pub fn viewport(&mut self, lines: &[Line<'static>], height: usize) -> Vec<Line<'static>> {
        self.viewport_parts(lines, &[], height)
    }

    pub fn following(&self) -> bool {
        self.following
    }

    pub fn follow(&mut self) {
        self.following = true;
    }

    /// The line drawn at `row` of the last viewport.
    pub fn line(&self, row: usize) -> Option<usize> {
        (row < self.height && self.offset + row < self.count).then_some(self.offset + row)
    }

    /// Scrolls back to `line` when a reader has moved past it; following stays at the bottom.
    pub fn reveal(&mut self, line: usize) {
        if !self.following {
            self.offset = self.offset.min(line);
        }
    }

    pub fn viewport_parts(
        &mut self,
        lines: &[Line<'static>],
        tail: &[Line<'static>],
        height: usize,
    ) -> Vec<Line<'static>> {
        self.sync(lines.len() + tail.len(), height);
        lines
            .iter()
            .chain(tail)
            .skip(self.offset)
            .take(self.height)
            .cloned()
            .collect()
    }

    pub fn position(&self) -> (usize, usize, usize) {
        (
            self.offset + 1,
            (self.offset + self.height).min(self.count),
            self.count,
        )
    }

    fn max(&self) -> usize {
        self.count.saturating_sub(self.height)
    }

    pub fn scroll(&mut self, delta: isize) {
        self.offset = self.offset.saturating_add_signed(delta).min(self.max());
        self.following = self.offset >= self.max();
    }

    fn ctrl_delta(&self, code: KeyCode, page: isize) -> Option<isize> {
        let half = isize::try_from(self.height.div_ceil(2)).unwrap_or(isize::MAX);
        match code {
            KeyCode::Char('b') => Some(-page),
            KeyCode::Char('f') => Some(page),
            KeyCode::Char('u') => Some(-half),
            KeyCode::Char('d') => Some(half),
            _ => None,
        }
    }

    fn nav_delta(code: KeyCode, page: isize) -> Option<isize> {
        match code {
            KeyCode::Up | KeyCode::Char('k') => Some(-1),
            KeyCode::Down | KeyCode::Char('j') => Some(1),
            KeyCode::PageUp => Some(-page),
            KeyCode::PageDown => Some(page),
            KeyCode::Home => Some(isize::MIN),
            KeyCode::End => Some(isize::MAX),
            _ => None,
        }
    }

    fn key_delta(&self, key: KeyEvent) -> Option<isize> {
        let page = isize::try_from(self.height).unwrap_or(isize::MAX);
        if key.modifiers.contains(KeyModifiers::CONTROL)
            && let Some(delta) = self.ctrl_delta(key.code, page)
        {
            return Some(delta);
        }
        if key.code == KeyCode::Char(' ') {
            return Some(if key.modifiers.contains(KeyModifiers::SHIFT) {
                -page
            } else {
                page
            });
        }
        Self::nav_delta(key.code, page)
    }

    /// Returns false when the pager closes.
    pub fn key(&mut self, key: KeyEvent) -> bool {
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc => return false,
            KeyCode::Char('q') if !control => return false,
            KeyCode::Char('c') if control => return false,
            _ => {}
        }
        if let Some(delta) = self.key_delta(key) {
            self.scroll(delta);
        }
        true
    }

    /// Exactly `rows` lines: titled rule, body, plain rule and key hints.
    pub fn render(
        &mut self,
        lines: &[Line<'static>],
        width: usize,
        rows: usize,
        theme: &Theme,
    ) -> Vec<Line<'static>> {
        self.render_with(lines, width, rows, theme, |body, _| body)
    }

    pub fn render_with(
        &mut self,
        lines: &[Line<'static>],
        width: usize,
        rows: usize,
        theme: &Theme,
        transform: impl FnOnce(Vec<Line<'static>>, usize) -> Vec<Line<'static>>,
    ) -> Vec<Line<'static>> {
        let vp = Self::body_viewport(rows);
        self.rows = vp.rows;
        self.sync(lines.len(), vp.height);
        let mut body: Vec<Line<'static>> = lines
            .iter()
            .skip(self.offset)
            .take(self.height)
            .cloned()
            .collect();
        body.resize(self.height, Line::default());
        let body = transform(body, self.offset);
        if vp.top == 0 {
            return body;
        }
        let percent = if self.max() == 0 {
            100
        } else {
            self.offset * 100 / self.max()
        };
        let header = sheet::rule(
            theme.accent,
            &[sheet::title("Transcript")],
            &[vec![Span::styled(format!("{percent}%"), theme.dim)]],
            width,
        );
        let dim = |text: String| wrap::fit(vec![Span::styled(text, theme.dim)], width, false);
        let close = dim("q / ctrl+c to quit · esc back".into());
        let mut screen = vec![header];
        screen.extend(body);
        if vp.rows < 6 {
            screen.push(close);
            return screen;
        }
        screen.push(sheet::rule(theme.accent, &[], &[], width));
        screen.push(dim(
            "↑/↓ to scroll · pgup/pgdn to page · home/end to jump".into()
        ));
        screen.push(close);
        screen.push(Line::default());
        screen
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::palette::ColorLevel;

    fn text(lines: &[Line<'_>]) -> Vec<String> {
        lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect()
    }

    #[test]
    fn follows_the_end_until_scrolled_and_pages_by_visible_height() {
        let theme = Theme::fixture(ColorLevel::TrueColor, false);
        let content: Vec<Line<'static>> = (1..=20).map(|n| Line::from(format!("{n}"))).collect();
        let mut pager = Pager::default();
        let screen = text(&pager.render(&content, 30, 10, &theme));
        assert_eq!(screen.len(), 10);
        assert_eq!(screen[1], "16");
        assert_eq!(screen[5], "20");
        assert!(screen[0].contains(" 100% "));
        pager.key(KeyEvent::new(KeyCode::Char('k'), KeyModifiers::NONE));
        pager.key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        let screen = text(&pager.render(&content, 30, 10, &theme));
        assert_eq!(screen[1], "12");
        pager.key(KeyEvent::new(KeyCode::Home, KeyModifiers::NONE));
        assert_eq!(text(&pager.render(&content, 30, 10, &theme))[1], "1");
        pager.key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE));
        assert_eq!(text(&pager.render(&content, 30, 10, &theme))[1], "6");
        assert!(!pager.key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE)));
    }

    #[test]
    fn renders_transcript_title_rule_with_scroll_percent_and_plain_footer_rule() {
        let theme = Theme::fixture(ColorLevel::TrueColor, false);
        let content: Vec<Line<'static>> = (1..=20).map(|n| Line::from(format!("{n}"))).collect();
        let mut pager = Pager::default();

        let bottom = pager.render(&content, 36, 10, &theme);
        let bottom_text = text(&bottom);
        assert_eq!(bottom_text[0], "── Transcript ────────────── 100% ──");
        assert_eq!(bottom_text[6], "─".repeat(36));

        pager.key(KeyEvent::new(KeyCode::Home, KeyModifiers::NONE));
        let top_text = text(&pager.render(&content, 36, 10, &theme));
        assert_eq!(top_text[0], "── Transcript ──────────────── 0% ──");
    }
}
