mod support;

use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tiechui_tui::cells::Cell;
use tiechui_tui::palette::ColorLevel;
use tiechui_tui::theme::Theme;
use tiechui_tui::tools::{self, Tool, View};

use support::dump;

const MARKDOWN: &str = "# Title\n\nSome **bold**, *italic*, `code` and [a link](https://example.com).\nA second source line.\n\n## Section\n\n### Detail\n\n- one\n- two with a longer item that wraps past the narrow width\n  - nested\n\n1. first\n2. second\n\n> quoted text\n\n```rust\nfn main() {}\n```\n\n| Name | Value |\n| --- | --- |\n| 中文 | 42 |\n\n---\n\nDone.";

fn tool(name: &str, arguments: Value, output: Option<(&str, bool)>) -> Tool {
    let mut tool = Tool::new(format!("{name}-id"), name.into(), arguments);
    if let Some((text, error)) = output {
        tool.output = Some(json!({"content": [{"kind": "text", "text": text}], "is_error": error}));
        tool.error = error;
        tool.duration = Some(Duration::from_millis(1500));
    }
    tool
}

#[test]
fn call_tool_matches_direct_cards_in_every_view_and_search_summarizes_names() {
    let theme = Theme::fixture(ColorLevel::TrueColor, false);
    let now = Instant::now();
    for direct in [
        tool(
            "mcp__fixture__echo",
            json!({"value":"hello"}),
            Some(("hello", false)),
        ),
        tool(
            "mcp__fixture__echo",
            json!({"value":"hello"}),
            Some(("denied", true)),
        ),
        tool("mcp__fixture__echo", json!({}), None),
        tool(
            "read",
            json!({"path":"src/lib.rs"}),
            Some(("contents", false)),
        ),
        edit(),
    ] {
        let wrapped = Tool {
            name: "call_tool".into(),
            arguments: json!({"name":direct.name, "arguments":direct.arguments}),
            ..direct.clone()
        };
        for width in [40, 80] {
            for view in [
                View::History,
                View::Transcript,
                View::Live {
                    phase: Duration::ZERO,
                    now,
                },
            ] {
                assert_eq!(
                    tools::render(std::slice::from_ref(&wrapped), width, &theme, view),
                    tools::render(std::slice::from_ref(&direct), width, &theme, view)
                );
            }
        }
    }
    let mut search = tool(
        "tool_search",
        json!({"query":"echo"}),
        Some(("full definition", false)),
    );
    search.output.as_mut().unwrap()["details"] = json!({"found":["mcp__fixture__echo"]});
    let lines = tools::render(&[search], 80, &theme, View::History);
    let text = lines
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(text.contains("Called tool_search"));
    assert!(text.contains("Found 1 tools: mcp__fixture__echo"));
    assert!(!text.contains("full definition"));
}

fn edit() -> Tool {
    let mut tool = Tool::new(
        "edit-id".into(),
        "edit".into(),
        json!({"path": "src/main.rs"}),
    );
    tool.output = Some(json!({
        "content": [{"kind": "text", "text": "Successfully replaced 1 block(s) in src/main.rs."}],
        "details": {
            "diff": "  1 fn main() {\n- 2     println!(\"old\");\n+ 2     println!(\"new\");\n  3 }"
        }
    }));
    tool.duration = Some(Duration::from_millis(1500));
    tool
}

