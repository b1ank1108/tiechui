#![allow(clippy::unwrap_used)]
mod support;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use serde_json::json;
use tiechui_protocol::*;
use tiechui_tui::{
    palette::ColorLevel,
    subagents::{Outcome, Panel},
    theme::Theme,
    tools::{Tool, View},
};

fn records() -> Vec<AgentDispatch> {
    vec![AgentDispatch {
        id: "dispatch".into(),
        session_id: "main".into(),
        mode: "parallel".into(),
        background: false,
        started_at: 0,
        tasks: vec![
            AgentTask {
                id: String::new(),
                name: None,
                runtime: None,
                background: false,
                fork: false,
                started_at: 0,
                agent: "default".into(),
                task: "Update the parser 👩‍💻 中文".into(),
                state: AgentState::Completed,
                output: "Updated parser.rs.\nTests pass.".into(),
                thinking: "Check boundaries before editing.".into(),
                diagnostic: None,
                output_path: None,
                thinking_path: None,
                usage: TokenUsage {
                    input: 120,
                    output: 30,
                    ..Default::default()
                },
                turns: 2,
                model: "alpha/fast".into(),
            },
            AgentTask {
                id: String::new(),
                name: None,
                runtime: None,
                background: false,
                fork: false,
                started_at: 0,
                agent: "reviewer".into(),
                task: "Review parser changes".into(),
                state: AgentState::Cancelled,
                output: "Finished reviewing the first file.".into(),
                thinking: String::new(),
                diagnostic: None,
                output_path: None,
                thinking_path: None,
                usage: TokenUsage::default(),
                turns: 0,
                model: "beta/judge".into(),
            },
        ],
    }]
}
fn key(panel: &mut Panel, code: KeyCode, modifiers: KeyModifiers) -> Outcome {
    panel.key(KeyEvent::new(code, modifiers))
}

#[test]
fn main_previews_fit_available_columns_without_splitting_graphemes() {
    let theme = Theme::fixture(ColorLevel::TrueColor, false);
    for width in [40, 100] {
        for grapheme in ["e\u{301}", "👩‍💻", "中"] {
            let columns = tiechui_tui::wrap::width(grapheme);
            let source = grapheme.repeat(width + 1);
            let mut record = records().remove(0);
            record.tasks.truncate(1);
            record.tasks[0].task = source.clone();
            record.tasks[0].output = source;
            let mut tool = Tool::new("dispatch".into(), "subagent".into(), json!({}));
            tool.output = Some(json!({"details": record}));
            let agent = tiechui_tui::wrap::width(&record.tasks[0].agent);
            let lines = tiechui_tui::tools::render(&[tool], width, &theme, View::History);
            assert_eq!(lines.len(), 3);
            let fit = |columns_left: usize| format!("{}…", grapheme.repeat(columns_left / columns));
            assert!(lines[1].to_string().ends_with(&fit(width - agent - 9)));
            assert_eq!(lines[2].to_string(), format!("      {}", fit(width - 7)));
            assert!(lines.iter().all(|line| line.width() <= width));
        }
    }
}
#[test]
fn main_and_viewer_at_both_widths_and_palettes() {
    let mut snapshots = vec![];
    for light in [false, true] {
        for width in [40, 80] {
            let theme = Theme::fixture(ColorLevel::TrueColor, light);
            let mut tool = Tool::new("dispatch".into(), "subagent".into(), json!({}));
            tool.partial = Some(json!({"details":records()[0]}));
            snapshots.push(format!(
                "{width} / light={light} / waiting\n{}",
                support::dump(&tiechui_tui::tools::render(
                    &[tool.clone()],
                    width,
                    &theme,
                    View::History
                ))
            ));
            tool.output = tool.partial.take();
            snapshots.push(format!(
                "{width} / light={light} / finished\n{}",
                support::dump(&tiechui_tui::tools::render(
                    &[tool],
                    width,
                    &theme,
                    View::Transcript
                ))
            ));
            let mut panel = Panel::new(records());
            key(&mut panel, KeyCode::Right, KeyModifiers::NONE);
            snapshots.push(format!(
                "{width} / light={light} / viewer\n{}",
                support::dump(&panel.render(width, 14, &theme, &[], true))
            ));
            key(&mut panel, KeyCode::Enter, KeyModifiers::NONE);
            key(&mut panel, KeyCode::Char('t'), KeyModifiers::CONTROL);
            snapshots.push(format!(
                "{width} / light={light} / output\n{}",
                support::dump(&panel.render(width, 14, &theme, &[], false))
            ));
        }
    }
    insta::assert_snapshot!("subagents", snapshots.join("\n\n"));
}
#[test]
fn viewer_search_by_model_group_thinking_cancel_and_navigation() {
    let mut active = records();
    active[0].tasks[0].state = AgentState::Running;
    let mut panel = Panel::new(active);
    key(&mut panel, KeyCode::Right, KeyModifiers::NONE);
    assert!(
        matches!(key(&mut panel, KeyCode::Char('x'), KeyModifiers::CONTROL), Outcome::Send(data) if data == json!({"stop": "dispatch"}))
    );
    let mut panel = Panel::new(records());
    key(&mut panel, KeyCode::Right, KeyModifiers::NONE);
    assert!(matches!(
        key(&mut panel, KeyCode::Char('x'), KeyModifiers::CONTROL),
        Outcome::Open
    ));
    key(&mut panel, KeyCode::Char('f'), KeyModifiers::CONTROL);
    for c in "beta/judge".chars() {
        key(&mut panel, KeyCode::Char(c), KeyModifiers::NONE);
    }
    key(&mut panel, KeyCode::Enter, KeyModifiers::NONE);
    key(&mut panel, KeyCode::Right, KeyModifiers::NONE);
    let theme = Theme::fixture(ColorLevel::TrueColor, false);
    let screen = support::dump(&panel.render(80, 14, &theme, &[], true));
    assert!(
        screen.contains("reviewer")
            && screen.contains("beta/judge")
            && !screen.contains("alpha/fast"),
        "{screen}"
    );
    key(&mut panel, KeyCode::Enter, KeyModifiers::NONE);
    let screen = support::dump(&panel.render(80, 14, &theme, &[], true));
    assert!(
        screen.contains("beta/judge") && screen.contains("Finished reviewing"),
        "{screen}"
    );
    key(&mut panel, KeyCode::Esc, KeyModifiers::NONE);
    key(&mut panel, KeyCode::Char('s'), KeyModifiers::CONTROL);
    assert!(matches!(
        key(&mut panel, KeyCode::Enter, KeyModifiers::NONE),
        Outcome::Close
    ));
}

