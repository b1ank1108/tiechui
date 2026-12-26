use tiechui_protocol::app::LiveState;

use super::*;

fn sample_notice(id: &str, text: &str, outcome: NotificationOutcome) -> SessionNotice {
    SessionNotice {
        text: text.to_owned(),
        item: NotificationItem {
            source: NotificationSource::Session,
            task_id: id.to_owned(),
            name: None,
            outcome,
            summary: format!("session {id}"),
            detail: Some(NotificationDetail {
                runtime: Some("codex".into()),
                open_steps: Some(1),
                ..Default::default()
            }),
            timestamp: 1_700_000_000_000,
        },
    }
}

fn sample_started(id: &str, branch: Option<&str>) -> SessionStarted {
    SessionStarted {
        id: ItemId(id.into()),
        session_id: ThreadId("child-1".into()),
        title: "Build parser".into(),
        runtime: "claude".into(),
        project: "tiechui".into(),
        project_path: "/tmp/tiechui".into(),
        branch: branch.map(str::to_owned),
        bot_id: None,
    }
}

fn latest_queue_state(h: &Harness) -> (Vec<QueuedInput>, bool, Option<QueuePauseReason>) {
    let (view, _) = h.handle.state.resync();
    view.snapshot()
        .into_iter()
        .find_map(|event| match event.event {
            EventKind::QueueUpdated {
                follow_up,
                paused,
                pause_reason,
                ..
            } => Some((follow_up, paused, pause_reason)),
            _ => None,
        })
        .expect("snapshot must contain queue_updated")
}

async fn next_turn_done(h: &mut Harness) -> Turn {
    let event = h
        .until(|kind| matches!(kind, EventKind::TurnCompleted { .. }))
        .await;
    let EventKind::TurnCompleted { turn } = event.event else {
        unreachable!()
    };
    turn
}

async fn reopen_native_turns(h: &mut Harness) -> Vec<Turn> {
    let (mut handle, shutdown, _) = h.resume(vec![], origin("a"), SessionEpoch(1)).await;
    let turns = loop {
        let event = tokio::time::timeout(Duration::from_secs(5), handle.events.recv())
            .await
            .unwrap()
            .unwrap();
        if let EventKind::ThreadStarted { thread, .. } = event.event {
            break thread.turns;
        }
    };
    shutdown.cancel();
    handle.task.await.unwrap().unwrap();
    turns
}

async fn assert_no_request_for(h: &mut Harness, wait: Duration) {
    assert!(
        tokio::time::timeout(wait, h.requests.recv()).await.is_err(),
        "unexpected early model request"
    );
}

fn no_retry() -> Arc<dyn RetryPolicy> {
    Arc::new(BoundedRetry {
        max_retries: 0,
        ..Default::default()
    })
}

async fn wait_queued_count(h: &mut Harness, expected: usize) {
    h.until(
        |k| matches!(k, EventKind::QueueUpdated { follow_up, .. } if follow_up.len() == expected),
    )
    .await;
}

async fn push_notice_and_check_queue(
    h: &mut Harness,
    id: &str,
    status: TurnStatus,
    expected_len: usize,
    expected_pause: Option<QueuePauseReason>,
) {
    h.handle
        .inbox
        .push_notice(sample_notice(id, id, NotificationOutcome::Completed));
    let _ = h.request().await;
    h.end(status).await;
    let (q, paused, reason) = latest_queue_state(h);
    assert_eq!(q.len(), expected_len);
    assert_eq!(paused, expected_pause.is_some());
    assert_eq!(reason, expected_pause);
}

fn spawn_pending_gap_probe(
    inbox: SessionInbox,
    state: Arc<SessionState>,
    stop: CancellationToken,
) -> tokio::task::JoinHandle<bool> {
    tokio::spawn(async move {
        while !stop.is_cancelled() {
            let pending = inbox.has_pending();
            let running = state.read_projection(|p| p.state() == LiveState::Running);
            if !pending && !running {
                return true;
            }
            tokio::task::yield_now().await;
        }
        false
    })
}

