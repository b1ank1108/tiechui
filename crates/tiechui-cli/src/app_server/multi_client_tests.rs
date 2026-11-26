#![allow(clippy::unwrap_used)]

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tiechui_core::{EventBus, SessionState};
use tiechui_protocol::app::{DaemonStatus, LiveState, SessionClosed, SessionResync, Snapshot};
use tiechui_protocol::{
    ApprovalId, ApprovalRequest, Event, EventKind, Item, ItemId, KnownItem, Op, SessionEpoch,
    Submission, Thread, ThreadId, Turn, TurnId, TurnStatus,
};
use tokio::sync::{broadcast, mpsc, watch};
use tokio_util::sync::CancellationToken;

use super::client::ClientLimits;
use super::projection::Projection;
use super::tests::TestClient;
use super::{Live, Server, lock};

fn make_event(thread_id: &ThreadId, epoch: u64, kind: EventKind) -> Event {
    Event {
        submission_id: None,
        thread_id: thread_id.clone(),
        epoch: SessionEpoch(epoch),
        event: kind,
    }
}

fn thread_started_event(thread_id: &ThreadId, epoch: u64) -> Event {
    make_event(
        thread_id,
        epoch,
        EventKind::ThreadStarted {
            thread: Thread {
                id: thread_id.clone(),
                epoch: SessionEpoch(epoch),
                turns: vec![],
            },
            replay: false,
        },
    )
}

fn make_turn(id: &str, status: TurnStatus) -> Turn {
    Turn {
        id: TurnId(id.into()),
        status,
        items: vec![],
        started_at: 1,
        ended_at: (status != TurnStatus::InProgress).then_some(2),
        error: None,
    }
}

fn make_live(
    path: PathBuf,
    cwd: PathBuf,
    submissions: mpsc::Sender<Submission>,
    state: Arc<SessionState>,
    started: watch::Receiver<Option<SessionEpoch>>,
) -> Arc<Live> {
    Arc::new(Live {
        path,
        cwd,
        runtime: tiechui_protocol::DEFAULT_RUNTIME.into(),
        capabilities: tiechui_protocol::RuntimeCapabilities::native(),
        submissions,
        shutdown: CancellationToken::new(),
        state,
        projection: Arc::new(Mutex::new(Projection::default())),
        applied: Arc::new(tokio::sync::Notify::new()),
        started,
        pump: Mutex::new(None),
        stale: std::sync::atomic::AtomicBool::new(false),
        clients: Mutex::default(),
        input_sync: tokio::sync::Mutex::new(()),
        end_snapshots: None,
        bot_lease: Mutex::new(None),
    })
}

fn insert_started_live(
    server: &Server,
    dir: &Path,
    name: &str,
) -> (ThreadId, Arc<Live>, mpsc::Receiver<Submission>) {
    let thread = ThreadId(name.into());
    let (submissions, sub_rx) = mpsc::channel(16);
    let (_ready_tx, started) = watch::channel(Some(SessionEpoch(1)));
    let live = make_live(
        dir.join(format!("{name}.jsonl")),
        dir.to_path_buf(),
        submissions,
        SessionState::empty(),
        started,
    );
    lock(&live.projection).apply(&thread_started_event(&thread, 1));
    lock(&server.sessions).insert(thread.clone(), live.clone());
    (thread, live, sub_rx)
}

fn setup_bus_session(
    server: &Server,
    dir: &Path,
    name: &str,
    capacity: usize,
) -> (
    ThreadId,
    Arc<Live>,
    EventBus,
    broadcast::Receiver<Event>,
    watch::Sender<Option<SessionEpoch>>,
) {
    let thread = ThreadId(name.into());
    let (bus, rx, state) = EventBus::new(capacity);
    let (submissions, _sub_rx) = mpsc::channel(8);
    let (ready_tx, started) = watch::channel(None);
    let live = make_live(
        dir.join(format!("{name}.jsonl")),
        dir.to_path_buf(),
        submissions,
        state,
        started,
    );
    lock(&server.sessions).insert(thread.clone(), live.clone());
    (thread, live, bus, rx, ready_tx)
}

