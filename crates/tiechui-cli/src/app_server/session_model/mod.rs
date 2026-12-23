//! Seed-driven deterministic concurrency model checker for `app_server` session lifecycle.

mod actions;
mod invariants;
mod runner;
mod shrink;

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tiechui_protocol::app::{ResumeMode, SessionClosed, SessionEvent, Snapshot};
use tiechui_protocol::{
    Event, EventKind, InputContent, Item, ItemId, KnownItem, MessageId, SessionEpoch, Thread,
    ThreadId, Turn, TurnId, TurnStatus,
};
use tiechui_runtime::fake::SCRIPT_ENV;
use tiechui_session::SessionStore;
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;

use self::actions::{
    BackgroundStep, ModelAction, SequenceConfig, SessionRpcAction, SubmitOpKind, generate_sequence,
};
use self::invariants::{
    InvariantId, ModelObserver, ReplyInfo, RequestKind, SentRequest, SnapshotReplyInfo,
};
use self::runner::{RunStats, SessionTemplate, run_actions, run_seeds_sequential};
use self::shrink::{format_counterexample, shrink_counterexample, shrink_with_probe};
use crate::app_server::{Live, Server, lock};

fn default_fake_script() -> Value {
    let turns: Vec<Value> = (0..12)
        .map(|i| {
            if i % 2 == 1 {
                json!({
                    "steps": [
                        { "op": "text", "text": format!("reply-{i}") },
                        { "op": "subagent", "id": format!("bg-{i}"), "name": "worker", "phase": "spawn" },
                        { "op": "turn_end", "status": "completed" },
                        { "op": "sleep", "ms": 25 },
                        {
                            "op": "subagent",
                            "id": format!("bg-{i}"),
                            "name": "worker",
                            "final": "completed",
                            "steps": [{ "op": "text", "text": format!("bg-done-{i}") }],
                            "phase": "output"
                        },
                        { "op": "idle" }
                    ]
                })
            } else {
                json!({
                    "steps": [
                        { "op": "text", "text": format!("reply-{i}") },
                        { "op": "sleep", "ms": 20 },
                        { "op": "turn_end", "status": "completed" },
                        { "op": "idle" }
                    ]
                })
            }
        })
        .collect();
    json!({
        "steer": "accept",
        "turns": turns,
    })
}

fn model_test_home(marker: &str, test_name: &str) -> Option<PathBuf> {
    let home = super::tests::isolated_home_child_with(marker, test_name, |cmd, home| {
        let script_path = home.join("fake-script.json");
        std::fs::write(&script_path, default_fake_script().to_string()).expect("write fake script");
        cmd.env(SCRIPT_ENV, &script_path).env("PATH", "");
    })?;
    let script = std::env::var_os(SCRIPT_ENV)
        .expect("CHUI_FAKE_RUNTIME_SCRIPT must be set inside isolated session_model child");
    assert!(
        Path::new(&script).is_file(),
        "fake runtime script missing at {}",
        Path::new(&script).display()
    );
    Some(home)
}

fn open_path_action(client: usize, slot: usize) -> ModelAction {
    ModelAction::Rpc(SessionRpcAction::OpenPath {
        client,
        slot,
        with_resume: false,
        bad_model: false,
    })
}

fn close_action(client: usize, slot: usize, keep_running: bool) -> ModelAction {
    ModelAction::Rpc(SessionRpcAction::Close {
        client,
        slot,
        keep_running,
    })
}

fn submit_action(client: usize, slot: usize, op: SubmitOpKind) -> ModelAction {
    ModelAction::Rpc(SessionRpcAction::Submit { client, slot, op })
}

fn clean_sequence_config() -> SequenceConfig {
    SequenceConfig {
        symlink_home_every: 0,
        ..SequenceConfig::default()
    }
}

fn make_forged_live(dir: &Path, name: &str) -> Arc<Live> {
    let (tx, _rx) = mpsc::channel(1);
    let (_ready_tx, started) = watch::channel(None);
    Live::native_for_test(
        dir.join(name),
        dir.to_path_buf(),
        tx,
        Arc::new(Mutex::new(Default::default())),
        started,
    )
}

fn forged_thread_started_event(thread_id: &ThreadId, epoch: u64, turns: Vec<Turn>) -> Event {
    Event {
        submission_id: None,
        thread_id: thread_id.clone(),
        epoch: SessionEpoch(epoch),
        event: EventKind::ThreadStarted {
            thread: Thread {
                id: thread_id.clone(),
                epoch: SessionEpoch(epoch),
                turns,
            },
            replay: false,
        },
    }
}

fn forged_user_item(item_id: &str, mid: &str, text: &str) -> Item {
    Item::Known(KnownItem::UserMessage {
        id: ItemId(item_id.into()),
        message_id: Some(MessageId(mid.into())),
        content: vec![InputContent::Text {
            text: text.to_owned(),
        }],
        client_id: None,
    })
}

#[test]
fn two_clients_opening_same_path_is_seed_deterministic() {
    let Some(home) = model_test_home(
        "TC_SESSION_MODEL_TWO_OPEN",
        "app_server::session_model::two_clients_opening_same_path_is_seed_deterministic",
    ) else {
        return;
    };
    let config = SequenceConfig {
        client_count: 2,
        session_slots: 1,
        preseeded_slots: 1,
        min_steps: 4,
        max_steps: 4,
        symlink_home_every: 0,
        group_every: 0,
    };
    let actions_c0_first = vec![
        open_path_action(0, 0),
        open_path_action(1, 0),
        ModelAction::AdvanceInFlight { pick: 0 },
        ModelAction::AdvanceInFlight { pick: 0 },
    ];
    let actions_c1_first = vec![
        open_path_action(0, 0),
        open_path_action(1, 0),
        ModelAction::AdvanceInFlight { pick: 1 },
        ModelAction::AdvanceInFlight { pick: 0 },
    ];

    let run_a1 = run_actions(&home, 1, &config, &actions_c0_first);
    let run_a2 = run_actions(&home, 1, &config, &actions_c0_first);
    let run_b1 = run_actions(&home, 2, &config, &actions_c1_first);
    let run_b2 = run_actions(&home, 2, &config, &actions_c1_first);

    assert!(run_a1.violations.is_empty(), "{:?}", run_a1.violations);
    assert!(run_b1.violations.is_empty(), "{:?}", run_b1.violations);
    assert!(!run_a1.digest.is_empty(), "replay digest must be non-empty");
    assert_eq!(run_a1.digest, run_a2.digest);
    assert_eq!(run_a1.trace, run_a2.trace);
    assert_eq!(run_b1.digest, run_b2.digest);
    assert_eq!(run_b1.trace, run_b2.trace);
    assert_ne!(run_a1.digest, run_b1.digest);
    assert!(run_a1.trace.iter().any(|l| l == "poll:R0:pending"));
    assert!(run_b1.trace.iter().any(|l| l == "poll:R1:pending"));

    let pos_r0_a = run_a1
        .trace
        .iter()
        .position(|l| l.starts_with("poll:R0:"))
        .unwrap();
    let pos_r1_a = run_a1
        .trace
        .iter()
        .position(|l| l.starts_with("poll:R1:"))
        .unwrap();
    assert!(pos_r0_a < pos_r1_a);

    let pos_r0_b = run_b1
        .trace
        .iter()
        .position(|l| l.starts_with("poll:R0:"))
        .unwrap();
    let pos_r1_b = run_b1
        .trace
        .iter()
        .position(|l| l.starts_with("poll:R1:"))
        .unwrap();
    assert!(pos_r1_b < pos_r0_b);
}