#[tokio::test]
async fn session_notice_replays_session_started_entry() {
    let mut h = Harness::new(vec![answer("dispatched")]).await;
    h.input("spawn one", InputDelivery::FollowUp).await;
    let _ = h.request().await;
    h.end(TurnStatus::Completed).await;
    let path = h.path.clone();
    h.shutdown.cancel();
    h.handle.task.await.unwrap().unwrap();

    let started = sample_started("ss-1", Some("wt-parser"));
    let mut store = SessionStore::open(&path, &CancellationToken::new()).unwrap();
    store
        .append(
            EntryKind::Custom {
                kind: SESSION_STARTED_KIND.into(),
                data: serde_json::to_value(&started).unwrap(),
            },
            &CancellationToken::new(),
        )
        .unwrap();
    let branch = store.path_to_root(store.current_leaf().unwrap()).unwrap();
    let (turns, _) = SessionActor::replay_branch(branch).unwrap();
    let found: Vec<SessionStarted> = turns
        .iter()
        .flat_map(|turn| &turn.items)
        .filter_map(SessionStarted::from_item)
        .collect();
    assert_eq!(found, vec![started]);
}

#[tokio::test]
async fn session_notice_batches_three_notices_has_pending_and_reopen_equality() {
    let mut h = Harness::with_retry(
        vec![
            answer("initial"),
            answer("handled three"),
            Script::error(ErrorKind::InvalidRequest),
            answer("retried"),
        ],
        no_retry(),
    )
    .await;
    h.input("hello", InputDelivery::FollowUp).await;
    let _ = h.request().await;
    h.end(TurnStatus::Completed).await;

    let notices = [
        sample_notice("s1", "raw notice one", NotificationOutcome::Completed),
        sample_notice("s2", "raw notice two", NotificationOutcome::Failed),
        sample_notice("s3", "raw notice three", NotificationOutcome::Stopped),
    ];
    let inbox = h.handle.inbox.clone();
    assert!(!inbox.has_pending());
    let receipts: Vec<_> = notices
        .iter()
        .cloned()
        .map(|n| inbox.push_notice(n))
        .collect();
    assert!(inbox.has_pending());
    assert_no_request_for(&mut h, Duration::from_millis(200)).await;
    assert!(inbox.has_pending());

    let stop_probe = CancellationToken::new();
    let gap_probe =
        spawn_pending_gap_probe(inbox.clone(), h.handle.state.clone(), stop_probe.clone());
    let _ = h
        .until(|kind| matches!(kind, EventKind::TurnStarted { .. }))
        .await;
    stop_probe.cancel();
    assert!(
        !gap_probe.await.unwrap(),
        "gap between has_pending and Running"
    );
    assert!(!inbox.has_pending());
    for rx in receipts {
        assert!(rx.await.is_ok(), "started notice turn must resolve receipt");
    }

    let req = h.request().await;
    let last_user = req
        .messages
        .iter()
        .rev()
        .find(|m| m.role == Role::User)
        .unwrap();
    assert_eq!(
        last_user.content,
        vec![
            text_content("raw notice one".into()),
            text_content("raw notice two".into()),
            text_content("raw notice three".into()),
        ]
    );
    let live_turn = next_turn_done(&mut h).await;
    let live_bg = BackgroundNotification::from_item(&live_turn.items[0]).unwrap();
    let expected_items: Vec<_> = notices.iter().map(|n| n.item.clone()).collect();
    assert_eq!(live_bg.notifications, expected_items);
    assert!(
        !live_turn
            .items
            .iter()
            .any(|item| matches!(item, Item::Known(KnownItem::UserMessage { .. })))
    );

    inbox.push_notice(sample_notice(
        "s4",
        "failing notice",
        NotificationOutcome::Completed,
    ));
    let _ = h.request().await;
    let failed_turn = next_turn_done(&mut h).await;
    assert_eq!(failed_turn.status, TurnStatus::Failed);
    h.send(Op::Retry).await;
    let _ = h.request().await;
    assert_eq!(next_turn_done(&mut h).await.status, TurnStatus::Completed);

    let reopened = reopen_native_turns(&mut h).await;
    assert_eq!(reopened.len(), 4);
    assert_eq!(reopened[1].items[0], live_turn.items[0]);
    assert_eq!(reopened[1].status, TurnStatus::Completed);
    assert_eq!(reopened[2].items, failed_turn.items);
    assert_eq!(reopened[2].status, TurnStatus::Failed);
    assert_eq!(reopened[3].status, TurnStatus::Completed);

    let closed_rx = inbox.push_notice(sample_notice(
        "after",
        "ignored",
        NotificationOutcome::Completed,
    ));
    assert!(!inbox.has_pending());
    assert!(closed_rx.await.is_err());

    let (drop_inbox, drop_rx) = SessionInbox::channel();
    let pending_rx = drop_inbox.push_notice(sample_notice(
        "dropped",
        "lost on close",
        NotificationOutcome::Completed,
    ));
    drop(drop_rx);
    assert!(pending_rx.await.is_err());
}

