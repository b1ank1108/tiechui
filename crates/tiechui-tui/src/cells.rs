//! History cells: finished transcript entries rendered into native scrollback.

use std::time::Duration;

use ratatui_core::style::{Modifier, Style};
use ratatui_core::text::{Line, Span};
use tiechui_protocol::{NotificationItem, NotificationOutcome, NotificationSource};

use crate::activity;
use crate::markdown;
use crate::theme::Theme;
use crate::tools::{self, Tool, View};
use crate::wrap::{self, wrap};

#[derive(Debug, Clone, PartialEq)]
pub enum Cell {
    /// The session header, printed when a session opens.
    Header(crate::header::Header),
    Compaction {
        summary: String,
        tokens_before: u64,
        degraded: bool,
    },
    User(String),
    Assistant(String),
    Thinking(String),
    ThinkingSummary(String),
    /// One group from `tools::groups`.
    Tools(Vec<Tool>),
    Notifications(Vec<NotificationItem>),
    /// Between tool activity and the answer that follows it.
    Separator,
    Worked(Duration),
    Error(String),
    /// A recoverable state worth noticing, such as paused automatic compaction.
    Warning(String),
    Interrupted,
    /// A command's report: its title, then plain text.
    Info {
        title: String,
        text: String,
    },
}

pub const INTERRUPTED: &str = "Conversation interrupted - tell the model what to do differently.";

/// Columns before a control row's label.
const CONTROL_INDENT: usize = 4;
const CONTROL_PADDING: usize = 2;

/// What a folded cell hides, which names its control row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Fold {
    /// Output rows cut from a preview; its `+ N lines` row is the control.
    Lines,
    Details,
    Summary,
    Thinking,
}

impl Cell {
    /// Scrollback rendering.
    pub fn lines(&self, width: usize, theme: &Theme) -> Vec<Line<'static>> {
        self.render(width, theme, View::History, false)
    }

    fn fold_kind(&self, width: usize, theme: &Theme) -> Option<Fold> {
        match self {
            Cell::Tools(tools) => tools::fold(tools, width, theme),
            Cell::Compaction { summary, .. } if !summary.trim().is_empty() => Some(Fold::Summary),
            Cell::ThinkingSummary(_) => Some(Fold::Thinking),
            _ => None,
        }
    }

    fn render_folded_body(
        &self,
        width: usize,
        theme: &Theme,
        unfolded: bool,
        show_thinking: bool,
    ) -> Vec<Line<'static>> {
        if unfolded {
            return self.render(width, theme, View::Transcript, true);
        }
        match self {
            Cell::Compaction {
                summary,
                tokens_before,
                degraded,
            } => checkpoint(
                summary,
                *tokens_before,
                *degraded,
                false,
                false,
                width,
                theme,
            ),
            _ => self.render(width, theme, View::History, show_thinking),
        }
    }

    /// The form in app-drawn transcripts, where a click can expand a cell in place: foldable
    /// cells end in a dim control row, the activity disclosure, whose index is returned.
    pub fn folded(
        &self,
        width: usize,
        theme: &Theme,
        unfolded: bool,
        show_thinking: bool,
    ) -> (Vec<Line<'static>>, Option<usize>) {
        let Some(fold) = self.fold_kind(width, theme) else {
            return (
                self.render(width, theme, View::History, show_thinking),
                None,
            );
        };
        let mut lines = self.render_folded_body(width, theme, unfolded, show_thinking);
        if lines.is_empty() {
            return (lines, None);
        }
        let Some(label) = fold_label(fold, unfolded) else {
            let row = lines.len() - 1;
            return (lines, Some(row));
        };
        lines.push(wrap::fit(
            vec![
                Span::raw(" ".repeat(CONTROL_INDENT)),
                Span::styled(label, theme.dim),
            ],
            width,
            true,
        ));
        let row = lines.len() - 1;
        (lines, Some(row))
    }

    fn render_status(&self, width: usize, theme: &Theme, expanded: bool) -> Vec<Line<'static>> {
        match self {
            Cell::Header(header) => render_header(header, width, theme, expanded),
            Cell::Compaction {
                summary,
                tokens_before,
                degraded,
            } => checkpoint(
                summary,
                *tokens_before,
                *degraded,
                expanded,
                !expanded,
                width,
                theme,
            ),
            Cell::Separator => vec![Line::from(Span::styled("─".repeat(width), theme.dim))],
            Cell::Worked(duration) => render_worked(*duration, width, theme),
            Cell::Error(message) => error_banner(message, theme, width),
            Cell::Warning(message) => wrap(
                &[Span::styled(message.clone(), theme.warning)],
                width,
                &[Span::styled("▲ ", theme.warning)],
                &[Span::raw("  ")],
            ),
            Cell::Interrupted => error_banner(INTERRUPTED, theme, width),
            Cell::Info { title, text } => render_info(title, text, width, theme),
            Cell::User(_)
            | Cell::Assistant(_)
            | Cell::ThinkingSummary(_)
            | Cell::Thinking(_)
            | Cell::Tools(_)
            | Cell::Notifications(_) => Vec::new(),
        }
    }

    pub fn render(
        &self,
        width: usize,
        theme: &Theme,
        view: View,
        show_thinking: bool,
    ) -> Vec<Line<'static>> {
        let expanded = matches!(view, View::Transcript);
        match self {
            Cell::User(text) => user(text, width, theme),
            Cell::Assistant(source) => assistant(source, width, theme),
            Cell::ThinkingSummary(text) => render_thinking_summary(text, width, theme, expanded),
            Cell::Thinking(text) => render_thinking(text, width, theme, expanded, show_thinking),
            Cell::Tools(tools) => tools::render(tools, width, theme, view),
            Cell::Notifications(items) => items
                .iter()
                .map(|item| notification_line(item, width, theme))
                .collect(),
            Cell::Header(_)
            | Cell::Compaction { .. }
            | Cell::Separator
            | Cell::Worked(_)
            | Cell::Error(_)
            | Cell::Warning(_)
            | Cell::Interrupted
            | Cell::Info { .. } => self.render_status(width, theme, expanded),
        }
    }
}