#[test]
fn indicator_counts_active_background_agents_and_updates_status_bar() {
    use tiechui_tui::{App, Options, subagents::indicator};
    let task = |id: &str, background: bool, state: AgentState| AgentTask {
        id: id.into(),
        name: None,
        runtime: None,
        background,
        fork: false,
        started_at: 0,
        agent: "default".into(),
        task: format!("task {id}"),
        state,
        output: String::new(),
        thinking: String::new(),
        diagnostic: None,
        output_path: None,
        thinking_path: None,
        usage: TokenUsage::default(),
        turns: 0,
        model: "alpha/fast".into(),
    };
    let view = |tasks: Vec<AgentTask>| SubagentsView {
        records: vec![AgentDispatch {
            id: "d1".into(),
            session_id: "main".into(),
            mode: "parallel".into(),
            background: true,
            started_at: 0,
            tasks,
        }],
        open: false,
        pending_notifications: 0,
    };
    assert_eq!(indicator(&view(vec![])), None);
    let one = view(vec![
        task("ag1", true, AgentState::Running),
        task("ag2", false, AgentState::Running),
        task("ag3", true, AgentState::Completed),
    ]);
    assert_eq!(indicator(&one).as_deref(), Some("1 agent"));
    let two = view(vec![
        task("ag1", true, AgentState::Running),
        task("ag2", true, AgentState::Waiting),
    ]);
    assert_eq!(indicator(&two).as_deref(), Some("2 agents"));

    let mut app = App::new(
        Theme::fixture(ColorLevel::TrueColor, false),
        80,
        Options::default(),
    );
    let ev = |event| Event {
        submission_id: None,
        thread_id: ThreadId("main".into()),
        epoch: SessionEpoch(0),
        event,
    };
    app.event(ev(EventKind::ThreadStarted {
        thread: Thread {
            id: ThreadId("main".into()),
            epoch: SessionEpoch(0),
            turns: vec![],
        },
        replay: false,
    }));
    app.event(ev(EventKind::Extension {
        name: SUBAGENTS_EVENT.into(),
        data: json!(one),
    }));
    app.paste("draft");
    assert_eq!(
        app.take_submissions()
            .into_iter()
            .map(|s| s.op)
            .collect::<Vec<_>>(),
        [Op::InputState { blocked: true }]
    );
    app.key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
    assert_eq!(
        app.take_submissions()
            .into_iter()
            .map(|s| s.op)
            .collect::<Vec<_>>(),
        [Op::InputState { blocked: false }]
    );
    let live_text = app
        .live()
        .0
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(live_text.contains("1 agent · /subagents"), "{live_text}");
    app.event(ev(EventKind::Extension {
        name: SHELLS_EVENT.into(),
        data: json!(ShellsView {
            revision: 1,
            tasks: vec![ShellTask {
                id: "sh1".into(),
                command: "sleep 10".into(),
                cwd: "/project".into(),
                mode: ShellMode::Background,
                state: ShellState::Running,
                user: false,
                started_at: 0,
                ended_at: None,
                exit_code: None,
            }],
            open: false,
            detail: None,
        }),
    }));
    let both = app
        .live()
        .0
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        both.contains("1 shell · /shells   1 agent · /subagents"),
        "{both}"
    );
    app.event(ev(EventKind::Extension {
        name: SHELLS_EVENT.into(),
        data: json!(ShellsView {
            revision: 2,
            tasks: vec![],
            open: false,
            detail: None,
        }),
    }));
    app.resize(18, 24);
    let narrow = app
        .live()
        .0
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        narrow.contains("1 agent") && !narrow.contains("/subagents"),
        "{narrow}"
    );
    app.resize(80, 24);
    app.event(ev(EventKind::Extension {
        name: SUBAGENTS_EVENT.into(),
        data: json!(two),
    }));
    let live_two = app
        .live()
        .0
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(live_two.contains("2 agents · /subagents"), "{live_two}");
    app.event(ev(EventKind::Extension {
        name: SUBAGENTS_EVENT.into(),
        data: json!(view(vec![task("ag1", true, AgentState::Completed)])),
    }));
    let settled = app
        .live()
        .0
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(!settled.contains("agent"), "{settled}");
}

