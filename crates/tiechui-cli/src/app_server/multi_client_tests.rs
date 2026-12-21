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
