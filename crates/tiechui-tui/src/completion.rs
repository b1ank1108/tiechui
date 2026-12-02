//! Shared presentation for command and resource completion.

use crate::{sheet, theme::Theme, wrap};
use ratatui_core::{
    style::{Modifier, Style},
    text::{Line, Span},
};
use unicode_segmentation::UnicodeSegmentation;

pub struct Row {
    pub label: String,
    pub description: String,
    pub source: String,
    pub indices: Vec<usize>,
}

fn push_styled(spans: &mut Vec<Span<'static>>, text: &str, style: Style) {
    match spans.last_mut() {
        Some(last) if last.style == style => last.content.to_mut().push_str(text),
        _ => spans.push(Span::styled(text.to_owned(), style)),
    }
}

fn highlight_label(
    label: &str,
    indices: &[usize],
    width: usize,
    base: Style,
    matched: Style,
) -> (Vec<Span<'static>>, usize) {
    if width == 0 {
        return (Vec::new(), 0);
    }
    let truncated = wrap::width(label) > width;
    let limit = if truncated {
        width.saturating_sub(1)
    } else {
        width
    };
    let mut spans = Vec::new();
    let mut used = 0;
    let mut char_pos = 0;
    for grapheme in label.graphemes(true) {
        let gw = wrap::width(grapheme);
        if used + gw > limit {
            break;
        }
        let range = char_pos..char_pos + grapheme.chars().count();
        char_pos = range.end;
        let style = if base != matched && indices.iter().any(|i| range.contains(i)) {
            matched
        } else {
            base
        };
        push_styled(&mut spans, grapheme, style);
        used += gw;
    }
    if truncated {
        push_styled(&mut spans, "…", base);
        used += 1;
    }
    (spans, used)
}