fn render_header(
    header: &crate::header::Header,
    width: usize,
    theme: &Theme,
    expanded: bool,
) -> Vec<Line<'static>> {
    if expanded {
        Vec::new()
    } else {
        crate::header::render(header, width, theme)
    }
}

fn fold_label(fold: Fold, unfolded: bool) -> Option<&'static str> {
    match fold {
        Fold::Lines => unfolded.then_some("− Show less"),
        Fold::Details => Some(if unfolded {
            "− Hide details"
        } else {
            "+ Show details"
        }),
        Fold::Summary => Some(if unfolded {
            "− Hide summary"
        } else {
            "+ Show summary"
        }),
        Fold::Thinking => Some(if unfolded {
            "− Hide thinking"
        } else {
            "+ Show thinking"
        }),
    }
}

fn render_thinking_summary(
    text: &str,
    width: usize,
    theme: &Theme,
    expanded: bool,
) -> Vec<Line<'static>> {
    if expanded {
        return thinking(text, width, theme);
    }
    let Some(title) = activity::heading(text) else {
        return Vec::new();
    };
    wrap(
        &[Span::styled(
            format!("Thought · {}", tools::plain(title)),
            theme.dim,
        )],
        width,
        &[Span::styled("• ", theme.dim)],
        &[Span::raw("  ")],
    )
}

fn render_thinking(
    text: &str,
    width: usize,
    theme: &Theme,
    expanded: bool,
    show_thinking: bool,
) -> Vec<Line<'static>> {
    let (content, visible) = activity::reasoning(text);
    match (expanded, visible, show_thinking) {
        (true, ..) => thinking(text, width, theme),
        (false, true, _) | (false, false, true) => thinking(&content, width, theme),
        _ => Vec::new(),
    }
}

fn render_worked(duration: Duration, width: usize, theme: &Theme) -> Vec<Line<'static>> {
    let label = format!(" Worked for {} ", activity::elapsed(duration));
    let rule = width.saturating_sub(wrap::width(&label));
    let left = rule / 2;
    vec![wrap::fit(
        vec![Span::styled(
            format!("{}{label}{}", "─".repeat(left), "─".repeat(rule - left)),
            theme.dim,
        )],
        width,
        false,
    )]
}

