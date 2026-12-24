//! Protocol-only rewind list and confirmation panel.

use crate::sheet::{self, Row};
use crate::{prompt::Outcome, theme::Theme, wrap};
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui_core::{
    style::Modifier,
    text::{Line, Span},
};
use tiechui_protocol::{ApprovalDecision, CheckpointStats, RewindPage, RewindPanel};

pub struct Rewind {
    pub panel: RewindPanel,
    action: usize,
}
impl Rewind {
    pub fn new(panel: RewindPanel) -> Self {
        Self { panel, action: 0 }
    }
    pub fn update(&mut self, panel: RewindPanel) {
        let same_item = self.panel.page == panel.page && self.panel.selected == panel.selected;
        let selected_action = same_item
            .then(|| self.actions().get(self.action).map(|action| action.0))
            .flatten();
        self.panel = panel;
        let actions = self.actions();
        self.action = selected_action
            .and_then(|key| actions.iter().position(|action| action.0 == key))
            .unwrap_or(0);
    }
    fn actions(&self) -> Vec<(&'static str, &'static str, &'static str)> {
        if self.panel.page == RewindPage::Recovery {
            return vec![
                (
                    "recover",
                    "Recover pre-operation files?",
                    "Files are checked before recovery. The conversation position is not changed.",
                ),
                ("cancel", "Never mind", "Keep the recovery journal."),
            ];
        }
        let mut actions = vec![];
        if self
            .panel
            .preview
            .as_ref()
            .is_some_and(|stats| stats.error.is_none() && !stats.files.is_empty())
        {
            actions.push((
                "both",
                "Restore code and conversation",
                "Restore tracked files and return this prompt to the editor.",
            ));
        }
        actions.push((
            "conversation",
            "Restore conversation",
            "Keep current files. Return this prompt to the editor without sending it.",
        ));
        if actions.len() == 2 {
            actions.push((
                "code",
                "Restore code",
                "Restore tracked files. Keep the current conversation.",
            ));
        }
        actions.push((
            "back",
            "Never mind",
            "Return to the message list without changing anything.",
        ));
        actions
    }
    fn answer(&self, action: &str) -> Outcome {
        let row = self.panel.rows.get(self.panel.selected);
        Outcome::Answer(ApprovalDecision::Accept {
            content: Some(
                serde_json::json!({"action":action,"entry_id":row.map(|row| &row.entry_id),"session_id":row.map(|row| &row.session_id)}),
            ),
        })
    }
    fn messages_key(&mut self, code: KeyCode) -> Outcome {
        let max = self.panel.rows.len().saturating_sub(1);
        if let Some(next) = nav_index(code, self.panel.selected, max) {
            let changed = next != self.panel.selected;
            self.panel.selected = next;
            return if changed {
                self.answer("move")
            } else {
                Outcome::Open
            };
        }
        if code == KeyCode::Enter {
            return self.answer("preview");
        }
        Outcome::Open
    }

    fn actions_key(&mut self, code: KeyCode) -> Outcome {
        let actions = self.actions();
        let max = actions.len().saturating_sub(1);
        if let Some(next) = nav_index(code, self.action, max) {
            self.action = next;
            return Outcome::Open;
        }
        match code {
            KeyCode::Enter => self.answer(actions[self.action].0),
            KeyCode::Char(number @ '1'..='4') => actions
                .get(number as usize - '1' as usize)
                .map_or(Outcome::Open, |action| self.answer(action.0)),
            _ => Outcome::Open,
        }
    }

