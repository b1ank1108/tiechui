//! Child task viewer with background and stop actions, and the dispatch's transcript cell.
use std::time::Duration;

use crate::{
    activity,
    pager::Pager,
    sheet,
    status::compact_tokens,
    theme::Theme,
    tools::{Tool, View, plain},
    wrap,
};
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui_core::style::{Modifier, Style};
use ratatui_core::text::{Line, Span};
use serde_json::Value;
use tiechui_protocol::{AgentDispatch, AgentState, AgentTask, SubagentsView};

pub enum Outcome {
    Open,
    Close,
    Send(Value),
}

pub struct Panel {
    pub records: Vec<AgentDispatch>,
    selected: usize,
    search: String,
    searching: bool,
    grouped: bool,
    thinking: bool,
    expanded: bool,
    pager: Pager,
}

pub fn indicator(view: &SubagentsView) -> Option<String> {
    match view.background() {
        0 => None,
        1 => Some("1 agent".into()),
        count => Some(format!("{count} agents")),
    }
}

pub(crate) fn dispatch(tool: &Tool) -> Option<AgentDispatch> {
    let output = tool.output.as_ref().or(tool.partial.as_ref())?;
    serde_json::from_value::<AgentDispatch>(output["details"].clone()).ok()
}

pub(crate) fn has_dispatch(tool: &Tool) -> bool {
    dispatch(tool).is_some()
}

pub(crate) fn update_dispatch(tool: &mut Tool, records: &[AgentDispatch]) -> bool {
    let Some(output) = tool.output.as_mut() else {
        return false;
    };
    let Ok(existing) = serde_json::from_value::<AgentDispatch>(output["details"].clone()) else {
        return false;
    };
    let Some(latest) = records.iter().find(|record| record.id == existing.id) else {
        return false;
    };
    if (!existing.background && !latest.background) || existing == *latest {
        return false;
    }
    let Ok(value) = serde_json::to_value(latest) else {
        return false;
    };
    output["details"] = value;
    true
}

fn preview(text: &str, width: usize) -> String {
    let text = plain(text).split_whitespace().collect::<Vec<_>>().join(" ");
    wrap::fit(vec![Span::raw(text)], width, true).to_string()
}

fn text_lines(text: &str, style: Style, width: usize) -> Vec<Line<'static>> {
    text.split('\n')
        .flat_map(|line| wrap::wrap(&[Span::styled(line.to_owned(), style)], width, &[], &[]))
        .collect()
}

fn state(task: &AgentTask, theme: &Theme) -> (&'static str, Style) {
    match task.state {
        AgentState::Waiting => ("○", theme.dim),
        AgentState::Running => ("●", theme.accent),
        AgentState::Completed => ("✓", theme.success),
        AgentState::Failed => ("✗", theme.error),
        AgentState::Cancelled | AgentState::Skipped => ("−", theme.dim),
    }
}

fn task_label(task: &AgentTask) -> String {
    let agent = plain(&task.agent);
    let id = plain(&task.id);
    if id.is_empty() {
        return agent;
    }
    match task
        .name
        .as_deref()
        .map(plain)
        .filter(|name| !name.is_empty())
    {
        Some(name) => format!("{id} ({name}) · {agent}"),
        None => format!("{id} · {agent}"),
    }
}

fn usage(task: &AgentTask) -> String {
    let usage = &task.usage;
    let mut parts = vec![
        count(task.turns as usize, "turn"),
        format!(
            "{} in · {} out",
            compact_tokens(usage.input),
            compact_tokens(usage.output)
        ),
    ];
    if usage.cache_read + usage.cache_write > 0 {
        parts.push(format!(
            "{} cached",
            compact_tokens(usage.cache_read + usage.cache_write)
        ));
    }
    if let Some(cost) = usage.cost_nano_usd {
        parts.push(format!("${:.4}", cost as f64 / 1e9));
    }
    let model = plain(&task.model);
    if !model.is_empty() {
        parts.push(model);
    }
    parts.join(" · ")
}

fn count(n: usize, noun: &str) -> String {
    format!("{n} {noun}{}", if n == 1 { "" } else { "s" })
}

fn state_label(state: AgentState) -> &'static str {
    match state {
        AgentState::Waiting => "waiting",
        AgentState::Running => "running",
        AgentState::Completed => "completed",
        AgentState::Failed => "failed",
        AgentState::Cancelled => "cancelled",
        AgentState::Skipped => "skipped",
    }
}

