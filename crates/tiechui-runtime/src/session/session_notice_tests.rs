use tiechui_core::{SessionActor, SessionConfig as NativeConfig, SessionNotice, SessionProjection};
use tiechui_protocol::app::LiveState;
use tiechui_protocol::{
    BackgroundNotification, DerivedTurnMarker, EventKind, KnownItem, NotificationDetail,
    NotificationItem, NotificationOutcome, NotificationSource, QueuePauseReason, SessionStarted,
    Turn,
};

use super::tests::*;
use super::*;

fn ext_notice(id: &str, text: &str, outcome: NotificationOutcome) -> SessionNotice {
    let detail = NotificationDetail {
        runtime: Some("claude".into()),
        open_steps: Some(2),
        ..Default::default()
    };
    let item = NotificationItem {
        source: NotificationSource::Session,
        task_id: id.into(),
        name: None,
        outcome,
        summary: format!("ext {id}"),
        detail: Some(detail),
        timestamp: 200,
    };
    SessionNotice {
        text: text.into(),
        item,
    }
}

fn ext_started(id: &str, branch: Option<&str>) -> SessionStarted {
    SessionStarted {
        id: ItemId(id.into()),
        session_id: ThreadId("child-ext-1".into()),
        title: "Investigate".into(),
        runtime: "codex".into(),
        project: "repo".into(),
        project_path: "/tmp/repo".into(),
        branch: branch.map(str::to_owned),
        bot_id: None,
    }
}

fn queue_paused_state(
    state: &tiechui_core::SessionState,
) -> (usize, bool, Option<QueuePauseReason>) {
    let snapshot = state.resync().0.snapshot();
    for event in snapshot {
        if let EventKind::QueueUpdated {
            follow_up,
            paused,
            pause_reason,
            ..
        } = event.event
        {
            return (follow_up.len(), paused, pause_reason);
        }
    }
    panic!("missing queue_updated event")
}

fn collect_started(turn: &Turn) -> Vec<SessionStarted> {
    turn.items
        .iter()
        .filter_map(SessionStarted::from_item)
        .collect()
}

fn caps_with_model() -> RuntimeCapabilities {
    RuntimeCapabilities {
        model: true,
        ..RuntimeCapabilities::minimal()
    }
}

async fn harness_with_delay(steer: Steered, end_snapshot_delay: Option<Duration>) -> Harness {
    harness_with_snapshot_delay(steer, caps_with_model(), WINDOW, end_snapshot_delay).await
}

async fn reopen_as_native(path: &std::path::Path) -> Vec<Turn> {
    let store = SessionStore::open(path, &CancellationToken::new()).unwrap();
    let shutdown = CancellationToken::new();
    let mut handle = SessionActor::spawn(
        store,
        NativeConfig {
            compaction: Default::default(),
            session: Default::default(),
            model: ModelRef {
                provider: "fake".into(),
                model: ModelId("a".into()),
            },
            thinking: None,
            providers: Default::default(),
            registry: Default::default(),
            retry: Arc::new(tiechui_core::BoundedRetry::default()),
            interactions: None,
            epoch: SessionEpoch(1),
            short_cache: false,
        },
        shutdown.clone(),
    );
    let mut turns = Vec::new();
    while let Ok(Ok(event)) =
        tokio::time::timeout(Duration::from_secs(5), handle.events.recv()).await
    {
        if let EventKind::ThreadStarted { thread, .. } = event.event {
            turns = thread.turns;
            break;
        }
    }
    shutdown.cancel();
    let _ = handle.task.await;
    turns
}

async fn reopen_both(path: &std::path::Path) -> [Vec<Turn>; 2] {
    let store = SessionStore::open_read_only(path, &CancellationToken::new()).unwrap();
    let ext = history::turns(&store);
    drop(store);
    [ext, reopen_as_native(path).await]
}

async fn finish_backend_turn(h: &mut Harness, reply: &str) -> Turn {
    h.backend
        .send(BackendEvent::ItemCompleted(BackendItem::Root(
            KnownItem::AssistantMessage {
                id: ItemId(format!("a-{}", h.calls().len())),
                text: reply.into(),
            },
        )))
        .await
        .unwrap();
    h.backend.send(completed()).await.unwrap();
    let seen = h.until(is_turn_completed).await;
    let EventKind::TurnCompleted { turn } = seen.last().unwrap() else {
        unreachable!()
    };
    turn.clone()
}