fn assert_subset_exercised(totals: &RunStats) {
    assert!(totals.open_new_sent > 0, "open_new: {totals:?}");
    assert!(totals.open_path_sent > 0, "open_path: {totals:?}");
    assert!(totals.close_sent > 0, "close: {totals:?}");
    assert!(totals.submit_sent > 0, "submit: {totals:?}");
    assert!(totals.reload_sent > 0, "reload: {totals:?}");
    assert!(totals.snapshot_sent > 0, "snapshot: {totals:?}");
    assert!(totals.switch_runtime_sent > 0, "switch_runtime: {totals:?}");
    assert!(
        totals.switch_runtime_ok > 0,
        "switch_runtime_ok: {totals:?}"
    );
    assert!(
        totals.keep_running_on_busy > 0,
        "keep_running_on_busy: {totals:?}"
    );
    assert!(
        totals.injected_failures_fired > 0,
        "injected_failures_fired: {totals:?}"
    );
    assert!(
        totals.message_ids_delivered > 0,
        "message_ids_delivered: {totals:?}"
    );
    assert!(totals.disconnects > 0, "disconnect: {totals:?}");
    assert!(totals.reconnects > 0, "reconnect: {totals:?}");
    assert!(totals.ok_replies > 0, "ok_replies: {totals:?}");
    assert!(totals.err_replies > 0, "err_replies: {totals:?}");
    assert!(totals.concurrent_polls > 0, "concurrent_polls: {totals:?}");
    assert!(
        totals.multi_ready_polls > 0,
        "multi_ready_polls: {totals:?}"
    );
    assert_eq!(
        totals.client_queue_overflows, 0,
        "unexpected client queue overflow would depend on HashMap order in enqueue_broadcast"
    );
    #[cfg(feature = "workspace")]
    {
        assert!(totals.group_send_sent > 0, "group_send: {totals:?}");
        assert!(
            totals.group_viewer_open_sent > 0,
            "group_viewer_open: {totals:?}"
        );
        assert!(
            totals.group_seat_open_sent > 0,
            "group_seat_open: {totals:?}"
        );
        assert!(
            totals.group_seat_release_sent > 0,
            "group_seat_release: {totals:?}"
        );
    }
    let total_opens = totals.opens_completed_during_actions + totals.opens_completed_during_drain;
    assert!(total_opens > 0, "no opens completed: {totals:?}");
    let open_action_share = totals.opens_completed_during_actions as f64 / total_opens as f64;
    assert!(
        open_action_share >= 0.50,
        "expected >=50% of opens to complete during actions, got {:.1}% ({}/{})",
        open_action_share * 100.0,
        totals.opens_completed_during_actions,
        total_opens
    );
}

#[test]
fn fixed_seed_subset_passes_and_replays_identically() {
    let Some(home) = model_test_home(
        "TC_SESSION_MODEL_SUBSET",
        "app_server::session_model::fixed_seed_subset_passes_and_replays_identically",
    ) else {
        return;
    };
    let config = clean_sequence_config();
    let seeds: Vec<u64> = (1..=64).collect();
    let mut totals = RunStats::default();
    let first_runs = run_seeds_sequential(&home, &seeds, &config);
    let replayed = run_seeds_sequential(&home, &seeds, &config);
    for ((seed, first), (replayed_seed, report)) in first_runs.iter().zip(replayed.iter()) {
        assert_eq!(seed, replayed_seed);
        assert_eq!(
            first.digest, report.digest,
            "seed {seed} replay diverged!\nfirst={:#?}\nsecond={:#?}",
            first.trace, report.trace
        );
        assert_eq!(first.trace, report.trace);
        let sig_a: Vec<(InvariantId, usize, &str)> = first
            .violations
            .iter()
            .map(|v| (v.id, v.step, v.message.as_str()))
            .collect();
        let sig_b: Vec<(InvariantId, usize, &str)> = report
            .violations
            .iter()
            .map(|v| (v.id, v.step, v.message.as_str()))
            .collect();
        assert_eq!(sig_a, sig_b, "seed {seed} violation signature diverged");
        assert!(
            report.violations.is_empty(),
            "seed {seed} reported violations: {:?}",
            report.violations
        );
        totals.merge(&report.stats);
    }
    assert_subset_exercised(&totals);
}

#[test]
fn disconnect_holding_two_close_pending_sessions_replays_deterministically() {
    let Some(home) = model_test_home(
        "TC_SESSION_MODEL_DISC_TWO",
        "app_server::session_model::disconnect_holding_two_close_pending_sessions_replays_deterministically",
    ) else {
        return;
    };
    let config = SequenceConfig {
        client_count: 2,
        session_slots: 2,
        preseeded_slots: 2,
        min_steps: 20,
        max_steps: 20,
        symlink_home_every: 0,
        group_every: 0,
    };
    let mut actions = vec![
        open_path_action(0, 0),
        open_path_action(1, 0),
        open_path_action(0, 1),
        open_path_action(1, 1),
    ];
    for _ in 0..4 {
        actions.push(ModelAction::SettleInFlight { pick: 0 });
    }
    actions.extend([
        submit_action(1, 0, SubmitOpKind::InputBlocked(true)),
        submit_action(1, 1, SubmitOpKind::InputBlocked(true)),
        ModelAction::SettleInFlight { pick: 0 },
        ModelAction::SettleInFlight { pick: 0 },
        ModelAction::Background(BackgroundStep::Yield),
        close_action(0, 0, false),
        close_action(0, 1, false),
        ModelAction::SettleInFlight { pick: 0 },
        ModelAction::SettleInFlight { pick: 0 },
        ModelAction::Disconnect { client: 1 },
        ModelAction::Background(BackgroundStep::Yield),
        ModelAction::Background(BackgroundStep::FlushBlocking),
        open_path_action(0, 0),
        open_path_action(0, 1),
        ModelAction::AdvanceInFlight { pick: 0 },
        ModelAction::AdvanceInFlight { pick: 1 },
        ModelAction::Background(BackgroundStep::FlushBlocking),
        ModelAction::Background(BackgroundStep::Yield),
    ]);
    let baseline = run_actions(&home, 999, &config, &actions);
    assert!(baseline.violations.is_empty(), "{:?}", baseline.violations);
    for trial in 1..25 {
        let again = run_actions(&home, 999, &config, &actions);
        assert_eq!(
            baseline.digest, again.digest,
            "trial {trial} diverged on two-session disconnect!\nbaseline={:#?}\nagain={:#?}",
            baseline.trace, again.trace
        );
    }
}

