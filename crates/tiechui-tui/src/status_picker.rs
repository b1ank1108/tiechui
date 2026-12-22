//! `/statusline`: choose, order and style the status line items with a live preview.

use std::collections::HashSet;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui_core::style::{Modifier, Style};
use ratatui_core::text::{Line, Span};

use crate::status::{self, Item, Snapshot, StatusLineConfig};
use crate::theme::Theme;
use crate::wrap;

const PAGE: usize = 8;

pub enum Outcome {
    Open,
    Cancel,
    Save(StatusLineConfig),
}

/// The first row is the theme-colors switch; item rows follow, selected ones first.
pub struct StatusPicker {
    rows: Vec<(Option<Item>, bool)>,
    icons: HashSet<Item>,
    selected: usize,
    offset: usize,
    search: String,
}

impl StatusPicker {
    pub fn new(config: &StatusLineConfig) -> Self {
        let mut rows = vec![(None, config.use_theme_colors)];
        rows.extend(config.items.iter().map(|item| (Some(*item), true)));
        rows.extend(
            Item::ALL
                .into_iter()
                .filter(|item| !config.items.contains(item))
                .map(|item| (Some(item), false)),
        );
        Self {
            rows,
            icons: config.icons.iter().copied().collect(),
            selected: 0,
            offset: 0,
            search: String::new(),
        }
    }

    /// Rows matching the search as a subsequence, by index into `rows`.
    fn filtered(&self) -> Vec<usize> {
        let query = self.search.to_lowercase();
        (0..self.rows.len())
            .filter(|index| {
                let name = self.rows[*index].0.map_or("use theme colors", Item::id);
                let mut rest = name.chars();
                query.chars().all(|c| rest.any(|n| n == c))
            })
            .collect()
    }

    /// The configuration as edited; icon choices of hidden items are kept.
    pub fn selection(&self) -> StatusLineConfig {
        let items = || {
            self.rows
                .iter()
                .filter_map(|(item, on)| item.map(|i| (i, *on)))
        };
        StatusLineConfig {
            items: items()
                .filter(|(_, on)| *on)
                .map(|(item, _)| item)
                .collect(),
            use_theme_colors: self.rows[0].1,
            icons: items()
                .map(|(item, _)| item)
                .filter(|item| self.icons.contains(item))
                .collect(),
        }
    }

    fn nav_key(&mut self, key: KeyEvent, control: bool) -> bool {
        match key.code {
            KeyCode::Up => self.selected = self.selected.saturating_sub(1),
            KeyCode::Char('p') if control => self.selected = self.selected.saturating_sub(1),
            KeyCode::Down => self.selected += 1,
            KeyCode::Char('n') if control => self.selected += 1,
            KeyCode::PageUp => self.selected = self.selected.saturating_sub(PAGE),
            KeyCode::PageDown => self.selected += PAGE,
            _ => return false,
        }
        true
    }

    fn toggle_icon(&mut self, actual: Option<usize>) {
        if let Some((Some(item), _)) = actual.map(|index| self.rows[index])
            && !self.icons.remove(&item)
        {
            self.icons.insert(item);
        }
    }

    fn move_item(&mut self, actual: Option<usize>, left: bool) {
        if !self.search.is_empty() {
            return;
        }
        let Some(index) = actual.filter(|index| *index > 0) else {
            return;
        };
        let next = if left { index - 1 } else { index + 1 };
        if next > 0 && next < self.rows.len() {
            self.rows.swap(index, next);
            self.selected = next;
        }
    }

    fn edit_search(&mut self, key: KeyEvent, control: bool) {
        match key.code {
            KeyCode::Backspace => {
                self.search.pop();
                self.selected = 0;
                self.offset = 0;
            }
            KeyCode::Char(c) if !control && !key.modifiers.contains(KeyModifiers::ALT) => {
                self.search.push(c);
                self.selected = 0;
                self.offset = 0;
            }
            _ => {}
        }
    }

    fn toggle_row(&mut self, actual: Option<usize>) {
        if let Some(index) = actual {
            self.rows[index].1 = !self.rows[index].1;
        }
    }

    pub fn key(&mut self, key: KeyEvent) -> Outcome {
        let filtered = self.filtered();
        let actual = filtered.get(self.selected).copied();
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        if key.code == KeyCode::Esc || (key.code == KeyCode::Char('c') && control) {
            return Outcome::Cancel;
        }
        if key.code == KeyCode::Enter {
            return Outcome::Save(self.selection());
        }
        if !self.nav_key(key, control) {
            match key.code {
                KeyCode::Tab | KeyCode::BackTab => self.toggle_icon(actual),
                KeyCode::Char(' ') => self.toggle_row(actual),
                KeyCode::Left | KeyCode::Right => {
                    self.move_item(actual, key.code == KeyCode::Left);
                }
                _ => self.edit_search(key, control),
            }
        }
        self.selected = self.selected.min(self.filtered().len().saturating_sub(1));
        Outcome::Open
    }

    fn use_colors(&self, theme: &Theme) -> bool {
        status::colored(&self.selection(), theme)
    }