    pub fn key(&mut self, key: KeyEvent) -> Outcome {
        if should_ignore_key(key) {
            return Outcome::Open;
        }
        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
            return Outcome::Answer(ApprovalDecision::Cancel);
        }
        if key.code == KeyCode::Esc {
            return if matches!(self.panel.page, RewindPage::Messages | RewindPage::Recovery) {
                Outcome::Answer(ApprovalDecision::Cancel)
            } else {
                self.answer("back")
            };
        }
        match self.panel.page {
            RewindPage::Checking => Outcome::Open,
            RewindPage::Messages => self.messages_key(key.code),
            RewindPage::Actions | RewindPage::Recovery => self.actions_key(key.code),
        }
    }

    fn message_row_line(
        &self,
        index: usize,
        row: &tiechui_protocol::RewindRow,
        width: usize,
        theme: &Theme,
    ) -> Line<'static> {
        let chosen = index == self.panel.selected;
        let accent = theme.accent.add_modifier(Modifier::BOLD);
        let text = if row.text.is_empty() {
            "(attachment)".into()
        } else {
            clean(&row.text)
        };
        let mut left = vec![
            Span::raw("  "),
            if chosen {
                Span::styled("› ", accent)
            } else {
                Span::raw("  ")
            },
            if chosen {
                Span::styled(text, accent)
            } else {
                Span::raw(text)
            },
        ];
        if index + 1 == self.panel.rows.len() {
            left.push(Span::styled("  latest", theme.dim));
        }
        let mut right = summary(row.stats.as_ref(), width > 90, theme);
        let at = time(row.timestamp);
        if !at.is_empty() {
            right.push(Span::styled(format!("   {at}"), theme.dim));
        }
        sheet::split(left, right, width)
    }

    fn render_messages_page(
        &self,
        width: usize,
        height: usize,
        theme: &Theme,
    ) -> Vec<Line<'static>> {
        let room = height.saturating_sub(3).max(1);
        let mut body = dim_lines(
            "Pick a prompt to go back to the point before it.",
            2,
            width,
            theme,
        );
        body.push(Line::default());
        let rows = &self.panel.rows;
        let count = room.saturating_sub(body.len()).max(1);
        let start = self
            .panel
            .selected
            .saturating_sub(count / 2)
            .min(rows.len().saturating_sub(count));
        let position =
            (rows.len() > count).then(|| format!("{} / {}", self.panel.selected + 1, rows.len()));
        for (index, row) in rows.iter().enumerate().skip(start).take(count) {
            body.push(self.message_row_line(index, row, width, theme));
        }
        let meta = format!(
            "{} prompt{}",
            rows.len(),
            if rows.len() == 1 { "" } else { "s" }
        );
        let title = sheet::rule(
            theme.accent,
            &[sheet::title("Rewind")],
            &[vec![Span::styled(meta, theme.dim)]],
            width,
        );
        let hints = sheet::hints(
            theme,
            &[("enter", "choose"), ("home/end", "jump"), ("esc", "cancel")],
            position.as_deref(),
            width,
        );
        finish_frame(title, body, hints, width, height, theme)
    }

    fn prompt_quote(&self, width: usize, height: usize, theme: &Theme) -> Vec<Line<'static>> {
        let text = self
            .panel
            .rows
            .get(self.panel.selected)
            .map(|row| row.text.as_str())
            .filter(|text| !text.is_empty())
            .unwrap_or("(attachment)");
        let quote = [Span::raw("  "), Span::styled("│ ", theme.separator)];
        let mut body = wrap::wrap(
            &[Span::styled(clean(text), theme.secondary)],
            width,
            &quote,
            &quote,
        );
        body.truncate(if height < 28 { 1 } else { 3 });
        body.push(Line::default());
        body
    }

    fn render_checking_page(
        &self,
        width: usize,
        height: usize,
        theme: &Theme,
    ) -> Vec<Line<'static>> {
        let mut body = self.prompt_quote(width, height, theme);
        body.extend(dim_lines("Checking checkpoint…", 1, width, theme));
        let title = sheet::rule(
            theme.accent,
            &[
                sheet::title("Restore to before this prompt?"),
                sheet::title("Restore?"),
            ],
            &[vec![Span::styled("checking…", theme.dim)]],
            width,
        );
        let hints = sheet::hints(theme, &[("esc", "back")], None, width);
        finish_frame(title, body, hints, width, height, theme)
    }

    fn render_actions_page(
        &self,
        width: usize,
        height: usize,
        theme: &Theme,
    ) -> Vec<Line<'static>> {
        let room = height.saturating_sub(3).max(1);
        let mut body = self.prompt_quote(width, height, theme);
        let actions = self.actions();
        let rows: Vec<Row> = actions
            .iter()
            .map(|(_, label, _)| Row::new(*label, "", theme))
            .collect();
        let options = sheet::options(&rows, self.action, width, false, theme);
        let mut notes = vec![Line::default()];
        notes.extend(dim_lines(actions[self.action].2, 2, width, theme));
        notes.extend(dim_lines(
            "Bash, manual and other-session edits are not guaranteed to rewind.",
            2,
            width,
            theme,
        ));
        let stats = self.panel.preview.as_ref();
        if let Some(error) = stats.and_then(|stats| stats.error.as_ref()) {
            let indent = [Span::raw("  ")];
            body.extend(
                wrap::wrap(
                    &[Span::styled(clean(error), theme.warning)],
                    width,
                    &indent,
                    &indent,
                )
                .into_iter()
                .take(2),
            );
            body.push(Line::default());
        }
        // The files fill what the actions and notes leave.
        let notes_fit = body.len() + options.len() + notes.len() + 2 <= room;
        let spare = room
            .saturating_sub(body.len() + options.len() + if notes_fit { notes.len() } else { 0 })
            .saturating_sub(1);
        if let Some(stats) = stats.filter(|stats| stats.error.is_none()) {
            append_checkpoint_files(stats, width, spare, theme, &mut body);
        }
        body.extend(options);
        if notes_fit {
            body.extend(notes);
        }
        let range = format!("1-{}", actions.len());
        let meta = summary(self.panel.preview.as_ref(), false, theme);
        let metas: Vec<Vec<Span<'static>>> = if meta.is_empty() { vec![] } else { vec![meta] };
        let title = sheet::rule(
            theme.accent,
            &[
                sheet::title("Restore to before this prompt?"),
                sheet::title("Restore?"),
            ],
            &metas,
            width,
        );
        let hints = sheet::hints(
            theme,
            &[
                ("enter", "confirm"),
                (range.as_str(), "pick"),
                ("esc", "back"),
            ],
            None,
            width,
        );
        finish_frame(title, body, hints, width, height, theme)
    }

    fn render_recovery_page(
        &self,
        width: usize,
        height: usize,
        theme: &Theme,
    ) -> Vec<Line<'static>> {
        let actions = self.actions();
        let rows: Vec<Row> = actions
            .iter()
            .map(|(_, label, _)| Row::new(*label, "", theme))
            .collect();
        let mut body = dim_lines(actions[0].2, 3, width, theme);
        body.push(Line::default());
        body.extend(sheet::options(&rows, self.action, width, false, theme));
        let range = format!("1-{}", actions.len());
        let title = sheet::rule(theme.accent, &[sheet::title("Recovery")], &[], width);
        let hints = sheet::hints(
            theme,
            &[
                ("enter", "confirm"),
                (range.as_str(), "pick"),
                ("esc", "cancel"),
            ],
            None,
            width,
        );
        finish_frame(title, body, hints, width, height, theme)
    }

    pub fn render(&self, width: usize, height: usize, theme: &Theme) -> Vec<Line<'static>> {
        let width = width.max(1);
        match self.panel.page {
            RewindPage::Messages => self.render_messages_page(width, height, theme),
            RewindPage::Checking => self.render_checking_page(width, height, theme),
            RewindPage::Actions => self.render_actions_page(width, height, theme),
            RewindPage::Recovery => self.render_recovery_page(width, height, theme),
        }
    }
}