#[test]
fn background_work_keep_running_close_replays_deterministically() {
    let Some(home) = model_test_home(
        "TC_SESSION_MODEL_BG_WORK_DET",
        "app_server::session_model::background_work_keep_running_close_replays_deterministically",
    ) else {
        return;
    };
    let config = SequenceConfig {
        client_count: 2,
        session_slots: 1,
        preseeded_slots: 1,
        min_steps: 20,
        max_steps: 20,
        symlink_home_every: 0,
        group_every: 0,
    };
    let actions = vec![
        open_path_action(0, 0),
        ModelAction::SettleInFlight { pick: 0 },
        submit_action(0, 0, SubmitOpKind::UserInputFollowUp),
        ModelAction::SettleInFlight { pick: 0 },
        ModelAction::Background(BackgroundStep::Tick),
        ModelAction::Background(BackgroundStep::FlushBlocking),
        ModelAction::Background(BackgroundStep::Yield),
        submit_action(0, 0, SubmitOpKind::UserInputFollowUp),
        ModelAction::SettleInFlight { pick: 0 },
        ModelAction::Background(BackgroundStep::FlushBlocking),
        ModelAction::Background(BackgroundStep::Yield),
        close_action(0, 0, true),
        ModelAction::SettleInFlight { pick: 0 },
        ModelAction::Background(BackgroundStep::Tick),
        ModelAction::Background(BackgroundStep::FlushBlocking),
        ModelAction::Background(BackgroundStep::Yield),
        ModelAction::Background(BackgroundStep::Tick),
        ModelAction::Background(BackgroundStep::FlushBlocking),
        ModelAction::Background(BackgroundStep::Yield),
    ];
    let baseline = run_actions(&home, 777, &config, &actions);
    assert!(baseline.violations.is_empty(), "{:?}", baseline.violations);
    assert!(
        baseline.stats.keep_running_on_busy > 0,
        "expected keep_running while busy/background work active: {:?}",
        baseline.stats
    );
    assert!(
        baseline.stats.background_closed_seen > 0,
        "expected notify_background_closed to emit session/closed: {:?}",
        baseline.stats
    );
    for trial in 1..30 {
        let again = run_actions(&home, 777, &config, &actions);
        assert_eq!(
            baseline.digest, again.digest,
            "trial {trial} diverged under Server::pump select! with background work!\nbaseline={:#?}\nagain={:#?}",
            baseline.trace, again.trace
        );
    }
}

#[test]
fn known_counterexample_symlink_home_second_open_fails_writer_lock() {
    let Some(home) = model_test_home(
        "TC_SESSION_MODEL_SYMLINK_CX",
        "app_server::session_model::known_counterexample_symlink_home_second_open_fails_writer_lock",
    ) else {
        return;
    };
    let config = SequenceConfig {
        client_count: 2,
        session_slots: 1,
        preseeded_slots: 1,
        min_steps: 4,
        max_steps: 4,
        symlink_home_every: 1,
        group_every: 0,
    };
    let actions = vec![
        open_path_action(0, 0),
        ModelAction::SettleInFlight { pick: 0 },
        open_path_action(1, 0),
        ModelAction::SettleInFlight { pick: 0 },
    ];
    let report = run_actions(&home, 16, &config, &actions);
    assert!(report.symlink_home);
    assert!(
        report.violations.is_empty(),
        "symlink-home second open should pass with zero violations, got {:?}",
        report.violations
    );
}

#[test]
fn known_counterexample_reload_concurrent_open_fails_writer_lock() {
    let Some(home) = model_test_home(
        "TC_SESSION_MODEL_RELOAD_OPEN_CX",
        "app_server::session_model::known_counterexample_reload_concurrent_open_fails_writer_lock",
    ) else {
        return;
    };
    let config = SequenceConfig {
        client_count: 3,
        session_slots: 1,
        preseeded_slots: 1,
        min_steps: 6,
        max_steps: 6,
        symlink_home_every: 0,
        group_every: 0,
    };
    let actions = vec![
        open_path_action(2, 0),
        ModelAction::SettleInFlight { pick: 0 },
        ModelAction::Rpc(SessionRpcAction::Reload { client: 1, slot: 0 }),
        open_path_action(1, 0),
        ModelAction::AdvanceInFlight { pick: 0 },
    ];
    let report = run_actions(&home, 8, &config, &actions);
    assert!(
        report.violations.is_empty(),
        "reload + concurrent open should pass with zero violations, got {:?}",
        report.violations
    );
}

#[cfg(feature = "workspace")]
#[test]
fn known_counterexample_group_fork_races_viewer_open() {
    let Some(home) = model_test_home(
        "TC_SESSION_MODEL_FORK_VIEWER_CX",
        "app_server::session_model::known_counterexample_group_fork_races_viewer_open",
    ) else {
        return;
    };
    let config = SequenceConfig {
        client_count: 2,
        session_slots: 1,
        preseeded_slots: 1,
        min_steps: 2,
        max_steps: 2,
        symlink_home_every: 0,
        group_every: 1,
    };
    let actions = vec![
        ModelAction::Rpc(SessionRpcAction::Group(
            actions::GroupAction::OpenSeatFork {
                client: 1,
                source_seat: 1,
                batch: true,
            },
        )),
        ModelAction::Rpc(SessionRpcAction::Group(
            actions::GroupAction::ViewerOpenMember { client: 0, seat: 1 },
        )),
    ];
    let report = run_actions(&home, 231, &config, &actions);
    assert!(
        report.violations.is_empty(),
        "group fork + viewer open should pass with zero violations, got {:?}",
        report.violations
    );
}

#[test]
fn shrinker_minimizes_and_confirms_failing_sequence() {
    let padded_actions = vec![
        ModelAction::Background(BackgroundStep::Yield),
        ModelAction::Background(BackgroundStep::Tick),
        open_path_action(0, 0),
        ModelAction::SettleInFlight { pick: 5 },
        ModelAction::Background(BackgroundStep::Yield),
        ModelAction::Rpc(SessionRpcAction::Snapshot { client: 0, slot: 0 }),
        ModelAction::SettleInFlight { pick: 3 },
        open_path_action(1, 0),
        ModelAction::SettleInFlight { pick: 7 },
        ModelAction::Background(BackgroundStep::FlushBlocking),
    ];
    let shrunk = shrink_with_probe(
        16,
        true,
        &padded_actions,
        InvariantId::UnexpectedErrorReply,
        |candidate| {
            let first = candidate.iter().position(|a| {
                matches!(
                    a,
                    ModelAction::Rpc(SessionRpcAction::OpenPath { client: 0, .. })
                )
            })?;
            let settled = candidate[first + 1..]
                .iter()
                .position(|a| {
                    matches!(
                        a,
                        ModelAction::SettleInFlight { .. } | ModelAction::AdvanceInFlight { .. }
                    )
                })
                .map(|off| first + 1 + off)?;
            let second = candidate[settled + 1..].iter().position(|a| {
                matches!(
                    a,
                    ModelAction::Rpc(SessionRpcAction::OpenPath { client: 1, .. })
                )
            })?;
            Some(invariants::InvariantViolation {
                id: InvariantId::UnexpectedErrorReply,
                step: settled + 1 + second,
                message: "synthetic shrinker probe violation".into(),
                detail: "cannot acquire writer lock".into(),
            })
        },
    )
    .expect("shrinker must reproduce and minimize violation");
    assert!(shrunk.confirmed);
    assert!(
        shrunk.actions.len() < padded_actions.len(),
        "expected shrunk length < {}, got {}",
        padded_actions.len(),
        shrunk.actions.len()
    );
    assert!(
        shrunk.actions.len() <= 4,
        "expected minimal sequence <= 4 actions, got {}: {:?}",
        shrunk.actions.len(),
        shrunk.actions
    );
    let formatted = format_counterexample(&shrunk);
    assert!(formatted.contains("seed=16"), "{formatted}");
    assert!(formatted.contains("confirmed=true"), "{formatted}");
}