    fn sample_spans(
        &self,
        item: Item,
        icon: bool,
        s: &Snapshot<'_>,
        theme: &Theme,
    ) -> Vec<Span<'static>> {
        status::segment(item, s, theme, self.use_colors(theme), icon).unwrap_or_else(|| {
            let prefix = if icon {
                format!("{} ", status::glyph(item))
            } else {
                String::new()
            };
            vec![Span::styled(format!("{prefix}unavailable"), theme.dim)]
        })
    }

    fn candidate_lines(
        &self,
        item: Item,
        s: &Snapshot<'_>,
        width: usize,
        theme: &Theme,
    ) -> Vec<Line<'static>> {
        let chosen = theme.accent.add_modifier(Modifier::BOLD);
        let candidates: Vec<Vec<Span<'static>>> = [false, true]
            .into_iter()
            .map(|icon| {
                let label = if icon { "Icon" } else { "Text" };
                let badge = if self.icons.contains(&item) == icon {
                    Span::styled(format!("[{label}]"), chosen)
                } else {
                    Span::styled(format!(" {label} "), theme.dim)
                };
                let mut spans = vec![badge, Span::raw(" ")];
                spans.extend(self.sample_spans(item, icon, s, theme));
                spans
            })
            .collect();
        if width >= 90 {
            let half = (width - 6) / 2;
            let left = wrap::fit(candidates[0].clone(), half, true);
            let mut spans = vec![Span::raw("  ")];
            let pad = half.saturating_sub(wrap::line_width(&left)) + 2;
            spans.extend(left.spans);
            spans.push(Span::raw(" ".repeat(pad)));
            spans.extend(wrap::fit(candidates[1].clone(), half, true).spans);
            return vec![Line::from(spans)];
        }
        candidates
            .into_iter()
            .map(|candidate| {
                let mut spans = vec![Span::raw("  ")];
                spans.extend(candidate);
                Line::from(spans)
            })
            .collect()
    }

    fn footer_lines(
        &self,
        active: Option<(Option<Item>, bool)>,
        config: &StatusLineConfig,
        s: &Snapshot<'_>,
        width: usize,
        height: usize,
        theme: &Theme,
    ) -> Vec<Line<'static>> {
        let rich = height >= 20;
        let dim = |text: &str| Span::styled(text.to_owned(), theme.dim);
        let mut footer: Vec<Line<'static>> = Vec::new();
        if rich && let Some((Some(item), on)) = active {
            let hidden = if on { "" } else { " · hidden" };
            footer.push(Line::from(vec![
                Span::raw("  "),
                dim(&format!("{}{hidden}", status::description(item))),
            ]));
            footer.extend(self.candidate_lines(item, s, width, theme));
            if height >= 28 {
                footer.push(Line::default());
            }
        }
        if height >= 14 {
            if rich {
                footer.push(Line::from(vec![Span::raw("  "), dim("Preview")]));
            }
            for text in ["", "› Message", ""] {
                footer.push(surface(Line::from(text), width, theme));
            }
        }
        footer.push(render_status_preview(config, s, width, theme));
        footer.extend(footer_help_lines(height, theme));
        footer
    }

    fn item_presentation_spans(
        &self,
        item: Option<Item>,
        is_active: bool,
        s: &Snapshot<'_>,
        width: usize,
        theme: &Theme,
    ) -> Vec<Span<'static>> {
        let chosen = theme.accent.add_modifier(Modifier::BOLD);
        match item {
            Some(item) if width >= 22 => {
                let icon = self.icons.contains(&item);
                let short = width < 48;
                let mut spans = vec![
                    presentation_badge("Text", "T", short, !icon, theme),
                    Span::raw(" "),
                    presentation_badge("Icon", "I", short, icon, theme),
                ];
                if width >= 64 {
                    spans.push(Span::raw("   "));
                    spans.extend(self.sample_spans(item, icon, s, theme));
                }
                spans
            }
            None if width >= 56 => {
                let style = if is_active { chosen } else { theme.dim };
                vec![Span::styled("Apply colors from the active theme", style)]
            }
            _ => Vec::new(),
        }
    }

    fn item_row(
        &self,
        index: usize,
        is_active: bool,
        name_width: usize,
        s: &Snapshot<'_>,
        width: usize,
        theme: &Theme,
    ) -> Line<'static> {
        let (item, on) = self.rows[index];
        let name = item.map_or("Use theme colors", Item::id);
        let label = wrap::fit(vec![Span::raw(name)], name_width, true);
        let label: String = label.spans.iter().map(|s| s.content.as_ref()).collect();
        let head = format!(
            "{}{}{label}{}",
            if is_active { "› " } else { "  " },
            if on { "[x] " } else { "[ ] " },
            " ".repeat(name_width.saturating_sub(wrap::width(&label)) + 2)
        );
        let mut spans = vec![if is_active {
            Span::styled(head, theme.accent.add_modifier(Modifier::BOLD))
        } else {
            Span::raw(head)
        }];
        spans.extend(self.item_presentation_spans(item, is_active, s, width, theme));
        wrap::fit(spans, width, true)
    }

    /// At most `height` rows: the menu on the input surface, then the selected item's two
    /// forms, the preview and the key hints. The cursor sits in the search field.
    pub fn render(
        &mut self,
        s: &Snapshot<'_>,
        width: usize,
        height: usize,
        theme: &Theme,
    ) -> (Vec<Line<'static>>, (usize, usize)) {
        let height = height.max(1);
        let rich = height >= 20;
        let filtered = self.filtered();
        let config = self.selection();
        let active = filtered.get(self.selected).map(|index| self.rows[*index]);
        let footer = self.footer_lines(active, &config, s, width, height, theme);
        let mut lines = vec![
            Line::from(vec![
                Span::raw("  "),
                Span::styled(
                    "Configure Status Line",
                    Style::default().add_modifier(Modifier::BOLD),
                ),
            ]),
            Line::from(vec![
                Span::raw("  "),
                Span::styled("Search ", theme.dim),
                Span::raw(format!("> {}", self.search)),
            ]),
            Line::default(),
        ];
        let cursor = (
            1,
            (2 + wrap::width("Search > ") + wrap::width(&self.search)).min(width.saturating_sub(1)),
        );
        let name_width = 22
            .min(width.saturating_sub(if width >= 48 { 23 } else { 16 }))
            .max(1);
        if rich {
            let preview = if width >= 72 { "    Preview" } else { "" };
            lines.push(Line::from(Span::styled(
                format!(
                    "      {:<pad$}Presentation{preview}",
                    "Item",
                    pad = name_width + 2
                ),
                theme.dim,
            )));
        }
        let count = height
            .saturating_sub(lines.len() + footer.len() + 1)
            .clamp(1, PAGE);
        self.offset = self.offset.min(self.selected);
        if self.selected >= self.offset + count {
            self.offset = self.selected + 1 - count;
        }
        for (visible, index) in filtered.iter().enumerate().skip(self.offset).take(count) {
            lines.push(self.item_row(
                *index,
                visible == self.selected,
                name_width,
                s,
                width,
                theme,
            ));
        }
        if filtered.is_empty() {
            lines.push(Line::from(vec![
                Span::raw("  "),
                Span::styled("No matching items", theme.dim),
            ]));
        }
        if height >= 10 && filtered.len() > count {
            lines.push(Line::from(vec![
                Span::raw("  "),
                Span::styled(
                    format!(
                        "{}–{} / {} · ↑/↓ select",
                        self.offset + 1,
                        filtered.len().min(self.offset + count),
                        filtered.len()
                    ),
                    theme.dim,
                ),
            ]));
        }
        let mut screen: Vec<Line<'static>> = lines
            .into_iter()
            .map(|line| surface(line, width, theme))
            .collect();
        screen.extend(
            footer
                .into_iter()
                .map(|line| wrap::fit(line.spans, width, true)),
        );
        screen.truncate(height);
        (screen, cursor)
    }
}