fn task_elapsed(task: &AgentTask, now: i64) -> Option<String> {
    (task.state.active() && task.started_at > 0).then(|| {
        let millis = (now - task.started_at).max(0) as u64;
        activity::elapsed(Duration::from_millis(millis))
    })
}

fn section_heading(title: &'static str, theme: &Theme) -> Line<'static> {
    Line::from(Span::styled(title, theme.dim.add_modifier(Modifier::BOLD)))
}

fn task_header_line(task: &AgentTask, width: usize, theme: &Theme, now: i64) -> Line<'static> {
    let mut left = vec![Span::styled(
        task_label(task),
        Style::default().add_modifier(Modifier::BOLD),
    )];
    if task.background {
        left.push(Span::styled(" · background", theme.dim));
    } else if !task.id.is_empty() {
        left.push(Span::styled(" · foreground", theme.dim));
    }
    let (icon, color) = state(task, theme);
    let mut right = vec![Span::styled(
        format!("{icon} {}", state_label(task.state)),
        color,
    )];
    if let Some(elapsed) = task_elapsed(task, now) {
        right.push(Span::styled(format!(" · {elapsed}"), theme.dim));
    }
    sheet::split(left, right, width)
}

fn task_quote_lines(
    task: &AgentTask,
    width: usize,
    theme: &Theme,
    expanded: bool,
) -> Vec<Line<'static>> {
    if task.task.is_empty() {
        return Vec::new();
    }
    let bar = [Span::styled("│ ", theme.separator)];
    let text = if expanded {
        plain(&task.task)
    } else {
        preview(&task.task, width.saturating_sub(2))
    };
    text.split('\n')
        .flat_map(|line| {
            wrap::wrap(
                &[Span::styled(line.to_owned(), theme.dim)],
                width,
                &bar,
                &bar,
            )
        })
        .collect()
}

fn expanded_meta_lines(
    task: &AgentTask,
    width: usize,
    theme: &Theme,
    thinking: bool,
) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    if thinking && !task.thinking.is_empty() {
        lines.push(Line::default());
        lines.push(section_heading("THINKING", theme));
        lines.extend(text_lines(&plain(&task.thinking), theme.dim, width));
    }
    lines.push(Line::default());
    for (name, path) in [
        ("Full output", &task.output_path),
        ("Full thinking", &task.thinking_path),
    ] {
        if let Some(path) = path {
            lines.extend(text_lines(
                &format!("{name}: {}", plain(path)),
                theme.dim,
                width,
            ));
        }
    }
    lines.extend(text_lines(&usage(task), theme.dim, width));
    lines
}

/// A task in full: header and task quote, OUTPUT section, then thinking, files and usage.
pub fn task_lines(
    task: &AgentTask,
    width: usize,
    theme: &Theme,
    expanded: bool,
    thinking: bool,
) -> Vec<Line<'static>> {
    let mut lines = vec![task_header_line(task, width, theme, crate::shells::now())];
    lines.extend(task_quote_lines(task, width, theme, expanded));
    lines.push(Line::default());
    lines.push(section_heading("OUTPUT", theme));
    let format_body = |text: &str| {
        if expanded {
            plain(text)
        } else {
            preview(text, width)
        }
    };
    if !task.output.is_empty() {
        lines.extend(text_lines(
            &format_body(&task.output),
            Style::default(),
            width,
        ));
    }
    if let Some(error) = &task.diagnostic {
        lines.extend(text_lines(&plain(error), theme.error, width));
    }
    if task.output.is_empty() && task.diagnostic.is_none() {
        lines.push(Line::from(Span::styled("(no output)", theme.dim)));
    }
    if expanded {
        lines.extend(expanded_meta_lines(task, width, theme, thinking));
    }
    lines
}

fn header_bullet(
    tool: &Tool,
    background: bool,
    tasks: &[AgentTask],
    theme: &Theme,
    view: View,
) -> Span<'static> {
    if !tool.done() {
        if let View::Live { phase, now } = view {
            let elapsed = tool.started.map_or(Duration::ZERO, |started| {
                now.saturating_duration_since(started)
            });
            return activity::bullet(theme, phase, elapsed);
        }
        return Span::styled("•", theme.dim);
    }
    let tone = if tool.error {
        theme.error
    } else if background && tasks.iter().any(|task| task.state.active()) {
        theme.accent
    } else {
        theme.success
    };
    Span::styled("•", tone.add_modifier(Modifier::BOLD))
}