async fn wait_follow_up_len(h: &mut Harness, len: usize) {
    h.until(|e| matches!(e, EventKind::QueueUpdated { follow_up, .. } if follow_up.len() == len))
        .await;
}

async fn stop_harness(h: Harness) -> tempfile::TempDir {
    h.shutdown.cancel();
    h.task.await.unwrap().unwrap();
    h._home
}

async fn run_notice_and_assert_queue(
    h: &mut Harness,
    id: &str,
    fail: bool,
    expected_pause: Option<QueuePauseReason>,
) {
    if fail {
        h.starts.lock().unwrap().push_back(Err("boom".into()));
    }
    h.inbox
        .push_notice(ext_notice(id, id, NotificationOutcome::Completed));
    if fail {
        h.until(is_turn_completed).await;
    } else {
        h.until(started).await;
        finish_backend_turn(h, "ok").await;
    }
    let (len, paused, reason) = queue_paused_state(&h.state);
    assert_eq!(
        (len, paused, reason),
        (1, expected_pause.is_some(), expected_pause)
    );
}

#[tokio::test]
async fn session_notice_batches_three_notices_has_pending_and_reopen_equality() {
    let mut h = harness(Steered::Accepted, RuntimeCapabilities::minimal(), WINDOW).await;
    h.input("hello", InputDelivery::FollowUp).await;
    h.until(started).await;
    finish_backend_turn(&mut h, "hi").await;

    let notices = [
        ext_notice("s1", "ext notice 1", NotificationOutcome::Completed),
        ext_notice("s2", "ext notice 2", NotificationOutcome::Failed),
        ext_notice("s3", "ext notice 3", NotificationOutcome::Stopped),
    ];
    let inbox = h.inbox.clone();
    assert!(!inbox.has_pending());
    let receipts: Vec<_> = notices
        .iter()
        .cloned()
        .map(|n| inbox.push_notice(n))
        .collect();
    assert!(inbox.has_pending());
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(h.calls().len(), 1);
    assert!(inbox.has_pending());

    let state = h.state.clone();
    let probe_inbox = inbox.clone();
    let stop_probe = CancellationToken::new();
    let probe_cancel = stop_probe.clone();
    let gap_probe = tokio::spawn(async move {
        let mut saw_gap = false;
        while !probe_cancel.is_cancelled() {
            let busy = probe_inbox.has_pending()
                || state.read_projection(|p| p.state() == LiveState::Running);
            if !busy {
                saw_gap = true;
                break;
            }
            tokio::task::yield_now().await;
        }
        saw_gap
    });

    h.until(started).await;
    stop_probe.cancel();
    assert!(!gap_probe.await.unwrap());
    assert!(!inbox.has_pending());
    for rx in receipts {
        assert!(rx.await.is_ok(), "started notice turn must resolve receipt");
    }

    let live_turn = finish_backend_turn(&mut h, "processed three").await;
    assert_eq!(
        h.calls_len(2).await[1],
        "turn ext notice 1\n\next notice 2\n\next notice 3"
    );
    assert!(DerivedTurnMarker::from_item(&live_turn.items[0]).is_none());
    let live_bg = BackgroundNotification::from_item(&live_turn.items[0]).unwrap();
    let expected_items: Vec<_> = notices.iter().map(|n| n.item.clone()).collect();
    assert_eq!(live_bg.notifications, expected_items);

    h.starts
        .lock()
        .unwrap()
        .push_back(Err("backend rejected".into()));
    inbox.push_notice(ext_notice(
        "s4",
        "fail notice",
        NotificationOutcome::Completed,
    ));
    let fail_events = h.until(is_turn_completed).await;
    let EventKind::TurnCompleted { turn: failed_turn } = fail_events.last().unwrap() else {
        unreachable!()
    };
    assert_eq!(failed_turn.status, TurnStatus::Failed);

    let path = h.path.clone();
    let _keep = stop_harness(h).await;
    let closed_rx = inbox.push_notice(ext_notice(
        "after",
        "ignored",
        NotificationOutcome::Completed,
    ));
    assert!(!inbox.has_pending());
    assert!(closed_rx.await.is_err());

    for reopened in reopen_both(&path).await {
        assert_eq!(reopened.len(), 3);
        assert_eq!(reopened[1].id, live_turn.id);
        assert_eq!(reopened[1].items[0], live_turn.items[0]);
        assert_eq!(reopened[1].status, TurnStatus::Completed);
        assert_eq!(reopened[2].id, failed_turn.id);
        assert_eq!(reopened[2].items, failed_turn.items);
        assert_eq!(reopened[2].status, TurnStatus::Failed);
    }
}

