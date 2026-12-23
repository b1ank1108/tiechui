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
        model: None,
    }
}

fn make_live(
    path: PathBuf,
    cwd: PathBuf,
    submissions: mpsc::Sender<Box<Submission>>,
    state: Arc<SessionState>,
    started: watch::Receiver<Option<SessionEpoch>>,
) -> Arc<Live> {
    Arc::new(Live {
        thread_id: ThreadId("t-multi".into()),
        visuals: None,
        path,
        cwd,
        runtime: tiechui_protocol::DEFAULT_RUNTIME.into(),
        external_id: None,
        history: None,
        capabilities: tiechui_protocol::RuntimeCapabilities::native(),
        submissions,
        shutdown: CancellationToken::new(),
        state,
        projection: Arc::new(Mutex::new(Projection::default())),
        applied: Arc::new(tokio::sync::Notify::new()),
        started,
        pump: Mutex::new(None),
        pump_exit: Mutex::new(None),
        stale: std::sync::atomic::AtomicBool::new(false),
        clients: Mutex::default(),
        input_sync: tokio::sync::Mutex::new(()),
        end_snapshots: None,
        background_work: None,
        bot_lease: Mutex::new(None),
        task_lease: Mutex::new(None),
        mcp_lease: Mutex::new(None),
        mcp_hot: None,
        subagents: None,
    })
}

fn insert_started_live(
    server: &Server,
    dir: &Path,
    name: &str,
) -> (ThreadId, Arc<Live>, mpsc::Receiver<Box<Submission>>) {
    insert_bounded_live(server, dir, name, 16)
}

fn insert_bounded_live(
    server: &Server,
    dir: &Path,
    name: &str,
    sub_cap: usize,
) -> (ThreadId, Arc<Live>, mpsc::Receiver<Box<Submission>>) {
    let thread = ThreadId(name.into());
    let (submissions, sub_rx) = mpsc::channel(sub_cap);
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

    let _ = server
        .set_client_input_state(stale_id, 1, &thread, true)
        .await;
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
    let _ = server
        .set_client_input_state(new_id, 1, &thread, true)
        .await;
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

fn spawn_os_overflow_worker(
    server: Arc<Server>,
    thread: ThreadId,
    live: Arc<Live>,
    ready_tx: watch::Sender<Option<SessionEpoch>>,
) -> std::thread::JoinHandle<()> {
    let slow_limits = ClientLimits {
        max_messages: 2,
        max_bytes: 256,
        max_inflight: 2,
    };
    std::thread::spawn(move || {
        for step in 0..80u64 {
            let (slow_id, slow_out, _slow_rx) = server.add_client_with_limits(slow_limits);
            server.attach_holder(&live, slow_id);
            for seq in 0..4 {
                server.forward_event(
                    &thread,
                    &live.projection,
                    &ready_tx,
                    make_event(
                        &thread,
                        1,
                        EventKind::ItemDelta {
                            turn_id: TurnId("stress-turn".into()),
                            item_id: ItemId("stress-item".into()),
                            delta: format!("chunk-{step}-{seq}"),
                        },
                    ),
                );
            }
            let (core, _) = live.state.resync();
            server.apply_resync(&thread, &live, &ready_tx, core, 1);
            server.snapshot(
                slow_id,
                &slow_out,
                tiechui_protocol::rpc::Id::Number(1),
                &live,
                None,
                Default::default(),
            );
        }
    })
}

fn spawn_os_status_and_reload_worker(
    server: Arc<Server>,
    thread: ThreadId,
    live: Arc<Live>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        for _ in 0..80 {
            let _ = server.daemon_status();
            let (temp_id, _out, _rx) = server.add_client();
            let mut carried = super::SessionClients::default();
            carried.holders.insert(temp_id);
            carried.input_blockers.insert(temp_id);
            let _ = server.merge_reloaded_clients(&thread, &live, carried, Some(temp_id));
            server.remove_client(temp_id);
        }
    })
}

fn spawn_query_wave(server: Arc<Server>, cwd: PathBuf) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut client = TestClient::new(server);
        for _ in 0..30 {
            client.drain_notices();
            let _: DaemonStatus = client.call_ok("daemon/status", json!({})).await;
            let _: Value = client
                .call_ok("session/list", json!({ "cwd": cwd, "archived": true }))
                .await;
            #[cfg(feature = "workspace")]
            let _: Value = client.call_ok("bots/list", json!({})).await;
        }
        client.disconnect();
    })
}

#[tokio::test]
async fn lock_hierarchy_stress_under_slow_client_overflow_list_status_and_reload() {
    let dir = tempfile::tempdir().unwrap();
    let work = dir.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    let limits = ClientLimits {
        max_messages: 4096,
        max_bytes: 16 << 20,
        max_inflight: 16,
    };
    let server = Server::with_limits(dir.path().join("home"), limits);
    let mut anchor = TestClient::new(server.clone());
    let (thread, live, mut sub_rx) = insert_started_live(&server, &work, "t-lock-stress");
    server.attach_holder(&live, 1);
    lock(&live.projection).apply(&make_event(
        &thread,
        1,
        EventKind::TurnStarted {
            turn: make_turn("stress-turn", TurnStatus::InProgress),
        },
    ));

    let drain_subs = tokio::spawn(async move { while sub_rx.recv().await.is_some() {} });
    let (ready_tx, _ready_rx) = watch::channel(Some(SessionEpoch(1)));
    let os1 = spawn_os_overflow_worker(
        server.clone(),
        thread.clone(),
        live.clone(),
        ready_tx.clone(),
    );
    let os2 = spawn_os_overflow_worker(server.clone(), thread.clone(), live.clone(), ready_tx);
    let os3 = spawn_os_status_and_reload_worker(server.clone(), thread.clone(), live.clone());
    let q1 = spawn_query_wave(server.clone(), work.clone());
    let q2 = spawn_query_wave(server.clone(), work);

    let server_async = server.clone();
    let input_wave = tokio::spawn(async move {
        for step in 0..40u64 {
            let (cid, _out, _rx) = server_async.add_client();
            server_async.attach_holder(&live, cid);
            let _ = server_async
                .set_client_input_state(cid, step + 1, &thread, true)
                .await;
            server_async
                .close_for_client(cid, step + 2, &thread, false)
                .await;
            server_async.remove_client(cid);
        }
    });

    tokio::time::timeout(Duration::from_secs(10), async {
        q1.await.unwrap();
        q2.await.unwrap();
        input_wave.await.unwrap();
        tokio::task::spawn_blocking(move || {
            os1.join().unwrap();
            os2.join().unwrap();
            os3.join().unwrap();
        })
        .await
        .unwrap();
    })
    .await
    .expect("lock-order stress test deadlocked or timed out");

    anchor.drain_notices();
    let status: DaemonStatus = anchor.call_ok("daemon/status", json!({})).await;
    assert_eq!(status.connected_clients, 1);
    anchor.close().await;
    drain_subs.await.unwrap();
}

#[tokio::test]
async fn non_tokio_os_thread_broadcast_overflow_cleans_up_input_state_and_close_pending_session() {
    let dir = tempfile::tempdir().unwrap();
    let limits = ClientLimits {
        max_messages: 2,
        max_bytes: 512,
        max_inflight: 4,
    };
    let server = Server::with_limits(dir.path().join("home"), limits);
    let mut healthy = TestClient::new(server.clone());
    let (slow_id, slow_out, _slow_rx) = server.add_client();

    let (thread_input, live_input, mut sub_rx) =
        insert_started_live(&server, dir.path(), "t-native-input");
    server.attach_holder(&live_input, 1);
    server.attach_holder(&live_input, slow_id);
    let _ = server
        .set_client_input_state(slow_id, 1, &thread_input, true)
        .await;
    assert_eq!(
        sub_rx.recv().await.unwrap().op,
        Op::InputState { blocked: true }
    );

    let (thread_closing, live_closing, _closing_rx) =
        insert_started_live(&server, dir.path(), "t-native-close");
    let pump_done = Arc::new(tokio::sync::Notify::new());
    let pump_done_bg = pump_done.clone();
    let live_closing_bg = live_closing.clone();
    *lock(&live_closing.pump) = Some(tokio::spawn(async move {
        live_closing_bg.shutdown.cancelled().await;
        pump_done_bg.notify_one();
    }));
    server.attach_holder(&live_closing, 1);
    server.attach_holder(&live_closing, slow_id);
    let _: Value = healthy
        .call_ok("session/close", json!({ "thread_id": thread_closing }))
        .await;
    assert!(lock(&server.sessions).contains_key(&thread_closing));

    let server_native = server.clone();
    std::thread::spawn(move || {
        assert!(tokio::runtime::Handle::try_current().is_err());
        for idx in 0..5 {
            let line = json!({
                "jsonrpc": "2.0",
                "method": "terminal/output",
                "params": { "id": "pty-1", "seq": idx, "data": "out" }
            })
            .to_string();
            server_native.broadcast_line(&line);
        }
    })
    .join()
    .unwrap();

    assert!(slow_out.is_disconnected());
    let unblocked = tokio::time::timeout(Duration::from_secs(2), sub_rx.recv())
        .await
        .expect("non-Tokio overflow did not spawn sync_input_state")
        .unwrap();
    assert_eq!(unblocked.op, Op::InputState { blocked: false });
    tokio::time::timeout(Duration::from_secs(2), pump_done.notified())
        .await
        .expect("non-Tokio overflow did not shut down close_pending session");
    assert!(!lock(&server.sessions).contains_key(&thread_closing));

    healthy.drain_notices();
    healthy.close().await;
}

fn btw_update_event(
    thread_id: &ThreadId,
    sub_id: &tiechui_protocol::SubmissionId,
    side_id: &str,
) -> Event {
    use tiechui_protocol::{BTW_EVENT, BtwEvent, BtwView, ModelInfo, ThinkingLevel, TokenUsage};

    let view = BtwView {
        id: side_id.into(),
        model: ModelInfo {
            provider: "fixture".into(),
            id: "model".into(),
            context_window: 128000,
            reasoning: false,
            runtime_options: None,
            thinking_levels: vec![ThinkingLevel::Off],
        },
        thinking: ThinkingLevel::Off,
        messages: vec![],
        busy: false,
        context: None,
        total: TokenUsage::default(),
        notice: None,
    };
    Event {
        submission_id: Some(sub_id.clone()),
        thread_id: thread_id.clone(),
        epoch: SessionEpoch(0),
        event: EventKind::Extension {
            name: BTW_EVENT.into(),
            data: serde_json::to_value(BtwEvent::Update { view, open: true }).unwrap(),
        },
    }
}

#[tokio::test]
async fn lagged_resync_unblocks_btw_wait_projection_for_full_and_split_submissions() {
    let root = tempfile::tempdir().unwrap();
    let app = Server::new(root.path().join("cfg"));
    let (thread, live, bus, rx, ready_tx) = setup_bus_session(&app, root.path(), "t-btw-lag", 2);
    let mut watcher = TestClient::new(app.clone());

    bus.emit(thread_started_event(&thread, 0));
    let sub1 = tiechui_protocol::SubmissionId("sub-btw-1".into());
    lock(&live.projection).track_submission(sub1.clone());
    bus.emit(btw_update_event(&thread, &sub1, "side-1"));
    for _ in 0..6 {
        bus.emit(make_event(
            &thread,
            0,
            EventKind::RetryAvailable { available: false },
        ));
    }

    let live_wait1 = live.clone();
    let sub1_wait = sub1.clone();
    let wait1 =
        tokio::spawn(
            async move { super::btw::sync_btw_submission(&live_wait1, &sub1_wait, 1).await },
        );

    let gate = Arc::new(tokio::sync::Notify::new());
    let gate_bg = gate.clone();
    let actor = tokio::spawn(async move {
        gate_bg.notified().await;
        Ok::<(), String>(())
    });
    let _ =
        start_pump_and_wait_resync(&app, &mut watcher, &thread, &live, rx, ready_tx, actor).await;

    tokio::time::timeout(Duration::from_secs(2), wait1)
        .await
        .expect("btw wait_projection hung after Lagged rebuild_from")
        .unwrap()
        .unwrap();
    assert_eq!(lock(&live.projection).btw_view().unwrap().id, "side-1");

    verify_split_lag_btw_submission(&live, &thread, &bus).await;

    gate.notify_one();
    drop(bus);
    watcher.close().await;
}

async fn verify_split_lag_btw_submission(live: &Arc<Live>, thread: &ThreadId, bus: &EventBus) {
    let sub2 = tiechui_protocol::SubmissionId("sub-btw-2".into());
    lock(&live.projection).track_submission(sub2.clone());

    let ev1 = Event {
        submission_id: Some(sub2.clone()),
        thread_id: thread.clone(),
        epoch: SessionEpoch(0),
        event: EventKind::QueueUpdated {
            paused: false,
            steering: vec![],
            follow_up: vec![],
        },
    };
    bus.emit(ev1);
    let (core_mid, _) = live.state.resync();
    lock(&live.projection).rebuild_from(core_mid);
    live.applied.notify_waiters();

    bus.emit(btw_update_event(thread, &sub2, "side-2"));
    let live_wait2 = live.clone();
    let sub2_wait = sub2.clone();
    tokio::time::timeout(
        Duration::from_secs(2),
        super::btw::sync_btw_submission(&live_wait2, &sub2_wait, 2),
    )
    .await
    .expect("split-lag btw wait_projection hung after second event arrived")
    .unwrap();
    assert_eq!(lock(&live.projection).btw_view().unwrap().id, "side-2");
}

#[tokio::test]
async fn per_client_inbound_seq_prevents_out_of_order_input_state_from_sticking_blocked() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::new(dir.path().join("home"));
    let (client_id, out, mut rx) = server.add_client();
    let (thread, live, mut sub_rx) = insert_bounded_live(&server, dir.path(), "t-input-seq", 128);
    server.attach_holder(&live, client_id);

    server
        .set_client_input_state(client_id, 2, &thread, false)
        .await
        .unwrap();
    server
        .set_client_input_state(client_id, 1, &thread, true)
        .await
        .unwrap();
    assert!(lock(&live.clients).input_blockers.is_empty());
    assert!(!lock(&live.clients).effective_input_blocked);
    assert!(sub_rx.try_recv().is_err());

    let (peer_id, _peer_out, _peer_rx) = server.add_client();
    server.attach_holder(&live, peer_id);
    server.close_for_client(client_id, 4, &thread, false).await;
    server
        .set_client_input_state(client_id, 3, &thread, true)
        .await
        .unwrap();
    assert!(lock(&live.clients).input_blockers.is_empty());
    server.attach_holder(&live, client_id);

    for pair in 0..30 {
        for (offset, blocked) in [(1, true), (2, false)] {
            let line = json!({
                "jsonrpc": "2.0",
                "id": pair * 2 + offset,
                "method": "session/submit",
                "params": {
                    "thread_id": thread,
                    "op": { "kind": "input_state", "blocked": blocked }
                }
            })
            .to_string();
            assert!(server.receive_line(client_id, &out, line.as_bytes()).await);
        }
    }
    for _ in 0..60 {
        let _ = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .unwrap();
    }
    let mut last_blocked = false;
    while let Ok(sub) = sub_rx.try_recv() {
        if let Op::InputState { blocked } = sub.op {
            last_blocked = blocked;
        }
    }
    assert!(!last_blocked);
    assert!(lock(&live.clients).input_blockers.is_empty());
    assert!(!lock(&live.clients).effective_input_blocked);

    server.remove_client(client_id);
    server.remove_client(peer_id);
    server.shutdown_all().await;
}

#[tokio::test]
async fn disconnecting_the_first_opener_does_not_abort_a_peers_open() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let work = dir.path().join("work");
    std::fs::create_dir(&work).unwrap();
    let store =
        tiechui_session::SessionStore::create(&home, &work, &CancellationToken::new()).unwrap();
    let params = json!({"path": store.path()});
    let thread = ThreadId(store.header().id.clone());
    drop(store);
    std::fs::write(home.join("config.toml"), "model = \"fixture/m1\"\n").unwrap();
    std::fs::write(
        home.join("providers.toml"),
        "[fixture]\nwire = \"openai-completions\"\nbase_url = \"http://127.0.0.1:9\"\napi_key = \"test-key\"\n\
         models = [{ id = \"m1\", context_window = 128000, max_output = 4096 }]\n",
    )
    .unwrap();
    let server = Server::new(home);
    let (first, _out, _rx) = server.add_client();
    let mut peer = TestClient::new(server.clone());
    let (disconnected, opened, ()) = tokio::join!(
        biased;
        server.open_session_snapshot(first, super::parse(params.clone()).unwrap()),
        peer.call_ok::<Snapshot>("session/open", params),
        async { server.remove_client(first) },
    );
    assert!(disconnected.is_err());
    assert_eq!(opened.thread_id, thread);
    let _: Value = peer
        .call_ok("session/close", json!({"thread_id":thread}))
        .await;
    assert!(server.live(&thread).is_err());
    peer.close().await;
}