fn cells() -> Vec<Cell> {
    vec![
        Cell::User("fix the bug\nsecond line 中文".into()),
        Cell::Thinking("**Inspecting the parser**\n\nThe tokenizer drops `\\r`.".into()),
        Cell::Tools(vec![
            tool("read", json!({"path": "src/lib.rs"}), Some(("x", false))),
            tool("read", json!({"path": "src/app.rs"}), Some(("x", false))),
            tool(
                "grep",
                json!({"pattern": "fn main", "path": "src"}),
                Some(("x", false)),
            ),
            tool("ls", json!({"path": "."}), Some(("x", false))),
        ]),
        Cell::Tools(vec![tool(
            "bash",
            json!({"command": "cargo test\n--quiet"}),
            Some(("line 1\n\nline 2\nline 3\nline 4\nline 5", false)),
        )]),
        Cell::Tools(vec![tool(
            "bash",
            json!({"command": "false"}),
            Some(("Command exited with code 1", true)),
        )]),
        Cell::Tools(vec![tool(
            "read",
            json!({"path": "missing.rs"}),
            Some(("ENOENT: no such file", true)),
        )]),
        Cell::Tools(vec![edit()]),
        Cell::Tools(vec![tool(
            "exa__web_search",
            json!({"query": "rust"}),
            Some(("", false)),
        )]),
        Cell::Separator,
        Cell::Assistant(MARKDOWN.into()),
        Cell::Worked(Duration::from_secs(125)),
        Cell::Error("provider returned 500".into()),
        Cell::Interrupted,
    ]
}

fn render(theme: &Theme, width: usize) -> String {
    cells()
        .iter()
        .map(|cell| dump(&cell.lines(width, theme)))
        .collect::<Vec<_>>()
        .join("\n\n")
}

#[test]
fn cells_dark_truecolor() {
    insta::assert_snapshot!(render(&Theme::fixture(ColorLevel::TrueColor, false), 80));
}

#[test]
fn cells_light_truecolor() {
    insta::assert_snapshot!(render(&Theme::fixture(ColorLevel::TrueColor, true), 80));
}

#[test]
fn cells_ansi256() {
    insta::assert_snapshot!(render(&Theme::fixture(ColorLevel::Ansi256, false), 80));
}

#[test]
fn cells_ansi16_without_palette() {
    insta::assert_snapshot!(render(&Theme::fixture(ColorLevel::Ansi16, false), 80));
}

#[test]
fn cells_narrow() {
    insta::assert_snapshot!(render(&Theme::fixture(ColorLevel::TrueColor, false), 40));
}

fn running() -> Vec<Tool> {
    let mut bash = tool("bash", json!({"command": "sleep 5"}), None);
    bash.started = Some(Instant::now());
    let mut partial = tool("bash", json!({"command": "cargo build"}), None);
    partial.started = Some(Instant::now());
    partial.partial =
        Some(json!({"content": [{"kind": "text", "text": "Compiling a\nCompiling b"}]}));
    vec![
        tool("read", json!({"path": "a.rs"}), Some(("x", false))),
        tool("read", json!({"path": "b.rs"}), None),
        bash,
        partial,
        tool("exa__fetch", json!({}), None),
    ]
}

fn states(theme: &Theme, width: usize) -> String {
    let tools = running();
    let live = View::Live {
        phase: Duration::ZERO,
        now: Instant::now(),
    };
    let mut out = vec!["== running".to_owned()];
    for group in tools::groups(&tools) {
        out.push(dump(&tools::render(&tools[group], width, theme, live)));
    }
    out.push("== expanded".into());
    for cell in [
        Cell::Tools(vec![tool(
            "bash",
            json!({"command": "cargo test\n--quiet"}),
            Some(("line 1\n\nline 2\nline 3\nline 4\nline 5", false)),
        )]),
        Cell::Tools(vec![edit()]),
        Cell::Thinking("**Inspecting the parser**\n\nThe tokenizer drops `\\r`.".into()),
    ] {
        out.push(dump(&cell.render(width, theme, View::Transcript, true)));
    }
    out.join("\n\n")
}

#[test]
fn tool_states_dark() {
    insta::assert_snapshot!(states(&Theme::fixture(ColorLevel::TrueColor, false), 80));
}

#[test]
fn tool_states_light() {
    insta::assert_snapshot!(states(&Theme::fixture(ColorLevel::TrueColor, true), 80));
}

fn history(name: &str, arguments: Value, output: Value, error: bool) -> Tool {
    tool(name, arguments, Some((&output.to_string(), error)))
}

