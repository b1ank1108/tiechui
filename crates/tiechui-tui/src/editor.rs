//! A cancellable text editor backed by the main composer's editing model.
use crate::{composer::Composer, prompt::Outcome, theme::Theme};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui_core::text::{Line, Span};
use tiechui_protocol::ApprovalDecision;

pub struct Editor {
    title: String,
    composer: Composer,
    width: usize,
}
impl Editor {
    pub fn new(title: String, text: String) -> Self {
        let mut composer = Composer::default();
        composer.set_text(&text);
        Self {
            title,
            composer,
            width: 80,
        }
    }
    pub fn paste(&mut self, text: &str) {
        self.composer.insert(text);
    }
    fn ctrl_char_key(&mut self, ch: char) {
        match ch {
            'a' => self.composer.home(),
            'e' => self.composer.end(),
            'u' => self.composer.delete_to_line_start(),
            'k' => self.composer.delete_to_line_end(),
            'w' => self.composer.delete_word_backward(),
            'z' => self.composer.undo(),
            _ => {}
        }
    }

    fn delete_key(&mut self, code: KeyCode, word: bool) {
        match code {
            KeyCode::Backspace if word => self.composer.delete_word_backward(),
            KeyCode::Backspace => self.composer.backspace(),
            KeyCode::Delete => self.composer.delete_forward(),
            _ => {}
        }
    }

    fn nav_key(&mut self, code: KeyCode) {
        match code {
            KeyCode::Left => self.composer.left(),
            KeyCode::Right => self.composer.right(),
            KeyCode::Home => self.composer.home(),
            KeyCode::End => self.composer.end(),
            KeyCode::Up => {
                self.composer.vertical(self.width.saturating_sub(2), true);
            }
            KeyCode::Down => {
                self.composer.vertical(self.width.saturating_sub(2), false);
            }
            _ => {}
        }
    }

    fn enter_key(&mut self, modifiers: KeyModifiers) -> Outcome {
        if modifiers.intersects(KeyModifiers::SHIFT | KeyModifiers::ALT) {
            self.composer.newline();
            return Outcome::Open;
        }
        Outcome::Answer(ApprovalDecision::Accept {
            content: Some(serde_json::json!(self.composer.submission().0)),
        })
    }

    fn char_key(&mut self, ch: char, modifiers: KeyModifiers) {
        if modifiers.contains(KeyModifiers::CONTROL) {
            self.ctrl_char_key(ch);
        } else if !modifiers.contains(KeyModifiers::ALT) {
            self.composer.insert(&ch.to_string());
        }
    }

    pub fn key(&mut self, key: KeyEvent) -> Outcome {
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        if key.code == KeyCode::Esc || (key.code == KeyCode::Char('c') && control) {
            return Outcome::Answer(ApprovalDecision::Cancel);
        }
        match key.code {
            KeyCode::Enter => return self.enter_key(key.modifiers),
            KeyCode::Char(c) => self.char_key(c, key.modifiers),
            KeyCode::Backspace | KeyCode::Delete => {
                let word = key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
                self.delete_key(key.code, word);
            }
            KeyCode::Left
            | KeyCode::Right
            | KeyCode::Home
            | KeyCode::End
            | KeyCode::Up
            | KeyCode::Down => self.nav_key(key.code),
            _ => {}
        }
        Outcome::Open
    }
    pub fn render(
        &mut self,
        width: usize,
        height: usize,
        theme: &Theme,
    ) -> (Vec<Line<'static>>, Option<(usize, usize)>) {
        self.width = width;
        let rendered = self.composer.render(
            width,
            height.saturating_sub(2).max(1),
            Span::styled("› ", theme.accent),
            theme.dim,
        );
        let mut lines = vec![Line::from(Span::styled(self.title.clone(), theme.accent))];
        lines.extend(rendered.lines);
        lines.push(Line::from(Span::styled(
            "enter save · shift+enter newline · esc cancel",
            theme.dim,
        )));
        (lines, Some((rendered.cursor.0 + 1, rendered.cursor.1)))
    }
}