fn header_suffix(tool: &Tool, tasks: &[AgentTask], view: View) -> String {
    let mut suffix = Vec::new();
    if !tasks.is_empty() {
        suffix.push(count(tasks.len(), "task"));
    }
    let running = tasks.iter().filter(|task| task.state.active()).count();
    if running > 0 && !tool.done() {
        suffix.push(format!("{running} running"));
    }
    if let View::Live { now, .. } = view
        && !tool.done()
        && tool
            .started
            .is_some_and(|started| now.saturating_duration_since(started) >= Duration::from_secs(2))
    {
        suffix.push("ctrl+b background".to_owned());
    }
    if let Some(duration) = tool
        .duration
        .filter(|d| *d >= Duration::from_secs(1) && tool.done())
    {
        suffix.push(activity::elapsed(duration));
    }
    suffix.iter().map(|part| format!(" · {part}")).collect()
}

fn pad_label(label: &str, target: usize) -> String {
    let fitted = wrap::fit(vec![Span::raw(label.to_owned())], target, true).to_string();
    let pad = target.saturating_sub(wrap::width(&fitted));
    format!("{fitted}{}  ", " ".repeat(pad))
}

fn cell_body(text: &str, style: Style, width: usize, expanded: bool) -> Vec<Line<'static>> {
    let indent = [Span::raw("      ")];
    if !expanded {
        return vec![wrap::fit(
            vec![
                indent[0].clone(),
                Span::styled(preview(text, width.saturating_sub(6)), style),
            ],
            width,
            true,
        )];
    }
    plain(text)
        .split('\n')
        .flat_map(|line| {
            wrap::wrap(
                &[Span::styled(line.to_owned(), style)],
                width,
                &indent,
                &indent,
            )
        })
        .collect()
}

fn render_task_cell(
    index: usize,
    task: &AgentTask,
    name_width: usize,
    width: usize,
    theme: &Theme,
    expanded: bool,
) -> Vec<Line<'static>> {
    let (icon, color) = state(task, theme);
    let status = match task.state {
        AgentState::Completed => String::new(),
        state => format!(" · {}", format!("{state:?}").to_lowercase()),
    };
    let room = width.saturating_sub(name_width + 8 + wrap::width(&status));
    let head = vec![
        Span::styled(if index == 0 { "  └ " } else { "    " }, theme.dim),
        Span::styled(format!("{icon} "), color),
        Span::raw(pad_label(&task_label(task), name_width)),
        Span::styled(preview(&task.task, room), theme.dim),
        Span::styled(status, color),
    ];
    let mut lines = vec![wrap::fit(head, width, true)];
    if !task.output.is_empty() {
        lines.extend(cell_body(&task.output, Style::default(), width, expanded));
    }
    if let Some(error) = &task.diagnostic {
        lines.extend(cell_body(error, theme.error, width, expanded));
    }
    if expanded {
        lines.extend(cell_body(&usage(task), theme.dim, width, true));
    }
    lines
}

/// The dispatch's cell: a header like other tools, then a row per task with its result.
pub fn render(tool: &Tool, width: usize, theme: &Theme, view: View) -> Vec<Line<'static>> {
    let record = dispatch(tool);
    let background = record.as_ref().is_some_and(|r| r.background);
    let tasks = record.map(|r| r.tasks).unwrap_or_default();
    let title = if !tool.done() {
        "Delegating"
    } else if background {
        "Delegated in background"
    } else {
        "Delegated"
    };
    let mut lines = vec![wrap::fit(
        vec![
            header_bullet(tool, background, &tasks, theme, view),
            Span::raw(" "),
            Span::styled(title, Style::default().add_modifier(Modifier::BOLD)),
            Span::styled(header_suffix(tool, &tasks, view), theme.dim),
        ],
        width,
        true,
    )];
    let expanded = matches!(view, View::Transcript);
    let name_width = tasks
        .iter()
        .map(|task| wrap::width(&task_label(task)))
        .max()
        .unwrap_or(0)
        .min(16.max(width / 3));
    for (index, task) in tasks.iter().enumerate() {
        lines.extend(render_task_cell(
            index, task, name_width, width, theme, expanded,
        ));
    }
    if tasks.is_empty()
        && let Some(output) = &tool.output
    {
        lines.extend(wrap::wrap(
            &[Span::styled(crate::tools::output_text(output), theme.error)],
            width,
            &[Span::raw("  └ ")],
            &[Span::raw("    ")],
        ));
    }
    lines
}