fn maintenance(theme: &Theme, width: usize) -> String {
    let status = |state: &str, used: u64| json!({"ok": true, "budget": {"input_tokens_estimate": used, "model_window_tokens": 128000, "pressure": if used > 90000 { "high" } else { "normal" }}, "maintenance": {"state": state}, "candidates": [{}, {}, {}], "has_more": false});
    let ranges = json!({"ranges": [
        {"candidate_id": "c1", "summary": "Goal: stop the parser timing out on large CRLF inputs.", "title": "Parser investigation"},
        {"candidate_id": "c2", "summary": "Removed duplicated CRLF fixtures."}
    ]});
    let compacted = json!({"ok": true, "applied": true, "blocks": [
        {"candidate_id": "c1", "ref": "b4", "start_ref": "m00012", "end_ref": "m00077"},
        {"candidate_id": "c2", "ref": "b5", "start_ref": "m00078", "end_ref": "m00090"}
    ], "effect": {"net_saved_tokens_estimate": 7900}, "maintenance": {"state": "cooldown"}});
    let refused = |code: &str, message: &str| json!({"ok": false, "error": {"code": code, "message": message}, "applied": false});
    let maintained = vec![
        history("context_status", json!({}), status("ready", 72000), false),
        history("compact_history", ranges.clone(), compacted, false),
    ];
    let mut read = tool("read_history", json!({"ref": "b4"}), None);
    read.started = Some(Instant::now());
    let groups = [
        ("== maintained", maintained.clone(), View::History),
        (
            "== deferred",
            vec![
                history(
                    "context_status",
                    json!({}),
                    status("cooldown", 96000),
                    false,
                ),
                history(
                    "compact_history",
                    ranges.clone(),
                    refused("MAINTENANCE_DEFERRED", "History was just maintained."),
                    true,
                ),
            ],
            View::History,
        ),
        (
            "== failed",
            vec![history(
                "compact_history",
                ranges,
                refused(
                    "CANDIDATE_CHANGED",
                    "1 of 2 candidates changed; nothing applied",
                ),
                true,
            )],
            View::History,
        ),
        (
            "== running",
            vec![
                history(
                    "search_history",
                    json!({"query": "parser timeout"}),
                    json!({"ok": true, "results": [{}, {}, {}], "has_more": false}),
                    false,
                ),
                read,
            ],
            View::Live {
                phase: Duration::ZERO,
                now: Instant::now(),
            },
        ),
        ("== maintained expanded", maintained, View::Transcript),
    ];
    let mut out = Vec::new();
    for (title, tools, view) in groups {
        assert_eq!(tools::groups(&tools).len(), 1);
        out.push(format!(
            "{title}\n{}",
            dump(&tools::render(&tools, width, theme, view))
        ));
    }
    for (title, degraded, view) in [
        ("== checkpoint", false, View::History),
        ("== checkpoint degraded", true, View::History),
        ("== checkpoint expanded", false, View::Transcript),
    ] {
        let cell = Cell::Compaction {
            summary: "## Goal\nContinue the implementation.".into(),
            tokens_before: 9500,
            degraded,
        };
        out.push(format!(
            "{title}\n{}",
            dump(&cell.render(width, theme, view, false))
        ));
    }
    let paused = Cell::Warning("Automatic compaction paused: still above the threshold.".into());
    out.push(format!("== paused\n{}", dump(&paused.lines(width, theme))));
    out.join("\n\n")
}

#[test]
fn context_maintenance_dark() {
    insta::assert_snapshot!(maintenance(
        &Theme::fixture(ColorLevel::TrueColor, false),
        80
    ));
}

#[test]
fn context_maintenance_ansi16_narrow() {
    insta::assert_snapshot!(maintenance(&Theme::fixture(ColorLevel::Ansi16, false), 40));
}