fn render_info(title: &str, text: &str, width: usize, theme: &Theme) -> Vec<Line<'static>> {
    if title == "/goal" {
        return crate::goal::report(text, width, theme);
    }
    if title == "/rewind" && is_rewind_checkpoint(text.trim()) {
        let body = tools::plain(text);
        return checkpoint_line(
            vec![Span::styled(body.trim().to_owned(), theme.dim)],
            width,
            theme,
        );
    }
    let mut lines = wrap(
        &[Span::styled(
            title.to_owned(),
            Style::default().add_modifier(Modifier::BOLD),
        )],
        width,
        &[Span::styled("• ", theme.dim)],
        &[Span::raw("  ")],
    );
    for row in tools::plain(text).lines() {
        lines.extend(wrap(
            &[Span::styled(row.to_owned(), theme.dim)],
            width,
            &[Span::raw("  ")],
            &[Span::raw("  ")],
        ));
    }
    lines
}

/// The label and two columns on either side share one hover and click target.
pub fn on_control(line: &Line<'_>, column: usize, width: usize) -> bool {
    let end = wrap::line_width(line).min(width);
    end > CONTROL_INDENT
        && (CONTROL_INDENT.saturating_sub(CONTROL_PADDING)
            ..end.saturating_add(CONTROL_PADDING).min(width))
            .contains(&column)
}

