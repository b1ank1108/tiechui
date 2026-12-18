#![allow(clippy::unwrap_used)]
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use serde_json::json;
use tiechui_protocol::*;
use tiechui_tui::{
    App, Options,
    palette::ColorLevel,
    shells::{Outcome, Panel, indicator},
    theme::Theme,
};

fn task(id: &str, mode: ShellMode, state: ShellState) -> ShellTask {
    ShellTask {
        id: id.into(),
        command: format!("run {id}\nsecond line"),
        cwd: "/project".into(),
        mode,
        state,
        user: false,
        started_at: 0,
        ended_at: Some(102_000),
        exit_code: (!state.active()).then_some(0),
    }
}

fn view(tasks: Vec<ShellTask>, open: bool) -> ShellsView {
    ShellsView {
        revision: 1,
        tasks,
        open,
        detail: None,
    }
}

fn text(lines: &[ratatui_core::text::Line<'_>]) -> String {
    lines
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n")
}

fn key(panel: &mut Panel, code: KeyCode) -> Outcome {
    panel.key(KeyEvent::new(code, KeyModifiers::NONE))
}

#[test]
fn indicator_counts_only_active_background_tasks() {
    use ShellMode::*;
    use ShellState::*;
    assert_eq!(indicator(&view(vec![], false)), None);
    let mut tasks = vec![
        task("sh1", Background, Running),
        task("sh2", Foreground, Running),
        task("sh3", Background, Completed),
    ];
    assert_eq!(indicator(&view(tasks.clone(), false)).unwrap(), "1 shell");
    tasks.push(task("sh4", Background, Stopping));
    tasks.push(task("sh5", Background, Starting));
    assert_eq!(indicator(&view(tasks, false)).unwrap(), "3 shells");
}

#[test]
fn panel_lists_active_first_and_sends_actions_for_the_selection() {
    use ShellMode::*;
    use ShellState::*;
    let theme = Theme::fixture(ColorLevel::TrueColor, false);
    let mut panel = Panel::new(view(
        vec![
            task("sh1", Background, Failed),
            task("sh2", Foreground, Running),
            task("sh3", Background, Running),
        ],
        true,
    ));
    let screen = text(&panel.render(80, 8, &theme));
    let rows: Vec<_> = screen.lines().collect();
    assert!(rows[0].starts_with("── Shells ") && rows[0].ends_with(" 2 running · 3 total ──"));
    assert!(
        rows[1].starts_with("  › ● run sh2")
            && rows[2].starts_with("    ● run sh3")
            && rows[3].starts_with("    ✗ run sh1"),
        "{screen}"
    );
    assert!(
        rows[1].ends_with("foreground  running  sh2 · 01:42"),
        "{screen}"
    );
    assert!(
        rows[2].ends_with("running  sh3 · 01:42") && !rows[2].contains("foreground"),
        "{screen}"
    );
    assert!(
        rows[3].ends_with("exit 0  sh1 · 01:42") && !rows[3].contains("foreground"),
        "{screen}"
    );
    assert!(!screen.contains("second line"));
    assert_eq!(panel.follow(), Some(json!({"detail":"sh2"})));
    assert_eq!(panel.follow(), None, "asked once");
    assert!(
        matches!(key(&mut panel, KeyCode::Char('b')), Outcome::Send(data) if data == json!({"background":"sh2"}))
    );
    assert!(
        matches!(key(&mut panel, KeyCode::Down), Outcome::Send(data) if data == json!({"detail":"sh3"})),
        "the selection's output is asked for"
    );
    assert!(
        matches!(key(&mut panel, KeyCode::Char('b')), Outcome::Open),
        "already background"
    );
    assert!(
        matches!(key(&mut panel, KeyCode::Char('x')), Outcome::Send(data) if data == json!({"stop":"sh3"}))
    );
    // Updates keep the selected task, not the selected row.
    panel.update(view(
        vec![
            task("sh0", Background, Running),
            task("sh3", Background, Running),
        ],
        false,
    ));
    assert!(
        matches!(key(&mut panel, KeyCode::Char('x')), Outcome::Send(data) if data == json!({"stop":"sh3"}))
    );
    let mut detail = view(vec![task("sh3", Background, Running)], false);
    detail.detail = Some(ShellDetail {
        id: "sh3".into(),
        output: "building\n\u{1b}[31mdone".into(),
        log_path: Some("/tmp/log".into()),
    });
    panel.update(detail);
    let screen = text(&panel.render(60, 12, &theme));
    for expected in [
        "  ┌ output · background · /project",
        "  │ building",
        "  │ done",
        "  └ log /tmp/log",
    ] {
        assert!(screen.contains(expected), "{expected}\n{screen}");
    }
    assert!(matches!(key(&mut panel, KeyCode::Enter), Outcome::Open));
    let screen = text(&panel.render(40, 14, &theme));
    for expected in [
        "── Shell sh3 ",
        "● running · ",
        "  $ run sh3",
        "    second line",
        "  /project · background",
        "  building",
        "  done",
        "  Log /tmp/log",
        "  x stop · pgup/pgdn scroll · esc back",
    ] {
        assert!(screen.contains(expected), "{expected}\n{screen}");
    }
    assert!(!screen.contains('\u{1b}'));
    assert!(matches!(key(&mut panel, KeyCode::Esc), Outcome::Open));
    assert!(text(&panel.render(40, 14, &theme)).starts_with("── Shells "));
    assert!(matches!(key(&mut panel, KeyCode::Esc), Outcome::Close));
    assert_eq!(
        panel.follow(),
        Some(json!({"detail":"sh3"})),
        "reopening asks again"
    );
}

#[test]
fn indicator_stays_while_ready_and_panel_controls_go_to_the_command() {
    let mut app = App::new(
        Theme::fixture(ColorLevel::TrueColor, false),
        60,
        Options::default(),
    );
    let event = |event| Event {
        submission_id: None,
        thread_id: ThreadId("main".into()),
        epoch: SessionEpoch(0),
        event,
    };
    app.event(event(EventKind::ThreadStarted {
        thread: Thread {
            id: ThreadId("main".into()),
            epoch: SessionEpoch(0),
            turns: vec![],
        },
        replay: false,
    }));
    let shells = |tasks, open| {
        event(EventKind::Extension {
            name: SHELLS_EVENT.into(),
            data: json!(view(tasks, open)),
        })
    };
    app.event(shells(
        vec![task("sh1", ShellMode::Background, ShellState::Running)],
        false,
    ));
    assert!(text(&app.live().0).contains("1 shell · /shells"));
    assert!(!app.context_open());
    app.event(shells(
        vec![task("sh1", ShellMode::Foreground, ShellState::Running)],
        true,
    ));
    assert!(!text(&app.live().0).contains("shell · /shells"));
    assert!(app.context_open());
    let ops: Vec<_> = app.take_submissions().into_iter().map(|s| s.op).collect();
    assert!(
        matches!(&ops[..], [Op::CommandInput { name, data }] if name == "shells" && data == &json!({"detail":"sh1"})),
        "opening asks for the selection's output: {ops:?}"
    );
    app.key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::NONE));
    let ops: Vec<_> = app.take_submissions().into_iter().map(|s| s.op).collect();
    assert!(
        matches!(&ops[..], [Op::CommandInput { name, data }] if name == "shells" && data == &json!({"background":"sh1"})),
        "{ops:?}"
    );
    app.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(!app.context_open());
    let ops: Vec<_> = app.take_submissions().into_iter().map(|s| s.op).collect();
    assert!(
        matches!(&ops[..], [Op::CommandInput { data, .. }] if data == &json!({"close":true})),
        "closing stops the output: {ops:?}"
    );
}

