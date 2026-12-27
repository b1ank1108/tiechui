mod support;

use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui_core::text::Line;
use serde_json::json;
use tiechui_protocol::*;
use tiechui_tui::mentions::Index;
use tiechui_tui::palette::ColorLevel;
use tiechui_tui::resume::{Loaded, Part, Read, Summary};
use tiechui_tui::theme::Theme;
use tiechui_tui::{App, Exit, Options, Target, elapsed};

fn text(lines: &[Line<'_>]) -> Vec<String> {
    lines
        .iter()
        .map(|line| {
            line.spans
                .iter()
                .map(|s| s.content.as_ref())
                .collect::<String>()
                .trim_end()
                .to_owned()
        })
        .collect()
}

fn event(kind: EventKind) -> Event {
    Event {
        submission_id: None,
        thread_id: ThreadId("t".into()),
        epoch: SessionEpoch(0),
        event: kind,
    }
}

fn turn(status: TurnStatus) -> Turn {
    Turn {
        started_at: 0,
        ended_at: None,
        error: None,
        failure: None,
        model: None,
        id: TurnId("turn".into()),
        status,
        items: vec![],
    }
}

fn started(turns: Vec<Turn>) -> EventKind {
    EventKind::ThreadStarted {
        replay: false,
        thread: Thread {
            id: ThreadId("t".into()),
            epoch: SessionEpoch(0),
            turns,
        },
    }
}

fn delta(id: &str, text: &str) -> EventKind {
    EventKind::ItemDelta {
        turn_id: TurnId("turn".into()),
        item_id: ItemId(id.into()),
        delta: text.into(),
    }
}

fn completed(item: KnownItem) -> EventKind {
    EventKind::ItemCompleted {
        turn_id: TurnId("turn".into()),
        item: Item::Known(item),
    }
}

fn options() -> Options {
    Options {
        startup: vec![Op::SetModel {
            provider: "p".into(),
            model: "m".into(),
        }],
        queue_hint: Some("alt+up"),
        ..Options::default()
    }
}

fn app_with(width: usize, options: Options) -> App {
    App::new(Theme::fixture(ColorLevel::TrueColor, false), width, options)
}

fn app() -> App {
    app_with(40, options())
}

/// A thread is started and the initial `SetModel` is drained.
fn ready(width: usize) -> App {
    let mut app = app_with(width, options());
    app.event(event(started(vec![])));
    app.take_submissions();
    app
}

#[test]
fn native_compaction_status_summary_and_resume() {
    let mut app = ready(100);
    app.event(event(EventKind::TurnStarted {
        turn: turn(TurnStatus::InProgress),
    }));
    for (reason, label) in [
        (
            CompactionReason::Manual,
            "• Compacting context (0s • esc to cancel)",
        ),
        (
            CompactionReason::Threshold,
            "• Auto-compacting (0s • esc to cancel)",
        ),
        (
            CompactionReason::Overflow,
            "• Context overflow, compacting (0s • esc to cancel)",
        ),
    ] {
        app.event(event(EventKind::CompactionStarted { reason }));
        let lines = text(&app.live().0).join("\n");
        assert!(lines.contains(label), "{lines}");
    }
    app.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(
        app.take_submissions()
            .iter()
            .any(|submission| matches!(submission.op, Op::Interrupt { .. }))
    );
    let item = KnownItem::Compaction { id: ItemId("checkpoint".into()), summary: "## Goal\nContinue the implementation.\n\n<modified-files>\nsrc/lib.rs\n</modified-files>".into(), tokens_before: 9500, degraded: false };
    app.event(event(completed(item.clone())));
    app.event(event(EventKind::CompactionEnded {
        reason: CompactionReason::Manual,
        aborted: false,
        error: None,
        will_retry: false,
        paused: None,
    }));
    app.event(event(EventKind::TurnCompleted {
        turn: turn(TurnStatus::Completed),
    }));
    let history = text(&app.take_history()).join("\n");
    insta::assert_snapshot!("native_compaction_summary", history);
    app.key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL));
    assert!(
        text(&app.pager_frame(30).unwrap())
            .join("\n")
            .contains("Continue the implementation.")
    );
    let mut resumed = ready(100);
    resumed.event(event(EventKind::ThreadStarted {
        replay: true,
        thread: Thread {
            id: ThreadId("t".into()),
            epoch: SessionEpoch(0),
            turns: vec![Turn {
                started_at: 0,
                ended_at: None,
                error: None,
                failure: None,
                model: None,
                id: TurnId("saved".into()),
                status: TurnStatus::Completed,
                items: vec![Item::Known(item)],
            }],
        },
    }));
    assert_eq!(text(&resumed.take_history()).join("\n"), history);
}

#[test]
fn compaction_progress_degraded_checkpoint_and_pause_are_visible() {
    let mut app = ready(120);
    app.event(event(EventKind::TurnStarted {
        turn: turn(TurnStatus::InProgress),
    }));
    app.event(event(EventKind::CompactionStarted {
        reason: CompactionReason::Threshold,
    }));
    app.event(event(EventKind::CompactionProgress {
        reason: CompactionReason::Threshold,
        phase: tiechui_protocol::CompactionPhase::Summarize,
        retries: 1,
        shrinks: 2,
    }));
    let lines = text(&app.live().0).join("\n");
    assert!(
        lines.contains("Auto-compacting · summarizing · retry 1 · trimmed 2× (0s • esc to cancel)"),
        "{lines}"
    );
    app.event(event(completed(KnownItem::Compaction {
        id: ItemId("checkpoint".into()),
        summary: "Note: 4 earlier messages did not fit.".into(),
        tokens_before: 9500,
        degraded: true,
    })));
    app.event(event(EventKind::CompactionEnded {
        reason: CompactionReason::Threshold,
        aborted: false,
        error: None,
        will_retry: false,
        paused: Some("Automatic compaction paused: still above the threshold.".into()),
    }));
    app.event(event(EventKind::TurnCompleted {
        turn: turn(TurnStatus::Completed),
    }));
    let history = text(&app.take_history()).join("\n");
    assert!(
        history.contains("Compacted context · 9.5k tokens summarized · partial · ctrl+o to view")
            && history.contains("┄┄")
            && history.contains("\n  └ Earlier messages did not fit the summary request."),
        "{history}"
    );
    assert!(
        history.contains("▲ Automatic compaction paused: still above the threshold."),
        "{history}"
    );
}

#[test]
fn retry_wait_pauses_activity_and_resumes_when_request_starts() {
    let at = Instant::now();
    let now = at + Duration::from_secs(400);
    let mut app = ready(100);
    app.event_at(
        event(EventKind::TurnStarted {
            turn: turn(TurnStatus::InProgress),
        }),
        at,
    );
    let waiting = || {
        event(EventKind::RequestRetry {
            turn_id: TurnId("turn".into()),
            attempt: 2,
            max_retries: Some(3),
            delay_ms: Some(4000),
            message: "overloaded".into(),
            failure: None,
        })
    };
    app.event_at(waiting(), at + Duration::from_secs(10));
    // Repeated waiting notifications must not restart the pause.
    app.event_at(waiting(), at + Duration::from_secs(100));
    let lines = text(&app.live_at(now).0).join("\n");
    assert!(
        lines.contains("Retrying request (10s • esc to interrupt)"),
        "{lines}"
    );
    app.event_at(
        event(EventKind::RequestRetry {
            turn_id: TurnId("turn".into()),
            attempt: 2,
            max_retries: Some(3),
            delay_ms: None,
            message: "overloaded".into(),
            failure: None,
        }),
        at + Duration::from_secs(380),
    );
    let lines = text(&app.live_at(now).0).join("\n");
    assert!(!lines.contains("Retrying request"));
    assert!(
        lines.contains("Working (30s • esc to interrupt)"),
        "{lines}"
    );
    app.event_at(waiting(), at + Duration::from_secs(400));
    app.event_at(
        event(EventKind::TurnCompleted {
            turn: turn(TurnStatus::Interrupted),
        }),
        at + Duration::from_secs(700),
    );
    assert!(
        !text(&app.live_at(now).0)
            .join("\n")
            .contains("Retrying request")
    );
}

fn running(width: usize) -> App {
    let mut app = ready(width);
    app.event(event(EventKind::TurnStarted {
        turn: turn(TurnStatus::InProgress),
    }));
    app
}

fn ops(app: &mut App) -> Vec<Op> {
    app.take_submissions().into_iter().map(|s| s.op).collect()
}

fn ids(app: &mut App) -> Vec<(String, Op)> {
    app.take_submissions()
        .into_iter()
        .map(|s| (s.id.0, s.op))
        .collect()
}

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn with(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
    KeyEvent::new(code, modifiers)
}

/// Types like a person: far enough apart that no paste burst is detected.
fn typed(app: &mut App, text: &str) {
    let mut at = Instant::now();
    for c in text.chars() {
        at += Duration::from_millis(50);
        app.key_at(key(KeyCode::Char(c)), at);
    }
}

fn input(text: &str) -> Vec<InputContent> {
    vec![InputContent::Text { text: text.into() }]
}

fn queued(id: &str, text: &str) -> QueuedInput {
    QueuedInput {
        message_id: MessageId(format!("q-{id}")),
        state: QueuedInputState::Queued,
        failure: None,
        target: QueueTarget {
            runtime: DEFAULT_RUNTIME.into(),
            provider: "p".into(),
            model: "m".into(),
            thinking: Some(ThinkingLevel::Off),
            runtime_options: RuntimeOptions::default(),
        },
        submission_id: SubmissionId(id.into()),
        content: input(text),
        client_id: None,
    }
}

fn queue(steering: &[(&str, &str)], follow_up: &[(&str, &str)]) -> Event {
    event(EventKind::QueueUpdated {
        paused: false,
        pause_reason: None,
        steering: steering.iter().map(|(id, t)| queued(id, t)).collect(),
        follow_up: follow_up.iter().map(|(id, t)| queued(id, t)).collect(),
    })
}

fn retracted(inputs: &[(&str, &str)]) -> Event {
    event(EventKind::InputRetracted {
        inputs: inputs.iter().map(|(id, t)| queued(id, t)).collect(),
    })
}

/// The composer rows between its two rules.
fn draft(app: &mut App) -> Vec<String> {
    let (lines, _) = app.live();
    let rules: Vec<usize> = text(&lines)
        .iter()
        .enumerate()
        .filter(|(_, l)| l.starts_with('─'))
        .map(|(i, _)| i)
        .collect();
    text(&lines[rules[0] + 1..rules[1]])
}

fn user(text: &str, delivery: InputDelivery) -> Op {
    Op::UserInput {
        content: input(text),
        delivery,
        client_id: None,
    }
}

fn interrupt() -> Op {
    Op::Interrupt {
        turn_id: TurnId("turn".into()),
    }
}

fn retract(ids: &[&str]) -> Op {
    Op::Retract {
        message_ids: ids.iter().map(|id| MessageId(format!("q-{id}"))).collect(),
    }
}

#[test]
fn streaming_commits_complete_lines_and_holds_open_fences() {
    let mut app = app();
    app.event(event(started(vec![])));
    assert_eq!(
        ops(&mut app),
        [Op::SetModel {
            provider: "p".into(),
            model: "m".into()
        }]
    );
    app.event(event(EventKind::TurnStarted {
        turn: turn(TurnStatus::InProgress),
    }));
    assert!(
        text(&app.live().0)
            .iter()
            .any(|line| line.starts_with("• Working (0s • esc to interrupt)"))
    );
    app.event(event(EventKind::ItemStarted {
        turn_id: TurnId("turn".into()),
        item: Item::Known(KnownItem::AssistantMessage {
            id: ItemId("a".into()),
            text: String::new(),
        }),
    }));
    app.event(event(delta("a", "first line\nsecond")));
    assert_eq!(text(&app.take_history()), ["• first line"]);
    assert_eq!(text(&app.live().0)[0], "  second");
    app.event(event(delta("a", " half\n```rust\nfn main() {}\n")));
    // The fence is still open: its closing border must not reach scrollback yet.
    assert_eq!(text(&app.take_history()), ["  second half"]);
    app.event(event(delta("a", "```\n")));
    assert_eq!(
        text(&app.take_history()),
        ["", "  ▎ rust", "  ▎ fn main() {}"]
    );
    app.event(event(completed(KnownItem::AssistantMessage {
        id: ItemId("a".into()),
        text: "first line\nsecond half\n```rust\nfn main() {}\n```\nend".into(),
    })));
    assert_eq!(text(&app.take_history()), ["", "  end"]);
    app.event(event(completed(KnownItem::ToolCall {
        id: ItemId("c".into()),
        name: "bash".into(),
        arguments: json!({"command": "ls"}),
    })));
    app.event(event(completed(KnownItem::ToolResult {
        id: ItemId("r".into()),
        call_id: ItemId("c".into()),
        output: json!({"content": [{"kind": "text", "text": "a\nb"}], "is_error": false}),
        is_error: false,
        deferred: false,
        total_bytes: None,
    })));
    app.event(event(EventKind::TurnCompleted {
        turn: turn(TurnStatus::Interrupted),
    }));
    assert_eq!(
        text(&app.take_history()),
        [
            "",
            "• Ran ls",
            "  └ a",
            "    b",
            "",
            "× Conversation interrupted - tell the",
            "  model what to do differently.",
        ]
    );
    assert!(!app.running());
}

#[test]
fn resumed_history_replays_and_stale_epochs_are_ignored() {
    let mut app = app();
    let mut history = turn(TurnStatus::Completed);
    history.items = vec![
        Item::Known(KnownItem::UserMessage {
            message_id: None,
            id: ItemId("u".into()),
            content: input("hello"),
            client_id: None,
        }),
        Item::Known(KnownItem::AssistantMessage {
            id: ItemId("a".into()),
            text: "hi".into(),
        }),
    ];
    app.event(event(started(vec![history])));
    let lines = text(&app.take_history());
    assert_eq!(lines[1], "› hello");
    assert_eq!(lines.last().map(String::as_str), Some("• hi"));
    let mut stale = event(EventKind::Error {
        message: "old".into(),
    });
    stale.thread_id = ThreadId("other".into());
    app.event(stale);
    assert!(app.take_history().is_empty());
}

#[test]
fn ctrl_c_clears_then_asks_before_quitting() {
    let mut app = ready(40);
    app.paste("draft");
    let ctrl_c = with(KeyCode::Char('c'), KeyModifiers::CONTROL);
    assert_eq!(app.key(ctrl_c), Exit::Running);
    assert_eq!(draft(&mut app), ["›"]);
    assert_eq!(app.key(ctrl_c), Exit::Running);
    assert!(text(&app.live().0).contains(&"  Press Ctrl+C again to quit".to_owned()));
    assert_eq!(app.key(ctrl_c), Exit::Quit);
    assert_eq!(
        app.key(with(KeyCode::Char('d'), KeyModifiers::CONTROL)),
        Exit::Quit
    );
}

#[test]
fn idle_enter_and_tab_both_submit_and_double_esc_clears() {
    let mut app = ready(40);
    app.paste("hi\r\nthere");
    app.key(key(KeyCode::Enter));
    typed(&mut app, "two");
    app.key(key(KeyCode::Tab));
    assert_eq!(
        ops(&mut app),
        [
            user("hi\nthere", InputDelivery::FollowUp),
            user("two", InputDelivery::FollowUp)
        ]
    );
    typed(&mut app, "keep");
    app.key(key(KeyCode::Esc));
    assert_eq!(draft(&mut app), ["› keep"]);
    app.key(key(KeyCode::Esc));
    assert_eq!(draft(&mut app), ["›"]);
    assert!(ops(&mut app).is_empty());
}

#[test]
fn running_enter_steers_and_tab_queues_a_follow_up() {
    let mut app = running(40);
    typed(&mut app, "steer");
    app.key(key(KeyCode::Enter));
    typed(&mut app, "later");
    app.key(key(KeyCode::Tab));
    typed(&mut app, "alias");
    app.key(with(KeyCode::Enter, KeyModifiers::ALT));
    assert_eq!(
        ops(&mut app),
        [
            user("steer", InputDelivery::Steer),
            user("later", InputDelivery::FollowUp),
            user("alias", InputDelivery::FollowUp),
        ]
    );
}

#[test]
fn retrieval_takes_only_the_newest_follow_up_and_restores_its_exact_draft() {
    let mut app = running(40);
    typed(&mut app, "first");
    app.key(key(KeyCode::Tab));
    app.paste(&"x".repeat(1200));
    app.key(key(KeyCode::Tab));
    let sent = ids(&mut app);
    let (first, second) = (sent[0].0.clone(), sent[1].0.clone());
    app.event(queue(
        &[("s", "steer")],
        &[(&first, "first"), (&second, &"x".repeat(1200))],
    ));
    typed(&mut app, "current");
    app.key(with(KeyCode::Up, KeyModifiers::ALT));
    assert_eq!(ops(&mut app), [retract(&[&second])]);
    app.event(retracted(&[(&second, &"x".repeat(1200))]));
    assert_eq!(draft(&mut app), ["› [Pasted Content 1200 chars]"]);
    app.event(queue(&[("s", "steer")], &[(&first, "first")]));
    app.key(with(KeyCode::Left, KeyModifiers::SHIFT));
    assert_eq!(ops(&mut app), [retract(&[&first])]);
}

#[test]
fn esc_with_steering_interrupts_and_keeps_queue_and_draft() {
    let mut app = running(40);
    app.event(queue(&[("s1", "steer")], &[("f1", "later")]));
    typed(&mut app, "draft");
    app.key(key(KeyCode::Esc));
    assert_eq!(ops(&mut app), [interrupt()]);
    assert_eq!(draft(&mut app), ["› draft"]);
}