fn should_ignore_key(key: KeyEvent) -> bool {
    key.kind == KeyEventKind::Release
        || (key.kind == KeyEventKind::Repeat
            && matches!(
                key.code,
                KeyCode::Esc | KeyCode::Enter | KeyCode::Char('1'..='4')
            ))
}

fn nav_index(code: KeyCode, index: usize, max: usize) -> Option<usize> {
    match code {
        KeyCode::Up => Some(index.saturating_sub(1)),
        KeyCode::Down => Some((index + 1).min(max)),
        KeyCode::Home => Some(0),
        KeyCode::End => Some(max),
        KeyCode::PageUp => Some(index.saturating_sub(5)),
        KeyCode::PageDown => Some((index + 5).min(max)),
        _ => None,
    }
}

fn dim_lines(text: &str, rows: usize, width: usize, theme: &Theme) -> Vec<Line<'static>> {
    let indent = [Span::raw("  ")];
    wrap::wrap(
        &[Span::styled(clean(text), theme.dim)],
        width,
        &indent,
        &indent,
    )
    .into_iter()
    .take(rows)
    .collect()
}

fn append_checkpoint_files(
    stats: &CheckpointStats,
    width: usize,
    spare: usize,
    theme: &Theme,
    body: &mut Vec<Line<'static>>,
) {
    let names: Vec<String> = stats.files.keys().map(|f| clean(f)).collect();
    let column = names.iter().map(|n| wrap::width(n)).max().unwrap_or(0);
    let limit = if names.len() > spare {
        spare.saturating_sub(1)
    } else {
        names.len()
    };
    for (name, counts) in names.iter().zip(stats.files.values()).take(limit) {
        let mut spans = vec![Span::raw(format!(
            "    {name}{}  ",
            " ".repeat(column - wrap::width(name))
        ))];
        spans.extend(counts_text(counts.as_ref(), theme));
        body.push(wrap::fit(spans, width, true));
    }
    if limit < names.len() && spare > 0 {
        body.push(Line::from(Span::styled(
            format!("    … {} more files", names.len() - limit),
            theme.dim,
        )));
    }
    if limit > 0 || spare > 0 {
        body.push(Line::default());
    }
}

