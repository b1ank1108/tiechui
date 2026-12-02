//! Centered clickable "Back to bottom" pill control for the fullscreen main transcript.

use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
use ratatui_core::style::Modifier;
use ratatui_core::text::{Line, Span};

use crate::theme::Theme;
use crate::wrap;

const NORMAL_LABELS: [&str; 5] = [
    " ↓ Back to bottom · esc ",
    " ↓ Back to bottom ",
    " ↓ Bottom · esc ",
    " ↓ Bottom ",
    " ↓ ",
];

const ACTIVITY_LABELS: [&str; 5] = [
    " New activity · ↓ Back to bottom · esc ",
    " New activity · ↓ Bottom ",
    " New · ↓ Bottom ",
    " ↓ Bottom ",
    " ↓ ",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseOutcome {
    Pass,
    Handled,
    Activate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PillRect {
    row: usize,
    start: usize,
    end: usize,
}

impl PillRect {
    fn contains(self, row: usize, column: usize) -> bool {
        row == self.row && (self.start..self.end).contains(&column)
    }
}

#[derive(Debug, Default)]
pub struct FollowControl {
    unseen_activity: bool,
    rect: Option<PillRect>,
    pointer: Option<(usize, usize)>,
    hovered: bool,
    pressed: bool,
}

pub fn label(width: usize, unseen_activity: bool) -> &'static str {
    if width == 0 {
        return "";
    }
    let candidates = if unseen_activity {
        &ACTIVITY_LABELS
    } else {
        &NORMAL_LABELS
    };
    candidates
        .iter()
        .copied()
        .find(|candidate| wrap::width(candidate) <= width)
        .unwrap_or("↓")
}

impl FollowControl {
    pub fn mark_unseen(&mut self) {
        self.unseen_activity = true;
    }

    pub fn hide(&mut self) {
        self.rect = None;
        self.pointer = None;
        self.hovered = false;
        self.pressed = false;
    }

    pub fn reset(&mut self) {
        self.unseen_activity = false;
        self.hide();
    }

    pub fn sync_following(&mut self, following: bool) {
        if following {
            self.reset();
        }
    }

    pub fn render(&mut self, row: usize, width: usize, theme: &Theme) -> Line<'static> {
        let text = label(width, self.unseen_activity);
        let pill_width = wrap::width(text);
        if pill_width == 0 {
            self.hide();
            return Line::default();
        }
        let start = width.saturating_sub(pill_width) / 2;
        let rect = PillRect {
            row,
            start,
            end: start + pill_width,
        };
        self.rect = Some(rect);
        self.hovered = self
            .pointer
            .is_some_and(|(pointer_row, column)| rect.contains(pointer_row, column));
        let mut style = theme.user().patch(theme.accent);
        if self.hovered {
            style = style.add_modifier(Modifier::REVERSED | Modifier::BOLD);
        }
        let mut spans = Vec::with_capacity(2);
        if start > 0 {
            spans.push(Span::raw(" ".repeat(start)));
        }
        spans.push(Span::styled(text, style));
        Line::from(spans)
    }

    pub fn mouse(&mut self, event: MouseEvent, visible: bool) -> MouseOutcome {
        let Some(rect) = self.rect.filter(|_| visible) else {
            self.hide();
            return MouseOutcome::Pass;
        };
        let (row, column) = (usize::from(event.row), usize::from(event.column));
        let hit = rect.contains(row, column);
        self.pointer = Some((row, column));
        self.hovered = hit;
        self.handle_kind(event.kind, hit)
    }

    fn handle_kind(&mut self, kind: MouseEventKind, hit: bool) -> MouseOutcome {
        match kind {
            MouseEventKind::Down(MouseButton::Left) => self.press(hit),
            MouseEventKind::Drag(MouseButton::Left) if self.pressed => MouseOutcome::Handled,
            MouseEventKind::Up(MouseButton::Left) if self.pressed => self.release(hit),
            MouseEventKind::Down(_) => {
                self.pressed = false;
                MouseOutcome::Pass
            }
            _ => MouseOutcome::Pass,
        }
    }

    fn press(&mut self, hit: bool) -> MouseOutcome {
        self.pressed = hit;
        if hit {
            MouseOutcome::Handled
        } else {
            MouseOutcome::Pass
        }
    }

    fn release(&mut self, hit: bool) -> MouseOutcome {
        self.pressed = false;
        if hit {
            self.reset();
            MouseOutcome::Activate
        } else {
            MouseOutcome::Handled
        }
    }
}