#[test]
fn esc_without_steering_retracts_follow_ups_into_the_draft() {
    let mut app = running(40);
    app.event(queue(&[], &[("f1", "one"), ("f2", "two")]));
    typed(&mut app, "draft");
    app.key(key(KeyCode::Esc));
    assert_eq!(ops(&mut app), [retract(&["f1", "f2"]), interrupt()]);
    app.event(retracted(&[("f1", "one"), ("f2", "two")]));
    assert_eq!(draft(&mut app), ["› one", "  two", "  draft"]);
    // Nothing is resent automatically.
    app.event(event(EventKind::TurnCompleted {
        turn: turn(TurnStatus::Interrupted),
    }));
    assert!(ops(&mut app).is_empty());
}

#[test]
fn second_esc_while_interrupting_restores_steering_to_the_draft() {
    let mut app = running(40);
    app.event(queue(&[("s1", "fix it")], &[("f1", "then this")]));
    app.key(key(KeyCode::Esc));
    app.key(key(KeyCode::Esc));
    assert_eq!(ops(&mut app), [interrupt(), retract(&["s1", "f1"])]);
    app.event(retracted(&[("s1", "fix it"), ("f1", "then this")]));
    assert_eq!(draft(&mut app), ["› fix it", "  then this"]);
}

#[test]
fn completion_tab_accepts_before_queueing() {
    let mut app = running(80);
    typed(&mut app, "see @");
    assert!(app.take_index_request().is_some());
    app.set_index(Index::from_paths([
        "src/app.rs".into(),
        "docs/my notes.md".into(),
    ]));
    typed(&mut app, "note");
    finish_search(&mut app);
    app.key(key(KeyCode::Tab));
    assert_eq!(draft(&mut app), ["› see @\"docs/my notes.md\""]);
    assert!(ops(&mut app).is_empty());
    typed(&mut app, "@zzz");
    app.set_index(Index::default());
    // No results: Tab does not submit, Enter sends the original text.
    app.key(key(KeyCode::Tab));
    assert!(ops(&mut app).is_empty());
    app.key(key(KeyCode::Enter));
    assert_eq!(
        ops(&mut app),
        [user("see @\"docs/my notes.md\" @zzz", InputDelivery::Steer)]
    );
}

#[test]
fn large_pastes_collapse_and_expand_on_submit() {
    let mut app = ready(80);
    app.paste("a\nb\nc");
    assert_eq!(draft(&mut app), ["› a", "  b", "  c"]);
    app.key(with(KeyCode::Char('u'), KeyModifiers::CONTROL));
    app.key(with(KeyCode::Char('u'), KeyModifiers::CONTROL));
    app.key(with(KeyCode::Char('u'), KeyModifiers::CONTROL));
    app.key(with(KeyCode::Char('u'), KeyModifiers::CONTROL));
    app.key(with(KeyCode::Char('u'), KeyModifiers::CONTROL));
    assert_eq!(draft(&mut app), ["›"]);
    app.paste("a\r\nb\nc\n");
    app.paste("a\nb\nc\n");
    assert_eq!(
        draft(&mut app),
        ["› [Pasted Content 6 chars][Pasted Content 6 chars #2]"]
    );
    app.key(key(KeyCode::Enter));
    assert_eq!(
        ops(&mut app),
        [user("a\nb\nc\na\nb\nc\n", InputDelivery::FollowUp)]
    );
}

#[test]
fn fast_unbracketed_input_treats_enter_and_tab_as_text() {
    let mut app = ready(80);
    let at = Instant::now();
    for (offset, code) in [
        KeyCode::Char('a'),
        KeyCode::Char('b'),
        KeyCode::Enter,
        KeyCode::Char('c'),
        KeyCode::Tab,
        KeyCode::Char('d'),
    ]
    .into_iter()
    .enumerate()
    {
        app.key_at(key(code), at + Duration::from_millis(offset as u64));
    }
    assert!(ops(&mut app).is_empty());
    app.flush_paste_burst(
        at + Duration::from_millis(6)
            + tiechui_tui::paste_burst::PasteBurst::recommended_active_flush_delay(),
    );
    assert_eq!(draft(&mut app), ["› ab", "  c    d"]);
    app.key_at(key(KeyCode::Enter), at + Duration::from_millis(200));
    assert_eq!(ops(&mut app), [user("ab\nc    d", InputDelivery::FollowUp)]);
}

#[test]
fn history_persists_and_browses_from_an_empty_draft() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state/input-history.jsonl");
    let mut app = app_with(
        40,
        Options {
            history: Some(path.clone()),
            ..options()
        },
    );
    app.event(event(started(vec![])));
    for entry in ["one", "two"] {
        app.paste(entry);
        app.key(key(KeyCode::Enter));
    }
    let mut app = app_with(
        40,
        Options {
            history: Some(path),
            ..options()
        },
    );
    app.event(event(started(vec![])));
    app.key(key(KeyCode::Up));
    assert_eq!(draft(&mut app), ["› two"]);
    app.key(key(KeyCode::Up));
    assert_eq!(draft(&mut app), ["› one"]);
    app.key(key(KeyCode::Down));
    app.key(key(KeyCode::Down));
    assert_eq!(draft(&mut app), ["›"]);
    app.key(key(KeyCode::Up));
    typed(&mut app, "!");
    // Edited recall leaves history mode; Up moves the cursor instead.
    app.key(key(KeyCode::Up));
    assert_eq!(draft(&mut app), ["› two!"]);
}

#[test]
fn recalled_slash_commands_keep_browsing_history() {
    let mut app = ready(60);
    typed(&mut app, "one");
    app.key(key(KeyCode::Enter));
    typed(&mut app, "/statusline");
    app.key(key(KeyCode::Enter));
    app.key(key(KeyCode::Esc));
    app.key(key(KeyCode::Up));
    assert_eq!(draft(&mut app), ["› /statusline"]);
    assert!(
        !text(&app.live().0)
            .iter()
            .any(|r| r.contains("tab complete"))
    );
    app.key(key(KeyCode::Up));
    assert_eq!(draft(&mut app), ["› one"]);
    app.key(key(KeyCode::Down));
    app.key(key(KeyCode::Backspace));
    assert!(
        text(&app.live().0)
            .iter()
            .any(|r| r.contains("tab complete"))
    );
}

#[test]
fn recalled_mentions_and_skills_keep_browsing_history() {
    let mut app = ready(60);
    app.event(event(EventKind::ResourcesUpdated {
        resources: vec![Resource {
            id: "skill:alpha".into(),
            kind: ResourceKind::Skill,
            name: "alpha".into(),
            description: "alpha skill".into(),
            source: Some("user".into()),
            search_terms: vec![],
            manual: false,
            reference: "/skills/alpha/SKILL.md".into(),
            path: Some("/skills/alpha/SKILL.md".into()),
        }],
    }));
    typed(&mut app, "older entry");
    app.key(key(KeyCode::Enter));
    typed(&mut app, "see @zz");
    app.key(key(KeyCode::Esc));
    app.key(key(KeyCode::Enter));
    typed(&mut app, "run $al");
    app.key(key(KeyCode::Esc));
    app.key(key(KeyCode::Enter));

    app.key(key(KeyCode::Up));
    assert_eq!(draft(&mut app), ["› run $al"]);
    app.key(key(KeyCode::Up));
    assert_eq!(draft(&mut app), ["› see @zz"]);
    app.key(key(KeyCode::Up));
    assert_eq!(draft(&mut app), ["› older entry"]);
}

#[test]
fn stash_swaps_drafts_and_restores_after_a_temporary_submit() {
    let mut app = ready(40);
    app.paste("long draft");
    let alt_s = with(KeyCode::Char('s'), KeyModifiers::ALT);
    app.key(alt_s);
    assert_eq!(draft(&mut app), ["›"]);
    assert!(
        text(&app.live().0)
            .iter()
            .any(|l| l.starts_with("  Draft stashed"))
    );
    typed(&mut app, "quick");
    app.key(key(KeyCode::Enter));
    assert_eq!(ops(&mut app), [user("quick", InputDelivery::FollowUp)]);
    assert_eq!(draft(&mut app), ["› long draft"]);
    app.key(alt_s);
    app.key(alt_s);
    assert_eq!(draft(&mut app), ["› long draft"]);
}

#[test]
fn editing_keys_follow_defaults() {
    let mut app = ready(40);
    typed(&mut app, "hello 世界 👍🏽");
    app.key(with(KeyCode::Char('w'), KeyModifiers::CONTROL));
    assert_eq!(draft(&mut app), ["› hello 世界"]);
    app.key(with(KeyCode::Char('a'), KeyModifiers::CONTROL));
    app.key(with(KeyCode::Char('d'), KeyModifiers::ALT));
    assert_eq!(draft(&mut app), ["›  世界"]);
    app.key(with(KeyCode::Char('y'), KeyModifiers::CONTROL));
    assert_eq!(draft(&mut app), ["› hello 世界"]);
    app.key(with(KeyCode::Char('-'), KeyModifiers::CONTROL));
    assert_eq!(draft(&mut app), ["›  世界"]);
    app.key(with(KeyCode::Char(']'), KeyModifiers::CONTROL));
    app.key(key(KeyCode::Char('界')));
    app.key(with(KeyCode::Char('k'), KeyModifiers::CONTROL));
    assert_eq!(draft(&mut app), ["›  世"]);
    app.key(with(KeyCode::Enter, KeyModifiers::SHIFT));
    app.key(with(KeyCode::Char('j'), KeyModifiers::CONTROL));
    assert_eq!(draft(&mut app), ["›  世", "", ""]);
}

#[test]
fn question_mark_on_empty_input_shows_shortcuts() {
    let mut app = ready(80);
    app.key(key(KeyCode::Char('?')));
    let lines = text(&app.live().0);
    let rendered = lines.join("\n");
    assert!(lines.iter().any(|l| l.starts_with("  ctrl+enter")));
    assert!(lines.iter().any(|l| l.starts_with("  alt+s")));
    assert!(lines.iter().any(|l| l.starts_with("  pgup / pgdn")));
    assert!(lines.iter().any(|l| l.starts_with("  alt+< / alt+>")));
    assert!(rendered.contains("ctrl+home / ctrl+end"), "{rendered}");
    assert!(rendered.contains("back to bottom"), "{rendered}");
    assert_eq!(draft(&mut app), ["›"]);
    app.key(key(KeyCode::Esc));
    assert!(!text(&app.live().0).iter().any(|l| l.starts_with("  alt+s")));
    typed(&mut app, "a?");
    assert_eq!(draft(&mut app), ["› a?"]);
}

#[test]
fn ctrl_enter_idle_submits_literally_and_skips_popups() {
    let ctrl_enter = with(KeyCode::Enter, KeyModifiers::CONTROL);
    let mut app = ready(80);
    app.event(event(EventKind::CommandsUpdated {
        commands: vec![CommandInfo {
            name: "status".into(),
            description: "Show status".into(),
            argument_hint: None,
            kind: Default::default(),
        }],
    }));
    app.event(event(EventKind::ResourcesUpdated {
        resources: vec![Resource {
            id: "skill:review".into(),
            kind: ResourceKind::Skill,
            name: "review".into(),
            description: "Review code".into(),
            source: Some("user".into()),
            search_terms: vec![],
            manual: false,
            reference: "/skills/review/SKILL.md".into(),
            path: Some("/skills/review/SKILL.md".into()),
        }],
    }));
    app.set_index(Index::from_paths(["notes target.txt".into()]));

    typed(&mut app, "idle send");
    app.key(with(
        KeyCode::Enter,
        KeyModifiers::CONTROL | KeyModifiers::SHIFT,
    ));
    typed(&mut app, "line two");
    app.key(ctrl_enter);
    assert_eq!(
        ops(&mut app),
        [user("idle send\nline two", InputDelivery::FollowUp)]
    );

    typed(&mut app, "!ls -la");
    app.key(ctrl_enter);
    assert_eq!(
        ops(&mut app),
        [Op::RunShell {
            command: "ls -la".into()
        }]
    );

    typed(&mut app, "/st");
    assert!(screen(&mut app).contains("/statusline"));
    app.key(ctrl_enter);
    assert_eq!(ops(&mut app), [user("/st", InputDelivery::FollowUp)]);

    typed(&mut app, "/status");
    assert!(screen(&mut app).contains("/statusline"));
    app.key(key(KeyCode::Down));
    app.key(ctrl_enter);
    assert_eq!(
        ops(&mut app),
        [Op::RunCommand {
            name: "status".into(),
            arguments: String::new(),
        }]
    );

    typed(&mut app, "check @notes");
    finish_search(&mut app);
    assert!(screen(&mut app).contains("notes target.txt"));
    app.key(ctrl_enter);
    assert_eq!(
        ops(&mut app),
        [user("check @notes", InputDelivery::FollowUp)]
    );
    assert!(!screen(&mut app).contains("notes target.txt"));

    typed(&mut app, "run $rev");
    assert!(screen(&mut app).contains("Review code"));
    app.key(ctrl_enter);
    assert_eq!(ops(&mut app), [user("run $rev", InputDelivery::FollowUp)]);

    app.event(event(EventKind::Extension {
        name: RESOURCE_PICKER_EVENT.into(),
        data: serde_json::to_value(ResourcePickerRequest {
            kind: ResourceKind::Skill,
        })
        .unwrap(),
    }));
    typed(&mut app, "123");
    app.key(ctrl_enter);
    assert_eq!(ops(&mut app), [user("$123", InputDelivery::FollowUp)]);

    typed(&mut app, "@notes");
    finish_search(&mut app);
    assert!(
        screen(&mut app).contains("notes target.txt"),
        "submitting from resource_picker must exit picker mode so file mentions work again"
    );
}

#[test]
fn ctrl_enter_running_empty_queue_interrupts_first_or_ignores_blank() {
    let ctrl_enter = with(KeyCode::Enter, KeyModifiers::CONTROL);
    let mut app = running(60);

    app.key(ctrl_enter);
    assert!(ops(&mut app).is_empty());
    app.paste("   ");
    app.key(ctrl_enter);
    assert!(ops(&mut app).is_empty());

    app.key(with(KeyCode::Char('u'), KeyModifiers::CONTROL));
    typed(&mut app, "!   ");
    app.key(ctrl_enter);
    assert!(ops(&mut app).is_empty());
    assert_eq!(draft(&mut app), ["!"]);

    app.key(with(KeyCode::Char('u'), KeyModifiers::CONTROL));
    app.event(event(EventKind::CommandsUpdated {
        commands: vec![CommandInfo {
            name: "mcp".into(),
            description: "Show MCP servers".into(),
            argument_hint: None,
            kind: Default::default(),
        }],
    }));
    typed(&mut app, "/mcp");
    app.key(ctrl_enter);
    assert_eq!(
        ops(&mut app),
        [Op::RunCommand {
            name: "mcp".into(),
            arguments: String::new(),
        }]
    );

    app.paste("stashed draft");
    app.key(with(KeyCode::Char('s'), KeyModifiers::ALT));
    typed(&mut app, "!echo immediate");
    app.key(ctrl_enter);
    assert_eq!(
        ops(&mut app),
        [
            interrupt(),
            Op::RunShell {
                command: "echo immediate".into()
            },
        ]
    );
    assert_eq!(draft(&mut app), ["› stashed draft"]);

    let mut app = running(60);
    app.paste("saved for later");
    app.key(with(KeyCode::Char('s'), KeyModifiers::ALT));
    app.paste(&"z".repeat(1100));
    app.key(ctrl_enter);
    let sent = ids(&mut app);
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0].1, interrupt());
    assert_eq!(sent[1].1, user(&"z".repeat(1100), InputDelivery::FollowUp));
    assert_eq!(draft(&mut app), ["› saved for later"]);

    let sub_id = sent[1].0.clone();
    app.event(queue(&[], &[(&sub_id, &"z".repeat(1100))]));
    app.key(key(KeyCode::Esc));
    assert_eq!(ops(&mut app), [retract(&[&sub_id])]);
    app.event(retracted(&[(&sub_id, &"z".repeat(1100))]));
    assert_eq!(
        draft(&mut app),
        ["› [Pasted Content 1100 chars]", "  saved for later"]
    );
}

#[test]
fn ctrl_enter_running_non_empty_queue_interrupts_only_and_keeps_draft() {
    let ctrl_enter = with(KeyCode::Enter, KeyModifiers::CONTROL);
    let mut app = running(80);
    app.set_index(Index::from_paths(["notes target.txt".into()]));
    app.event(queue(&[("s1", "first"), ("s2", "second")], &[]));

    typed(&mut app, "keep @notes");
    finish_search(&mut app);
    assert!(screen(&mut app).contains("notes target.txt"));

    app.key(ctrl_enter);
    assert_eq!(ops(&mut app), [interrupt()]);
    assert_eq!(draft(&mut app), ["› keep @notes"]);
    assert!(screen(&mut app).contains("notes target.txt"));
}

fn screen(app: &mut App) -> String {
    let (lines, cursor) = app.live();
    let mut out = text(&lines).join("\n");
    out.push_str(&format!("\n[cursor {cursor:?}]"));
    out
}