async fn start_pump_and_wait_resync(
    server: &Arc<Server>,
    client: &mut TestClient,
    thread: &ThreadId,
    live: &Arc<Live>,
    rx: broadcast::Receiver<Event>,
    ready_tx: watch::Sender<Option<SessionEpoch>>,
    actor_task: tokio::task::JoinHandle<Result<(), String>>,
) -> SessionResync {
    let pump =
        tokio::spawn(
            server
                .clone()
                .pump(thread.clone(), rx, actor_task, live.clone(), ready_tx),
        );
    *lock(&live.pump) = Some(pump);
    client
        .wait_matching("session/resync", |msg| {
            (msg.get("method") == Some(&json!("session/resync")))
                .then(|| serde_json::from_value(msg["params"].clone()).unwrap())
        })
        .await
}

#[tokio::test]
async fn bounded_client_output_disconnects_slow_client_on_message_and_byte_caps() {
    let dir = tempfile::tempdir().unwrap();
    let limits = ClientLimits {
        max_messages: 4,
        max_bytes: 512,
        max_inflight: 2,
    };
    let server = Server::with_limits(dir.path().join("home"), limits);
    let mut healthy = TestClient::new(server.clone());
    let (_slow_id, slow_out, _slow_rx) = server.add_client();

    assert_eq!(
        healthy
            .call_ok::<DaemonStatus>("daemon/status", json!({}))
            .await
            .connected_clients,
        2
    );

    for i in 0..5 {
        server.notify("sessions/changed", json!({ "n": i }));
        healthy.drain_notices();
    }
    assert!(slow_out.is_disconnected());
    assert_eq!(
        healthy
            .call_ok::<DaemonStatus>("daemon/status", json!({}))
            .await
            .connected_clients,
        1
    );

    let (byte_slow_id, byte_slow_out, mut byte_slow_rx) = server.add_client();
    let single_large = "x".repeat(1024);
    assert!(byte_slow_out.try_send(single_large));
    assert!(!byte_slow_out.is_disconnected());
    assert!(!byte_slow_out.try_send("second".into()));
    assert!(byte_slow_out.is_disconnected());
    assert_eq!(byte_slow_rx.recv().await, None);
    server.remove_client(byte_slow_id);
    assert_eq!(
        healthy
            .call_ok::<DaemonStatus>("daemon/status", json!({}))
            .await
            .connected_clients,
        1
    );

    healthy.close().await;
}

#[tokio::test]
async fn lagged_broadcast_rebuilds_projection_and_emits_session_resync_without_losing_approval_or_completion()
 {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::new(dir.path().join("home"));
    let mut client = TestClient::new(server.clone());
    let (thread, live, bus, rx, ready_tx) = setup_bus_session(&server, dir.path(), "t-lag", 4);

    bus.emit(thread_started_event(&thread, 0));
    bus.emit(make_event(
        &thread,
        0,
        EventKind::RetryAvailable { available: false },
    ));
    bus.emit(make_event(
        &thread,
        0,
        EventKind::TurnStarted {
            turn: make_turn("turn-1", TurnStatus::InProgress),
        },
    ));
    bus.emit(make_event(
        &thread,
        0,
        EventKind::ItemStarted {
            turn_id: TurnId("turn-1".into()),
            item: Item::Known(KnownItem::AssistantMessage {
                id: ItemId("a1".into()),
                text: String::new(),
            }),
        },
    ));
    for _ in 0..10 {
        bus.emit(make_event(
            &thread,
            0,
            EventKind::ItemDelta {
                turn_id: TurnId("turn-1".into()),
                item_id: ItemId("a1".into()),
                delta: "x".into(),
            },
        ));
    }
    bus.emit(make_event(
        &thread,
        0,
        EventKind::ApprovalRequested {
            turn_id: Some(TurnId("turn-1".into())),
            approval_id: ApprovalId("appr-1".into()),
            request: ApprovalRequest::Information {
                title: "confirm".into(),
                text: "proceed".into(),
            },
        },
    ));

    let gate = Arc::new(tokio::sync::Notify::new());
    let gate_task = gate.clone();
    let actor_task = tokio::spawn(async move {
        gate_task.notified().await;
        Ok::<(), String>(())
    });
    let resync = start_pump_and_wait_resync(
        &server,
        &mut client,
        &thread,
        &live,
        rx,
        ready_tx,
        actor_task,
    )
    .await;
    assert_eq!(resync.thread_id, thread);
    assert!(resync.dropped >= 10);
    assert!(resync.seq >= 1);

    let snap: Snapshot = client
        .call_ok("session/snapshot", json!({ "thread_id": thread }))
        .await;
    assert!(snap.seq >= resync.seq);
    assert_eq!(lock(&live.projection).state(), LiveState::Waiting);
    assert!(snap.events.iter().any(|ev| matches!(
        &ev.event,
        EventKind::ApprovalRequested { approval_id, .. } if approval_id.0 == "appr-1"
    )));
    assert!(snap.events.iter().any(|ev| matches!(
        &ev.event,
        EventKind::ItemDelta { item_id, delta, .. } if item_id.0 == "a1" && delta == "xxxxxxxxxx"
    )));

    bus.emit(make_event(
        &thread,
        0,
        EventKind::ApprovalResolved {
            approval_id: ApprovalId("appr-1".into()),
        },
    ));
    bus.emit(make_event(
        &thread,
        0,
        EventKind::TurnCompleted {
            turn: make_turn("turn-1", TurnStatus::Completed),
        },
    ));
    let completed = client.next_event(&thread).await;
    let saw_completed = matches!(completed, EventKind::TurnCompleted { .. })
        || matches!(
            client.next_event(&thread).await,
            EventKind::TurnCompleted { .. }
        );
    assert!(saw_completed);
    assert_eq!(lock(&live.projection).state(), LiveState::Idle);

    gate.notify_one();
    drop(bus);
    client.close().await;
}