#[test]
fn forged_trace_triggers_single_live_instance() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::new(dir.path().join("home"));
    let live_a = make_forged_live(dir.path(), "same.jsonl");
    let live_b = make_forged_live(dir.path(), "same.jsonl");

    let mut obs = ModelObserver::new();
    let tid = live_a.thread_id.clone();
    lock(&server.sessions).insert(tid.clone(), live_a.clone());
    obs.check_step(0, &server);
    assert!(obs.violations.is_empty(), "{:?}", obs.violations);

    lock(&server.sessions).insert(tid, live_b.clone());
    obs.check_step(1, &server);
    assert!(
        obs.violations
            .iter()
            .any(|v| v.id == InvariantId::SingleLiveInstance),
        "{:?}",
        obs.violations
    );
    drop(live_a);
    drop(live_b);
}

#[test]
fn forged_trace_triggers_exactly_one_reply() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let server = Server::new(home.clone());
    let mut obs = ModelObserver::new();
    obs.record_request_sent(
        SentRequest {
            client_slot: 0,
            client_id: 1,
            req_id: 1,
            method: "session/open",
            kind: RequestKind::OpenNew,
            group_active_seats: 0,
            seat_is_derived: false,
            open_failure_armed: false,
        },
        &server,
    );
    obs.record_reply_received(
        ReplyInfo {
            step: 0,
            client_id: 1,
            req_id: 1,
            has_result: true,
            has_error: false,
            error: None,
        },
        &server,
    );
    obs.record_reply_received(
        ReplyInfo {
            step: 1,
            client_id: 1,
            req_id: 1,
            has_result: true,
            has_error: false,
            error: None,
        },
        &server,
    );
    obs.record_request_sent(
        SentRequest {
            client_slot: 0,
            client_id: 1,
            req_id: 2,
            method: "session/close",
            kind: RequestKind::Close {
                thread_id: ThreadId("t-1".into()),
                keep_running: false,
            },
            group_active_seats: 0,
            seat_is_derived: false,
            open_failure_armed: false,
        },
        &server,
    );
    obs.record_request_future_done(1, 2);
    obs.check_final(2, &server, &home, 0, &[], &HashSet::new());
    let msgs: Vec<&str> = obs
        .violations
        .iter()
        .filter(|v| v.id == InvariantId::ExactlyOneReply)
        .map(|v| v.message.as_str())
        .collect();
    assert!(
        msgs.contains(&"request received multiple replies"),
        "{msgs:?}"
    );
    assert!(
        msgs.contains(&"request did not receive exactly one reply"),
        "{msgs:?}"
    );
}

#[test]
fn forged_trace_triggers_session_file_integrity() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let server = Server::new(home.clone());
    let corrupt_path = dir.path().join("corrupt.jsonl");
    std::fs::write(&corrupt_path, "{not-valid-json\n").unwrap();

    let mut obs = ModelObserver::new();
    obs.register_known_path(&corrupt_path);
    obs.check_final(1, &server, &home, 0, &[], &HashSet::new());
    assert!(
        obs.violations
            .iter()
            .any(|v| v.id == InvariantId::SessionFileIntegrity),
        "expected SessionFileIntegrity, got {:?}",
        obs.violations
    );
    assert!(
        !obs.violations
            .iter()
            .any(|v| v.id == InvariantId::SingleLiveInstance),
        "corrupt file must not report as SingleLiveInstance: {:?}",
        obs.violations
    );
}

#[test]
fn forged_trace_triggers_unexpected_error_reply() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::new(dir.path().join("home"));
    let (cid, _out, _rx) = server.add_client();
    let mut obs = ModelObserver::new();
    obs.record_request_sent(
        SentRequest {
            client_slot: 0,
            client_id: cid,
            req_id: 1,
            method: "session/open",
            kind: RequestKind::OpenPath {
                path: dir.path().join("s.jsonl"),
                thread_id: Some(ThreadId("t-1".into())),
                resume: None,
                bad_model: false,
            },
            group_active_seats: 0,
            seat_is_derived: false,
            open_failure_armed: false,
        },
        &server,
    );
    obs.record_reply_received(
        ReplyInfo {
            step: 1,
            client_id: cid,
            req_id: 1,
            has_result: false,
            has_error: true,
            error: Some((-32000, "cannot acquire writer lock")),
        },
        &server,
    );
    obs.record_request_sent(
        SentRequest {
            client_slot: 0,
            client_id: cid,
            req_id: 2,
            method: "session/open",
            kind: RequestKind::OpenNew,
            group_active_seats: 0,
            seat_is_derived: false,
            open_failure_armed: false,
        },
        &server,
    );
    obs.record_reply_received(
        ReplyInfo {
            step: 2,
            client_id: cid,
            req_id: 2,
            has_result: false,
            has_error: true,
            error: Some((-32000, "client disconnected")),
        },
        &server,
    );
    assert!(
        obs.violations
            .iter()
            .any(|v| v.id == InvariantId::UnexpectedErrorReply
                && v.detail.contains("cannot acquire writer lock")),
        "{:?}",
        obs.violations
    );
}

#[test]
fn forged_trace_triggers_group_turn_opens_session() {
    let thread = ThreadId("t-1".into());
    for error in ["cannot acquire writer lock: would block", "session ended"] {
        let mut obs = ModelObserver::new();
        obs.record_group_turn_error(1, &thread, "interrupted by user");
        assert!(obs.violations.is_empty(), "{:?}", obs.violations);
        obs.record_group_turn_error(2, &thread, error);
        assert_eq!(
            obs.violations
                .iter()
                .map(|v| (v.id, v.step))
                .collect::<Vec<_>>(),
            [(InvariantId::GroupTurnOpensSession, 2)],
            "{error}"
        );
    }
}

