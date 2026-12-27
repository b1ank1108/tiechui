use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui_core::text::Line;
use tiechui_protocol::*;
use tiechui_tui::palette::ColorLevel;
use tiechui_tui::paste_burst::PasteBurst;
use tiechui_tui::theme::Theme;
use tiechui_tui::{App, Options};

fn event(event: EventKind) -> Event {
    Event {
        submission_id: None,
        thread_id: ThreadId("t1".into()),
        epoch: SessionEpoch(0),
        event,
    }
}

fn event_with_id(id: &str, event: EventKind) -> Event {
    Event {
        submission_id: Some(SubmissionId(id.into())),
        thread_id: ThreadId("t1".into()),
        epoch: SessionEpoch(0),
        event,
    }
}

fn model(provider: &str, id: &str, levels: Vec<ThinkingLevel>) -> ModelInfo {
    ModelInfo {
        provider: provider.into(),
        id: id.into(),
        context_window: 100_000,
        reasoning: levels.len() > 1,
        runtime_options: None,
        thinking_levels: levels,
    }
}

fn cmd(name: &str) -> CommandInfo {
    CommandInfo {
        name: name.into(),
        description: format!("{name} command"),
        argument_hint: None,
        kind: Default::default(),
    }
}

fn ready_app(options: Options) -> App {
    let mut app = App::new(Theme::fixture(ColorLevel::TrueColor, false), 80, options);
    let alpha = model(
        "fixture",
        "alpha",
        vec![
            ThinkingLevel::Off,
            ThinkingLevel::Low,
            ThinkingLevel::Medium,
            ThinkingLevel::High,
        ],
    );
    let beta = model("fixture", "beta", vec![ThinkingLevel::Off]);
    app.event(event(EventKind::ThreadStarted {
        thread: Thread {
            id: ThreadId("t1".into()),
            epoch: SessionEpoch(0),
            turns: vec![],
        },
        replay: false,
    }));
    app.event(event(EventKind::SessionUpdated {
        model: alpha.clone(),
        thinking: Some(ThinkingLevel::Off),
        runtime_options: None,
        context: None,
        total: TokenUsage::default(),
    }));
    app.event(event(EventKind::ModelsUpdated {
        models: vec![alpha, beta],
    }));
    app.event(event(EventKind::CommandsUpdated {
        commands: vec![
            cmd("status"),
            cmd("permissions"),
            cmd("context"),
            cmd("goal"),
            cmd("shells"),
            cmd("rewind"),
            cmd("fork"),
        ],
    }));
    app.take_submissions();
    app
}

fn running_app() -> App {
    let mut app = ready_app(Options::default());
    app.event(event(EventKind::TurnStarted {
        turn: Turn {
            id: TurnId("turn-1".into()),
            status: TurnStatus::InProgress,
            items: vec![],
            started_at: 0,
            ended_at: None,
            error: None,
            failure: None,
            model: None,
        },
    }));
    app
}

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn with(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
    KeyEvent::new(code, modifiers)
}

fn typed(app: &mut App, text: &str) {
    let mut at = Instant::now();
    for ch in text.chars() {
        at += Duration::from_millis(50);
        app.key_at(key(KeyCode::Char(ch)), at);
    }
}