#[test]
fn background_cells_two_second_hint_task_ids_and_subagent_tools_render() {
    use ratatui_core::style::Modifier;
    use std::time::{Duration, Instant};

    let theme = Theme::fixture(ColorLevel::TrueColor, false);
    let t0 = Instant::now();
    let mut dispatch = records().remove(0);
    dispatch.background = false;
    dispatch.tasks = vec![AgentTask {
        id: "ag1".into(),
        name: Some("worker".into()),
        runtime: None,
        background: false,
        fork: false,
        started_at: 0,
        agent: "default".into(),
        task: "Inspect workspace".into(),
        state: AgentState::Running,
        output: String::new(),
        thinking: String::new(),
        diagnostic: None,
        output_path: None,
        thinking_path: None,
        usage: TokenUsage::default(),
        turns: 0,
        model: "alpha/fast".into(),
    }];

    let mut live_tool = Tool::new("call-1".into(), "subagent".into(), json!({}));
    live_tool.started = Some(t0);
    live_tool.partial = Some(json!({"details": dispatch}));
    let early = tiechui_tui::tools::render(
        std::slice::from_ref(&live_tool),
        80,
        &theme,
        View::Live {
            phase: Duration::ZERO,
            now: t0 + Duration::from_millis(1999),
        },
    );
    let early_str = early[0].to_string();
    assert!(early_str.contains("Delegating"), "{early_str}");
    assert!(!early_str.contains("ctrl+b background"), "{early_str}");
    assert!(
        early[1].to_string().contains("ag1 (worker) · default"),
        "{}",
        early[1]
    );

    let after_2s = tiechui_tui::tools::render(
        std::slice::from_ref(&live_tool),
        80,
        &theme,
        View::Live {
            phase: Duration::ZERO,
            now: t0 + Duration::from_secs(2),
        },
    );
    let after_str = after_2s[0].to_string();
    assert!(
        after_str.contains("Delegating") && after_str.contains("ctrl+b background"),
        "{after_str}"
    );
    let history = tiechui_tui::tools::render(&[live_tool], 80, &theme, View::History);
    assert!(!history[0].to_string().contains("ctrl+b background"));

    dispatch.background = true;
    dispatch.tasks[0].background = true;
    dispatch.tasks[0].name = None;
    let mut bg_tool = Tool::new("call-1".into(), "subagent".into(), json!({}));
    bg_tool.output = Some(json!({"details": dispatch.clone()}));
    let bg_lines = tiechui_tui::tools::render(&[bg_tool], 80, &theme, View::History);
    assert!(
        bg_lines[0].to_string().contains("Delegated in background"),
        "{}",
        bg_lines[0]
    );
    assert_eq!(
        bg_lines[0].spans[0].style,
        theme.accent.add_modifier(Modifier::BOLD)
    );
    assert!(
        bg_lines[1].to_string().contains("ag1 · default"),
        "{}",
        bg_lines[1]
    );

    let mut send_resume = Tool::new(
        "send-1".into(),
        "subagent_send".into(),
        json!({"to": "ag1", "message": "continue"}),
    );
    send_resume.output = Some(json!({"details": dispatch}));
    let send_lines = tiechui_tui::tools::render(&[send_resume], 80, &theme, View::History);
    assert!(
        send_lines[0]
            .to_string()
            .contains("Delegated in background")
    );

    for (name, args, text) in [
        (
            "subagent_send",
            json!({"to": "ag1", "message": "hi"}),
            "Queued message for ag1.",
        ),
        ("subagent_stop", json!({"id": "ag1"}), "Stopped ag1."),
        ("subagent_list", json!({}), "ag1  background  running"),
        (
            "subagent_result",
            json!({"id": "ag1"}),
            "ag1 · Completed · result body",
        ),
    ] {
        let mut plain_tool = Tool::new(name.into(), name.into(), args);
        plain_tool.output =
            Some(json!({"content": [{"kind": "text", "text": text}], "is_error": false}));
        let rendered = tiechui_tui::tools::render(&[plain_tool], 80, &theme, View::History)
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(rendered.contains(&format!("Called {name}")), "{rendered}");
        assert!(rendered.contains(text), "{rendered}");
    }
}