#[test]
fn output_box_reserves_log_footer_and_rows_fit_narrow_widths() {
    use ShellMode::*;
    use ShellState::*;
    let theme = Theme::fixture(ColorLevel::TrueColor, false);
    let mut fg = task("sh10", Foreground, Running);
    fg.command = "cargo test --workspace --all-features".into();
    let mut done = task("sh1", Background, Completed);
    done.command = "echo ok".into();
    done.ended_at = Some(5_000);
    let tasks = vec![done, fg];
    let mut panel = Panel::new(view(tasks.clone(), true));

    let loading = panel.render(80, 12, &theme);
    let loading_text = text(&loading);
    assert!(
        loading_text.contains("  ┌ output · foreground · /project")
            && loading_text.contains("  │ Loading…")
            && !loading_text.contains("└ log"),
        "{loading_text}"
    );
    assert!(
        loading[1]
            .spans
            .iter()
            .any(|s| s.content == "foreground" && s.style == theme.warning),
        "{:?}",
        loading[1]
    );
    assert_eq!(loading[1].width(), 80);
    assert_eq!(loading[2].width(), 80);
    assert!(
        loading[2].to_string().ends_with("exit 0      sh1 · 5s"),
        "{loading_text}"
    );

    assert_eq!(panel.follow(), Some(json!({"detail": "sh10"})));
    let mut with_tail = view(tasks, true);
    with_tail.detail = Some(ShellDetail {
        id: "sh10".into(),
        output: (1..=20)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n"),
        log_path: Some("/var/tmp/sh10.log".into()),
    });
    panel.update(with_tail);
    let rendered = panel.render(80, 12, &theme);
    let rendered_text = text(&rendered);
    assert!(
        rendered_text.contains("  ┌ output · foreground · /project")
            && rendered_text.contains("  │ line 20")
            && rendered_text.contains("  └ log /var/tmp/sh10.log")
            && !rendered_text.contains("  │ line 1\n"),
        "{rendered_text}"
    );
    assert_eq!(rendered.len(), 12);

    let narrow = panel.render(40, 12, &theme);
    for line in &narrow {
        assert!(
            tiechui_tui::wrap::line_width(line) <= 40,
            "exceeded 40 cols: {line}"
        );
    }
    let row1 = narrow[1].to_string();
    assert!(
        row1.starts_with("  › ● cargo") && row1.ends_with("sh10 · 01:42"),
        "{row1}"
    );
}
