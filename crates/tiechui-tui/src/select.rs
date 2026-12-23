//! `/model`, `/thinking` and `/permissions`: pick one entry from a list. Models with
//! several thinking levels take one inline with ←→.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui_core::style::Modifier;
use ratatui_core::text::{Line, Span};
use tiechui_protocol::{ModelInfo, Op, ThinkingLevel};

use crate::sheet::{self, List, Row};
use crate::status::{PermissionMode, compact_tokens, thinking_name};
use crate::theme::Theme;
use crate::wrap;

const ROWS: usize = 10;

/// The levels a model offers, the one it would start at, and the one chosen.
pub struct Thinking {
    levels: Vec<ThinkingLevel>,
    start: usize,
    index: usize,
}

struct ConfirmPrompt {
    title: &'static str,
    message: &'static str,
    confirm_label: &'static str,
    confirm_detail: &'static str,
    cancel_label: &'static str,
    cancel_detail: &'static str,
}

#[derive(Clone, Copy)]
enum ConfirmAction {
    Toggle,
    Confirm,
    Cancel,
    Ignore,
}

fn confirm_char(ch: char) -> ConfirmAction {
    if "jk".contains(ch) {
        ConfirmAction::Toggle
    } else if "1yY".contains(ch) {
        ConfirmAction::Confirm
    } else if "2nN".contains(ch) {
        ConfirmAction::Cancel
    } else {
        ConfirmAction::Ignore
    }
}

fn confirm_ctrl(code: KeyCode) -> ConfirmAction {
    match code {
        KeyCode::Char('c') => ConfirmAction::Cancel,
        KeyCode::Char(ch) if "pn".contains(ch) => ConfirmAction::Toggle,
        _ => ConfirmAction::Ignore,
    }
}

fn confirm_action(key: KeyEvent, selected: usize) -> ConfirmAction {
    if key.modifiers.contains(KeyModifiers::CONTROL) {
        return confirm_ctrl(key.code);
    }
    match key.code {
        KeyCode::Up | KeyCode::Down => ConfirmAction::Toggle,
        KeyCode::Esc => ConfirmAction::Cancel,
        KeyCode::Enter => {
            if selected == 0 {
                ConfirmAction::Confirm
            } else {
                ConfirmAction::Cancel
            }
        }
        KeyCode::Char(ch) => confirm_char(ch),
        _ => ConfirmAction::Ignore,
    }
}

struct Confirming {
    choice: usize,
    selected: usize,
}

pub struct Choice {
    /// What an exact query picks, and what search matches with the rest.
    pub name: String,
    label: String,
    /// Dim aligned columns: the first goes on narrow terminals, the last aligns right.
    columns: Vec<String>,
    detail: String,
    current: bool,
    /// Shown in the warning tone.
    caution: bool,
    /// A blank row before it.
    gap: bool,
    confirm: Option<ConfirmPrompt>,
    pub op: Op,
    pub thinking: Option<Thinking>,
}

impl Choice {
    fn new(label: impl Into<String>, detail: impl Into<String>, op: Op) -> Self {
        let label = label.into();
        Self {
            name: label.clone(),
            label,
            columns: Vec::new(),
            detail: detail.into(),
            current: false,
            caution: false,
            gap: false,
            confirm: None,
            op,
            thinking: None,
        }
    }

    fn ops(&self) -> Vec<Op> {
        let mut ops = vec![self.op.clone()];
        if let Some(thinking) = self.thinking.as_ref().filter(|t| t.index != t.start) {
            ops.push(Op::SetThinking {
                level: thinking.levels[thinking.index],
            });
        }
        ops
    }
}

/// The nearest supported level at or above `level`, else the nearest below, as the core does.
fn clamp(level: ThinkingLevel, levels: &[ThinkingLevel]) -> usize {
    let above = (0..levels.len())
        .filter(|i| levels[*i] >= level)
        .min_by_key(|i| levels[*i]);
    let below = (0..levels.len())
        .filter(|i| levels[*i] < level)
        .max_by_key(|i| levels[*i]);
    above.or(below).unwrap_or(0)
}