#[test]
fn panel_supports_background_and_stop_shortcuts_and_routes_command_input() {
    use tiechui_tui::{App, Options};
    let theme = Theme::fixture(ColorLevel::TrueColor, false);
    let dispatches = vec![AgentDispatch {
        id: "d1".into(),
        session_id: "main".into(),
        mode: "parallel".into(),
        background: false,
        started_at: 0,
        tasks: vec![
            AgentTask {
                id: "ag1".into(),
                name: Some("fg".into()),
                runtime: None,
                background: false,
                fork: false,
                started_at: 0,
                agent: "default".into(),
                task: "foreground work".into(),
                state: AgentState::Running,
                output: String::new(),
                thinking: String::new(),
                diagnostic: None,
                output_path: None,
                thinking_path: None,
                usage: TokenUsage::default(),
                turns: 0,
                model: "alpha/fast".into(),
            },
            AgentTask {
                id: "ag2".into(),
                name: None,
                runtime: None,
                background: true,
                fork: true,
                started_at: 0,
                agent: "fork".into(),
                task: "background fork".into(),
                state: AgentState::Waiting,
                output: String::new(),
                thinking: String::new(),
                diagnostic: None,
                output_path: None,
                thinking_path: None,
                usage: TokenUsage::default(),
                turns: 0,
                model: "alpha/fast".into(),
            },
        ],
    }];
    let mut panel = Panel::new(dispatches.clone());
    assert!(matches!(
        key(&mut panel, KeyCode::Char('b'), KeyModifiers::NONE),
        Outcome::Open
    ));
    assert!(matches!(
        key(&mut panel, KeyCode::Char('x'), KeyModifiers::NONE),
        Outcome::Open
    ));

    key(&mut panel, KeyCode::Down, KeyModifiers::NONE);
    let fg_screen = panel
        .render(80, 14, &theme, &[], false)
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(fg_screen.contains("ag1 (fg) · default"), "{fg_screen}");
    assert!(fg_screen.contains("b background"), "{fg_screen}");
    assert!(fg_screen.contains("stop"), "{fg_screen}");
    assert!(
        matches!(key(&mut panel, KeyCode::Char('b'), KeyModifiers::NONE), Outcome::Send(v) if v == json!({"background": "ag1"}))
    );
    assert!(
        matches!(key(&mut panel, KeyCode::Char('x'), KeyModifiers::NONE), Outcome::Send(v) if v == json!({"stop": "ag1"}))
    );
    assert!(
        matches!(key(&mut panel, KeyCode::Char('x'), KeyModifiers::CONTROL), Outcome::Send(v) if v == json!({"stop": "ag1"}))
    );

    key(&mut panel, KeyCode::Enter, KeyModifiers::NONE);
    assert!(
        matches!(key(&mut panel, KeyCode::Char('b'), KeyModifiers::NONE), Outcome::Send(v) if v == json!({"background": "ag1"}))
    );
    assert!(
        matches!(key(&mut panel, KeyCode::Char('x'), KeyModifiers::CONTROL), Outcome::Send(v) if v == json!({"stop": "ag1"}))
    );
    key(&mut panel, KeyCode::Esc, KeyModifiers::NONE);

    key(&mut panel, KeyCode::Down, KeyModifiers::NONE);
    let bg_screen = panel
        .render(80, 14, &theme, &[], false)
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(!bg_screen.contains("b background"), "{bg_screen}");
    assert!(matches!(
        key(&mut panel, KeyCode::Char('b'), KeyModifiers::NONE),
        Outcome::Open
    ));
    assert!(
        matches!(key(&mut panel, KeyCode::Char('x'), KeyModifiers::NONE), Outcome::Send(v) if v == json!({"stop": "ag2"}))
    );

    let mut app = App::new(theme, 80, Options::default());
    let ev = |event| Event {
        submission_id: None,
        thread_id: ThreadId("main".into()),
        epoch: SessionEpoch(0),
        event,
    };
    app.event(ev(EventKind::ThreadStarted {
        thread: Thread {
            id: ThreadId("main".into()),
            epoch: SessionEpoch(0),
            turns: vec![],
        },
        replay: false,
    }));
    app.event(ev(EventKind::Extension {
        name: SUBAGENTS_EVENT.into(),
        data: json!(SubagentsView {
            records: dispatches,
            open: true,
            pending_notifications: 0,
        }),
    }));
    app.take_submissions();
    app.key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    app.key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::NONE));
    app.key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE));
    let ops: Vec<_> = app.take_submissions().into_iter().map(|s| s.op).collect();
    assert_eq!(
        ops,
        vec![
            Op::CommandInput {
                name: "subagents".into(),
                data: json!({"background": "ag1"}),
            },
            Op::CommandInput {
                name: "subagents".into(),
                data: json!({"stop": "ag1"}),
            },
        ]
    );
}

#[test]
fn background_and_active_viewer_at_both_widths_and_palettes() {
    use std::time::{Duration, Instant};

    let t0 = Instant::now();
    let dispatch = AgentDispatch {
        id: "d-bg".into(),
        session_id: "main".into(),
        mode: "parallel".into(),
        background: true,
        started_at: 0,
        tasks: vec![
            AgentTask {
                id: "ag1".into(),
                name: Some("audit".into()),
                runtime: None,
                background: false,
                fork: false,
                started_at: 0,
                agent: "default".into(),
                task: "Audit parser edge cases 👩‍💻 中文".into(),
                state: AgentState::Running,
                output: "Checking lexer...".into(),
                thinking: String::new(),
                diagnostic: None,
                output_path: None,
                thinking_path: None,
                usage: TokenUsage::default(),
                turns: 1,
                model: "alpha/fast".into(),
            },
            AgentTask {
                id: "ag2".into(),
                name: None,
                runtime: None,
                background: true,
                fork: true,
                started_at: 0,
                agent: "fork".into(),
                task: "Verify cache prefix".into(),
                state: AgentState::Waiting,
                output: String::new(),
                thinking: String::new(),
                diagnostic: None,
                output_path: None,
                thinking_path: None,
                usage: TokenUsage::default(),
                turns: 0,
                model: "beta/judge".into(),
            },
        ],
    };
    let mut snapshots = Vec::new();
    for light in [false, true] {
        for width in [40, 80] {
            let theme = Theme::fixture(ColorLevel::TrueColor, light);
            let mut live = Tool::new("d-bg".into(), "subagent".into(), json!({}));
            live.started = Some(t0);
            live.partial = Some(json!({"details": dispatch}));
            snapshots.push(format!(
                "{width} / light={light} / live_2s\n{}",
                support::dump(&tiechui_tui::tools::render(
                    &[live],
                    width,
                    &theme,
                    View::Live {
                        phase: Duration::ZERO,
                        now: t0 + Duration::from_secs(2),
                    },
                ))
            ));
            let mut bg_done = Tool::new("d-bg".into(), "subagent".into(), json!({}));
            bg_done.output = Some(json!({"details": dispatch}));
            snapshots.push(format!(
                "{width} / light={light} / background\n{}",
                support::dump(&tiechui_tui::tools::render(
                    &[bg_done],
                    width,
                    &theme,
                    View::History,
                ))
            ));
            let mut panel = Panel::new(vec![dispatch.clone()]);
            key(&mut panel, KeyCode::Down, KeyModifiers::NONE);
            snapshots.push(format!(
                "{width} / light={light} / active_viewer\n{}",
                support::dump(&panel.render(width, 12, &theme, &[], false))
            ));
        }
    }
    insta::assert_snapshot!("subagents_background", snapshots.join("\n\n"));
}

#[test]
fn task_lines_omit_trailing_model_separator_when_model_is_empty() {
    let theme = Theme::fixture(ColorLevel::TrueColor, false);
    let mut task = records().remove(0).tasks.remove(1);
    task.model.clear();
    let lines = tiechui_tui::subagents::task_lines(&task, 80, &theme, true, false);
    let rendered = support::dump(&lines);
    assert!(rendered.contains("0 turns · 0 in · 0 out"), "{rendered}");
    assert!(!rendered.contains("0 out ·"), "{rendered}");
}