#[tokio::test]
async fn atomic_open_holder_lease_survives_concurrent_close_and_rolls_back_on_error() {
    let root = tempfile::tempdir().unwrap();
    let app = Server::new(root.path().join("cfg"));
    let (thread, live, mut sub_rx) = insert_bounded_live(&app, root.path(), "t-atomic-open", 1);
    let mut client_a = TestClient::new(app.clone());
    let mut client_b = TestClient::new(app.clone());

    let _: Snapshot = client_a
        .call_ok("session/open", json!({ "path": live.path }))
        .await;
    let bad_err = client_b
        .call(
            "session/open",
            json!({ "path": live.path, "model": "bad-format" }),
        )
        .await
        .unwrap_err();
    assert_eq!(bad_err["code"], -32602);
    assert_eq!(lock(&live.clients).holders.len(), 1);

    live.submissions
        .try_send(Box::new(Submission {
            id: tiechui_protocol::SubmissionId("filler".into()),
            thread_id: thread.clone(),
            epoch: SessionEpoch(1),
            op: Op::Interrupt {
                turn_id: TurnId("filler".into()),
            },
        }))
        .unwrap();

    let path = live.path.clone();
    let open_b = tokio::spawn(async move {
        let snap: Snapshot = client_b
            .call_ok("session/open", json!({ "path": path, "model": "alpha/m1" }))
            .await;
        (client_b, snap)
    });
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert_eq!(lock(&live.clients).holders.len(), 2);

    let _: Value = client_a
        .call_ok("session/close", json!({ "thread_id": thread }))
        .await;
    assert!(!live.shutdown.is_cancelled());
    assert!(lock(&app.sessions).contains_key(&thread));

    assert!(sub_rx.recv().await.is_some());
    assert!(sub_rx.recv().await.is_some());
    let (mut client_b, snap_b) = open_b.await.unwrap();
    assert_eq!(snap_b.thread_id, thread);
    assert!(!live.shutdown.is_cancelled());

    let _: Value = client_b
        .call_ok("session/close", json!({ "thread_id": thread }))
        .await;
    assert!(live.shutdown.is_cancelled());
    assert!(!lock(&app.sessions).contains_key(&thread));

    verify_failed_reopen_after_peer_close(&app, root.path(), &mut client_a, &mut client_b).await;

    client_a.disconnect();
    client_b.close().await;
}

async fn verify_failed_reopen_after_peer_close(
    server: &Arc<Server>,
    dir: &Path,
    client_a: &mut TestClient,
    client_b: &mut TestClient,
) {
    let (thread, live, sub_rx) = insert_bounded_live(server, dir, "t-rollback-close", 1);
    let _: Snapshot = client_a
        .call_ok("session/open", json!({ "path": live.path }))
        .await;
    live.submissions
        .try_send(Box::new(Submission {
            id: tiechui_protocol::SubmissionId("filler-2".into()),
            thread_id: thread.clone(),
            epoch: SessionEpoch(1),
            op: Op::Interrupt {
                turn_id: TurnId("filler".into()),
            },
        }))
        .unwrap();

    let server_bg = server.clone();
    let path = live.path.clone();
    let client_b_id = client_b.client_id();
    let open_fail = tokio::spawn(async move {
        let params: tiechui_protocol::app::SessionOpenParams =
            serde_json::from_value(json!({ "path": path, "model": "alpha/m1" })).unwrap();
        server_bg.open_session_snapshot(client_b_id, params).await
    });
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert_eq!(lock(&live.clients).holders.len(), 2);
    let _: Value = client_a
        .call_ok("session/close", json!({ "thread_id": thread }))
        .await;
    assert!(
        !live.shutdown.is_cancelled(),
        "live session stays open while client_b reopen holds a lease"
    );
    drop(sub_rx);
    assert!(open_fail.await.unwrap().is_err());
    assert!(live.shutdown.is_cancelled());
    assert!(!lock(&server.sessions).contains_key(&thread));

    let (_dead_id, dead_out, mut dead_rx) = server.add_client();
    assert!(!server.snapshot(
        99,
        &dead_out,
        tiechui_protocol::rpc::Id::Number(7),
        &live,
        None,
        Default::default(),
    ));
    let dead_reply: Value = serde_json::from_str(&dead_rx.recv().await.unwrap()).unwrap();
    assert_eq!(dead_reply["error"]["code"], -32602);
}

#[cfg(feature = "workspace")]
mod git_checkout {
    use super::*;
    use crate::app_server::worktree_tests::init_repo;
    use tiechui_protocol::workspace::WorktreeEntry;
    use tiechui_protocol::{SubagentState, SubagentStatus};

    fn setup() -> (tempfile::TempDir, PathBuf, TestClient) {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        init_repo(&repo);
        let server = Server::new(dir.path().join("home"));
        (dir, repo, TestClient::new(server))
    }

    fn checkout(root: &Path) -> Value {
        json!({"root": root, "op": {"kind": "checkout", "branch": "release/v1", "create": false}})
    }

    async fn refused(client: &mut TestClient, root: &Path, reason: &str) {
        let branch = || {
            tiechui_workspace::status_with_env(root, &Default::default())
                .unwrap()
                .unwrap()
                .branch
        };
        let before = branch();
        let err = client.call("git/run", checkout(root)).await.unwrap_err();
        assert_eq!(err["message"], format!("{reason}，无法切换分支"));
        assert_eq!(branch(), before);
    }

    #[tokio::test]
    async fn running_turn_in_subdirectory_blocks_until_completion() {
        let (_dir, repo, mut client) = setup();
        let cwd = repo.join("src");
        std::fs::create_dir(&cwd).unwrap();
        let (thread, live, _rx) = insert_started_live(&client.server_clone(), &cwd, "running");
        lock(&live.projection).apply(&make_event(
            &thread,
            1,
            EventKind::TurnStarted {
                turn: make_turn("one", TurnStatus::InProgress),
            },
        ));
        refused(&mut client, &repo, "回合运行中").await;
        lock(&live.projection).apply(&make_event(
            &thread,
            1,
            EventKind::TurnCompleted {
                turn: make_turn("one", TurnStatus::Completed),
            },
        ));
        client.call_ok::<Value>("git/run", checkout(&repo)).await;
    }

    #[tokio::test]
    async fn pending_approval_at_root_blocks_even_before_projection_catches_up() {
        let (_dir, repo, mut client) = setup();
        let (thread, _live, bus, _rx, _ready) =
            setup_bus_session(&client.server_clone(), &repo, "approval", 4);
        bus.emit(thread_started_event(&thread, 0));
        let approval_id = ApprovalId("confirm".into());
        bus.emit(make_event(
            &thread,
            0,
            EventKind::ApprovalRequested {
                turn_id: None,
                approval_id: approval_id.clone(),
                request: ApprovalRequest::Information {
                    title: "confirm".into(),
                    text: "proceed".into(),
                },
            },
        ));
        refused(&mut client, &repo, "存在待决审批").await;
        bus.emit(make_event(
            &thread,
            0,
            EventKind::ApprovalResolved { approval_id },
        ));
        client.call_ok::<Value>("git/run", checkout(&repo)).await;
    }

    #[tokio::test]
    async fn manual_compaction_without_a_turn_allows_checkout() {
        let (_dir, repo, mut client) = setup();
        let (thread, live, _rx) = insert_started_live(&client.server_clone(), &repo, "compact");
        lock(&live.projection).apply(&make_event(
            &thread,
            1,
            EventKind::CompactionStarted {
                reason: tiechui_protocol::CompactionReason::Manual,
            },
        ));
        client.call_ok::<Value>("git/run", checkout(&repo)).await;
    }

    #[tokio::test]
    async fn active_subagent_blocks_after_parent_turn_ends() {
        let (_dir, repo, mut client) = setup();
        let (thread, live, _rx) = insert_started_live(&client.server_clone(), &repo, "agent");
        let mut turn = make_turn("one", TurnStatus::Completed);
        turn.items.push(
            SubagentStatus {
                id: SubagentStatus::item_id("agent"),
                parent_call_id: ItemId("call".into()),
                agent_id: "agent".into(),
                name: None,
                state: SubagentState::Running,
                message: None,
            }
            .into_item(),
        );
        lock(&live.projection).apply(&make_event(&thread, 1, EventKind::TurnCompleted { turn }));
        refused(&mut client, &repo, "后台子代理仍在运行").await;
    }

    #[tokio::test]
    async fn background_work_blocks_branch_creation_until_idle() {
        let (_dir, repo, mut client) = setup();
        let mut live = make_live(
            repo.join("background.jsonl"),
            repo.clone(),
            mpsc::channel(1).0,
            SessionState::empty(),
            watch::channel(Some(SessionEpoch(1))).1,
        );
        let busy = tiechui_runtime::BackgroundWork::new(true);
        Arc::get_mut(&mut live).unwrap().background_work = Some(busy.clone());
        lock(&client.server_clone().sessions).insert(live.thread_id.clone(), live);
        let params =
            json!({"root": repo, "op": {"kind": "checkout", "branch": "new", "create": true}});
        let err = client.call("git/run", params.clone()).await.unwrap_err();
        assert_eq!(err["message"], "后台子代理仍在运行，无法切换分支");
        busy.set(false);
        client.call_ok::<Value>("git/run", params).await;
    }

    #[tokio::test]
    async fn managed_worktree_session_only_blocks_its_own_checkout() {
        let (_dir, repo, mut client) = setup();
        let wt: WorktreeEntry = client
            .call_ok("worktree/create", json!({"root": repo}))
            .await;
        let cwd = Path::new(&wt.path);
        assert!(tiechui_workspace::is_path_within(cwd, &repo));
        let (thread, live, _rx) = insert_started_live(&client.server_clone(), cwd, "managed");
        lock(&live.projection).apply(&make_event(
            &thread,
            1,
            EventKind::TurnStarted {
                turn: make_turn("one", TurnStatus::InProgress),
            },
        ));
        refused(&mut client, cwd, "回合运行中").await;
        client.call_ok::<Value>("git/run", checkout(&repo)).await;
    }

    #[tokio::test]
    async fn cherry_pick_and_revert_refuse_active_sessions_and_gate_turn_start() {
        let (_dir, repo, mut client) = setup();
        // Add a commit on `release/v1` so we have a valid non-merge commit to cherry-pick / revert.
        let run_git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .current_dir(&repo)
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {out:?}");
            String::from_utf8(out.stdout).unwrap()
        };
        run_git(&["switch", "release/v1"]);
        std::fs::write(repo.join("picked.txt"), "picked\n").unwrap();
        run_git(&["add", "picked.txt"]);
        run_git(&["commit", "-q", "-m", "picked commit"]);
        let pick_hash = run_git(&["rev-parse", "HEAD"]).trim().to_owned();
        run_git(&["switch", "main"]);

        let (thread, live, mut sub_rx) = insert_started_live(&client.server_clone(), &repo, "cp");
        lock(&live.projection).apply(&make_event(
            &thread,
            1,
            EventKind::TurnStarted {
                turn: make_turn("one", TurnStatus::InProgress),
            },
        ));
        for op in [
            json!({"kind": "cherry_pick", "hash": pick_hash}),
            json!({"kind": "revert", "hash": pick_hash}),
        ] {
            let err = client
                .call("git/run", json!({"root": repo, "op": op}))
                .await
                .unwrap_err();
            assert_eq!(err["message"], "回合运行中，无法切换分支");
        }
        lock(&live.projection).apply(&make_event(
            &thread,
            1,
            EventKind::TurnCompleted {
                turn: make_turn("one", TurnStatus::Completed),
            },
        ));

        // Shared gate: holding the checkout write lock delays turn-starting submissions until released.
        let server = client.server_clone();
        let write_guard = server.checkout_gate.write().await;
        let submit_server = server.clone();
        let submit_thread = thread.clone();
        let submit_task = tokio::spawn(async move {
            submit_server
                .submit(
                    &submit_thread,
                    Op::UserInput {
                        content: vec![tiechui_protocol::InputContent::Text {
                            text: "hello".into(),
                        }],
                        delivery: tiechui_protocol::InputDelivery::FollowUp,
                        client_id: None,
                    },
                )
                .await
        });
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(
            sub_rx.try_recv().is_err(),
            "turn submission must wait while checkout gate is held"
        );
        drop(write_guard);
        assert!(sub_rx.recv().await.is_some());
        submit_task.await.unwrap().unwrap();
    }
}

