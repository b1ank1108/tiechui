//! The side conversation uses the main transcript cells, composer and status line.

use crate::{
    activity,
    app::{composer_delete_key, composer_selection_key},
    cells::Cell,
    composer::{Composer, Draft},
    pager::Pager,
    paste, sheet,
    status::{self, Phase, Snapshot, StatusLineConfig},
    status_picker::{Outcome as PickerOutcome, StatusPicker},
    theme::Theme,
    tools::View,
    wrap,
};
use crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui_core::{
    style::Style,
    text::{Line, Span},
};
use tiechui_protocol::{BtwAction, BtwView, InputContent};

pub enum Outcome {
    Open,
    Switch,
    Action(BtwAction),
    Model(Option<String>),
    Save(StatusLineConfig),
}
pub fn switch_key(key: KeyEvent, draft_empty: bool) -> bool {
    let ctrl_only =
        key.modifiers.contains(KeyModifiers::CONTROL) && !key.modifiers.contains(KeyModifiers::ALT);
    match key.code {
        KeyCode::Char('/') => ctrl_only,
        KeyCode::Char('7' | '_') => ctrl_only && draft_empty,
        KeyCode::Char('\x1f') => !key.modifiers.contains(KeyModifiers::ALT) && draft_empty,
        _ => false,
    }
}

pub struct Panel {
    pub view: BtwView,
    pub(crate) composer: Composer,
    scroll: Pager,
    full: Option<Pager>,
    thinking: bool,
    /// Replies whose thinking differs from `thinking`, flipped by their control rows.
    unfolded: std::collections::HashSet<usize>,
    picker: Option<StatusPicker>,
    error: Option<String>,
    stash: Option<Draft>,
    history: Option<(usize, Draft)>,
    help: bool,
    width: usize,
    editor_rows: std::ops::Range<usize>,
    composer_copy: Option<String>,
    /// Visible control rows: screen row, reply and the row itself.
    controls: Vec<(usize, usize, Line<'static>)>,
    pointer: Option<(usize, usize)>,
    started: std::time::Instant,
    pub snapshot_time: String,
    pub cursor: Option<(usize, usize)>,
    /// Whether the terminal has focus, for the composer rules.
    pub focused: bool,
}

fn main_state(main_status: &str, phase: Phase, theme: &Theme) -> Option<Span<'static>> {
    if !main_status.is_empty() {
        let style = if main_status.starts_with("needs") {
            theme.warning
        } else if main_status == "failed" {
            theme.error
        } else {
            theme.dim
        };
        return Some(Span::styled(format!("main {main_status}"), style));
    }
    let (label, style) = match phase {
        Phase::Thinking | Phase::Working => ("main working", theme.accent2),
        Phase::Compacting => ("main compacting", theme.accent2),
        Phase::Waiting => ("main waiting", theme.warning),
        Phase::Ready | Phase::Error | Phase::Cancelled => return None,
    };
    Some(Span::styled(label, style))
}

fn render_notice(notice: &str, has_body: bool, width: usize, theme: &Theme) -> Vec<Line<'static>> {
    let cleaned = crate::tools::plain(notice);
    let trimmed = cleaned.trim();
    if trimmed.starts_with("Shared with main conversation") {
        let mut lines = Vec::new();
        if has_body {
            lines.push(Line::default());
        }
        lines.extend(crate::cells::checkpoint_line(
            vec![Span::styled(trimmed.to_owned(), theme.dim)],
            width,
            theme,
        ));
        lines
    } else {
        wrap::wrap(
            &[Span::styled(notice.to_owned(), theme.dim)],
            width,
            &[Span::raw("  ")],
            &[Span::raw("  ")],
        )
    }
}

fn footer_hints(width: usize, theme: &Theme) -> Line<'static> {
    wrap::fit(
        vec![
            Span::raw("  "),
            Span::styled("ctrl+/", theme.secondary),
            Span::styled(" switch · ", theme.dim),
            Span::styled("ctrl+s", theme.secondary),
            Span::styled(" share · ", theme.dim),
            Span::styled("ctrl+c", theme.secondary),
            Span::styled(" close", theme.dim),
        ],
        width,
        true,
    )
}