fn folds(theme: &Theme, width: usize) -> String {
    let cells = [
        (
            "== output",
            Cell::Tools(vec![tool(
                "bash",
                json!({"command": "cargo test"}),
                Some(("line 1\nline 2\nline 3\nline 4\nline 5", false)),
            )]),
        ),
        (
            "== explored",
            Cell::Tools(vec![
                tool(
                    "read",
                    json!({"path": "src/lib.rs"}),
                    Some(("pub mod app;", false)),
                ),
                tool(
                    "grep",
                    json!({"pattern": "fn main"}),
                    Some(("src/main.rs:1", false)),
                ),
            ]),
        ),
        (
            "== checkpoint",
            Cell::Compaction {
                summary: "## Goal\nContinue the implementation.".into(),
                tokens_before: 9500,
                degraded: false,
            },
        ),
        (
            "== thinking",
            Cell::ThinkingSummary("**Inspecting the parser**\n\nThe tokenizer drops `\\r`.".into()),
        ),
    ];
    let mut out = Vec::new();
    for (title, cell) in &cells {
        for unfolded in [false, true] {
            let (mut lines, control) = cell.folded(width, theme, unfolded, false);
            let control = control.expect(title);
            if !unfolded && *title == "== output" {
                lines[control] = tiechui_tui::cells::hovered(&lines[control], theme);
            }
            let state = if unfolded { " unfolded" } else { "" };
            out.push(format!("{title}{state}\n{}", dump(&lines)));
        }
    }
    out.join("\n\n")
}

#[test]
fn folds_dark() {
    insta::assert_snapshot!(folds(&Theme::fixture(ColorLevel::TrueColor, false), 80));
}

#[test]
fn folds_light() {
    insta::assert_snapshot!(folds(&Theme::fixture(ColorLevel::TrueColor, true), 80));
}

#[test]
fn info_cell_composes_carriage_return_and_erase_sequences() {
    let theme = Theme::fixture(ColorLevel::TrueColor, false);
    let cell = Cell::Info {
        title: "/check".into(),
        text: "Step 1\n\rProgress 10%\rProgress 100%\nDownloading 50%\r\x1b[2KDone".into(),
    };
    let rendered = dump(&cell.lines(80, &theme));
    assert!(rendered.contains("Progress 100%"), "{rendered}");
    assert!(!rendered.contains("Progress 10%"), "{rendered}");
    assert!(rendered.contains("Done"), "{rendered}");
    assert!(!rendered.contains("Downloading 50%"), "{rendered}");
}

#[test]
fn code_blocks_use_left_bar_and_optional_language_label_without_fences() {
    let theme = Theme::fixture(ColorLevel::TrueColor, false);
    let with_lang =
        tiechui_tui::markdown::render("```rust\nfn main() {\n\n    let x = 1;\n}\n```", 80, &theme);
    let text = |lines: &[ratatui_core::text::Line<'_>]| -> Vec<String> {
        lines.iter().map(ToString::to_string).collect()
    };
    let shown = |line: &ratatui_core::text::Line<'_>, index: usize| ratatui_core::style::Style {
        sub_modifier: ratatui_core::style::Modifier::empty(),
        ..line.spans[index].style
    };
    assert_eq!(
        text(&with_lang),
        ["▎ rust", "▎ fn main() {", "▎", "▎     let x = 1;", "▎ }"]
    );
    assert_eq!(shown(&with_lang[0], 0), theme.separator);
    assert_eq!(shown(&with_lang[0], 1), theme.dim);
    assert_eq!(shown(&with_lang[1], 0), theme.separator);

    let plain = tiechui_tui::markdown::render("```\nplain line\n```", 80, &theme);
    assert_eq!(text(&plain), ["▎ plain line"]);
    assert_eq!(shown(&plain[0], 0), theme.separator);

    let wrapped = tiechui_tui::markdown::render("```txt\nabcdefghijklmnop\n```", 10, &theme);
    assert_eq!(text(&wrapped), ["▎ txt", "▎ abcdefgh", "▎ ijklmnop"]);
    assert!(wrapped.iter().all(|line| shown(line, 0) == theme.separator));
}