fn presentation_badge(
    label: &str,
    short_label: &str,
    short: bool,
    picked: bool,
    theme: &Theme,
) -> Span<'static> {
    let name = if short { short_label } else { label };
    let text = if picked {
        format!("[{name}]")
    } else {
        format!(" {name} ")
    };
    let style = if picked {
        theme.accent.add_modifier(Modifier::BOLD)
    } else {
        theme.dim
    };
    Span::styled(text, style)
}

fn render_status_preview(
    config: &StatusLineConfig,
    s: &Snapshot<'_>,
    width: usize,
    theme: &Theme,
) -> Line<'static> {
    if status::spans(config, s, theme).is_empty() {
        let message = if config.items.is_empty() {
            "Status line disabled"
        } else {
            "No selected values are available"
        };
        Line::from(vec![Span::raw("  "), Span::styled(message, theme.dim)])
    } else {
        status::line(config, s, width, theme)
    }
}

fn footer_help_lines(height: usize, theme: &Theme) -> Vec<Line<'static>> {
    let mut lines = if height >= 18 {
        vec![
            Line::from(vec![
                Span::raw("  "),
                Span::styled("space show/hide · tab text/icon · ←/→ order", theme.dim),
            ]),
            Line::from(vec![
                Span::raw("  "),
                Span::styled("enter save · esc cancel", theme.dim),
            ]),
        ]
    } else {
        vec![Line::from(vec![
            Span::raw("  "),
            Span::styled("tab style · enter/esc", theme.dim),
        ])]
    };
    if height >= 28 {
        lines.push(Line::from(vec![
            Span::raw("  "),
            Span::styled("Icon uses your terminal's Nerd Font.", theme.dim),
        ]));
    }
    lines
}

/// A full-width row on the input surface.
pub(crate) fn surface(line: Line<'static>, width: usize, theme: &Theme) -> Line<'static> {
    let mut line = wrap::fit(line.spans, width, true);
    let used = wrap::line_width(&line);
    line.spans
        .push(Span::raw(" ".repeat(width.saturating_sub(used))));
    let base = theme.user();
    for span in &mut line.spans {
        span.style = base.patch(span.style);
    }
    line
}
