//! Question drafts are local until an explicit submission.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui_core::{
    style::{Modifier, Style},
    text::{Line, Span},
};
use serde_json::{Value, json};
use tiechui_protocol::{ApprovalDecision, Question};

use crate::sheet::{self, List, Row};
use crate::tools::plain;
use crate::{composer::Composer, prompt::Outcome, theme::Theme, wrap};

/// What a custom answer is sent as; the list shows it as `Other`.
const OTHER: &str = "None of the above";

#[derive(Default)]
struct Draft {
    selected: Option<usize>,
    committed: bool,
    notes: bool,
    editor: Composer,
}

pub struct Ask {
    questions: Vec<Question>,
    drafts: Vec<Draft>,
    current: usize,
    confirmation: Option<usize>,
    option_offset: usize,
    text_focus: bool,
}

impl Ask {
    pub fn new(questions: Vec<Question>) -> Self {
        let text_focus = questions
            .first()
            .is_some_and(|question| question.options.is_none());
        let drafts = questions
            .iter()
            .map(|question| Draft {
                selected: question.options.as_ref().map(|_| 0),
                notes: question.options.is_none(),
                ..Draft::default()
            })
            .collect();
        Self {
            questions,
            drafts,
            current: 0,
            confirmation: None,
            option_offset: 0,
            text_focus,
        }
    }

    fn answered(&self, index: usize) -> bool {
        let draft = &self.drafts[index];
        draft.committed
            && if self.questions[index].options.is_some() {
                draft.selected.is_some()
            } else {
                !draft.editor.submission().0.trim().is_empty()
            }
    }

    fn unanswered(&self) -> usize {
        (0..self.questions.len())
            .filter(|&i| !self.answered(i))
            .count()
    }

    fn response(&self) -> Outcome {
        let answers: serde_json::Map<String, Value> = self
            .questions
            .iter()
            .enumerate()
            .map(|(i, question)| {
                let mut answers = vec![];
                if self.answered(i) {
                    let draft = &self.drafts[i];
                    if let (Some(options), Some(selected)) = (&question.options, draft.selected) {
                        answers.push(
                            options
                                .get(selected)
                                .map_or(OTHER, |option| &option.label)
                                .to_owned(),
                        );
                    }
                    let (note, _) = draft.editor.submission();
                    if !note.trim().is_empty() {
                        answers.push(format!("user_note: {}", note.trim()));
                    }
                }
                (question.id.clone(), json!({"answers":answers}))
            })
            .collect();
        Outcome::Answer(ApprovalDecision::Accept {
            content: Some(json!({"answers":answers})),
        })
    }

    fn advance(&mut self) -> Outcome {
        self.option_offset = 0;
        if self.current + 1 < self.questions.len() {
            self.current += 1;
        } else if self.unanswered() > 0 {
            self.confirmation = Some(0);
        } else {
            return self.response();
        }
        self.sync_focus();
        Outcome::Open
    }

    fn allows_other(&self, index: usize) -> bool {
        let question = &self.questions[index];
        question.options.is_some() && !question.fixed_options
    }

    fn choice_count(&self, index: usize) -> usize {
        let options = self.questions[index].options.as_ref().map_or(0, Vec::len);
        options + usize::from(self.allows_other(index))
    }

    fn sync_focus(&mut self) {
        let allow_other = self.allows_other(self.current);
        let draft = &mut self.drafts[self.current];
        match &self.questions[self.current].options {
            None => self.text_focus = true,
            Some(options) if allow_other && draft.selected == Some(options.len()) => {
                draft.notes = true;
                self.text_focus = true;
            }
            Some(_) if !allow_other => {
                draft.notes = false;
                self.text_focus = false;
            }
            Some(_) if !draft.notes => self.text_focus = false,
            _ => {}
        }
    }

    fn choose(&mut self, selected: usize) {
        let allow_other = self.allows_other(self.current);
        let draft = &mut self.drafts[self.current];
        let count = self.questions[self.current]
            .options
            .as_ref()
            .map_or(0, Vec::len);
        let was_other = allow_other && draft.selected == Some(count);
        draft.selected = Some(selected);
        draft.committed = false;
        if allow_other && selected == count {
            draft.notes = true;
            self.text_focus = true;
        } else if was_other {
            self.text_focus = false;
            if draft.editor.is_empty() {
                draft.notes = false;
            }
        }
    }