#[test]
fn error_and_interrupted_banners_use_bold_cross_and_dim_secondary_text() {
    use ratatui_core::style::Modifier;

    let theme = Theme::fixture(ColorLevel::TrueColor, false);
    let interrupted = Cell::Interrupted.lines(100, &theme);
    assert_eq!(interrupted.len(), 1);
    assert_eq!(interrupted[0].spans[0].content, "× ");
    assert_eq!(
        interrupted[0].spans[0].style,
        theme.error.add_modifier(Modifier::BOLD)
    );
    assert_eq!(interrupted[0].spans[1].content, "Conversation interrupted");
    assert_eq!(interrupted[0].spans[1].style, theme.error);
    assert_eq!(
        interrupted[0].spans[2].content,
        " - tell the model what to do differently."
    );
    assert_eq!(interrupted[0].spans[2].style, theme.dim);

    let detailed =
        Cell::Error("Request failed: 500 Internal Server Error".into()).lines(100, &theme);
    assert_eq!(detailed[0].spans[0].content, "× ");
    assert_eq!(
        detailed[0].spans[0].style,
        theme.error.add_modifier(Modifier::BOLD)
    );
    assert_eq!(detailed[0].spans[1].content, "Request failed");
    assert_eq!(detailed[0].spans[1].style, theme.error);
    assert_eq!(detailed[0].spans[2].content, ": 500 Internal Server Error");
    assert_eq!(detailed[0].spans[2].style, theme.dim);

    let plain = Cell::Error("provider returned 500".into()).lines(100, &theme);
    assert_eq!(plain[0].spans[0].content, "× ");
    assert_eq!(plain[0].spans[1].content, "provider returned 500");
    assert_eq!(plain[0].spans[1].style, theme.error);

    let warning = Cell::Warning("Paused: threshold exceeded".into()).lines(100, &theme);
    assert_eq!(warning[0].spans[0].content, "▲ ");
    assert_eq!(warning[0].spans[0].style, theme.warning);
    assert_eq!(warning[0].spans[1].content, "Paused: threshold exceeded");
    assert_eq!(warning[0].spans[1].style, theme.warning);
}

#[test]
fn compaction_and_rewind_checkpoints_render_as_centered_dashed_rules() {
    let theme = Theme::fixture(ColorLevel::TrueColor, false);
    let compact = Cell::Compaction {
        summary: "## Goal\nContinue.".into(),
        tokens_before: 9500,
        degraded: false,
    };
    let history = compact.lines(80, &theme);
    assert_eq!(history.len(), 1);
    assert_eq!(
        history[0].to_string(),
        "┄┄┄┄┄┄┄┄┄ Compacted context · 9.5k tokens summarized · ctrl+o to view ┄┄┄┄┄┄┄┄┄┄"
    );
    assert!(history[0].spans.iter().all(|span| span.style == theme.dim));

    let (folded, control) = compact.folded(80, &theme, false, false);
    assert_eq!(control, Some(1));
    assert_eq!(
        folded[0].to_string(),
        "┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄ Compacted context · 9.5k tokens summarized ┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄"
    );
    assert_eq!(folded[1].to_string(), "    + Show summary");

    let degraded = Cell::Compaction {
        summary: "Partial".into(),
        tokens_before: 9500,
        degraded: true,
    }
    .lines(80, &theme);
    assert_eq!(
        degraded[0].to_string(),
        "┄┄┄┄ Compacted context · 9.5k tokens summarized · partial · ctrl+o to view ┄┄┄┄┄"
    );
    assert!(
        degraded[0]
            .spans
            .iter()
            .any(|span| span.content == "partial" && span.style == theme.warning)
    );
    assert_eq!(
        degraded[1].to_string(),
        "  └ Earlier messages did not fit the summary request."
    );

    for width in [1, 4, 12, 40] {
        let narrow = compact.lines(width, &theme);
        assert!(
            narrow
                .iter()
                .all(|line| tiechui_tui::wrap::line_width(line) <= width),
            "width {width}: {narrow:?}"
        );
    }

    let rewound = Cell::Info {
        title: "/rewind".into(),
        text: "Files: restored. Conversation: restored; prompt returned unsent.".into(),
    }
    .lines(80, &theme);
    assert_eq!(rewound.len(), 1);
    assert_eq!(
        rewound[0].to_string(),
        "┄┄┄┄┄┄┄ Files: restored. Conversation: restored; prompt returned unsent. ┄┄┄┄┄┄┄"
    );
    assert!(rewound[0].spans.iter().all(|span| span.style == theme.dim));

    let recovered = Cell::Info {
        title: "/rewind".into(),
        text: "Files recovered. Check the current conversation position.".into(),
    }
    .lines(80, &theme);
    assert_eq!(recovered.len(), 1);
    assert!(recovered[0].to_string().starts_with("┄┄┄"));
    assert!(recovered[0].to_string().ends_with("┄┄┄"));

    let empty = Cell::Info {
        title: "/rewind".into(),
        text: "No previous message or control operation to rewind.".into(),
    }
    .lines(80, &theme);
    assert_eq!(empty[0].to_string(), "• /rewind");
    assert_eq!(
        empty[1].to_string(),
        "  No previous message or control operation to rewind."
    );
}