mod background_keep_alive {
    use super::*;
    use tiechui_protocol::app::SessionSummary;
    use tiechui_protocol::{
        AgentDispatch, AgentState, AgentTask, InputContent, MessageId, QueueTarget, QueuedInput,
        QueuedInputState, RuntimeOptions, SUBAGENTS_EVENT, SubagentState, SubagentStatus,
        SubagentsView, SubmissionId, TokenUsage,
    };
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    fn spawn_bus_actor(
        server: &Arc<Server>,
        dir: &Path,
        name: &str,
    ) -> (
        ThreadId,
        Arc<Live>,
        mpsc::UnboundedSender<Event>,
        mpsc::Receiver<Box<Submission>>,
    ) {
        let thread = ThreadId(name.into());
        let (bus, rx, state) = EventBus::new(64);
        let (submissions, sub_rx) = mpsc::channel(16);
        let (ready_tx, started) = watch::channel(None);
        let live = make_live(
            dir.join(format!("{name}.jsonl")),
            dir.to_path_buf(),
            submissions,
            state,
            started,
        );
        lock(&server.sessions).insert(thread.clone(), live.clone());
        let (emit_tx, mut emit_rx) = mpsc::unbounded_channel::<Event>();
        let shutdown = live.shutdown.clone();
        let actor_task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    () = shutdown.cancelled() => break,
                    ev = emit_rx.recv() => match ev {
                        Some(ev) => bus.emit(ev),
                        None => break,
                    },
                }
            }
            drop(bus);
            Ok::<(), String>(())
        });
        let pump = tokio::spawn(server.clone().pump(
            thread.clone(),
            rx,
            actor_task,
            live.clone(),
            ready_tx,
        ));
        *lock(&live.pump) = Some(pump);
        emit_tx.send(thread_started_event(&thread, 1)).unwrap();
        emit_tx
            .send(make_event(
                &thread,
                1,
                EventKind::RetryAvailable { available: false },
            ))
            .unwrap();
        (thread, live, emit_tx, sub_rx)
    }

    async fn wait_started(live: &Live) {
        let mut rx = live.started.clone();
        tokio::time::timeout(Duration::from_secs(2), rx.wait_for(Option::is_some))
            .await
            .expect("timed out waiting for session start")
            .unwrap();
    }

    async fn wait_closed_notice(client: &mut TestClient, expected: &ThreadId) -> SessionClosed {
        client
            .wait_matching("session/closed", |msg| {
                if msg.get("method") != Some(&json!("session/closed")) {
                    return None;
                }
                let closed: SessionClosed = serde_json::from_value(msg["params"].clone()).unwrap();
                (&closed.thread_id == expected).then_some(closed)
            })
            .await
    }

    async fn wait_sessions_changed_notice(client: &mut TestClient) {
        client
            .wait_matching("sessions/changed", |msg| {
                (msg.get("method") == Some(&json!("sessions/changed"))).then_some(())
            })
            .await;
    }

    fn subagents_event(thread: &ThreadId, state: AgentState) -> Event {
        let view = SubagentsView {
            records: vec![AgentDispatch {
                id: "d1".into(),
                session_id: thread.0.clone(),
                mode: "parallel".into(),
                background: true,
                started_at: 1,
                tasks: vec![AgentTask {
                    id: "task-1".into(),
                    name: Some("worker".into()),
                    runtime: None,
                    background: true,
                    fork: false,
                    started_at: 1,
                    agent: "worker".into(),
                    task: "check".into(),
                    state,
                    output: String::new(),
                    thinking: String::new(),
                    diagnostic: None,
                    output_path: None,
                    thinking_path: None,
                    usage: TokenUsage::default(),
                    turns: 1,
                    model: "fixture/m1".into(),
                }],
            }],
            open: false,
            pending_notifications: 0,
        };
        make_event(
            thread,
            1,
            EventKind::Extension {
                name: SUBAGENTS_EVENT.into(),
                data: serde_json::to_value(view).unwrap(),
            },
        )
    }

    fn sample_queued_input() -> QueuedInput {
        QueuedInput {
            message_id: MessageId("m-1".into()),
            submission_id: SubmissionId("s-1".into()),
            state: QueuedInputState::Queued,
            failure: None,
            target: QueueTarget {
                runtime: tiechui_protocol::DEFAULT_RUNTIME.into(),
                provider: "fixture".into(),
                model: "m1".into(),
                runtime_options: RuntimeOptions::default(),
                thinking: None,
            },
            content: vec![InputContent::Text {
                text: "follow up".into(),
            }],
            client_id: None,
        }
    }

    #[tokio::test]
    async fn session_close_keep_running_preserves_busy_turn_broadcasts_events_and_auto_closes_when_idle()
     {
        let dir = tempfile::tempdir().unwrap();
        let server = Server::new(dir.path().join("home"));
        let mut client = TestClient::new(server.clone());
        let (thread, live, emit, mut sub_rx) = spawn_bus_actor(&server, dir.path(), "t-keep-turn");
        wait_started(&live).await;

        let _: Snapshot = client
            .call_ok("session/open", json!({ "path": live.path }))
            .await;
        emit.send(make_event(
            &thread,
            1,
            EventKind::TurnStarted {
                turn: make_turn("turn-1", TurnStatus::InProgress),
            },
        ))
        .unwrap();
        super::super::wait_projection(&live, |p| p.state() == LiveState::Running)
            .await
            .unwrap();

        let _: Value = client
            .call_ok(
                "session/submit",
                json!({
                    "thread_id": thread,
                    "op": { "kind": "input_state", "blocked": true }
                }),
            )
            .await;
        assert_eq!(
            sub_rx.recv().await.unwrap().op,
            Op::InputState { blocked: true }
        );
        client.drain_notices();

        let _: Value = client
            .call_ok(
                "session/close",
                json!({ "thread_id": thread, "keep_running": true }),
            )
            .await;

        assert!(lock(&server.sessions).contains_key(&thread));
        assert!(!live.shutdown.is_cancelled());
        assert!(!live.held_by(client.client_id()));
        {
            let clients = lock(&live.clients);
            assert!(clients.holders.is_empty());
            assert!(clients.close_pending);
        }
        let unblocked = tokio::time::timeout(Duration::from_secs(2), sub_rx.recv())
            .await
            .expect("timed out waiting for input_state unblock on keep_running close")
            .unwrap();
        assert_eq!(unblocked.op, Op::InputState { blocked: false });
        assert_eq!(
            client
                .call_ok::<DaemonStatus>("daemon/status", json!({}))
                .await
                .busy_sessions,
            1
        );

        emit.send(make_event(
            &thread,
            1,
            EventKind::ApprovalRequested {
                turn_id: Some(TurnId("turn-1".into())),
                approval_id: ApprovalId("appr-bg".into()),
                request: ApprovalRequest::Information {
                    title: "confirm".into(),
                    text: "allow background tool".into(),
                },
            },
        ))
        .unwrap();
        assert!(matches!(
            client.next_event(&thread).await,
            EventKind::ApprovalRequested { approval_id, .. } if approval_id.0 == "appr-bg"
        ));

        emit.send(make_event(
            &thread,
            1,
            EventKind::ApprovalResolved {
                approval_id: ApprovalId("appr-bg".into()),
            },
        ))
        .unwrap();
        assert!(matches!(
            client.next_event(&thread).await,
            EventKind::ApprovalResolved { approval_id } if approval_id.0 == "appr-bg"
        ));
        assert!(lock(&server.sessions).contains_key(&thread));
        assert!(!live.shutdown.is_cancelled());

        emit.send(make_event(
            &thread,
            1,
            EventKind::TurnCompleted {
                turn: make_turn("turn-1", TurnStatus::Completed),
            },
        ))
        .unwrap();

        assert!(matches!(
            client.next_event(&thread).await,
            EventKind::TurnCompleted { turn } if turn.id.0 == "turn-1"
        ));
        let closed = wait_closed_notice(&mut client, &thread).await;
        assert_eq!(closed.error, None);
        wait_sessions_changed_notice(&mut client).await;

        assert!(!lock(&server.sessions).contains_key(&thread));
        assert!(live.shutdown.is_cancelled());
        assert_eq!(
            client
                .call_ok::<DaemonStatus>("daemon/status", json!({}))
                .await
                .busy_sessions,
            0
        );

        client.close().await;
    }

    #[tokio::test]
    async fn session_close_keep_running_reopen_reattaches_live_and_clears_close_pending() {
        let dir = tempfile::tempdir().unwrap();
        let server = Server::new(dir.path().join("home"));
        let mut client_a = TestClient::new(server.clone());
        let mut client_b = TestClient::new(server.clone());
        let (thread, live, emit, _sub_rx) = spawn_bus_actor(&server, dir.path(), "t-reattach");
        wait_started(&live).await;

        let opened: Snapshot = client_a
            .call_ok("session/open", json!({ "path": live.path }))
            .await;
        emit.send(make_event(
            &thread,
            1,
            EventKind::TurnStarted {
                turn: make_turn("turn-live", TurnStatus::InProgress),
            },
        ))
        .unwrap();
        super::super::wait_projection(&live, |p| p.state() == LiveState::Running)
            .await
            .unwrap();

        let _: Value = client_a
            .call_ok(
                "session/close",
                json!({ "thread_id": thread, "keep_running": true }),
            )
            .await;
        assert!(lock(&live.clients).close_pending);
        assert!(lock(&live.clients).holders.is_empty());

        let bad_err = client_b
            .call(
                "session/open",
                json!({ "path": live.path, "model": "bad-format" }),
            )
            .await
            .unwrap_err();
        assert_eq!(bad_err["code"], -32602);
        assert!(lock(&server.sessions).contains_key(&thread));
        assert!(!live.shutdown.is_cancelled());
        assert!(lock(&live.clients).close_pending);

        let rejoined: Snapshot = client_b
            .call_ok("session/open", json!({ "path": live.path }))
            .await;
        assert_eq!(rejoined.thread_id, thread);
        assert_eq!(rejoined.resume_token, opened.resume_token);
        assert!(rejoined.events.iter().any(|ev| matches!(
            &ev.event,
            EventKind::TurnStarted { turn } if turn.id.0 == "turn-live"
        )));
        {
            let clients = lock(&live.clients);
            assert!(clients.holders.contains(&client_b.client_id()));
            assert!(!clients.close_pending);
        }
        client_b.drain_notices();

        emit.send(make_event(
            &thread,
            1,
            EventKind::TurnCompleted {
                turn: make_turn("turn-live", TurnStatus::Completed),
            },
        ))
        .unwrap();
        assert!(matches!(
            client_b.next_event(&thread).await,
            EventKind::TurnCompleted { turn } if turn.id.0 == "turn-live"
        ));
        assert!(lock(&server.sessions).contains_key(&thread));
        assert!(!live.shutdown.is_cancelled());

        let _: Value = client_b
            .call_ok("session/close", json!({ "thread_id": thread }))
            .await;
        assert!(!lock(&server.sessions).contains_key(&thread));
        assert!(live.shutdown.is_cancelled());

        client_a.disconnect();
        client_b.close().await;
    }

    #[tokio::test]
    async fn session_close_keep_running_closes_immediately_when_idle_and_default_close_stops_busy()
    {
        let dir = tempfile::tempdir().unwrap();
        let server = Server::new(dir.path().join("home"));
        let mut client = TestClient::new(server.clone());

        let (idle_thread, idle_live, _emit_idle, _rx_idle) =
            spawn_bus_actor(&server, dir.path(), "t-idle-keep");
        wait_started(&idle_live).await;
        let _: Snapshot = client
            .call_ok("session/open", json!({ "path": idle_live.path }))
            .await;
        let _: Value = client
            .call_ok(
                "session/close",
                json!({ "thread_id": idle_thread, "keep_running": true }),
            )
            .await;
        assert!(!lock(&server.sessions).contains_key(&idle_thread));
        assert!(idle_live.shutdown.is_cancelled());

        let (busy_thread, busy_live, emit_busy, _rx_busy) =
            spawn_bus_actor(&server, dir.path(), "t-default-stop");
        wait_started(&busy_live).await;
        let _: Snapshot = client
            .call_ok("session/open", json!({ "path": busy_live.path }))
            .await;
        emit_busy
            .send(make_event(
                &busy_thread,
                1,
                EventKind::TurnStarted {
                    turn: make_turn("t-stop", TurnStatus::InProgress),
                },
            ))
            .unwrap();
        super::super::wait_projection(&busy_live, |p| p.state() == LiveState::Running)
            .await
            .unwrap();
        let _: Value = client
            .call_ok("session/close", json!({ "thread_id": busy_thread }))
            .await;
        assert!(!lock(&server.sessions).contains_key(&busy_thread));
        assert!(busy_live.shutdown.is_cancelled());

        let (false_thread, false_live, emit_false, _rx_false) =
            spawn_bus_actor(&server, dir.path(), "t-false-stop");
        wait_started(&false_live).await;
        let _: Snapshot = client
            .call_ok("session/open", json!({ "path": false_live.path }))
            .await;
        emit_false
            .send(make_event(
                &false_thread,
                1,
                EventKind::ApprovalRequested {
                    turn_id: None,
                    approval_id: ApprovalId("appr-stop".into()),
                    request: ApprovalRequest::Information {
                        title: "confirm".into(),
                        text: "stop now".into(),
                    },
                },
            ))
            .unwrap();
        super::super::wait_projection(&false_live, |p| p.has_pending_approval())
            .await
            .unwrap();
        let _: Value = client
            .call_ok(
                "session/close",
                json!({ "thread_id": false_thread, "keep_running": false }),
            )
            .await;
        assert!(!lock(&server.sessions).contains_key(&false_thread));
        assert!(false_live.shutdown.is_cancelled());

        client.close().await;
    }

    #[tokio::test]
    async fn session_close_keep_running_waits_for_approval_queued_input_and_subagent() {
        let dir = tempfile::tempdir().unwrap();
        let server = Server::new(dir.path().join("home"));
        let mut client = TestClient::new(server.clone());

        // 1. Standalone pending question (turn_id: None).
        let (q_thread, q_live, q_emit, _q_rx) =
            spawn_bus_actor(&server, dir.path(), "t-keep-question");
        wait_started(&q_live).await;
        let _: Snapshot = client
            .call_ok("session/open", json!({ "path": q_live.path }))
            .await;
        q_emit
            .send(make_event(
                &q_thread,
                1,
                EventKind::ApprovalRequested {
                    turn_id: None,
                    approval_id: ApprovalId("q-1".into()),
                    request: ApprovalRequest::Questions {
                        questions: vec![tiechui_protocol::Question {
                            id: "choice".into(),
                            header: "Confirm".into(),
                            question: "Proceed?".into(),
                            options: None,
                            secret: false,
                            fixed_options: false,
                        }],
                    },
                },
            ))
            .unwrap();
        super::super::wait_projection(&q_live, |p| p.has_pending_approval())
            .await
            .unwrap();
        let _: Value = client
            .call_ok(
                "session/close",
                json!({ "thread_id": q_thread, "keep_running": true }),
            )
            .await;
        assert!(lock(&server.sessions).contains_key(&q_thread));
        q_emit
            .send(make_event(
                &q_thread,
                1,
                EventKind::ApprovalResolved {
                    approval_id: ApprovalId("q-1".into()),
                },
            ))
            .unwrap();
        wait_closed_notice(&mut client, &q_thread).await;
        assert!(!lock(&server.sessions).contains_key(&q_thread));

        // 2. Queued input with no active turn.
        let (queue_thread, queue_live, queue_emit, _queue_rx) =
            spawn_bus_actor(&server, dir.path(), "t-keep-queue");
        wait_started(&queue_live).await;
        let _: Snapshot = client
            .call_ok("session/open", json!({ "path": queue_live.path }))
            .await;
        queue_emit
            .send(make_event(
                &queue_thread,
                1,
                EventKind::QueueUpdated {
                    paused: true,
                    steering: vec![],
                    follow_up: vec![sample_queued_input()],
                },
            ))
            .unwrap();
        super::super::wait_projection(&queue_live, |p| p.busy())
            .await
            .unwrap();
        let _: Value = client
            .call_ok(
                "session/close",
                json!({ "thread_id": queue_thread, "keep_running": true }),
            )
            .await;
        assert!(lock(&server.sessions).contains_key(&queue_thread));
        queue_emit
            .send(make_event(
                &queue_thread,
                1,
                EventKind::QueueUpdated {
                    paused: false,
                    steering: vec![],
                    follow_up: vec![],
                },
            ))
            .unwrap();
        wait_closed_notice(&mut client, &queue_thread).await;
        assert!(!lock(&server.sessions).contains_key(&queue_thread));

        // 3. Active native subagent after parent turn finished.
        let (sub_thread, sub_live, sub_emit, _sub_rx) =
            spawn_bus_actor(&server, dir.path(), "t-keep-subagent");
        wait_started(&sub_live).await;
        let _: Snapshot = client
            .call_ok("session/open", json!({ "path": sub_live.path }))
            .await;
        sub_emit
            .send(subagents_event(&sub_thread, AgentState::Running))
            .unwrap();
        super::super::wait_projection(&sub_live, |p| p.has_active_subagent())
            .await
            .unwrap();
        let _: Value = client
            .call_ok(
                "session/close",
                json!({ "thread_id": sub_thread, "keep_running": true }),
            )
            .await;
        assert!(lock(&server.sessions).contains_key(&sub_thread));
        assert_eq!(
            client
                .call_ok::<DaemonStatus>("daemon/status", json!({}))
                .await
                .busy_sessions,
            1
        );
        sub_emit
            .send(subagents_event(&sub_thread, AgentState::Completed))
            .unwrap();
        wait_closed_notice(&mut client, &sub_thread).await;
        assert!(!lock(&server.sessions).contains_key(&sub_thread));

        // 4. Active external subagent via SubagentStatus item.
        let (ext_thread, ext_live, ext_emit, _ext_rx) =
            spawn_bus_actor(&server, dir.path(), "t-keep-ext-subagent");
        wait_started(&ext_live).await;
        let _: Snapshot = client
            .call_ok("session/open", json!({ "path": ext_live.path }))
            .await;
        let mut completed_turn = make_turn("turn-ext", TurnStatus::Completed);
        completed_turn.items.push(
            SubagentStatus {
                id: SubagentStatus::item_id("agent-1"),
                parent_call_id: ItemId("call-1".into()),
                agent_id: "agent-1".into(),
                name: Some("worker".into()),
                state: SubagentState::Running,
                message: None,
            }
            .into_item(),
        );
        ext_emit
            .send(make_event(
                &ext_thread,
                1,
                EventKind::TurnCompleted {
                    turn: completed_turn,
                },
            ))
            .unwrap();
        super::super::wait_projection(&ext_live, |p| p.has_active_subagent())
            .await
            .unwrap();
        let _: Value = client
            .call_ok(
                "session/close",
                json!({ "thread_id": ext_thread, "keep_running": true }),
            )
            .await;
        assert!(lock(&server.sessions).contains_key(&ext_thread));
        let mut done_turn = make_turn("turn-ext-done", TurnStatus::Completed);
        done_turn.items.push(
            SubagentStatus {
                id: SubagentStatus::item_id("agent-1"),
                parent_call_id: ItemId("call-1".into()),
                agent_id: "agent-1".into(),
                name: Some("worker".into()),
                state: SubagentState::Completed,
                message: Some("done".into()),
            }
            .into_item(),
        );
        ext_emit
            .send(make_event(
                &ext_thread,
                1,
                EventKind::TurnCompleted { turn: done_turn },
            ))
            .unwrap();
        wait_closed_notice(&mut client, &ext_thread).await;
        assert!(!lock(&server.sessions).contains_key(&ext_thread));

        client.close().await;
    }

    #[tokio::test]
    async fn disconnect_with_close_pending_defers_busy_session_and_auto_closes_when_idle() {
        let dir = tempfile::tempdir().unwrap();
        let server = Server::new(dir.path().join("home"));
        let mut client_a = TestClient::new(server.clone());
        let mut client_b = TestClient::new(server.clone());
        let (thread, live, emit, mut sub_rx) =
            spawn_bus_actor(&server, dir.path(), "t-disconnect-busy");
        wait_started(&live).await;

        let _: Snapshot = client_a
            .call_ok("session/open", json!({ "path": live.path }))
            .await;
        let _: Snapshot = client_b
            .call_ok("session/open", json!({ "path": live.path }))
            .await;
        emit.send(make_event(
            &thread,
            1,
            EventKind::TurnStarted {
                turn: make_turn("turn-busy", TurnStatus::InProgress),
            },
        ))
        .unwrap();
        super::super::wait_projection(&live, |p| p.state() == LiveState::Running)
            .await
            .unwrap();

        let _: Value = client_b
            .call_ok(
                "session/submit",
                json!({
                    "thread_id": thread,
                    "op": { "kind": "input_state", "blocked": true }
                }),
            )
            .await;
        assert_eq!(
            sub_rx.recv().await.unwrap().op,
            Op::InputState { blocked: true }
        );

        let _: Value = client_a
            .call_ok("session/close", json!({ "thread_id": thread }))
            .await;
        assert!(lock(&live.clients).close_pending);
        assert!(lock(&server.sessions).contains_key(&thread));
        client_a.drain_notices();

        client_b.disconnect();

        assert!(lock(&server.sessions).contains_key(&thread));
        assert!(!live.shutdown.is_cancelled());
        {
            let clients = lock(&live.clients);
            assert!(clients.holders.is_empty());
            assert!(clients.close_pending);
        }
        let unblocked = tokio::time::timeout(Duration::from_secs(2), sub_rx.recv())
            .await
            .expect("timed out waiting for disconnect unblock on busy close_pending session")
            .unwrap();
        assert_eq!(unblocked.op, Op::InputState { blocked: false });

        emit.send(make_event(
            &thread,
            1,
            EventKind::TurnCompleted {
                turn: make_turn("turn-busy", TurnStatus::Completed),
            },
        ))
        .unwrap();
        assert!(matches!(
            client_a.next_event(&thread).await,
            EventKind::TurnCompleted { turn } if turn.id.0 == "turn-busy"
        ));
        let closed = wait_closed_notice(&mut client_a, &thread).await;
        assert_eq!(closed.error, None);
        assert!(!lock(&server.sessions).contains_key(&thread));
        assert!(live.shutdown.is_cancelled());

        client_a.close().await;
    }

    #[tokio::test]
    async fn real_session_keep_running_persists_completed_turn_to_jsonl_and_auto_closes() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let work = dir.path().join("work");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&work).unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let request_seen = Arc::new(tokio::sync::Notify::new());
        let release_reply = Arc::new(tokio::sync::Notify::new());
        let request_seen_bg = request_seen.clone();
        let release_reply_bg = release_reply.clone();
        let mock_task = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let _ = socket.read(&mut buf).await;
            request_seen_bg.notify_one();
            release_reply_bg.notified().await;
            let body = super::super::tests::sse_chat("background reply persisted");
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            socket.write_all(response.as_bytes()).await.unwrap();
            let _ = socket.shutdown().await;
        });

        std::fs::write(home.join("config.toml"), "model = \"fixture/m1\"\n").unwrap();
        std::fs::write(
            home.join("providers.toml"),
            format!(
                "[fixture]\nwire = \"openai-completions\"\nbase_url = \"http://{addr}\"\napi_key = \"sk-test\"\n\
                 models = [{{ id = \"m1\", context_window = 128000, max_output = 4096 }}]\n"
            ),
        )
        .unwrap();

        let server = Server::new(home);
        let mut client = TestClient::new(server.clone());
        let opened: Snapshot = client.call_ok("session/open", json!({ "cwd": work })).await;
        let thread = opened.thread_id.clone();

        let _: Value = client
            .call_ok(
                "session/submit",
                json!({
                    "thread_id": thread,
                    "op": {
                        "kind": "user_input",
                        "content": [{ "kind": "text", "text": "hello background" }],
                        "delivery": "follow_up"
                    }
                }),
            )
            .await;

        tokio::time::timeout(Duration::from_secs(5), request_seen.notified())
            .await
            .expect("mock provider did not receive turn request");
        client
            .wait_matching("turn_started", |msg| {
                if msg.get("method") != Some(&json!("session/event")) {
                    return None;
                }
                let ev: tiechui_protocol::app::SessionEvent =
                    serde_json::from_value(msg["params"].clone()).unwrap();
                (ev.event.thread_id == thread
                    && matches!(ev.event.event, EventKind::TurnStarted { .. }))
                .then_some(())
            })
            .await;

        let _: Value = client
            .call_ok(
                "session/close",
                json!({ "thread_id": thread, "keep_running": true }),
            )
            .await;
        assert!(lock(&server.sessions).contains_key(&thread));
        let listed_running: Vec<SessionSummary> = client
            .call_ok("session/list", json!({ "cwd": work, "archived": false }))
            .await;
        assert_eq!(
            listed_running
                .iter()
                .find(|s| s.thread_id == thread)
                .and_then(|s| s.live),
            Some(LiveState::Running)
        );

        release_reply.notify_one();

        let completed_turn = loop {
            if let EventKind::TurnCompleted { turn } = client.next_event(&thread).await {
                break turn;
            }
        };
        assert_eq!(completed_turn.status, TurnStatus::Completed);
        assert!(completed_turn.items.iter().any(|item| matches!(
            item,
            Item::Known(KnownItem::AssistantMessage { text, .. })
                if text == "background reply persisted"
        )));

        let closed = wait_closed_notice(&mut client, &thread).await;
        assert_eq!(closed.error, None);
        wait_sessions_changed_notice(&mut client).await;
        assert!(!lock(&server.sessions).contains_key(&thread));

        let reopened: Snapshot = client
            .call_ok("session/open", json!({ "path": opened.path }))
            .await;
        assert!(reopened.events.iter().any(|ev| matches!(
            &ev.event,
            EventKind::ThreadStarted { thread, .. }
                if thread.turns.iter().any(|turn| turn.items.iter().any(|item| matches!(
                    item,
                    Item::Known(KnownItem::AssistantMessage { text, .. })
                        if text == "background reply persisted"
                )))
        )));

        mock_task.await.unwrap();
        client.close().await;
    }

    #[tokio::test]
    async fn concurrent_reopen_during_background_close_preserves_new_session_and_suppresses_stale_closed()
     {
        let dir = tempfile::tempdir().unwrap();
        let server = Server::new(dir.path().join("home"));
        let mut client = TestClient::new(server.clone());

        // 1. Old pump exiting naturally after live_1 was replaced by live_2 must NOT evict live_2
        //    or emit session/closed for the thread.
        let (thread_a, live_a1, emit_a1, _rx_a1) =
            spawn_bus_actor(&server, dir.path(), "t-reopen-pump");
        wait_started(&live_a1).await;
        let _ = lock(&server.sessions).remove(&thread_a);
        let (_thread_a2, live_a2, _emit_a2, _rx_a2) =
            spawn_bus_actor(&server, dir.path(), "t-reopen-pump");
        wait_started(&live_a2).await;
        let _: Snapshot = client
            .call_ok("session/open", json!({ "path": live_a2.path }))
            .await;
        client.drain_notices();

        let pump_a1 = lock(&live_a1.pump).take().unwrap();
        drop(emit_a1);
        tokio::time::timeout(Duration::from_secs(2), pump_a1)
            .await
            .expect("live_a1 pump did not exit")
            .unwrap();

        assert!(
            lock(&server.sessions)
                .get(&thread_a)
                .is_some_and(|cur| Arc::ptr_eq(cur, &live_a2)),
            "exiting old pump must not evict reopened live_a2"
        );
        let snap_a2: Snapshot = client
            .call_ok("session/snapshot", json!({ "thread_id": thread_a }))
            .await;
        assert_eq!(snap_a2.thread_id, thread_a);
        assert!(
            !client.buffered_has_closed(&thread_a),
            "exiting old pump must not emit stale session/closed after reopen"
        );

        // 2. Stale background shutdown finishing after concurrent reopen must NOT emit session/closed.
        let thread_b = ThreadId("t-reopen-bg".into());
        let (bus_b1, rx_b1, state_b1) = EventBus::new(64);
        let (sub_b1, _sub_rx_b1) = mpsc::channel(16);
        let (ready_b1, started_b1) = watch::channel(None);
        let live_b1 = make_live(
            dir.path().join("t-reopen-bg.jsonl"),
            dir.path().to_path_buf(),
            sub_b1,
            state_b1,
            started_b1,
        );
        lock(&server.sessions).insert(thread_b.clone(), live_b1.clone());
        let (emit_b1, mut emit_rx_b1) = mpsc::unbounded_channel::<Event>();
        let actor_gate = Arc::new(tokio::sync::Notify::new());
        let actor_gate_bg = actor_gate.clone();
        let shutdown_b1 = live_b1.shutdown.clone();
        let actor_b1 = tokio::spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    () = shutdown_b1.cancelled() => break,
                    ev = emit_rx_b1.recv() => match ev {
                        Some(ev) => bus_b1.emit(ev),
                        None => break,
                    },
                }
            }
            actor_gate_bg.notified().await;
            drop(bus_b1);
            Ok::<(), String>(())
        });
        let pump_b1 = tokio::spawn(server.clone().pump(
            thread_b.clone(),
            rx_b1,
            actor_b1,
            live_b1.clone(),
            ready_b1,
        ));
        *lock(&live_b1.pump) = Some(pump_b1);
        emit_b1.send(thread_started_event(&thread_b, 1)).unwrap();
        emit_b1
            .send(make_event(
                &thread_b,
                1,
                EventKind::RetryAvailable { available: false },
            ))
            .unwrap();
        wait_started(&live_b1).await;

        let _: Snapshot = client
            .call_ok("session/open", json!({ "path": live_b1.path }))
            .await;
        emit_b1
            .send(make_event(
                &thread_b,
                1,
                EventKind::TurnStarted {
                    turn: make_turn("turn-b1", TurnStatus::InProgress),
                },
            ))
            .unwrap();
        super::super::wait_projection(&live_b1, |p| p.state() == LiveState::Running)
            .await
            .unwrap();
        let _: Value = client
            .call_ok(
                "session/close",
                json!({ "thread_id": thread_b, "keep_running": true }),
            )
            .await;

        emit_b1
            .send(make_event(
                &thread_b,
                1,
                EventKind::TurnCompleted {
                    turn: make_turn("turn-b1", TurnStatus::Completed),
                },
            ))
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), live_b1.shutdown.cancelled())
            .await
            .expect("live_b1 should begin background auto-close once idle");
        assert!(!lock(&server.sessions).contains_key(&thread_b));

        let (_thread_b2, live_b2, _emit_b2, _rx_b2) =
            spawn_bus_actor(&server, dir.path(), "t-reopen-bg");
        wait_started(&live_b2).await;
        let _: Snapshot = client
            .call_ok("session/open", json!({ "path": live_b2.path }))
            .await;
        client.drain_notices();

        actor_gate.notify_one();
        wait_sessions_changed_notice(&mut client).await;

        assert!(
            lock(&server.sessions)
                .get(&thread_b)
                .is_some_and(|cur| Arc::ptr_eq(cur, &live_b2))
        );
        assert!(
            !client.buffered_has_closed(&thread_b),
            "stale background cleanup must not emit session/closed after concurrent reopen"
        );
        let snap_b2: Snapshot = client
            .call_ok("session/snapshot", json!({ "thread_id": thread_b }))
            .await;
        assert_eq!(snap_b2.thread_id, thread_b);

        client.close().await;
    }

    #[tokio::test]
    async fn background_work_clearing_without_event_auto_closes_close_pending_session() {
        let dir = tempfile::tempdir().unwrap();
        let server = Server::new(dir.path().join("home"));
        let mut client = TestClient::new(server.clone());

        let thread = ThreadId("t-bg-work-only".into());
        let (bus, rx, state) = EventBus::new(64);
        let (submissions, _sub_rx) = mpsc::channel(16);
        let (ready_tx, started) = watch::channel(None);
        let bg_work = tiechui_runtime::BackgroundWork::new(true);
        let mut live = make_live(
            dir.path().join("t-bg-work-only.jsonl"),
            dir.path().to_path_buf(),
            submissions,
            state,
            started,
        );
        Arc::get_mut(&mut live).unwrap().background_work = Some(bg_work.clone());
        lock(&server.sessions).insert(thread.clone(), live.clone());

        let (emit_tx, mut emit_rx) = mpsc::unbounded_channel::<Event>();
        let shutdown = live.shutdown.clone();
        let actor_task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    () = shutdown.cancelled() => break,
                    ev = emit_rx.recv() => match ev {
                        Some(ev) => bus.emit(ev),
                        None => break,
                    },
                }
            }
            drop(bus);
            Ok::<(), String>(())
        });
        let pump = tokio::spawn(server.clone().pump(
            thread.clone(),
            rx,
            actor_task,
            live.clone(),
            ready_tx,
        ));
        *lock(&live.pump) = Some(pump);
        emit_tx.send(thread_started_event(&thread, 1)).unwrap();
        emit_tx
            .send(make_event(
                &thread,
                1,
                EventKind::RetryAvailable { available: false },
            ))
            .unwrap();
        wait_started(&live).await;

        let _: Snapshot = client
            .call_ok("session/open", json!({ "path": live.path }))
            .await;
        client.drain_notices();

        let _: Value = client
            .call_ok(
                "session/close",
                json!({ "thread_id": thread, "keep_running": true }),
            )
            .await;
        assert!(lock(&server.sessions).contains_key(&thread));
        assert!(!live.shutdown.is_cancelled());
        assert_eq!(
            client
                .call_ok::<DaemonStatus>("daemon/status", json!({}))
                .await
                .busy_sessions,
            1
        );

        // Clear background_work with ZERO EventBus events.
        bg_work.set(false);

        let closed = wait_closed_notice(&mut client, &thread).await;
        assert_eq!(closed.error, None);
        wait_sessions_changed_notice(&mut client).await;
        assert!(!lock(&server.sessions).contains_key(&thread));
        assert!(live.shutdown.is_cancelled());
        assert_eq!(
            client
                .call_ok::<DaemonStatus>("daemon/status", json!({}))
                .await
                .busy_sessions,
            0
        );

        client.close().await;
    }
}