#[tokio::test]
async fn lagged_actor_exit_still_rebuilds_final_turn_before_closing() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::new(dir.path().join("home"));
    let mut client = TestClient::new(server.clone());
    let (thread, live, bus, rx, ready_tx) = setup_bus_session(&server, dir.path(), "t-lag-exit", 2);

    bus.emit(thread_started_event(&thread, 0));
    for _ in 0..8 {
        bus.emit(make_event(
            &thread,
            0,
            EventKind::RetryAvailable { available: false },
        ));
    }
    bus.emit(make_event(
        &thread,
        0,
        EventKind::TurnCompleted {
            turn: make_turn("final-turn", TurnStatus::Completed),
        },
    ));
    drop(bus);

    let actor_task = tokio::spawn(async { Ok::<(), String>(()) });
    let resync = start_pump_and_wait_resync(
        &server,
        &mut client,
        &thread,
        &live,
        rx,
        ready_tx,
        actor_task,
    )
    .await;
    assert_eq!(resync.thread_id, thread);
    assert!(resync.dropped >= 6);

    let closed_thread: ThreadId = client
        .wait_matching("session/closed", |msg| {
            (msg.get("method") == Some(&json!("session/closed"))).then(|| {
                serde_json::from_value::<SessionClosed>(msg["params"].clone())
                    .unwrap()
                    .thread_id
            })
        })
        .await;
    assert_eq!(closed_thread, thread);

    let final_snap = lock(&live.projection).snapshot();
    assert!(final_snap.iter().any(|ev| matches!(
        &ev.event,
        EventKind::ThreadStarted { thread, .. }
            if thread.turns.iter().any(|t| t.id.0 == "final-turn" && t.status == TurnStatus::Completed)
    )));
    client.close().await;
}

#[tokio::test]
async fn multi_client_input_state_aggregates_and_releases_on_disconnect_and_close() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::new(dir.path().join("home"));
    let mut client_a = TestClient::new(server.clone());
    let mut client_b = TestClient::new(server.clone());
    let (thread, live, mut sub_rx) = insert_started_live(&server, dir.path(), "t-input");
    server.attach_holder(&live, 1);
    server.attach_holder(&live, 2);

    let set_state = |t: &ThreadId, blocked: bool| {
        json!({
            "thread_id": t,
            "op": { "kind": "input_state", "blocked": blocked }
        })
    };

    let _: Value = client_a
        .call_ok("session/submit", set_state(&thread, true))
        .await;
    assert_eq!(
        sub_rx.recv().await.unwrap().op,
        Op::InputState { blocked: true }
    );

    let _: Value = client_b
        .call_ok("session/submit", set_state(&thread, false))
        .await;
    assert!(sub_rx.try_recv().is_err());

    let _: Value = client_b
        .call_ok("session/submit", set_state(&thread, true))
        .await;
    assert!(sub_rx.try_recv().is_err());

    let _: Value = client_a
        .call_ok("session/close", json!({ "thread_id": thread }))
        .await;
    assert!(sub_rx.try_recv().is_err());
    assert!(lock(&server.sessions).contains_key(&thread));

    client_b.disconnect();
    assert!(!lock(&server.sessions).contains_key(&thread));
    assert!(live.shutdown.is_cancelled());

    let (thread2, _live2, mut sub_rx2) =
        insert_started_live(&server, dir.path(), "t-input-disconnect");
    let mut c1 = TestClient::new(server.clone());
    let mut c2 = TestClient::new(server.clone());
    let _: Value = c1
        .call_ok("session/submit", set_state(&thread2, true))
        .await;
    assert_eq!(
        sub_rx2.recv().await.unwrap().op,
        Op::InputState { blocked: true }
    );
    let _: Value = c2
        .call_ok("session/submit", set_state(&thread2, false))
        .await;
    assert!(sub_rx2.try_recv().is_err());

    c1.disconnect();
    let unblocked = tokio::time::timeout(Duration::from_secs(2), sub_rx2.recv())
        .await
        .expect("timed out waiting for disconnect unblock")
        .unwrap();
    assert_eq!(unblocked.op, Op::InputState { blocked: false });

    c2.close().await;
    client_a.disconnect();
}