    fn ctrl_c_key(&mut self) -> Outcome {
        if self.confirmation.is_none()
            && self.text_focus
            && let Some(draft) = self.drafts.get_mut(self.current)
            && draft.notes
            && !draft.editor.is_empty()
        {
            draft.editor.clear();
            draft.committed = false;
            return Outcome::Open;
        }
        Outcome::Interrupt(ApprovalDecision::Cancel)
    }

    fn confirmation_key(&mut self, key: KeyEvent) -> Outcome {
        let Some(selected) = &mut self.confirmation else {
            return Outcome::Open;
        };
        match key.code {
            KeyCode::Up | KeyCode::Down | KeyCode::Char('j' | 'k') => *selected = 1 - *selected,
            KeyCode::Char('1') => *selected = 0,
            KeyCode::Char('2') => *selected = 1,
            KeyCode::Enter if *selected == 0 => return self.response(),
            KeyCode::Enter | KeyCode::Backspace | KeyCode::Esc => {
                self.confirmation = None;
                self.option_offset = 0;
                self.current = (0..self.questions.len())
                    .find(|&i| !self.answered(i))
                    .unwrap_or(0);
                self.sync_focus();
            }
            _ => {}
        }
        Outcome::Open
    }

    fn escape_key(&mut self, options: usize) -> Outcome {
        if self.drafts[self.current].notes && options > 0 {
            let draft = &mut self.drafts[self.current];
            draft.editor.clear();
            draft.committed = false;
            draft.notes = false;
            self.text_focus = false;
            return Outcome::Open;
        }
        Outcome::Interrupt(ApprovalDecision::Cancel)
    }

    fn is_prev_question(&self, key: KeyEvent) -> bool {
        match key.code {
            KeyCode::PageUp => true,
            KeyCode::Char('p') => key.modifiers.contains(KeyModifiers::CONTROL),
            KeyCode::Left | KeyCode::Char('h') => !self.text_focus,
            _ => false,
        }
    }

    fn is_next_question(&self, key: KeyEvent) -> bool {
        match key.code {
            KeyCode::PageDown => true,
            KeyCode::Char('n') => key.modifiers.contains(KeyModifiers::CONTROL),
            KeyCode::Right | KeyCode::Char('l') => !self.text_focus,
            _ => false,
        }
    }

    fn question_nav_key(&mut self, key: KeyEvent) -> bool {
        let prev = self.is_prev_question(key);
        let next = self.is_next_question(key);
        if !prev && !next {
            return false;
        }
        self.option_offset = 0;
        let step = if next { 1 } else { self.questions.len() - 1 };
        self.current = (self.current + step) % self.questions.len();
        self.sync_focus();
        true
    }

    fn option_nav_key(&mut self, key: KeyEvent, total: usize) -> bool {
        let is_nav = matches!(key.code, KeyCode::Up | KeyCode::Down)
            || (!self.text_focus && matches!(key.code, KeyCode::Char('j' | 'k')));
        if total == 0 || !is_nav {
            return false;
        }
        let down = matches!(key.code, KeyCode::Down | KeyCode::Char('j'));
        let selected =
            self.drafts[self.current]
                .selected
                .unwrap_or(if down { total - 1 } else { 0 });
        self.choose((selected + if down { 1 } else { total - 1 }) % total);
        true
    }

    fn enter_key(&mut self, key: KeyEvent, options: usize, allow_other: bool) -> Outcome {
        let notes = self.text_focus;
        let draft = &mut self.drafts[self.current];
        if !notes && allow_other && draft.selected == Some(options) {
            draft.notes = true;
            self.text_focus = true;
            return Outcome::Open;
        }
        if key.modifiers.contains(KeyModifiers::SHIFT) && notes {
            draft.editor.newline();
            draft.committed = false;
            return Outcome::Open;
        }
        draft.committed = true;
        self.advance()
    }