pub fn models(
    models: &[ModelInfo],
    current: Option<&ModelInfo>,
    thinking: Option<ThinkingLevel>,
) -> Vec<Choice> {
    let thinking = thinking.unwrap_or(ThinkingLevel::Off);
    models
        .iter()
        .map(|model| {
            let name = format!("{}/{}", model.provider, model.id);
            let mut choice = Choice::new(
                model.id.clone(),
                "",
                Op::SetModel {
                    provider: model.provider.clone(),
                    model: name.clone(),
                },
            );
            choice.name = name;
            choice.columns = vec![
                model.provider.clone(),
                if model.context_window > 0 {
                    compact_tokens(model.context_window)
                } else {
                    String::new()
                },
            ];
            choice.current =
                current.is_some_and(|c| c.provider == model.provider && c.id == model.id);
            if model.thinking_levels.len() > 1 {
                let start = clamp(thinking, &model.thinking_levels);
                choice.thinking = Some(Thinking {
                    levels: model.thinking_levels.clone(),
                    start,
                    index: start,
                });
            }
            choice
        })
        .collect()
}

pub fn thinking(levels: &[ThinkingLevel], current: Option<ThinkingLevel>) -> Vec<Choice> {
    levels
        .iter()
        .map(|level| {
            let detail = match level {
                ThinkingLevel::Off => "No reasoning",
                ThinkingLevel::Minimal => "~1k tokens",
                ThinkingLevel::Low => "~2k tokens",
                ThinkingLevel::Medium => "~8k tokens",
                ThinkingLevel::High => "~16k tokens",
                ThinkingLevel::Xhigh => "~32k tokens",
                ThinkingLevel::Max => "Maximum reasoning",
            };
            let mut choice = Choice::new(
                thinking_name(*level),
                detail,
                Op::SetThinking { level: *level },
            );
            choice.current = current == Some(*level);
            choice
        })
        .collect()
}

/// `/permissions` without arguments: the modes, then the full report.
pub fn permissions(current: PermissionMode) -> Vec<Choice> {
    let command = |arguments: &str| Op::RunCommand {
        name: "permissions".into(),
        arguments: arguments.into(),
    };
    let mut choices: Vec<Choice> = [
        (
            PermissionMode::Rules,
            "rules",
            "Ask about anything the rules do not allow",
        ),
        (
            PermissionMode::Auto,
            "auto",
            "Allow workspace edits; the model reviews other asks",
        ),
        (
            PermissionMode::Yolo,
            "yolo",
            "Approve everything except explicit denies",
        ),
    ]
    .into_iter()
    .map(|(mode, label, detail)| {
        let mut choice = Choice::new(label, detail, command(label));
        choice.current = mode == current;
        choice.caution = mode == PermissionMode::Yolo;
        if mode == PermissionMode::Yolo {
            choice.confirm = Some(ConfirmPrompt {
                title: "Enable yolo mode?",
                message: "Approve all tool calls except explicit denies and save permissions.mode = \"yolo\" to user config.toml for future sessions.",
                confirm_label: "Enable yolo",
                confirm_detail: "Switch now and save to config.toml",
                cancel_label: "Cancel",
                cancel_detail: "Keep current permission mode",
            });
        }
        choice
    })
    .collect();
    let mut show = Choice::new(
        "show",
        "Effective rules, session grants and recent decisions",
        command("show"),
    );
    show.gap = true;
    choices.push(show);
    choices
}

pub enum Outcome {
    Open,
    Cancel,
    Pick(Vec<Op>),
}

pub struct Select {
    title: &'static str,
    meta: String,
    choices: Vec<Choice>,
    search: String,
    selected: usize,
    confirming: Option<Confirming>,
}

impl Select {
    /// An exact name in `query` picks at once; anything else opens the list searching it.
    pub fn open(
        title: &'static str,
        meta: String,
        choices: Vec<Choice>,
        query: &str,
    ) -> Result<Vec<Op>, Self> {
        if let Some(choice) = choices.iter().find(|choice| choice.name == query) {
            return Ok(vec![choice.op.clone()]);
        }
        let mut select = Self {
            title,
            meta,
            choices,
            search: query.to_owned(),
            selected: 0,
            confirming: None,
        };
        if query.is_empty() {
            select.selected = select.choices.iter().position(|c| c.current).unwrap_or(0);
        }
        Err(select)
    }

    fn filtered(&self) -> Vec<usize> {
        let query = self.search.to_lowercase();
        (0..self.choices.len())
            .filter(|index| {
                let choice = &self.choices[*index];
                let text = format!(
                    "{} {} {}",
                    choice.name,
                    choice.columns.join(" "),
                    choice.detail
                )
                .to_lowercase();
                let mut rest = text.chars();
                query.chars().all(|c| rest.any(|n| n == c))
            })
            .collect()
    }