async fn ext_harness_with_queued(queued: &str) -> Harness {
    let mut h = harness(Steered::Accepted, caps_with_model(), WINDOW).await;
    h.input("root", InputDelivery::FollowUp).await;
    h.until(started).await;
    h.input(queued, InputDelivery::FollowUp).await;
    wait_follow_up_len(&mut h, 1).await;
    h
}

async fn verify_ext_user_first() {
    let mut h = ext_harness_with_queued("queued-u1").await;
    h.inbox.push_notice(ext_notice(
        "s1",
        "notice-second",
        NotificationOutcome::Completed,
    ));
    tokio::time::sleep(Duration::from_millis(550)).await;
    finish_backend_turn(&mut h, "root done").await;
    h.until(started).await;
    finish_backend_turn(&mut h, "user done").await;
    h.until(started).await;
    finish_backend_turn(&mut h, "notice done").await;
    assert_eq!(
        h.calls_len(3).await,
        ["turn root", "turn queued-u1", "turn notice-second"]
    );
    stop_harness(h).await;
}

async fn verify_ext_paused_by_user() {
    let mut h = harness(Steered::Accepted, caps_with_model(), WINDOW).await;
    h.submit(Op::SetQueuePaused { paused: true }).await;
    h.until(|k| matches!(k, EventKind::QueueUpdated { paused: true, .. }))
        .await;
    h.input("queued-u1", InputDelivery::FollowUp).await;
    wait_follow_up_len(&mut h, 1).await;
    let pause = Some(QueuePauseReason::User);
    run_notice_and_assert_queue(&mut h, "n1", false, pause).await;
    run_notice_and_assert_queue(&mut h, "n2", true, pause).await;
    stop_harness(h).await;
}

async fn verify_ext_paused_by_turn_failed() {
    let mut h = ext_harness_with_queued("queued-u1").await;
    h.backend
        .send(BackendEvent::TurnCompleted {
            status: TurnStatus::Failed,
            error: Some("failed".into()),
            failure: None,
        })
        .await
        .unwrap();
    h.until(is_turn_completed).await;
    let pause = Some(QueuePauseReason::TurnFailed);
    run_notice_and_assert_queue(&mut h, "n1", false, pause).await;
    run_notice_and_assert_queue(&mut h, "n2", true, pause).await;
    stop_harness(h).await;
}

async fn verify_ext_target_mismatch() {
    let mut h = ext_harness_with_queued("queued-u1").await;
    h.submit(Op::SetModel {
        provider: "mock".into(),
        model: "m2".into(),
    })
    .await;
    h.until(|k| matches!(k, EventKind::SessionUpdated { model, .. } if model.id == "m2"))
        .await;
    finish_backend_turn(&mut h, "root done").await;
    run_notice_and_assert_queue(&mut h, "n1", false, None).await;
    run_notice_and_assert_queue(&mut h, "n2", true, Some(QueuePauseReason::TurnFailed)).await;
    stop_harness(h).await;
}

async fn verify_ext_failed_head_and_draft_open() {
    let mut h = ext_harness_with_queued("bad-queued").await;
    h.starts.lock().unwrap().push_back(Err("bad input".into()));
    finish_backend_turn(&mut h, "root done").await;
    h.until(is_turn_completed).await;
    h.submit(Op::SetQueuePaused { paused: false }).await;
    h.until(|k| matches!(k, EventKind::QueueUpdated { paused: false, .. }))
        .await;
    h.submit(Op::InputState { blocked: true }).await;
    run_notice_and_assert_queue(&mut h, "draft-and-failed-head", false, None).await;
    stop_harness(h).await;
}

#[tokio::test]
async fn session_notice_queue_order_pause_and_draft_table() {
    verify_ext_user_first().await;
    verify_ext_paused_by_user().await;
    verify_ext_paused_by_turn_failed().await;
    verify_ext_target_mismatch().await;
    verify_ext_failed_head_and_draft_open().await;
}