    fn toggle_notes(&mut self) {
        let notes = self.text_focus;
        let draft = &mut self.drafts[self.current];
        if notes {
            draft.editor.clear();
            draft.committed = false;
        }
        draft.notes = !notes;
        self.text_focus = !notes;
    }

    fn choice_key(&mut self, key: KeyEvent, options: usize, total: usize) -> Outcome {
        let draft = &mut self.drafts[self.current];
        match key.code {
            KeyCode::Char(' ') => draft.committed = true,
            KeyCode::Backspace | KeyCode::Delete => {
                draft.selected = None;
                draft.editor.clear();
                draft.committed = false;
                draft.notes = false;
            }
            KeyCode::Char(digit @ '1'..='9') if (digit as usize - '1' as usize) < total => {
                let selected = digit as usize - '1' as usize;
                self.choose(selected);
                if selected < options {
                    self.drafts[self.current].committed = true;
                    return self.advance();
                }
            }
            _ => {}
        }
        Outcome::Open
    }

    fn note_cursor_key(&mut self, code: KeyCode) -> bool {
        let editor = &mut self.drafts[self.current].editor;
        match code {
            KeyCode::Left => editor.left(),
            KeyCode::Right => editor.right(),
            KeyCode::Home => editor.home(),
            KeyCode::End => editor.end(),
            KeyCode::Backspace => editor.backspace(),
            KeyCode::Delete => editor.delete_forward(),
            _ => return false,
        }
        true
    }

    fn note_char_key(&mut self, ch: char, modifiers: KeyModifiers) -> bool {
        let control = modifiers.contains(KeyModifiers::CONTROL);
        let editor = &mut self.drafts[self.current].editor;
        match ch {
            'u' if control => editor.delete_to_line_start(),
            'w' if control => editor.delete_word_backward(),
            _ if !control && !modifiers.contains(KeyModifiers::ALT) => {
                editor.insert(&ch.to_string())
            }
            _ => return false,
        }
        true
    }

    fn note_key(&mut self, key: KeyEvent, options: usize) {
        let draft = &mut self.drafts[self.current];
        if key.code == KeyCode::Backspace && options > 0 && draft.editor.is_empty() {
            draft.notes = false;
            self.text_focus = false;
            return;
        }
        let edited = match key.code {
            KeyCode::Char(ch) => self.note_char_key(ch, key.modifiers),
            code => self.note_cursor_key(code),
        };
        if edited {
            self.drafts[self.current].committed = false;
        }
    }

    fn question_key(&mut self, key: KeyEvent, options: usize) -> Outcome {
        let allow_other = self.allows_other(self.current);
        match key.code {
            KeyCode::Tab if allow_other && self.drafts[self.current].selected.is_some() => {
                self.toggle_notes();
                Outcome::Open
            }
            KeyCode::Enter => self.enter_key(key, options, allow_other),
            _ if self.text_focus => {
                self.note_key(key, options);
                Outcome::Open
            }
            _ => self.choice_key(key, options, self.choice_count(self.current)),
        }
    }