#[cfg(feature = "fake-runtime")]
pub(in crate::app_server) mod fake_lifecycle_harness {
    use std::future::Future;
    use std::path::{Path, PathBuf};
    use std::pin::Pin;
    use std::sync::Arc;
    use std::task::{Context, Poll};

    use serde_json::json;
    use tiechui_module_api::async_trait;
    use tiechui_protocol::{RuntimeCapabilities, ThreadId};
    use tiechui_runtime::{Backend, Driver, Launch, ModelCatalogue, Probe, Registry};
    use tiechui_session::SessionStore;
    use tokio_util::sync::CancellationToken;

    use crate::app_server::Server;

    struct NamedFakeDriver {
        id: &'static str,
        label: &'static str,
    }

    #[async_trait]
    impl Driver for NamedFakeDriver {
        fn id(&self) -> &'static str {
            self.id
        }

        fn label(&self) -> &'static str {
            self.label
        }

        fn capabilities(&self) -> RuntimeCapabilities {
            tiechui_runtime::fake::FakeDriver.capabilities()
        }

        fn gated_ops(&self) -> &'static [&'static str] {
            tiechui_runtime::fake::FakeDriver.gated_ops()
        }

        async fn probe(&self, launch: &Launch) -> Probe {
            tiechui_runtime::fake::FakeDriver.probe(launch).await
        }

        async fn list_models(&self, launch: &Launch) -> Result<ModelCatalogue, String> {
            let mut cat = tiechui_runtime::fake::FakeDriver
                .list_models(launch)
                .await?;
            for model in &mut cat.models {
                model.provider = self.id.to_owned();
            }
            Ok(cat)
        }

        fn backend(&self, launch: &Launch) -> Result<Box<dyn Backend>, String> {
            tiechui_runtime::fake::FakeDriver.backend(launch)
        }
    }

    pub(in crate::app_server) async fn poll_once<F: Future + Unpin>(
        fut: &mut F,
    ) -> Poll<F::Output> {
        std::future::poll_fn(|cx: &mut Context<'_>| Poll::Ready(Pin::new(&mut *fut).poll(cx))).await
    }

    struct ThreadUnparker(std::thread::Thread);

    impl std::task::Wake for ThreadUnparker {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }

        fn wake_by_ref(self: &Arc<Self>) {
            self.0.unpark();
        }
    }

    pub(in crate::app_server) fn poll_blocking_until<F: Future + Unpin>(
        fut: &mut F,
        mut stop: impl FnMut() -> bool,
    ) -> Option<F::Output> {
        let waker = std::task::Waker::from(Arc::new(ThreadUnparker(std::thread::current())));
        let mut cx = Context::from_waker(&waker);
        loop {
            match Pin::new(&mut *fut).poll(&mut cx) {
                Poll::Ready(out) => return Some(out),
                Poll::Pending => {
                    if stop() {
                        return None;
                    }
                    std::thread::park_timeout(std::time::Duration::from_millis(50));
                }
            }
        }
    }

    pub(in crate::app_server) fn advance_blocking_polls<F: Future + Unpin>(
        fut: &mut F,
        pending_polls: usize,
    ) -> Option<F::Output> {
        let waker = std::task::Waker::from(Arc::new(ThreadUnparker(std::thread::current())));
        let mut cx = Context::from_waker(&waker);
        for step in 0..pending_polls {
            match Pin::new(&mut *fut).poll(&mut cx) {
                Poll::Ready(out) => return Some(out),
                Poll::Pending => {
                    std::thread::park_timeout(std::time::Duration::from_millis(50));
                    if step + 1 == pending_polls {
                        return None;
                    }
                }
            }
        }
        None
    }

    pub(in crate::app_server) fn fake_home_child(
        marker: &str,
        test_name: &str,
    ) -> Option<(PathBuf, PathBuf)> {
        let home =
            crate::app_server::tests::isolated_home_child_with(marker, test_name, |cmd, home| {
                let dir = home.parent().unwrap();
                let script = dir.join("fake-script.json");
                std::fs::write(&script, json!({ "turns": [] }).to_string()).unwrap();
                cmd.env(tiechui_runtime::fake::SCRIPT_ENV, script);
            })?;
        let work = home.parent().unwrap().join("work");
        std::fs::create_dir_all(&work).unwrap();
        Some((home, work))
    }

    pub(in crate::app_server) fn server_with_fakes(home: PathBuf) -> Arc<Server> {
        let runtimes = Arc::new(
            Registry::new(
                vec![
                    Arc::new(NamedFakeDriver {
                        id: "fake",
                        label: "Fake",
                    }),
                    Arc::new(NamedFakeDriver {
                        id: "fake-alt",
                        label: "FakeAlt",
                    }),
                ],
                Launch::default(),
            )
            .unwrap(),
        );
        Server::with_runtimes(home, runtimes)
    }

    pub(in crate::app_server) fn create_fake_session(
        home: &Path,
        work: &Path,
    ) -> (ThreadId, PathBuf) {
        let store = SessionStore::create_for_runtime(
            home,
            work,
            Some("fake"),
            false,
            &CancellationToken::new(),
        )
        .unwrap();
        (ThreadId(store.header().id.clone()), store.path().to_owned())
    }
}

