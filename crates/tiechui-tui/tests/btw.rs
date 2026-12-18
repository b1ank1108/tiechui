mod support;
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use tiechui_protocol::*;
use tiechui_tui::{
    App, Options,
    btw::{Outcome, Panel},
    palette::ColorLevel,
    status::{Git, Phase, Snapshot, StatusLineConfig},
    theme::Theme,
    wrap,
};

fn view() -> BtwView {
    BtwView { id: "side-1".into(), model: ModelInfo { provider: "fixture".into(), id: "side-model".into(), context_window: 10000, reasoning: true, runtime_options: None, thinking_levels: vec![ThinkingLevel::Off, ThinkingLevel::High] }, thinking: ThinkingLevel::High,
        messages: vec![BtwMessage { user: true, text: "How does this stay separate?".into(), ..Default::default() }, BtwMessage { text: "The **side conversation** keeps its own history.\n\n- No tools\n- Share explicitly".into(), thinking: "**Isolation**\n\nPrivate reasoning".into(), complete: true, ..Default::default() }], busy: false, context: Some(TokenUsage { input: 100, output: 20, ..Default::default() }), total: TokenUsage { input: 100, output: 20, ..Default::default() }, notice: None }
}
fn plain(lines: &[ratatui_core::text::Line<'_>]) -> String {
    lines
        .iter()
        .map(|l| {
            l.spans
                .iter()
                .map(|s| s.content.as_ref())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}
fn render(
    panel: &mut Panel,
    width: usize,
    rows: usize,
    light: bool,
) -> Vec<ratatui_core::text::Line<'static>> {
    panel.render(
        width,
        rows,
        &Theme::fixture(ColorLevel::TrueColor, light),
        &Snapshot {
            cwd: std::path::Path::new("/project"),
            home: None,
            hostname: None,
            model: None,
            thinking: ThinkingLevel::Off,
            context: None,
            total: &TokenUsage::default(),
            compacted: false,
            phase: Phase::Ready,
            permission: Default::default(),
            thread: Some("MAIN"),
            git: &Git::default(),
        },
        &StatusLineConfig::default(),
        "needs input",
    )
}
fn key(panel: &mut Panel, code: KeyCode, modifiers: KeyModifiers) -> Outcome {
    panel.key(KeyEvent::new(code, modifiers), &StatusLineConfig::default())
}
#[test]
fn panel_snapshots_at_both_widths_and_palettes() {
    let mut snapshots = Vec::new();
    for light in [false, true] {
        for width in [40, 80] {
            let mut panel = Panel::new(view());
            panel.snapshot_time = "14:20".into();
            snapshots.push(format!(
                "{width} columns / {}\n{}",
                if light { "light" } else { "dark" },
                support::dump(&render(&mut panel, width, 24, light))
            ));
        }
    }
    insta::assert_snapshot!("side_panel", snapshots.join("\n\n"));
}
#[test]
fn modal_keys_draft_busy_and_close_are_isolated() {
    let mut panel = Panel::new(view());
    assert!(plain(&render(&mut panel, 80, 20, false)).contains("ctrl+s share"));
    assert!(plain(&render(&mut panel, 40, 20, false)).contains("ctrl+s share"));
    panel.paste("draft");
    panel.view.busy = false;
    assert!(matches!(
        key(&mut panel, KeyCode::Esc, KeyModifiers::NONE),
        Outcome::Open
    ));
    assert!(plain(&render(&mut panel, 80, 20, false)).contains("draft"));
    panel.view.busy = true;
    assert!(matches!(
        key(&mut panel, KeyCode::Enter, KeyModifiers::NONE),
        Outcome::Open
    ));
    assert!(plain(&render(&mut panel, 80, 20, false)).contains("draft"));
    assert!(matches!(
        key(&mut panel, KeyCode::Char('/'), KeyModifiers::CONTROL),
        Outcome::Switch
    ));
    key(&mut panel, KeyCode::Char('o'), KeyModifiers::CONTROL);
    let full = render(&mut panel, 40, 10, false);
    assert_eq!(full.len(), 10);
    assert!(plain(&full).contains("Side transcript") && plain(&full).contains("q close"));
    assert!(matches!(
        key(&mut panel, KeyCode::Char('/'), KeyModifiers::CONTROL),
        Outcome::Open
    ));
    key(&mut panel, KeyCode::Esc, KeyModifiers::NONE);
    assert!(matches!(
        key(&mut panel, KeyCode::Esc, KeyModifiers::NONE),
        Outcome::Action(BtwAction::Stop)
    ));
    key(&mut panel, KeyCode::Char('c'), KeyModifiers::CONTROL);
    panel.view.busy = false;
    assert!(matches!(
        key(&mut panel, KeyCode::Esc, KeyModifiers::NONE),
        Outcome::Switch
    ));
    assert!(matches!(
        panel.key(
            KeyEvent::new_with_kind(
                KeyCode::Char('d'),
                KeyModifiers::CONTROL,
                KeyEventKind::Repeat
            ),
            &StatusLineConfig::default()
        ),
        Outcome::Open
    ));
    panel.paste("/statusline");
    key(&mut panel, KeyCode::Enter, KeyModifiers::NONE);
    assert!(plain(&render(&mut panel, 80, 24, false)).contains("Configure Status Line"));
    key(&mut panel, KeyCode::Char('c'), KeyModifiers::CONTROL);
    assert!(matches!(
        key(&mut panel, KeyCode::Char('d'), KeyModifiers::CONTROL),
        Outcome::Action(BtwAction::Close)
    ));
}
#[test]
fn ctrl_enter_sends_when_idle_and_refuses_when_busy_preserving_draft() {
    let mut panel = Panel::new(view());
    assert!(matches!(
        key(&mut panel, KeyCode::Char('?'), KeyModifiers::NONE),
        Outcome::Open
    ));
    assert!(plain(&render(&mut panel, 80, 24, false)).contains("ctrl+enter"));
    key(&mut panel, KeyCode::Esc, KeyModifiers::NONE);

    panel.paste("first line");
    assert!(matches!(
        key(
            &mut panel,
            KeyCode::Enter,
            KeyModifiers::CONTROL | KeyModifiers::SHIFT
        ),
        Outcome::Open
    ));
    panel.paste("second line");
    match key(&mut panel, KeyCode::Enter, KeyModifiers::CONTROL) {
        Outcome::Action(BtwAction::Send { content }) => {
            assert_eq!(
                content,
                vec![InputContent::Text {
                    text: "first line\nsecond line".into()
                }]
            );
        }
        _ => panic!("expected BtwAction::Send on idle Ctrl+Enter"),
    }
    assert!(panel.view.busy);

    panel.paste("keep busy draft");
    assert!(matches!(
        key(&mut panel, KeyCode::Enter, KeyModifiers::CONTROL),
        Outcome::Open
    ));
    let busy_screen = plain(&render(&mut panel, 80, 24, false));
    assert!(busy_screen.contains("Side reply is still running."));
    assert!(busy_screen.contains("keep busy draft"));
}
#[test]
fn short_multiline_panel_keeps_cursor_and_footer_and_error_once() {
    let mut panel = Panel::new(view());
    panel.view.messages[1].text.clear();
    panel.view.messages[1].error = Some("ORIGINAL_FAILURE".into());
    assert_eq!(
        plain(&render(&mut panel, 80, 30, false))
            .matches("ORIGINAL_FAILURE")
            .count(),
        1
    );
    assert!(!plain(&render(&mut panel, 80, 30, false)).contains("No text response"));
    for i in 0..15 {
        if i > 0 {
            key(&mut panel, KeyCode::Enter, KeyModifiers::SHIFT);
        }
        panel.paste(&format!("LINE_{i:02}"));
    }
    for width in [20, 40, 80] {
        for rows in [8, 12] {
            let screen = render(&mut panel, width, rows, false);
            let text = plain(&screen);
            assert_eq!(screen.len(), rows);
            assert!(
                screen
                    .iter()
                    .all(|line| wrap::width(&plain(std::slice::from_ref(line))) <= width)
            );
            assert!(text.contains("LINE_14") && text.contains("Side"));
            assert!(panel.cursor.is_some_and(|(y, x)| y < rows && x < width));
        }
    }
}
fn event(kind: EventKind) -> Event {
    Event {
        submission_id: None,
        thread_id: ThreadId("main".into()),
        epoch: SessionEpoch(0),
        event: kind,
    }
}
#[test]
fn main_approval_waits_behind_panel_and_switch_preserves_draft() {
    let mut app = App::new(
        Theme::fixture(ColorLevel::TrueColor, false),
        80,
        Options::default(),
    );
    app.event(event(EventKind::ThreadStarted {
        thread: Thread {
            id: ThreadId("main".into()),
            epoch: SessionEpoch(0),
            turns: vec![],
        },
        replay: false,
    }));
    app.event(event(EventKind::Extension {
        name: BTW_EVENT.into(),
        data: serde_json::to_value(BtwEvent::Update {
            view: view(),
            open: true,
        })
        .unwrap(),
    }));
    app.paste("SIDE_DRAFT");
    app.event(event(EventKind::ApprovalRequested {
        turn_id: None,
        approval_id: ApprovalId("ask".into()),
        request: ApprovalRequest::Questions {
            questions: vec![Question {
                id: "q".into(),
                header: "Question".into(),
                question: "MAIN_QUESTION".into(),
                options: None,
                secret: false,
                fixed_options: false,
            }],
        },
    }));
    let screen = plain(&app.pager_frame(24).unwrap());
    assert!(screen.contains("SIDE_DRAFT") && screen.contains("main needs input"));
    assert!(!screen.contains("MAIN_QUESTION"));
    app.key(KeyEvent::new(KeyCode::Char('/'), KeyModifiers::CONTROL));
    assert!(app.pager_frame(24).is_none());
    assert!(plain(&app.live().0).contains("MAIN_QUESTION"));
    app.key(KeyEvent::new(KeyCode::Char('7'), KeyModifiers::CONTROL));
    assert!(app.pager_frame(24).is_none());
    app.event(event(EventKind::ApprovalResolved {
        approval_id: ApprovalId("ask".into()),
    }));
    app.key(KeyEvent::new(KeyCode::Char('/'), KeyModifiers::CONTROL));
    assert!(plain(&app.pager_frame(24).unwrap()).contains("SIDE_DRAFT"));
    app.key(KeyEvent::new(KeyCode::Char('/'), KeyModifiers::CONTROL));
    assert!(app.pager_frame(24).is_none());
    for code in [
        KeyCode::Char('7'),
        KeyCode::Char('_'),
        KeyCode::Char('\x1f'),
    ] {
        app.key(KeyEvent::new(code, KeyModifiers::CONTROL));
        assert!(plain(&app.pager_frame(24).unwrap()).contains("SIDE_DRAFT"));
        app.key(KeyEvent::new(code, KeyModifiers::CONTROL));
        let frame = plain(&app.pager_frame(24).unwrap());
        assert!(
            !frame.contains("SIDE_DRAFT"),
            "legacy {code:?} with non-empty draft must undo inside side panel"
        );
        app.key(KeyEvent::new(code, KeyModifiers::CONTROL));
        assert!(app.pager_frame(24).is_none());
        app.key(KeyEvent::new(KeyCode::Char('/'), KeyModifiers::CONTROL));
        app.paste("SIDE_DRAFT");
        app.key(KeyEvent::new(KeyCode::Char('/'), KeyModifiers::CONTROL));
    }
    app.key(KeyEvent::new(KeyCode::Char('/'), KeyModifiers::CONTROL));
    app.event(event(EventKind::ApprovalRequested {
        turn_id: None,
        approval_id: ApprovalId("permission".into()),
        request: ApprovalRequest::Permission {
            actor: None,
            call_id: "call".into(),
            tool: "bash".into(),
            arguments: serde_json::json!({"command":"pwd"}),
            surface: "bash".into(),
            values: vec!["pwd".into()],
            matched_pattern: None,
            origin: "fixture".into(),
            session_patterns: vec![],
            preview: None,
            reason: None,
        },
    }));
    let screen = plain(&app.pager_frame(24).unwrap());
    assert!(screen.contains("SIDE_DRAFT") && screen.contains("main needs approval"));
    app.event(event(EventKind::ThreadStarted {
        thread: Thread {
            id: ThreadId("main".into()),
            epoch: SessionEpoch(1),
            turns: vec![],
        },
        replay: false,
    }));
    app.key(KeyEvent::new(KeyCode::Char('/'), KeyModifiers::CONTROL));
    assert!(app.pager_frame(24).is_none());
}
#[test]
fn thinking_control_row_flips_one_reply_and_ctrl_t_resets_all() {
    use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
    let mut panel = Panel::new(view());
    let control = |panel: &mut Panel, label: &str| {
        let screen = render(panel, 80, 24, false);
        let row = screen
            .iter()
            .position(|line| plain(std::slice::from_ref(line)) == label)
            .expect(label);
        (plain(&screen), u16::try_from(row).unwrap())
    };
    let mouse = |panel: &mut Panel, kind, column, row| {
        panel.mouse(MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        })
    };
    let (screen, row) = control(&mut panel, "    + Show thinking");
    assert!(!screen.contains("Private reasoning"));
    let theme = Theme::fixture(ColorLevel::TrueColor, false);
    for column in [1, 2, 3, 4, 18, 19, 20, 21] {
        mouse(&mut panel, MouseEventKind::Moved, column, row);
        let screen = render(&mut panel, 80, 24, false);
        let style = if (2..21).contains(&column) {
            theme
                .accent
                .add_modifier(ratatui_core::style::Modifier::BOLD)
        } else {
            theme.dim
        };
        assert_eq!(
            screen[usize::from(row)].spans[1].style,
            style,
            "column {column}"
        );
    }
    mouse(&mut panel, MouseEventKind::Down(MouseButton::Left), 21, row);
    assert!(
        !control(&mut panel, "    + Show thinking")
            .0
            .contains("Private reasoning")
    );
    mouse(&mut panel, MouseEventKind::Down(MouseButton::Left), 2, row);
    let (screen, row) = control(&mut panel, "    − Hide thinking");
    assert!(screen.contains("Private reasoning") && !screen.contains("Thought ·"));
    mouse(&mut panel, MouseEventKind::Down(MouseButton::Left), 20, row);
    control(&mut panel, "    + Show thinking");
    key(&mut panel, KeyCode::Char('t'), KeyModifiers::CONTROL);
    assert!(
        control(&mut panel, "    − Hide thinking")
            .0
            .contains("Private reasoning")
    );
    let narrow = render(&mut panel, 19, 40, false);
    let row = narrow
        .iter()
        .position(|line| plain(std::slice::from_ref(line)) == "    − Hide thinking")
        .unwrap();
    for column in [18, 19, 20] {
        mouse(
            &mut panel,
            MouseEventKind::Moved,
            column,
            u16::try_from(row).unwrap(),
        );
        let narrow = render(&mut panel, 19, 40, false);
        let style = if column < 19 {
            theme
                .accent
                .add_modifier(ratatui_core::style::Modifier::BOLD)
        } else {
            theme.dim
        };
        assert_eq!(narrow[row].spans[1].style, style, "narrow column {column}");
    }
}

fn ops(app: &mut App) -> Vec<Op> {
    app.take_submissions().into_iter().map(|s| s.op).collect()
}

fn app_with_side() -> App {
    let mut app = App::new(
        Theme::fixture(ColorLevel::TrueColor, false),
        80,
        Options::default(),
    );
    app.event(event(EventKind::ThreadStarted {
        thread: Thread {
            id: ThreadId("main".into()),
            epoch: SessionEpoch(0),
            turns: vec![],
        },
        replay: false,
    }));
    app.event(event(EventKind::Extension {
        name: BTW_EVENT.into(),
        data: serde_json::to_value(BtwEvent::Update {
            view: view(),
            open: true,
        })
        .expect("serialize btw update"),
    }));
    app
}

#[test]
fn side_panel_model_command_esc_and_legacy_undo_stay_isolated() {
    let mut app = app_with_side();
    let _ = ops(&mut app);

    app.paste("/model fixture/beta");
    app.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(
        ops(&mut app),
        vec![Op::RunCommand {
            name: "btw".into(),
            arguments: "model fixture/beta".into(),
        }]
    );
    assert!(app.pager_frame(24).is_some());

    app.paste("/model invalid");
    app.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(ops(&mut app).is_empty());
    let screen = plain(&app.pager_frame(24).unwrap());
    assert!(screen.contains("Usage: /model <provider>/<id>"));
    app.key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));

    app.paste("first ");
    for key in [
        KeyEvent::new(KeyCode::Char('-'), KeyModifiers::CONTROL),
        KeyEvent::new(KeyCode::Char('_'), KeyModifiers::CONTROL),
        KeyEvent::new(KeyCode::Char('7'), KeyModifiers::CONTROL),
        KeyEvent::new(KeyCode::Char('\x1f'), KeyModifiers::NONE),
    ] {
        app.paste("second");
        app.key(key);
        let screen = plain(&app.pager_frame(24).unwrap());
        assert!(
            screen.contains("first") && !screen.contains("second"),
            "{key:?}"
        );
    }
    app.key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
    app.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(app.pager_frame(24).is_none());

    app.paste("main1 ");
    for key in [
        KeyEvent::new(KeyCode::Char('_'), KeyModifiers::CONTROL),
        KeyEvent::new(KeyCode::Char('7'), KeyModifiers::CONTROL),
        KeyEvent::new(KeyCode::Char('\x1f'), KeyModifiers::CONTROL),
        KeyEvent::new(KeyCode::Char('\x1f'), KeyModifiers::NONE),
    ] {
        app.paste("main2");
        app.key(key);
        assert!(
            app.pager_frame(24).is_none(),
            "{key:?} switched out of main"
        );
        let live = plain(&app.live().0);
        assert!(live.contains("main1") && !live.contains("main2"), "{key:?}");
    }
    app.key(KeyEvent::new(
        KeyCode::Char('7'),
        KeyModifiers::CONTROL | KeyModifiers::ALT,
    ));
    assert!(app.pager_frame(24).is_none());
    assert!(plain(&app.live().0).contains("main1 main2"));

    app.key(KeyEvent::new(KeyCode::Char('/'), KeyModifiers::CONTROL));
    assert!(app.pager_frame(24).is_some());

    app.paste("/model");
    app.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(
        ops(&mut app),
        vec![Op::RunCommand {
            name: "btw".into(),
            arguments: "model".into(),
        }]
    );
    assert!(app.pager_frame(24).is_none());
}