#[test]
fn viewer_defers_parent_approval_and_empty_composer_shortcut_respects_drafts() {
    use tiechui_tui::{App, Options};
    let mut app = App::new(
        Theme::fixture(ColorLevel::TrueColor, false),
        80,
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
    app.event(event(EventKind::CommandsUpdated {
        commands: vec![CommandInfo {
            name: "subagents".into(),
            description: "Viewer".into(),
            argument_hint: None,
            kind: Default::default(),
        }],
    }));
    app.paste("MAIN_DRAFT");
    app.key(KeyEvent::new(KeyCode::Right, KeyModifiers::ALT));
    assert!(!app.context_open());
    app.event(event(EventKind::Extension {
        name: SUBAGENTS_EVENT.into(),
        data: json!(SubagentsView {
            records: records(),
            open: true,
            pending_notifications: 0,
        }),
    }));
    app.event(event(EventKind::ApprovalRequested {
        turn_id: None,
        approval_id: ApprovalId("approval".into()),
        request: ApprovalRequest::Questions {
            questions: vec![Question {
                id: "question".into(),
                header: "Parent".into(),
                question: "QUEUED_APPROVAL".into(),
                options: None,
                secret: false,
                fixed_options: false,
            }],
        },
    }));
    let screen = support::dump(&app.pager_frame(20).unwrap());
    assert!(screen.contains("Main needs input") && !screen.contains("QUEUED_APPROVAL"));
    app.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(app.pager_frame(20).is_none());
    assert!(support::dump(&app.live().0).contains("QUEUED_APPROVAL"));
}

fn notification_item(
    source: NotificationSource,
    task_id: &str,
    name: Option<&str>,
    outcome: NotificationOutcome,
    timestamp: u64,
) -> NotificationItem {
    NotificationItem {
        source,
        task_id: task_id.into(),
        name: name.map(str::to_owned),
        outcome,
        summary: "summary".into(),
        detail: None,
        timestamp,
    }
}

fn has_hh_mm_suffix(line: &str, prefix: &str) -> bool {
    let Some(rest) = line.strip_prefix(prefix) else {
        return false;
    };
    let bytes = rest.as_bytes();
    bytes.len() == 5
        && bytes[0].is_ascii_digit()
        && bytes[1].is_ascii_digit()
        && bytes[2] == b':'
        && bytes[3].is_ascii_digit()
        && bytes[4].is_ascii_digit()
}

#[test]
fn background_notifications_render_compact_rows_once_live_and_on_resume() {
    use tiechui_tui::{App, Options};

    let theme = Theme::fixture(ColorLevel::TrueColor, false);
    let event = |event| Event {
        submission_id: None,
        thread_id: ThreadId("main".into()),
        epoch: SessionEpoch(0),
        event,
    };
    let ts = 1_732_497_900_000_u64;
    let single = BackgroundNotification {
        id: ItemId("notif-1".into()),
        notifications: vec![notification_item(
            NotificationSource::Subagent,
            "ag3",
            None,
            NotificationOutcome::Completed,
            ts,
        )],
    }
    .into_item();
    let batched = BackgroundNotification {
        id: ItemId("notif-2".into()),
        notifications: vec![
            notification_item(
                NotificationSource::Subagent,
                "ag4",
                Some("reviewer"),
                NotificationOutcome::Failed,
                ts,
            ),
            notification_item(
                NotificationSource::Shell,
                "sh1",
                Some("sh run.sh"),
                NotificationOutcome::Stopped,
                ts,
            ),
            notification_item(
                NotificationSource::Subagent,
                "ag5",
                Some("   "),
                NotificationOutcome::Completed,
                0,
            ),
        ],
    }
    .into_item();
    let empty = BackgroundNotification {
        id: ItemId("notif-empty".into()),
        notifications: vec![],
    }
    .into_item();
    let other = Item::Custom {
        kind: "other.event".into(),
        payload: Default::default(),
    };
    let reply = Item::Known(KnownItem::AssistantMessage {
        id: ItemId("asst-1".into()),
        text: "SUMMARY_AFTER_WAKEUP".into(),
    });

    let mut live = App::new(theme.clone(), 80, Options::default());
    live.resize(80, 24);
    live.event(event(EventKind::ThreadStarted {
        thread: Thread {
            id: ThreadId("main".into()),
            epoch: SessionEpoch(0),
            turns: vec![],
        },
        replay: false,
    }));
    live.take_history();
    live.event(event(EventKind::TurnStarted {
        turn: Turn {
            id: TurnId("t1".into()),
            status: TurnStatus::InProgress,
            items: vec![],
            started_at: 0,
            ended_at: None,
            error: None,
            failure: None,
            model: None,
        },
    }));
    for item in [&single, &empty, &other, &batched] {
        live.event(event(EventKind::ItemStarted {
            turn_id: TurnId("t1".into()),
            item: item.clone(),
        }));
        live.event(event(EventKind::ItemCompleted {
            turn_id: TurnId("t1".into()),
            item: item.clone(),
        }));
    }
    live.event(event(EventKind::ItemCompleted {
        turn_id: TurnId("t1".into()),
        item: reply.clone(),
    }));
    live.event(event(EventKind::TurnCompleted {
        turn: Turn {
            id: TurnId("t1".into()),
            status: TurnStatus::Completed,
            items: vec![],
            started_at: 0,
            ended_at: None,
            error: None,
            failure: None,
            model: None,
        },
    }));

    let history = live.take_history();
    let lines: Vec<String> = history.iter().map(ToString::to_string).collect();
    let joined = lines.join("\n");
    assert_eq!(
        lines.iter().filter(|l| l.contains("ag3")).count(),
        1,
        "live ItemStarted + ItemCompleted must render notification once:\n{joined}"
    );
    assert!(
        lines
            .iter()
            .any(|l| has_hh_mm_suffix(l, "✓ ag3 · completed · ")),
        "expected single subagent compact notification row:\n{joined}"
    );
    assert!(
        lines
            .iter()
            .any(|l| has_hh_mm_suffix(l, "× reviewer · failed · ")),
        "expected named failed subagent row:\n{joined}"
    );
    assert!(
        lines
            .iter()
            .any(|l| has_hh_mm_suffix(l, "− sh run.sh · stopped · ")),
        "expected stopped shell row:\n{joined}"
    );
    assert!(
        lines.iter().any(|l| l == "✓ ag5 · completed"),
        "expected blank-name fallback and zero-timestamp row without trailing separator:\n{joined}"
    );
    assert!(
        !joined.contains("› "),
        "notification turn must not render a user bubble:\n{joined}"
    );
    assert!(joined.contains("• SUMMARY_AFTER_WAKEUP"), "{joined}");

    let span_style = |needle: &str| {
        history
            .iter()
            .flat_map(|line| &line.spans)
            .find(|span| span.content.contains(needle))
            .map(|span| span.style)
    };
    assert_eq!(span_style("completed"), Some(theme.success));
    assert_eq!(span_style("failed"), Some(theme.error));
    assert_eq!(span_style("stopped"), Some(theme.dim));

    let plain_frame = |frame: &[ratatui_core::text::Line<'_>]| {
        frame
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n")
    };
    let live_frame = live.main_frame().0;
    let fullscreen_live = plain_frame(&live_frame);
    assert!(
        fullscreen_live.contains("✓ ag3 · completed · "),
        "{fullscreen_live}"
    );
    assert!(
        fullscreen_live.contains("× reviewer · failed · "),
        "{fullscreen_live}"
    );
    assert!(
        fullscreen_live.contains("− sh run.sh · stopped · "),
        "{fullscreen_live}"
    );

    let mut resumed = App::new(theme, 80, Options::default());
    resumed.resize(80, 24);
    resumed.event(event(EventKind::ThreadStarted {
        thread: Thread {
            id: ThreadId("main".into()),
            epoch: SessionEpoch(0),
            turns: vec![Turn {
                id: TurnId("t1".into()),
                status: TurnStatus::Completed,
                items: vec![single, empty, other, batched, reply],
                started_at: 0,
                ended_at: Some(0),
                error: None,
                failure: None,
                model: None,
            }],
        },
        replay: false,
    }));
    let resumed_history: Vec<String> = resumed
        .take_history()
        .iter()
        .map(ToString::to_string)
        .collect();
    assert_eq!(resumed_history, lines);
    let resumed_frame = resumed.main_frame().0;
    assert_eq!(support::dump(&resumed_frame), support::dump(&live_frame));
}

#[test]
fn background_notification_truncates_long_and_escaped_names_to_single_line() {
    use tiechui_tui::{App, Options, wrap};

    let theme = Theme::fixture(ColorLevel::TrueColor, false);
    let ts = 1_732_497_900_000_u64;
    let items = vec![
        notification_item(
            NotificationSource::Shell,
            "sh1",
            Some("cargo test --workspace --all-features --locked --verbose"),
            NotificationOutcome::Completed,
            ts,
        ),
        notification_item(
            NotificationSource::Subagent,
            "ag2",
            Some("\x1b[31mbuild\x1b[0m\nsecond line"),
            NotificationOutcome::Failed,
            ts,
        ),
    ];
    let custom = BackgroundNotification {
        id: ItemId("notif-narrow".into()),
        notifications: items,
    }
    .into_item();

    for width in [80, 40, 12] {
        let mut app = App::new(theme.clone(), width, Options::default());
        app.event(Event {
            submission_id: None,
            thread_id: ThreadId("main".into()),
            epoch: SessionEpoch(0),
            event: EventKind::ThreadStarted {
                thread: Thread {
                    id: ThreadId("main".into()),
                    epoch: SessionEpoch(0),
                    turns: vec![Turn {
                        id: TurnId("t1".into()),
                        status: TurnStatus::Completed,
                        items: vec![custom.clone()],
                        started_at: 0,
                        ended_at: Some(0),
                        error: None,
                        failure: None,
                        model: None,
                    }],
                },
                replay: false,
            },
        });
        let lines = app.take_history();
        assert_eq!(
            lines.len(),
            2,
            "each notification must render as a single line at width {width}: {lines:?}"
        );
        for line in &lines {
            assert!(
                wrap::line_width(line) <= width,
                "line exceeded width {width}: {line}"
            );
            let rendered = line.to_string();
            assert!(
                !rendered.contains('\x1b'),
                "ANSI escape leaked: {rendered:?}"
            );
            assert!(!rendered.contains('\n'), "newline leaked: {rendered:?}");
        }
        if width == 40 {
            let first = lines[0].to_string();
            assert!(first.contains('…'), "expected truncated command: {first}");
            assert!(
                first.contains(" · completed · "),
                "outcome and timestamp should remain visible when label truncates: {first}"
            );
            let second = lines[1].to_string();
            assert!(
                second.starts_with("× build second line · failed · "),
                "expected sanitized single-line name: {second}"
            );
        }
    }
}

#[test]
fn settled_background_dispatch_updates_closed_cell_and_schedules_reflow() {
    use std::time::{Duration, Instant};
    use tiechui_tui::{App, Options};

    let theme = Theme::fixture(ColorLevel::TrueColor, false);
    let t0 = Instant::now();
    let event = |event| Event {
        submission_id: None,
        thread_id: ThreadId("main".into()),
        epoch: SessionEpoch(0),
        event,
    };
    let make_dispatch = |state: AgentState, output: &str| AgentDispatch {
        id: "d-bg-1".into(),
        session_id: "main".into(),
        mode: "single".into(),
        background: true,
        started_at: 0,
        tasks: vec![AgentTask {
            id: "ag3".into(),
            name: None,
            runtime: None,
            background: true,
            fork: false,
            started_at: 0,
            agent: "default".into(),
            task: "Background job".into(),
            state,
            output: output.into(),
            thinking: String::new(),
            diagnostic: None,
            output_path: None,
            thinking_path: None,
            usage: TokenUsage::default(),
            turns: usize::from(state == AgentState::Completed) as u64,
            model: "alpha/fast".into(),
        }],
    };
    let waiting = make_dispatch(AgentState::Waiting, "");
    let completed = make_dispatch(AgentState::Completed, "BG_DONE_OUTPUT");

    let call = KnownItem::ToolCall {
        id: ItemId("call-bg".into()),
        name: "subagent".into(),
        arguments: json!({"task": "Background job", "background": true}),
    };
    let result = KnownItem::ToolResult {
        id: ItemId("res-bg".into()),
        call_id: ItemId("call-bg".into()),
        output: json!({"details": waiting}),
        is_error: false,
        deferred: false,
        total_bytes: None,
    };

    let plain = |lines: &[ratatui_core::text::Line<'_>]| {
        lines
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n")
    };

    let mut live = App::new(theme.clone(), 80, Options::default());
    live.resize(80, 24);
    live.event_at(
        event(EventKind::ThreadStarted {
            thread: Thread {
                id: ThreadId("main".into()),
                epoch: SessionEpoch(0),
                turns: vec![],
            },
            replay: false,
        }),
        t0,
    );
    live.event_at(
        event(EventKind::TurnStarted {
            turn: Turn {
                id: TurnId("t1".into()),
                status: TurnStatus::InProgress,
                items: vec![],
                started_at: 0,
                ended_at: None,
                error: None,
                failure: None,
                model: None,
            },
        }),
        t0,
    );
    live.event_at(
        event(EventKind::ItemCompleted {
            turn_id: TurnId("t1".into()),
            item: Item::Known(call.clone()),
        }),
        t0,
    );
    live.event_at(
        event(EventKind::ItemCompleted {
            turn_id: TurnId("t1".into()),
            item: Item::Known(result.clone()),
        }),
        t0,
    );
    live.event_at(
        event(EventKind::TurnCompleted {
            turn: Turn {
                id: TurnId("t1".into()),
                status: TurnStatus::Completed,
                items: vec![],
                started_at: 0,
                ended_at: Some(0),
                error: None,
                failure: None,
                model: None,
            },
        }),
        t0,
    );
    let before = plain(&live.main_frame().0);
    assert!(before.contains("Delegated in background"), "{before}");
    assert!(before.contains("· waiting"), "{before}");
    assert!(!before.contains("BG_DONE_OUTPUT"), "{before}");

    let t1 = t0 + Duration::from_secs(1);
    live.event_at(
        event(EventKind::Extension {
            name: SUBAGENTS_EVENT.into(),
            data: json!(SubagentsView {
                records: vec![completed.clone()],
                open: false,
                pending_notifications: 0,
            }),
        }),
        t1,
    );
    assert!(live.reflow_pending());
    let reflowed = plain(
        &live
            .reflow(t1 + Duration::from_millis(100), 200)
            .expect("scheduled reflow should rebuild history"),
    );
    assert!(reflowed.contains("✓ ag3 · default"), "{reflowed}");
    assert!(!reflowed.contains("· waiting"), "{reflowed}");
    assert!(reflowed.contains("BG_DONE_OUTPUT"), "{reflowed}");

    let after = plain(&live.main_frame().0);
    assert!(after.contains("Delegated in background"), "{after}");
    assert!(!after.contains("· waiting"), "{after}");
    assert!(after.contains("✓ ag3 · default"), "{after}");
    assert!(after.contains("BG_DONE_OUTPUT"), "{after}");

    let mut resumed = App::new(theme, 80, Options::default());
    resumed.resize(80, 24);
    resumed.event_at(
        event(EventKind::ThreadStarted {
            thread: Thread {
                id: ThreadId("main".into()),
                epoch: SessionEpoch(0),
                turns: vec![Turn {
                    id: TurnId("t1".into()),
                    status: TurnStatus::Completed,
                    items: vec![Item::Known(call), Item::Known(result)],
                    started_at: 0,
                    ended_at: Some(0),
                    error: None,
                    failure: None,
                    model: None,
                }],
            },
            replay: false,
        }),
        t1,
    );
    resumed.event_at(
        event(EventKind::Extension {
            name: SUBAGENTS_EVENT.into(),
            data: json!(SubagentsView {
                records: vec![completed],
                open: false,
                pending_notifications: 0,
            }),
        }),
        t1,
    );
    assert_eq!(plain(&resumed.main_frame().0), after);
}

#[test]
fn panel_uses_title_rule_two_row_left_column_and_sectioned_detail_pane() {
    use std::time::{SystemTime, UNIX_EPOCH};

    let theme = Theme::fixture(ColorLevel::TrueColor, false);
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let started_65s_ago = now_ms - 65_000;
    let dispatch = AgentDispatch {
        id: "d-panel".into(),
        session_id: "main".into(),
        mode: "parallel".into(),
        background: false,
        started_at: started_65s_ago,
        tasks: vec![
            AgentTask {
                id: "ag1".into(),
                name: None,
                runtime: None,
                background: false,
                fork: false,
                started_at: started_65s_ago,
                agent: "default".into(),
                task: "Inspect parser edge cases".into(),
                state: AgentState::Running,
                output: "Scanning tokens...".into(),
                thinking: String::new(),
                diagnostic: None,
                output_path: None,
                thinking_path: None,
                usage: TokenUsage {
                    input: 400,
                    output: 80,
                    ..Default::default()
                },
                turns: 2,
                model: "fixture/alpha".into(),
            },
            AgentTask {
                id: "ag2".into(),
                name: None,
                runtime: None,
                background: true,
                fork: false,
                started_at: started_65s_ago,
                agent: "reviewer".into(),
                task: "Review diff cleanly".into(),
                state: AgentState::Completed,
                output: String::new(),
                thinking: String::new(),
                diagnostic: None,
                output_path: None,
                thinking_path: None,
                usage: TokenUsage::default(),
                turns: 1,
                model: "fixture/beta".into(),
            },
            AgentTask {
                id: "ag3".into(),
                name: None,
                runtime: None,
                background: true,
                fork: false,
                started_at: 0,
                agent: "helper".into(),
                task: "Check third row scroll".into(),
                state: AgentState::Failed,
                output: String::new(),
                thinking: String::new(),
                diagnostic: Some("boom".into()),
                output_path: None,
                thinking_path: None,
                usage: TokenUsage::default(),
                turns: 0,
                model: "fixture/gamma".into(),
            },
        ],
    };

    let mut panel = Panel::new(vec![dispatch]);
    key(&mut panel, KeyCode::Down, KeyModifiers::NONE);
    let rendered = panel.render(80, 14, &theme, &[], false);
    assert_eq!(rendered.len(), 14);
    let rows: Vec<String> = rendered.iter().map(ToString::to_string).collect();
    let screen = rows.join("\n");

    assert!(
        rows[0].starts_with("── Subagents ") && rows[0].ends_with(" 3 agents · 1 running ──"),
        "{screen}"
    );
    assert_eq!(rows[12], "─".repeat(80), "{screen}");

    fn split_row(row: &str) -> (&str, &str) {
        let (left, right) = row.split_once(" │").unwrap_or((row, ""));
        (left, right.strip_prefix("  ").unwrap_or(right))
    }
    let left_col: Vec<&str> = rows[1..12].iter().map(|row| split_row(row).0).collect();
    let left_text = left_col.join("\n");
    assert!(!left_text.contains("fixture"), "{left_text}");
    assert!(left_col[0].trim_end() == "  Main session", "{left_text}");
    assert!(left_col[1].starts_with("› ● ag1 · default"), "{left_text}");
    assert!(left_col[2].starts_with("    Inspect parser"), "{left_text}");
    assert!(left_col[3].starts_with("  ✓ ag2 · reviewer"), "{left_text}");
    assert!(left_col[4].starts_with("    Review diff"), "{left_text}");

    let right_col: Vec<&str> = rows[1..12].iter().map(|row| split_row(row).1).collect();
    let right_text = right_col.join("\n");
    assert!(
        right_col[0].starts_with("ag1 · default · foreground")
            && right_col[0].contains("● running · 1m 0"),
        "{right_text}"
    );
    assert!(
        right_col[1].starts_with("│ Inspect parser edge cases"),
        "{right_text}"
    );
    assert!(
        right_col.iter().any(|r| r.trim() == "OUTPUT"),
        "{right_text}"
    );
    assert!(
        right_col.iter().any(|r| r.contains("Scanning tokens...")),
        "{right_text}"
    );
    assert!(
        right_col
            .iter()
            .any(|r| r.contains("2 turns · 400 in · 80 out · fixture/alpha")),
        "{right_text}"
    );

    key(&mut panel, KeyCode::Down, KeyModifiers::NONE);
    let ag2_rows: Vec<String> = panel
        .render(80, 14, &theme, &[], false)
        .iter()
        .map(ToString::to_string)
        .collect();
    let ag2_right: Vec<&str> = ag2_rows[1..12].iter().map(|row| split_row(row).1).collect();
    let ag2_text = ag2_right.join("\n");
    assert!(
        ag2_right[0].starts_with("ag2 · reviewer · background")
            && ag2_right[0].ends_with("✓ completed"),
        "{ag2_text}"
    );
    assert!(
        ag2_right.iter().any(|r| r.trim() == "OUTPUT")
            && ag2_right.iter().any(|r| r.trim() == "(no output)"),
        "{ag2_text}"
    );

    key(&mut panel, KeyCode::Down, KeyModifiers::NONE);
    let short = panel.render(80, 8, &theme, &[], false);
    let short_left: Vec<String> = short[1..6]
        .iter()
        .map(|row| {
            let line = row.to_string();
            split_row(&line).0.to_owned()
        })
        .collect();
    assert!(
        short_left.iter().any(|r| r.starts_with("› ✗ ag3 · helper"))
            && short_left
                .iter()
                .any(|r| r.starts_with("    Check third row")),
        "{short_left:?}"
    );
}

#[test]
fn main_session_preview_fits_the_detail_column_without_clipping() {
    use tiechui_tui::{App, Options};
    let mut app = App::new(
        Theme::fixture(ColorLevel::TrueColor, false),
        100,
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
    let prose = "word ".repeat(60);
    app.event(event(EventKind::ItemCompleted {
        turn_id: TurnId("turn".into()),
        item: Item::Known(KnownItem::AssistantMessage {
            id: ItemId("reply".into()),
            text: prose.clone(),
        }),
    }));
    app.event(event(EventKind::Extension {
        name: SUBAGENTS_EVENT.into(),
        data: json!(SubagentsView {
            records: records(),
            open: true,
            pending_notifications: 0,
        }),
    }));
    let screen = support::dump(&app.pager_frame(20).unwrap());
    let previews: Vec<&str> = screen
        .lines()
        .filter_map(|line| line.split_once(" │").map(|(_, detail)| detail))
        .filter(|detail| detail.contains("word word"))
        .collect();
    assert!(previews.len() >= 4, "{screen}");
    assert!(previews.iter().all(|line| !line.contains('…')), "{screen}");
}