fn side_snapshot<'a>(view: &'a BtwView, main: &Snapshot<'a>) -> Snapshot<'a> {
    Snapshot {
        model: Some(&view.model),
        thinking: view.thinking,
        context: view.context.as_ref(),
        total: &view.total,
        thread: Some(&view.id),
        phase: if view.busy {
            Phase::Thinking
        } else if view.messages.last().is_some_and(|m| m.error.is_some()) {
            Phase::Error
        } else if view.messages.last().is_some_and(|m| m.interrupted) {
            Phase::Cancelled
        } else {
            Phase::Ready
        },
        ..*main
    }
}

impl Panel {
    pub fn new(view: BtwView) -> Self {
        Self {
            view,
            composer: Composer::default(),
            scroll: Pager::default(),
            full: None,
            thinking: false,
            unfolded: Default::default(),
            picker: None,
            error: None,
            stash: None,
            history: None,
            help: false,
            width: 80,
            editor_rows: 0..0,
            composer_copy: None,
            controls: Vec::new(),
            pointer: None,
            started: std::time::Instant::now(),
            snapshot_time: crate::rewind::time(crate::app::now_ms()),
            cursor: None,
            focused: true,
        }
    }
    /// The side tone while the terminal has focus.
    fn tone(&self, theme: &Theme) -> Style {
        if self.focused && theme.accent2.fg.is_some() {
            theme.accent2
        } else {
            theme.separator
        }
    }
    fn title_rule(&self, width: usize, theme: &Theme) -> Line<'static> {
        let mut metas = Vec::new();
        if !self.snapshot_time.is_empty() {
            metas.push(vec![Span::styled(
                format!("snapshot {}", self.snapshot_time),
                theme.dim,
            )]);
            metas.push(vec![Span::styled(self.snapshot_time.clone(), theme.dim)]);
        }
        sheet::rule(self.tone(theme), &[sheet::title("Side")], &metas, width)
    }
    pub fn update(&mut self, view: BtwView) {
        if view.busy && !self.view.busy {
            self.started = std::time::Instant::now();
        }
        self.view = view;
    }
    pub fn take_copy(&mut self) -> Option<String> {
        self.composer_copy.take()
    }

    pub fn paste_with_path(&mut self, text: &str, cwd: &std::path::Path) {
        if self.full.is_some() || self.picker.is_some() {
            return;
        }
        let normalized = paste::normalize(text);
        if !self.composer.text().trim_start().starts_with('!') {
            let images = paste::images(&normalized, cwd);
            if !images.is_empty() {
                for (mime, data) in images {
                    self.composer.insert_image(mime, data);
                }
                return;
            }
        }
        self.paste(text);
    }

    pub fn paste(&mut self, text: &str) {
        if self.full.is_some() || self.picker.is_some() {
            return;
        }
        let text = paste::normalize(text);
        if crate::composer::should_collapse(&text) {
            self.composer.insert_paste(&text);
        } else {
            self.composer.insert(&text);
        }
    }
    fn editor_active(&self) -> bool {
        self.picker.is_none() && self.full.is_none() && !self.editor_rows.is_empty()
    }

    fn track_composer_pointer(&mut self, event: MouseEvent) -> (usize, isize, usize) {
        let row = usize::from(event.row);
        let column = usize::from(event.column);
        self.pointer = Some((row, column));
        (
            self.width.saturating_sub(2).max(1),
            row as isize - self.editor_rows.start as isize,
            column.saturating_sub(2),
        )
    }

    fn composer_mouse_down(&mut self, event: MouseEvent, now: std::time::Instant) -> bool {
        if event.modifiers.is_empty() && self.editor_rows.contains(&usize::from(event.row)) {
            let (width, row_offset, content_col) = self.track_composer_pointer(event);
            self.composer
                .mouse_down(width, row_offset, content_col, now);
            true
        } else {
            self.composer.clear_selection();
            false
        }
    }

    fn composer_mouse_drag(&mut self, event: MouseEvent) -> bool {
        if !self.composer.is_dragging_selection() {
            return false;
        }
        let (width, row_offset, content_col) = self.track_composer_pointer(event);
        self.composer.mouse_drag(width, row_offset, content_col);
        true
    }

    fn composer_mouse_up(&mut self, event: MouseEvent, copy_on_select: bool) -> bool {
        if !self.composer.is_dragging_selection() {
            return false;
        }
        let (width, row_offset, content_col) = self.track_composer_pointer(event);
        if let Some(text) = self.composer.mouse_up(width, row_offset, content_col)
            && copy_on_select
        {
            self.composer_copy = Some(text);
        }
        true
    }

    pub fn handle_composer_mouse(
        &mut self,
        event: MouseEvent,
        now: std::time::Instant,
        copy_on_select: bool,
    ) -> bool {
        if !self.editor_active() {
            self.composer.end_selection_drag();
            return false;
        }
        match event.kind {
            MouseEventKind::Down(MouseButton::Left) => self.composer_mouse_down(event, now),
            MouseEventKind::Drag(MouseButton::Left) => self.composer_mouse_drag(event),
            MouseEventKind::Up(MouseButton::Left) => self.composer_mouse_up(event, copy_on_select),
            _ => false,
        }
    }

    fn mouse_click(&mut self, row: usize, column: usize) {
        if self.editor_rows.contains(&row) {
            self.composer.click(
                self.width.saturating_sub(2),
                row - self.editor_rows.start,
                column.saturating_sub(2),
            );
        } else if let Some((_, reply, _)) = self.control(row, column) {
            let reply = *reply;
            if !self.unfolded.remove(&reply) {
                self.unfolded.insert(reply);
            }
        }
    }

    pub fn mouse(&mut self, event: MouseEvent) {
        if self.picker.is_some() {
            return;
        }
        let row = usize::from(event.row);
        let column = usize::from(event.column);
        self.pointer = Some((row, column));
        if event.kind == MouseEventKind::Down(MouseButton::Left) && self.full.is_none() {
            self.mouse_click(row, column);
            return;
        }
        let code = match event.kind {
            MouseEventKind::ScrollUp => KeyCode::Up,
            MouseEventKind::ScrollDown => KeyCode::Down,
            _ => return,
        };
        let pager = self.full.as_mut().unwrap_or(&mut self.scroll);
        for _ in 0..3 {
            pager.key(KeyEvent::new(code, KeyModifiers::NONE));
        }
    }
    /// The visible control row under a pointer on its label or padding.
    fn control(&self, row: usize, column: usize) -> Option<&(usize, usize, Line<'static>)> {
        self.controls
            .iter()
            .find(|(at, _, line)| *at == row && crate::cells::on_control(line, column, self.width))
    }

    fn picker_key(&mut self, key: KeyEvent) -> Outcome {
        let Some(picker) = &mut self.picker else {
            return Outcome::Open;
        };
        match picker.key(key) {
            PickerOutcome::Open => Outcome::Open,
            PickerOutcome::Cancel => {
                self.picker = None;
                Outcome::Open
            }
            PickerOutcome::Save(config) => {
                self.picker = None;
                Outcome::Save(config)
            }
        }
    }

    fn full_pager_key(&mut self, key: KeyEvent) {
        let Some(pager) = &mut self.full else {
            return;
        };
        let close = key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('o');
        if close || !pager.key(key) {
            self.full = None;
        }
    }

    fn should_ignore_repeat(&self, key: KeyEvent) -> bool {
        key.kind == KeyEventKind::Repeat
            && key.modifiers.contains(KeyModifiers::CONTROL)
            && (key.code == KeyCode::Char('c')
                || (key.code == KeyCode::Char('d') && self.composer.is_empty()))
    }

    fn dismiss_help(&mut self, key: KeyEvent) -> bool {
        if self.help && matches!(key.code, KeyCode::Esc | KeyCode::Char('?')) {
            self.help = false;
            return true;
        }
        false
    }

    pub fn key(&mut self, key: KeyEvent, config: &StatusLineConfig) -> Outcome {
        let key = crate::app::normalize_ctrl_key(key);
        if key.kind == KeyEventKind::Release {
            return Outcome::Open;
        }
        if self.picker.is_some() {
            return self.picker_key(key);
        }
        if self.full.is_some() {
            self.full_pager_key(key);
            return Outcome::Open;
        }
        if self.should_ignore_repeat(key)
            || self.dismiss_help(key)
            || composer_selection_key(&mut self.composer, &mut self.composer_copy, key)
        {
            return Outcome::Open;
        }
        if switch_key(key, self.composer.is_empty()) {
            return Outcome::Switch;
        }
        self.dispatch_composer_key(key, config)
    }

    fn dispatch_composer_key(&mut self, key: KeyEvent, config: &StatusLineConfig) -> Outcome {
        if self.scroll_key(key) {
            return Outcome::Open;
        }
        match key.code {
            KeyCode::Char(ch) => self.char_key(ch, key.modifiers),
            KeyCode::Esc => self.escape_key(),
            KeyCode::Enter => self.enter_key(key.modifiers, config),
            KeyCode::Backspace | KeyCode::Delete => {
                composer_delete_key(&mut self.composer, key);
                Outcome::Open
            }
            KeyCode::Home | KeyCode::End | KeyCode::Left | KeyCode::Right => {
                self.horizontal_nav_key(key);
                Outcome::Open
            }
            KeyCode::Up | KeyCode::Down => {
                self.vertical_nav_key(key.code == KeyCode::Up);
                Outcome::Open
            }
            _ => Outcome::Open,
        }
    }

    fn scroll_key(&mut self, key: KeyEvent) -> bool {
        let is_scroll = matches!(key.code, KeyCode::PageUp | KeyCode::PageDown)
            || (matches!(key.code, KeyCode::Home | KeyCode::End)
                && key.modifiers.contains(KeyModifiers::CONTROL));
        if is_scroll {
            self.scroll.key(key);
        }
        is_scroll
    }

    fn escape_key(&self) -> Outcome {
        if self.view.busy {
            Outcome::Action(BtwAction::Stop)
        } else if self.composer.is_empty() {
            Outcome::Switch
        } else {
            Outcome::Open
        }
    }

    fn enter_key(&mut self, modifiers: KeyModifiers, config: &StatusLineConfig) -> Outcome {
        if modifiers.intersects(KeyModifiers::SHIFT | KeyModifiers::ALT) {
            self.composer.newline();
            return Outcome::Open;
        }
        self.submit_composer(config)
    }

    fn submit_slash_command(
        &mut self,
        trimmed: &str,
        config: &StatusLineConfig,
    ) -> Option<Outcome> {
        if trimmed == "/statusline" {
            self.composer.clear();
            self.picker = Some(StatusPicker::new(config));
            return Some(Outcome::Open);
        }
        if let Some(rest) = trimmed
            .strip_prefix("/model")
            .filter(|r| r.is_empty() || r.starts_with(char::is_whitespace))
        {
            return Some(self.handle_model_command(rest));
        }
        if trimmed == "/btw" || trimmed.starts_with("/btw ") {
            self.error = Some("A side conversation is already open. Type a follow-up here, or press ctrl + / to return to main.".into());
            return Some(Outcome::Open);
        }
        None
    }

    fn submit_composer(&mut self, config: &StatusLineConfig) -> Outcome {
        let (text, images) = self.composer.submission_without_image_labels();
        let trimmed = text.trim();
        if let Some(outcome) = self.submit_slash_command(trimmed, config) {
            return outcome;
        }
        if self.view.busy {
            self.error = Some("Side reply is still running. Wait for it or press Esc in the side panel before sending another question.".into());
            return Outcome::Open;
        }
        if trimmed.is_empty() && images.is_empty() {
            return Outcome::Open;
        }
        self.composer.clear();
        self.error = None;
        self.history = None;
        self.scroll = Pager::default();
        // Reserve the request immediately, including the trip to the actor.
        self.view.busy = true;
        self.started = std::time::Instant::now();
        let mut content = vec![InputContent::Text { text }];
        content.extend(
            images
                .into_iter()
                .map(|(mime_type, data)| InputContent::Image { mime_type, data }),
        );
        Outcome::Action(BtwAction::Send { content })
    }

    fn char_key(&mut self, ch: char, modifiers: KeyModifiers) -> Outcome {
        let control = modifiers.contains(KeyModifiers::CONTROL);
        let alt = modifiers.contains(KeyModifiers::ALT);
        if control {
            return self.ctrl_char_key(ch, alt);
        }
        if alt {
            self.alt_char_key(ch);
            return Outcome::Open;
        }
        self.plain_char_key(ch);
        Outcome::Open
    }

    fn ctrl_char_key(&mut self, ch: char, alt: bool) -> Outcome {
        match ch {
            'c' if !self.composer.is_empty() => {
                self.composer.discard();
            }
            'c' | 'd' if self.composer.is_empty() => return Outcome::Action(BtwAction::Close),
            's' => return Outcome::Action(BtwAction::Share),
            't' => {
                self.thinking = !self.thinking;
                self.unfolded.clear();
            }
            'o' => self.full = Some(Pager::default()),
            _ => {
                if !self.ctrl_cursor_key(ch) {
                    self.ctrl_edit_key(ch, alt);
                }
            }
        }
        Outcome::Open
    }

    fn ctrl_cursor_key(&mut self, ch: char) -> bool {
        match ch {
            'a' => self.composer.home(),
            'e' => self.composer.end(),
            'b' => self.composer.left(),
            'f' => self.composer.right(),
            _ => return false,
        }
        true
    }

    fn ctrl_edit_key(&mut self, ch: char, alt: bool) {
        match ch {
            'd' => self.composer.delete_forward(),
            'w' => self.composer.delete_word_backward(),
            'u' => self.composer.delete_to_line_start(),
            'k' => self.composer.delete_to_line_end(),
            'y' => self.composer.yank(),
            'j' => self.composer.newline(),
            '-' | '_' | '7' | '\x1f' if !alt => self.composer.undo(),
            _ => {}
        }
    }

    fn alt_char_key(&mut self, ch: char) {
        match ch {
            's' => self.toggle_stash(),
            'b' => self.composer.word_backward(),
            'f' => self.composer.word_forward(),
            'd' => self.composer.delete_word_forward(),
            'y' => self.composer.yank_pop(),
            _ => {}
        }
    }

    fn toggle_stash(&mut self) {
        let draft = self.composer.clear();
        if let Some(stash) = self.stash.take() {
            self.composer.restore(stash);
        }
        if !draft.is_empty() {
            self.stash = Some(draft);
        }
    }

    fn plain_char_key(&mut self, ch: char) {
        match ch {
            '\x1f' => self.composer.undo(),
            '?' if self.composer.is_empty() => self.help = true,
            _ => self.composer.insert(ch.encode_utf8(&mut [0; 4])),
        }
    }

    fn horizontal_nav_key(&mut self, key: KeyEvent) {
        let alt_or_ctrl = key
            .modifiers
            .intersects(KeyModifiers::ALT | KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Home => self.composer.home(),
            KeyCode::End => self.composer.end(),
            KeyCode::Left => {
                if alt_or_ctrl {
                    self.composer.word_backward();
                } else {
                    self.composer.left();
                }
            }
            KeyCode::Right => {
                if alt_or_ctrl {
                    self.composer.word_forward();
                } else {
                    self.composer.right();
                }
            }
            _ => {}
        }
    }

    fn vertical_nav_key(&mut self, up: bool) {
        if !self
            .composer
            .vertical(self.width.saturating_sub(2).max(1), up)
        {
            self.navigate_history(up);
        }
    }

    fn navigate_history(&mut self, up: bool) {
        let rows: Vec<_> = self.view.messages.iter().filter(|m| m.user).collect();
        if let Some((index, draft)) = &mut self.history {
            if up {
                *index = index.saturating_sub(1);
            } else {
                *index += 1;
            }
            if let Some(row) = rows.get(*index) {
                self.composer.set_text(&row.text);
            } else {
                self.composer.restore(draft.clone());
                self.history = None;
            }
        } else if up && !rows.is_empty() {
            self.history = Some((rows.len() - 1, self.composer.draft()));
            self.composer.set_text(&rows[rows.len() - 1].text);
        }
    }

    fn handle_model_command(&mut self, rest: &str) -> Outcome {
        if self.view.busy {
            self.error = Some("Stop the side reply before changing its model.".into());
            return Outcome::Open;
        }
        let spec = rest.trim();
        if spec.is_empty() {
            self.composer.clear();
            self.error = None;
            self.history = None;
            return Outcome::Model(None);
        }
        let valid = !spec.contains(char::is_whitespace)
            && spec
                .split_once('/')
                .is_some_and(|(p, m)| !p.is_empty() && !m.is_empty());
        if valid {
            self.composer.clear();
            self.error = None;
            self.history = None;
            Outcome::Model(Some(spec.into()))
        } else {
            self.error = Some("Usage: /model <provider>/<id> (or /model to choose).".into());
            Outcome::Open
        }
    }

    fn transcript_cells(&self) -> Vec<(usize, Cell)> {
        let mut cells = Vec::new();
        for (reply, row) in self.view.messages.iter().enumerate() {
            if row.user {
                let mut text = row
                    .images
                    .iter()
                    .enumerate()
                    .map(|(i, _)| format!("[Image #{}]", i + 1))
                    .collect::<Vec<_>>();
                text.push(row.text.clone());
                cells.push((reply, Cell::User(crate::tools::plain(&text.join("\n")))));
            } else {
                if !row.thinking.is_empty() {
                    cells.push((reply, Cell::ThinkingSummary(row.thinking.clone())));
                }
                if !row.text.is_empty() {
                    cells.push((reply, Cell::Assistant(row.text.clone())));
                }
                if let Some(error) = &row.error {
                    cells.push((reply, Cell::Error(error.clone())));
                }
            }
        }
        cells
    }

    fn render_body(
        &self,
        width: usize,
        theme: &Theme,
        full: bool,
    ) -> (Vec<Line<'static>>, Vec<(usize, usize)>) {
        let cells = self.transcript_cells();
        let mut body = Vec::new();
        let mut controls = Vec::new();
        for (reply, cell) in &cells {
            let (block, control) = if full {
                (cell.render(width, theme, View::Transcript, true), None)
            } else {
                let unfolded = self.thinking != self.unfolded.contains(reply);
                cell.folded(width, theme, unfolded, self.thinking)
            };
            if !block.is_empty() {
                body.push(Line::default());
                if let Some(row) = control {
                    controls.push((body.len() + row, *reply));
                }
                body.extend(block);
            }
        }
        (body, controls)
    }

    fn render_full_transcript(
        &mut self,
        body: &[Line<'static>],
        width: usize,
        rows: usize,
        theme: &Theme,
    ) -> Option<Vec<Line<'static>>> {
        let tone = self.tone(theme);
        let pager = self.full.as_mut()?;
        let mut shown = pager.viewport(body, rows.saturating_sub(3).max(1));
        shown.resize(rows.saturating_sub(3), Line::default());
        let hints = sheet::hints(
            theme,
            &[("↑↓", "scroll"), ("pgup/pgdn", "page"), ("q", "close")],
            None,
            width,
        );
        let title = sheet::rule(tone, &[sheet::title("Side transcript")], &[], width);
        let mut lines = sheet::frame(tone, title, shown, hints, width);
        lines.drain(..lines.len().saturating_sub(rows));
        Some(lines)
    }

    fn append_body_status(&self, body: &mut Vec<Line<'static>>, width: usize, theme: &Theme) {
        if let Some(error) = &self.error {
            body.extend(Cell::Error(error.clone()).lines(width, theme));
        }
        if let Some(notice) = &self.view.notice {
            body.extend(render_notice(notice, !body.is_empty(), width, theme));
        }
        if self.view.messages.last().is_some_and(|m| m.interrupted) {
            body.push(Line::from(Span::styled(
                "  Side reply interrupted.",
                theme.dim,
            )));
        }
    }

    fn render_footer(
        &self,
        main: &Snapshot<'_>,
        main_status: &str,
        width: usize,
        rows: usize,
        theme: &Theme,
        config: &StatusLineConfig,
    ) -> Vec<Line<'static>> {
        let side = side_snapshot(&self.view, main);
        let mut footer = Vec::new();
        if self.help {
            for text in [
                "enter / ctrl+enter send · shift+enter newline",
                "ctrl+t thinking · ctrl+o transcript · ctrl+s share",
                "/model switch model · /statusline configure footer · alt+s stash · esc back",
            ] {
                footer.extend(wrap::wrap(
                    &[Span::styled(text, theme.dim)],
                    width,
                    &[Span::raw("  ")],
                    &[Span::raw("  ")],
                ));
            }
        }
        let (status_row, overflow) = status::line_with_right(
            config,
            &side,
            width,
            theme,
            main_state(main_status, main.phase, theme),
        );
        footer.push(status_row);
        if let Some(state) = overflow {
            footer.push(wrap::fit(vec![Span::raw("  "), state], width, true));
        }
        footer.push(footer_hints(width, theme));
        footer.truncate(rows.saturating_sub(4));
        footer
    }

    fn working_line(&self, width: usize, theme: &Theme) -> Option<Line<'static>> {
        let working = self.view.busy
            && self
                .view
                .messages
                .last()
                .is_none_or(|m| m.user || m.text.trim().is_empty());
        if !working {
            return None;
        }
        let label = self
            .view
            .messages
            .last()
            .and_then(|m| activity::heading(&m.thinking).map(crate::tools::plain))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "Working".into());
        Some(wrap::fit(
            vec![Span::styled(
                format!(
                    "• {label} ({} • esc to interrupt)",
                    activity::elapsed(self.started.elapsed())
                ),
                theme.dim,
            )],
            width,
            false,
        ))
    }

    fn render_editor(
        &mut self,
        width: usize,
        max_rows: usize,
        theme: &Theme,
    ) -> crate::composer::Rendered {
        let mut editor = self
            .composer
            .render(width, max_rows, Span::raw("› "), theme.dim);
        if self.composer.is_empty() {
            editor.lines[0] = wrap::fit(
                vec![
                    Span::raw("› "),
                    Span::styled("Ask a follow-up question", theme.dim),
                ],
                width,
                false,
            );
        }
        editor
    }

    fn render_viewport(
        &mut self,
        body: &[Line<'static>],
        controls: &[(usize, usize)],
        body_top: usize,
        room: usize,
        theme: &Theme,
        lines: &mut Vec<Line<'static>>,
    ) {
        let viewport = if room > 0 {
            self.scroll.viewport(body, room)
        } else {
            vec![]
        };
        self.controls = (0..viewport.len())
            .filter_map(|offset| {
                let line = self.scroll.line(offset)?;
                let (_, reply) = controls.iter().find(|(at, _)| *at == line)?;
                Some((body_top + offset, *reply, viewport[offset].clone()))
            })
            .collect();
        lines.extend(viewport);
        if let Some((row, column)) = self.pointer
            && self.control(row, column).is_some()
        {
            lines[row] = crate::cells::hovered(&lines[row], theme);
        }
        lines.resize(body_top + room, Line::default());
    }

    pub fn render(
        &mut self,
        width: usize,
        rows: usize,
        theme: &Theme,
        main: &Snapshot<'_>,
        config: &StatusLineConfig,
        main_status: &str,
    ) -> Vec<Line<'static>> {
        self.width = width;
        self.cursor = None;
        if let Some(picker) = &mut self.picker {
            let side = side_snapshot(&self.view, main);
            let (lines, cursor) = picker.render(&side, width, rows, theme);
            self.cursor = Some(cursor);
            return lines;
        }
        let (mut body, controls) = self.render_body(width, theme, self.full.is_some());
        if let Some(lines) = self.render_full_transcript(&body, width, rows, theme) {
            return lines;
        }
        self.append_body_status(&mut body, width, theme);
        let footer = self.render_footer(main, main_status, width, rows, theme, config);
        let working = self.working_line(width, theme);
        let reserve = footer.len() + 3 + usize::from(working.is_some());
        let editor = self.render_editor(
            width,
            rows.saturating_sub(reserve).clamp(1, (rows / 2).max(1)),
            theme,
        );
        let room = rows.saturating_sub(reserve + editor.lines.len());
        let mut lines = vec![self.title_rule(width, theme)];
        let body_top = lines.len();
        self.render_viewport(&body, &controls, body_top, room, theme, &mut lines);
        if let Some(line) = working {
            lines.push(line);
        }
        let tone = self.tone(theme);
        lines.push(sheet::rule(tone, &[], &[], width));
        self.editor_rows = lines.len()..lines.len() + editor.lines.len();
        self.cursor = Some((lines.len() + editor.cursor.0, editor.cursor.1));
        lines.extend(editor.lines);
        lines.push(sheet::rule(tone, &[], &[], width));
        lines.extend(footer);
        lines.truncate(rows);
        lines.resize(rows, Line::default());
        if self
            .cursor
            .is_some_and(|(row, col)| row >= rows || col >= width)
        {
            self.cursor = None;
        }
        lines
    }
}