#[test]
fn side_panel_model_command_rejected_while_busy() {
    let mut panel = Panel::new(view());
    panel.view.busy = true;
    panel.paste("/model fixture/beta");
    assert!(matches!(
        key(&mut panel, KeyCode::Enter, KeyModifiers::NONE),
        Outcome::Open
    ));
    let screen = plain(&render(&mut panel, 80, 24, false));
    assert!(screen.contains("Stop the side reply before changing its model."));
    assert!(screen.contains("/model fixture/beta"));
}

#[test]
fn side_panel_composer_mouse_selection_deletes_in_one_shot() {
    use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
    use std::time::Instant;

    let mut panel = Panel::new(view());
    panel.paste("alpha beta gamma");
    let lines = render(&mut panel, 80, 24, false);
    let rows = plain(&lines);
    let row = rows
        .lines()
        .position(|l| l.contains("alpha beta gamma"))
        .unwrap() as u16;
    let line = rows.lines().nth(usize::from(row)).unwrap();
    let start_col = tiechui_tui::wrap::width(&line[..line.find("beta").unwrap()]) as u16;
    let end_col = start_col + 4;
    let now = Instant::now();

    assert!(panel.handle_composer_mouse(
        MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: start_col,
            row,
            modifiers: KeyModifiers::NONE,
        },
        now,
        true,
    ));
    assert!(panel.handle_composer_mouse(
        MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            column: end_col,
            row,
            modifiers: KeyModifiers::NONE,
        },
        now,
        true,
    ));
    assert!(panel.handle_composer_mouse(
        MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            column: end_col,
            row,
            modifiers: KeyModifiers::NONE,
        },
        now,
        true,
    ));
    assert_eq!(panel.take_copy().as_deref(), Some("beta"));
    key(&mut panel, KeyCode::Backspace, KeyModifiers::NONE);
    let after = plain(&render(&mut panel, 80, 24, false));
    assert!(after.contains("alpha  gamma"), "{after}");
}