fn states(width: usize) -> String {
    let mut shots = Vec::new();
    let mut app = ready(width);
    shots.push(("empty", screen(&mut app)));
    app.paste("first line\nsecond line that is long enough to wrap at forty columns\nthird");
    shots.push(("multi-line", screen(&mut app)));
    let mut app = ready(width);
    app.resize(width, 8);
    for n in 1..=9 {
        if n > 1 {
            app.key(with(KeyCode::Char('j'), KeyModifiers::CONTROL));
        }
        app.paste(&format!("line {n}"));
    }
    for _ in 0..4 {
        app.key(key(KeyCode::Up));
    }
    shots.push(("scroll hints", screen(&mut app)));
    let mut app = running(width);
    app.event(queue(
        &[("s1", "use the second approach")],
        &[("f1", "then run the tests"), ("f2", "a\nb\nc\nd")],
    ));
    shots.push(("queued previews", screen(&mut app)));
    let mut app = ready(width);
    app.set_index(Index::from_paths([
        "src/".into(),
        "src/app.rs".into(),
        "src/apply.rs".into(),
    ]));
    typed(&mut app, "@ap");
    finish_search(&mut app);
    shots.push(("menu open", screen(&mut app)));
    shots
        .into_iter()
        .map(|(name, shot)| format!("== {name}\n{shot}"))
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn composer_states_80() {
    insta::assert_snapshot!(states(80));
}

#[test]
fn composer_states_40() {
    insta::assert_snapshot!(states(40));
}

fn started_item(item: KnownItem) -> Event {
    event(EventKind::ItemStarted {
        turn_id: TurnId("turn".into()),
        item: Item::Known(item),
    })
}

fn call(id: &str, name: &str, arguments: serde_json::Value) -> KnownItem {
    KnownItem::ToolCall {
        id: ItemId(id.into()),
        name: name.into(),
        arguments,
    }
}

fn result(id: &str, text: &str, is_error: bool) -> KnownItem {
    KnownItem::ToolResult {
        id: ItemId(format!("r-{id}")),
        call_id: ItemId(id.into()),
        output: json!({"content": [{"kind": "text", "text": text}], "is_error": is_error}),
        is_error,
        deferred: false,
        total_bytes: None,
    }
}

fn answer(id: &str, text: &str) -> [Event; 2] {
    [
        started_item(KnownItem::AssistantMessage {
            id: ItemId(id.into()),
            text: String::new(),
        }),
        event(completed(KnownItem::AssistantMessage {
            id: ItemId(id.into()),
            text: text.into(),
        })),
    ]
}

#[test]
fn parallel_results_commit_in_call_order_and_reads_merge() {
    let mut app = running(60);
    for (id, name, arguments) in [
        ("c1", "bash", json!({"command": "make"})),
        ("c2", "read", json!({"path": "a.rs"})),
        ("c3", "read", json!({"path": "b.rs"})),
    ] {
        app.event(started_item(call(id, name, arguments.clone())));
        app.event(event(completed(call(id, name, arguments))));
    }
    app.event(event(completed(result("c3", "x", false))));
    app.event(event(completed(result("c2", "x", false))));
    // The command is still running, so nothing after it may reach scrollback.
    assert!(app.take_history().is_empty());
    assert!(
        text(&app.live().0)
            .iter()
            .any(|l| l == "  └ Read a.rs, b.rs")
    );
    app.event(event(completed(result("c1", "built", false))));
    assert_eq!(text(&app.take_history()), ["• Ran make", "  └ built"]);
    for event in answer("a", "Done.") {
        app.event(event);
    }
    assert_eq!(
        text(&app.take_history()),
        [
            "",
            "• Explored",
            "  └ Read a.rs, b.rs",
            "",
            &"─".repeat(60),
            "",
            "• Done."
        ]
    );
}

#[test]
fn worked_for_needs_tools_and_more_than_a_minute() {
    let at = Instant::now();
    let mut app = ready(60);
    let turn_at = |app: &mut App, offset: u64, tools: bool| {
        app.event_at(
            event(EventKind::TurnStarted {
                turn: turn(TurnStatus::InProgress),
            }),
            at,
        );
        if tools {
            app.event(event(completed(call(
                "c",
                "bash",
                json!({"command": "ls"}),
            ))));
            app.event(event(completed(result("c", "x", false))));
        }
        for event in answer(&format!("a{offset}"), "ok") {
            app.event(event);
        }
        app.event_at(
            event(EventKind::TurnCompleted {
                turn: turn(TurnStatus::Completed),
            }),
            at + Duration::from_secs(offset),
        );
        text(&app.take_history())
    };
    assert!(
        !turn_at(&mut app, 60, true)
            .iter()
            .any(|l| l.contains("Worked"))
    );
    assert!(
        !turn_at(&mut app, 300, false)
            .iter()
            .any(|l| l.contains("Worked"))
    );
    let lines = turn_at(&mut app, 61, true);
    assert!(lines.last().unwrap().contains(" Worked for 1m 01s "));
}

#[test]
fn thinking_headings_drive_status_and_titled_summaries_print() {
    let mut app = running(60);
    app.event(started_item(KnownItem::Thinking {
        id: ItemId("t".into()),
        text: String::new(),
    }));
    app.event(event(delta("t", "**Reading the")));
    assert!(
        text(&app.live().0)
            .iter()
            .any(|l| l.starts_with("• Working (0s"))
    );
    app.event(event(delta("t", " parser**\n\nIt drops CR.")));
    assert!(
        text(&app.live().0)
            .iter()
            .any(|l| l.starts_with("• Reading the parser (0s • esc to interrupt)"))
    );
    app.event(event(completed(KnownItem::Thinking {
        id: ItemId("t".into()),
        text: "**Reading the parser**\n\nIt drops CR.".into(),
    })));
    assert_eq!(text(&app.take_history()), ["• It drops CR."]);
    app.event(event(completed(KnownItem::Thinking {
        id: ItemId("u".into()),
        text: "untitled musing".into(),
    })));
    assert!(app.take_history().is_empty());
    app.key(with(KeyCode::Char('t'), KeyModifiers::CONTROL));
    app.event(event(completed(KnownItem::Thinking {
        id: ItemId("v".into()),
        text: "shown now".into(),
    })));
    assert_eq!(text(&app.take_history()), ["", "• shown now"]);
    app.event(started_item(KnownItem::AssistantMessage {
        id: ItemId("a".into()),
        text: String::new(),
    }));
    assert!(
        !text(&app.live().0)
            .iter()
            .any(|l| l.contains("esc to interrupt"))
    );
}

#[test]
fn transcript_pager_shows_everything_expanded_and_closes() {
    let mut app = running(60);
    app.event(event(completed(call(
        "c",
        "bash",
        json!({"command": "seq 5"}),
    ))));
    app.event(event(completed(result("c", "1\n2\n3\n4\n5", false))));
    app.event(event(EventKind::TurnCompleted {
        turn: turn(TurnStatus::Interrupted),
    }));
    let scrollback = text(&app.take_history());
    assert!(scrollback.contains(&"    + 2 lines".to_owned()));
    assert_eq!(
        scrollback
            .iter()
            .filter(|l| l.contains("interrupted"))
            .count(),
        1
    );
    assert!(app.pager_frame(20).is_none());
    app.key(with(KeyCode::Char('o'), KeyModifiers::CONTROL));
    let page = text(&app.pager_frame(20).unwrap());
    assert_eq!(page.len(), 20);
    assert!(page[0].starts_with("── Transcript ──"));
    for row in ["  └ 1", "    5"] {
        assert!(page.contains(&row.to_owned()), "{row}");
    }
    app.key(key(KeyCode::Esc));
    assert!(app.pager_frame(20).is_none());
}

#[test]
fn elapsed_formats_seconds_minutes_and_hours() {
    assert_eq!(elapsed(Duration::from_secs(0)), "0s");
    assert_eq!(elapsed(Duration::from_secs(65)), "1m 05s");
    assert_eq!(elapsed(Duration::from_secs(3723)), "1h 02m 03s");
}

fn history(app: &mut App) -> Vec<String> {
    text(&app.take_history())
}

#[test]
fn the_slash_menu_completes_with_tab_and_runs_with_enter() {
    let mut app = ready(60);
    typed(&mut app, "/st");
    let rows = text(&app.live().0);
    assert!(
        rows.iter().any(|r| r.starts_with("  › /statusline")),
        "{rows:#?}"
    );
    app.key(key(KeyCode::Tab));
    assert_eq!(draft(&mut app), ["› /statusline"]);
    assert!(
        !text(&app.live().0)
            .iter()
            .any(|r| r.contains("tab complete"))
    );
    app.key(with(KeyCode::Backspace, KeyModifiers::NONE));
    app.key(key(KeyCode::Esc));
    assert!(
        !text(&app.live().0)
            .iter()
            .any(|r| r.contains("tab complete"))
    );
    typed(&mut app, "x");
    app.key(with(KeyCode::Backspace, KeyModifiers::NONE));
    assert!(
        text(&app.live().0)
            .iter()
            .any(|r| r.contains("tab complete"))
    );
    app.key(key(KeyCode::Enter));
    assert!(
        text(&app.live().0)
            .iter()
            .any(|r| r.contains("Configure Status Line"))
    );
    assert!(ops(&mut app).is_empty());
}

#[test]
fn module_commands_go_to_the_session_and_paths_stay_messages() {
    let mut app = ready(60);
    app.event(event(EventKind::CommandsUpdated {
        commands: vec![CommandInfo {
            name: "mcp".into(),
            description: "Show MCP servers".into(),
            argument_hint: None,
            kind: Default::default(),
        }],
    }));
    typed(&mut app, "/mcp");
    assert!(
        text(&app.live().0)
            .iter()
            .any(|r| r.contains("Show MCP servers"))
    );
    app.key(key(KeyCode::Enter));
    assert_eq!(
        ops(&mut app),
        [Op::RunCommand {
            name: "mcp".into(),
            arguments: String::new()
        }]
    );
    app.event(event(EventKind::CommandOutput {
        name: "mcp".into(),
        text: "fs · ready · user\n  tools: fs__read".into(),
    }));
    assert_eq!(
        history(&mut app),
        ["• /mcp", "  fs · ready · user", "    tools: fs__read"]
    );
    app.paste("/tmp/build.log is empty");
    app.key(key(KeyCode::Enter));
    assert_eq!(
        ops(&mut app),
        [user("/tmp/build.log is empty", InputDelivery::FollowUp)]
    );
    typed(&mut app, "/trust allow");
    app.key(key(KeyCode::Enter));
    assert_eq!(app.take_trust().as_deref(), Some("allow"));
    typed(&mut app, "/quit");
    assert_eq!(app.key(key(KeyCode::Enter)), Exit::Quit);
}

#[test]
fn shell_drafts_show_a_red_marker_and_run_only_on_idle_enter() {
    let mut app = ready(40);
    typed(&mut app, "!ls -a");
    let (lines, cursor) = app.live();
    let row = lines
        .iter()
        .position(|l| text(std::slice::from_ref(l))[0].starts_with("! ls"))
        .unwrap();
    assert_eq!(
        lines[row].spans[0].style.fg,
        Theme::fixture(ColorLevel::TrueColor, false).error.fg
    );
    assert_eq!(cursor, Some((row, 7)));
    app.key(key(KeyCode::Tab));
    assert!(ops(&mut app).is_empty());
    app.key(key(KeyCode::Enter));
    assert_eq!(
        ops(&mut app),
        [Op::RunShell {
            command: "ls -a".into()
        }]
    );
    let mut busy = running(40);
    typed(&mut busy, "!pwd");
    busy.key(key(KeyCode::Enter));
    assert!(ops(&mut busy).is_empty());
    assert_eq!(draft(&mut busy), ["! pwd"]);
    assert!(
        text(&busy.live().0)
            .iter()
            .any(|r| r.contains("Shell commands run after the current turn"))
    );
}

fn info(provider: &str, levels: Vec<ThinkingLevel>) -> ModelInfo {
    ModelInfo {
        provider: provider.into(),
        id: "flash".into(),
        context_window: 400_000,
        reasoning: true,
        runtime_options: None,
        thinking_levels: levels,
    }
}

#[test]
fn model_and_thinking_pickers_switch_through_the_session() {
    let mut app = ready(60);
    let current = info("ds", vec![ThinkingLevel::Low, ThinkingLevel::High]);
    app.event(event(EventKind::SessionUpdated {
        model: current.clone(),
        thinking: Some(ThinkingLevel::Low),
        runtime_options: None,
        context: None,
        total: TokenUsage::default(),
    }));
    app.event(event(EventKind::ModelsUpdated {
        models: vec![current, info("ds-anthropic", vec![ThinkingLevel::Off])],
    }));
    typed(&mut app, "/model");
    app.key(key(KeyCode::Enter));
    let rows = text(&app.live().0);
    assert!(
        rows.iter().any(|r| r.starts_with("  › 1. flash ✓")
            && r.contains(" ds ")
            && r.contains("400k")
            && r.contains("‹ low ›")),
        "{rows:#?}"
    );
    // ←→ picks the thinking level with the model; an unchanged level is not sent.
    app.key(key(KeyCode::Right));
    app.key(key(KeyCode::Right));
    app.key(key(KeyCode::Enter));
    assert_eq!(
        ops(&mut app),
        [
            Op::SetModel {
                provider: "ds".into(),
                model: "ds/flash".into(),
            },
            Op::SetThinking {
                level: ThinkingLevel::High
            }
        ]
    );
    typed(&mut app, "/model");
    app.key(key(KeyCode::Enter));
    app.key(key(KeyCode::Down));
    app.key(key(KeyCode::Enter));
    assert_eq!(
        ops(&mut app),
        [Op::SetModel {
            provider: "ds-anthropic".into(),
            model: "ds-anthropic/flash".into(),
        }]
    );
    assert_eq!(app.take_model_save().as_deref(), Some("ds-anthropic/flash"));
    typed(&mut app, "/thinking high");
    app.key(key(KeyCode::Enter));
    assert_eq!(
        ops(&mut app),
        [Op::SetThinking {
            level: ThinkingLevel::High
        }]
    );
    assert_eq!(app.take_thinking_save().as_deref(), Some("high"));
    typed(&mut app, "/thinking");
    app.key(key(KeyCode::Enter));
    typed(&mut app, "hi");
    let rows = text(&app.live().0);
    assert!(
        rows.iter()
            .any(|r| r.starts_with("  › 1. high") && r.contains("~16k tokens")),
        "{rows:#?}"
    );
    assert!(!rows.iter().any(|r| r.contains("low ✓")));
    app.key(key(KeyCode::Esc));
    assert!(ops(&mut app).is_empty());
    assert!(!text(&app.live().0).iter().any(|r| r.contains("Thinking")));
    assert!(app.take_model_save().is_none());
    assert!(app.take_thinking_save().is_none());
}

#[test]
fn permissions_offers_the_modes_and_picks_by_digit() {
    let mut app = ready(80);
    app.event(event(EventKind::CommandsUpdated {
        commands: vec![CommandInfo {
            name: "permissions".into(),
            description: "Switch the mode".into(),
            argument_hint: None,
            kind: Default::default(),
        }],
    }));
    typed(&mut app, "/permissions");
    app.key(key(KeyCode::Enter));
    let rows = text(&app.live().0);
    assert!(
        rows.iter().any(|r| r.starts_with("  › 1. rules ✓")),
        "{rows:#?}"
    );
    assert!(rows.iter().any(|r| r.contains("4. show")), "{rows:#?}");
    app.key(key(KeyCode::Char('2')));
    assert_eq!(
        ops(&mut app),
        [Op::RunCommand {
            name: "permissions".into(),
            arguments: "auto".into(),
        }]
    );
    assert_eq!(app.take_permission_mode_save().as_deref(), Some("auto"));
    typed(&mut app, "/permissions yolo");
    app.key(key(KeyCode::Enter));
    assert_eq!(
        ops(&mut app),
        [Op::RunCommand {
            name: "permissions".into(),
            arguments: "yolo".into(),
        }]
    );
    assert_eq!(app.take_permission_mode_save().as_deref(), Some("yolo"));
    for arguments in ["show", "everything"] {
        typed(&mut app, &format!("/permissions {arguments}"));
        app.key(key(KeyCode::Enter));
        assert_eq!(
            ops(&mut app),
            [Op::RunCommand {
                name: "permissions".into(),
                arguments: arguments.into(),
            }]
        );
        assert!(app.take_permission_mode_save().is_none());
    }
}

fn asked(id: &str, request: ApprovalRequest) -> Event {
    event(EventKind::ApprovalRequested {
        turn_id: Some(TurnId("turn".into())),
        approval_id: ApprovalId(id.into()),
        request,
    })
}

fn bash(command: &str) -> ApprovalRequest {
    ApprovalRequest::Permission {
        actor: None,
        call_id: "c".into(),
        tool: "bash".into(),
        arguments: json!({ "command": command }),
        surface: "bash".into(),
        values: vec![command.into(), format!("/bin/{command}")],
        matched_pattern: Some("rm *".into()),
        origin: "user".into(),
        session_patterns: vec!["rm *".into()],
        preview: None,
        reason: None,
    }
}

fn answered(app: &mut App) -> Vec<Op> {
    ops(app)
        .into_iter()
        .filter(|op| matches!(op, Op::ApprovalResponse { .. } | Op::Interrupt { .. }))
        .collect()
}

fn response(id: &str, decision: ApprovalDecision) -> Op {
    Op::ApprovalResponse {
        approval_id: ApprovalId(id.into()),
        turn_id: Some(TurnId("turn".into())),
        decision,
    }
}

#[test]
fn permission_prompts_answer_once_for_the_session_or_with_a_reason() {
    let mut app = running(80);
    app.resize(80, 30);
    app.event(asked("a1", bash("rm -rf build")));
    let rows = text(&app.live().0);
    assert!(
        rows.iter().any(|r| r.starts_with("── Run this command? ")),
        "{rows:#?}"
    );
    assert_eq!(
        rows.iter().filter(|r| r.contains("rm -rf build")).count(),
        1
    );
    assert!(rows.iter().any(|r| r.trim() == "$ rm -rf build"));
    assert!(!rows.iter().any(|r| r.contains("Working")));
    assert!(
        !rows.iter().any(|r| r.trim_end() == "›"),
        "the composer gives way"
    );
    app.key(key(KeyCode::Char('2')));
    assert_eq!(
        answered(&mut app),
        [response(
            "a1",
            ApprovalDecision::AllowSession {
                both_directions: false
            }
        )]
    );
    app.event(event(EventKind::ApprovalRequested {
        turn_id: Some(TurnId("side-3".into())),
        approval_id: ApprovalId("a-side".into()),
        request: bash("rm -rf side-tmp"),
    }));
    app.key(key(KeyCode::Esc));
    assert_eq!(
        answered(&mut app),
        [Op::ApprovalResponse {
            approval_id: ApprovalId("a-side".into()),
            turn_id: Some(TurnId("side-3".into())),
            decision: ApprovalDecision::Deny {
                reason: Some("Approval cancelled.".into()),
            },
        }]
    );
    assert!(text(&app.live().0).iter().any(|r| r.trim_end() == "›"));

    app.event(asked("a2", bash("rm -rf dist")));
    app.key(key(KeyCode::Up));
    app.key(key(KeyCode::Enter));
    let (lines, cursor) = app.live();
    let rows = text(&lines);
    let at = rows
        .iter()
        .position(|r| r.trim() == "Tell the agent what to do instead")
        .unwrap();
    assert_eq!(cursor, Some((at + 1, 4)));
    typed(&mut app, "use trash");
    app.paste(" instead\n");
    app.key(key(KeyCode::Enter));
    assert_eq!(
        answered(&mut app),
        [response(
            "a2",
            ApprovalDecision::Deny {
                reason: Some("use trash instead".into())
            }
        )]
    );

    app.event(asked("a3", bash("rm -rf out")));
    app.key(key(KeyCode::Esc));
    assert_eq!(
        answered(&mut app),
        [
            response(
                "a3",
                ApprovalDecision::Deny {
                    reason: Some("Approval cancelled.".into())
                }
            ),
            Op::Interrupt {
                turn_id: TurnId("turn".into())
            },
        ]
    );
}

#[test]
fn waiting_for_an_answer_pauses_the_turn_timer() {
    let at = Instant::now();
    let mut app = ready(60);
    app.event_at(
        event(EventKind::TurnStarted {
            turn: turn(TurnStatus::InProgress),
        }),
        at,
    );
    app.event(event(completed(call(
        "c",
        "bash",
        json!({"command": "ls"}),
    ))));
    app.event_at(asked("a1", bash("ls")), at + Duration::from_secs(10));
    app.event_at(
        event(EventKind::ApprovalResolved {
            approval_id: ApprovalId("a1".into()),
        }),
        at + Duration::from_secs(300),
    );
    app.event(event(completed(result("c", "x", false))));
    app.event_at(
        event(EventKind::TurnCompleted {
            turn: turn(TurnStatus::Completed),
        }),
        at + Duration::from_secs(320),
    );
    let lines = text(&app.take_history());
    assert!(!lines.iter().any(|l| l.contains("Worked")), "{lines:#?}");
}

#[test]
fn elicitation_forms_validate_and_send_typed_content() {
    let mut app = running(80);
    app.resize(80, 30);
    let request = json!({
        "mode": "form",
        "message": "Who is deploying?",
        "requestedSchema": {
            "type": "object",
            "properties": {
                "confirm": {"type": "boolean", "title": "Confirm"},
                "name": {"type": "string", "title": "Name", "description": "Your login"},
            },
            "required": ["name"],
        },
    });
    app.event(asked(
        "e1",
        ApprovalRequest::Elicitation {
            server: "deploy".into(),
            request,
        },
    ));
    let rows = text(&app.live().0);
    assert!(
        rows.iter().any(|r| r.trim() == "Server: deploy"),
        "{rows:#?}"
    );
    assert!(rows.iter().any(|r| r.trim() == "1/2 · Confirm"));
    app.key(key(KeyCode::Enter));
    app.key(key(KeyCode::Enter));
    let rows = text(&app.live().0);
    assert!(
        rows.iter()
            .any(|r| r.contains("Answer required fields before submitting.")),
        "{rows:#?}"
    );
    assert!(rows.iter().any(|r| r.trim() == "2/2 · Name (required)"));
    typed(&mut app, "ana");
    app.key(key(KeyCode::Enter));
    assert_eq!(
        answered(&mut app),
        [response(
            "e1",
            ApprovalDecision::Accept {
                content: Some(json!({"confirm": true, "name": "ana"}))
            }
        )]
    );
    app.event(asked(
        "e2",
        ApprovalRequest::Elicitation {
            server: "deploy".into(),
            request: json!({"message": "Continue?", "requestedSchema": {"type": "object", "properties": {}}}),
        },
    ));
    assert!(
        text(&app.live().0)
            .iter()
            .any(|r| r.contains("2. Deny  Decline this request and continue"))
    );
    app.key(key(KeyCode::Char('2')));
    assert_eq!(
        answered(&mut app),
        [response("e2", ApprovalDecision::Decline)]
    );
}

#[test]
fn prompt_layouts() {
    let mut shots = Vec::new();
    for (width, height) in [(80, 30), (44, 16)] {
        let mut app = running(width);
        app.resize(width, height);
        app.event(asked(
            "w",
            ApprovalRequest::Permission {
            actor: None,
                call_id: "c".into(),
                tool: "edit".into(),
                arguments: json!({"path": "src/lib.rs", "edits": [{"oldText": "a\nb", "newText": "c"}]}),
                surface: "path_write".into(),
                values: vec!["/repo/src/lib.rs".into()],
                matched_pattern: None,
                origin: "builtin".into(),
                session_patterns: vec!["/repo/src/*".into()],
                preview: None,
                reason: None,
            },
        ));
        shots.push(format!("{width}x{height}\n{}", screen(&mut app)));
    }
    insta::assert_snapshot!(shots.join("\n\n"));
}

fn questions() -> ApprovalRequest {
    ApprovalRequest::Questions { questions: serde_json::from_value(json!([
        {"id":"plan","header":"Plan","question":"Which implementation should we use?","options":[
            {"label":"Small change (Recommended)","description":"Keep the current interface and fix the behavior."},
            {"label":"Redesign","description":"Replace the interface with a larger design."}]},
        {"id":"notes","header":"Details","question":"What else should we consider?"}
    ])).expect("valid questions") }
}

#[test]
fn ask_keeps_drafts_edits_text_and_requires_explicit_submission() {
    let mut app = running(80);
    app.event(asked("q", questions()));
    assert!(!screen(&mut app).contains("✓"));
    app.key(key(KeyCode::Tab));
    typed(&mut app, "abcd");
    app.key(key(KeyCode::Left));
    typed(&mut app, "!");
    app.key(with(KeyCode::Char('n'), KeyModifiers::CONTROL));
    typed(&mut app, "free text");
    app.key(with(KeyCode::Char('p'), KeyModifiers::CONTROL));
    assert!(screen(&mut app).contains("abc!d"));
    assert!(!screen(&mut app).contains("✓"));
    app.key(key(KeyCode::Enter));
    assert!(screen(&mut app).contains("free text"));
    app.key(key(KeyCode::Enter));
    assert_eq!(
        answered(&mut app),
        [response(
            "q",
            ApprovalDecision::Accept {
                content: Some(json!({"answers":{
                    "plan":{"answers":["Small change (Recommended)","user_note: abc!d"]},
                    "notes":{"answers":["user_note: free text"]}
                }}))
            }
        )]
    );
}

#[test]
fn ask_uncommitted_choices_and_notes_are_empty_until_proceed() {
    let mut app = running(80);
    app.event(asked("q", questions()));
    app.key(key(KeyCode::Char('3')));
    typed(&mut app, "hjkl 123 ");
    app.key(with(KeyCode::Char('n'), KeyModifiers::CONTROL));
    app.key(key(KeyCode::Enter));
    assert!(screen(&mut app).contains("Submit anyway?"));
    app.key(key(KeyCode::Down));
    app.key(key(KeyCode::Enter));
    assert!(screen(&mut app).contains("hjkl 123"));
    assert!(answered(&mut app).is_empty());
    app.key(with(KeyCode::Char('n'), KeyModifiers::CONTROL));
    app.key(key(KeyCode::Enter));
    app.key(key(KeyCode::Enter));
    assert_eq!(
        answered(&mut app),
        [response(
            "q",
            ApprovalDecision::Accept {
                content: Some(json!({"answers":{
                    "plan":{"answers":[]}, "notes":{"answers":[]}
                }}))
            }
        )]
    );
}

#[test]
fn ask_escape_clears_notes_before_interrupting_and_paste_controls_are_not_navigation() {
    let mut app = running(80);
    app.event(asked("q", questions()));
    app.paste("hjkl 123 \x1b[A\x0e");
    assert!(screen(&mut app).contains("1 of 2"));
    app.key(key(KeyCode::Esc));
    assert!(answered(&mut app).is_empty());
    assert!(!screen(&mut app).contains("hjkl 123"));
    assert!(screen(&mut app).contains("tab add note"));
    app.key(key(KeyCode::Esc));
    assert_eq!(
        answered(&mut app),
        [
            response("q", ApprovalDecision::Cancel),
            Op::Interrupt {
                turn_id: TurnId("turn".into())
            }
        ]
    );
}

#[test]
fn ask_confirmation_escape_and_backspace_return_to_unanswered_but_ctrl_c_interrupts() {
    for back in [KeyCode::Esc, KeyCode::Backspace] {
        let mut app = running(80);
        app.event(asked("q", questions()));
        app.key(key(KeyCode::Right));
        typed(&mut app, "committed note");
        app.key(key(KeyCode::Enter));
        assert!(screen(&mut app).contains("Submit anyway?"));
        app.key(key(back));
        assert!(screen(&mut app).contains("1 of 2"));
        assert!(answered(&mut app).is_empty());
        app.key(key(KeyCode::Right));
        app.key(key(KeyCode::Enter));
        app.key(with(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert_eq!(
            answered(&mut app),
            [
                response("q", ApprovalDecision::Cancel),
                Op::Interrupt {
                    turn_id: TurnId("turn".into())
                }
            ]
        );
    }
    let mut app = running(80);
    app.event(asked("q", questions()));
    app.key(key(KeyCode::Right));
    app.key(key(KeyCode::Esc));
    assert_eq!(answered(&mut app).len(), 2, "free text Escape interrupts");
}

#[test]
fn ask_escape_clears_visible_notes_even_when_options_have_focus() {
    let mut app = running(80);
    app.event(asked("q", questions()));
    app.key(key(KeyCode::Char('3')));
    app.paste("keep this note");
    app.key(key(KeyCode::Up));
    let display = screen(&mut app);
    assert!(display.contains("keep this note"));
    assert!(display.contains("←→ question"));
    assert!(display.contains("tab/esc clear note"));
    assert!(!display.contains("esc interrupt"));
    app.key(key(KeyCode::Esc));
    assert!(answered(&mut app).is_empty());
    assert!(!screen(&mut app).contains("keep this note"));
    assert!(screen(&mut app).contains("tab add note"));
}

#[test]
fn ask_layouts() {
    let mut shots = vec![];
    for light in [false, true] {
        for (width, height) in [(80, 30), (40, 30), (40, 10)] {
            let mut app = App::new(
                Theme::fixture(ColorLevel::TrueColor, light),
                width,
                Options::default(),
            );
            app.resize(width, height);
            app.event(event(started(vec![])));
            app.event(asked("q", questions()));
            app.key(key(KeyCode::Down));
            shots.push(format!(
                "{width}x{height} light={light}\n{}",
                support::dump(&app.live().0)
            ));
            app.key(key(KeyCode::Char('3')));
            typed(&mut app, "Keep my draft");
            shots.push(format!("notes\n{}", support::dump(&app.live().0)));
            app.key(with(KeyCode::Char('n'), KeyModifiers::CONTROL));
            app.key(key(KeyCode::Enter));
            shots.push(format!("confirmation\n{}", support::dump(&app.live().0)));
        }
    }
    insta::assert_snapshot!(shots.join("\n\n"));
}

#[test]
fn ask_records_render_answers_notes_and_argument_fallbacks() {
    use tiechui_tui::tools::{Tool, View, render};
    let arguments = json!({"questions":[
        {"id":"plan","question":"Which implementation should we use?","options":[]},
        {"id":"details","question":"Anything else?"},
        {"id":"skipped","question":"Should this stay unanswered?"}
    ]});
    let mut shots = vec![];
    for light in [false, true] {
        for width in [40, 80] {
            let theme = Theme::fixture(ColorLevel::TrueColor, light);
            for status in ["submitted", "cancelled", "error"] {
                let mut tool =
                    Tool::new("q".into(), "request_user_input".into(), arguments.clone());
                tool.error = status != "submitted";
                tool.output = Some(if status == "submitted" {
                    json!({"details":{"kind":"ask","questions":arguments["questions"],"status":"submitted","response":{"answers":{
                        "plan":{"answers":["Small change (Recommended)","user_note: Preserve the existing interface and its documentation."]},
                        "details":{"answers":["user_note: A free-text answer"]},"skipped":{"answers":[]}
                    }}}})
                } else {
                    json!({"content":[{"kind":"text","text":if status == "cancelled" {"Operation aborted"} else {"request_user_input requires interactive TUI mode."}}],"is_error":true})
                });
                let lines = render(&[tool], width, &theme, View::History);
                let visible = text(&lines).join("\n");
                assert!(visible.contains(if status == "submitted" {
                    "Questions 2/3 answered"
                } else {
                    "Questions 0/3 answered"
                }));
                assert!(!visible.contains("user_note:"));
                if status == "cancelled" {
                    assert!(visible.contains("(interrupted)"));
                }
                shots.push(format!(
                    "{width} light={light} {status}\n{}",
                    support::dump(&lines)
                ));
            }
        }
    }
    insta::assert_snapshot!(shots.join("\n\n"));
}

#[test]
fn retry_is_a_control_command_with_no_arguments_and_separate_countdown() {
    let mut app = ready(100);
    typed(&mut app, "/retry now");
    app.key(key(KeyCode::Enter));
    assert!(ops(&mut app).is_empty());
    assert!(screen(&mut app).contains("Usage: /retry"));
    typed(&mut app, "/retry");
    app.key(key(KeyCode::Enter));
    assert_eq!(ops(&mut app), [Op::Retry]);
    app.event(event(EventKind::TurnStarted {
        turn: turn(TurnStatus::InProgress),
    }));
    app.event(event(EventKind::RequestRetry {
        turn_id: TurnId("turn".into()),
        attempt: 1,
        max_retries: Some(3),
        delay_ms: Some(30_000),
        message: "busy".into(),
        failure: None,
    }));
    let display = screen(&mut app);
    assert!(display.contains("Retrying request"));
    assert!(display.contains("Retry 1/3 in 30s · Esc cancel · /retry now"));
    app.event(event(EventKind::RetryAvailable { available: true }));
    app.event(event(EventKind::TurnCompleted {
        turn: turn(TurnStatus::Interrupted),
    }));
    assert!(screen(&mut app).contains("/retry retry the failed request"));
    typed(&mut app, "x");
    assert!(!screen(&mut app).contains("/retry retry the failed request"));
}

/// Another session's thread, as a host switch starts it.
fn thread(id: &str, epoch: u64) -> Event {
    Event {
        submission_id: None,
        thread_id: ThreadId(id.into()),
        epoch: SessionEpoch(epoch),
        event: EventKind::ThreadStarted {
            replay: false,
            thread: Thread {
                id: ThreadId(id.into()),
                epoch: SessionEpoch(epoch),
                turns: vec![],
            },
        },
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("the clock is after 1970")
        .as_millis() as u64
}

fn summary_at(
    now: u64,
    id: &str,
    cwd: &str,
    first: &str,
    modified_ago: u64,
    created_ago: u64,
) -> Summary {
    Summary {
        path: format!("/sessions/{id}.jsonl").into(),
        id: id.into(),
        cwd: cwd.into(),
        created_at: now - created_ago * 60_000,
        modified: now - modified_ago * 60_000,
        first_message: first.into(),
        text: format!("{first} answer about {id}"),
        runtime: None,
        worktree: false,
    }
}

fn summary(id: &str, cwd: &str, first: &str, modified_ago: u64, created_ago: u64) -> Summary {
    summary_at(now_ms(), id, cwd, first, modified_ago, created_ago)
}

/// The picker's screen, each row without trailing blanks.
fn page(app: &mut App, rows: usize) -> Vec<String> {
    text(&app.pager_frame(rows).expect("the picker is open"))
        .into_iter()
        .map(|line| line.trim_end().to_owned())
        .collect()
}

fn reads(app: &mut App) -> (u64, Vec<Read>) {
    let batch = app.take_reads().expect("reads");
    (batch.generation, batch.reads)
}

fn sessions_at(now: u64) -> Vec<Summary> {
    vec![
        summary_at(now, "a1", "/work/app", "fix the login form", 5, 3 * 1440),
        summary_at(now, "b2", "/work/app", "write release notes", 120, 2),
    ]
}

fn sessions() -> Vec<Summary> {
    sessions_at(now_ms())
}

#[test]
fn resume_picker_filters_sorts_and_switches_to_the_chosen_session() {
    // Listed before the picker opens: its dates are relative to that moment.
    let listed = sessions();
    let mut everywhere = sessions();
    everywhere.push(summary("c3", "/elsewhere", "tune the build", 1, 1));
    let mut app = ready(100);
    typed(&mut app, "/resume");
    app.key(key(KeyCode::Enter));
    let (generation, asked) = reads(&mut app);
    assert_eq!(asked, [Read::List { all: false }]);
    assert!(page(&mut app, 20).contains(&"  Loading sessions…".to_owned()));
    app.loaded(
        generation,
        Loaded::List {
            all: false,
            sessions: Ok(listed),
        },
    );
    // The list row that starts with `title`, not the preview beside it.
    let at = |rows: &[String], title: &str| {
        rows.iter()
            .position(|r| r.trim_start().trim_start_matches("› ").starts_with(title))
    };
    let row = |rows: &[String], title: &str| {
        at(rows, title)
            .map(|index| rows[index].clone())
            .unwrap_or_default()
    };
    let rows = page(&mut app, 20);
    assert!(rows[0].starts_with("── Resume ") && rows[0].ends_with(" 2 sessions ──"));
    assert!(
        rows[1].ends_with("Scope This folder  All    Sort Updated  Created"),
        "{rows:#?}"
    );
    let first = at(&rows, "fix the login form").unwrap_or_default();
    assert!(
        rows[first].starts_with("  › fix the login form") && rows[first].contains("5m ago  │"),
        "{rows:#?}"
    );
    assert!(row(&rows, "write release notes").starts_with("    write"));
    assert!(rows.iter().any(|r| r.ends_with("1 / 2")));

    typed(&mut app, "release");
    let rows = page(&mut app, 20);
    assert!(row(&rows, "write release notes").starts_with("  › "));
    assert!(!rows.iter().any(|r| r.contains("login")));
    typed(&mut app, " missing");
    assert!(page(&mut app, 20).contains(&"  No matching sessions".to_owned()));
    app.key(key(KeyCode::Esc));
    assert!(row(&page(&mut app, 20), "fix the login form").starts_with("  › "));

    app.key(key(KeyCode::Tab));
    app.key(key(KeyCode::Right));
    let rows = page(&mut app, 20);
    assert!(
        rows[1].ends_with("Sort Updated  Created") && !rows[1].contains('●'),
        "{rows:#?}"
    );
    assert!(
        at(&rows, "write release notes") < at(&rows, "fix the login form"),
        "newest created first"
    );
    assert!(
        row(&rows, "fix the login form").starts_with("  › "),
        "the selection stays"
    );
    app.key(key(KeyCode::Down));
    app.key(key(KeyCode::Tab));
    app.key(key(KeyCode::Right));
    let (_, asked) = reads(&mut app);
    assert_eq!(
        asked,
        [
            Read::Preview("/sessions/a1.jsonl".into()),
            Read::Preview("/sessions/b2.jsonl".into()),
            Read::List { all: true }
        ],
        "each selected session's conversation is asked for once"
    );
    app.loaded(
        generation - 1,
        Loaded::List {
            all: true,
            sessions: Ok(vec![]),
        },
    );
    app.loaded(
        generation,
        Loaded::List {
            all: true,
            sessions: Ok(everywhere),
        },
    );
    let rows = page(&mut app, 20);
    let chosen = at(&rows, "tune the build").unwrap_or_default();
    assert!(
        rows[chosen].starts_with("  › tune the build")
            && rows[chosen].contains("elsewhere · 1m ago  │"),
        "{rows:#?}"
    );

    app.key(key(KeyCode::Enter));
    assert!(app.pager_frame(20).is_none());
    assert_eq!(
        app.take_switch(),
        Some((Target::Resume("/sessions/c3.jsonl".into()), SessionEpoch(1)))
    );
    app.loaded(
        generation,
        Loaded::List {
            all: false,
            sessions: Ok(vec![]),
        },
    );
    app.opened(
        "/elsewhere".into(),
        Default::default(),
        true,
        vec!["config: odd".into()],
    );
    assert!(
        ops(&mut app).is_empty(),
        "nothing is sent before the next thread starts"
    );
    app.event(thread("c3", 1));
    app.event(event(EventKind::Error {
        message: "from the old session".into(),
    }));
    let history = text(&app.take_history()).join("\n");
    assert!(history.contains("config: odd"), "{history}");
    assert!(!history.contains("old session"));
    assert_eq!(
        app.thread().map(|(id, epoch)| (id.0.as_str(), epoch.0)),
        Some(("c3", 1))
    );
    assert_eq!(app.cwd(), std::path::Path::new("/elsewhere"));
}

#[test]
fn startup_picker_previews_read_only_and_leaving_starts_a_new_session() {
    let listed = sessions();
    let mut app = app_with(
        80,
        Options {
            pick: true,
            ..options()
        },
    );
    let (generation, _) = reads(&mut app);
    app.loaded(
        generation,
        Loaded::List {
            all: false,
            sessions: Ok(listed),
        },
    );
    let (_, asked) = reads(&mut app);
    assert_eq!(asked, [Read::Preview("/sessions/a1.jsonl".into())]);
    let rows = page(&mut app, 20);
    assert!(rows.iter().any(|r| r.contains("esc start new")));
    assert!(
        rows.contains(&"  Loading conversation…".to_owned()),
        "{rows:#?}"
    );
    app.loaded(
        generation,
        Loaded::Preview {
            path: "/sessions/a1.jsonl".into(),
            parts: Ok(vec![
                Part::User("fix the login form".into()),
                Part::Call {
                    name: "read".into(),
                    arguments: json!({"path": "src/login.rs"}),
                },
                Part::Output("ok".into()),
                Part::Assistant("Done: **validated** the email.".into()),
            ]),
        },
    );
    let rows = page(&mut app, 30);
    for expected in [
        "  │ 1. fix the login form",
        "  • Done: validated the email.",
        "  ctrl+t to view full conversation",
    ] {
        assert!(rows.contains(&expected.to_owned()), "{expected}: {rows:#?}");
    }
    assert!(
        rows.iter()
            .any(|r| r.contains("Preview") && r.ends_with("1 turn · created 3d ago ──")),
        "{rows:#?}"
    );
    assert!(
        !rows
            .iter()
            .any(|r| r.contains("src/login.rs") || r.ends_with(" ok")),
        "tool arguments and output stay out of the preview: {rows:#?}"
    );
    app.key(with(KeyCode::Char('t'), KeyModifiers::CONTROL));
    assert!(app.take_reads().is_none(), "the preview is reused");
    let rows = page(&mut app, 20);
    assert!(
        rows[0].starts_with("── Transcript · fix the login form "),
        "{rows:#?}"
    );
    assert!(
        rows.contains(&"› fix the login form".to_owned()),
        "{rows:#?}"
    );
    assert!(rows.contains(&"• Done: validated the email.".to_owned()));
    assert!(
        rows.contains(&"◦ Read src/login.rs".to_owned()),
        "{rows:#?}"
    );
    assert!(rows.contains(&"  ok".to_owned()), "{rows:#?}");
    app.key(key(KeyCode::Esc));
    app.key(key(KeyCode::Esc));
    assert!(app.pager_frame(20).is_none());
    assert_eq!(app.take_switch(), Some((Target::New, SessionEpoch(0))));
    app.opened("/work/app".into(), Default::default(), true, vec![]);
    app.event(thread("n1", 0));
    typed(&mut app, "hi");
    app.key(key(KeyCode::Enter));
    assert_eq!(
        ops(&mut app),
        [
            Op::SetModel {
                provider: "p".into(),
                model: "m".into(),
            },
            user("hi", InputDelivery::FollowUp)
        ],
        "the command line's settings reach the new session, then the input"
    );
}

#[test]
fn new_keeps_the_model_and_reload_reopens_the_session() {
    let mut app = ready(60);
    app.event(event(EventKind::SessionUpdated {
        model: info("ds", vec![ThinkingLevel::Off, ThinkingLevel::High]),
        thinking: Some(ThinkingLevel::High),
        runtime_options: None,
        context: None,
        total: TokenUsage::default(),
    }));
    typed(&mut app, "/new");
    app.key(key(KeyCode::Enter));
    assert_eq!(app.take_switch(), Some((Target::New, SessionEpoch(1))));
    app.opened("/work".into(), Default::default(), true, vec![]);
    app.event(thread("t2", 1));
    assert_eq!(
        ops(&mut app),
        [
            Op::SetModel {
                provider: "ds".into(),
                model: "ds/flash".into(),
            },
            Op::SetThinking {
                level: ThinkingLevel::High
            }
        ]
    );
    typed(&mut app, "/reload");
    app.key(key(KeyCode::Enter));
    assert_eq!(app.take_switch(), Some((Target::Reload, SessionEpoch(2))));
}

fn updated(thread: &str, epoch: u64) -> Event {
    Event {
        thread_id: ThreadId(thread.into()),
        epoch: SessionEpoch(epoch),
        ..event(EventKind::SessionUpdated {
            model: info("ds", vec![ThinkingLevel::Off, ThinkingLevel::High]),
            thinking: Some(ThinkingLevel::High),
            runtime_options: None,
            context: None,
            total: TokenUsage::default(),
        })
    }
}

#[test]
fn session_header_heads_each_opened_session() {
    let mut shots = Vec::new();
    for width in [100, 50] {
        let mut app = app_with(
            width,
            Options {
                banner: true,
                cwd: "/home/u/work".into(),
                home: Some("/home/u".into()),
                ..options()
            },
        );
        let mut history = turn(TurnStatus::Completed);
        history.items = vec![Item::Known(KnownItem::UserMessage {
            message_id: None,
            id: ItemId("u".into()),
            content: input("hello"),
            client_id: None,
        })];
        app.event(event(started(vec![history])));
        assert!(
            app.take_history().is_empty(),
            "history waits for the header"
        );
        app.event(updated("t", 0));
        shots.push(text(&app.take_history()).join("\n"));
    }
    insta::assert_snapshot!("session_header", shots.join("\n\n"));

    let mut app = app_with(
        60,
        Options {
            banner: true,
            ..options()
        },
    );
    app.event(event(started(vec![])));
    app.event(updated("t", 0));
    app.take_history();
    typed(&mut app, "/new");
    app.key(key(KeyCode::Enter));
    app.take_switch();
    app.event(thread("t2", 1));
    app.event(updated("t2", 1));
    assert!(
        text(&app.take_history())[0].starts_with("╭"),
        "/new prints it again"
    );
    typed(&mut app, "/reload");
    app.key(key(KeyCode::Enter));
    app.take_switch();
    app.event(thread("t2", 2));
    app.event(updated("t2", 2));
    assert!(
        !text(&app.take_history())
            .iter()
            .any(|row| row.starts_with("╭")),
        "/reload keeps the session and its header"
    );

    // Anything but the session report releases a waiting header with what is known.
    let mut app = app_with(
        60,
        Options {
            banner: true,
            ..options()
        },
    );
    app.event(event(started(vec![])));
    app.event(event(EventKind::Error {
        message: "boom".into(),
    }));
    let rows = text(&app.take_history());
    assert!(rows.iter().any(|r| r.contains("no model")));
    assert!(rows.last().is_some_and(|r| r.contains("boom")));
}

#[test]
fn resume_layouts() {
    let mut shots = Vec::new();
    for (width, rows, all) in [
        (120, 16, false),
        (120, 16, true),
        (88, 16, false),
        (40, 9, false),
    ] {
        let now = now_ms();
        let mut listed = sessions_at(now);
        listed.push(summary_at(
            now,
            "c3",
            "/work/app",
            "resume 界面还要美化一下，现在有点乱，标题很长的时候要按显示宽度截断",
            300,
            400,
        ));
        let all_listed: Vec<Summary> = listed
            .iter()
            .cloned()
            .chain([summary_at(
                now,
                "d4",
                "/elsewhere/site",
                "tune the build",
                1,
                1,
            )])
            .collect();
        let mut app = app_with(
            width,
            Options {
                cwd: "/work/app".into(),
                ..options()
            },
        );
        app.event(event(started(vec![])));
        typed(&mut app, "/resume");
        app.key(key(KeyCode::Enter));
        let (generation, _) = reads(&mut app);
        app.loaded(
            generation,
            Loaded::List {
                all: false,
                sessions: Ok(listed),
            },
        );
        app.loaded(
            generation,
            Loaded::Preview {
                path: "/sessions/a1.jsonl".into(),
                parts: Ok(vec![
                    Part::User("fix the login form".into()),
                    Part::Call {
                        name: "bash".into(),
                        arguments: json!({"command": "npm test"}),
                    },
                    Part::Output("14 passed".into()),
                    Part::Compaction("earlier work".into()),
                    Part::Assistant("Added email validation.".into()),
                    Part::User("add regression tests for empty passwords".into()),
                    Part::Assistant("Done: the form now checks the email and tests pass.".into()),
                ]),
            },
        );
        if all {
            app.key(key(KeyCode::Right));
            app.loaded(
                generation,
                Loaded::List {
                    all: true,
                    sessions: Ok(all_listed),
                },
            );
        }
        shots.push(format!(
            "{width}x{rows} all={all}\n{}",
            page(&mut app, rows).join("\n")
        ));
    }
    insta::assert_snapshot!(shots.join("\n\n"));
}

#[test]
fn resume_badges_and_external_runtime_notice() {
    let mut wt = summary(
        "w1",
        "/home/.tiechui/worktrees/app/20261206-abc",
        "fix login in worktree",
        2,
        10,
    );
    wt.worktree = true;
    let mut codex = summary("x1", "/work/app", "refactor parser", 1, 5);
    codex.runtime = Some("codex".into());
    let mut claude_wt = summary(
        "x2",
        "/home/.tiechui/worktrees/app/20261206-def",
        "draft release plan",
        3,
        15,
    );
    claude_wt.runtime = Some("claude".into());
    claude_wt.worktree = true;
    let root = summary("r1", "/work/app", "update docs", 5, 30);

    let mut app = app_with(
        120,
        Options {
            cwd: "/work/app".into(),
            ..options()
        },
    );
    app.event(event(started(vec![])));
    typed(&mut app, "/resume");
    app.key(key(KeyCode::Enter));
    let (generation, _) = reads(&mut app);
    app.loaded(
        generation,
        Loaded::List {
            all: false,
            sessions: Ok(vec![codex, wt, claude_wt, root]),
        },
    );
    app.loaded(
        generation,
        Loaded::Preview {
            path: "/sessions/x1.jsonl".into(),
            parts: Ok(vec![
                Part::User("refactor parser".into()),
                Part::Assistant("Updated the parser module.".into()),
            ]),
        },
    );
    let before = page(&mut app, 16).join("\n");
    app.key(key(KeyCode::Enter));
    assert!(
        app.take_switch().is_none(),
        "external runtime session must not switch or open"
    );
    let after = page(&mut app, 16).join("\n");
    insta::assert_snapshot!(format!("list\n{before}\n\nafter_enter_on_codex\n{after}"));
}

#[test]
fn resumed_edit_renders_its_persisted_diff() {
    let mut app = app_with(80, options());
    let mut history = turn(TurnStatus::Completed);
    history.items = vec![
        Item::Known(KnownItem::ToolCall {
            id: ItemId("edit".into()),
            name: "edit".into(),
            arguments: json!({"path":"sample.rs"}),
        }),
        Item::Known(KnownItem::ToolResult {
            id: ItemId("result".into()),
            call_id: ItemId("edit".into()),
            is_error: false,
            output: json!({"content":[{"kind":"text","text":"Successfully replaced 1 block(s)."}], "details":{"diff":"- 1 let old = 1;\n+ 1 let new = 2;"}}),
            deferred: false,
            total_bytes: None,
        }),
    ];
    app.event(event(started(vec![history])));
    let lines = text(&app.take_history()).join("\n");
    assert!(lines.contains("let old = 1;"), "{lines}");
    assert!(lines.contains("let new = 2;"), "{lines}");
}

fn finish_search(app: &mut App) {
    let deadline = Instant::now() + Duration::from_secs(3);
    while app.searching() {
        assert!(Instant::now() < deadline, "file matcher did not settle");
        app.search_step();
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn reopening_mentions_reuses_index_until_a_turn_completes() {
    let mut app = ready(80);
    typed(&mut app, "@note");
    let (_, generation, cancel) = app.take_index_request().unwrap();
    app.set_index_result(generation, Index::from_paths(["notes.rs".into()]));
    finish_search(&mut app);
    app.key(key(KeyCode::Esc));
    assert!(!cancel.is_cancelled());
    typed(&mut app, " @notes");
    finish_search(&mut app);
    assert!(app.take_index_request().is_none());
    assert!(screen(&mut app).contains("notes.rs"));
    app.event(event(EventKind::TurnCompleted {
        turn: turn(TurnStatus::Completed),
    }));
    assert!(cancel.is_cancelled());
    let (_, next_generation, _) = app.take_index_request().unwrap();
    assert!(next_generation > generation);
}

#[test]
fn main_chat_wheel_and_edge_autoscroll_select_across_screens_without_hint_or_composer() {
    use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
    let mut app = ready(60);
    app.resize(60, 16);
    let body: String = (0..45).map(|n| format!("MAIN_LINE_{n:02}_END\n")).collect();
    for ev in answer("long", &body) {
        app.event(ev);
    }
    app.paste("composer draft");
    let (initial, _) = app.main_frame();
    let initial_text = text(&initial).join("\n");
    assert!(initial_text.contains("MAIN_LINE_44_END"));
    assert!(!initial_text.contains("MAIN_LINE_00_END"));

    let last_row = initial
        .iter()
        .position(|l| text(std::slice::from_ref(l))[0].contains("MAIN_LINE_44_END"))
        .unwrap() as u16;
    let send_mouse = |app: &mut App, kind, column, row, modifiers| {
        app.mouse(MouseEvent {
            kind,
            column,
            row,
            modifiers,
        });
    };

    send_mouse(
        &mut app,
        MouseEventKind::Down(MouseButton::Left),
        18,
        last_row,
        KeyModifiers::NONE,
    );
    send_mouse(
        &mut app,
        MouseEventKind::Drag(MouseButton::Left),
        10,
        last_row,
        KeyModifiers::NONE,
    );
    assert!(!app.autoscrolling());
    for _ in 0..8 {
        send_mouse(
            &mut app,
            MouseEventKind::ScrollUp,
            10,
            last_row,
            KeyModifiers::NONE,
        );
        assert!(!app.autoscrolling());
        assert!(!app.autoscroll_tick());
        assert!(app.take_copy().is_none());
    }
    let mid_frame = text(&app.main_frame().0).join("\n");
    assert!(!mid_frame.contains("MAIN_LINE_44_END"));
    assert!(!mid_frame.contains("Back to bottom"));
    assert!(!mid_frame.contains("New activity"));
    send_mouse(
        &mut app,
        MouseEventKind::Up(MouseButton::Left),
        2,
        2,
        KeyModifiers::NONE,
    );
    let wheel_copy = app.take_copy().expect("wheel drag copied on release");
    let mut prev = 0;
    for n in 25..=44 {
        let marker = format!("MAIN_LINE_{n:02}_END");
        let pos = wheel_copy[prev..]
            .find(&marker)
            .unwrap_or_else(|| panic!("missing {marker} in wheel_copy:\n{wheel_copy}"));
        prev += pos + marker.len();
    }
    assert!(!wheel_copy.contains("Back to bottom"));
    assert!(!wheel_copy.contains("New activity"));
    assert!(!wheel_copy.contains("↓ Bottom"));
    assert!(!wheel_copy.contains("composer draft"));

    for ev in answer("later", "STREAMED_AFTER_SELECT") {
        app.event(ev);
    }
    app.set_notice("live footer notice".into());
    let frozen_screen = text(&app.main_frame().0).join("\n");
    assert!(!frozen_screen.contains("STREAMED_AFTER_SELECT"));
    assert!(!frozen_screen.contains("Back to bottom"));
    assert!(frozen_screen.contains("live footer notice"));
    app.key(key(KeyCode::Esc));
    assert!(
        text(&app.main_frame().0)
            .join("\n")
            .contains("New activity · ↓ Back to bottom · esc")
    );
    app.key(key(KeyCode::Esc));
    assert!(
        text(&app.main_frame().0)
            .join("\n")
            .contains("STREAMED_AFTER_SELECT")
    );

    let (bottom_frame, _) = app.main_frame();
    let anchor_row = bottom_frame
        .iter()
        .position(|l| text(std::slice::from_ref(l))[0].contains("MAIN_LINE_44_END"))
        .unwrap() as u16;
    send_mouse(
        &mut app,
        MouseEventKind::Down(MouseButton::Left),
        18,
        anchor_row,
        KeyModifiers::NONE,
    );
    send_mouse(
        &mut app,
        MouseEventKind::Drag(MouseButton::Left),
        0,
        0,
        KeyModifiers::NONE,
    );
    assert!(app.autoscrolling());
    let mut ticks = 0;
    while app.autoscrolling() {
        assert!(app.autoscroll_tick());
        assert!(app.take_copy().is_none());
        ticks += 1;
        assert!(ticks < 100);
    }
    send_mouse(
        &mut app,
        MouseEventKind::Up(MouseButton::Left),
        0,
        0,
        KeyModifiers::NONE,
    );
    let top_copy = app.take_copy().expect("top autoscroll copied on release");
    let mut prev = 0;
    for n in 0..=44 {
        let marker = format!("MAIN_LINE_{n:02}_END");
        let pos = top_copy[prev..]
            .find(&marker)
            .unwrap_or_else(|| panic!("missing {marker} in top_copy:\n{top_copy}"));
        prev += pos + marker.len();
    }
    assert!(!top_copy.contains("Back to bottom"));
    assert!(!top_copy.contains("New activity"));
    assert!(!top_copy.contains("↓ Bottom"));
    assert!(!top_copy.contains("composer draft"));

    app.key(key(KeyCode::Esc));
    let (top_frame, _) = app.main_frame();
    let row01 = top_frame
        .iter()
        .position(|l| text(std::slice::from_ref(l))[0].contains("MAIN_LINE_01_END"))
        .unwrap() as u16;
    send_mouse(
        &mut app,
        MouseEventKind::Down(MouseButton::Left),
        2,
        row01,
        KeyModifiers::NONE,
    );
    send_mouse(
        &mut app,
        MouseEventKind::Drag(MouseButton::Left),
        4,
        15,
        KeyModifiers::NONE,
    );
    assert!(app.autoscrolling());
    while app.autoscrolling() {
        assert!(app.autoscroll_tick());
        assert!(app.take_copy().is_none());
    }
    send_mouse(
        &mut app,
        MouseEventKind::Up(MouseButton::Left),
        4,
        15,
        KeyModifiers::NONE,
    );
    let bottom_copy = app
        .take_copy()
        .expect("bottom autoscroll copied on release");
    let mut prev = 0;
    for n in 1..=44 {
        let marker = format!("MAIN_LINE_{n:02}_END");
        let pos = bottom_copy[prev..]
            .find(&marker)
            .unwrap_or_else(|| panic!("missing {marker} in bottom_copy:\n{bottom_copy}"));
        prev += pos + marker.len();
    }
    assert!(bottom_copy[prev..].contains("STREAMED_AFTER_SELECT"));
    assert!(!bottom_copy.contains("Back to bottom"));
    assert!(!bottom_copy.contains("New activity"));
    assert!(!bottom_copy.contains("↓ Bottom"));
    assert!(!bottom_copy.contains("composer draft"));
}

#[test]
fn post_release_scroll_shift_click_and_ctrl_o_chrome_isolation() {
    use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
    let mut app = ready(60);
    app.resize(60, 16);
    let body: String = (0..40).map(|n| format!("DOC_ROW_{n:02}_END\n")).collect();
    for ev in answer("doc", &body) {
        app.event(ev);
    }
    let (frame, _) = app.main_frame();
    let row38 = frame
        .iter()
        .position(|l| text(std::slice::from_ref(l))[0].contains("DOC_ROW_38_END"))
        .unwrap() as u16;
    let send_mouse = |app: &mut App, kind, column, row, modifiers| {
        app.mouse(MouseEvent {
            kind,
            column,
            row,
            modifiers,
        });
    };

    send_mouse(
        &mut app,
        MouseEventKind::Down(MouseButton::Left),
        2,
        row38,
        KeyModifiers::NONE,
    );
    send_mouse(
        &mut app,
        MouseEventKind::Up(MouseButton::Left),
        16,
        row38,
        KeyModifiers::NONE,
    );
    assert_eq!(app.take_copy().as_deref(), Some("DOC_ROW_38_END"));

    for kind in [MouseEventKind::ScrollUp, MouseEventKind::ScrollDown] {
        send_mouse(&mut app, kind, 4, 4, KeyModifiers::NONE);
        assert!(app.main_frame().1.is_none());
        assert!(app.take_copy().is_none());
    }
    for k in [
        key(KeyCode::PageUp),
        key(KeyCode::PageDown),
        with(KeyCode::End, KeyModifiers::CONTROL),
        with(KeyCode::Home, KeyModifiers::CONTROL),
    ] {
        app.key(k);
        assert!(app.main_frame().1.is_none());
        assert!(app.take_copy().is_none());
    }

    let top_frame = app.main_frame().0;
    let row02 = top_frame
        .iter()
        .position(|l| text(std::slice::from_ref(l))[0].contains("DOC_ROW_02_END"))
        .unwrap() as u16;
    send_mouse(
        &mut app,
        MouseEventKind::Down(MouseButton::Left),
        2,
        row02,
        KeyModifiers::SHIFT,
    );
    assert!(app.take_copy().is_none());
    send_mouse(
        &mut app,
        MouseEventKind::Up(MouseButton::Left),
        2,
        row02,
        KeyModifiers::SHIFT,
    );
    let extended = app.take_copy().expect("Shift+Click extended copy");
    assert!(extended.starts_with("DOC_ROW_02_END\n"));
    assert!(extended.ends_with("DOC_ROW_38_END"));
    let mut prev = 0;
    for n in 2..=38 {
        let marker = format!("DOC_ROW_{n:02}_END");
        let pos = extended[prev..]
            .find(&marker)
            .unwrap_or_else(|| panic!("missing {marker} in extended:\n{extended}"));
        prev += pos + marker.len();
    }

    send_mouse(
        &mut app,
        MouseEventKind::ScrollDown,
        4,
        4,
        KeyModifiers::NONE,
    );
    assert!(
        !text(&app.main_frame().0)
            .join("\n")
            .contains("DOC_ROW_00_END")
    );
    app.key(key(KeyCode::Up));
    app.key(key(KeyCode::Up));
    assert!(app.take_copy().is_none());
    assert!(
        text(&app.main_frame().0)
            .join("\n")
            .contains("DOC_ROW_00_END")
    );
    app.key(key(KeyCode::Enter));
    let arrow_copy = app.take_copy().expect("explicit Enter copy");
    assert!(arrow_copy.starts_with("DOC_ROW_00_END\n"));
    assert!(arrow_copy.ends_with("DOC_ROW_38_END"));
    let mut prev = 0;
    for n in 0..=38 {
        let marker = format!("DOC_ROW_{n:02}_END");
        let pos = arrow_copy[prev..]
            .find(&marker)
            .unwrap_or_else(|| panic!("missing {marker} in arrow_copy:\n{arrow_copy}"));
        prev += pos + marker.len();
    }

    app.key(key(KeyCode::Esc));
    app.key(with(KeyCode::Char('o'), KeyModifiers::CONTROL));
    let page = app.pager_frame(14).unwrap();
    let p_row = page
        .iter()
        .position(|l| text(std::slice::from_ref(l))[0].contains("DOC_ROW_39_END"))
        .unwrap() as u16;

    send_mouse(
        &mut app,
        MouseEventKind::Down(MouseButton::Left),
        4,
        0,
        KeyModifiers::NONE,
    );
    assert!(!app.autoscrolling());

    send_mouse(
        &mut app,
        MouseEventKind::Down(MouseButton::Left),
        16,
        p_row,
        KeyModifiers::NONE,
    );
    send_mouse(
        &mut app,
        MouseEventKind::Drag(MouseButton::Left),
        10,
        0,
        KeyModifiers::NONE,
    );
    assert!(app.autoscrolling());
    while app.autoscrolling() {
        assert!(app.autoscroll_tick());
        assert!(app.take_copy().is_none());
    }
    send_mouse(
        &mut app,
        MouseEventKind::Up(MouseButton::Left),
        10,
        0,
        KeyModifiers::NONE,
    );
    let pager_copy = app.take_copy().expect("Ctrl+O cross-screen copy");
    let mut prev = 0;
    for n in 0..=39 {
        let marker = format!("DOC_ROW_{n:02}_END");
        let pos = pager_copy[prev..]
            .find(&marker)
            .unwrap_or_else(|| panic!("missing {marker} in pager_copy:\n{pager_copy}"));
        prev += pos + marker.len();
    }
    assert!(!pager_copy.contains("── Transcript "));
    assert!(!pager_copy.contains('%'));
    assert!(!pager_copy.contains("to scroll"));
    assert!(!pager_copy.contains("to quit"));

    for k in [
        key(KeyCode::PageDown),
        key(KeyCode::PageUp),
        with(KeyCode::End, KeyModifiers::CONTROL),
        with(KeyCode::Home, KeyModifiers::CONTROL),
    ] {
        app.key(k);
        assert!(app.pager_frame(14).is_some());
        assert!(app.take_copy().is_none());
    }
    app.key(with(KeyCode::Char('c'), KeyModifiers::CONTROL));
    assert!(app.take_copy().is_some());
    assert!(app.pager_frame(14).is_some());

    app.key(key(KeyCode::Enter));
    app.key(key(KeyCode::Char('j')));
    assert!(app.take_copy().is_none());
    assert!(app.pager_frame(14).is_some());
    app.key(key(KeyCode::Enter));
    assert!(app.take_copy().is_none());

    app.key(key(KeyCode::Esc));
    assert!(app.pager_frame(14).is_none());
}

#[test]
fn active_selection_passes_modified_enter_and_arrow_shortcuts_through() {
    use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
    let mut app = running(60);
    app.resize(60, 16);
    for ev in answer("seed", "SELECTABLE_LINE_ONE\nSELECTABLE_LINE_TWO") {
        app.event(ev);
    }
    let select_row0 = |app: &mut App| {
        let (frame, _) = app.main_frame();
        let row = frame
            .iter()
            .position(|l| text(std::slice::from_ref(l))[0].contains("SELECTABLE_LINE_ONE"))
            .unwrap() as u16;
        for (kind, column) in [
            (MouseEventKind::Down(MouseButton::Left), 2),
            (MouseEventKind::Drag(MouseButton::Left), 12),
            (MouseEventKind::Up(MouseButton::Left), 21),
        ] {
            app.mouse(MouseEvent {
                kind,
                column,
                row,
                modifiers: KeyModifiers::NONE,
            });
        }
        assert_eq!(app.take_copy().as_deref(), Some("SELECTABLE_LINE_ONE"));
        assert!(app.main_frame().1.is_none());
    };

    typed(&mut app, "urgent draft");
    select_row0(&mut app);
    app.key(with(KeyCode::Enter, KeyModifiers::CONTROL));
    assert_eq!(
        ops(&mut app),
        [interrupt(), user("urgent draft", InputDelivery::FollowUp),]
    );
    assert!(app.take_copy().is_none());
    assert!(app.main_frame().1.is_some());

    let mut app = running(60);
    app.resize(60, 16);
    for ev in answer("seed", "SELECTABLE_LINE_ONE\nSELECTABLE_LINE_TWO") {
        app.event(ev);
    }
    typed(&mut app, "first line");
    select_row0(&mut app);
    app.key(with(KeyCode::Enter, KeyModifiers::SHIFT));
    assert!(ops(&mut app).is_empty());
    assert!(app.take_copy().is_none());
    assert_eq!(draft(&mut app), ["› first line", ""]);

    typed(&mut app, "second line");
    select_row0(&mut app);
    app.key(with(KeyCode::Enter, KeyModifiers::ALT));
    let sent = ids(&mut app);
    assert_eq!(
        sent,
        [(
            sent[0].0.clone(),
            user("first line\nsecond line", InputDelivery::FollowUp),
        )]
    );

    typed(&mut app, "second queued");
    app.key(key(KeyCode::Tab));
    let second_id = ids(&mut app).remove(0).0;
    app.event(queue(
        &[],
        &[
            (&sent[0].0, "first line\nsecond line"),
            (&second_id, "second queued"),
        ],
    ));

    select_row0(&mut app);
    app.key(with(KeyCode::Up, KeyModifiers::ALT));
    assert_eq!(ops(&mut app), [retract(&[&second_id])]);
    app.event(retracted(&[(&second_id, "second queued")]));
    app.event(queue(&[], &[(&sent[0].0, "first line\nsecond line")]));

    select_row0(&mut app);
    app.key(with(KeyCode::Left, KeyModifiers::SHIFT));
    assert_eq!(ops(&mut app), [retract(&[&sent[0].0])]);
    app.event(retracted(&[(&sent[0].0, "first line\nsecond line")]));
    app.event(queue(&[], &[]));

    select_row0(&mut app);
    app.key(with(KeyCode::Left, KeyModifiers::CONTROL));
    typed(&mut app, "X");
    assert_eq!(draft(&mut app), ["› first line", "  second Xline"]);
}

#[test]
fn single_click_and_new_drag_after_stream_growth_while_frozen_keep_follow_and_controls() {
    use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
    let mut app = ready(60);
    app.resize(60, 16);
    let initial_body: String = (0..20).map(|n| format!("INIT_ROW_{n:02}_END\n")).collect();
    for ev in answer("init", &initial_body) {
        app.event(ev);
    }
    let send_mouse = |app: &mut App, kind, column, row, modifiers| {
        app.mouse(MouseEvent {
            kind,
            column,
            row,
            modifiers,
        });
    };
    let find_row = |lines: &[Line<'_>], needle: &str| -> u16 {
        lines
            .iter()
            .position(|l| text(std::slice::from_ref(l))[0].contains(needle))
            .unwrap_or_else(|| panic!("missing {needle} in:\n{}", text(lines).join("\n")))
            as u16
    };

    let (frame, _) = app.main_frame();
    let row18 = find_row(&frame, "INIT_ROW_18_END");
    send_mouse(
        &mut app,
        MouseEventKind::Down(MouseButton::Left),
        2,
        row18,
        KeyModifiers::NONE,
    );
    send_mouse(
        &mut app,
        MouseEventKind::Up(MouseButton::Left),
        17,
        row18,
        KeyModifiers::NONE,
    );
    assert_eq!(app.take_copy().as_deref(), Some("INIT_ROW_18_END"));

    let grown_body: String = (0..30).map(|n| format!("GROWN_MAIN_{n:02}\n")).collect();
    for ev in answer("grown", &grown_body) {
        app.event(ev);
    }
    let (frozen, frozen_cursor) = app.main_frame();
    let frozen_text = text(&frozen).join("\n");
    assert!(frozen_cursor.is_none());
    assert!(frozen_text.contains("INIT_ROW_19_END"));
    assert!(!frozen_text.contains("GROWN_MAIN_29"));
    assert!(!frozen_text.contains("Back to bottom"));
    assert!(!frozen_text.contains("New activity"));

    let row17 = find_row(&frozen, "INIT_ROW_17_END");
    send_mouse(
        &mut app,
        MouseEventKind::Down(MouseButton::Left),
        2,
        row17,
        KeyModifiers::NONE,
    );
    send_mouse(
        &mut app,
        MouseEventKind::Drag(MouseButton::Left),
        10,
        row17,
        KeyModifiers::NONE,
    );
    send_mouse(
        &mut app,
        MouseEventKind::Up(MouseButton::Left),
        17,
        row17,
        KeyModifiers::NONE,
    );
    assert_eq!(app.take_copy().as_deref(), Some("INIT_ROW_17_END"));
    assert!(
        !text(&app.main_frame().0)
            .join("\n")
            .contains("Back to bottom")
    );

    send_mouse(
        &mut app,
        MouseEventKind::Down(MouseButton::Left),
        4,
        1,
        KeyModifiers::NONE,
    );
    send_mouse(
        &mut app,
        MouseEventKind::Up(MouseButton::Left),
        4,
        1,
        KeyModifiers::NONE,
    );
    assert!(app.take_copy().is_none());
    let (resumed, resumed_cursor) = app.main_frame();
    let resumed_text = text(&resumed).join("\n");
    assert!(resumed_cursor.is_some());
    assert!(!resumed_text.contains("Back to bottom"), "{resumed_text}");
    assert!(resumed_text.contains("GROWN_MAIN_29"), "{resumed_text}");

    app.event(event(completed(call(
        "c1",
        "bash",
        json!({"command": "echo tool"}),
    ))));
    app.event(event(completed(result(
        "c1",
        "TOOL_1\nTOOL_2\nTOOL_3\nTOOL_4\nTOOL_5\nTOOL_6",
        false,
    ))));
    for ev in answer("after_tool", "SELECT_NEAR_CONTROL") {
        app.event(ev);
    }
    let (with_ctrl, _) = app.main_frame();
    assert!(!text(&with_ctrl).join("\n").contains("TOOL_3"));
    let sel_row = find_row(&with_ctrl, "SELECT_NEAR_CONTROL");
    let ctrl_row = find_row(&with_ctrl, "+ 3 lines");
    send_mouse(
        &mut app,
        MouseEventKind::Down(MouseButton::Left),
        2,
        sel_row,
        KeyModifiers::NONE,
    );
    send_mouse(
        &mut app,
        MouseEventKind::Up(MouseButton::Left),
        21,
        sel_row,
        KeyModifiers::NONE,
    );
    assert_eq!(app.take_copy().as_deref(), Some("SELECT_NEAR_CONTROL"));

    for ev in answer("while_ctrl_frozen", "STREAMED_AFTER_TOOL") {
        app.event(ev);
    }
    send_mouse(
        &mut app,
        MouseEventKind::Down(MouseButton::Left),
        6,
        ctrl_row,
        KeyModifiers::NONE,
    );
    send_mouse(
        &mut app,
        MouseEventKind::Up(MouseButton::Left),
        6,
        ctrl_row,
        KeyModifiers::NONE,
    );
    let (unfolded, unfolded_cursor) = app.main_frame();
    let unfolded_text = text(&unfolded).join("\n");
    assert!(unfolded_cursor.is_some());
    assert!(!unfolded_text.contains("Back to bottom"), "{unfolded_text}");
    assert!(unfolded_text.contains("TOOL_3"), "{unfolded_text}");
    assert!(unfolded_text.contains("− Show less"), "{unfolded_text}");
    assert!(
        unfolded_text.contains("STREAMED_AFTER_TOOL"),
        "{unfolded_text}"
    );

    app.key(with(KeyCode::Char('o'), KeyModifiers::CONTROL));
    let page = app.pager_frame(14).unwrap();
    let p_sel_row = find_row(&page, "STREAMED_AFTER_TOOL");
    send_mouse(
        &mut app,
        MouseEventKind::Down(MouseButton::Left),
        2,
        p_sel_row,
        KeyModifiers::NONE,
    );
    send_mouse(
        &mut app,
        MouseEventKind::Up(MouseButton::Left),
        21,
        p_sel_row,
        KeyModifiers::NONE,
    );
    assert_eq!(app.take_copy().as_deref(), Some("STREAMED_AFTER_TOOL"));

    let pager_grown: String = (0..30).map(|n| format!("PAGER_LATE_{n:02}\n")).collect();
    for ev in answer("pager_grown", &pager_grown) {
        app.event(ev);
    }
    let frozen_page = app.pager_frame(14).unwrap();
    let frozen_page_text = text(&frozen_page).join("\n");
    assert!(!frozen_page_text.contains("PAGER_LATE_29"));
    assert!(frozen_page_text.contains(" 100% "), "{frozen_page_text}");

    let p_drag_row = find_row(&frozen_page, "SELECT_NEAR_CONTROL");
    send_mouse(
        &mut app,
        MouseEventKind::Down(MouseButton::Left),
        2,
        p_drag_row,
        KeyModifiers::NONE,
    );
    send_mouse(
        &mut app,
        MouseEventKind::Drag(MouseButton::Left),
        10,
        p_drag_row,
        KeyModifiers::NONE,
    );
    send_mouse(
        &mut app,
        MouseEventKind::Up(MouseButton::Left),
        21,
        p_drag_row,
        KeyModifiers::NONE,
    );
    assert_eq!(app.take_copy().as_deref(), Some("SELECT_NEAR_CONTROL"));
    assert!(
        text(&app.pager_frame(14).unwrap())
            .join("\n")
            .contains(" 100% ")
    );

    send_mouse(
        &mut app,
        MouseEventKind::Down(MouseButton::Left),
        4,
        2,
        KeyModifiers::NONE,
    );
    send_mouse(
        &mut app,
        MouseEventKind::Up(MouseButton::Left),
        4,
        2,
        KeyModifiers::NONE,
    );
    assert!(app.take_copy().is_none());
    let resumed_page = text(&app.pager_frame(14).unwrap()).join("\n");
    assert!(resumed_page.contains("PAGER_LATE_29"), "{resumed_page}");
    assert!(resumed_page.contains(" 100% "), "{resumed_page}");
}

#[test]
fn main_selection_scrolls_on_page_keys_with_menu_open_and_clears_on_modified_page_keys() {
    use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
    let mut app = ready(60);
    app.resize(60, 14);
    app.event(event(EventKind::CommandsUpdated {
        commands: vec![CommandInfo {
            name: "status".into(),
            description: "Show status".into(),
            argument_hint: None,
            kind: Default::default(),
        }],
    }));
    let body: String = (0..30).map(|n| format!("OVERLAY_ROW_{n:02}\n")).collect();
    for ev in answer("overlay_scroll", &body) {
        app.event(ev);
    }
    typed(&mut app, "/st");
    let (frame, _) = app.main_frame();
    let row = frame
        .iter()
        .position(|l| text(std::slice::from_ref(l))[0].contains("OVERLAY_ROW_29"))
        .unwrap() as u16;

    for (kind, column) in [
        (MouseEventKind::Down(MouseButton::Left), 2),
        (MouseEventKind::Drag(MouseButton::Left), 10),
        (MouseEventKind::Up(MouseButton::Left), 16),
    ] {
        app.mouse(MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        });
    }
    assert_eq!(app.take_copy().as_deref(), Some("OVERLAY_ROW_29"));

    app.key(key(KeyCode::PageUp));
    let scrolled = text(&app.main_frame().0).join("\n");
    assert!(!scrolled.contains("OVERLAY_ROW_29"), "{scrolled}");
    assert!(!scrolled.contains("Back to bottom"), "{scrolled}");
    app.key(key(KeyCode::Enter));
    assert_eq!(app.take_copy().as_deref(), Some("OVERLAY_ROW_29"));

    for bad_key in [
        with(KeyCode::PageUp, KeyModifiers::ALT),
        with(KeyCode::PageDown, KeyModifiers::SHIFT),
        with(KeyCode::Home, KeyModifiers::CONTROL | KeyModifiers::ALT),
    ] {
        let (current, _) = app.main_frame();
        let target_row = current
            .iter()
            .position(|l| text(std::slice::from_ref(l))[0].contains("OVERLAY_ROW_"))
            .unwrap() as u16;
        for (kind, column) in [
            (MouseEventKind::Down(MouseButton::Left), 2),
            (MouseEventKind::Drag(MouseButton::Left), 10),
            (MouseEventKind::Up(MouseButton::Left), 16),
        ] {
            app.mouse(MouseEvent {
                kind,
                column,
                row: target_row,
                modifiers: KeyModifiers::NONE,
            });
        }
        app.key(bad_key);
        assert!(app.take_copy().is_none());
        assert!(app.main_frame().1.is_some());
    }
}

#[test]
fn zero_length_drag_in_short_chat_keeps_cursor_live_stream_and_enter_submit() {
    use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
    let mut app = ready(60);
    app.resize(60, 16);
    app.event(event(completed(call(
        "c1",
        "bash",
        json!({"command": "echo short"}),
    ))));
    app.event(event(completed(result(
        "c1",
        "T1\nT2\nT3\nT4\nT5\nT6",
        false,
    ))));
    let (frame, cursor) = app.main_frame();
    assert!(cursor.is_some());
    let ctrl_row = frame
        .iter()
        .position(|l| text(std::slice::from_ref(l))[0].contains("+ 3 lines"))
        .unwrap() as u16;
    let empty_row = ctrl_row + 2;

    for (kind, column, row) in [
        (MouseEventKind::Down(MouseButton::Left), 4, empty_row),
        (MouseEventKind::Drag(MouseButton::Left), 18, empty_row + 1),
        (MouseEventKind::Up(MouseButton::Left), 18, empty_row + 1),
    ] {
        app.mouse(MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        });
    }
    for ev in answer("streamed", "LIVE_AFTER_EMPTY_DRAG") {
        app.event(ev);
    }
    let (after_empty, after_cursor) = app.main_frame();
    assert!(after_cursor.is_some());
    assert!(
        text(&after_empty)
            .join("\n")
            .contains("LIVE_AFTER_EMPTY_DRAG")
    );

    for (kind, column) in [
        (MouseEventKind::Down(MouseButton::Left), 6),
        (MouseEventKind::Drag(MouseButton::Left), 12),
        (MouseEventKind::Drag(MouseButton::Left), 6),
        (MouseEventKind::Up(MouseButton::Left), 6),
    ] {
        app.mouse(MouseEvent {
            kind,
            column,
            row: ctrl_row,
            modifiers: KeyModifiers::NONE,
        });
    }
    let (after_return, return_cursor) = app.main_frame();
    assert!(return_cursor.is_some());
    assert!(!text(&after_return).join("\n").contains("T3"));

    ops(&mut app);
    typed(&mut app, "send on enter");
    app.key(key(KeyCode::Enter));
    assert_eq!(
        ops(&mut app),
        [user("send on enter", InputDelivery::FollowUp)]
    );
}

#[test]
fn ctrl_b_backgrounds_foreground_work_only_when_composer_is_empty() {
    let ctrl_b = with(KeyCode::Char('b'), KeyModifiers::CONTROL);
    let start_tool = |app: &mut App, id: &str, name: &str, args: serde_json::Value, at: Instant| {
        app.event_at(started_item(call(id, name, args)), at);
        app.event_at(
            started_item(KnownItem::ToolResult {
                id: ItemId(format!("r-{id}")),
                call_id: ItemId(id.into()),
                output: json!(null),
                is_error: false,
                deferred: false,
                total_bytes: None,
            }),
            at,
        );
    };

    let t0 = Instant::now();
    let mut app = ready(80);
    app.event_at(
        event(EventKind::TurnStarted {
            turn: turn(TurnStatus::InProgress),
        }),
        t0,
    );
    app.key_at(ctrl_b, t0);
    assert!(ops(&mut app).is_empty());

    start_tool(&mut app, "sub1", "subagent", json!({"task": "slow"}), t0);
    let early = text(&app.live_at(t0 + Duration::from_millis(1999)).0).join("\n");
    assert!(
        early.contains("Delegating") && !early.contains("ctrl+b background"),
        "{early}"
    );
    let ready_hint = text(&app.live_at(t0 + Duration::from_secs(2)).0).join("\n");
    assert!(
        ready_hint.contains("Delegating · ctrl+b background"),
        "{ready_hint}"
    );

    typed(&mut app, "ab");
    app.key(ctrl_b);
    assert!(ops(&mut app).is_empty());
    typed(&mut app, "X");
    assert_eq!(draft(&mut app), ["› aXb"]);

    app.key(with(KeyCode::Char('c'), KeyModifiers::CONTROL));
    assert_eq!(draft(&mut app), ["›"]);
    app.event(event(EventKind::ComposerRefilled {
        content: vec![InputContent::Image {
            mime_type: "image/png".into(),
            data: "AA==".into(),
        }],
    }));
    app.key(ctrl_b);
    assert!(ops(&mut app).is_empty());
    app.key(with(KeyCode::Char('c'), KeyModifiers::CONTROL));
    assert_eq!(ops(&mut app), [Op::ClearDraft]);
    assert_eq!(draft(&mut app), ["›"]);
    app.key(ctrl_b);
    assert_eq!(
        ops(&mut app),
        [Op::CommandInput {
            name: "subagents".into(),
            data: json!({"background_all": true}),
        }]
    );

    app.event_at(
        event(completed(result("sub1", "backgrounded", false))),
        t0 + Duration::from_secs(2),
    );
    app.key(ctrl_b);
    assert!(ops(&mut app).is_empty());

    start_tool(
        &mut app,
        "send1",
        "subagent_send",
        json!({"to": "ag1", "message": "resume", "background": false}),
        t0,
    );
    app.key(ctrl_b);
    assert_eq!(
        ops(&mut app),
        [Op::CommandInput {
            name: "subagents".into(),
            data: json!({"background_all": true}),
        }]
    );
    app.event_at(event(completed(result("send1", "done", false))), t0);

    start_tool(&mut app, "sh-fg", "bash", json!({"command": "sleep 5"}), t0);
    let bash_early = text(&app.live_at(t0 + Duration::from_millis(1999)).0).join("\n");
    assert!(bash_early.contains("Running sleep 5") && !bash_early.contains("ctrl+b background"));
    let bash_2s = text(&app.live_at(t0 + Duration::from_secs(2)).0).join("\n");
    assert!(
        bash_2s.contains("Running sleep 5 · ctrl+b background"),
        "{bash_2s}"
    );
    typed(&mut app, "xy");
    app.key(ctrl_b);
    assert!(ops(&mut app).is_empty());
    typed(&mut app, "Z");
    assert_eq!(draft(&mut app), ["› xZy"]);
    app.key(with(KeyCode::Char('c'), KeyModifiers::CONTROL));
    app.key(ctrl_b);
    assert_eq!(
        ops(&mut app),
        [Op::CommandInput {
            name: "shells".into(),
            data: json!({"background_all": true}),
        }]
    );
    app.event_at(event(completed(result("sh-fg", "done", false))), t0);

    start_tool(
        &mut app,
        "sh-bg",
        "bash",
        json!({"command": "sleep 5", "background": true}),
        t0,
    );
    let bg_2s = text(&app.live_at(t0 + Duration::from_secs(2)).0).join("\n");
    assert!(!bg_2s.contains("ctrl+b background"), "{bg_2s}");
    app.key(ctrl_b);
    assert!(ops(&mut app).is_empty());
}

#[test]
fn selection_preserves_highlight_on_alt_angle_and_ctrl_home_end_jumps() {
    use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};

    let mut app = ready(60);
    app.resize(60, 14);
    let body: String = (0..40).map(|n| format!("SEL_ROW_{n:02}_END\n")).collect();
    for ev in answer("sel_jumps", &body) {
        app.event(ev);
    }

    let select_row38 = |app: &mut App| {
        let (frame, _) = app.main_frame();
        let row = frame
            .iter()
            .position(|l| text(std::slice::from_ref(l))[0].contains("SEL_ROW_38_END"))
            .unwrap() as u16;
        for (kind, column) in [
            (MouseEventKind::Down(MouseButton::Left), 2),
            (MouseEventKind::Up(MouseButton::Left), 16),
        ] {
            app.mouse(MouseEvent {
                kind,
                column,
                row,
                modifiers: KeyModifiers::NONE,
            });
        }
        assert_eq!(app.take_copy().as_deref(), Some("SEL_ROW_38_END"));
    };

    select_row38(&mut app);
    let jump_pairs = [
        (
            with(KeyCode::Char('<'), KeyModifiers::ALT),
            with(KeyCode::Char('>'), KeyModifiers::ALT),
        ),
        (
            with(KeyCode::Char('<'), KeyModifiers::ALT | KeyModifiers::SHIFT),
            with(KeyCode::Char('>'), KeyModifiers::ALT | KeyModifiers::SHIFT),
        ),
        (
            with(KeyCode::Char(','), KeyModifiers::ALT | KeyModifiers::SHIFT),
            with(KeyCode::Char('.'), KeyModifiers::ALT | KeyModifiers::SHIFT),
        ),
        (
            with(KeyCode::Home, KeyModifiers::CONTROL),
            with(KeyCode::End, KeyModifiers::CONTROL),
        ),
    ];

    for (top_key, bottom_key) in jump_pairs {
        app.key(top_key);
        let (frame, cursor) = app.main_frame();
        assert!(cursor.is_none());
        assert!(app.take_copy().is_none());
        let top_text = text(&frame).join("\n");
        assert!(top_text.contains("SEL_ROW_00_END"), "{top_text}");
        assert!(!top_text.contains("SEL_ROW_39_END"), "{top_text}");

        app.key(bottom_key);
        let (frame, cursor) = app.main_frame();
        assert!(cursor.is_none());
        assert!(app.take_copy().is_none());
        let bottom_text = text(&frame).join("\n");
        assert!(bottom_text.contains("SEL_ROW_39_END"), "{bottom_text}");
        assert!(!bottom_text.contains("SEL_ROW_00_END"), "{bottom_text}");
    }

    app.key(key(KeyCode::Enter));
    assert_eq!(app.take_copy().as_deref(), Some("SEL_ROW_38_END"));
    assert_eq!(draft(&mut app), ["›"]);

    for non_jump in [
        with(KeyCode::Char(','), KeyModifiers::ALT),
        with(KeyCode::Char('.'), KeyModifiers::ALT),
        with(
            KeyCode::Char('<'),
            KeyModifiers::CONTROL | KeyModifiers::ALT,
        ),
        with(
            KeyCode::Char('>'),
            KeyModifiers::CONTROL | KeyModifiers::ALT,
        ),
    ] {
        app.key(key(KeyCode::Esc));
        select_row38(&mut app);
        app.key(non_jump);
        assert!(app.take_copy().is_none());
        assert!(app.main_frame().1.is_some());
    }
}

#[test]
fn resume_picker_mouse_interaction_and_ctrl_t_selection_isolation() {
    use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};

    let listed = sessions();
    let mut everywhere = sessions();
    everywhere.push(summary("c3", "/elsewhere/site", "tune the build", 1, 1));

    let mut app = app_with(
        114,
        Options {
            cwd: "/work/app".into(),
            ..options()
        },
    );
    app.resize(114, 24);
    app.event(event(started(vec![])));
    app.take_submissions();
    typed(&mut app, "/resume");
    app.key(key(KeyCode::Enter));
    let (generation, asked) = reads(&mut app);
    assert_eq!(asked, [Read::List { all: false }]);
    app.loaded(
        generation,
        Loaded::List {
            all: false,
            sessions: Ok(listed),
        },
    );
    let mut long_parts = vec![
        Part::User("fix the login form".into()),
        Part::Assistant("LOGIN_REPLY_TOKEN verified email checks.".into()),
    ];
    for idx in 0..24 {
        long_parts.push(Part::User(format!("FULL_LINE_{idx:02}_TOKEN prompt text")));
        long_parts.push(Part::Assistant(format!("FULL_ANSWER_{idx:02}_TOKEN reply")));
    }
    app.loaded(
        generation,
        Loaded::Preview {
            path: "/sessions/a1.jsonl".into(),
            parts: Ok(long_parts),
        },
    );
    let _ = app.take_reads();

    let rows = page(&mut app, 24);
    let col_of = |row: &str, needle: &str| -> u16 {
        let byte = row
            .find(needle)
            .unwrap_or_else(|| panic!("missing {needle:?} in {row:?}"));
        row[..byte].chars().count() as u16
    };
    let row_of = |rows: &[String], needle: &str| -> u16 {
        rows.iter()
            .position(|r| r.contains(needle))
            .unwrap_or_else(|| panic!("missing {needle:?} in {rows:#?}")) as u16
    };
    let list_row_of = |rows: &[String], title: &str| -> u16 {
        rows.iter()
            .position(|r| r.trim_start().trim_start_matches("› ").starts_with(title))
            .unwrap_or_else(|| panic!("missing list row {title:?} in {rows:#?}")) as u16
    };
    let click = |app: &mut App, column: u16, row: u16, now: Instant| {
        app.mouse_at(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column,
                row,
                modifiers: KeyModifiers::NONE,
            },
            now,
        );
        app.mouse_at(
            MouseEvent {
                kind: MouseEventKind::Up(MouseButton::Left),
                column,
                row,
                modifiers: KeyModifiers::NONE,
            },
            now,
        );
    };

    let t0 = Instant::now();
    let b2_row = list_row_of(&rows, "write release notes");
    click(&mut app, 6, b2_row, t0);
    let (_, asked) = reads(&mut app);
    assert_eq!(asked, [Read::Preview("/sessions/b2.jsonl".into())]);
    app.loaded(
        generation,
        Loaded::Preview {
            path: "/sessions/b2.jsonl".into(),
            parts: Ok(vec![
                Part::User("write release notes".into()),
                Part::Assistant("RELEASE_REPLY_TOKEN drafted changelog.".into()),
            ]),
        },
    );
    let after_click = page(&mut app, 24);
    assert!(
        after_click
            .iter()
            .any(|line| line.starts_with("  › write release notes")),
        "{after_click:#?}"
    );
    assert!(
        after_click
            .iter()
            .any(|line| line.contains("RELEASE_REPLY_TOKEN")),
        "{after_click:#?}"
    );

    let this_col = col_of(&after_click[1], "This folder");
    let all_col = col_of(&after_click[1], "All");
    let updated_col = col_of(&after_click[1], "Updated");
    let created_col = col_of(&after_click[1], "Created");

    click(&mut app, created_col, 1, t0 + Duration::from_millis(500));
    let sorted = page(&mut app, 24);
    assert!(
        list_row_of(&sorted, "write release notes") < list_row_of(&sorted, "fix the login form"),
        "{sorted:#?}"
    );

    click(&mut app, updated_col, 1, t0 + Duration::from_millis(600));
    let resorted = page(&mut app, 24);
    assert!(
        list_row_of(&resorted, "fix the login form")
            < list_row_of(&resorted, "write release notes"),
        "{resorted:#?}"
    );

    click(&mut app, all_col, 1, t0 + Duration::from_millis(700));
    let (_, asked) = reads(&mut app);
    assert_eq!(asked, [Read::List { all: true }]);
    app.loaded(
        generation,
        Loaded::List {
            all: true,
            sessions: Ok(everywhere),
        },
    );
    let all_rows = page(&mut app, 24);
    assert!(all_rows[0].contains("all folders"), "{all_rows:#?}");
    assert!(
        all_rows.iter().any(|line| line.contains("tune the build")),
        "{all_rows:#?}"
    );

    click(&mut app, this_col, 1, t0 + Duration::from_millis(800));
    let local_rows = page(&mut app, 24);
    assert!(local_rows[0].contains("/work/app"), "{local_rows:#?}");

    app.mouse_at(
        MouseEvent {
            kind: MouseEventKind::ScrollUp,
            column: 10,
            row: 5,
            modifiers: KeyModifiers::NONE,
        },
        t0 + Duration::from_millis(900),
    );
    let scrolled_up = page(&mut app, 24);
    assert!(
        scrolled_up
            .iter()
            .any(|line| line.starts_with("  › fix the login form")),
        "{scrolled_up:#?}"
    );
    assert!(
        scrolled_up
            .iter()
            .any(|line| line.contains("FULL_ANSWER_23_TOKEN")),
        "{scrolled_up:#?}"
    );

    let old_b2_row = list_row_of(&scrolled_up, "write release notes");
    let _ = app.take_reads();
    app.key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL));
    click(&mut app, all_col, 1, t0 + Duration::from_millis(1000));
    click(&mut app, 6, old_b2_row, t0 + Duration::from_millis(1050));
    assert!(
        app.take_switch().is_none(),
        "Ctrl+T must not resume on old row coords"
    );
    assert!(
        app.take_reads().is_none(),
        "Ctrl+T must not trigger scope loads"
    );

    let full_rows = page(&mut app, 24);
    assert!(
        full_rows[0].starts_with("── Transcript · fix the login form"),
        "{full_rows:#?}"
    );
    assert!(full_rows[23].contains("1 / "), "{full_rows:#?}");

    click(&mut app, all_col, 1, t0 + Duration::from_millis(1200));
    click(&mut app, 6, old_b2_row, t0 + Duration::from_millis(1250));
    click(&mut app, 6, old_b2_row, t0 + Duration::from_millis(1300));
    assert!(app.take_switch().is_none());
    assert!(app.take_reads().is_none());
    let _ = app.take_copy();
    let still_full = page(&mut app, 24);
    assert!(
        still_full[0].starts_with("── Transcript · "),
        "{still_full:#?}"
    );

    app.mouse_at(
        MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: 10,
            row: 6,
            modifiers: KeyModifiers::NONE,
        },
        t0 + Duration::from_millis(1350),
    );
    let scrolled_full = page(&mut app, 24);
    assert!(scrolled_full[23].contains("4 / "), "{scrolled_full:#?}");

    let target_row = row_of(&scrolled_full, "FULL_LINE_");
    let token_start = col_of(&scrolled_full[target_row as usize], "FULL_LINE_");
    let token_end = token_start + "FULL_LINE_00_TOKEN".len() as u16;
    for (kind, col) in [
        (MouseEventKind::Down(MouseButton::Left), token_start),
        (MouseEventKind::Drag(MouseButton::Left), token_end),
        (MouseEventKind::Up(MouseButton::Left), token_end),
    ] {
        app.mouse_at(
            MouseEvent {
                kind,
                column: col,
                row: target_row,
                modifiers: KeyModifiers::NONE,
            },
            t0 + Duration::from_millis(1400),
        );
    }
    let copied = app.take_copy().expect("Ctrl+T drag-select must copy");
    assert!(
        copied.starts_with("FULL_LINE_") && copied.ends_with("_TOKEN"),
        "{copied:?}"
    );

    app.mouse_at(
        MouseEvent {
            kind: MouseEventKind::ScrollUp,
            column: 10,
            row: 6,
            modifiers: KeyModifiers::NONE,
        },
        t0 + Duration::from_millis(1500),
    );
    let _ = page(&mut app, 24);
    assert!(app.take_copy().is_none());

    app.key(key(KeyCode::Esc));
    let back_list = page(&mut app, 24);
    assert!(back_list[0].starts_with("── Resume "), "{back_list:#?}");

    let b2_row = list_row_of(&back_list, "write release notes");
    click(&mut app, 6, b2_row, t0 + Duration::from_millis(2000));
    click(&mut app, 6, b2_row, t0 + Duration::from_millis(2500));
    assert!(
        app.take_switch().is_none(),
        "clicks > 400ms apart must not resume"
    );
    assert!(app.pager_frame(24).is_some());

    click(&mut app, 6, b2_row, t0 + Duration::from_millis(2700));
    assert!(app.pager_frame(24).is_none());
    assert_eq!(
        app.take_switch(),
        Some((Target::Resume("/sessions/b2.jsonl".into()), SessionEpoch(1)))
    );
}