    fn numbered(&self) -> bool {
        self.choices.len() <= 9
    }

    fn direct_pick(&self) -> bool {
        self.numbered() && self.search.is_empty()
    }

    fn searching(&self) -> bool {
        !self.direct_pick()
    }

    fn adjustable(&self) -> Option<usize> {
        self.filtered()
            .get(self.selected)
            .copied()
            .filter(|index| self.choices[*index].thinking.is_some())
    }

    fn choose_index(&mut self, index: usize) -> Outcome {
        if self.choices[index].confirm.is_some() {
            self.confirming = Some(Confirming {
                choice: index,
                selected: 1,
            });
            Outcome::Open
        } else {
            Outcome::Pick(self.choices[index].ops())
        }
    }

    fn confirm_key(&mut self, key: KeyEvent) -> Outcome {
        let Some(state) = &mut self.confirming else {
            return Outcome::Open;
        };
        match confirm_action(key, state.selected) {
            ConfirmAction::Toggle => {
                state.selected = 1 - state.selected;
                Outcome::Open
            }
            ConfirmAction::Confirm => Outcome::Pick(self.choices[state.choice].ops()),
            ConfirmAction::Cancel => Outcome::Cancel,
            ConfirmAction::Ignore => Outcome::Open,
        }
    }

    fn render_confirm(
        &self,
        state: &Confirming,
        width: usize,
        height: usize,
        theme: &Theme,
    ) -> (Vec<Line<'static>>, Option<(usize, usize)>) {
        let Some(prompt) = self.choices[state.choice].confirm.as_ref() else {
            return (Vec::new(), None);
        };
        let indent = [Span::raw("  ")];
        let mut body = wrap::wrap(
            &[Span::styled(prompt.message, theme.dim)],
            width,
            &indent,
            &indent,
        );
        body.push(Line::default());
        let mut confirm = Row::new(prompt.confirm_label, prompt.confirm_detail, theme);
        confirm.label[0].style = theme.warning;
        let cancel = Row::new(prompt.cancel_label, prompt.cancel_detail, theme);
        let rows = [confirm, cancel];
        body.extend(sheet::options(&rows, state.selected, width, false, theme));
        let pairs = [("enter", "confirm"), ("1-2", "pick"), ("esc", "cancel")];
        let mut lines = sheet::frame(
            theme.warning,
            sheet::rule(theme.warning, &[sheet::title(prompt.title)], &[], width),
            body,
            sheet::hints(theme, &pairs, None, width),
            width,
        );
        lines.truncate(height.max(1));
        (lines, None)
    }

    fn adjust_thinking(&mut self, left: bool) {
        if let Some(index) = self.adjustable()
            && let Some(thinking) = &mut self.choices[index].thinking
        {
            thinking.index = if left {
                thinking.index.saturating_sub(1)
            } else {
                (thinking.index + 1).min(thinking.levels.len() - 1)
            };
        }
    }

    fn nav_key(&mut self, key: KeyEvent, control: bool) -> bool {
        match key.code {
            KeyCode::Up => self.selected = self.selected.saturating_sub(1),
            KeyCode::Char('p') if control => self.selected = self.selected.saturating_sub(1),
            KeyCode::Down => self.selected += 1,
            KeyCode::Char('n') if control => self.selected += 1,
            _ => return false,
        }
        true
    }

    fn edit_search(&mut self, key: KeyEvent, control: bool) {
        match key.code {
            KeyCode::Backspace => {
                self.search.pop();
                self.selected = 0;
            }
            KeyCode::Char(c) if !control && !key.modifiers.contains(KeyModifiers::ALT) => {
                self.search.push(c);
                self.selected = 0;
            }
            _ => {}
        }
    }

    fn list_key(&mut self, key: KeyEvent, control: bool, filtered: &[usize]) -> Outcome {
        match key.code {
            KeyCode::Enter => {
                return filtered
                    .get(self.selected)
                    .map_or(Outcome::Open, |index| self.choose_index(*index));
            }
            KeyCode::Char(c @ '1'..='9') if self.direct_pick() && !control => {
                if let Some(index) = filtered.get(c as usize - '1' as usize) {
                    return self.choose_index(*index);
                }
            }
            KeyCode::Left | KeyCode::Right => self.adjust_thinking(key.code == KeyCode::Left),
            _ if !self.nav_key(key, control) => self.edit_search(key, control),
            _ => {}
        }
        self.selected = self.selected.min(self.filtered().len().saturating_sub(1));
        Outcome::Open
    }