const LIST: usize = 28;

impl Panel {
    /// Width the main-session preview is wrapped to for a panel `width` columns wide.
    pub fn main_width(width: usize) -> usize {
        if width >= 70 { width - LIST - 4 } else { width }
    }

    pub fn new(records: Vec<AgentDispatch>) -> Self {
        Self {
            records,
            selected: 0,
            search: String::new(),
            searching: false,
            grouped: false,
            thinking: false,
            expanded: false,
            pager: Pager::from_top(),
        }
    }

    fn tasks(&self) -> Vec<(String, usize, &AgentTask)> {
        let needle = self.search.to_lowercase();
        let mut tasks = self
            .records
            .iter()
            .flat_map(|r| {
                r.tasks
                    .iter()
                    .enumerate()
                    .map(|(i, t)| (r.id.clone(), i, t))
            })
            .filter(|(_, _, t)| {
                format!(
                    "{} {} {} {} {} {}",
                    t.id,
                    t.name.as_deref().unwrap_or_default(),
                    t.agent,
                    t.model,
                    t.task,
                    t.output
                )
                .to_lowercase()
                .contains(&needle)
            })
            .collect::<Vec<_>>();
        if self.grouped {
            tasks.sort_by_key(|(_, _, t)| t.state);
        }
        tasks
    }

    fn selected_task(&self) -> Option<(String, usize, &AgentTask)> {
        let index = self.selected.checked_sub(1)?;
        self.tasks().into_iter().nth(index)
    }

    pub fn update(&mut self, records: Vec<AgentDispatch>) {
        let selected = self.selected_task().map(|(id, index, _)| (id, index));
        self.records = records;
        if let Some(selected) = selected {
            self.selected = self
                .tasks()
                .iter()
                .position(|(id, i, _)| (id.clone(), *i) == selected)
                .map_or(0, |i| i + 1);
        }
    }

    fn active_target(&self) -> Option<(String, bool)> {
        let (dispatch_id, _, task) = self.selected_task()?;
        if !task.state.active() {
            return None;
        }
        let id = if task.id.is_empty() {
            dispatch_id
        } else {
            task.id.clone()
        };
        Some((id, task.background))
    }

    fn task_action(&self, key: KeyEvent) -> Option<Outcome> {
        let (id, background) = self
            .active_target()
            .filter(|_| !key.modifiers.contains(KeyModifiers::ALT))?;
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        match (key.code, self.searching, control, background) {
            (KeyCode::Char('b'), false, false, false) => {
                Some(Outcome::Send(serde_json::json!({ "background": id })))
            }
            (KeyCode::Char('x'), false, _, _) | (KeyCode::Char('x'), true, true, _) => {
                Some(Outcome::Send(serde_json::json!({ "stop": id })))
            }
            _ => None,
        }
    }

    fn control_key(&mut self, code: KeyCode) -> bool {
        match code {
            KeyCode::Char('f') => self.searching = !self.searching,
            KeyCode::Char('s') => {
                self.grouped = !self.grouped;
                self.selected = 0;
            }
            KeyCode::Char('t') => self.thinking = !self.thinking,
            _ => return false,
        }
        true
    }

    fn search_key(&mut self, key: KeyEvent, control: bool) {
        match key.code {
            KeyCode::Esc | KeyCode::Enter => self.searching = false,
            KeyCode::Backspace => {
                self.search.pop();
                self.selected = 0;
            }
            KeyCode::Char(c) if !control => {
                self.search.push(c);
                self.selected = 0;
            }
            _ => {}
        }
    }

    fn list_key(&mut self, code: KeyCode) -> Outcome {
        let count = self.tasks().len() + 1;
        match code {
            KeyCode::Esc => return Outcome::Close,
            KeyCode::Left | KeyCode::Up => self.selected = (self.selected + count - 1) % count,
            KeyCode::Right | KeyCode::Down => self.selected = (self.selected + 1) % count,
            KeyCode::Enter if self.selected == 0 => return Outcome::Close,
            KeyCode::Enter => {
                self.expanded = true;
                self.pager = Pager::from_top();
            }
            _ => {}
        }
        Outcome::Open
    }