#[cfg(feature = "fake-runtime")]
mod lifecycle_regressions {
    use std::sync::Arc;
    use std::task::Poll;

    use serde_json::{Value, json};
    use tiechui_protocol::app::Snapshot;

    use super::fake_lifecycle_harness::{
        create_fake_session, fake_home_child, poll_blocking_until, poll_once, server_with_fakes,
    };
    use crate::app_server::lock;
    use crate::app_server::tests::TestClient;

    #[cfg(unix)]
    #[tokio::test]
    async fn symlink_home_second_open_joins_existing_session() {
        let Some((real_home, work)) = fake_home_child(
            "TC_LC_SYMLINK_HOME",
            "app_server::multi_client_tests::lifecycle_regressions::symlink_home_second_open_joins_existing_session",
        ) else {
            return;
        };
        let real_home_canon = std::fs::canonicalize(&real_home).unwrap();
        let link_home = real_home.parent().unwrap().join("link_home");
        std::os::unix::fs::symlink(&real_home_canon, &link_home).unwrap();

        let (tid, abs_path) = create_fake_session(&real_home_canon, &work);
        let rel = abs_path.strip_prefix(&real_home_canon).unwrap();
        let link_path = link_home.join(rel);

        let server = server_with_fakes(link_home);
        let mut c1 = TestClient::new(server.clone());
        let mut c2 = TestClient::new(server.clone());

        let snap1: Snapshot = c1
            .call_ok("session/open", json!({ "path": link_path }))
            .await;
        assert_eq!(snap1.thread_id, tid);

        let snap2: Snapshot = c2
            .call_ok("session/open", json!({ "path": link_path }))
            .await;
        assert_eq!(snap2.thread_id, tid);

        c2.disconnect();
        c1.close().await;
    }

    async fn drive_replace_and_concurrent_open(
        server: &crate::app_server::Server,
        tid: &tiechui_protocol::ThreadId,
        mut replace_fut: std::pin::Pin<
            &mut impl std::future::Future<Output = Result<Value, Value>>,
        >,
        mut open_fut: std::pin::Pin<&mut impl std::future::Future<Output = Result<Value, Value>>>,
    ) -> (Result<Value, Value>, Result<Value, Value>) {
        let mut replace_done = None;
        let mut open_started = false;
        let mut open_done = None;
        while replace_done.is_none() || open_done.is_none() {
            if replace_done.is_none()
                && let Poll::Ready(res) = poll_once(&mut replace_fut).await
            {
                replace_done = Some(res);
            }
            open_started |= replace_done.is_some() || !lock(&server.sessions).contains_key(tid);
            if open_started
                && open_done.is_none()
                && let Poll::Ready(res) = poll_once(&mut open_fut).await
            {
                open_done = Some(res);
            }
            tokio::task::yield_now().await;
        }
        (replace_done.unwrap(), open_done.unwrap())
    }

    #[tokio::test]
    async fn concurrent_open_waits_for_reload_instead_of_writer_lock() {
        let Some((home, work)) = fake_home_child(
            "TC_LC_RELOAD_OPEN_HOME",
            "app_server::multi_client_tests::lifecycle_regressions::concurrent_open_waits_for_reload_instead_of_writer_lock",
        ) else {
            return;
        };
        let server = server_with_fakes(home.clone());
        let (tid, path) = create_fake_session(&home, &work);
        let mut c1 = TestClient::new(server.clone());
        let mut c2 = TestClient::new(server.clone());

        let _: Snapshot = c1.call_ok("session/open", json!({ "path": path })).await;

        let (reload_res, open_res) = {
            let reload_fut = c1.call("session/reload", json!({ "thread_id": tid }));
            let open_fut = c2.call("session/open", json!({ "path": path }));
            tokio::pin!(reload_fut);
            tokio::pin!(open_fut);
            drive_replace_and_concurrent_open(&server, &tid, reload_fut, open_fut).await
        };

        reload_res.expect("reload should succeed");
        let snap: Snapshot =
            serde_json::from_value(open_res.expect("concurrent open during reload must not fail"))
                .unwrap();
        assert_eq!(snap.thread_id, tid);

        c2.disconnect();
        c1.close().await;
    }

    #[tokio::test]
    async fn concurrent_open_waits_for_switch_runtime_instead_of_writer_lock() {
        let Some((home, work)) = fake_home_child(
            "TC_LC_SWITCH_OPEN_HOME",
            "app_server::multi_client_tests::lifecycle_regressions::concurrent_open_waits_for_switch_runtime_instead_of_writer_lock",
        ) else {
            return;
        };
        let server = server_with_fakes(home.clone());
        let (tid, path) = create_fake_session(&home, &work);
        let mut c1 = TestClient::new(server.clone());
        let mut c2 = TestClient::new(server.clone());

        let _: Snapshot = c1.call_ok("session/open", json!({ "path": path })).await;

        let switch_params = json!({
            "thread_id": tid,
            "op": { "kind": "switch_runtime", "runtime": "fake-alt", "model": "fake-model" }
        });
        let (switch_res, open_res) = {
            let switch_fut = c1.call("session/submit", switch_params);
            let open_fut = c2.call("session/open", json!({ "path": path }));
            tokio::pin!(switch_fut);
            tokio::pin!(open_fut);
            drive_replace_and_concurrent_open(&server, &tid, switch_fut, open_fut).await
        };

        switch_res.expect("switch_runtime should succeed");
        let snap: Snapshot = serde_json::from_value(
            open_res.expect("concurrent open during switch_runtime must not fail"),
        )
        .unwrap();
        assert_eq!(snap.thread_id, tid);
        assert_eq!(snap.runtime.as_deref(), Some("fake-alt"));

        c2.disconnect();
        c1.close().await;
    }

    async fn finish_pair<T, U>(
        mut first_fut: std::pin::Pin<&mut impl std::future::Future<Output = T>>,
        mut first_done: Option<T>,
        mut second_fut: std::pin::Pin<&mut impl std::future::Future<Output = U>>,
        mut second_done: Option<U>,
    ) -> (T, U) {
        while first_done.is_none() || second_done.is_none() {
            if first_done.is_none()
                && let Poll::Ready(res) = poll_once(&mut first_fut).await
            {
                first_done = Some(res);
            }
            if second_done.is_none()
                && let Poll::Ready(res) = poll_once(&mut second_fut).await
            {
                second_done = Some(res);
            }
            tokio::task::yield_now().await;
        }
        (first_done.unwrap(), second_done.unwrap())
    }

    #[tokio::test]
    async fn concurrent_open_waits_for_closing_session_instead_of_writer_lock() {
        let Some((home, work)) = fake_home_child(
            "TC_LC_CLOSE_OPEN_HOME",
            "app_server::multi_client_tests::lifecycle_regressions::concurrent_open_waits_for_closing_session_instead_of_writer_lock",
        ) else {
            return;
        };
        let server = server_with_fakes(home.clone());
        let (tid, path) = create_fake_session(&home, &work);
        let mut c1 = TestClient::new(server.clone());
        let mut c2 = TestClient::new(server.clone());

        let _: Snapshot = c1.call_ok("session/open", json!({ "path": path })).await;

        let (close_res, open_res) = {
            let close_fut = c1.call("session/close", json!({ "thread_id": tid }));
            let open_fut = c2.call("session/open", json!({ "path": path }));
            tokio::pin!(close_fut);
            tokio::pin!(open_fut);

            let close_done = match poll_once(&mut close_fut).await {
                Poll::Ready(res) => Some(res),
                Poll::Pending => None,
            };
            assert!(
                !lock(&server.sessions).contains_key(&tid),
                "close should have removed session before awaiting shutdown"
            );
            let open_done = poll_blocking_until(&mut open_fut, || {
                lock(&server.opening).values().any(|w| !w.is_empty())
            });
            finish_pair(close_fut, close_done, open_fut, open_done).await
        };

        close_res.expect("close should succeed");
        let snap: Snapshot = serde_json::from_value(
            open_res.expect("concurrent open during close must wait and reopen cleanly"),
        )
        .unwrap();
        assert_eq!(snap.thread_id, tid);

        c2.disconnect();
        c1.close().await;
    }

    #[tokio::test]
    async fn snapshot_never_observes_unstarted_session() {
        let Some((home, work)) = fake_home_child(
            "TC_LC_SNAPSHOT_UNSTARTED_HOME",
            "app_server::multi_client_tests::lifecycle_regressions::snapshot_never_observes_unstarted_session",
        ) else {
            return;
        };
        let server = server_with_fakes(home.clone());
        let (tid, path) = create_fake_session(&home, &work);
        let mut c1 = TestClient::new(server.clone());
        let mut c2 = TestClient::new(server.clone());

        let opened = {
            let open_fut = c1.call("session/open", json!({ "path": path }));
            tokio::pin!(open_fut);
            loop {
                if let Poll::Ready(res) = poll_once(&mut open_fut).await {
                    break res;
                }
                if lock(&server.sessions).contains_key(&tid) {
                    let reply = c2
                        .call("session/snapshot", json!({ "thread_id": tid }))
                        .await;
                    if let Err(err) = &reply {
                        assert_ne!(
                            err["message"].as_str(),
                            Some("session has not started"),
                            "snapshot saw unstarted session: {err}"
                        );
                    }
                }
                tokio::task::yield_now().await;
            }
        };
        opened.expect("initial open should succeed");

        c2.disconnect();
        c1.close().await;
    }

    #[tokio::test]
    async fn snapshot_never_observes_half_switched_session_at_old_seq() {
        let Some((home, work)) = fake_home_child(
            "TC_LC_SNAPSHOT_SWITCH_HOME",
            "app_server::multi_client_tests::lifecycle_regressions::snapshot_never_observes_half_switched_session_at_old_seq",
        ) else {
            return;
        };
        let server = server_with_fakes(home.clone());
        let (tid, path) = create_fake_session(&home, &work);
        let mut c1 = TestClient::new(server.clone());
        let mut c2 = TestClient::new(server.clone());

        let _: Snapshot = c1.call_ok("session/open", json!({ "path": path })).await;
        let snap0: Snapshot = c2.call_ok("session/open", json!({ "path": path })).await;
        let switched = {
            let switch_fut = c1.call(
                "session/submit",
                json!({
                    "thread_id": tid,
                    "op": { "kind": "switch_runtime", "runtime": "fake-alt", "model": "fake-model" }
                }),
            );
            tokio::pin!(switch_fut);
            loop {
                if let Poll::Ready(res) = poll_once(&mut switch_fut).await {
                    break res;
                }
                if lock(&server.sessions).contains_key(&tid) {
                    let reply = c2
                        .call("session/snapshot", json!({ "thread_id": tid }))
                        .await;
                    match reply {
                        Ok(val) => {
                            let snap: Snapshot = serde_json::from_value(val).unwrap();
                            if snap.seq == snap0.seq {
                                assert_eq!(
                                    snap.events.len(),
                                    snap0.events.len(),
                                    "snapshot returned mutated epoch state at unchanged seq={}",
                                    snap.seq
                                );
                            }
                        }
                        Err(err) => {
                            assert_ne!(err["message"].as_str(), Some("session has not started"));
                        }
                    }
                }
                tokio::task::yield_now().await;
            }
        };
        switched.expect("switch_runtime should succeed");

        c2.disconnect();
        c1.close().await;
    }

    #[cfg(feature = "workspace")]
    #[tokio::test]
    async fn reload_preserves_existing_holder_against_concurrent_close() {
        let Some((home, work)) = fake_home_child(
            "TC_LC_RELOAD_HOLDER_HOME",
            "app_server::multi_client_tests::lifecycle_regressions::reload_preserves_existing_holder_against_concurrent_close",
        ) else {
            return;
        };
        let server = server_with_fakes(home.clone());
        let (tid, path) = create_fake_session(&home, &work);
        let mut c0 = TestClient::new(server.clone());
        let mut c1 = TestClient::new(server.clone());

        let _: Snapshot = c0.call_ok("session/open", json!({ "path": path })).await;
        let old_ptr = Arc::as_ptr(&server.live(&tid).unwrap()) as usize;

        let reload_id = c1.send_async("session/reload", json!({ "thread_id": tid }));
        let mut close_id = None;
        for _ in 0..512 {
            if close_id.is_none()
                && lock(&server.sessions)
                    .get(&tid)
                    .is_some_and(|cur| Arc::as_ptr(cur) as usize != old_ptr)
            {
                close_id = Some(c1.send_async("session/close", json!({ "thread_id": tid })));
                break;
            }
            tokio::task::yield_now().await;
        }
        let close_id =
            close_id.unwrap_or_else(|| c1.send_async("session/close", json!({ "thread_id": tid })));
        let reload_reply = c1
            .wait_matching("reload reply", |msg| {
                (msg.get("id") == Some(&json!(reload_id))).then(|| msg.clone())
            })
            .await;
        let _ = c1
            .wait_matching("close reply", |msg| {
                (msg.get("id") == Some(&json!(close_id))).then(|| msg.clone())
            })
            .await;
        assert!(
            reload_reply.get("error").is_none(),
            "reload should succeed while c0 holds session: {reload_reply}"
        );

        assert!(
            lock(&server.sessions).contains_key(&tid),
            "connected holder c0 lost session from server.sessions after c1 reload + close"
        );
        let snap: Snapshot = c0
            .call_ok("session/snapshot", json!({ "thread_id": tid }))
            .await;
        assert_eq!(snap.thread_id, tid);

        c1.disconnect();
        c0.close().await;
    }

    #[tokio::test]
    async fn failed_reopen_by_same_client_keeps_committed_holder() {
        let Some((home, work)) = fake_home_child(
            "TC_LC_REOPEN_ROLLBACK_HOME",
            "app_server::multi_client_tests::lifecycle_regressions::failed_reopen_by_same_client_keeps_committed_holder",
        ) else {
            return;
        };
        let server = server_with_fakes(home.clone());
        let (tid, path) = create_fake_session(&home, &work);
        let mut c0 = TestClient::new(server.clone());
        let (c1_id, c1_out, mut c1_rx) = server.add_client();

        let _: Snapshot = c0.call_ok("session/open", json!({ "path": path })).await;

        let bad_fut = server.dispatch(
            c1_id,
            c1_out.next_inbound_seq(),
            &c1_out,
            tiechui_protocol::rpc::Id::Number(1),
            "session/open",
            json!({ "path": path, "model": "fake/nonexistent-model" }),
        );
        tokio::pin!(bad_fut);
        assert!(
            matches!(poll_once(&mut bad_fut).await, Poll::Pending),
            "bad reopen must suspend in apply_reopen_overrides"
        );

        server
            .dispatch(
                c1_id,
                c1_out.next_inbound_seq(),
                &c1_out,
                tiechui_protocol::rpc::Id::Number(2),
                "session/open",
                json!({ "path": path }),
            )
            .await;
        bad_fut.await;

        let mut replies = Vec::new();
        while let Some(raw) = c1_rx.try_recv() {
            let msg: Value = serde_json::from_str(&raw).unwrap();
            if msg.get("id").is_some() {
                replies.push(msg);
            }
        }
        let good_msg = replies
            .iter()
            .find(|m| m.get("id") == Some(&json!(2)))
            .expect("good reopen reply");
        assert!(
            good_msg.get("error").is_none(),
            "good reopen should succeed: {good_msg}"
        );
        let bad_msg = replies
            .iter()
            .find(|m| m.get("id") == Some(&json!(1)))
            .expect("bad reopen reply");
        assert!(
            bad_msg
                .pointer("/error/message")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .contains("unknown fake model"),
            "unexpected bad reopen reply: {bad_msg}"
        );

        let _: Value = c0
            .call_ok("session/close", json!({ "thread_id": tid }))
            .await;

        let mut saw_closed = false;
        while let Some(raw) = c1_rx.try_recv() {
            let msg: Value = serde_json::from_str(&raw).unwrap();
            if msg.get("method") == Some(&json!("session/closed")) {
                saw_closed = true;
            }
        }
        assert!(
            lock(&server.sessions).contains_key(&tid),
            "c1's committed hold must keep session open after c0 closes"
        );
        assert!(
            !saw_closed,
            "c1 must not receive session/closed while still holding session"
        );

        server.remove_client(c1_id);
        c0.close().await;
    }
}