#[test]
fn forged_trace_triggers_open_session_stays_registered() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::new(dir.path().join("home"));
    let (cid, _out, _rx) = server.add_client();
    let live = make_forged_live(dir.path(), "open.jsonl");
    let tid = live.thread_id.clone();
    lock(&server.sessions).insert(tid.clone(), live.clone());

    let mut obs = ModelObserver::new();
    obs.record_request_sent(
        SentRequest {
            client_slot: 0,
            client_id: cid,
            req_id: 1,
            method: "session/open",
            kind: RequestKind::OpenPath {
                path: live.path.clone(),
                thread_id: Some(tid.clone()),
                resume: None,
                bad_model: false,
            },
            group_active_seats: 0,
            seat_is_derived: false,
            open_failure_armed: false,
        },
        &server,
    );
    let snap = Snapshot {
        thread_id: tid.clone(),
        inline_visuals: false,
        path: live.path.display().to_string(),
        cwd: dir.path().display().to_string(),
        worktree: None,
        seq: 1,
        events: vec![forged_thread_started_event(&tid, 0, vec![])],
        mode: Some(ResumeMode::Full),
        resume_token: Some("s:boot:1:1".into()),
        runtime: Some("fake".into()),
        capabilities: None,
        runtime_options: None,
        items_revision: Some(1),
    };
    obs.record_snapshot_reply(
        SnapshotReplyInfo {
            step: 1,
            client_slot: 0,
            client_id: cid,
            req_id: 1,
            snap: &snap,
        },
        &server,
    );
    obs.check_step(1, &server);
    assert!(obs.violations.is_empty(), "{:?}", obs.violations);

    lock(&server.sessions).remove(&tid);
    obs.check_step(2, &server);
    assert!(
        obs.violations
            .iter()
            .any(|v| v.id == InvariantId::OpenSessionStaysRegistered),
        "{:?}",
        obs.violations
    );
}

#[test]
fn forged_trace_triggers_closed_session_ends() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let server = Server::new(home.clone());
    let (cid, _out, _rx) = server.add_client();
    let live = make_forged_live(dir.path(), "closed-leak.jsonl");
    let tid = live.thread_id.clone();
    lock(&server.sessions).insert(tid.clone(), live.clone());

    let snap = Snapshot {
        thread_id: tid.clone(),
        inline_visuals: false,
        path: live.path.display().to_string(),
        cwd: dir.path().display().to_string(),
        worktree: None,
        seq: 1,
        events: vec![forged_thread_started_event(&tid, 0, vec![])],
        mode: Some(ResumeMode::Full),
        resume_token: Some("s:boot:1:1".into()),
        runtime: Some("fake".into()),
        capabilities: None,
        runtime_options: None,
        items_revision: Some(1),
    };

    let mut obs = ModelObserver::new();
    obs.record_request_sent(
        SentRequest {
            client_slot: 0,
            client_id: cid,
            req_id: 1,
            method: "session/open",
            kind: RequestKind::OpenPath {
                path: live.path.clone(),
                thread_id: Some(tid.clone()),
                resume: None,
                bad_model: false,
            },
            group_active_seats: 0,
            seat_is_derived: false,
            open_failure_armed: false,
        },
        &server,
    );
    obs.record_reply_received(
        ReplyInfo {
            step: 1,
            client_id: cid,
            req_id: 1,
            has_result: true,
            has_error: false,
            error: None,
        },
        &server,
    );
    obs.record_snapshot_reply(
        SnapshotReplyInfo {
            step: 1,
            client_slot: 0,
            client_id: cid,
            req_id: 1,
            snap: &snap,
        },
        &server,
    );
    obs.record_request_sent(
        SentRequest {
            client_slot: 0,
            client_id: cid,
            req_id: 2,
            method: "session/open",
            kind: RequestKind::OpenPath {
                path: live.path.clone(),
                thread_id: Some(tid.clone()),
                resume: None,
                bad_model: false,
            },
            group_active_seats: 0,
            seat_is_derived: false,
            open_failure_armed: false,
        },
        &server,
    );
    obs.record_request_sent(
        SentRequest {
            client_slot: 0,
            client_id: cid,
            req_id: 3,
            method: "session/close",
            kind: RequestKind::Close {
                thread_id: tid.clone(),
                keep_running: false,
            },
            group_active_seats: 0,
            seat_is_derived: false,
            open_failure_armed: false,
        },
        &server,
    );
    obs.record_reply_received(
        ReplyInfo {
            step: 2,
            client_id: cid,
            req_id: 3,
            has_result: true,
            has_error: false,
            error: None,
        },
        &server,
    );
    obs.record_reply_received(
        ReplyInfo {
            step: 3,
            client_id: cid,
            req_id: 2,
            has_result: true,
            has_error: false,
            error: None,
        },
        &server,
    );
    obs.record_snapshot_reply(
        SnapshotReplyInfo {
            step: 3,
            client_slot: 0,
            client_id: cid,
            req_id: 2,
            snap: &snap,
        },
        &server,
    );
    obs.check_final(4, &server, &home, 0, &[], &HashSet::new());
    assert!(
        obs.violations
            .iter()
            .any(|v| v.id == InvariantId::ClosedSessionEnds),
        "{:?}",
        obs.violations
    );

    let mut obs_keep = ModelObserver::new();
    obs_keep.record_request_sent(
        SentRequest {
            client_slot: 0,
            client_id: cid,
            req_id: 1,
            method: "session/open",
            kind: RequestKind::OpenPath {
                path: live.path.clone(),
                thread_id: Some(tid.clone()),
                resume: None,
                bad_model: false,
            },
            group_active_seats: 0,
            seat_is_derived: false,
            open_failure_armed: false,
        },
        &server,
    );
    obs_keep.record_reply_received(
        ReplyInfo {
            step: 1,
            client_id: cid,
            req_id: 1,
            has_result: true,
            has_error: false,
            error: None,
        },
        &server,
    );
    obs_keep.record_snapshot_reply(
        SnapshotReplyInfo {
            step: 1,
            client_slot: 0,
            client_id: cid,
            req_id: 1,
            snap: &snap,
        },
        &server,
    );
    let busy_turn = Turn {
        id: TurnId("turn-busy".into()),
        items: vec![],
        status: TurnStatus::InProgress,
        started_at: 1,
        ended_at: None,
        error: None,
        model: None,
    };
    obs_keep.record_session_event(
        2,
        0,
        cid,
        &SessionEvent {
            seq: 2,
            event: Event {
                submission_id: None,
                thread_id: tid.clone(),
                epoch: SessionEpoch(0),
                event: EventKind::TurnStarted {
                    turn: busy_turn.clone(),
                },
            },
        },
        &server,
    );
    obs_keep.record_request_sent(
        SentRequest {
            client_slot: 0,
            client_id: cid,
            req_id: 2,
            method: "session/close",
            kind: RequestKind::Close {
                thread_id: tid.clone(),
                keep_running: true,
            },
            group_active_seats: 0,
            seat_is_derived: false,
            open_failure_armed: false,
        },
        &server,
    );
    obs_keep.record_reply_received(
        ReplyInfo {
            step: 3,
            client_id: cid,
            req_id: 2,
            has_result: true,
            has_error: false,
            error: None,
        },
        &server,
    );
    obs_keep.check_final(4, &server, &home, 0, &[], &HashSet::new());
    assert!(
        !obs_keep
            .violations
            .iter()
            .any(|v| v.id == InvariantId::ClosedSessionEnds),
        "keep_running with active turn must not violate ClosedSessionEnds: {:?}",
        obs_keep.violations
    );
    obs_keep.record_session_event(
        5,
        0,
        cid,
        &SessionEvent {
            seq: 3,
            event: Event {
                submission_id: None,
                thread_id: tid.clone(),
                epoch: SessionEpoch(0),
                event: EventKind::TurnCompleted {
                    turn: Turn {
                        status: TurnStatus::Completed,
                        ended_at: Some(2),
                        ..busy_turn
                    },
                },
            },
        },
        &server,
    );
    obs_keep.check_final(6, &server, &home, 0, &[], &HashSet::new());
    assert!(
        obs_keep
            .violations
            .iter()
            .any(|v| v.id == InvariantId::ClosedSessionEnds),
        "closed session remaining registered after turn completes must violate ClosedSessionEnds: {:?}",
        obs_keep.violations
    );
}