    pub fn key(&mut self, key: KeyEvent) -> Outcome {
        if key.kind == KeyEventKind::Release {
            return Outcome::Open;
        }
        if let Some(outcome) = self.task_action(key) {
            return outcome;
        }
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        if control && self.control_key(key.code) {
            return Outcome::Open;
        }
        if self.searching {
            self.search_key(key, control);
            return Outcome::Open;
        }
        if self.expanded {
            if !self.pager.key(key) {
                self.expanded = false;
            }
            return Outcome::Open;
        }
        self.list_key(key.code)
    }

    fn list_row(
        index: usize,
        selected: usize,
        spans: Vec<Span<'static>>,
        row_width: usize,
        theme: &Theme,
    ) -> Line<'static> {
        let chosen = index == selected;
        let accent = theme.accent.add_modifier(Modifier::BOLD);
        let lead = if chosen {
            Span::styled("› ", accent)
        } else {
            Span::raw("  ")
        };
        let mut line = vec![lead];
        line.extend(spans.into_iter().map(|span| {
            if chosen && span.style == Style::default() {
                Span::styled(span.content, accent)
            } else {
                span
            }
        }));
        wrap::fit(line, row_width, true)
    }

    fn list_rows(
        tasks: &[(String, usize, &AgentTask)],
        selected: usize,
        row_width: usize,
        height: usize,
        theme: &Theme,
    ) -> Vec<Line<'static>> {
        let mut rows = Vec::with_capacity(1 + tasks.len() * 2);
        rows.push(Self::list_row(
            0,
            selected,
            vec![Span::raw("Main session")],
            row_width,
            theme,
        ));
        for (offset, (_, _, task)) in tasks.iter().enumerate() {
            let index = offset + 1;
            let chosen = index == selected;
            let (icon, color) = state(task, theme);
            rows.push(Self::list_row(
                index,
                selected,
                vec![
                    Span::styled(format!("{icon} "), color),
                    Span::raw(task_label(task)),
                ],
                row_width,
                theme,
            ));
            let tone = if chosen { theme.secondary } else { theme.dim };
            let summary = preview(&task.task, row_width.saturating_sub(4));
            rows.push(wrap::fit(
                vec![Span::raw("    "), Span::styled(summary, tone)],
                row_width,
                true,
            ));
        }
        let sel_start = if selected == 0 { 0 } else { 2 * selected - 1 };
        let sel_end = if selected == 0 { 1 } else { 2 * selected + 1 };
        let start = sel_end.saturating_sub(height).min(sel_start);
        rows.into_iter().skip(start).take(height).collect()
    }

    fn split_columns(
        mut list: Vec<Line<'static>>,
        preview: &[Line<'static>],
        height: usize,
        list_width: usize,
        body_width: usize,
        theme: &Theme,
    ) -> Vec<Line<'static>> {
        list.resize(height, Line::default());
        list.into_iter()
            .enumerate()
            .map(|(index, mut line)| {
                line.spans.push(Span::raw(
                    " ".repeat(list_width.saturating_sub(line.width())),
                ));
                line.spans.push(Span::styled(" │", theme.separator));
                if let Some(right) = preview.get(index)
                    && !right.spans.is_empty()
                {
                    line.spans.push(Span::raw("  "));
                    if wrap::line_width(right) > body_width {
                        line.spans
                            .extend(wrap::fit(right.spans.clone(), body_width, true).spans);
                    } else {
                        line.spans.extend(right.spans.clone());
                    }
                }
                line
            })
            .collect()
    }

    fn title_rule(
        tasks: &[(String, usize, &AgentTask)],
        width: usize,
        theme: &Theme,
    ) -> Line<'static> {
        let running = tasks
            .iter()
            .filter(|(_, _, task)| task.state.active())
            .count();
        let full = format!("{} · {running} running", count(tasks.len(), "agent"));
        let short = count(tasks.len(), "agent");
        sheet::rule(
            theme.accent,
            &[sheet::title("Subagents")],
            &[
                vec![Span::styled(full, theme.dim)],
                vec![Span::styled(short, theme.dim)],
            ],
            width,
        )
    }

    fn banner_lines(&self, width: usize, theme: &Theme, needs_input: bool) -> Vec<Line<'static>> {
        let mut lines = Vec::new();
        if needs_input {
            lines.push(wrap::fit(
                vec![
                    Span::raw("  "),
                    Span::styled("Main needs input", theme.warning),
                ],
                width,
                true,
            ));
        }
        if self.searching || !self.search.is_empty() {
            let cursor = if self.searching { "▏" } else { "" };
            lines.push(wrap::fit(
                vec![
                    Span::raw("  "),
                    Span::styled("Search  ", theme.dim),
                    Span::raw(self.search.clone()),
                    Span::styled(cursor, theme.accent),
                ],
                width,
                true,
            ));
        }
        lines
    }

    fn expanded_lines(
        &mut self,
        preview: &[Line<'static>],
        height: usize,
        width: usize,
    ) -> (Vec<Line<'static>>, Option<String>) {
        let shown = self.pager.viewport(preview, height);
        let (_, last, count) = self.pager.position();
        let position = (count > height).then(|| format!("{last} / {count}"));
        let lines = shown
            .into_iter()
            .map(|line| {
                if line.spans.is_empty() {
                    return line;
                }
                let overflow = wrap::line_width(&line) + 2 > width;
                let mut spans = vec![Span::raw("  ")];
                spans.extend(line.spans);
                if overflow {
                    wrap::fit(spans, width, true)
                } else {
                    Line::from(spans)
                }
            })
            .collect();
        (lines, position)
    }

    pub fn render(
        &mut self,
        width: usize,
        rows: usize,
        theme: &Theme,
        main: &[Line<'static>],
        needs_input: bool,
    ) -> Vec<Line<'static>> {
        let width = width.max(1);
        let tasks = self.tasks();
        let selected = self.selected.min(tasks.len());
        let title = Self::title_rule(&tasks, width, theme);
        let pairs = self.hint_pairs();
        if rows < 4 {
            let hints = sheet::hints(theme, &pairs, None, width);
            return [title, hints][2usize.saturating_sub(rows)..].to_vec();
        }
        let room = rows - 3;
        let mut body = self.banner_lines(width, theme, needs_input);
        let height = room.saturating_sub(body.len());
        let split = !self.expanded && width >= 70;
        let body_width = if split {
            Self::main_width(width)
        } else if self.expanded {
            width.saturating_sub(2).max(1)
        } else {
            width
        };
        let preview = if selected == 0 {
            std::borrow::Cow::Borrowed(main)
        } else {
            std::borrow::Cow::Owned(task_lines(
                tasks[selected - 1].2,
                body_width,
                theme,
                true,
                self.thinking,
            ))
        };
        let position = if self.expanded {
            let (lines, position) = self.expanded_lines(&preview, height, width);
            body.extend(lines);
            position
        } else {
            let row_width = if split { LIST } else { width };
            let list = Self::list_rows(&tasks, selected, row_width, height, theme);
            if split {
                body.extend(Self::split_columns(
                    list, &preview, height, LIST, body_width, theme,
                ));
            } else {
                body.extend(list);
            }
            None
        };
        body.resize(room, Line::default());
        let hints = sheet::hints(theme, &pairs, position.as_deref(), width);
        sheet::frame(theme.accent, title, body, hints, width)
    }

    fn action_hints(&self) -> Vec<(&'static str, &'static str)> {
        let Some((_, _, task)) = self.selected_task() else {
            return Vec::new();
        };
        let mut hints = Vec::new();
        if !task.background && task.state.active() {
            hints.push(("b", "background"));
        }
        if task.state.active() {
            hints.push(("x/ctrl+x", "stop"));
        }
        hints
    }

    fn hint_pairs(&self) -> Vec<(&'static str, &'static str)> {
        if self.searching {
            return vec![("enter", "done"), ("esc", "done")];
        }
        let thinking = if self.thinking {
            "hide thinking"
        } else {
            "thinking"
        };
        let actions = self.action_hints();
        if self.expanded {
            let mut pairs = vec![("↑/↓", "scroll")];
            pairs.extend(actions);
            pairs.extend([("ctrl+t", thinking), ("esc", "back")]);
            return pairs;
        }
        let group = if self.grouped { "ungroup" } else { "group" };
        let mut pairs = vec![("↑/↓", "select"), ("enter", "open")];
        pairs.extend(actions);
        pairs.extend([
            ("ctrl+f", "search"),
            ("ctrl+s", group),
            ("ctrl+t", thinking),
            ("esc", "back"),
        ]);
        pairs
    }
}