#[test]
fn maintained_context_headers_use_bullet_without_diamonds() {
    let theme = Theme::fixture(ColorLevel::TrueColor, false);
    let ok = history(
        "context_status",
        json!({}),
        json!({"ok": true, "budget": {"input_tokens_estimate": 72000, "model_window_tokens": 128000, "pressure": "normal"}, "maintenance": {"state": "ready"}, "candidates": []}),
        false,
    );
    let failed = history(
        "compact_history",
        json!({"ranges": [{"candidate_id": "c1", "title": "Parser"}]}),
        json!({"ok": false, "error": {"code": "CANDIDATE_CHANGED", "message": "stale"}}),
        true,
    );
    let mut running = tool("read_history", json!({"ref": "b4"}), None);
    running.started = Some(Instant::now());
    let live = View::Live {
        phase: Duration::ZERO,
        now: Instant::now(),
    };
    let ok_header = tools::render(&[ok], 80, &theme, View::History)[0].to_string();
    let failed_header = tools::render(&[failed], 80, &theme, View::History)[0].to_string();
    let running_header = tools::render(&[running], 80, &theme, live)[0].to_string();
    assert_eq!(ok_header, "• Maintained context");
    assert_eq!(failed_header, "• Maintained context");
    assert_eq!(running_header, "• Maintaining context");
}

#[test]
fn background_notifications_use_status_glyphs_and_english_outcomes() {
    use tiechui_protocol::{NotificationItem, NotificationOutcome, NotificationSource};

    let theme = Theme::fixture(ColorLevel::TrueColor, false);
    let item = |source, task_id: &str, name: Option<&str>, outcome, timestamp| NotificationItem {
        source,
        task_id: task_id.into(),
        name: name.map(str::to_owned),
        outcome,
        summary: String::new(),
        detail: None,
        timestamp,
    };
    let cell = Cell::Notifications(vec![
        item(
            NotificationSource::Subagent,
            "ag3",
            None,
            NotificationOutcome::Completed,
            0,
        ),
        item(
            NotificationSource::Subagent,
            "ag4",
            Some("reviewer"),
            NotificationOutcome::Failed,
            0,
        ),
        item(
            NotificationSource::Shell,
            "sh1",
            Some("sh run.sh"),
            NotificationOutcome::Stopped,
            0,
        ),
    ]);
    let lines = cell.lines(80, &theme);
    assert_eq!(lines[0].to_string(), "✓ ag3 · completed");
    assert_eq!(lines[0].spans[0].style, theme.success);
    assert!(
        lines[0]
            .spans
            .iter()
            .any(|s| s.content.contains("completed") && s.style == theme.success)
    );

    assert_eq!(lines[1].to_string(), "× reviewer · failed");
    assert_eq!(lines[1].spans[0].style, theme.error);
    assert!(
        lines[1]
            .spans
            .iter()
            .any(|s| s.content.contains("failed") && s.style == theme.error)
    );

    assert_eq!(lines[2].to_string(), "− sh run.sh · stopped");
    assert_eq!(lines[2].spans[0].style, theme.dim);
    assert!(
        lines[2]
            .spans
            .iter()
            .any(|s| s.content.contains("stopped") && s.style == theme.dim)
    );
}