#[test]
fn forged_trace_triggers_no_stale_session_closed() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::new(dir.path().join("home"));
    let (cid, _out, _rx) = server.add_client();
    let live = make_forged_live(dir.path(), "reopened.jsonl");
    let tid = live.thread_id.clone();
    lock(&server.sessions).insert(tid.clone(), live);

    let mut obs = ModelObserver::new();
    obs.record_session_closed_notice(
        1,
        0,
        cid,
        &SessionClosed {
            thread_id: tid,
            error: None,
        },
        &server,
        false,
    );
    assert!(
        obs.violations
            .iter()
            .any(|v| v.id == InvariantId::NoStaleSessionClosed),
        "{:?}",
        obs.violations
    );
}

#[test]
fn forged_trace_triggers_leases_and_reservations_zero() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    std::fs::create_dir_all(home.join("run")).unwrap();
    let server = Server::new(home.clone());
    lock(&server.opening).insert(dir.path().join("leaked.jsonl"), Vec::new());
    std::fs::write(home.join("run/task-session-leaked.json"), "{}").unwrap();

    let mut obs = ModelObserver::new();
    obs.check_final(1, &server, &home, 0, &[], &HashSet::new());
    obs.check_post_shutdown(2, &server, &home);
    let msgs: Vec<&str> = obs
        .violations
        .iter()
        .filter(|v| v.id == InvariantId::LeasesAndReservationsZero)
        .map(|v| v.message.as_str())
        .collect();
    assert!(
        msgs.contains(&"server.opening retained leaked open reservations at quiescence"),
        "{msgs:?}"
    );
    assert!(
        msgs.contains(&"session credential files leaked in home/run after shutdown"),
        "{msgs:?}"
    );
}

#[test]
fn forged_trace_triggers_no_old_instance_events() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::new(dir.path().join("home"));
    let (cid, _out, _rx) = server.add_client();
    let live = make_forged_live(dir.path(), "epochs.jsonl");
    let tid = live.thread_id.clone();
    lock(&server.sessions).insert(tid.clone(), live.clone());

    let mut obs = ModelObserver::new();
    let snap = Snapshot {
        thread_id: tid.clone(),
        inline_visuals: false,
        path: live.path.display().to_string(),
        cwd: dir.path().display().to_string(),
        worktree: None,
        seq: 5,
        events: vec![forged_thread_started_event(&tid, 2, vec![])],
        mode: Some(ResumeMode::Full),
        resume_token: Some("s:boot:1:2".into()),
        runtime: Some("fake".into()),
        capabilities: None,
        runtime_options: None,
        items_revision: Some(2),
    };
    obs.record_snapshot_reply(
        SnapshotReplyInfo {
            step: 1,
            client_slot: 0,
            client_id: cid,
            req_id: 1,
            snap: &snap,
        },
        &server,
    );
    obs.record_session_event(
        2,
        0,
        cid,
        &SessionEvent {
            seq: 6,
            event: Event {
                submission_id: None,
                thread_id: tid,
                epoch: SessionEpoch(1),
                event: EventKind::RetryAvailable { available: false },
            },
        },
        &server,
    );
    assert!(
        obs.violations
            .iter()
            .any(|v| v.id == InvariantId::NoOldInstanceEvents),
        "{:?}",
        obs.violations
    );
}

#[test]
fn forged_trace_triggers_snapshot_delta_equivalence() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::new(dir.path().join("home"));
    let (cid, _out, _rx) = server.add_client();
    let live = make_forged_live(dir.path(), "delta.jsonl");
    let tid = live.thread_id.clone();
    lock(&server.sessions).insert(tid.clone(), live.clone());

    let mut obs = ModelObserver::new();
    let base_ev = forged_thread_started_event(&tid, 0, vec![]);
    let full_1 = Snapshot {
        thread_id: tid.clone(),
        inline_visuals: false,
        path: live.path.display().to_string(),
        cwd: dir.path().display().to_string(),
        worktree: None,
        seq: 1,
        events: vec![base_ev.clone()],
        mode: Some(ResumeMode::Full),
        resume_token: Some("s:boot:1:1".into()),
        runtime: Some("fake".into()),
        capabilities: None,
        runtime_options: None,
        items_revision: Some(1),
    };
    obs.record_snapshot_reply(
        SnapshotReplyInfo {
            step: 1,
            client_slot: 0,
            client_id: cid,
            req_id: 1,
            snap: &full_1,
        },
        &server,
    );
    obs.record_session_event(
        2,
        0,
        cid,
        &SessionEvent {
            seq: 2,
            event: Event {
                submission_id: None,
                thread_id: tid.clone(),
                epoch: SessionEpoch(0),
                event: EventKind::RetryAvailable { available: false },
            },
        },
        &server,
    );
    let forged_full_2 = Snapshot {
        seq: 2,
        events: vec![base_ev],
        ..full_1
    };
    obs.record_snapshot_reply(
        SnapshotReplyInfo {
            step: 3,
            client_slot: 0,
            client_id: cid,
            req_id: 2,
            snap: &forged_full_2,
        },
        &server,
    );
    assert!(
        obs.violations
            .iter()
            .any(|v| v.id == InvariantId::SnapshotDeltaEquivalence),
        "{:?}",
        obs.violations
    );
}