#[tokio::test]
async fn session_close_refcounts_per_client_and_stops_only_after_last_holder() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::new(dir.path().join("home"));
    let mut client_a = TestClient::new(server.clone());
    let mut client_b = TestClient::new(server.clone());
    let (thread, live, _sub_rx) = insert_started_live(&server, dir.path(), "t-shared");

    let _: Snapshot = client_a
        .call_ok("session/open", json!({ "path": live.path }))
        .await;
    let _: Snapshot = client_b
        .call_ok("session/open", json!({ "path": live.path }))
        .await;

    let _: Value = client_a
        .call_ok("session/close", json!({ "thread_id": thread }))
        .await;
    assert!(lock(&server.sessions).contains_key(&thread));
    assert!(!live.shutdown.is_cancelled());

    let _: Value = client_a
        .call_ok("session/close", json!({ "thread_id": thread }))
        .await;
    assert!(lock(&server.sessions).contains_key(&thread));

    let snap_b: Snapshot = client_b
        .call_ok("session/snapshot", json!({ "thread_id": thread }))
        .await;
    assert_eq!(snap_b.thread_id, thread);

    let _: Value = client_b
        .call_ok("session/close", json!({ "thread_id": thread }))
        .await;
    assert!(!lock(&server.sessions).contains_key(&thread));
    assert!(live.shutdown.is_cancelled());
    assert!(
        client_b
            .call("session/snapshot", json!({ "thread_id": thread }))
            .await
            .is_err()
    );

    client_a.disconnect();
    client_b.close().await;
}

#[tokio::test]
async fn inflight_inbound_request_cap_blocks_excess_requests_and_unblocks_on_disconnect() {
    let dir = tempfile::tempdir().unwrap();
    let limits = ClientLimits {
        max_messages: 16,
        max_bytes: 16 * 1024,
        max_inflight: 2,
    };
    let server = Server::with_limits(dir.path().join("home"), limits);
    let (client_id, out, mut rx) = server.add_client();

    let p1 = out.inflight().clone().acquire_owned().await.unwrap();
    let p2 = out.inflight().clone().acquire_owned().await.unwrap();
    assert_eq!(out.inflight().available_permits(), 0);

    let req = json!({
        "jsonrpc": "2.0",
        "id": 99,
        "method": "daemon/status",
        "params": {}
    })
    .to_string();

    let server_bg = server.clone();
    let out_bg = out.clone();
    let req_bytes = req.into_bytes();
    let blocked =
        tokio::spawn(async move { server_bg.receive_line(client_id, &out_bg, &req_bytes).await });
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert!(
        !blocked.is_finished(),
        "receive_line must apply backpressure once max_inflight permits are occupied"
    );

    drop(p1);
    let accepted = tokio::time::timeout(Duration::from_secs(2), blocked)
        .await
        .expect("receive_line did not resume after permit release")
        .unwrap();
    assert!(accepted);

    let reply_raw = tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .expect("missing reply")
        .unwrap();
    let reply: Value = serde_json::from_str(&reply_raw).unwrap();
    assert_eq!(reply["id"], 99);
    assert!(reply["result"].is_object());

    let p3 = out.inflight().clone().acquire_owned().await.unwrap();
    assert_eq!(out.inflight().available_permits(), 0);
    let server_bg2 = server.clone();
    let out_bg2 = out.clone();
    let blocked2 = tokio::spawn(async move {
        let req2 = json!({
            "jsonrpc": "2.0",
            "id": 100,
            "method": "daemon/status",
            "params": {}
        })
        .to_string();
        server_bg2
            .receive_line(client_id, &out_bg2, req2.as_bytes())
            .await
    });
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(!blocked2.is_finished());
    rx.abort();
    let accepted2 = tokio::time::timeout(Duration::from_secs(2), blocked2)
        .await
        .expect("receive_line did not abort on disconnect")
        .unwrap();
    assert!(!accepted2);

    drop((p2, p3));
    server.remove_client(client_id);
    server.shutdown_all().await;
}