#[tokio::test]
async fn session_notice_waits_for_snapshot_unconfirmed_steer_and_approval() {
    let mut h_snap = harness_with_delay(Steered::Accepted, Some(Duration::from_millis(850))).await;
    h_snap.input("snap-root", InputDelivery::FollowUp).await;
    h_snap.until(started).await;
    finish_backend_turn(&mut h_snap, "done").await;
    h_snap.inbox.push_notice(ext_notice(
        "s0",
        "after-snapshot",
        NotificationOutcome::Completed,
    ));
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(
        h_snap.calls().len(),
        1,
        "end snapshot must hold notice back"
    );
    h_snap.until(started).await;
    finish_backend_turn(&mut h_snap, "snap-ok").await;
    assert_eq!(h_snap.calls_len(2).await[1], "turn after-snapshot");
    let _ = stop_harness(h_snap).await;

    let mut h = harness_with_delay(
        Steered::Unconfirmed {
            id: 7,
            reason: "unconfirmed steer".into(),
        },
        None,
    )
    .await;
    h.input("root", InputDelivery::FollowUp).await;
    h.until(started).await;
    h.input("steered", InputDelivery::Steer).await;
    h.until(|k| matches!(k, EventKind::Error { message } if message == "unconfirmed steer"))
        .await;
    h.inbox.push_notice(ext_notice(
        "s1",
        "after-wait",
        NotificationOutcome::Completed,
    ));
    finish_backend_turn(&mut h, "root done").await;
    tokio::time::sleep(Duration::from_millis(650)).await;
    assert_eq!(
        h.calls().len(),
        2,
        "unconfirmed steer must hold notice back"
    );
    h.backend
        .send(BackendEvent::SteerResolved {
            id: 7,
            outcome: SteerOutcome::Accepted,
        })
        .await
        .unwrap();
    h.until(started).await;
    finish_backend_turn(&mut h, "delivered").await;
    assert_eq!(h.calls_len(3).await[2], "turn after-wait");

    h.backend
        .send(BackendEvent::Approval {
            id: "ap-1".into(),
            request: ApprovalRequest::Information {
                title: "t".into(),
                text: "x".into(),
            },
        })
        .await
        .unwrap();
    h.until(|k| matches!(k, EventKind::ApprovalRequested { .. }))
        .await;
    h.inbox.push_notice(ext_notice(
        "s2",
        "after-approval",
        NotificationOutcome::Completed,
    ));
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(h.calls().len(), 3, "approval must hold notice back");
    h.submit(Op::ApprovalResponse {
        approval_id: ApprovalId("ap-1".into()),
        turn_id: None,
        decision: ApprovalDecision::Accept { content: None },
    })
    .await;
    h.backend.send(BackendEvent::Idle).await.unwrap();
    h.until(is_turn_completed).await;
    h.until(started).await;
    finish_backend_turn(&mut h, "ok").await;
    assert_eq!(h.calls_len(5).await[4], "turn after-approval");
    let _ = stop_harness(h).await;
}

#[tokio::test]
async fn session_notice_started_item_live_standalone_and_after_runtime_switch() {
    let mut h = harness(Steered::Accepted, RuntimeCapabilities::minimal(), WINDOW).await;
    h.input("dispatch", InputDelivery::FollowUp).await;
    h.until(started).await;

    let in_turn = ext_started("ss-ext-1", Some("wt-ext"));
    h.inbox.record_started(in_turn.clone());
    let seen_in_turn = h
        .until(|kind| {
            matches!(
                kind,
                EventKind::ItemCompleted { item, .. }
                    if SessionStarted::from_item(item) == Some(in_turn.clone())
            )
        })
        .await;
    assert!(
        !seen_in_turn
            .iter()
            .any(|kind| matches!(kind, EventKind::Extension { .. }))
    );
    let live_turn = finish_backend_turn(&mut h, "spawned").await;
    assert_eq!(collect_started(&live_turn), vec![in_turn.clone()]);

    h.inbox.record_started(ext_started("", None));
    let standalone_events = h.until(is_turn_completed).await;
    assert!(
        !standalone_events
            .iter()
            .any(|kind| matches!(kind, EventKind::Extension { .. }))
    );
    let EventKind::TurnCompleted {
        turn: standalone_turn,
    } = standalone_events.last().unwrap()
    else {
        unreachable!()
    };
    let live_standalone = collect_started(standalone_turn);
    assert_eq!(live_standalone.len(), 1);
    assert!(!live_standalone[0].id.0.is_empty());
    assert_eq!(
        h.state.read_projection(SessionProjection::state),
        LiveState::Idle
    );

    let path = h.path.clone();
    let _keep = stop_harness(h).await;

    for reopened in reopen_both(&path).await {
        assert_eq!(reopened.len(), 2);
        assert_eq!(collect_started(&reopened[0]), vec![in_turn.clone()]);
        assert_eq!(collect_started(&reopened[1]), live_standalone);
    }
}