#[test]
fn side_panel_top_title_rule_shows_snapshot_time_meta() {
    let mut panel = Panel::new(view());
    assert_eq!(panel.snapshot_time.len(), 5);
    assert_eq!(panel.snapshot_time.as_bytes()[2], b':');
    panel.snapshot_time = "14:20".into();
    panel.update(view());
    assert_eq!(panel.snapshot_time, "14:20");

    let screen = render(&mut panel, 80, 24, false);
    let top = plain(std::slice::from_ref(&screen[0]));
    assert!(
        top.starts_with("── Side ──") && top.ends_with(" snapshot 14:20 ──"),
        "expected top Side title rule with snapshot time meta, got: {top:?}"
    );
    assert_eq!(wrap::width(&top), 80);
    assert_eq!(
        screen
            .iter()
            .filter(|line| plain(std::slice::from_ref(line)).contains("── Side ──"))
            .count(),
        1,
        "Side title should appear only in the top header rule"
    );

    let narrow = render(&mut panel, 20, 24, false);
    let narrow_top = plain(std::slice::from_ref(&narrow[0]));
    assert!(
        narrow_top.starts_with("── Side ──") && narrow_top.ends_with(" 14:20 ──"),
        "expected compact time meta at narrow width, got: {narrow_top:?}"
    );
    assert_eq!(wrap::width(&narrow_top), 20);
}