    pub fn key(&mut self, key: KeyEvent) -> Outcome {
        if self.confirming.is_some() {
            return self.confirm_key(key);
        }
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        if key.code == KeyCode::Esc || (key.code == KeyCode::Char('c') && control) {
            return Outcome::Cancel;
        }
        let filtered = self.filtered();
        self.list_key(key, control, &filtered)
    }

    fn row(&self, choice: &Choice, selected: bool, widths: &[usize], theme: &Theme) -> Row {
        let mut row = Row::new(choice.label.clone(), choice.detail.clone(), theme);
        row.current = choice.current;
        if choice.caution {
            row.label[0].style = theme.warning;
        }
        let last = widths.len().saturating_sub(1);
        let mut cells: Vec<String> = choice
            .columns
            .iter()
            .zip(widths)
            .enumerate()
            .filter(|(_, (_, width))| **width > 0)
            .map(|(index, (text, width))| {
                if index == last {
                    format!("{text:>width$}")
                } else {
                    format!("{text:<width$}")
                }
            })
            .collect();
        if let Some(thinking) = &choice.thinking {
            cells.push(String::new());
            row.detail.push(Span::styled(cells.join("   "), theme.dim));
            if selected {
                row.detail.extend([
                    Span::styled("‹ ", theme.dim),
                    Span::styled(
                        thinking_name(thinking.levels[thinking.index]),
                        theme.accent.add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(" ›", theme.dim),
                ]);
            } else {
                row.detail.push(Span::styled("thinking", theme.dim));
            }
        } else if !cells.is_empty() {
            row.detail.push(Span::styled(cells.join("   "), theme.dim));
        }
        row
    }

    fn column_widths(&self, width: usize) -> Vec<usize> {
        // The provider column goes when narrow unless labels repeat; empty columns take no room.
        let columns = self
            .choices
            .iter()
            .map(|c| c.columns.len())
            .max()
            .unwrap_or(0);
        let labels: std::collections::HashSet<&str> =
            self.choices.iter().map(|c| c.label.as_str()).collect();
        let narrow = width < 64 && labels.len() == self.choices.len();
        (0..columns)
            .map(|column| {
                if column == 0 && columns > 1 && narrow {
                    return 0;
                }
                self.choices
                    .iter()
                    .filter_map(|c| c.columns.get(column))
                    .map(|text| wrap::width(text))
                    .max()
                    .unwrap_or(0)
            })
            .collect()
    }

    fn render_hints(
        &self,
        filtered_len: usize,
        count: usize,
        width: usize,
        theme: &Theme,
    ) -> Line<'static> {
        let range = format!("1-{}", filtered_len.max(1));
        let mut pairs = vec![("enter", "select")];
        if self.adjustable().is_some() {
            pairs.push(("←→", "thinking"));
        }
        if self.direct_pick() {
            pairs.push((&range, "pick"));
        }
        pairs.extend([("a-z", "search"), ("esc", "cancel")]);
        let position =
            (filtered_len > count).then(|| format!("{} / {}", self.selected + 1, filtered_len));
        sheet::hints(theme, &pairs, position.as_deref(), width)
    }