#[test]
fn forged_trace_triggers_message_id_at_most_once() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let server = Server::new(home.clone());
    let (cid, _out, _rx) = server.add_client();
    let live = make_forged_live(dir.path(), "mid.jsonl");
    let tid = live.thread_id.clone();

    let mut obs = ModelObserver::new();
    let make_msg_ev = |seq: u64, item_id: &str| SessionEvent {
        seq,
        event: Event {
            submission_id: None,
            thread_id: tid.clone(),
            epoch: SessionEpoch(0),
            event: EventKind::ItemCompleted {
                turn_id: TurnId("turn-1".into()),
                item: forged_user_item(item_id, "mid-dup-1", "hello"),
            },
        },
    };
    obs.record_session_event(1, 0, cid, &make_msg_ev(2, "item-1"), &server);
    obs.record_session_event(2, 0, cid, &make_msg_ev(3, "item-2"), &server);
    assert!(
        obs.violations
            .iter()
            .any(|v| v.id == InvariantId::MessageIdAtMostOnce),
        "{:?}",
        obs.violations
    );

    let mut obs_turns = ModelObserver::new();
    let dup_turn = Turn {
        id: TurnId("turn-1".into()),
        items: vec![
            forged_user_item("u1", "mid-dup-2", "a"),
            forged_user_item("u2", "mid-dup-2", "a"),
        ],
        status: TurnStatus::Completed,
        started_at: 0,
        ended_at: None,
        error: None,
        model: None,
    };
    let snap = Snapshot {
        thread_id: tid.clone(),
        inline_visuals: false,
        path: live.path.display().to_string(),
        cwd: dir.path().display().to_string(),
        worktree: None,
        seq: 1,
        events: vec![forged_thread_started_event(&tid, 0, vec![dup_turn])],
        mode: Some(ResumeMode::Full),
        resume_token: Some("s:boot:1:1".into()),
        runtime: Some("fake".into()),
        capabilities: None,
        runtime_options: None,
        items_revision: Some(1),
    };
    obs_turns.record_snapshot_reply(
        SnapshotReplyInfo {
            step: 1,
            client_slot: 0,
            client_id: cid,
            req_id: 1,
            snap: &snap,
        },
        &server,
    );
    assert!(
        obs_turns
            .violations
            .iter()
            .any(|v| v.id == InvariantId::MessageIdAtMostOnce),
        "{:?}",
        obs_turns.violations
    );

    let cancel = CancellationToken::new();
    let mut store =
        SessionStore::create_for_runtime(&home, dir.path(), Some("fake"), false, &cancel).unwrap();
    let path = store.path().to_path_buf();
    let make_entry = || tiechui_session::EntryKind::Message {
        message: tiechui_model::Message {
            role: tiechui_model::Role::User,
            content: vec![tiechui_model::Content::Text {
                text: "hi".into(),
                opaque: None,
            }],
            opaque: None,
        },
        usage: None,
        model: None,
        stop_reason: None,
        reasoning: None,
        details: Some(json!({ "message_id": "mid-disk-dup" })),
    };
    store.append(make_entry(), &cancel).unwrap();
    store.append(make_entry(), &cancel).unwrap();
    drop(store);

    let mut obs_disk = ModelObserver::new();
    obs_disk.register_known_path(&path);
    obs_disk.check_final(1, &server, &home, 0, &[], &HashSet::new());
    assert!(
        obs_disk
            .violations
            .iter()
            .any(|v| v.id == InvariantId::MessageIdAtMostOnce),
        "{:?}",
        obs_disk.violations
    );
}