#[test]
fn resume_picker_narrow_stacked_header_clicks_scope_sort_and_rows() {
    use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};

    let mut app = app_with(
        60,
        Options {
            cwd: "/work/app".into(),
            ..options()
        },
    );
    app.resize(60, 20);
    app.event(event(started(vec![])));
    app.take_submissions();
    typed(&mut app, "/resume");
    app.key(key(KeyCode::Enter));
    let (generation, _) = reads(&mut app);
    app.loaded(
        generation,
        Loaded::List {
            all: false,
            sessions: Ok(sessions()),
        },
    );
    let _ = app.take_reads();

    let rows = page(&mut app, 20);
    assert!(
        rows[2].contains("Scope This folder  All    Sort Updated  Created"),
        "{rows:#?}"
    );
    let created_col = rows[2].find("Created").expect("Created on row 2") as u16;
    let t0 = Instant::now();
    app.mouse_at(
        MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: created_col,
            row: 2,
            modifiers: KeyModifiers::NONE,
        },
        t0,
    );
    let sorted = page(&mut app, 20);
    assert!(
        sorted[4].contains("write release notes") && sorted[5].contains("fix the login form"),
        "{sorted:#?}"
    );

    app.mouse_at(
        MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 8,
            row: 4,
            modifiers: KeyModifiers::NONE,
        },
        t0 + Duration::from_millis(500),
    );
    app.mouse_at(
        MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 8,
            row: 4,
            modifiers: KeyModifiers::NONE,
        },
        t0 + Duration::from_millis(650),
    );
    assert_eq!(
        app.take_switch(),
        Some((Target::Resume("/sessions/b2.jsonl".into()), SessionEpoch(1)))
    );
}