fn lines_text(lines: &[Line<'_>]) -> Vec<String> {
    lines
        .iter()
        .map(|l| {
            l.spans
                .iter()
                .map(|s| s.content.as_ref())
                .collect::<String>()
                .trim_end()
                .to_owned()
        })
        .collect()
}

fn draft(app: &mut App) -> Vec<String> {
    let (lines, _) = app.live();
    let rows = lines_text(&lines);
    let rules: Vec<usize> = rows
        .iter()
        .enumerate()
        .filter(|(_, l)| l.starts_with('─'))
        .map(|(i, _)| i)
        .collect();
    rows[rules[0] + 1..rules[1]].to_vec()
}

fn screen(app: &mut App) -> Vec<String> {
    lines_text(&app.live().0)
}

fn ops(app: &mut App) -> Vec<Op> {
    app.take_submissions().into_iter().map(|s| s.op).collect()
}

fn queued(id: &str, text: &str) -> QueuedInput {
    QueuedInput {
        message_id: MessageId(format!("q-{id}")),
        state: QueuedInputState::Queued,
        failure: None,
        target: QueueTarget {
            runtime: DEFAULT_RUNTIME.into(),
            provider: "fixture".into(),
            model: "alpha".into(),
            thinking: Some(ThinkingLevel::Off),
            runtime_options: RuntimeOptions::default(),
        },
        submission_id: SubmissionId(id.into()),
        content: vec![InputContent::Text { text: text.into() }],
        client_id: None,
    }
}

#[test]
fn composer_undo_and_redo_shortcuts_work_without_breaking_yank_or_suspend() {
    let mut app = ready_app(Options::default());
    typed(&mut app, "one two");
    assert_eq!(draft(&mut app), ["› one two"]);

    app.key(with(KeyCode::Char('-'), KeyModifiers::CONTROL));
    assert_eq!(draft(&mut app), ["› one"]);
    app.key(with(
        KeyCode::Char('Z'),
        KeyModifiers::CONTROL | KeyModifiers::SHIFT,
    ));
    assert_eq!(draft(&mut app), ["› one two"]);

    app.key(with(KeyCode::Char('-'), KeyModifiers::CONTROL));
    assert_eq!(draft(&mut app), ["› one"]);
    app.key(with(KeyCode::Char('Z'), KeyModifiers::ALT));
    assert_eq!(draft(&mut app), ["› one two"]);

    app.key(with(KeyCode::Char('-'), KeyModifiers::CONTROL));
    app.key(with(
        KeyCode::Char('Y'),
        KeyModifiers::CONTROL | KeyModifiers::SHIFT,
    ));
    assert_eq!(draft(&mut app), ["› one two"]);

    app.key(with(KeyCode::Char('w'), KeyModifiers::CONTROL));
    assert_eq!(draft(&mut app), ["› one"]);
    app.key(with(KeyCode::Char('y'), KeyModifiers::CONTROL));
    assert_eq!(draft(&mut app), ["› one two"]);
    assert_eq!(
        app.key(with(KeyCode::Char('z'), KeyModifiers::CONTROL)),
        tiechui_tui::Exit::Suspend
    );
}

#[test]
fn slash_mru_promotes_recently_used_commands_and_persists_across_restarts() {
    let dir = tempfile::tempdir().unwrap();
    let history = dir.path().join("state/input-history.jsonl");
    let mut app = ready_app(Options {
        history: Some(history.clone()),
        ..Options::default()
    });

    for _ in 0..2 {
        typed(&mut app, "/status");
        app.key(key(KeyCode::Enter));
        assert_eq!(
            ops(&mut app),
            [Op::RunCommand {
                name: "status".into(),
                arguments: String::new(),
            }]
        );
    }

    typed(&mut app, "/");
    let rows = screen(&mut app);
    assert!(
        rows.iter().any(|r| r.starts_with("  › /status")),
        "expected /status at top of / menu: {rows:#?}"
    );

    let mut restarted = ready_app(Options {
        history: Some(history),
        ..Options::default()
    });
    typed(&mut restarted, "/");
    let rows = screen(&mut restarted);
    assert!(
        rows.iter().any(|r| r.starts_with("  › /status")),
        "expected persisted /status MRU after restart: {rows:#?}"
    );
}

#[test]
fn slash_argument_tab_completion_works_for_all_commands_without_submitting_follow_up() {
    let mut app = running_app();
    for (input, expected) in [
        ("/thinking h", "› /thinking high"),
        ("/permissions y", "› /permissions yolo"),
        ("/model b", "› /model fixture/beta"),
        ("/trust a", "› /trust allow"),
        ("/context c", "› /context cache"),
        ("/goal p", "› /goal pause"),
        ("/shells s", "› /shells stop"),
    ] {
        typed(&mut app, input);
        app.key(key(KeyCode::Tab));
        assert_eq!(draft(&mut app), [expected], "failed for input {input:?}");
        assert!(
            ops(&mut app).is_empty(),
            "Tab completion must not submit FollowUp for {input:?}"
        );
        app.key(with(KeyCode::Char('c'), KeyModifiers::CONTROL));
    }

    typed(&mut app, "normal follow up");
    app.key(key(KeyCode::Tab));
    assert_eq!(
        ops(&mut app),
        [Op::UserInput {
            content: vec![InputContent::Text {
                text: "normal follow up".into(),
            }],
            delivery: InputDelivery::FollowUp,
            client_id: None,
        }]
    );
}

#[test]
fn unbracketed_multiline_burst_folds_into_single_paste_without_submitting() {
    let mut app = ready_app(Options::default());
    let at = Instant::now();
    let stream = [
        KeyCode::Char('l'),
        KeyCode::Char('i'),
        KeyCode::Char('n'),
        KeyCode::Char('e'),
        KeyCode::Char('1'),
        KeyCode::Enter,
        KeyCode::Char('l'),
        KeyCode::Char('i'),
        KeyCode::Char('n'),
        KeyCode::Char('e'),
        KeyCode::Char('2'),
    ];
    for (i, code) in stream.into_iter().enumerate() {
        app.key_at(key(code), at + Duration::from_millis(i as u64));
    }
    assert!(ops(&mut app).is_empty(), "burst Enter must not submit");
    assert!(app.has_pending_paste_burst());
    let flush_at = at
        + Duration::from_millis(stream.len() as u64)
        + PasteBurst::recommended_active_flush_delay();
    assert!(app.flush_paste_burst(flush_at));
    assert!(!app.has_pending_paste_burst());
    assert_eq!(draft(&mut app), ["› line1", "  line2"]);
    assert!(ops(&mut app).is_empty());

    app.key_at(
        with(KeyCode::Char('-'), KeyModifiers::CONTROL),
        flush_at + Duration::from_millis(200),
    );
    assert_eq!(draft(&mut app), ["›"]);
    app.key_at(
        with(
            KeyCode::Char('Z'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        ),
        flush_at + Duration::from_millis(250),
    );
    assert_eq!(draft(&mut app), ["› line1", "  line2"]);
}

#[test]
fn steer_confirmation_swallows_one_interrupt_then_second_interrupts_normally() {
    let mut app = running_app();
    let t0 = Instant::now();
    typed(&mut app, "redirect");
    app.key_at(key(KeyCode::Enter), t0);
    let sent = app.take_submissions();
    let steer_id = sent[0].id.0.clone();

    app.event_at(
        event(EventKind::QueueUpdated {
            paused: false,
            pause_reason: None,
            steering: vec![queued(&steer_id, "redirect")],
            follow_up: vec![queued("f1", "later")],
        }),
        t0 + Duration::from_millis(20),
    );
    app.event_at(
        event(EventKind::QueueUpdated {
            paused: false,
            pause_reason: None,
            steering: vec![],
            follow_up: vec![queued("f1", "later")],
        }),
        t0 + Duration::from_millis(50),
    );

    app.key_at(key(KeyCode::Esc), t0 + Duration::from_millis(80));
    assert!(ops(&mut app).is_empty());
    assert!(
        screen(&mut app)
            .iter()
            .any(|row| row.contains("Message received. Ignored one interrupt."))
    );

    app.event_at(
        event_with_id(
            &steer_id,
            EventKind::ItemCompleted {
                turn_id: TurnId("turn-1".into()),
                item: Item::Known(KnownItem::UserMessage {
                    message_id: None,
                    id: ItemId("u-steer".into()),
                    content: vec![InputContent::Text {
                        text: "redirect".into(),
                    }],
                    client_id: None,
                }),
            },
        ),
        t0 + Duration::from_millis(90),
    );

    app.key_at(key(KeyCode::Esc), t0 + Duration::from_millis(100));
    assert!(
        ops(&mut app)
            .iter()
            .any(|op| matches!(op, Op::Interrupt { .. }))
    );

    let mut app2 = running_app();
    let t1 = Instant::now();
    typed(&mut app2, "inject steer");
    app2.key_at(key(KeyCode::Enter), t1);
    let id2 = app2.take_submissions()[0].id.0.clone();
    app2.event_at(
        event_with_id(
            &id2,
            EventKind::ItemCompleted {
                turn_id: TurnId("turn-1".into()),
                item: Item::Known(KnownItem::UserMessage {
                    message_id: None,
                    id: ItemId("u-inject".into()),
                    content: vec![InputContent::Text {
                        text: "inject steer".into(),
                    }],
                    client_id: None,
                }),
            },
        ),
        t1 + Duration::from_millis(20),
    );
    app2.key_at(
        with(KeyCode::Char('c'), KeyModifiers::CONTROL),
        t1 + Duration::from_millis(40),
    );
    assert!(ops(&mut app2).is_empty());
    assert!(
        screen(&mut app2)
            .iter()
            .any(|row| row.contains("Message received. Ignored one interrupt."))
    );
    app2.key_at(
        with(KeyCode::Char('c'), KeyModifiers::CONTROL),
        t1 + Duration::from_millis(60),
    );
    assert!(
        ops(&mut app2)
            .iter()
            .any(|op| matches!(op, Op::Interrupt { .. }))
    );
}

#[test]
fn rewind_and_fork_request_typeahead_discard_and_drop_pending_burst() {
    let mut app = ready_app(Options::default());
    let at = Instant::now();
    fast_chars(&mut app, "abc", at);
    assert!(app.has_pending_paste_burst());

    app.event(Event {
        epoch: SessionEpoch(1),
        ..event(EventKind::ThreadStarted {
            replay: true,
            thread: Thread {
                id: ThreadId("t1".into()),
                epoch: SessionEpoch(1),
                turns: vec![],
            },
        })
    });
    assert!(!app.has_pending_paste_burst());
    assert!(app.take_discard_typeahead());
    assert!(!app.take_discard_typeahead());

    app.event(Event {
        epoch: SessionEpoch(1),
        ..event(EventKind::ApprovalRequested {
            turn_id: None,
            approval_id: ApprovalId("rw-1".into()),
            request: ApprovalRequest::Rewind {
                panel: RewindPanel {
                    rows: vec![RewindRow {
                        session_id: "t1".into(),
                        entry_id: "e1".into(),
                        text: "old".into(),
                        timestamp: 0,
                        stats: None,
                    }],
                    selected: 0,
                    page: RewindPage::Actions,
                    preview: None,
                },
            },
        })
    });
    app.key(key(KeyCode::Enter));
    assert!(app.take_discard_typeahead());

    typed(&mut app, "/fork");
    app.key(key(KeyCode::Enter));
    assert!(app.take_discard_typeahead());

    app.event(Event {
        epoch: SessionEpoch(1),
        ..event(EventKind::Extension {
            name: "rewind.closed".into(),
            data: serde_json::json!({ "committed": false }),
        })
    });
    assert!(!app.take_discard_typeahead());

    app.event(Event {
        epoch: SessionEpoch(1),
        ..event(EventKind::Extension {
            name: "rewind.closed".into(),
            data: serde_json::json!({ "committed": true }),
        })
    });
    assert!(app.take_discard_typeahead());
}

#[test]
fn unbracketed_burst_handles_crlf_and_bracketed_reset() {
    let mut app = ready_app(Options::default());
    let at = Instant::now();
    app.key_at(key(KeyCode::Char('a')), at);
    app.key_at(key(KeyCode::Char('b')), at + Duration::from_millis(1));
    app.key_at(key(KeyCode::Enter), at + Duration::from_millis(2));
    app.key_at(
        with(KeyCode::Char('j'), KeyModifiers::CONTROL),
        at + Duration::from_millis(3),
    );
    app.key_at(key(KeyCode::Char('c')), at + Duration::from_millis(4));
    assert!(ops(&mut app).is_empty());
    let flush = at + Duration::from_millis(5) + PasteBurst::recommended_active_flush_delay();
    assert!(app.flush_paste_burst(flush));
    assert_eq!(draft(&mut app), ["› ab", "  c"]);

    let mut app2 = ready_app(Options::default());
    app2.paste("bracketed");
    app2.key(key(KeyCode::Enter));
    assert_eq!(
        ops(&mut app2),
        [Op::UserInput {
            content: vec![InputContent::Text {
                text: "bracketed".into()
            }],
            delivery: InputDelivery::FollowUp,
            client_id: None,
        }]
    );
}

#[test]
fn slash_argument_completion_supports_arrow_navigation_esc_and_enter_submission() {
    let mut app = ready_app(Options::default());
    typed(&mut app, "/permissions ");
    app.key(key(KeyCode::Down));
    app.key(key(KeyCode::Tab));
    assert_eq!(draft(&mut app), ["› /permissions auto"]);
    app.key(key(KeyCode::Enter));
    assert_eq!(
        ops(&mut app),
        [Op::RunCommand {
            name: "permissions".into(),
            arguments: "auto".into(),
        }]
    );

    typed(&mut app, "/thinking h");
    app.key(key(KeyCode::Tab));
    assert_eq!(draft(&mut app), ["› /thinking high"]);
    app.key(key(KeyCode::Enter));
    assert_eq!(
        ops(&mut app),
        [Op::SetThinking {
            level: ThinkingLevel::High
        }]
    );
}

#[test]
fn steer_interrupt_guard_expires_and_does_not_arm_after_retract() {
    let mut app = running_app();
    let t0 = Instant::now();
    app.event_at(
        event(EventKind::QueueUpdated {
            paused: false,
            pause_reason: None,
            steering: vec![queued("s1", "steer")],
            follow_up: vec![],
        }),
        t0,
    );
    app.event_at(
        event(EventKind::QueueUpdated {
            paused: false,
            pause_reason: None,
            steering: vec![],
            follow_up: vec![],
        }),
        t0 + Duration::from_millis(10),
    );
    app.key_at(key(KeyCode::Esc), t0 + Duration::from_secs(4));
    assert!(
        ops(&mut app)
            .iter()
            .any(|op| matches!(op, Op::Interrupt { .. }))
    );

    let mut app2 = running_app();
    let t1 = Instant::now();
    app2.event_at(
        event(EventKind::QueueUpdated {
            paused: false,
            pause_reason: None,
            steering: vec![queued("s2", "steer")],
            follow_up: vec![],
        }),
        t1,
    );
    app2.key_at(key(KeyCode::Esc), t1 + Duration::from_millis(5));
    app2.key_at(key(KeyCode::Esc), t1 + Duration::from_millis(10));
    let _ = ops(&mut app2);
    app2.event_at(
        event(EventKind::QueueUpdated {
            paused: false,
            pause_reason: None,
            steering: vec![],
            follow_up: vec![],
        }),
        t1 + Duration::from_millis(15),
    );
    assert!(
        !screen(&mut app2)
            .iter()
            .any(|row| row.contains("Message received. Ignored one interrupt."))
    );
}

#[test]
fn demoted_steer_does_not_arm_interrupt_guard() {
    let mut app = running_app();
    let t0 = Instant::now();
    typed(&mut app, "demoted steer");
    app.key_at(key(KeyCode::Enter), t0);
    let steer_id = app.take_submissions()[0].id.0.clone();

    app.event_at(
        event(EventKind::QueueUpdated {
            paused: false,
            pause_reason: None,
            steering: vec![queued(&steer_id, "demoted steer")],
            follow_up: vec![],
        }),
        t0 + Duration::from_millis(20),
    );
    app.event_at(
        event(EventKind::QueueUpdated {
            paused: false,
            pause_reason: None,
            steering: vec![],
            follow_up: vec![queued(&steer_id, "demoted steer")],
        }),
        t0 + Duration::from_millis(40),
    );

    app.key_at(key(KeyCode::Esc), t0 + Duration::from_millis(60));
    assert!(
        ops(&mut app)
            .iter()
            .any(|op| matches!(op, Op::Interrupt { .. })),
        "demoted steer must not swallow Esc interrupt"
    );
    assert!(
        !screen(&mut app)
            .iter()
            .any(|row| row.contains("Message received. Ignored one interrupt."))
    );
}

#[test]
fn early_user_message_receipt_before_queue_clear_still_arms_steer_guard() {
    let mut app = running_app();
    let t0 = Instant::now();
    typed(&mut app, "early receipt");
    app.key_at(key(KeyCode::Enter), t0);
    let steer_id = app.take_submissions()[0].id.0.clone();

    app.event_at(
        event(EventKind::QueueUpdated {
            paused: false,
            pause_reason: None,
            steering: vec![queued(&steer_id, "early receipt")],
            follow_up: vec![],
        }),
        t0 + Duration::from_millis(20),
    );
    app.event_at(
        event_with_id(
            &steer_id,
            EventKind::ItemStarted {
                turn_id: TurnId("turn-1".into()),
                item: Item::Known(KnownItem::UserMessage {
                    message_id: None,
                    id: ItemId("u-early".into()),
                    content: vec![InputContent::Text {
                        text: "early receipt".into(),
                    }],
                    client_id: None,
                }),
            },
        ),
        t0 + Duration::from_millis(30),
    );
    app.event_at(
        event(EventKind::QueueUpdated {
            paused: false,
            pause_reason: None,
            steering: vec![],
            follow_up: vec![],
        }),
        t0 + Duration::from_millis(40),
    );

    app.key_at(key(KeyCode::Esc), t0 + Duration::from_millis(60));
    assert!(
        ops(&mut app).is_empty(),
        "first Esc after queue clears must be ignored"
    );
    assert!(
        screen(&mut app)
            .iter()
            .any(|row| row.contains("Message received. Ignored one interrupt."))
    );

    app.key_at(key(KeyCode::Esc), t0 + Duration::from_millis(80));
    assert!(
        ops(&mut app)
            .iter()
            .any(|op| matches!(op, Op::Interrupt { .. }))
    );
}

#[test]
fn arg_menu_plain_enter_completes_and_runs_while_ctrl_enter_submits_literally() {
    let mut app = ready_app(Options::default());

    typed(&mut app, "/thinking h");
    app.key(key(KeyCode::Enter));
    assert_eq!(
        ops(&mut app),
        [Op::SetThinking {
            level: ThinkingLevel::High,
        }]
    );

    typed(&mut app, "/permissions ");
    app.key(key(KeyCode::Down));
    app.key(key(KeyCode::Down));
    app.key(key(KeyCode::Enter));
    assert_eq!(
        ops(&mut app),
        [Op::RunCommand {
            name: "permissions".into(),
            arguments: "yolo".into(),
        }]
    );

    typed(&mut app, "/permissions y");
    app.key(with(KeyCode::Enter, KeyModifiers::CONTROL));
    assert_eq!(
        ops(&mut app),
        [Op::RunCommand {
            name: "permissions".into(),
            arguments: "y".into(),
        }]
    );
}

fn fast_chars(app: &mut App, text: &str, start: Instant) -> Instant {
    let mut at = start;
    for ch in text.chars() {
        app.key_at(key(KeyCode::Char(ch)), at);
        at += Duration::from_millis(1);
    }
    at
}

#[test]
fn panel_and_modal_keys_flush_pending_paste_burst_without_leaving_it_active() {
    let mut app = ready_app(Options::default());
    let t0 = Instant::now();
    let after_abc = fast_chars(&mut app, "abc", t0);
    assert!(app.has_pending_paste_burst());

    app.event(event(EventKind::ApprovalRequested {
        turn_id: None,
        approval_id: ApprovalId("appr-1".into()),
        request: ApprovalRequest::Permission {
            actor: None,
            call_id: "call-1".into(),
            tool: "bash".into(),
            arguments: serde_json::json!({"command": "echo hi"}),
            surface: "bash".into(),
            values: vec!["echo hi".into()],
            matched_pattern: None,
            origin: "fixture".into(),
            session_patterns: vec![],
            preview: None,
            reason: None,
        },
    }));
    app.key_at(key(KeyCode::Esc), after_abc);
    assert!(!app.has_pending_paste_burst());
    assert_eq!(draft(&mut app), ["› abc"]);

    app.key(with(KeyCode::Char('c'), KeyModifiers::CONTROL));
    let t1 = t0 + Duration::from_secs(1);
    let after_xyz = fast_chars(&mut app, "xyz", t1);
    assert!(app.has_pending_paste_burst());
    app.key_at(with(KeyCode::Char('o'), KeyModifiers::CONTROL), after_xyz);
    assert!(!app.has_pending_paste_burst());
    app.key_at(key(KeyCode::Esc), after_xyz + Duration::from_millis(10));
    assert_eq!(draft(&mut app), ["› xyz"]);

    app.key(with(KeyCode::Char('c'), KeyModifiers::CONTROL));
    app.event(event(EventKind::Extension {
        name: BTW_EVENT.into(),
        data: serde_json::to_value(BtwEvent::Update {
            view: BtwView {
                id: "side-1".into(),
                model: model("fixture", "alpha", vec![ThinkingLevel::Off]),
                thinking: ThinkingLevel::Off,
                messages: vec![],
                busy: false,
                context: None,
                total: TokenUsage::default(),
                notice: None,
            },
            open: false,
        })
        .unwrap(),
    }));
    let t2 = t0 + Duration::from_secs(2);
    let after_btw = fast_chars(&mut app, "btw", t2);
    assert!(app.has_pending_paste_burst());
    app.key_at(with(KeyCode::Char('/'), KeyModifiers::CONTROL), after_btw);
    assert!(!app.has_pending_paste_burst());
    app.key_at(
        with(KeyCode::Char('/'), KeyModifiers::CONTROL),
        after_btw + Duration::from_millis(10),
    );
    assert_eq!(draft(&mut app), ["› btw"]);
}

#[test]
fn cjk_ime_commit_followed_by_enter_submits_without_inserting_newline() {
    let mut app = ready_app(Options::default());
    let t0 = Instant::now();
    let after_two = fast_chars(&mut app, "你好", t0);
    assert!(!app.has_pending_paste_burst());
    app.key_at(key(KeyCode::Enter), after_two + Duration::from_millis(30));
    assert_eq!(
        ops(&mut app),
        [Op::UserInput {
            content: vec![InputContent::Text {
                text: "你好".into(),
            }],
            delivery: InputDelivery::FollowUp,
            client_id: None,
        }]
    );

    let t1 = t0 + Duration::from_secs(1);
    let after_four = fast_chars(&mut app, "你好世界", t1);
    assert!(app.has_pending_paste_burst());
    app.key_at(
        key(KeyCode::Enter),
        after_four + PasteBurst::recommended_active_flush_delay(),
    );
    assert_eq!(
        ops(&mut app),
        [Op::UserInput {
            content: vec![InputContent::Text {
                text: "你好世界".into(),
            }],
            delivery: InputDelivery::FollowUp,
            client_id: None,
        }]
    );
}

#[test]
fn fast_single_char_enter_submits_and_popup_tab_completes() {
    let mut app = ready_app(Options::default());
    let t0 = Instant::now();
    app.key_at(key(KeyCode::Char('y')), t0);
    app.key_at(key(KeyCode::Enter), t0 + Duration::from_millis(2));
    assert_eq!(
        ops(&mut app),
        [Op::UserInput {
            content: vec![InputContent::Text { text: "y".into() }],
            delivery: InputDelivery::FollowUp,
            client_id: None,
        }]
    );

    typed(&mut app, "/thinking ");
    let t1 = t0 + Duration::from_secs(1);
    app.key_at(key(KeyCode::Char('h')), t1);
    app.key_at(key(KeyCode::Tab), t1 + Duration::from_millis(2));
    assert_eq!(draft(&mut app), ["› /thinking high"]);
    assert!(ops(&mut app).is_empty());

    app.key(with(KeyCode::Char('c'), KeyModifiers::CONTROL));
    typed(&mut app, "/thinking ");
    let t2 = t0 + Duration::from_secs(2);
    let after_hi = fast_chars(&mut app, "hi", t2);
    app.key_at(key(KeyCode::Tab), after_hi);
    assert_eq!(draft(&mut app), ["› /thinking high"]);
    assert!(ops(&mut app).is_empty());
}

#[test]
fn shift_enter_after_fast_chars_inserts_newline_without_arming_burst_window() {
    let mut app = ready_app(Options::default());
    let t0 = Instant::now();
    let after_ab = fast_chars(&mut app, "ab", t0);
    app.key_at(with(KeyCode::Enter, KeyModifiers::SHIFT), after_ab);
    assert!(!app.has_pending_paste_burst());
    assert_eq!(draft(&mut app), ["› ab", ""]);

    app.key_at(key(KeyCode::Enter), after_ab + Duration::from_millis(30));
    assert_eq!(
        ops(&mut app),
        [Op::UserInput {
            content: vec![InputContent::Text {
                text: "ab\n".into(),
            }],
            delivery: InputDelivery::FollowUp,
            client_id: None,
        }]
    );
}

#[test]
fn ctrl_jump_and_help_close_bypass_paste_burst_cleanly() {
    let mut app = ready_app(Options::default());
    typed(&mut app, "hello world");
    app.key(key(KeyCode::Home));
    let t0 = Instant::now();
    app.key_at(with(KeyCode::Char(']'), KeyModifiers::CONTROL), t0);
    app.key_at(key(KeyCode::Char('w')), t0 + Duration::from_millis(1));
    app.key_at(key(KeyCode::Char('1')), t0 + Duration::from_millis(2));
    app.key_at(key(KeyCode::Char('2')), t0 + Duration::from_millis(3));
    app.key_at(key(KeyCode::Char('3')), t0 + Duration::from_millis(4));
    assert_eq!(draft(&mut app), ["› hello world"]);
    assert!(app.flush_paste_burst(
        t0 + Duration::from_millis(5) + PasteBurst::recommended_active_flush_delay()
    ));
    assert_eq!(draft(&mut app), ["› hello 123world"]);

    let mut app2 = ready_app(Options::default());
    let t1 = Instant::now();
    app2.key_at(key(KeyCode::Char('?')), t1);
    app2.key_at(key(KeyCode::Char('?')), t1 + Duration::from_millis(50));
    let after_abc = fast_chars(&mut app2, "abc", t1 + Duration::from_millis(52));
    app2.flush_paste_burst(after_abc + PasteBurst::recommended_active_flush_delay());
    assert_eq!(draft(&mut app2), ["› abc"]);
}

#[test]
fn ctrl_alt_7_performs_redo_after_undo() {
    let mut app = ready_app(Options::default());
    typed(&mut app, "one two");
    app.key(with(KeyCode::Char('-'), KeyModifiers::CONTROL));
    assert_eq!(draft(&mut app), ["› one"]);
    app.key(with(
        KeyCode::Char('7'),
        KeyModifiers::CONTROL | KeyModifiers::ALT,
    ));
    assert_eq!(draft(&mut app), ["› one two"]);
}

#[test]
fn queue_hold_renders_pause_reason_and_recovery_command() {
    let mut app = ready_app(Options::default());

    app.event(event(EventKind::QueueUpdated {
        paused: true,
        pause_reason: Some(QueuePauseReason::TurnFailed),
        steering: vec![],
        follow_up: vec![queued("f1", "after failure")],
    }));
    let rows = screen(&mut app).join("\n");
    assert!(
        rows.contains("queue paused after a failed turn") && rows.contains("/queue resume"),
        "expected failure pause banner and recovery hint:\n{rows}"
    );
    assert!(rows.contains("after failure"));

    app.event(event(EventKind::QueueUpdated {
        paused: true,
        pause_reason: Some(QueuePauseReason::User),
        steering: vec![],
        follow_up: vec![queued("f1", "after failure")],
    }));
    let rows = screen(&mut app).join("\n");
    assert!(
        rows.contains("queue paused")
            && !rows.contains("queue paused after a failed turn")
            && rows.contains("/queue resume"),
        "expected user pause banner without failure reason:\n{rows}"
    );

    app.event(event(EventKind::QueueUpdated {
        paused: true,
        pause_reason: None,
        steering: vec![],
        follow_up: vec![],
    }));
    let rows = screen(&mut app).join("\n");
    assert!(
        rows.contains("queue paused") && rows.contains("/queue resume"),
        "expected legacy empty user pause banner:\n{rows}"
    );

    app.event(event(EventKind::QueueUpdated {
        paused: false,
        pause_reason: None,
        steering: vec![],
        follow_up: vec![],
    }));
    let rows = screen(&mut app).join("\n");
    assert!(
        !rows.contains("queue paused") && !rows.contains("/queue resume"),
        "pause banner must clear once unpaused:\n{rows}"
    );
}

#[test]
fn queue_hold_slash_menu_visibility_completion_and_resume_submission() {
    let mut app = ready_app(Options::default());

    typed(&mut app, "/queue");
    let menu_unpaused = screen(&mut app).join("\n");
    assert!(
        menu_unpaused.contains("No matching commands")
            && !menu_unpaused.contains("Resume the paused input queue"),
        "unpaused queue must not list /queue in / menu:\n{menu_unpaused}"
    );
    app.key(with(KeyCode::Char('c'), KeyModifiers::CONTROL));

    app.event(event(EventKind::QueueUpdated {
        paused: true,
        pause_reason: Some(QueuePauseReason::TurnFailed),
        steering: vec![],
        follow_up: vec![queued("f1", "next")],
    }));

    typed(&mut app, "/queue");
    let menu_paused = screen(&mut app).join("\n");
    assert!(
        menu_paused.contains("/queue") && menu_paused.contains("Resume the paused input queue"),
        "paused queue must list /queue in / menu:\n{menu_paused}"
    );
    app.key(with(KeyCode::Char('c'), KeyModifiers::CONTROL));

    typed(&mut app, "/queue r");
    app.key(key(KeyCode::Tab));
    assert_eq!(draft(&mut app), ["› /queue resume"]);
    assert!(ops(&mut app).is_empty());

    app.key(key(KeyCode::Enter));
    assert_eq!(ops(&mut app), [Op::SetQueuePaused { paused: false }]);

    app.paste("/queue resume");
    app.key(key(KeyCode::Enter));
    assert_eq!(ops(&mut app), [Op::SetQueuePaused { paused: false }]);

    for invalid in ["/queue", "/queue extra"] {
        typed(&mut app, invalid);
        app.key(key(KeyCode::Enter));
        assert!(ops(&mut app).is_empty(), "unexpected op for {invalid}");
        assert!(
            screen(&mut app).join("\n").contains("Usage: /queue resume"),
            "expected usage notice for {invalid}"
        );
    }

    app.event(event(EventKind::QueueUpdated {
        paused: false,
        pause_reason: None,
        steering: vec![],
        follow_up: vec![],
    }));
    typed(&mut app, "/queue");
    let menu_resumed = screen(&mut app).join("\n");
    assert!(
        menu_resumed.contains("No matching commands"),
        "/queue must disappear from / menu once resumed:\n{menu_resumed}"
    );
    app.key(with(KeyCode::Char('c'), KeyModifiers::CONTROL));

    app.event(event(EventKind::QueueUpdated {
        paused: true,
        pause_reason: Some(QueuePauseReason::TurnFailed),
        steering: vec![],
        follow_up: vec![queued("f2", "stale")],
    }));
    typed(&mut app, "/new");
    app.key(key(KeyCode::Enter));
    assert!(app.take_switch().is_some());
    let after_switch = screen(&mut app).join("\n");
    assert!(!after_switch.contains("queue paused"));
}