async fn start_gated_with_queued(scripts: Vec<Script>) -> (Harness, oneshot::Sender<()>) {
    let mut h = Harness::with_retry(scripts, no_retry()).await;
    let release = h.gate_tool("wait");
    h.input("root", InputDelivery::FollowUp).await;
    recv(&mut h.started).await;
    h.input("queued-u1", InputDelivery::FollowUp).await;
    wait_queued_count(&mut h, 1).await;
    (h, release)
}

async fn finish_gated_root(h: &mut Harness, release: oneshot::Sender<()>, status: TurnStatus) {
    release.send(()).unwrap();
    let _ = h.request().await;
    let _ = h.request().await;
    h.end(status).await;
}

async fn verify_user_first() {
    let (mut h, release) = start_gated_with_queued(vec![
        reply(vec![call("wait")]),
        answer("root done"),
        answer("user done"),
        answer("notice done"),
    ])
    .await;
    h.handle.inbox.push_notice(sample_notice(
        "s1",
        "notice-after-user",
        NotificationOutcome::Completed,
    ));
    tokio::time::sleep(Duration::from_millis(550)).await;
    finish_gated_root(&mut h, release, TurnStatus::Completed).await;
    assert_eq!(users(&h.request().await), ["root", "queued-u1"]);
    h.end(TurnStatus::Completed).await;
    assert_eq!(
        users(&h.request().await),
        ["root", "queued-u1", "notice-after-user"]
    );
    h.end(TurnStatus::Completed).await;
    h.stop().await;
}

async fn verify_paused_by_user() {
    let mut h = Harness::with_retry(
        vec![
            answer("notice ok"),
            Script::error(ErrorKind::InvalidRequest),
        ],
        no_retry(),
    )
    .await;
    h.send(Op::SetQueuePaused { paused: true }).await;
    h.until(|k| matches!(k, EventKind::QueueUpdated { paused: true, .. }))
        .await;
    h.input("queued-u1", InputDelivery::FollowUp).await;
    wait_queued_count(&mut h, 1).await;
    let pause = Some(QueuePauseReason::User);
    push_notice_and_check_queue(&mut h, "n1", TurnStatus::Completed, 1, pause).await;
    push_notice_and_check_queue(&mut h, "n2", TurnStatus::Failed, 1, pause).await;
    h.stop().await;
}

async fn verify_paused_by_turn_failed() {
    let (mut h, release) = start_gated_with_queued(vec![
        reply(vec![call("wait")]),
        Script::error(ErrorKind::InvalidRequest),
        answer("notice ok"),
        Script::error(ErrorKind::InvalidRequest),
    ])
    .await;
    finish_gated_root(&mut h, release, TurnStatus::Failed).await;
    let pause = Some(QueuePauseReason::TurnFailed);
    push_notice_and_check_queue(&mut h, "n1", TurnStatus::Completed, 1, pause).await;
    push_notice_and_check_queue(&mut h, "n2", TurnStatus::Failed, 1, pause).await;
    h.stop().await;
}

async fn verify_target_mismatch() {
    let (mut h, release) = start_gated_with_queued(vec![
        reply(vec![call("wait")]),
        answer("root done"),
        answer("notice ok"),
        Script::error(ErrorKind::InvalidRequest),
    ])
    .await;
    h.send(Op::SetModel {
        provider: "fake".into(),
        model: "b".into(),
    })
    .await;
    h.until(|k| matches!(k, EventKind::SessionUpdated { model, .. } if model.id == "b"))
        .await;
    finish_gated_root(&mut h, release, TurnStatus::Completed).await;
    push_notice_and_check_queue(&mut h, "n1", TurnStatus::Completed, 1, None).await;
    push_notice_and_check_queue(
        &mut h,
        "n2",
        TurnStatus::Failed,
        1,
        Some(QueuePauseReason::TurnFailed),
    )
    .await;
    h.stop().await;
}

#[tokio::test]
async fn session_notice_queue_order_and_pause_table() {
    verify_user_first().await;
    verify_paused_by_user().await;
    verify_paused_by_turn_failed().await;
    verify_target_mismatch().await;
}

struct PendingExt(Mutex<Option<tiechui_module_api::Continuation>>);

impl tiechui_module_api::RuntimeExtension for PendingExt {
    fn event(
        &self,
        event: &tiechui_module_api::RuntimeEvent,
        _: &tiechui_module_api::BranchView,
    ) -> Result<tiechui_module_api::RuntimeOutput, ToolError> {
        if let tiechui_module_api::RuntimeEvent::Input {
            continuation: Some(c),
            ..
        } = event
            && c.kind == "test.ext"
        {
            *self.0.lock().unwrap() = None;
        }
        Ok(Default::default())
    }