/// The title row with `status` flush right, then up to eight rows: matched characters bold,
/// the description cut at its end and the source right-aligned on wide terminals.
pub fn popup(
    title: Vec<Span<'static>>,
    rows: &[Row],
    selected: usize,
    status: &str,
    width: usize,
    height: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    if height == 0 {
        return Vec::new();
    }
    let mut lines = Vec::new();
    if height >= 2 {
        let mut left = vec![Span::raw("  ")];
        left.extend(title);
        let room = width.saturating_sub(wrap::line_width(&Line::from(left.clone())) + 4);
        let right = wrap::fit(vec![Span::styled(status.to_owned(), theme.dim)], room, true);
        lines.push(sheet::split(left, right.spans, width));
    }
    let count = height.saturating_sub(lines.len()).clamp(1, 8);
    let first = selected.saturating_sub(count - 1);
    let label_width = rows
        .iter()
        .map(|r| wrap::width(&r.label))
        .max()
        .unwrap_or(0)
        .min((width / 2).min(32));
    let wide = width >= 60;
    let accent = theme.accent.add_modifier(Modifier::BOLD);
    for (index, row) in rows.iter().enumerate().skip(first).take(count) {
        let chosen = index == selected;
        let mut left = vec![
            Span::raw("  "),
            if chosen {
                Span::styled("› ", accent)
            } else {
                Span::raw("  ")
            },
        ];
        let (base, matched) = if chosen {
            (accent, accent)
        } else {
            (
                Style::default(),
                Style::default().add_modifier(Modifier::BOLD),
            )
        };
        let (label_spans, used) =
            highlight_label(&row.label, &row.indices, label_width, base, matched);
        left.extend(label_spans);
        left.push(Span::raw(" ".repeat(label_width.saturating_sub(used) + 3)));
        let description = row
            .description
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        left.push(Span::styled(description, theme.dim));
        let right = if wide {
            vec![Span::styled(row.source.clone(), theme.dim)]
        } else {
            Vec::new()
        };
        lines.push(sheet::split(left, right, width));
    }
    lines.truncate(height);
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::palette::ColorLevel;

    fn label_spans<'a>(line: &'a Line<'static>) -> Vec<(&'a str, Style)> {
        line.spans
            .iter()
            .map(|span| (span.content.as_ref(), span.style))
            .collect()
    }

    #[test]
    fn highlights_combining_marks_and_zwj_emoji_by_grapheme_and_merges_runs() {
        let theme = Theme::fixture(ColorLevel::TrueColor, false);
        let bold = Style::default().add_modifier(Modifier::BOLD);
        let plain = Style::default();
        let rows = vec![
            Row {
                label: "selected".into(),
                description: "chosen row".into(),
                source: "File".into(),
                indices: vec![0, 1],
            },
            Row {
                label: "Cafe\u{0301}.rs".into(),
                description: "combining".into(),
                source: "File".into(),
                indices: vec![0, 2, 3],
            },
            Row {
                label: "a👨‍👩‍👧‍👦b.rs".into(),
                description: "zwj-after".into(),
                source: "File".into(),
                indices: vec![8],
            },
            Row {
                label: "a👨‍👩‍👧‍👦b.rs".into(),
                description: "zwj-hit".into(),
                source: "File".into(),
                indices: vec![1],
            },
            Row {
                label: "foobar".into(),
                description: "merged".into(),
                source: "File".into(),
                indices: vec![0, 1, 2],
            },
        ];
        let lines = popup(
            vec![Span::raw("Files")],
            &rows,
            0,
            "5 matches",
            80,
            10,
            &theme,
        );

        let combining = label_spans(&lines[2]);
        assert!(
            combining.contains(&("fe\u{0301}", bold)),
            "combining cluster should merge with adjacent bold grapheme: {combining:?}"
        );
        assert!(
            !combining.iter().any(|(text, _)| *text == "\u{0301}"),
            "combining mark must not split into its own span: {combining:?}"
        );

        let zwj_after = label_spans(&lines[3]);
        assert!(
            zwj_after.contains(&("b", bold)),
            "index after ZWJ emoji must not drift: {zwj_after:?}"
        );
        assert!(
            zwj_after
                .iter()
                .any(|(text, style)| text.ends_with("a👨‍👩‍👧‍👦") && *style == plain),
            "ZWJ emoji must stay intact in one unstyled span: {zwj_after:?}"
        );

        let zwj_hit = label_spans(&lines[4]);
        assert!(
            zwj_hit.contains(&("👨‍👩‍👧‍👦", bold)),
            "matched ZWJ emoji must highlight as one whole cluster: {zwj_hit:?}"
        );

        let merged = label_spans(&lines[5]);
        assert!(
            merged.contains(&("foo", bold)),
            "consecutive matched graphemes should merge into one span: {merged:?}"
        );
        assert!(
            merged
                .iter()
                .any(|(text, style)| text.starts_with("bar") && *style == plain),
            "consecutive unmatched graphemes should merge into one span: {merged:?}"
        );
    }

    #[test]
    fn truncated_label_does_not_bold_ellipsis_from_cut_indices() {
        let theme = Theme::fixture(ColorLevel::TrueColor, false);
        let bold = Style::default().add_modifier(Modifier::BOLD);
        let rows = vec![
            Row {
                label: "top".into(),
                description: String::new(),
                source: String::new(),
                indices: vec![],
            },
            Row {
                label: "abcdefghijkl".into(),
                description: String::new(),
                source: String::new(),
                indices: vec![0, 7],
            },
        ];
        let lines = popup(vec![Span::raw("Files")], &rows, 0, "", 16, 5, &theme);
        let spans = label_spans(&lines[2]);
        assert!(
            spans.iter().any(|(text, _)| text.contains('…')),
            "expected truncated label with ellipsis: {spans:?}"
        );
        assert!(
            !spans
                .iter()
                .any(|(text, style)| text.contains('…') && *style == bold),
            "ellipsis must not inherit bold from cut index 7: {spans:?}"
        );
    }
}