#[test]
fn composer_mouse_selection_deletes_copies_and_clears_cleanly_in_app() {
    use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
    use ratatui_core::style::Modifier;

    let mut app = ready(80);
    app.resize(80, 20);
    typed(&mut app, "hello world!");
    let (frame, _) = app.main_frame();
    let composer_row = frame
        .iter()
        .position(|l| text(std::slice::from_ref(l))[0].contains("› hello world!"))
        .unwrap() as u16;
    let line = text(std::slice::from_ref(&frame[usize::from(composer_row)]))[0].clone();
    let byte_offset = line.find("world").unwrap();
    let start_col = tiechui_tui::wrap::width(&line[..byte_offset]) as u16;
    let end_col = start_col + 5;

    let t0 = Instant::now();
    app.mouse_at(
        MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: start_col,
            row: composer_row,
            modifiers: KeyModifiers::NONE,
        },
        t0,
    );
    app.mouse_at(
        MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            column: end_col,
            row: composer_row,
            modifiers: KeyModifiers::NONE,
        },
        t0,
    );
    app.mouse_at(
        MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            column: end_col,
            row: composer_row,
            modifiers: KeyModifiers::NONE,
        },
        t0,
    );

    // Auto-copied on release while keeping the selection highlighted in the composer.
    assert_eq!(app.take_copy().as_deref(), Some("world"));
    let (selected_frame, _) = app.main_frame();
    let reversed: String = selected_frame[usize::from(composer_row)]
        .spans
        .iter()
        .filter(|s| s.style.add_modifier.contains(Modifier::REVERSED))
        .map(|s| s.content.as_ref())
        .collect();
    assert_eq!(reversed, "world");

    // Ctrl+C copies the selection and clears highlight without clearing the draft.
    assert_eq!(
        app.key(with(KeyCode::Char('c'), KeyModifiers::CONTROL)),
        Exit::Running
    );
    assert_eq!(app.take_copy().as_deref(), Some("world"));
    assert!(
        text(&app.main_frame().0)
            .join("\n")
            .contains("› hello world!")
    );

    // Re-select via double-click and press Backspace to delete the entire word in one shot.
    app.mouse_at(
        MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: start_col + 1,
            row: composer_row,
            modifiers: KeyModifiers::NONE,
        },
        t0 + Duration::from_secs(1),
    );
    app.mouse_at(
        MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            column: start_col + 1,
            row: composer_row,
            modifiers: KeyModifiers::NONE,
        },
        t0 + Duration::from_secs(1),
    );
    app.mouse_at(
        MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: start_col + 1,
            row: composer_row,
            modifiers: KeyModifiers::NONE,
        },
        t0 + Duration::from_millis(1100),
    );
    app.mouse_at(
        MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            column: start_col + 1,
            row: composer_row,
            modifiers: KeyModifiers::NONE,
        },
        t0 + Duration::from_millis(1100),
    );
    assert_eq!(app.take_copy().as_deref(), Some("world"));
    app.key(key(KeyCode::Backspace));
    assert!(text(&app.main_frame().0).join("\n").contains("› hello !"));

    // Undo restores "world", then Esc clears selection without discarding draft.
    app.key(with(KeyCode::Char('-'), KeyModifiers::CONTROL));
    assert!(
        text(&app.main_frame().0)
            .join("\n")
            .contains("› hello world!")
    );
    app.mouse_at(
        MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: start_col,
            row: composer_row,
            modifiers: KeyModifiers::NONE,
        },
        t0 + Duration::from_secs(2),
    );
    app.mouse_at(
        MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            column: end_col,
            row: composer_row,
            modifiers: KeyModifiers::NONE,
        },
        t0 + Duration::from_secs(2),
    );
    app.mouse_at(
        MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            column: end_col,
            row: composer_row,
            modifiers: KeyModifiers::NONE,
        },
        t0 + Duration::from_secs(2),
    );
    let _ = app.take_copy();
    app.key(key(KeyCode::Esc));
    let (after_esc, _) = app.main_frame();
    assert!(
        after_esc[usize::from(composer_row)]
            .spans
            .iter()
            .all(|s| !s.style.add_modifier.contains(Modifier::REVERSED))
    );
    assert!(text(&after_esc).join("\n").contains("› hello world!"));
}