#[cfg(feature = "fake-runtime")]
mod runtime_start_races {
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use serde_json::{Value, json};
    use tiechui_module_api::async_trait;
    use tiechui_protocol::app::{SessionClosed, Snapshot};
    use tiechui_protocol::rpc::Id;
    use tiechui_protocol::{
        ApprovalDecision, InputContent, ModelInfo, RuntimeCapabilities, RuntimeOptions, ThreadId,
    };
    use tiechui_runtime::fake::FakeDriver;
    use tiechui_runtime::{
        Backend, BackendEvent, Driver, Launch, ModelCatalogue, Probe, Registry, StartParams,
        Started, Steered, TurnStart,
    };
    use tokio::sync::{Notify, mpsc};

    use super::fake_lifecycle_harness::{create_fake_session, fake_home_child, poll_once};
    use crate::app_server::client::ClientRx;
    use crate::app_server::tests::TestClient;
    use crate::app_server::{Server, lock};

    #[derive(Clone, Default)]
    pub(super) struct Gate {
        pub(super) arm_start: Arc<AtomicBool>,
        pub(super) start_entered: Arc<AtomicBool>,
        pub(super) start_entered_notify: Arc<Notify>,
        pub(super) start_release: Arc<Notify>,
        pub(super) start_dropped: Arc<AtomicBool>,
        #[cfg(unix)]
        pub(super) child_stdout: Arc<Mutex<Option<tokio::process::ChildStdout>>>,
        pub(super) arm_set_model: Arc<AtomicBool>,
        pub(super) set_model_filter: Arc<Mutex<Option<String>>>,
        pub(super) set_model_entered: Arc<AtomicBool>,
        pub(super) set_model_entered_notify: Arc<Notify>,
        pub(super) set_model_release: Arc<Notify>,
        pub(super) die: Arc<AtomicBool>,
        pub(super) start_error: Arc<Mutex<Option<String>>>,
        pub(super) shutdown_done: Arc<AtomicBool>,
        pub(super) shutdown_done_notify: Arc<Notify>,
    }

    async fn wait_flag(flag: &AtomicBool, notify: &Notify) {
        loop {
            let notified = notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if flag.load(Ordering::SeqCst) {
                return;
            }
            notified.await;
        }
    }

    impl Gate {
        pub(super) async fn wait_start_entered(&self) {
            wait_flag(&self.start_entered, &self.start_entered_notify).await;
        }

        pub(super) async fn wait_set_model_entered(&self) {
            wait_flag(&self.set_model_entered, &self.set_model_entered_notify).await;
        }

        pub(super) async fn wait_shutdown_done(&self) {
            wait_flag(&self.shutdown_done, &self.shutdown_done_notify).await;
        }
    }

    struct DropFlag {
        flag: Arc<AtomicBool>,
        #[cfg(unix)]
        _child: Option<tiechui_runtime::Process>,
    }

    impl Drop for DropFlag {
        fn drop(&mut self) {
            self.flag.store(true, Ordering::SeqCst);
        }
    }

    pub(super) struct GateReleaseOnDrop(pub(super) Gate);

    impl Drop for GateReleaseOnDrop {
        fn drop(&mut self) {
            self.0.start_release.notify_waiters();
            self.0.set_model_release.notify_waiters();
        }
    }

    struct GatedDriver {
        id: &'static str,
        gate: Gate,
        dying: bool,
    }

    struct GatedBackend {
        inner: Box<dyn Backend>,
        gate: Gate,
        dying: bool,
        notify_shutdown: bool,
    }

    #[async_trait]
    impl Driver for GatedDriver {
        fn id(&self) -> &'static str {
            self.id
        }

        fn label(&self) -> &'static str {
            self.id
        }

        fn capabilities(&self) -> RuntimeCapabilities {
            FakeDriver.capabilities()
        }

        fn gated_ops(&self) -> &'static [&'static str] {
            FakeDriver.gated_ops()
        }

        async fn probe(&self, launch: &Launch) -> Probe {
            FakeDriver.probe(launch).await
        }

        async fn list_models(&self, launch: &Launch) -> Result<ModelCatalogue, String> {
            let mut cat = FakeDriver.list_models(launch).await?;
            for model in &mut cat.models {
                model.provider = self.id.to_owned();
            }
            Ok(cat)
        }

        fn backend(&self, launch: &Launch) -> Result<Box<dyn Backend>, String> {
            Ok(Box::new(GatedBackend {
                inner: FakeDriver.backend(launch)?,
                gate: self.gate.clone(),
                dying: self.dying,
                notify_shutdown: false,
            }))
        }
    }

    #[async_trait]
    impl Backend for GatedBackend {
        async fn start(
            &mut self,
            params: StartParams,
        ) -> Result<(Started, mpsc::Receiver<BackendEvent>), String> {
            if self.gate.arm_start.load(Ordering::SeqCst) {
                #[cfg(unix)]
                let child = {
                    let mut proc = tiechui_runtime::Process::spawn(
                        Path::new("/bin/sleep"),
                        &["60"],
                        &params.cwd,
                        None,
                    )
                    .map_err(|e| e.to_string())?;
                    *lock(&self.gate.child_stdout) = proc.stdout.take();
                    Some(proc)
                };
                let _drop_guard = DropFlag {
                    flag: self.gate.start_dropped.clone(),
                    #[cfg(unix)]
                    _child: child,
                };
                let notified = self.gate.start_release.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                self.gate.start_entered.store(true, Ordering::SeqCst);
                self.gate.start_entered_notify.notify_waiters();
                notified.await;
            }
            if let Some(error) = lock(&self.gate.start_error).clone() {
                return Err(error);
            }
            let (started, rx) = self.inner.start(params).await?;
            if self.dying || self.gate.die.load(Ordering::SeqCst) {
                self.notify_shutdown = true;
                let (_tx, dead) = mpsc::channel(1);
                return Ok((started, dead));
            }
            Ok((started, rx))
        }

        async fn start_turn(&mut self, input: &[InputContent]) -> Result<TurnStart, String> {
            self.inner.start_turn(input).await
        }

        async fn steer(&mut self, input: &[InputContent]) -> Result<Steered, String> {
            self.inner.steer(input).await
        }

        async fn interrupt(&mut self) -> Result<(), String> {
            self.inner.interrupt().await
        }

        async fn answer_approval(
            &mut self,
            approval_id: &str,
            decision: ApprovalDecision,
        ) -> Result<(), String> {
            self.inner.answer_approval(approval_id, decision).await
        }

        async fn set_model(&mut self, model: &str) -> Result<ModelInfo, String> {
            let should_gate = self.gate.arm_set_model.load(Ordering::SeqCst)
                && self
                    .gate
                    .set_model_filter
                    .lock()
                    .unwrap()
                    .as_deref()
                    .is_none_or(|filter| model.contains(filter));
            if should_gate {
                let notified = self.gate.set_model_release.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                self.gate.set_model_entered.store(true, Ordering::SeqCst);
                self.gate.set_model_entered_notify.notify_waiters();
                notified.await;
            }
            self.inner.set_model(model).await
        }

        async fn set_runtime_options(
            &mut self,
            options: &RuntimeOptions,
        ) -> Result<RuntimeOptions, String> {
            self.inner.set_runtime_options(options).await
        }

        async fn shutdown(&mut self) {
            self.inner.shutdown().await;
            if self.notify_shutdown {
                self.gate.shutdown_done.store(true, Ordering::SeqCst);
                self.gate.shutdown_done_notify.notify_waiters();
            }
        }
    }

    pub(super) fn server_with_gated_fakes(home: PathBuf) -> (Arc<Server>, Gate, Gate) {
        let fake_gate = Gate::default();
        let dying_gate = Gate::default();
        let reg = Registry::new(
            vec![
                Arc::new(GatedDriver {
                    id: "fake",
                    gate: fake_gate.clone(),
                    dying: false,
                }),
                Arc::new(GatedDriver {
                    id: "dying",
                    gate: dying_gate.clone(),
                    dying: true,
                }),
            ],
            Launch::default(),
        )
        .unwrap();
        (
            Server::with_runtimes(home, Arc::new(reg)),
            fake_gate,
            dying_gate,
        )
    }

    pub(super) async fn wait_for_reply(
        rx: &mut ClientRx,
        target_id: i64,
        notices: &mut Vec<Value>,
    ) -> Value {
        loop {
            let raw = rx.recv().await.expect("client channel closed before reply");
            let msg: Value = serde_json::from_str(&raw).unwrap();
            if msg.get("id") == Some(&json!(target_id)) {
                return msg;
            }
            notices.push(msg);
        }
    }

    pub(super) fn closed_notices_for(notices: &[Value], thread: &ThreadId) -> Vec<SessionClosed> {
        notices
            .iter()
            .filter(|m| m.get("method") == Some(&json!("session/closed")))
            .filter_map(|m| serde_json::from_value::<SessionClosed>(m["params"].clone()).ok())
            .filter(|c| &c.thread_id == thread)
            .collect()
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn trash_symlink_moves_link_and_keeps_target() {
        let Some((home, work)) = fake_home_child(
            "TC_RACE_TRASH_SYMLINK",
            "app_server::multi_client_tests::runtime_start_races::trash_symlink_moves_link_and_keeps_target",
        ) else {
            return;
        };
        let (server, _fake_gate, _dying_gate) = server_with_gated_fakes(home.clone());
        let (_tid, path) = create_fake_session(&home, &work);
        let link = path.with_file_name("session-link.jsonl");
        std::os::unix::fs::symlink(&path, &link).unwrap();

        let mut client = TestClient::new(server);
        let res = client
            .call("session/trash", json!({ "path": link }))
            .await
            .expect("session/trash on symlink should succeed");
        let trashed = PathBuf::from(res["path"].as_str().expect("trashed path string"));

        assert!(
            path.is_file(),
            "trashing a symlink must keep the target file at {}",
            path.display()
        );
        assert!(
            std::fs::symlink_metadata(&link).is_err(),
            "trashing a symlink must remove the link at {}",
            link.display()
        );
        assert!(
            std::fs::symlink_metadata(&trashed)
                .expect("trashed link must exist")
                .file_type()
                .is_symlink(),
            "trashed entry {} must be the moved symlink",
            trashed.display()
        );

        client.close().await;
    }

    #[tokio::test]
    async fn shutdown_all_cancels_in_flight_runtime_start() {
        let Some((home, work)) = fake_home_child(
            "TC_RACE_SHUTDOWN_START",
            "app_server::multi_client_tests::runtime_start_races::shutdown_all_cancels_in_flight_runtime_start",
        ) else {
            return;
        };
        let (server, gate, _dying_gate) = server_with_gated_fakes(home.clone());
        let (_tid, path) = create_fake_session(&home, &work);
        let _cleanup = GateReleaseOnDrop(gate.clone());

        let (cid, out, mut rx) = server.add_client();
        gate.arm_start.store(true, Ordering::SeqCst);
        let open_task = {
            let server = server.clone();
            let out = out.clone();
            let seq = out.next_inbound_seq();
            tokio::spawn(async move {
                server
                    .dispatch(
                        cid,
                        seq,
                        &out,
                        Id::Number(1),
                        "session/open",
                        json!({ "path": path }),
                    )
                    .await;
            })
        };

        gate.wait_start_entered().await;
        tokio::time::timeout(Duration::from_secs(1), server.shutdown_all())
            .await
            .expect("shutdown_all must cancel in-flight runtime start promptly");

        assert!(
            gate.start_dropped.load(Ordering::SeqCst),
            "in-flight start future must be dropped on shutdown_all"
        );
        #[cfg(unix)]
        {
            use tokio::io::AsyncReadExt as _;
            let mut stdout = lock(&gate.child_stdout)
                .take()
                .expect("child process stdout captured");
            let mut buf = [0u8; 8];
            let n = tokio::time::timeout(Duration::from_secs(1), stdout.read(&mut buf))
                .await
                .expect("timed out waiting for killed child stdout EOF")
                .expect("read child stdout");
            assert_eq!(n, 0, "killed child stdout must reach EOF immediately");
        }
        assert!(
            lock(&server.opening).is_empty(),
            "opening reservation must be released on shutdown_all"
        );

        tokio::time::timeout(Duration::from_secs(1), open_task)
            .await
            .expect("open task must finish after shutdown_all")
            .unwrap();
        let mut notices = Vec::new();
        let reply = wait_for_reply(&mut rx, 1, &mut notices).await;
        assert!(
            reply.get("error").is_some(),
            "caller of cancelled open must receive an error reply, got {reply}"
        );
    }

    #[tokio::test]
    async fn close_ends_in_flight_reopen_from_same_client() {
        let Some((home, work)) = fake_home_child(
            "TC_RACE_CLOSE_REOPEN",
            "app_server::multi_client_tests::runtime_start_races::close_ends_in_flight_reopen_from_same_client",
        ) else {
            return;
        };
        let (server, gate, _dying_gate) = server_with_gated_fakes(home.clone());
        let (tid, path) = create_fake_session(&home, &work);
        let _cleanup = GateReleaseOnDrop(gate.clone());

        let (cid, out, mut rx) = server.add_client();
        let mut notices = Vec::new();

        server
            .dispatch(
                cid,
                out.next_inbound_seq(),
                &out,
                Id::Number(1),
                "session/open",
                json!({ "path": path }),
            )
            .await;
        let open1 = wait_for_reply(&mut rx, 1, &mut notices).await;
        assert!(open1.get("error").is_none(), "initial open failed: {open1}");

        gate.arm_set_model.store(true, Ordering::SeqCst);
        let reopen_seq = out.next_inbound_seq();
        let reopen_task = {
            let server = server.clone();
            let out = out.clone();
            let path = path.clone();
            tokio::spawn(async move {
                server
                    .dispatch(
                        cid,
                        reopen_seq,
                        &out,
                        Id::Number(2),
                        "session/open",
                        json!({ "path": path, "model": "fake/fake-small" }),
                    )
                    .await;
            })
        };

        gate.wait_set_model_entered().await;

        let close_seq = out.next_inbound_seq();
        let close_fut = server.dispatch(
            cid,
            close_seq,
            &out,
            Id::Number(3),
            "session/close",
            json!({ "thread_id": tid }),
        );
        tokio::pin!(close_fut);
        let close_pending = matches!(poll_once(&mut close_fut).await, std::task::Poll::Pending);
        let gone_after_close = !lock(&server.sessions).contains_key(&tid);

        gate.set_model_release.notify_waiters();
        if close_pending {
            close_fut.await;
        }
        reopen_task.await.unwrap();
        let mut replies = Vec::new();
        while replies.len() < 2 {
            let raw = rx.recv().await.expect("client channel closed before reply");
            let msg: Value = serde_json::from_str(&raw).unwrap();
            if msg.get("id").is_some() {
                replies.push(msg);
            } else {
                notices.push(msg);
            }
        }
        let close_reply = replies
            .iter()
            .find(|m| m.get("id") == Some(&json!(3)))
            .expect("session/close reply");
        assert!(
            close_reply.get("error").is_none(),
            "session/close failed: {close_reply}"
        );
        let reopen_reply = replies
            .iter()
            .find(|m| m.get("id") == Some(&json!(2)))
            .expect("reopen reply");

        let gone_after_reopen = !lock(&server.sessions).contains_key(&tid);
        server.remove_client(cid);
        tokio::task::yield_now().await;
        let gone_after_disconnect = !lock(&server.sessions).contains_key(&tid);

        assert!(
            gone_after_close,
            "session must be unregistered immediately when sole client closes during own reopen"
        );
        assert_eq!(
            reopen_reply
                .pointer("/error/message")
                .and_then(Value::as_str),
            Some("session ended"),
            "reopen sent before close must fail with 'session ended', got {reopen_reply}"
        );
        assert!(
            gone_after_reopen,
            "session must remain unregistered after ended reopen settles"
        );
        assert!(
            gone_after_disconnect,
            "closed session must remain unregistered after client disconnect"
        );

        server.shutdown_all().await;
    }

    #[tokio::test]
    async fn switch_to_dying_runtime_notifies_other_holder_once() {
        let Some((home, work)) = fake_home_child(
            "TC_RACE_SWITCH_DYING",
            "app_server::multi_client_tests::runtime_start_races::switch_to_dying_runtime_notifies_other_holder_once",
        ) else {
            return;
        };
        let (server, _fake_gate, dying_gate) = server_with_gated_fakes(home.clone());
        let (tid, path) = create_fake_session(&home, &work);

        let (other_id, other_out, mut other_rx) = server.add_client();
        let mut other_notices = Vec::new();
        server
            .dispatch(
                other_id,
                other_out.next_inbound_seq(),
                &other_out,
                Id::Number(1),
                "session/open",
                json!({ "path": path }),
            )
            .await;
        let open_other = wait_for_reply(&mut other_rx, 1, &mut other_notices).await;
        assert!(open_other.get("error").is_none(), "{open_other}");
        other_notices.clear();

        let mut client = TestClient::new(server.clone());
        let _: Snapshot = client
            .call_ok("session/open", json!({ "path": path }))
            .await;

        let switch_err = client
            .call(
                "session/submit",
                json!({
                    "thread_id": tid,
                    "op": { "kind": "switch_runtime", "runtime": "dying", "model": "fake-model" }
                }),
            )
            .await
            .expect_err("switch to dying runtime must fail");
        assert_eq!(
            switch_err["message"].as_str(),
            Some("session ended"),
            "unexpected switch error: {switch_err}"
        );

        tokio::time::timeout(Duration::from_secs(1), dying_gate.wait_shutdown_done())
            .await
            .expect("dying backend must shut down");

        server
            .dispatch(
                other_id,
                other_out.next_inbound_seq(),
                &other_out,
                Id::Number(2),
                "daemon/status",
                json!({}),
            )
            .await;
        let _ = wait_for_reply(&mut other_rx, 2, &mut other_notices).await;

        assert!(
            !lock(&server.sessions).contains_key(&tid),
            "session must not remain registered after dying switch"
        );
        let closed = closed_notices_for(&other_notices, &tid);
        assert_eq!(
            closed.len(),
            1,
            "other holder must receive exactly one session/closed, got {closed:?}"
        );
        assert!(
            closed[0]
                .error
                .as_deref()
                .is_some_and(|m| m.contains("dying exited")),
            "session/closed must carry pump error, got {:?}",
            closed[0]
        );

        server.remove_client(other_id);
        client.close().await;
    }

    #[tokio::test]
    async fn reload_to_dying_runtime_notifies_other_holder_once() {
        let Some((home, work)) = fake_home_child(
            "TC_RACE_RELOAD_DYING",
            "app_server::multi_client_tests::runtime_start_races::reload_to_dying_runtime_notifies_other_holder_once",
        ) else {
            return;
        };
        let (server, fake_gate, _dying_gate) = server_with_gated_fakes(home.clone());
        let (tid, path) = create_fake_session(&home, &work);

        let (other_id, other_out, mut other_rx) = server.add_client();
        let mut other_notices = Vec::new();
        server
            .dispatch(
                other_id,
                other_out.next_inbound_seq(),
                &other_out,
                Id::Number(1),
                "session/open",
                json!({ "path": path }),
            )
            .await;
        let open_other = wait_for_reply(&mut other_rx, 1, &mut other_notices).await;
        assert!(open_other.get("error").is_none(), "{open_other}");
        other_notices.clear();

        let mut client = TestClient::new(server.clone());
        let _: Snapshot = client
            .call_ok("session/open", json!({ "path": path }))
            .await;

        fake_gate.die.store(true, Ordering::SeqCst);
        let reload_err = client
            .call("session/reload", json!({ "thread_id": tid }))
            .await
            .expect_err("reload to dying runtime must fail");
        assert_eq!(
            reload_err["message"].as_str(),
            Some("session ended"),
            "unexpected reload error: {reload_err}"
        );

        tokio::time::timeout(Duration::from_secs(1), fake_gate.wait_shutdown_done())
            .await
            .expect("dying fake backend must shut down");

        server
            .dispatch(
                other_id,
                other_out.next_inbound_seq(),
                &other_out,
                Id::Number(2),
                "daemon/status",
                json!({}),
            )
            .await;
        let _ = wait_for_reply(&mut other_rx, 2, &mut other_notices).await;

        assert!(
            !lock(&server.sessions).contains_key(&tid),
            "session must not remain registered after dying reload"
        );
        let closed = closed_notices_for(&other_notices, &tid);
        assert_eq!(
            closed.len(),
            1,
            "other holder must receive exactly one session/closed, got {closed:?}"
        );
        assert!(
            closed[0]
                .error
                .as_deref()
                .is_some_and(|m| m.contains("fake exited")),
            "session/closed must carry pump error, got {:?}",
            closed[0]
        );

        server.remove_client(other_id);
        client.close().await;
    }
}