    /// At most `height` rows; the cursor sits in the search field while it is shown.
    pub fn render(
        &self,
        width: usize,
        height: usize,
        theme: &Theme,
    ) -> (Vec<Line<'static>>, Option<(usize, usize)>) {
        if let Some(state) = &self.confirming {
            return self.render_confirm(state, width, height, theme);
        }
        let filtered = self.filtered();
        let mut body = Vec::new();
        let mut cursor = None;
        if self.searching() {
            body.push(Line::from(vec![
                Span::raw("  "),
                Span::styled("Search  ", theme.dim),
                Span::raw(self.search.clone()),
            ]));
            body.push(Line::default());
            cursor = Some((
                1,
                (2 + wrap::width("Search  ") + wrap::width(&self.search))
                    .min(width.saturating_sub(1)),
            ));
        }
        let gaps = filtered
            .iter()
            .filter(|index| self.choices[**index].gap)
            .count();
        let count = height.saturating_sub(body.len() + 3 + gaps).clamp(1, ROWS);
        let first = self
            .selected
            .saturating_sub(count / 2)
            .min(filtered.len().saturating_sub(count));
        let widths = self.column_widths(width);
        let shown: Vec<(usize, usize)> = filtered
            .iter()
            .copied()
            .enumerate()
            .skip(first)
            .take(count)
            .collect();
        let rows: Vec<Row> = shown
            .iter()
            .map(|(position, index)| {
                self.row(
                    &self.choices[*index],
                    *position == self.selected,
                    &widths,
                    theme,
                )
            })
            .collect();
        let list = List::new(&rows, self.choices.len(), width, false);
        for ((position, index), row) in shown.iter().zip(&rows) {
            if self.choices[*index].gap && self.search.is_empty() {
                body.push(Line::default());
            }
            body.extend(list.row(*position, row, *position == self.selected, width, theme));
        }
        if filtered.is_empty() {
            body.push(Line::from(vec![
                Span::raw("  "),
                Span::styled("No matches", theme.dim),
            ]));
        }
        let hints = self.render_hints(filtered.len(), count, width, theme);
        let meta = if self.meta.is_empty() {
            Vec::new()
        } else {
            vec![vec![Span::styled(self.meta.clone(), theme.dim)]]
        };
        let mut lines = sheet::frame(
            theme.accent,
            sheet::rule(theme.accent, &[sheet::title(self.title)], &meta, width),
            body,
            hints,
            width,
        );
        lines.truncate(height.max(1));
        (lines, cursor.map(|(row, column)| (row + 1, column)))
    }
}

#[cfg(test)]
mod tests {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use tiechui_protocol::{ModelInfo, Op, ThinkingLevel};

    use super::{Outcome, Select, models};
    use crate::palette::{ColorLevel, Palette};
    use crate::theme::Theme;

    fn model(provider: &str, id: &str) -> ModelInfo {
        ModelInfo {
            provider: provider.into(),
            id: id.into(),
            context_window: 200_000,
            reasoning: true,
            runtime_options: None,
            thinking_levels: vec![ThinkingLevel::Off, ThinkingLevel::High],
        }
    }