/// A control row under the pointer: its label in Accent and bold, like a focused link.
pub fn hovered(line: &Line<'_>, theme: &Theme) -> Line<'static> {
    let label: String = line
        .spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect();
    Line::from(vec![
        Span::raw(" ".repeat(CONTROL_INDENT)),
        Span::styled(
            label.trim_start().to_owned(),
            theme.accent.add_modifier(Modifier::BOLD),
        ),
    ])
}

fn pad(mut line: Line<'static>, width: usize, style: Style) -> Line<'static> {
    let used = wrap::line_width(&line);
    if used < width {
        line.spans.push(Span::raw(" ".repeat(width - used)));
    }
    for span in &mut line.spans {
        span.style = style.patch(span.style);
    }
    line
}

/// User text on the soft background surface.
fn user(text: &str, width: usize, theme: &Theme) -> Vec<Line<'static>> {
    let surface = theme.user();
    let marker = Span::styled(
        "› ",
        Style::default().add_modifier(Modifier::BOLD | Modifier::DIM),
    );
    let mut lines = vec![pad(Line::default(), width, surface)];
    for (index, part) in text.split('\n').enumerate() {
        let first = if index == 0 {
            marker.clone()
        } else {
            Span::raw("  ")
        };
        for line in wrap(
            &[Span::raw(part.to_owned())],
            width,
            &[first],
            &[Span::raw("  ")],
        ) {
            lines.push(pad(line, width, surface));
        }
    }
    lines.push(pad(Line::default(), width, surface));
    lines
}

/// Markdown under a dim `•` with a fixed two-column indent.
pub fn assistant(source: &str, width: usize, theme: &Theme) -> Vec<Line<'static>> {
    let mut lines = markdown::render(source, width.saturating_sub(2).max(1), theme);
    while lines.last().is_some_and(|line| wrap::line_width(line) == 0) {
        lines.pop();
    }
    lines
        .into_iter()
        .enumerate()
        .map(|(index, mut line)| {
            let prefix = if index == 0 {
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

/// Thinking under a dim `•`, dim and italic over the Markdown styles.
fn thinking(source: &str, width: usize, theme: &Theme) -> Vec<Line<'static>> {
    let base = theme.dim.add_modifier(Modifier::ITALIC);
    let mut lines = assistant(source, width, theme);
    for line in &mut lines {
        for (index, span) in line.spans.iter_mut().enumerate() {
            if index > 0 {
                span.style = base.patch(span.style);
            }
        }
    }
    if lines.iter().all(|line| wrap::line_width(line) <= 2) {
        return Vec::new();
    }
    lines
}

fn error_banner(message: &str, theme: &Theme, width: usize) -> Vec<Line<'static>> {
    let split = [" — ", " – ", " - ", ": "]
        .into_iter()
        .filter_map(|sep| message.find(sep))
        .min();
    let spans = match split {
        Some(index) if index > 0 => vec![
            Span::styled(message[..index].to_owned(), theme.error),
            Span::styled(message[index..].to_owned(), theme.dim),
        ],
        _ => vec![Span::styled(message.to_owned(), theme.error)],
    };
    wrap(
        &spans,
        width,
        &[Span::styled("× ", theme.error.add_modifier(Modifier::BOLD))],
        &[Span::raw("  ")],
    )
}

fn is_rewind_checkpoint(text: &str) -> bool {
    text.starts_with("Files: ") || text.starts_with("Files recovered.")
}

/// A full-width centered `┄` rule with `label` in the middle; wraps cleanly on narrow screens.
pub fn checkpoint_line(
    label: Vec<Span<'static>>,
    width: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let width = width.max(1);
    if width <= 4 {
        return wrap(&label, width, &[], &[]);
    }
    let wrapped = wrap(&label, width - 4, &[], &[]);
    wrapped
        .into_iter()
        .enumerate()
        .map(|(index, line)| {
            let used = wrap::line_width(&line);
            if index == 0 && used + 4 <= width {
                let rule = width - used - 2;
                let left = rule / 2;
                let right = rule - left;
                let mut spans = vec![Span::styled(format!("{} ", "┄".repeat(left)), theme.dim)];
                spans.extend(line.spans);
                spans.push(Span::styled(format!(" {}", "┄".repeat(right)), theme.dim));
                wrap::fit(spans, width, false)
            } else {
                let pad = width.saturating_sub(used) / 2;
                let mut spans = Vec::with_capacity(line.spans.len() + 1);
                if pad > 0 {
                    spans.push(Span::raw(" ".repeat(pad)));
                }
                spans.extend(line.spans);
                wrap::fit(spans, width, false)
            }
        })
        .collect()
}

/// A context checkpoint: a centered `┄` rule, with a warning row when the summary is partial;
/// the transcript adds the summary itself.
fn checkpoint(
    summary: &str,
    tokens_before: u64,
    degraded: bool,
    expanded: bool,
    hint: bool,
    width: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let mut title = vec![Span::styled(
        format!(
            "Compacted context · {} tokens summarized",
            crate::status::compact_tokens(tokens_before)
        ),
        theme.dim,
    )];
    if degraded {
        title.push(Span::styled(" · ", theme.dim));
        title.push(Span::styled("partial", theme.warning));
    }
    if hint {
        title.push(Span::styled(" · ctrl+o to view", theme.dim));
    }
    let mut lines = checkpoint_line(title, width, theme);
    if degraded {
        lines.extend(wrap(
            &[Span::styled(
                "Earlier messages did not fit the summary request.",
                theme.dim,
            )],
            width,
            &[Span::styled("  └ ", theme.dim)],
            &[Span::raw("    ")],
        ));
    }
    if expanded {
        lines.push(Line::default());
        for mut line in markdown::render(summary, width.saturating_sub(2).max(1), theme) {
            if !line.spans.is_empty() {
                line.spans.insert(0, Span::raw("  "));
            }
            lines.push(line);
        }
        while lines.last().is_some_and(|line| wrap::line_width(line) == 0) {
            lines.pop();
        }
    }
    lines
}

fn notification_line(item: &NotificationItem, width: usize, theme: &Theme) -> Line<'static> {
    let (marker, outcome_text, outcome_style) = match item.outcome {
        NotificationOutcome::Completed => ("✓ ", "completed", theme.success),
        NotificationOutcome::Failed => ("× ", "failed", theme.error),
        NotificationOutcome::Stopped => ("− ", "stopped", theme.dim),
    };
    let at = crate::rewind::time(item.timestamp);
    let mut suffix = vec![
        Span::styled(" · ", theme.dim),
        Span::styled(outcome_text, outcome_style),
    ];
    if !at.is_empty() {
        suffix.push(Span::styled(format!(" · {at}"), theme.dim));
    }
    let suffix_width: usize = suffix.iter().map(|span| wrap::width(&span.content)).sum();
    let raw_label = if matches!(item.source, NotificationSource::Session) {
        notification_label(&item.task_id)
    } else {
        item.name
            .as_deref()
            .map(notification_label)
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| notification_label(&item.task_id))
    };
    let label = if width > 2 + suffix_width {
        wrap::fit(vec![Span::raw(raw_label)], width - 2 - suffix_width, true).to_string()
    } else {
        raw_label
    };
    let mut spans = vec![
        Span::styled(marker, outcome_style),
        Span::styled(label, theme.secondary),
    ];
    spans.extend(suffix);
    wrap::fit(spans, width, true)
}

fn notification_label(text: &str) -> String {
    tools::plain(text)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}