#[cfg(feature = "fake-runtime")]
mod open_close_races {
    use std::sync::atomic::Ordering;
    use std::time::Duration;

    use serde_json::{Value, json};
    use tiechui_protocol::app::Snapshot;
    use tiechui_protocol::rpc::Id;

    use super::fake_lifecycle_harness::{create_fake_session, fake_home_child, poll_once};
    use super::runtime_start_races::{
        GateReleaseOnDrop, closed_notices_for, server_with_gated_fakes, wait_for_reply,
    };
    use crate::app_server::lock;
    use crate::app_server::tests::TestClient;

    #[tokio::test]
    async fn open_after_close_succeeds_while_earlier_reopen_ends() {
        let Some((home, work)) = fake_home_child(
            "TC_RACE_OPEN_AFTER_CLOSE",
            "app_server::multi_client_tests::open_close_races::open_after_close_succeeds_while_earlier_reopen_ends",
        ) else {
            return;
        };
        let (server, gate, _dying_gate) = server_with_gated_fakes(home.clone());
        let (tid, path) = create_fake_session(&home, &work);
        let _cleanup = GateReleaseOnDrop(gate.clone());

        let (cid, out, mut rx) = server.add_client();
        let mut notices = Vec::new();

        server
            .dispatch(
                cid,
                out.next_inbound_seq(),
                &out,
                Id::Number(1),
                "session/open",
                json!({ "path": path }),
            )
            .await;
        assert!(
            wait_for_reply(&mut rx, 1, &mut notices)
                .await
                .get("error")
                .is_none()
        );

        gate.arm_set_model.store(true, Ordering::SeqCst);
        let reopen_seq = out.next_inbound_seq();
        let reopen_task = {
            let server = server.clone();
            let out = out.clone();
            let path = path.clone();
            tokio::spawn(async move {
                server
                    .dispatch(
                        cid,
                        reopen_seq,
                        &out,
                        Id::Number(2),
                        "session/open",
                        json!({ "path": path, "model": "fake/fake-small" }),
                    )
                    .await;
            })
        };
        gate.wait_set_model_entered().await;

        let close_seq = out.next_inbound_seq();
        let close_fut = server.dispatch(
            cid,
            close_seq,
            &out,
            Id::Number(3),
            "session/close",
            json!({ "thread_id": tid }),
        );
        tokio::pin!(close_fut);
        let close_pending = matches!(poll_once(&mut close_fut).await, std::task::Poll::Pending);

        gate.arm_set_model.store(false, Ordering::SeqCst);
        let new_open_seq = out.next_inbound_seq();
        let new_open_task = {
            let server = server.clone();
            let out = out.clone();
            let path = path.clone();
            tokio::spawn(async move {
                server
                    .dispatch(
                        cid,
                        new_open_seq,
                        &out,
                        Id::Number(4),
                        "session/open",
                        json!({ "path": path }),
                    )
                    .await;
            })
        };

        gate.set_model_release.notify_waiters();
        if close_pending {
            close_fut.await;
        }
        reopen_task.await.unwrap();
        new_open_task.await.unwrap();

        let mut replies = Vec::new();
        while replies.len() < 3 {
            let raw = rx.recv().await.expect("client reply");
            let msg: Value = serde_json::from_str(&raw).unwrap();
            if msg.get("id").is_some() {
                replies.push(msg);
            }
        }
        let r2 = replies.iter().find(|m| m["id"] == json!(2)).unwrap();
        let r3 = replies.iter().find(|m| m["id"] == json!(3)).unwrap();
        let r4 = replies.iter().find(|m| m["id"] == json!(4)).unwrap();

        assert_eq!(
            r2.pointer("/error/message").and_then(Value::as_str),
            Some("session ended")
        );
        assert!(r3.get("error").is_none(), "close failed: {r3}");
        assert!(
            r4.get("error").is_none(),
            "open sent after close must succeed: {r4}"
        );
        assert!(lock(&server.sessions).contains_key(&tid));

        server.remove_client(cid);
        server.shutdown_all().await;
    }

    #[tokio::test]
    async fn peer_pending_open_keeps_session_alive_and_disconnect_ends_it() {
        let Some((home, work)) = fake_home_child(
            "TC_RACE_PEER_PENDING_DISC",
            "app_server::multi_client_tests::open_close_races::peer_pending_open_keeps_session_alive_and_disconnect_ends_it",
        ) else {
            return;
        };
        let (server, gate, _dying_gate) = server_with_gated_fakes(home.clone());
        let (tid, path) = create_fake_session(&home, &work);
        let _cleanup = GateReleaseOnDrop(gate.clone());

        let mut c1 = TestClient::new(server.clone());
        let _: Snapshot = c1.call_ok("session/open", json!({ "path": path })).await;

        let (c2_id, c2_out, mut c2_rx) = server.add_client();
        gate.arm_set_model.store(true, Ordering::SeqCst);
        let c2_seq = c2_out.next_inbound_seq();
        let c2_open = {
            let server = server.clone();
            let out = c2_out.clone();
            let path = path.clone();
            tokio::spawn(async move {
                server
                    .dispatch(
                        c2_id,
                        c2_seq,
                        &out,
                        Id::Number(1),
                        "session/open",
                        json!({ "path": path, "model": "fake/fake-small" }),
                    )
                    .await;
            })
        };
        gate.wait_set_model_entered().await;

        let _: Value = c1
            .call_ok("session/close", json!({ "thread_id": tid }))
            .await;
        assert!(
            lock(&server.sessions).contains_key(&tid),
            "pending open of another client must keep the session alive"
        );

        server.remove_client(c2_id);
        assert!(
            !lock(&server.sessions).contains_key(&tid),
            "disconnecting the sole remaining pending opener must unregister the close_pending session"
        );
        gate.set_model_release.notify_waiters();
        c2_open.await.unwrap();
        let mut notices = Vec::new();
        let reply = wait_for_reply(&mut c2_rx, 1, &mut notices).await;
        assert!(
            matches!(
                reply.pointer("/error/message").and_then(Value::as_str),
                Some("session ended" | "client disconnected")
            ),
            "unexpected reply after peer disconnect: {reply}"
        );
        server.drain_opening_reservations().await;
        assert!(
            !lock(&server.sessions).contains_key(&tid),
            "session must stay closed once disconnected peer's pending open ends"
        );

        c1.close().await;
    }

    #[tokio::test]
    async fn reload_or_close_notifies_once_and_skips_when_live_exists() {
        let Some((home, work)) = fake_home_child(
            "TC_RACE_RELOAD_OR_CLOSE_ONCE",
            "app_server::multi_client_tests::open_close_races::reload_or_close_notifies_once_and_skips_when_live_exists",
        ) else {
            return;
        };
        let (server, fake_gate, _dying_gate) = server_with_gated_fakes(home.clone());
        let (tid, path) = create_fake_session(&home, &work);

        let (other_id, other_out, mut other_rx) = server.add_client();
        let mut notices = Vec::new();
        server
            .dispatch(
                other_id,
                other_out.next_inbound_seq(),
                &other_out,
                Id::Number(1),
                "session/open",
                json!({ "path": path }),
            )
            .await;
        assert!(
            wait_for_reply(&mut other_rx, 1, &mut notices)
                .await
                .get("error")
                .is_none()
        );
        notices.clear();

        server.notify_session_closed_if_absent(tid.clone(), Some("should be suppressed".into()));
        server
            .dispatch(
                other_id,
                other_out.next_inbound_seq(),
                &other_out,
                Id::Number(2),
                "daemon/status",
                json!({}),
            )
            .await;
        let _ = wait_for_reply(&mut other_rx, 2, &mut notices).await;
        assert!(
            closed_notices_for(&notices, &tid).is_empty(),
            "must not emit session/closed while a live session with the same id is registered"
        );

        fake_gate.die.store(true, Ordering::SeqCst);
        server.reload_or_close(tid.clone()).await;
        tokio::time::timeout(Duration::from_secs(1), fake_gate.wait_shutdown_done())
            .await
            .expect("dying fake backend must shut down");

        server
            .dispatch(
                other_id,
                other_out.next_inbound_seq(),
                &other_out,
                Id::Number(3),
                "daemon/status",
                json!({}),
            )
            .await;
        let _ = wait_for_reply(&mut other_rx, 3, &mut notices).await;
        let closed = closed_notices_for(&notices, &tid);
        assert_eq!(
            closed.len(),
            1,
            "reload_or_close must emit exactly one session/closed, got {closed:?}"
        );
        assert!(
            closed[0]
                .error
                .as_deref()
                .is_some_and(|m| m.contains("fake exited")),
            "expected pump error in session/closed, got {:?}",
            closed[0]
        );

        server.remove_client(other_id);
        server.shutdown_all().await;
    }

    #[tokio::test]
    async fn close_during_disconnected_reload_ends_session() {
        let Some((home, work)) = fake_home_child(
            "TC_RACE_CLOSE_DURING_RELOAD",
            "app_server::multi_client_tests::open_close_races::close_during_disconnected_reload_ends_session",
        ) else {
            return;
        };
        let (server, gate, _dying_gate) = server_with_gated_fakes(home.clone());
        let (tid, path) = create_fake_session(&home, &work);
        let _cleanup = GateReleaseOnDrop(gate.clone());

        let mut c0 = TestClient::new(server.clone());
        let _: Snapshot = c0.call_ok("session/open", json!({ "path": path })).await;

        let (c1_id, c1_out, mut c1_rx) = server.add_client();
        let mut c2 = TestClient::new(server.clone());

        gate.arm_start.store(true, Ordering::SeqCst);
        let reload_seq = c1_out.next_inbound_seq();
        let reload_task = {
            let server = server.clone();
            let out = c1_out.clone();
            let tid = tid.clone();
            tokio::spawn(async move {
                server
                    .dispatch(
                        c1_id,
                        reload_seq,
                        &out,
                        Id::Number(1),
                        "session/reload",
                        json!({ "thread_id": tid }),
                    )
                    .await;
            })
        };
        gate.wait_start_entered().await;

        let _: Value = c2
            .call_ok("session/close", json!({ "thread_id": tid }))
            .await;
        server.remove_client(c1_id);
        c0.disconnect();

        gate.arm_start.store(false, Ordering::SeqCst);
        gate.start_release.notify_waiters();
        reload_task.await.unwrap();
        let mut notices = Vec::new();
        let reload_reply = wait_for_reply(&mut c1_rx, 1, &mut notices).await;
        assert!(
            reload_reply.get("error").is_some(),
            "reload from disconnected client after close must fail, got {reload_reply}"
        );
        server.drain_opening_reservations().await;
        assert!(
            !lock(&server.sessions).contains_key(&tid),
            "closed session must not stay registered after disconnected reload"
        );

        c2.close().await;
    }

    #[tokio::test]
    async fn switch_runtime_by_non_holder_does_not_keep_session_open_after_holder_closes() {
        let Some((home, work)) = fake_home_child(
            "TC_RACE_NON_HOLDER_SWITCH",
            "app_server::multi_client_tests::open_close_races::switch_runtime_by_non_holder_does_not_keep_session_open_after_holder_closes",
        ) else {
            return;
        };
        let server = super::fake_lifecycle_harness::server_with_fakes(home.clone());
        let (tid, path) = create_fake_session(&home, &work);

        let mut holder = TestClient::new(server.clone());
        let mut bystander = TestClient::new(server.clone());
        let _: Snapshot = holder
            .call_ok("session/open", json!({ "path": path }))
            .await;

        let _: Value = bystander
            .call_ok(
                "session/submit",
                json!({
                    "thread_id": tid,
                    "op": { "kind": "switch_runtime", "runtime": "fake-alt", "model": "fake-model" }
                }),
            )
            .await;
        let _: Value = holder
            .call_ok("session/close", json!({ "thread_id": tid }))
            .await;
        assert!(
            !lock(&server.sessions).contains_key(&tid),
            "session must close when its sole opener closes even after another client switched runtime"
        );

        bystander.disconnect();
        holder.close().await;
    }

    #[tokio::test]
    async fn two_concurrent_failed_opens_do_not_leak_session() {
        let Some((home, work)) = fake_home_child(
            "TC_RACE_TWO_FAILED_OPENS",
            "app_server::multi_client_tests::open_close_races::two_concurrent_failed_opens_do_not_leak_session",
        ) else {
            return;
        };
        let (server, gate, _dying_gate) = server_with_gated_fakes(home.clone());
        let (tid, path) = create_fake_session(&home, &work);
        let _cleanup = GateReleaseOnDrop(gate.clone());

        let mut c1 = TestClient::new(server.clone());
        let mut c2 = TestClient::new(server.clone());

        gate.arm_start.store(true, Ordering::SeqCst);
        let p1 = path.clone();
        let open1 = tokio::spawn(async move {
            let res = c1
                .call(
                    "session/open",
                    json!({ "path": p1, "model": "fake/nonexistent-1" }),
                )
                .await;
            (c1, res)
        });
        gate.wait_start_entered().await;

        let p2 = path.clone();
        let open2 = tokio::spawn(async move {
            let res = c2
                .call(
                    "session/open",
                    json!({ "path": p2, "model": "fake/nonexistent-wait" }),
                )
                .await;
            (c2, res)
        });
        while lock(&server.opening).values().all(Vec::is_empty) {
            tokio::task::yield_now().await;
        }

        *lock(&gate.set_model_filter) = Some("nonexistent-wait".into());
        gate.arm_set_model.store(true, Ordering::SeqCst);
        gate.arm_start.store(false, Ordering::SeqCst);
        gate.start_release.notify_waiters();
        let (c1, r1) = open1.await.unwrap();
        gate.wait_set_model_entered().await;
        gate.set_model_release.notify_waiters();
        let (c2, r2) = open2.await.unwrap();
        assert!(r1.is_err(), "first bad-model open must fail: {r1:?}");
        assert!(r2.is_err(), "second bad-model open must fail: {r2:?}");
        assert!(
            !lock(&server.sessions).contains_key(&tid),
            "session must not remain registered when all concurrent initial opens fail"
        );

        c2.disconnect();
        c1.close().await;
    }
}