#[test]
fn side_user_prompts_use_main_transcript_user_background() {
    for light in [false, true] {
        let theme = Theme::fixture(ColorLevel::TrueColor, light);
        let bg = theme
            .user()
            .bg
            .expect("truecolor theme has user background");
        let mut panel = Panel::new(view());
        let screen = render(&mut panel, 80, 24, light);
        let prompt_row = screen
            .iter()
            .position(|line| {
                plain(std::slice::from_ref(line)).contains("How does this stay separate?")
            })
            .expect("user prompt row");
        for row in [prompt_row - 1, prompt_row, prompt_row + 1] {
            assert_eq!(wrap::line_width(&screen[row]), 80);
            assert!(
                screen[row]
                    .spans
                    .iter()
                    .all(|span| span.style.bg == Some(bg)),
                "row {row} (light={light}) should use main user background {bg:?}, got: {:?}",
                screen[row]
            );
        }
    }
}

#[test]
fn main_conversation_status_merges_into_right_of_status_line() {
    let theme = Theme::fixture(ColorLevel::TrueColor, false);
    let render_case = |phase: Phase, main_status: &str, width: usize| {
        let mut panel = Panel::new(view());
        panel.snapshot_time = "14:20".into();
        panel.render(
            width,
            24,
            &theme,
            &Snapshot {
                cwd: std::path::Path::new("/project"),
                home: None,
                hostname: None,
                model: None,
                thinking: ThinkingLevel::Off,
                context: None,
                total: &TokenUsage::default(),
                compacted: false,
                phase,
                permission: Default::default(),
                thread: Some("MAIN"),
                git: &Git::default(),
            },
            &StatusLineConfig::default(),
            main_status,
        )
    };

    for (phase, status, expected, style) in [
        (Phase::Ready, "done", "main done", theme.dim),
        (Phase::Thinking, "", "main working", theme.accent2),
        (
            Phase::Ready,
            "needs input",
            "main needs input",
            theme.warning,
        ),
    ] {
        let screen = render_case(phase, status, 80);
        let status_row = &screen[screen.len() - 2];
        let hints_row = &screen[screen.len() - 1];
        let status_text = plain(std::slice::from_ref(status_row));
        let hints_text = plain(std::slice::from_ref(hints_row));
        assert!(
            status_text.contains("side-model (high)")
                && status_text.ends_with(&format!("99% left / 10k · {expected}")),
            "expected {expected:?} on right of status line, got: {status_text:?}"
        );
        assert!(
            status_row
                .spans
                .iter()
                .any(|span| span.content.contains(expected) && span.style == style),
            "expected {expected:?} with style {style:?}, got: {:?}",
            status_row.spans
        );
        assert_eq!(hints_text, "  ctrl+/ switch · ctrl+s share · ctrl+c close");
    }

    let narrow = plain(&render_case(Phase::Ready, "needs input", 40));
    assert!(narrow.contains("side-model (high)"), "{narrow}");
    assert!(narrow.contains("main needs input"), "{narrow}");
    assert!(narrow.contains("ctrl+s share"), "{narrow}");
}