    pub fn key(&mut self, key: KeyEvent) -> Outcome {
        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
            return self.ctrl_c_key();
        }
        if self.questions.is_empty() {
            return Outcome::Answer(ApprovalDecision::Cancel);
        }
        if self.confirmation.is_some() {
            return self.confirmation_key(key);
        }
        let options = self.questions[self.current]
            .options
            .as_ref()
            .map_or(0, Vec::len);
        if key.code == KeyCode::Esc {
            return self.escape_key(options);
        }
        if self.question_nav_key(key) || self.option_nav_key(key, self.choice_count(self.current)) {
            return Outcome::Open;
        }
        self.question_key(key, options)
    }

    pub fn paste(&mut self, text: &str) {
        if self.confirmation.is_some()
            || self
                .questions
                .get(self.current)
                .is_some_and(|q| q.options.is_some() && q.fixed_options)
        {
            return;
        }
        if let Some(draft) = self.drafts.get_mut(self.current) {
            draft.notes = true;
            draft.committed = false;
            self.text_focus = true;
            let text = crate::tools::plain(text);
            if crate::composer::should_collapse(&text) {
                draft.editor.insert_paste(&text);
            } else {
                draft.editor.insert(&text);
            }
        }
    }

    fn note_hint(&self) -> Option<(&'static str, &'static str)> {
        if !self.allows_other(self.current) {
            return None;
        }
        let draft = &self.drafts[self.current];
        if draft.notes {
            Some(("tab/esc", "clear note"))
        } else if draft.selected.is_some() {
            Some(("tab", "add note"))
        } else {
            None
        }
    }

    fn hints(&self) -> Vec<(&'static str, &'static str)> {
        let many = self.questions.len() > 1;
        let last = self.current + 1 == self.questions.len();
        let mut pairs = vec![("enter", if last && many { "submit all" } else { "answer" })];
        if let Some(hint) = self.note_hint() {
            pairs.push(hint);
        }
        if many {
            pairs.push(if self.text_focus {
                ("ctrl+p/n", "question")
            } else {
                ("←→", "question")
            });
        }
        if !(self.allows_other(self.current) && self.drafts[self.current].notes) {
            pairs.push(("esc", "interrupt"));
        }
        pairs
    }

    fn header(&self, index: usize) -> String {
        let header = plain(self.questions[index].header.trim());
        if header.is_empty() {
            format!("Question {}", index + 1)
        } else {
            header
        }
    }

    fn render_confirmation(
        &self,
        selected: usize,
        width: usize,
        room: usize,
        theme: &Theme,
    ) -> (Vec<Line<'static>>, Option<(usize, usize)>) {
        let bold = Style::default().add_modifier(Modifier::BOLD);
        let indent = [Span::raw("  ")];
        let missing: Vec<String> = (0..self.questions.len())
            .filter(|&i| !self.answered(i))
            .map(|i| self.header(i))
            .collect();
        let verb = if missing.len() == 1 { "has" } else { "have" };
        let mut body = wrap::wrap(
            &[
                Span::styled(missing.join(", "), bold),
                Span::styled(format!(" {verb} no answer yet."), theme.dim),
            ],
            width,
            &indent,
            &indent,
        );
        body.push(Line::default());
        let back = missing
            .first()
            .map_or_else(String::new, |h| format!(" to {h}"));
        let rows = [
            Row::new("Submit anyway", "", theme),
            Row::new(format!("Go back{back}"), "", theme),
        ];
        body.extend(sheet::options(&rows, selected, width, false, theme));
        body.drain(..body.len().saturating_sub(room));
        let meta = [vec![Span::styled(
            format!("{} unanswered", missing.len()),
            theme.dim,
        )]];
        let pairs = [("enter", "confirm"), ("1-2", "pick"), ("esc", "back")];
        (
            sheet::frame(
                theme.accent,
                sheet::rule(
                    theme.accent,
                    &[sheet::title("Submit anyway?")],
                    &meta,
                    width,
                ),
                body,
                sheet::hints(theme, &pairs, None, width),
                width,
            ),
            None,
        )
    }

    fn question_header(&self, theme: &Theme) -> (Vec<Vec<Span<'static>>>, Vec<Vec<Span<'static>>>) {
        let count = self.questions.len();
        let current = self.current;
        let accent = theme.accent.add_modifier(Modifier::BOLD);
        let mut titles = Vec::new();
        let mut metas = Vec::new();
        if count > 1 {
            let mut tabs = Vec::new();
            for index in 0..count {
                if index > 0 {
                    tabs.push(Span::raw("  "));
                }
                let header = self.header(index);
                if index == current {
                    tabs.push(Span::styled(header, accent));
                } else if self.answered(index) {
                    tabs.push(Span::styled(header, theme.dim));
                    tabs.push(Span::styled(" ✓", theme.success));
                } else {
                    tabs.push(Span::styled(header, theme.secondary));
                }
            }
            titles.push(tabs);
            metas.push(vec![Span::styled(
                format!("{} of {count}", current + 1),
                theme.dim,
            )]);
        }
        titles.push(vec![Span::styled(self.header(current), accent)]);
        (titles, metas)
    }

    fn option_rows(&self, theme: &Theme) -> Vec<Row> {
        let question = &self.questions[self.current];
        question
            .options
            .iter()
            .flatten()
            .map(|option| Row::new(plain(&option.label), plain(&option.description), theme))
            .chain(
                question
                    .options
                    .as_ref()
                    .filter(|_| !question.fixed_options)
                    .map(|_| Row::new("Other", "Type your own answer", theme)),
            )
            .collect()
    }

    fn render_note_editor(
        &mut self,
        options: bool,
        row_count: usize,
        width: usize,
        max_rows: usize,
        theme: &Theme,
    ) -> (Vec<Line<'static>>, (usize, usize)) {
        let bold = Style::default().add_modifier(Modifier::BOLD);
        let lead = if !options {
            2
        } else if row_count <= 9 {
            7
        } else {
            4
        };
        let draft = &mut self.drafts[self.current];
        let placeholder = if !options || draft.selected == Some(row_count - 1) {
            "Type your answer"
        } else {
            "Add a note"
        };
        let marker = if options {
            Span::styled("↳ ", theme.dim)
        } else {
            Span::styled("› ", bold)
        };
        let mut rendered =
            draft
                .editor
                .render(width.saturating_sub(lead), max_rows, marker, theme.dim);
        if draft.editor.is_empty() {
            rendered.lines[0]
                .spans
                .push(Span::styled(placeholder, theme.dim));
        }
        let lines = rendered
            .lines
            .into_iter()
            .map(|line| {
                let mut spans = vec![Span::raw(" ".repeat(lead))];
                spans.extend(line.spans);
                Line::from(spans)
            })
            .collect();
        let (row, column) = rendered.cursor;
        (lines, (row, lead + column))
    }

    fn assemble_choices(
        &mut self,
        mut body: Vec<Line<'static>>,
        choices: &[Vec<Line<'static>>],
        note: Option<(usize, usize)>,
        focus: usize,
        budget: usize,
        width: usize,
    ) -> (Vec<Line<'static>>, Option<(usize, usize)>) {
        self.option_offset = self.option_offset.min(focus);
        while self.option_offset < focus
            && choices[self.option_offset..=focus]
                .iter()
                .map(Vec::len)
                .sum::<usize>()
                > budget
        {
            self.option_offset += 1;
        }
        body.push(Line::default());
        let mut cursor = None;
        let mut remaining = budget;
        for (index, choice) in choices.iter().enumerate().skip(self.option_offset) {
            if remaining == 0 {
                break;
            }
            if index == focus
                && let Some((row, column)) = note
                && self.text_focus
                && row < remaining
            {
                cursor = Some((1 + body.len() + row, column));
            }
            let mut visible = choice.clone();
            limit_lines(&mut visible, remaining, width);
            remaining -= visible.len();
            body.extend(visible);
        }
        (body, cursor)
    }

    pub fn render(
        &mut self,
        width: usize,
        height: usize,
        theme: &Theme,
    ) -> (Vec<Line<'static>>, Option<(usize, usize)>) {
        if self.questions.is_empty() || width == 0 {
            return (vec![], None);
        }
        let room = height.saturating_sub(3).max(1);
        if let Some(selected) = self.confirmation {
            return self.render_confirmation(selected, width, room, theme);
        }
        let bold = Style::default().add_modifier(Modifier::BOLD);
        let indent = [Span::raw("  ")];
        let (titles, metas) = self.question_header(theme);
        let mut prompt: Vec<Line<'static>> = self.questions[self.current]
            .question
            .split('\n')
            .flat_map(|line| {
                wrap::wrap(&[Span::styled(plain(line), bold)], width, &indent, &indent)
            })
            .collect();
        let rows = self.option_rows(theme);
        let list = List::new(&rows, rows.len(), width, true);
        let draft = &self.drafts[self.current];
        let selected = draft
            .selected
            .unwrap_or(0)
            .min(rows.len().saturating_sub(1));
        let mut choices: Vec<Vec<Line<'static>>> = rows
            .iter()
            .enumerate()
            .map(|(index, row)| list.row(index, row, draft.selected == Some(index), width, theme))
            .collect();
        let options = self.questions[self.current].options.is_some();
        // Notes and custom answers sit under their option; text questions take them directly.
        let mut note = None;
        if self.drafts[self.current].notes {
            let max_rows = room.saturating_sub(prompt.len() + 2).clamp(1, 6);
            let (lines, (row, column)) =
                self.render_note_editor(options, rows.len(), width, max_rows, theme);
            if options {
                note = Some((choices[selected].len() + row, column));
                choices[selected].extend(lines);
            } else {
                note = Some((row, column));
                choices.push(lines);
            }
        }
        let total: usize = choices.iter().map(Vec::len).sum();
        let focus = if options { selected } else { 0 };
        let keep = choices.get(focus).map_or(0, Vec::len);
        limit_lines(
            &mut prompt,
            room.saturating_sub(1 + total.min(room / 2).max(keep))
                .max(1),
            width,
        );
        let budget = room.saturating_sub(prompt.len() + 1).max(1);
        let (body, cursor) = self.assemble_choices(prompt, &choices, note, focus, budget, width);
        let position = (total > budget && !rows.is_empty())
            .then(|| format!("{} / {}", selected + 1, rows.len()));
        let lines = sheet::frame(
            theme.accent,
            sheet::rule(theme.accent, &titles, &metas, width),
            body,
            sheet::hints(theme, &self.hints(), position.as_deref(), width),
            width,
        );
        (lines, cursor)
    }
}