#[cfg(feature = "fake-runtime")]
mod replace_and_shutdown_races {
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::atomic::Ordering;
    use std::time::Duration;

    use serde_json::json;
    use tiechui_protocol::app::Snapshot;

    use super::fake_lifecycle_harness::{create_fake_session, fake_home_child};
    use super::runtime_start_races::{Gate, GateReleaseOnDrop, server_with_gated_fakes};
    use crate::app_server::tests::TestClient;
    use crate::app_server::{Server, lock};

    #[cfg(feature = "workspace")]
    struct MemberTurn {
        home: PathBuf,
        server: Arc<Server>,
        gate: Gate,
        client: TestClient,
        group: tiechui_protocol::app::BotGroupRecord,
        bot_id: String,
    }

    #[cfg(feature = "workspace")]
    impl MemberTurn {
        async fn new(home: PathBuf) -> Self {
            use tiechui_protocol::app::BotRecord;
            let (server, gate, _dying_gate) = server_with_gated_fakes(home.clone());
            let mut client = TestClient::new(server.clone());
            let bot: BotRecord = client
                .call_ok(
                    "bots/create",
                    json!({ "name": "开发", "runtime": "fake", "permission_mode": "rules" }),
                )
                .await;
            let peer: BotRecord = client
                .call_ok("bots/create", json!({ "name": "测试", "runtime": "fake" }))
                .await;
            let group = client
                .call_ok(
                    "bots/groups/create",
                    json!({ "name": "评审", "resident_seat_ids": [bot.id, peer.id] }),
                )
                .await;
            Self {
                home,
                server,
                gate,
                client,
                group,
                bot_id: bot.id,
            }
        }

        fn member(&self) -> tiechui_protocol::app::BotGroupMember {
            let mut members = self.group.members.iter();
            members.find(|m| m.seat_id == self.bot_id).unwrap().clone()
        }

        async fn change_permission_mode(&mut self) {
            let _: tiechui_protocol::app::BotRecord = self
                .client
                .call_ok(
                    "bots/update",
                    json!({ "bot_id": self.bot_id, "permission_mode": "yolo" }),
                )
                .await;
        }

        async fn send(&mut self) {
            let _: tiechui_protocol::app::BotGroupSendResult = self
                .client
                .call_ok(
                    "bots/groups/send",
                    json!({ "group_id": self.group.id, "content": [{ "kind": "text", "text": "@开发 干活" }] }),
                )
                .await;
        }

        async fn turn(
            client: &mut TestClient,
            group_id: &str,
        ) -> tiechui_protocol::app::BotGroupTurn {
            let read: tiechui_protocol::app::BotGroupReadResult = client
                .call_ok("bots/groups/read", json!({ "group_id": group_id }))
                .await;
            read.messages[0].turns[0].clone()
        }

        async fn pending_approval(
            &self,
            session_id: &tiechui_protocol::ThreadId,
        ) -> tiechui_protocol::ApprovalId {
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    if let Ok(live) = self.server.live(session_id) {
                        let events = lock(&live.projection).snapshot();
                        let folded = crate::app_server::bot_sessions::fold_snapshot_events(&events);
                        if let Some((id, _)) = folded.pending_approvals.last() {
                            return id.clone();
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("the member must ask for approval")
        }

        /// Shuts down while a retention sweep still keeps the group engine running, then reopens.
        async fn restart_after_the_worker_ends(self) -> TestClient {
            let session_id = self.member().session_id;
            let server = self.server;
            let sweeping = server.retention_lock.lock().await;
            server.spawn_retention_sweep();
            let worker_ended = async {
                while server.bot_groups.has_inflight(&session_id) {
                    tokio::task::yield_now().await;
                }
                drop(sweeping);
            };
            tokio::join!(self.client.close(), worker_ended);
            TestClient::new(Server::new(self.home))
        }

        async fn settled_turn(&mut self) -> tiechui_protocol::app::BotGroupTurn {
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    let turn = Self::turn(&mut self.client, &self.group.id).await;
                    if turn.completed_at.is_some() {
                        return turn;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("the group turn must settle")
        }
    }

    #[cfg(feature = "workspace")]
    #[tokio::test]
    async fn shutdown_keeps_a_turn_queued_while_its_runtime_starts() {
        let Some((home, _work)) = fake_home_child(
            "TC_RACE_SHUTDOWN_QUEUED",
            "app_server::multi_client_tests::replace_and_shutdown_races::shutdown_keeps_a_turn_queued_while_its_runtime_starts",
        ) else {
            return;
        };
        let mut world = MemberTurn::new(home).await;
        let _cleanup = GateReleaseOnDrop(world.gate.clone());
        world.gate.arm_start.store(true, Ordering::SeqCst);
        world.send().await;
        world.gate.wait_start_entered().await;

        let group_id = world.group.id.clone();
        let mut reopened = world.restart_after_the_worker_ends().await;
        let turn = MemberTurn::turn(&mut reopened, &group_id).await;
        assert_eq!(
            turn.status,
            tiechui_protocol::app::BotGroupTurnStatus::Queued
        );
        reopened.close().await;
    }

    #[cfg(feature = "workspace")]
    #[tokio::test]
    async fn shutdown_during_a_deferred_fork_records_no_failure() {
        use tiechui_protocol::app::{
            BotGroupOpenSeatKind, BotGroupOpenSeatParams, BotGroupReadResult, BotGroupTurnStatus,
        };
        let Some((home, _work)) = fake_home_child(
            "TC_RACE_SHUTDOWN_FORK",
            "app_server::multi_client_tests::replace_and_shutdown_races::shutdown_during_a_deferred_fork_records_no_failure",
        ) else {
            return;
        };
        std::fs::write(
            std::env::var_os(tiechui_runtime::fake::SCRIPT_ENV).unwrap(),
            json!({ "turns": [{ "steps": [
                { "op": "approval", "tool": "bash", "values": ["touch x"] },
                { "op": "text", "text": "好" }
            ] }] })
            .to_string(),
        )
        .unwrap();
        let mut world = MemberTurn::new(home).await;
        let _cleanup = GateReleaseOnDrop(world.gate.clone());
        let member = world.member();
        world.send().await;
        let approval_id = world.pending_approval(&member.session_id).await;
        crate::app_server::bot_groups::open_seat(
            &world.server,
            BotGroupOpenSeatParams {
                group_id: world.group.id.clone(),
                thread_id: None,
                kind: BotGroupOpenSeatKind::Fork {
                    from_seat_id: world.bot_id.clone(),
                    brief: "核查".into(),
                },
            },
            Some(&member.session_id),
        )
        .await
        .unwrap();
        world.gate.arm_start.store(true, Ordering::SeqCst);
        world
            .client
            .call(
                "session/submit",
                json!({
                    "thread_id": member.session_id,
                    "op": { "kind": "approval_response", "approval_id": approval_id, "decision": { "kind": "allow_once" } }
                }),
            )
            .await
            .unwrap();
        world.gate.wait_start_entered().await;

        let group_id = world.group.id.clone();
        let mut reopened = world.restart_after_the_worker_ends().await;
        let read: BotGroupReadResult = reopened
            .call_ok("bots/groups/read", json!({ "group_id": group_id }))
            .await;
        assert_eq!(read.messages.len(), 1, "{:?}", read.messages);
        assert_ne!(
            read.messages[0].turns[0].status,
            BotGroupTurnStatus::Completed
        );
        reopened.close().await;
    }

    #[cfg(feature = "workspace")]
    async fn close_while_the_group_reloads_its_member(home: PathBuf, closed_by_stranger: bool) {
        std::fs::write(
            std::env::var_os(tiechui_runtime::fake::SCRIPT_ENV).unwrap(),
            json!({ "turns": [{ "steps": [{ "op": "text", "text": "好" }] }] }).to_string(),
        )
        .unwrap();
        let mut world = MemberTurn::new(home).await;
        let _cleanup = GateReleaseOnDrop(world.gate.clone());
        let member = world.member();
        let mut viewer = TestClient::new(world.server.clone());
        let _: Snapshot = viewer
            .call_ok("session/open", json!({ "path": member.session_path }))
            .await;
        world.change_permission_mode().await;
        world.gate.arm_start.store(true, Ordering::SeqCst);
        world.send().await;
        world.gate.wait_start_entered().await;

        let mut closer = if closed_by_stranger {
            viewer.disconnect();
            TestClient::new(world.server.clone())
        } else {
            viewer
        };
        closer
            .call("session/close", json!({ "thread_id": member.session_id }))
            .await
            .unwrap();
        world.gate.arm_start.store(false, Ordering::SeqCst);
        world.gate.start_release.notify_waiters();

        let turn = world.settled_turn().await;
        assert_eq!(
            (turn.status, turn.error),
            (tiechui_protocol::app::BotGroupTurnStatus::Completed, None)
        );
        closer.close().await;
    }

    #[cfg(feature = "workspace")]
    #[tokio::test]
    async fn viewer_close_during_a_group_reload_leaves_the_turn_running() {
        let Some((home, _work)) = fake_home_child(
            "TC_RACE_VIEWER_CLOSE",
            "app_server::multi_client_tests::replace_and_shutdown_races::viewer_close_during_a_group_reload_leaves_the_turn_running",
        ) else {
            return;
        };
        close_while_the_group_reloads_its_member(home, false).await;
    }

    #[cfg(feature = "workspace")]
    #[tokio::test]
    async fn stranger_close_during_a_group_reload_leaves_the_turn_running() {
        let Some((home, _work)) = fake_home_child(
            "TC_RACE_STRANGER_CLOSE",
            "app_server::multi_client_tests::replace_and_shutdown_races::stranger_close_during_a_group_reload_leaves_the_turn_running",
        ) else {
            return;
        };
        close_while_the_group_reloads_its_member(home, true).await;
    }

    #[cfg(feature = "workspace")]
    #[tokio::test]
    async fn failed_group_reload_tells_the_viewer_that_the_session_closed() {
        let Some((home, _work)) = fake_home_child(
            "TC_RACE_GROUP_RELOAD_FAILS",
            "app_server::multi_client_tests::replace_and_shutdown_races::failed_group_reload_tells_the_viewer_that_the_session_closed",
        ) else {
            return;
        };
        let mut world = MemberTurn::new(home).await;
        let member = world.member();
        let mut viewer = TestClient::new(world.server.clone());
        let _: Snapshot = viewer
            .call_ok("session/open", json!({ "path": member.session_path }))
            .await;
        world.change_permission_mode().await;
        *lock(&world.gate.start_error) = Some("start refused".into());
        world.send().await;

        let turn = world.settled_turn().await;
        assert_eq!(turn.error.as_deref(), Some("start refused"));
        assert!(world.server.live(&member.session_id).is_err());
        assert_eq!(
            closed_errors(&mut viewer, &member.session_id).await,
            [Some("start refused".to_owned())]
        );
        viewer.close().await;
        world.client.close().await;
    }

    #[tokio::test]
    async fn failed_switch_and_restore_tell_every_holder_the_switch_error() {
        let Some((home, work)) = fake_home_child(
            "TC_RACE_SWITCH_RESTORE_FAIL",
            "app_server::multi_client_tests::replace_and_shutdown_races::failed_switch_and_restore_tell_every_holder_the_switch_error",
        ) else {
            return;
        };
        let (server, gate, other_gate) = server_with_gated_fakes(home.clone());
        let (tid, path) = create_fake_session(&home, &work);
        let mut switcher = TestClient::new(server.clone());
        let mut viewer = TestClient::new(server.clone());
        for client in [&mut switcher, &mut viewer] {
            let _: Snapshot = client
                .call_ok("session/open", json!({ "path": path }))
                .await;
        }
        *lock(&other_gate.start_error) = Some("switch refused".into());
        *lock(&gate.start_error) = Some("restore refused".into());

        switcher
            .call(
                "session/submit",
                json!({
                    "thread_id": tid,
                    "op": { "kind": "switch_runtime", "runtime": "dying", "model": "fake-model" }
                }),
            )
            .await
            .expect_err("the switch must fail");

        assert!(server.live(&tid).is_err());
        for mut client in [switcher, viewer] {
            assert_eq!(
                closed_errors(&mut client, &tid).await,
                [Some("switch refused".to_owned())]
            );
            client.close().await;
        }
    }

    async fn closed_errors(
        client: &mut TestClient,
        thread: &tiechui_protocol::ThreadId,
    ) -> Vec<Option<String>> {
        client.call("daemon/status", json!({})).await.unwrap();
        client.take_closed_errors(thread)
    }

    #[tokio::test]
    async fn first_open_of_a_dying_runtime_reports_why_it_closed() {
        let Some((home, work)) = fake_home_child(
            "TC_RACE_FIRST_OPEN_DIES",
            "app_server::multi_client_tests::replace_and_shutdown_races::first_open_of_a_dying_runtime_reports_why_it_closed",
        ) else {
            return;
        };
        let (server, gate, _dying_gate) = server_with_gated_fakes(home.clone());
        let (tid, path) = create_fake_session(&home, &work);
        gate.die.store(true, Ordering::SeqCst);

        let mut client = TestClient::new(server);
        let error = client
            .call("session/open", json!({ "path": path }))
            .await
            .expect_err("opening a dying runtime must fail");

        assert_eq!(error["message"], "session ended");
        assert_eq!(
            closed_errors(&mut client, &tid).await,
            [Some("fake exited".to_owned())]
        );
        client.close().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn trash_of_a_symlink_leaves_the_open_target_alone() {
        let Some((home, work)) = fake_home_child(
            "TC_RACE_TRASH_OPEN_TARGET",
            "app_server::multi_client_tests::replace_and_shutdown_races::trash_of_a_symlink_leaves_the_open_target_alone",
        ) else {
            return;
        };
        let (server, _gate, _dying_gate) = server_with_gated_fakes(home.clone());
        let (tid, path) = create_fake_session(&home, &work);
        let link = path.with_file_name("session-link.jsonl");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        let mut client = TestClient::new(server.clone());
        let _: Snapshot = client
            .call_ok("session/open", json!({ "path": path }))
            .await;

        client
            .call("session/trash", json!({ "path": link }))
            .await
            .unwrap();
        assert!(server.live(&tid).is_ok());

        client
            .call("session/trash", json!({ "path": path }))
            .await
            .unwrap();
        assert!(server.live(&tid).is_err());
        client.close().await;
    }

    #[tokio::test]
    async fn close_during_a_reload_releases_the_input_block() {
        let Some((home, work)) = fake_home_child(
            "TC_RACE_CLOSE_INPUT_BLOCK",
            "app_server::multi_client_tests::replace_and_shutdown_races::close_during_a_reload_releases_the_input_block",
        ) else {
            return;
        };
        let (server, gate, _dying_gate) = server_with_gated_fakes(home.clone());
        let _cleanup = GateReleaseOnDrop(gate.clone());
        let (tid, path) = create_fake_session(&home, &work);
        let mut keeper = TestClient::new(server.clone());
        let mut typist = TestClient::new(server.clone());
        for client in [&mut keeper, &mut typist] {
            let _: Snapshot = client
                .call_ok("session/open", json!({ "path": path }))
                .await;
        }
        typist
            .call(
                "session/submit",
                json!({ "thread_id": tid, "op": { "kind": "input_state", "blocked": true } }),
            )
            .await
            .unwrap();

        gate.arm_start.store(true, Ordering::SeqCst);
        let reload = keeper.send_async("session/reload", json!({ "thread_id": tid }));
        gate.wait_start_entered().await;
        typist
            .call("session/close", json!({ "thread_id": tid }))
            .await
            .unwrap();
        gate.start_release.notify_waiters();
        keeper.wait_reply(reload).await.unwrap();

        let live = server.live(&tid).unwrap();
        let (blockers, effective) = {
            let clients = lock(&live.clients);
            (
                clients.input_blockers.len(),
                clients.effective_input_blocked,
            )
        };
        assert_eq!((blockers, effective), (0, false));
        typist.close().await;
        keeper.close().await;
    }
}
