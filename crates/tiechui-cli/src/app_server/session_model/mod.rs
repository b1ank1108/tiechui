//! Seed-driven deterministic concurrency model checker for `app_server` session lifecycle.

mod actions;
mod invariants;
mod runner;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use tiechui_runtime::fake::SCRIPT_ENV;
use tokio::sync::{mpsc, watch};

use self::actions::{BackgroundStep, ModelAction, SequenceConfig, SessionRpcAction, SubmitOpKind};
use self::invariants::{InvariantId, ModelObserver};
use self::runner::{RunStats, run_actions, run_seeds_parallel, run_seeds_sequential};
use crate::app_server::{Live, Server, lock};

fn default_fake_script() -> Value {
    let turns: Vec<Value> = (0..64)
        .map(|i| {
            json!({
                "steps": [
                    { "op": "text", "text": format!("reply-{i}") },
                    { "op": "sleep", "ms": 20 },
                    { "op": "turn_end", "status": "completed" },
                    { "op": "idle" }
                ]
            })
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
        cmd.env(SCRIPT_ENV, &script_path);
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
    assert_eq!(
        run_a1.digest, run_a2.digest,
        "same seed must replay identically"
    );
    assert_eq!(run_a1.trace, run_a2.trace);
    assert_eq!(
        run_b1.digest, run_b2.digest,
        "same seed must replay identically"
    );
    assert_eq!(run_b1.trace, run_b2.trace);
    assert_ne!(
        run_a1.digest, run_b1.digest,
        "different poll picks must produce different execution traces"
    );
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
    assert!(pos_r0_a < pos_r1_a, "seed A must poll R0 before R1");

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
    assert!(pos_r1_b < pos_r0_b, "seed B must poll R1 before R0");
}

fn assert_subset_exercised(totals: &RunStats) {
    assert!(
        totals.open_new_sent > 0,
        "must exercise open_new: {totals:?}"
    );
    assert!(
        totals.open_path_sent > 0,
        "must exercise open_path: {totals:?}"
    );
    assert!(totals.close_sent > 0, "must exercise close: {totals:?}");
    assert!(totals.submit_sent > 0, "must exercise submit: {totals:?}");
    assert!(totals.reload_sent > 0, "must exercise reload: {totals:?}");
    assert!(
        totals.disconnects > 0,
        "must exercise disconnect: {totals:?}"
    );
    assert!(totals.reconnects > 0, "must exercise reconnect: {totals:?}");
    assert!(totals.ok_replies > 0, "must observe ok replies: {totals:?}");
    assert!(
        totals.err_replies > 0,
        "must observe error replies: {totals:?}"
    );
    assert!(
        totals.concurrent_polls > 0,
        "must poll concurrent in-flight requests: {totals:?}"
    );
    assert!(
        totals.multi_ready_polls > 0,
        "must resolve seed-chosen multi-ready polls: {totals:?}"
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
    let config = SequenceConfig::default();
    let seeds: Vec<u64> = (1..=64).collect();
    let mut totals = RunStats::default();
    let first_runs = run_seeds_sequential(&home, &seeds, &config);
    for (seed, report) in &first_runs {
        assert!(
            report.violations.is_empty(),
            "seed {seed} violated invariants: {:?}\ntrace={:#?}",
            report.violations,
            report.trace
        );
        totals.merge(&report.stats);
    }

    let parallel_workers = std::thread::available_parallelism()
        .map(std::num::NonZeroUsize::get)
        .unwrap_or(4)
        .min(10);
    let replayed = run_seeds_parallel(&home, &seeds, &config, parallel_workers);
    for ((seed, first), (replayed_seed, report)) in first_runs.iter().zip(replayed.iter()) {
        assert_eq!(seed, replayed_seed);
        assert!(report.violations.is_empty(), "seed {seed} replay violation");
        assert_eq!(
            first.digest, report.digest,
            "seed {seed} parallel replay diverged from single-threaded run!\nfirst={:#?}\nsecond={:#?}",
            first.trace, report.trace
        );
        assert_eq!(
            first.trace, report.trace,
            "seed {seed} trace lines diverged"
        );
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
    };
    let mut actions = vec![
        open_path_action(0, 0),
        open_path_action(1, 0),
        open_path_action(0, 1),
        open_path_action(1, 1),
    ];
    for _ in 0..24 {
        actions.push(ModelAction::AdvanceInFlight { pick: 0 });
    }
    actions.extend([
        submit_action(1, 0, SubmitOpKind::InputBlocked(true)),
        submit_action(1, 1, SubmitOpKind::InputBlocked(true)),
        ModelAction::AdvanceInFlight { pick: 0 },
        ModelAction::AdvanceInFlight { pick: 0 },
        ModelAction::Background(BackgroundStep::Yield),
        close_action(0, 0, false),
        close_action(0, 1, false),
        ModelAction::AdvanceInFlight { pick: 0 },
        ModelAction::AdvanceInFlight { pick: 0 },
        ModelAction::Disconnect { client: 1 },
        open_path_action(0, 0),
        open_path_action(0, 1),
        ModelAction::AdvanceInFlight { pick: 0 },
        ModelAction::AdvanceInFlight { pick: 1 },
        ModelAction::Background(BackgroundStep::FlushBlocking),
        ModelAction::Background(BackgroundStep::Yield),
    ]);
    let baseline = run_actions(&home, 999, &config, &actions);
    assert!(baseline.violations.is_empty(), "{:?}", baseline.violations);
    for trial in 1..20 {
        let again = run_actions(&home, 999, &config, &actions);
        assert_eq!(
            baseline.digest, again.digest,
            "trial {trial} diverged on two-session disconnect!\nbaseline={:#?}\nagain={:#?}",
            baseline.trace, again.trace
        );
    }
}

#[test]
fn invariants_catch_duplicate_live_instance_and_reply_count_violations() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::new(dir.path().join("home"));
    let path = dir.path().join("same.jsonl");
    let make_live = || {
        let (tx, _rx) = mpsc::channel(1);
        let (_ready_tx, started) = watch::channel(None);
        Live::native_for_test(
            path.clone(),
            dir.path().to_path_buf(),
            tx,
            Arc::new(Mutex::new(Default::default())),
            started,
        )
    };
    let live_a = make_live();
    let live_b = make_live();

    let mut obs_i1 = ModelObserver::new();
    let tid = live_a.thread_id.clone();
    lock(&server.sessions).insert(tid.clone(), live_a.clone());
    obs_i1.check_step(0, &server);
    assert!(obs_i1.violations.is_empty(), "{:?}", obs_i1.violations);

    lock(&server.sessions).insert(tid, live_b.clone());
    obs_i1.check_step(1, &server);
    assert!(
        obs_i1
            .violations
            .iter()
            .any(|v| v.id == InvariantId::SingleLiveInstance),
        "expected SingleLiveInstance violation, got {:?}",
        obs_i1.violations
    );

    let mut obs_i2 = ModelObserver::new();
    obs_i2.record_request_sent(0, 1, 1, "session/open");
    obs_i2.record_reply_received(0, 1, 1, true, false);
    obs_i2.record_reply_received(1, 1, 1, true, false);
    obs_i2.record_request_sent(0, 1, 2, "session/close");
    obs_i2.record_request_future_done(1, 2);
    obs_i2.check_final(2, &server, 0);
    let i2_msgs: Vec<&str> = obs_i2
        .violations
        .iter()
        .filter(|v| v.id == InvariantId::ExactlyOneReply)
        .map(|v| v.message.as_str())
        .collect();
    assert!(
        i2_msgs.contains(&"request received multiple replies"),
        "expected duplicate reply violation: {i2_msgs:?}"
    );
    assert!(
        i2_msgs.contains(&"request did not receive exactly one reply"),
        "expected missing reply violation: {i2_msgs:?}"
    );
    drop(live_a);
    drop(live_b);
}