fn limit_lines(lines: &mut Vec<Line<'static>>, maximum: usize, width: usize) {
    if lines.len() > maximum {
        lines.truncate(maximum);
        if let Some(last) = lines.last_mut() {
            let style = last
                .spans
                .last()
                .map_or(Style::default(), |span| span.style);
            *last = wrap::fit(
                std::mem::take(&mut last.spans),
                width.saturating_sub(1),
                false,
            );
            last.spans.push(Span::styled("…", style));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(line: &Line<'_>) -> String {
        line.spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect()
    }

    #[test]
    fn limited_lines_end_with_a_visible_ellipsis() {
        let mut rows = vec![Line::from("1234567890"), Line::from("continued")];
        limit_lines(&mut rows, 1, 10);
        assert_eq!(text(&rows[0]), "123456789…");
    }

    #[test]
    fn fixed_options_omits_other_row_and_free_text_notes() {
        use crate::palette::ColorLevel;
        use tiechui_protocol::QuestionOption;

        let question = Question {
            id: "project-agents".into(),
            header: "Project agents".into(),
            question: "Run these untrusted project agent definitions?".into(),
            options: Some(vec![
                QuestionOption {
                    label: "Run".into(),
                    description: "Use these definitions for this dispatch.".into(),
                },
                QuestionOption {
                    label: "Cancel".into(),
                    description: "Do not run project agents.".into(),
                },
            ]),
            secret: false,
            fixed_options: true,
        };
        let theme = Theme::fixture(ColorLevel::TrueColor, false);
        let mut ask = Ask::new(vec![question]);
        let rendered: String = ask
            .render(80, 20, &theme)
            .0
            .iter()
            .map(text)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(rendered.contains("1. Run"), "{rendered}");
        assert!(rendered.contains("2. Cancel"), "{rendered}");
        assert!(!rendered.contains("Other"), "{rendered}");
        assert!(!rendered.contains("add note"), "{rendered}");

        assert!(matches!(
            ask.key(KeyEvent::new(KeyCode::Char('3'), KeyModifiers::NONE)),
            Outcome::Open
        ));
        assert!(matches!(
            ask.key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE)),
            Outcome::Open
        ));
        ask.paste("ignored free text");
        assert!(!ask.text_focus);

        ask.key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        ask.key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        match ask.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)) {
            Outcome::Answer(ApprovalDecision::Accept { content: Some(v) }) => {
                assert_eq!(v["answers"]["project-agents"]["answers"], json!(["Run"]));
            }
            _ => panic!("expected Down twice to wrap back to Run"),
        }
    }
}