    fn press(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn rendered_lines(select: &Select) -> Vec<String> {
        let theme = Theme::new(Palette {
            level: ColorLevel::TrueColor,
            foreground: None,
            background: None,
        });
        let (lines, _) = select.render(80, 24, &theme);
        lines
            .into_iter()
            .map(|line| {
                line.spans
                    .into_iter()
                    .map(|span| span.content.into_owned())
                    .collect()
            })
            .collect()
    }

    fn nine_models() -> [ModelInfo; 9] {
        [
            model("anthropic", "claude-sonnet-4-0"),
            model("anthropic", "claude-sonnet-4-5"),
            model("openai", "gpt-4o"),
            model("openai", "gpt-4.1"),
            model("openai", "gpt-5"),
            model("openai", "gpt-5-mini"),
            model("openai", "gpt-5.4"),
            model("openai", "o1"),
            model("openai", "o3"),
        ]
    }

    fn open_picker(catalog: &[ModelInfo]) -> Select {
        let Err(select) = Select::open(
            "Model",
            String::new(),
            models(catalog, Some(&catalog[0]), Some(ThinkingLevel::Off)),
            "",
        ) else {
            panic!("expected open picker");
        };
        select
    }

    fn type_text(select: &mut Select, text: &str) {
        for ch in text.chars() {
            assert!(
                matches!(select.key(press(KeyCode::Char(ch))), Outcome::Open),
                "typing '{ch}' in {text:?} must stay in search"
            );
        }
    }

    #[test]
    fn short_list_searches_digits_without_picking_row() {
        let catalog = nine_models();
        let mut select = open_picker(&catalog);

        let initial = rendered_lines(&select);
        assert!(
            initial
                .iter()
                .any(|line| line.contains("1. claude-sonnet-4-0")),
            "{initial:#?}"
        );
        assert!(
            initial.last().is_some_and(|h| h.contains("1-9 pick")),
            "{initial:#?}"
        );

        type_text(&mut select, "o3");
        assert_eq!(select.search, "o3");
        let after_o3 = rendered_lines(&select);
        assert!(
            after_o3.iter().any(|line| line.contains("Search  o3")),
            "{after_o3:#?}"
        );
        assert!(
            after_o3.last().is_some_and(|h| !h.contains("pick")),
            "{after_o3:#?}"
        );
        match select.key(press(KeyCode::Enter)) {
            Outcome::Pick(ops) => assert_eq!(
                ops,
                vec![Op::SetModel {
                    provider: "openai".into(),
                    model: "openai/o3".into(),
                }]
            ),
            _ => panic!("expected Enter to pick filtered o3"),
        }
    }

    #[test]
    fn short_list_restores_digit_pick_once_search_is_cleared() {
        let catalog = nine_models();
        let mut select = open_picker(&catalog);

        type_text(&mut select, "gpt-5");
        assert_eq!(select.search, "gpt-5");
        let after_gpt5 = rendered_lines(&select);
        assert!(
            after_gpt5.iter().any(|line| line.contains("gpt-5.4")),
            "{after_gpt5:#?}"
        );
        assert!(
            !after_gpt5.iter().any(|line| line.contains("gpt-4o")),
            "{after_gpt5:#?}"
        );
        assert!(
            after_gpt5.last().is_some_and(|h| !h.contains("pick")),
            "{after_gpt5:#?}"
        );

        for _ in 0.."gpt-5".len() {
            assert!(matches!(
                select.key(press(KeyCode::Backspace)),
                Outcome::Open
            ));
        }
        assert!(select.search.is_empty());
        let restored = rendered_lines(&select);
        assert!(
            restored.last().is_some_and(|h| h.contains("1-9 pick")),
            "{restored:#?}"
        );
        match select.key(press(KeyCode::Char('5'))) {
            Outcome::Pick(ops) => assert_eq!(
                ops,
                vec![Op::SetModel {
                    provider: "openai".into(),
                    model: "openai/gpt-5".into(),
                }]
            ),
            _ => panic!("expected digit 5 to pick fifth row when search is empty"),
        }
    }

    #[test]
    fn permissions_auto_description_mentions_workspace_edits() {
        let Err(select) = Select::open(
            "Permissions",
            String::new(),
            super::permissions(crate::status::PermissionMode::Rules),
            "",
        ) else {
            panic!("expected permissions picker");
        };
        let lines = rendered_lines(&select);
        assert!(
            lines
                .iter()
                .any(|line| line.contains("auto") && line.contains("workspace edits")),
            "{lines:#?}"
        );
    }

    #[test]
    fn permissions_yolo_requires_confirmation_before_picking() {
        let open = || {
            let Err(select) = Select::open(
                "Permissions",
                String::new(),
                super::permissions(crate::status::PermissionMode::Rules),
                "",
            ) else {
                panic!("expected permissions picker");
            };
            select
        };

        let mut select = open();
        assert!(matches!(
            select.key(press(KeyCode::Char('3'))),
            Outcome::Open
        ));
        let confirm_lines = rendered_lines(&select);
        assert!(
            confirm_lines
                .iter()
                .any(|line| line.contains("Enable yolo") && line.contains("?")),
            "{confirm_lines:#?}"
        );
        assert!(
            confirm_lines
                .iter()
                .any(|line| line.contains("config.toml")),
            "{confirm_lines:#?}"
        );
        assert!(matches!(select.key(press(KeyCode::Enter)), Outcome::Cancel));

        let mut select = open();
        assert!(matches!(
            select.key(press(KeyCode::Char('3'))),
            Outcome::Open
        ));
        assert!(matches!(select.key(press(KeyCode::Esc)), Outcome::Cancel));

        let mut select = open();
        assert!(matches!(select.key(press(KeyCode::Down)), Outcome::Open));
        assert!(matches!(select.key(press(KeyCode::Down)), Outcome::Open));
        assert!(matches!(select.key(press(KeyCode::Enter)), Outcome::Open));
        match select.key(press(KeyCode::Char('1'))) {
            Outcome::Pick(ops) => assert_eq!(
                ops,
                vec![Op::RunCommand {
                    name: "permissions".into(),
                    arguments: "yolo".into(),
                }]
            ),
            _ => panic!("expected confirmation to pick yolo"),
        }

        let mut select = open();
        assert!(matches!(
            select.key(press(KeyCode::Char('3'))),
            Outcome::Open
        ));
        assert!(matches!(select.key(press(KeyCode::Up)), Outcome::Open));
        match select.key(press(KeyCode::Enter)) {
            Outcome::Pick(ops) => assert_eq!(
                ops,
                vec![Op::RunCommand {
                    name: "permissions".into(),
                    arguments: "yolo".into(),
                }]
            ),
            _ => panic!("expected Up+Enter in confirmation to pick yolo"),
        }
    }
}