#[derive(Debug, Serialize, Deserialize)]
struct WorkerSummary {
    seeds_run: usize,
    violated_seeds: usize,
    stats: RunStats,
    buckets: Vec<WorkerBucket>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct WorkerBucket {
    id: InvariantId,
    symlink_home: bool,
    message: String,
    seed: u64,
    detail: String,
}

type BucketKey = (InvariantId, bool, String);

fn suite_env_u64(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .map(|raw| {
            raw.parse::<u64>()
                .unwrap_or_else(|e| panic!("invalid {name}={raw:?}: {e}"))
        })
        .unwrap_or(default)
}

fn run_suite_worker(root: &Path, first_seed: u64, count: u64, out_path: &std::ffi::OsStr) {
    let config = SequenceConfig::default();
    let seeds: Vec<u64> = (first_seed..first_seed.saturating_add(count)).collect();
    let runs = run_seeds_sequential(root, &seeds, &config);
    let mut stats = RunStats::default();
    let mut violated_seeds = 0usize;
    let mut first_by_bucket: BTreeMap<BucketKey, (u64, String)> = BTreeMap::new();
    for (seed, report) in &runs {
        stats.merge(&report.stats);
        if !report.violations.is_empty() {
            violated_seeds += 1;
            for v in &report.violations {
                first_by_bucket
                    .entry((v.id, report.symlink_home, v.message.clone()))
                    .or_insert((*seed, v.detail.clone()));
            }
        }
    }
    let buckets = first_by_bucket
        .into_iter()
        .map(
            |((id, symlink_home, message), (seed, detail))| WorkerBucket {
                id,
                symlink_home,
                message,
                seed,
                detail,
            },
        )
        .collect();
    let summary = WorkerSummary {
        seeds_run: runs.len(),
        violated_seeds,
        stats,
        buckets,
    };
    std::fs::write(
        out_path,
        serde_json::to_vec(&summary).expect("serialize worker summary"),
    )
    .expect("write worker summary");
}

fn run_suite_shrinker(root: &Path, shrink_spec: &std::ffi::OsStr) {
    let bucket: WorkerBucket =
        serde_json::from_slice(&std::fs::read(shrink_spec).expect("read shrink spec"))
            .expect("parse shrink spec");
    let out_path =
        std::env::var_os("TC_SESSION_MODEL_SHRINK_OUT").expect("TC_SESSION_MODEL_SHRINK_OUT");
    let config = SequenceConfig::default();
    let (_tpl_dir, template) = SessionTemplate::create(root, config.preseeded_slots);
    let actions = generate_sequence(bucket.seed, &config);
    let rendered = match shrink_counterexample(
        root,
        bucket.seed,
        &config,
        &actions,
        bucket.id,
        Some(bucket.message.as_str()),
        &template,
    ) {
        Some(cx) => format_counterexample(&cx),
        None => format!(
            "VIOLATION [{:?}] seed={} symlink_home={} (shrink did not reproduce: {} {})\n",
            bucket.id, bucket.seed, bucket.symlink_home, bucket.message, bucket.detail
        ),
    };
    std::fs::write(out_path, rendered).expect("write shrink output");
}

fn spawn_suite_workers(
    dir: &Path,
    exe: &Path,
    script_path: &Path,
    first_seed: u64,
    count: u64,
) -> Vec<(usize, std::process::Child, PathBuf)> {
    let workers = std::thread::available_parallelism()
        .map(std::num::NonZeroUsize::get)
        .unwrap_or(4)
        .min(10)
        .min(count as usize)
        .max(1);
    let chunk_size = (count as usize).div_ceil(workers);
    let mut children = Vec::with_capacity(workers);
    let mut offset = 0u64;
    for idx in 0..workers {
        let remaining = count.saturating_sub(offset);
        if remaining == 0 {
            break;
        }
        let this_count = remaining.min(chunk_size as u64);
        let this_first = first_seed.saturating_add(offset);
        offset += this_count;

        let worker_dir = dir.join(format!("w{idx}"));
        let worker_home = worker_dir.join("home");
        std::fs::create_dir_all(&worker_home).expect("create worker home");
        let out_path = worker_dir.join("summary.json");
        let child = std::process::Command::new(exe)
            .args([
                "--exact",
                "app_server::session_model::run_session_model_suite",
                "--ignored",
                "--nocapture",
            ])
            .env(SCRIPT_ENV, script_path)
            .env("PATH", "")
            .env("TC_SESSION_MODEL_ROOT", &worker_dir)
            .env("TC_SESSION_MODEL_COUNT", this_count.to_string())
            .env("TC_SESSION_MODEL_FIRST_SEED", this_first.to_string())
            .env("TC_SESSION_MODEL_WORKER_OUT", &out_path)
            .env("HOME", &worker_dir)
            .env("TIECHUI_HOME", &worker_home)
            .stdout(std::process::Stdio::null())
            .spawn()
            .expect("spawn session-model worker process");
        children.push((idx, child, out_path));
    }
    children
}

fn collect_suite_workers(
    children: Vec<(usize, std::process::Child, PathBuf)>,
) -> (usize, usize, RunStats, BTreeMap<BucketKey, WorkerBucket>) {
    let mut totals = RunStats::default();
    let mut seeds_run = 0usize;
    let mut violated_seeds = 0usize;
    let mut first_by_bucket: BTreeMap<BucketKey, WorkerBucket> = BTreeMap::new();
    for (idx, mut child, out_path) in children {
        let status = child.wait().expect("wait for worker process");
        assert!(
            status.success(),
            "session-model worker {idx} failed ({status})"
        );
        let summary: WorkerSummary =
            serde_json::from_slice(&std::fs::read(&out_path).expect("read worker summary"))
                .expect("parse worker summary");
        seeds_run += summary.seeds_run;
        violated_seeds += summary.violated_seeds;
        totals.merge(&summary.stats);
        for bucket in summary.buckets {
            let key = (bucket.id, bucket.symlink_home, bucket.message.clone());
            first_by_bucket
                .entry(key)
                .and_modify(|existing| {
                    if bucket.seed < existing.seed {
                        *existing = bucket.clone();
                    }
                })
                .or_insert(bucket);
        }
    }
    (seeds_run, violated_seeds, totals, first_by_bucket)
}

fn spawn_suite_shrinkers(
    dir: &Path,
    exe: &Path,
    script_path: &Path,
    buckets: BTreeMap<BucketKey, WorkerBucket>,
) -> Vec<(usize, std::process::Child, PathBuf)> {
    let mut shrink_children = Vec::with_capacity(buckets.len());
    for (idx, bucket) in buckets.into_values().enumerate() {
        let shrink_dir = dir.join(format!("s{idx}"));
        let shrink_home = shrink_dir.join("home");
        std::fs::create_dir_all(&shrink_home).expect("create shrink home");
        let spec_path = shrink_dir.join("spec.json");
        let out_path = shrink_dir.join("out.txt");
        std::fs::write(
            &spec_path,
            serde_json::to_vec(&bucket).expect("serialize shrink spec"),
        )
        .expect("write shrink spec");
        let child = std::process::Command::new(exe)
            .args([
                "--exact",
                "app_server::session_model::run_session_model_suite",
                "--ignored",
                "--nocapture",
            ])
            .env(SCRIPT_ENV, script_path)
            .env("PATH", "")
            .env("TC_SESSION_MODEL_ROOT", &shrink_dir)
            .env("TC_SESSION_MODEL_SHRINK_SPEC", &spec_path)
            .env("TC_SESSION_MODEL_SHRINK_OUT", &out_path)
            .env("HOME", &shrink_dir)
            .env("TIECHUI_HOME", &shrink_home)
            .stdout(std::process::Stdio::null())
            .spawn()
            .expect("spawn shrink worker process");
        shrink_children.push((idx, child, out_path));
    }
    shrink_children
}

fn format_suite_summary(
    violated_seeds: usize,
    seeds_run: usize,
    totals: &RunStats,
    elapsed: (f64, f64, f64),
) -> String {
    let (total_elapsed, run_elapsed, shrink_elapsed) = elapsed;
    let total_opens = totals.opens_completed_during_actions + totals.opens_completed_during_drain;
    let open_pct = if total_opens > 0 {
        totals.opens_completed_during_actions as f64 * 100.0 / total_opens as f64
    } else {
        0.0
    };
    let on_open_pct = if totals.total_session_actions > 0 {
        totals.actions_on_open_session as f64 * 100.0 / totals.total_session_actions as f64
    } else {
        0.0
    };
    format!(
        "violations={violated_seeds} seeds={seeds_run} elapsed={total_elapsed:.2}s (run={run_elapsed:.2}s shrink={shrink_elapsed:.2}s) opens_during_actions={}/{} ({open_pct:.1}%) actions_on_open={}/{} ({on_open_pct:.1}%) delta_resumes={} switches_ok={} bg_closed={} group_turns={} seat_opens={} seat_releases={} injected_fails={}",
        totals.opens_completed_during_actions,
        total_opens,
        totals.actions_on_open_session,
        totals.total_session_actions,
        totals.delta_resumes_seen,
        totals.switch_runtime_ok,
        totals.background_closed_seen,
        totals.group_send_sent,
        totals.group_seat_open_sent,
        totals.group_seat_release_sent,
        totals.injected_failures_fired,
    )
}

#[test]
#[ignore = "invoked via `just session-model [count] [first_seed]`"]
fn run_session_model_suite() {
    let count = suite_env_u64("TC_SESSION_MODEL_COUNT", 10_000);
    let first_seed = suite_env_u64("TC_SESSION_MODEL_FIRST_SEED", 1);
    assert!(count > 0, "session-model seed count must be > 0");

    let root =
        std::env::var_os("TC_SESSION_MODEL_ROOT").map_or_else(std::env::temp_dir, PathBuf::from);
    assert!(
        root.is_dir(),
        "TC_SESSION_MODEL_ROOT is not an existing directory: {}",
        root.display()
    );

    if let Some(out_path) = std::env::var_os("TC_SESSION_MODEL_WORKER_OUT") {
        run_suite_worker(&root, first_seed, count, &out_path);
        return;
    }
    if let Some(shrink_spec) = std::env::var_os("TC_SESSION_MODEL_SHRINK_SPEC") {
        run_suite_shrinker(&root, &shrink_spec);
        return;
    }

    let start = Instant::now();
    let dir = tempfile::tempdir_in(&root).expect("create suite root tempdir");
    let script_path = dir.path().join("fake-script.json");
    std::fs::write(&script_path, default_fake_script().to_string())
        .expect("write suite fake script");
    let exe = std::env::current_exe().expect("resolve test executable");

    let children = spawn_suite_workers(dir.path(), &exe, &script_path, first_seed, count);
    let (seeds_run, violated_seeds, totals, first_by_bucket) = collect_suite_workers(children);
    let run_elapsed = start.elapsed().as_secs_f64();

    let shrink_start = Instant::now();
    for (idx, mut child, out_path) in
        spawn_suite_shrinkers(dir.path(), &exe, &script_path, first_by_bucket)
    {
        let status = child.wait().expect("wait for shrink worker");
        assert!(status.success(), "shrink worker {idx} failed ({status})");
        let text = std::fs::read_to_string(&out_path).expect("read shrink output");
        print!("{text}");
    }
    let shrink_elapsed = shrink_start.elapsed().as_secs_f64();

    let summary = format_suite_summary(
        violated_seeds,
        seeds_run,
        &totals,
        (start.elapsed().as_secs_f64(), run_elapsed, shrink_elapsed),
    );
    println!("{summary}");
    assert!(
        seeds_run > 0,
        "session-model ran 0 seeds (expected {count})"
    );
    assert_eq!(
        violated_seeds, 0,
        "session-model found {violated_seeds} violating seed(s)"
    );
}