#[tokio::test]
async fn late_attach_and_input_state_ignore_already_disconnected_client() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::new(dir.path().join("home"));
    let (stale_id, _stale_out, _stale_rx) = server.add_client();
    let mut live_client = TestClient::new(server.clone());
    let (thread, live, mut sub_rx) = insert_started_live(&server, dir.path(), "t-late-race");

    let _: Snapshot = live_client
        .call_ok("session/open", json!({ "path": live.path }))
        .await;
    server.remove_client(stale_id);

    server.attach_holder(&live, stale_id);
    assert!(!lock(&live.clients).holders.contains(&stale_id));

    let _ = server.set_client_input_state(stale_id, &thread, true).await;
    assert!(!lock(&live.clients).input_blockers.contains(&stale_id));
    assert!(sub_rx.try_recv().is_err());

    let _: Value = live_client
        .call_ok("session/close", json!({ "thread_id": thread }))
        .await;
    assert!(!lock(&server.sessions).contains_key(&thread));
    assert!(live.shutdown.is_cancelled());

    live_client.close().await;
}

#[tokio::test]
async fn reload_carry_over_drops_disconnected_clients_preserves_live_updates_and_closes_when_unheld()
 {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::new(dir.path().join("home"));
    let (dead_id, _dead_out, _dead_rx) = server.add_client();
    let (stay_id, _stay_out, _stay_rx) = server.add_client();
    let (new_id, _new_out, _new_rx) = server.add_client();

    let (thread, reloaded, mut sub_rx) = insert_started_live(&server, dir.path(), "t-reload-merge");
    server.attach_holder(&reloaded, new_id);
    let _ = server.set_client_input_state(new_id, &thread, true).await;
    assert_eq!(
        sub_rx.recv().await.unwrap().op,
        Op::InputState { blocked: true }
    );

    let mut carried = super::SessionClients::default();
    carried.holders.insert(dead_id);
    carried.holders.insert(stay_id);
    carried.input_blockers.insert(dead_id);
    carried.input_blockers.insert(stay_id);
    carried.close_pending = true;

    server.remove_client(dead_id);

    let (should_close, needs_sync) =
        server.merge_reloaded_clients(&thread, &reloaded, carried, None);
    assert!(!should_close);
    assert!(!needs_sync);
    {
        let clients = lock(&reloaded.clients);
        assert!(!clients.holders.contains(&dead_id));
        assert!(clients.holders.contains(&stay_id));
        assert!(clients.holders.contains(&new_id));
        assert!(!clients.input_blockers.contains(&dead_id));
        assert!(clients.input_blockers.contains(&stay_id));
        assert!(clients.input_blockers.contains(&new_id));
        assert!(!clients.close_pending);
    }

    let (thread_close, closing_reloaded, _rx2) =
        insert_started_live(&server, dir.path(), "t-reload-close");
    let mut closing_carried = super::SessionClients::default();
    closing_carried.holders.insert(dead_id);
    closing_carried.input_blockers.insert(dead_id);
    closing_carried.close_pending = true;

    let (should_close2, needs_sync2) =
        server.merge_reloaded_clients(&thread_close, &closing_reloaded, closing_carried, None);
    assert!(should_close2);
    assert!(!needs_sync2);
    assert!(!lock(&server.sessions).contains_key(&thread_close));
    assert!(closing_reloaded.shutdown.is_cancelled());

    server.remove_client(stay_id);
    server.remove_client(new_id);
    server.shutdown_all().await;
}