#[test]
fn session_origin_notification_renders_with_session_id() {
    use tiechui_protocol::{NotificationItem, NotificationOutcome, NotificationSource};

    let theme = Theme::fixture(ColorLevel::TrueColor, false);
    let make = |task_id: &str, name: Option<&str>, outcome| NotificationItem {
        source: NotificationSource::Session,
        task_id: task_id.into(),
        name: name.map(str::to_owned),
        outcome,
        summary: String::new(),
        detail: None,
        timestamp: 0,
    };
    let cell = Cell::Notifications(vec![
        make("sess-101", None, NotificationOutcome::Completed),
        make(
            "sess-102",
            Some("ignored title"),
            NotificationOutcome::Failed,
        ),
        make("sess-103", None, NotificationOutcome::Stopped),
    ]);
    let lines = cell.lines(80, &theme);
    assert_eq!(lines[0].to_string(), "✓ sess-101 · completed");
    assert_eq!(lines[0].spans[0].style, theme.success);
    assert_eq!(lines[1].to_string(), "× sess-102 · failed");
    assert_eq!(lines[1].spans[0].style, theme.error);
    assert_eq!(lines[2].to_string(), "− sess-103 · stopped");
    assert_eq!(lines[2].spans[0].style, theme.dim);
}

#[test]
fn backgrounded_bash_shows_dedicated_rows_instead_of_model_prose() {
    let theme = Theme::fixture(ColorLevel::TrueColor, false);
    let prose = "The user moved this command to the background as sh1; it is still running. You will be told when it finishes; read output with shell_output and stop it with shell_stop.";
    let mut live = tool(
        "bash",
        json!({"command": "sh run.sh"}),
        Some((prose, false)),
    );
    live.output.as_mut().unwrap()["structured_content"] = json!({
        "task_id": "sh1",
        "state": "running",
        "background": true,
        "command": "sh run.sh",
    });
    let resumed = tool(
        "bash",
        json!({"command": "sh run.sh"}),
        Some((prose, false)),
    );
    let text = |lines: &[ratatui_core::text::Line<'_>]| -> Vec<String> {
        lines.iter().map(ToString::to_string).collect()
    };

    for item in [&live, &resumed] {
        for view in [View::History, View::Transcript] {
            let rendered = text(&tools::render(std::slice::from_ref(item), 80, &theme, view));
            assert_eq!(
                rendered,
                [
                    "• Running in background sh run.sh · sh1",
                    "  └ output and stop in /shells",
                ]
            );
            assert!(
                rendered
                    .iter()
                    .all(|line| !line.contains("The user moved this command"))
            );
        }
        assert_eq!(
            Cell::Tools(vec![item.clone()])
                .folded(80, &theme, false, false)
                .1,
            None
        );
    }

    let long_cmd = tool(
        "bash",
        json!({"command": "cargo test --workspace --all-features --locked --verbose"}),
        Some((prose, false)),
    );
    let narrow = tools::render(&[long_cmd], 40, &theme, View::History);
    assert!(
        narrow
            .iter()
            .all(|l| tiechui_tui::wrap::line_width(l) <= 40)
    );
    assert!(narrow[0].to_string().ends_with(" · sh1"), "{}", narrow[0]);
    assert!(narrow[0].to_string().contains('…'), "{}", narrow[0]);

    let multi = tool(
        "bash",
        json!({"command": "sh run.sh\n--watch"}),
        Some((prose, false)),
    );
    assert_eq!(
        text(&tools::render(
            std::slice::from_ref(&multi),
            80,
            &theme,
            View::History
        )),
        [
            "• Running in background sh run.sh … · sh1",
            "  └ output and stop in /shells",
        ]
    );
    assert_eq!(
        text(&tools::render(
            std::slice::from_ref(&multi),
            80,
            &theme,
            View::Transcript
        )),
        [
            "• Running in background sh run.sh · sh1",
            "  --watch",
            "  └ output and stop in /shells",
        ]
    );
}