    fn continuation(&self) -> Option<tiechui_module_api::Continuation> {
        self.0.lock().unwrap().clone()
    }

    fn accepts(&self, next: &tiechui_module_api::Continuation) -> bool {
        self.0
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|c| c.kind == next.kind && c.generation == next.generation)
    }
}

#[tokio::test]
async fn session_notice_delivers_with_draft_open_and_waits_for_approval() {
    let ext = Arc::new(PendingExt(Mutex::new(Some(
        tiechui_module_api::Continuation {
            kind: "test.ext".into(),
            generation: 1,
            identity: "ext-1".into(),
            text: "ext continuation".into(),
            blocks: Vec::new(),
            notifications: Vec::new(),
            visible: false,
        },
    ))));
    let reg_ext = ext.clone();
    let mut h = Harness::with_interactions(
        vec![answer("notice with draft"), answer("after approval")],
        no_retry(),
        json!({"type": "object"}),
        move |registry, _| registry.register_runtime(reg_ext),
    )
    .await;

    h.send(Op::InputState { blocked: true }).await;
    h.handle.inbox.push_notice(sample_notice(
        "s1",
        "draft open notice",
        NotificationOutcome::Completed,
    ));
    assert_eq!(users(&h.request().await), ["draft open notice"]);
    h.end(TurnStatus::Completed).await;
    assert!(
        ext.0.lock().unwrap().is_some(),
        "draft must still hold extension"
    );

    let interactions = h.interactions.clone();
    let approval_task = tokio::spawn(async move {
        interactions
            .ask(
                ApprovalRequest::Information {
                    title: "confirm".into(),
                    text: "wait".into(),
                },
                CancellationToken::new(),
            )
            .await
    });
    let approval_event = h
        .until(|kind| matches!(kind, EventKind::ApprovalRequested { .. }))
        .await;
    let EventKind::ApprovalRequested { approval_id, .. } = approval_event.event else {
        unreachable!()
    };
    h.handle.inbox.push_notice(sample_notice(
        "s2",
        "after approval notice",
        NotificationOutcome::Completed,
    ));
    assert_no_request_for(&mut h, Duration::from_millis(600)).await;
    h.send(Op::ApprovalResponse {
        approval_id,
        turn_id: None,
        decision: ApprovalDecision::Accept { content: None },
    })
    .await;
    assert!(approval_task.await.unwrap().is_some());
    assert_eq!(
        users(&h.request().await),
        ["draft open notice", "after approval notice"]
    );
    h.end(TurnStatus::Completed).await;
    h.stop().await;
}

fn started_items(turn: &Turn) -> Vec<SessionStarted> {
    turn.items
        .iter()
        .filter_map(SessionStarted::from_item)
        .collect()
}

#[tokio::test]
async fn session_notice_started_item_live_standalone_and_after_reopen() {
    let mut h = Harness::new(vec![reply(vec![call("wait")]), answer("done")]).await;
    let release = h.gate_tool("wait");
    h.input("dispatch child", InputDelivery::FollowUp).await;
    recv(&mut h.started).await;

    let in_turn = sample_started("ss-in-turn", Some("wt-a"));
    h.handle.inbox.record_started(in_turn.clone());
    h.until(|kind| {
        matches!(
            kind,
            EventKind::ItemCompleted { item, .. }
                if SessionStarted::from_item(item) == Some(in_turn.clone())
        )
    })
    .await;
    release.send(()).unwrap();
    let _ = h.request().await;
    let _ = h.request().await;
    assert_eq!(
        started_items(&next_turn_done(&mut h).await),
        vec![in_turn.clone()]
    );

    h.handle.inbox.record_started(sample_started("", None));
    let live_standalone = started_items(&next_turn_done(&mut h).await);
    assert_eq!(live_standalone.len(), 1);
    assert!(!live_standalone[0].id.0.is_empty());
    assert!(
        !h.seen
            .iter()
            .any(|event| matches!(&event.event, EventKind::Extension { .. }))
    );
    assert_eq!(
        h.handle.state.read_projection(SessionProjection::state),
        LiveState::Idle
    );

    let reopened = reopen_native_turns(&mut h).await;
    assert_eq!(reopened.len(), 2);
    assert_eq!(started_items(&reopened[0]), vec![in_turn]);
    assert_eq!(started_items(&reopened[1]), live_standalone);
}