#[test]
fn non_ascii_ctrl_c_and_ctrl_d_clear_draft_and_quit() {
    let mut app = ready(80);
    typed(&mut app, "draft");
    // Russian layout Ctrl+C ('с') clears non-empty draft.
    assert_eq!(
        app.key(with(KeyCode::Char('с'), KeyModifiers::CONTROL)),
        Exit::Running
    );
    assert!(!text(&app.live().0).join("\n").contains("draft"));
    // Russian layout Ctrl+D ('в') quits on empty draft.
    assert_eq!(
        app.key(with(KeyCode::Char('в'), KeyModifiers::CONTROL)),
        Exit::Quit
    );
}

#[test]
fn slash_model_menu_displays_active_model_and_multi_image_paste_attaches_all() {
    use base64::{Engine, engine::general_purpose::STANDARD};
    let mut app = ready(80);
    app.event(event(EventKind::SessionUpdated {
        model: ModelInfo {
            provider: "openai".into(),
            id: "gpt-6.3-astra".into(),
            context_window: 200_000,
            reasoning: true,
            runtime_options: None,
            thinking_levels: vec![ThinkingLevel::Off, ThinkingLevel::High],
        },
        thinking: Some(ThinkingLevel::High),
        runtime_options: None,
        context: None,
        total: TokenUsage::default(),
    }));
    typed(&mut app, "/mod");
    let frame = text(&app.live().0).join("\n");
    assert!(
        frame.contains("gpt-6.3-astra · Switch the model"),
        "{frame}"
    );
    app.key(with(KeyCode::Char('c'), KeyModifiers::CONTROL));

    let dir = tempfile::tempdir().unwrap();
    let png = STANDARD
        .decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg==")
        .unwrap();
    let p1 = dir.path().join("Alice's first.png");
    let p2 = dir.path().join("second.png");
    std::fs::write(&p1, &png).unwrap();
    std::fs::write(&p2, &png).unwrap();
    app.paste(&format!("{}\n{}", p1.display(), p2.display()));
    app.key(key(KeyCode::Enter));
    let submitted = ops(&mut app);
    let Some(Op::UserInput { content, .. }) = submitted.last() else {
        panic!("expected UserInput, got {submitted:?}");
    };
    let images = content
        .iter()
        .filter(|part| matches!(part, InputContent::Image { .. }))
        .count();
    assert_eq!(images, 2, "{content:?}");
}