fn finish_frame(
    title: Line<'static>,
    mut body: Vec<Line<'static>>,
    hints: Line<'static>,
    width: usize,
    height: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    body.truncate(height.saturating_sub(3).max(1));
    sheet::frame(theme.accent, title, body, hints, width)
        .into_iter()
        .map(|line| wrap::fit(line.spans, width, true))
        .take(height.max(1))
        .collect()
}
pub(crate) fn clean(text: &str) -> String {
    text.chars()
        .map(|c| {
            if c.is_control() || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}') {
                ' '
            } else {
                c
            }
        })
        .collect()
}
pub(crate) fn time(timestamp: u64) -> String {
    if timestamp == 0 {
        return String::new();
    }
    let seconds = (timestamp / 1000) as libc::time_t;
    let mut result = std::mem::MaybeUninit::<libc::tm>::uninit();
    #[cfg(unix)]
    let converted = !unsafe { libc::localtime_r(&seconds, result.as_mut_ptr()) }.is_null();
    #[cfg(windows)]
    let converted = unsafe { libc::localtime_s(result.as_mut_ptr(), &seconds) } == 0;
    if !converted {
        return String::new();
    }
    let result = unsafe { result.assume_init() };
    format!("{:02}:{:02}", result.tm_hour, result.tm_min)
}
fn counts_text(counts: Option<&tiechui_protocol::LineStats>, theme: &Theme) -> Vec<Span<'static>> {
    match counts {
        Some(counts) => vec![
            Span::styled(format!("+{}", counts.added), theme.success),
            Span::raw(" "),
            Span::styled(format!("−{}", counts.removed), theme.error),
        ],
        None => vec![Span::styled("line counts unavailable", theme.dim)],
    }
}
fn summary(stats: Option<&CheckpointStats>, more: bool, theme: &Theme) -> Vec<Span<'static>> {
    let Some(stats) = stats else {
        return vec![Span::styled("checking…", theme.dim)];
    };
    if stats.error.is_some() {
        return vec![Span::styled("code restore unavailable", theme.warning)];
    }
    let count = stats.files.len();
    if count == 0 {
        return vec![Span::styled("no code changes", theme.dim)];
    }
    let unavailable = stats
        .files
        .values()
        .filter(|counts| counts.is_none())
        .count();
    let sum = stats.files.values().flatten().fold(
        tiechui_protocol::LineStats::default(),
        |mut sum, counts| {
            sum.added += counts.added;
            sum.removed += counts.removed;
            sum
        },
    );
    let mut spans = vec![Span::styled(
        format!("{count} file{} · ", if count == 1 { "" } else { "s" }),
        theme.dim,
    )];
    spans.extend(counts_text((unavailable != count).then_some(&sum), theme));
    if more && unavailable > 0 && unavailable < count {
        spans.push(Span::styled(
            format!(" · {unavailable} uncounted"),
            theme.dim,
        ));
    }
    spans
}