#[cfg(test)]
mod tests {
    use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
    use ratatui_core::style::Modifier;

    use super::*;
    use crate::palette::ColorLevel;

    fn mouse(kind: MouseEventKind, column: u16, row: u16) -> MouseEvent {
        MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        }
    }

    fn line_text(line: &Line<'_>) -> String {
        line.spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect()
    }

    #[test]
    fn normal_label_cascades_across_narrow_widths() {
        for (width, expected) in [
            (80, " ↓ Back to bottom · esc "),
            (24, " ↓ Back to bottom · esc "),
            (23, " ↓ Back to bottom "),
            (18, " ↓ Back to bottom "),
            (17, " ↓ Bottom · esc "),
            (16, " ↓ Bottom · esc "),
            (15, " ↓ Bottom "),
            (10, " ↓ Bottom "),
            (9, " ↓ "),
            (3, " ↓ "),
            (2, "↓"),
            (1, "↓"),
            (0, ""),
        ] {
            assert_eq!(label(width, false), expected, "width {width}");
        }
        for width in 0..=80 {
            assert!(
                wrap::width(label(width, false)) <= width,
                "normal label overflowed width {width}"
            );
        }
    }

    #[test]
    fn activity_label_cascades_across_narrow_widths() {
        for (width, expected) in [
            (80, " New activity · ↓ Back to bottom · esc "),
            (39, " New activity · ↓ Back to bottom · esc "),
            (38, " New activity · ↓ Bottom "),
            (30, " New activity · ↓ Bottom "),
            (25, " New activity · ↓ Bottom "),
            (24, " New · ↓ Bottom "),
            (16, " New · ↓ Bottom "),
            (15, " ↓ Bottom "),
            (10, " ↓ Bottom "),
            (9, " ↓ "),
            (3, " ↓ "),
            (2, "↓"),
            (1, "↓"),
            (0, ""),
        ] {
            assert_eq!(label(width, true), expected, "width {width}");
        }
        for width in 0..=80 {
            assert!(
                wrap::width(label(width, true)) <= width,
                "activity label overflowed width {width}"
            );
        }
    }

    #[test]
    fn renders_centered_with_surface_accent_and_hover_highlight() {
        let theme = Theme::fixture(ColorLevel::TrueColor, false);
        let mut control = FollowControl::default();
        let line = control.render(12, 80, &theme);
        assert_eq!(
            line_text(&line),
            format!("{} ↓ Back to bottom · esc ", " ".repeat(28))
        );
        assert_eq!(line.spans.len(), 2);
        let base_style = line.spans[1].style;
        assert_eq!(base_style.bg, theme.user_background);
        assert_eq!(base_style.fg, theme.accent.fg);
        assert!(!base_style.add_modifier.contains(Modifier::REVERSED));
        assert!(!base_style.add_modifier.contains(Modifier::BOLD));

        assert_eq!(
            control.mouse(mouse(MouseEventKind::Moved, 27, 12), true),
            MouseOutcome::Pass
        );
        assert!(!control.hovered);
        assert_eq!(
            control.mouse(mouse(MouseEventKind::Moved, 52, 12), true),
            MouseOutcome::Pass
        );
        assert!(!control.hovered);
        assert_eq!(
            control.mouse(mouse(MouseEventKind::Moved, 28, 12), true),
            MouseOutcome::Pass
        );
        assert!(control.hovered);
        let hovered_line = control.render(12, 80, &theme);
        let hovered_style = hovered_line.spans[1].style;
        assert_eq!(hovered_style.bg, theme.user_background);
        assert_eq!(hovered_style.fg, theme.accent.fg);
        assert!(hovered_style.add_modifier.contains(Modifier::REVERSED));
        assert!(hovered_style.add_modifier.contains(Modifier::BOLD));

        assert_eq!(
            control.mouse(mouse(MouseEventKind::Moved, 51, 12), true),
            MouseOutcome::Pass
        );
        assert!(control.hovered);
        assert_eq!(
            control.mouse(mouse(MouseEventKind::Moved, 30, 11), true),
            MouseOutcome::Pass
        );
        assert!(!control.hovered);

        let empty = control.render(12, 0, &theme);
        assert!(empty.spans.is_empty());
    }

    #[test]
    fn mouse_click_drag_out_cancel_and_hidden_state_machine() {
        let theme = Theme::fixture(ColorLevel::TrueColor, false);
        let mut control = FollowControl::default();
        control.mark_unseen();
        let _ = control.render(10, 80, &theme);

        assert_eq!(
            control.mouse(mouse(MouseEventKind::Down(MouseButton::Left), 30, 10), true),
            MouseOutcome::Handled
        );
        assert!(control.pressed);
        assert!(control.hovered);
        assert_eq!(
            control.mouse(mouse(MouseEventKind::Drag(MouseButton::Left), 5, 10), true),
            MouseOutcome::Handled
        );
        assert!(control.pressed);
        assert!(!control.hovered);
        assert_eq!(
            control.mouse(mouse(MouseEventKind::Up(MouseButton::Left), 5, 10), true),
            MouseOutcome::Handled
        );
        assert!(!control.pressed);
        assert!(control.unseen_activity);

        assert_eq!(
            control.mouse(mouse(MouseEventKind::Down(MouseButton::Left), 5, 10), true),
            MouseOutcome::Pass
        );
        assert_eq!(
            control.mouse(mouse(MouseEventKind::Drag(MouseButton::Left), 30, 10), true),
            MouseOutcome::Pass
        );
        assert_eq!(
            control.mouse(mouse(MouseEventKind::Up(MouseButton::Left), 30, 10), true),
            MouseOutcome::Pass
        );
        assert!(control.unseen_activity);

        assert_eq!(
            control.mouse(
                mouse(MouseEventKind::Down(MouseButton::Right), 30, 10),
                true
            ),
            MouseOutcome::Pass
        );

        assert_eq!(
            control.mouse(mouse(MouseEventKind::Down(MouseButton::Left), 30, 10), true),
            MouseOutcome::Handled
        );
        assert_eq!(
            control.mouse(mouse(MouseEventKind::Drag(MouseButton::Left), 0, 0), true),
            MouseOutcome::Handled
        );
        assert!(!control.hovered);
        assert_eq!(
            control.mouse(mouse(MouseEventKind::Drag(MouseButton::Left), 40, 10), true),
            MouseOutcome::Handled
        );
        assert!(control.hovered);
        assert_eq!(
            control.mouse(mouse(MouseEventKind::Up(MouseButton::Left), 40, 10), true),
            MouseOutcome::Activate
        );
        assert!(!control.unseen_activity);
        assert!(!control.pressed);
        assert!(!control.hovered);

        control.mark_unseen();
        let _ = control.render(10, 80, &theme);
        assert_eq!(
            control.mouse(mouse(MouseEventKind::Down(MouseButton::Left), 30, 10), true),
            MouseOutcome::Handled
        );
        assert!(control.pressed);
        assert_eq!(
            control.mouse(mouse(MouseEventKind::Up(MouseButton::Left), 30, 10), false),
            MouseOutcome::Pass
        );
        assert!(!control.pressed);
        assert!(!control.hovered);
        assert!(control.unseen_activity);
    }
}