#[test]
fn shared_notice_renders_as_centered_checkpoint_rule() {
    let notice = "Shared with main conversation. It will be available on the next model request.";
    let theme = Theme::fixture(ColorLevel::TrueColor, false);
    let mut panel = Panel::new(view());
    panel.view.notice = Some(notice.into());

    let wide = render(&mut panel, 100, 24, false);
    let shared_line = wide
        .iter()
        .find(|line| plain(std::slice::from_ref(line)).contains(notice))
        .expect("shared notice line");
    let shared_text = plain(std::slice::from_ref(shared_line));
    assert_eq!(shared_text, format!("┄┄┄┄┄┄┄┄┄┄ {notice} ┄┄┄┄┄┄┄┄┄┄"));
    assert!(
        shared_line.spans.iter().all(|span| span.style == theme.dim),
        "shared checkpoint rule should be dim, got: {:?}",
        shared_line.spans
    );

    let medium = render(&mut panel, 80, 24, false);
    let first_shared = medium
        .iter()
        .map(|line| plain(std::slice::from_ref(line)))
        .find(|line| line.contains("Shared with main conversation."))
        .expect("wrapped shared notice line");
    assert!(
        first_shared.starts_with("┄") && first_shared.ends_with("┄"),
        "expected wrapped shared checkpoint rule, got: {first_shared:?}"
    );
    assert!(wrap::width(&first_shared) <= 80);

    panel.view.notice = Some("No completed side answer to share.".into());
    let plain_notice = plain(&render(&mut panel, 100, 24, false));
    assert!(plain_notice.contains("  No completed side answer to share."));
    assert!(!plain_notice.contains('┄'));
}
