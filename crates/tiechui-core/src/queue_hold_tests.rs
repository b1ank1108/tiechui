use super::*;

fn latest_queue(
    h: &Harness,
) -> (
    Vec<QueuedInput>,
    Vec<QueuedInput>,
    bool,
    Option<QueuePauseReason>,
) {
    let (view, _) = h.handle.state.resync();
    view.snapshot()
        .into_iter()
        .find_map(|event| match event.event {
            EventKind::QueueUpdated {
                steering,
                follow_up,
                paused,
                pause_reason,
            } => Some((steering, follow_up, paused, pause_reason)),
            _ => None,
        })
        .expect("snapshot must contain queue_updated")
}

fn texts(inputs: &[QueuedInput]) -> Vec<&str> {
    inputs
        .iter()
        .map(|input| match input.content.as_slice() {
            [InputContent::Text { text }] => text.as_str(),
            other => panic!("unexpected queued content: {other:?}"),
        })
        .collect()
}

async fn fail_turn_with_queued(
    extra_scripts: Vec<Script>,
    queued: &[&str],
) -> (Harness, Vec<QueuedInput>) {
    let mut scripts = vec![
        reply(vec![call("wait")]),
        Script::error(ErrorKind::InvalidRequest),
    ];
    scripts.extend(extra_scripts);
    let mut h = Harness::new(scripts).await;
    let release = h.gate_tool("wait");
    h.input("start", InputDelivery::FollowUp).await;
    recv(&mut h.started).await;
    for text in queued {
        h.input(text, InputDelivery::FollowUp).await;
    }
    let expected_len = queued.len();
    let event = h
        .until(|e| matches!(e, EventKind::QueueUpdated { follow_up, .. } if follow_up.len() == expected_len))
        .await;
    let EventKind::QueueUpdated { follow_up, .. } = event.event else {
        unreachable!()
    };
    release.send(()).unwrap();
    let _ = h.request().await;
    let _ = h.request().await;
    h.end(TurnStatus::Failed).await;
    (h, follow_up)
}

async fn wait_initial_queue(
    events: &mut broadcast::Receiver<Event>,
) -> (
    Vec<QueuedInput>,
    Vec<QueuedInput>,
    bool,
    Option<QueuePauseReason>,
) {
    loop {
        let event = tokio::time::timeout(Duration::from_secs(5), events.recv())
            .await
            .expect("reopen event timeout")
            .unwrap();
        if let EventKind::QueueUpdated {
            steering,
            follow_up,
            paused,
            pause_reason,
        } = event.event
        {
            return (steering, follow_up, paused, pause_reason);
        }
    }
}

fn stored_pause_updates(store: &SessionStore) -> Vec<serde_json::Value> {
    store
        .entries()
        .iter()
        .filter_map(|entry| match &entry.kind {
            EntryKind::Custom { kind, data }
                if kind == "queue.update"
                    && data["update"]["kind"] == "operation"
                    && data["update"]["op"]["kind"] == "set_queue_paused" =>
            {
                Some(data["update"].clone())
            }
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn failed_turn_pauses_nonempty_queue_with_turn_failed_without_dequeuing() {
    let (mut h, queued) = fail_turn_with_queued(vec![answer("unexpected")], &["A", "B"]).await;
    let (steering, follow_up, paused, reason) = latest_queue(&h);
    assert!(steering.is_empty());
    assert_eq!(follow_up, queued);
    assert!(paused);
    assert_eq!(reason, Some(QueuePauseReason::TurnFailed));
    assert!(h.requests.try_recv().is_err());

    let encoded = serde_json::to_value(EventKind::QueueUpdated {
        steering: vec![],
        follow_up: vec![],
        paused: true,
        pause_reason: Some(QueuePauseReason::TurnFailed),
    })
    .unwrap();
    assert_eq!(encoded["pause_reason"], "turn_failed");
    let unpaused = serde_json::to_value(EventKind::QueueUpdated {
        steering: vec![],
        follow_up: vec![],
        paused: false,
        pause_reason: None,
    })
    .unwrap();
    assert!(unpaused.get("pause_reason").is_none());
    let legacy: EventKind = serde_json::from_value(json!({
        "kind": "queue_updated",
        "steering": [],
        "follow_up": [],
        "paused": true
    }))
    .unwrap();
    assert_eq!(
        legacy,
        EventKind::QueueUpdated {
            steering: vec![],
            follow_up: vec![],
            paused: true,
            pause_reason: None,
        }
    );

    h.stop().await;
}

#[tokio::test]
async fn failed_turn_with_empty_queue_does_not_pause() {
    let mut h = Harness::new(vec![Script::error(ErrorKind::InvalidRequest)]).await;
    h.input("start", InputDelivery::FollowUp).await;
    let _ = h.request().await;
    h.end(TurnStatus::Failed).await;
    let (_, follow_up, paused, reason) = latest_queue(&h);
    assert!(follow_up.is_empty());
    assert!(!paused);
    assert_eq!(reason, None);
    h.stop().await;
}

#[tokio::test]
async fn interrupted_turn_does_not_pause_queue_and_dequeues_next() {
    let mut h = Harness::new(vec![reply(vec![call("wait")]), answer("after stop")]).await;
    let _hold = h.gate_tool("wait");
    h.input("start", InputDelivery::FollowUp).await;
    let turn_id = h.started_turn().await;
    recv(&mut h.started).await;
    h.input("next", InputDelivery::FollowUp).await;
    h.until(|e| matches!(e, EventKind::QueueUpdated { follow_up, .. } if follow_up.len() == 1))
        .await;
    h.send(Op::Interrupt { turn_id }).await;
    h.end(TurnStatus::Interrupted).await;
    let _ = h.request().await;
    let next_req = h.request().await;
    assert_eq!(users(&next_req), ["start", "next"]);
    h.end(TurnStatus::Completed).await;
    let (_, follow_up, paused, reason) = latest_queue(&h);
    assert!(follow_up.is_empty());
    assert!(!paused);
    assert_eq!(reason, None);
    h.stop().await;
}

#[tokio::test]
async fn user_pause_preserved_across_failure_queues_new_input_and_stays_paused_when_emptied() {
    let mut h = Harness::new(vec![
        reply(vec![call("wait")]),
        Script::error(ErrorKind::InvalidRequest),
    ])
    .await;
    let release = h.gate_tool("wait");
    h.input("start", InputDelivery::FollowUp).await;
    recv(&mut h.started).await;
    h.send(Op::SetQueuePaused { paused: true }).await;
    h.input("A", InputDelivery::FollowUp).await;
    let queued = h
        .until(|e| {
            matches!(
                e,
                EventKind::QueueUpdated {
                    paused: true,
                    pause_reason: Some(QueuePauseReason::User),
                    follow_up,
                    ..
                } if follow_up.len() == 1
            )
        })
        .await;
    let EventKind::QueueUpdated { follow_up: a, .. } = queued.event else {
        unreachable!()
    };
    release.send(()).unwrap();
    let _ = h.request().await;
    let _ = h.request().await;
    h.end(TurnStatus::Failed).await;

    let (_, follow_up, paused, reason) = latest_queue(&h);
    assert!(paused);
    assert_eq!(reason, Some(QueuePauseReason::User));
    assert_eq!(texts(&follow_up), ["A"]);

    h.send(Op::Retry).await;
    h.until(|e| {
        matches!(e, EventKind::Error { message } if message == "Finish queued messages before retrying.")
    })
    .await;

    h.input("B", InputDelivery::FollowUp).await;
    let both = h
        .until(|e| matches!(e, EventKind::QueueUpdated { follow_up, .. } if follow_up.len() == 2))
        .await;
    let EventKind::QueueUpdated {
        follow_up: queued_both,
        ..
    } = both.event
    else {
        unreachable!()
    };
    assert_eq!(texts(&queued_both), ["A", "B"]);
    assert!(h.requests.try_recv().is_err());

    h.send(Op::DeleteQueued {
        message_id: a[0].message_id.clone(),
    })
    .await;
    h.send(Op::DeleteQueued {
        message_id: queued_both[1].message_id.clone(),
    })
    .await;
    h.until(|e| matches!(e, EventKind::QueueUpdated { follow_up, .. } if follow_up.is_empty()))
        .await;
    let (_, follow_up, paused, reason) = latest_queue(&h);
    assert!(follow_up.is_empty());
    assert!(paused);
    assert_eq!(reason, Some(QueuePauseReason::User));
    h.stop().await;
}

#[tokio::test]
async fn new_input_runs_directly_during_failure_pause_keeping_queue_held() {
    let (mut h, queued) = fail_turn_with_queued(
        vec![reply(vec![call("fresh_tool")]), answer("fresh done")],
        &["A", "B"],
    )
    .await;
    let release = h.gate_tool("fresh_tool");
    h.input("fresh", InputDelivery::FollowUp).await;
    let fresh_req = h.request().await;
    assert_eq!(users(&fresh_req), ["start", "fresh"]);
    recv(&mut h.started).await;

    h.input("C", InputDelivery::FollowUp).await;
    h.until(|e| matches!(e, EventKind::QueueUpdated { follow_up, .. } if follow_up.len() == 3))
        .await;

    release.send(()).unwrap();
    let _ = h.request().await;
    h.end(TurnStatus::Completed).await;

    let (steering, follow_up, paused, reason) = latest_queue(&h);
    assert!(steering.is_empty());
    assert!(paused);
    assert_eq!(reason, Some(QueuePauseReason::TurnFailed));
    assert_eq!(texts(&follow_up), ["A", "B", "C"]);
    assert_eq!(follow_up[0].message_id, queued[0].message_id);
    assert_eq!(follow_up[1].message_id, queued[1].message_id);
    assert!(h.requests.try_recv().is_err());
    h.stop().await;
}

#[tokio::test]
async fn retry_succeeds_during_failure_pause_and_resumes_queued_messages() {
    let (mut h, queued) = fail_turn_with_queued(
        vec![
            Script::error(ErrorKind::InvalidRequest),
            answer("retried"),
            answer("A done"),
            answer("B done"),
        ],
        &["A", "B"],
    )
    .await;

    h.send(Op::Retry).await;
    let _ = h.request().await;
    h.end(TurnStatus::Failed).await;
    let (_, still_queued, paused, reason) = latest_queue(&h);
    assert!(paused);
    assert_eq!(reason, Some(QueuePauseReason::TurnFailed));
    assert_eq!(still_queued, queued);
    assert!(h.requests.try_recv().is_err());

    h.send(Op::Retry).await;
    let retry_req = h.request().await;
    assert_eq!(users(&retry_req), ["start"]);
    h.end(TurnStatus::Completed).await;

    let req_a = h.request().await;
    assert_eq!(users(&req_a), ["start", "A"]);
    h.end(TurnStatus::Completed).await;

    let req_b = h.request().await;
    assert_eq!(users(&req_b), ["start", "A", "B"]);
    h.end(TurnStatus::Completed).await;

    let (_, follow_up, paused, reason) = latest_queue(&h);
    assert!(follow_up.is_empty());
    assert!(!paused);
    assert_eq!(reason, None);
    h.stop().await;
}

#[tokio::test]
async fn resume_lifts_failure_pause_and_runs_queued_messages() {
    let (mut h, _) =
        fail_turn_with_queued(vec![answer("A done"), answer("B done")], &["A", "B"]).await;
    h.send(Op::SetQueuePaused { paused: false }).await;
    let req_a = h.request().await;
    assert_eq!(users(&req_a), ["start", "A"]);
    h.end(TurnStatus::Completed).await;
    let req_b = h.request().await;
    assert_eq!(users(&req_b), ["start", "A", "B"]);
    h.end(TurnStatus::Completed).await;
    let (_, follow_up, paused, reason) = latest_queue(&h);
    assert!(follow_up.is_empty());
    assert!(!paused);
    assert_eq!(reason, None);
    h.stop().await;
}

#[tokio::test]
async fn clearing_queue_via_delete_lifts_failure_pause() {
    let (mut h, queued) = fail_turn_with_queued(vec![], &["A"]).await;
    h.send(Op::DeleteQueued {
        message_id: queued[0].message_id.clone(),
    })
    .await;
    h.until(|e| matches!(e, EventKind::QueueUpdated { follow_up, paused: false, pause_reason: None, .. } if follow_up.is_empty())).await;
    let (_, follow_up, paused, reason) = latest_queue(&h);
    assert!(follow_up.is_empty());
    assert!(!paused);
    assert_eq!(reason, None);
    let store = h.snapshot().await;
    assert_eq!(
        stored_pause_updates(&store),
        [
            json!({"kind": "operation", "op": {"kind": "set_queue_paused", "paused": true}, "pause_reason": "turn_failed"}),
            json!({"kind": "operation", "op": {"kind": "set_queue_paused", "paused": false}}),
        ]
    );
    h.stop().await;
}

#[tokio::test]
async fn clearing_queue_via_retract_and_send_now_lifts_failure_pause() {
    let (mut h, queued) = fail_turn_with_queued(vec![], &["A"]).await;
    h.send(Op::Retract {
        message_ids: vec![queued[0].message_id.clone()],
    })
    .await;
    h.until(|e| matches!(e, EventKind::QueueUpdated { follow_up, paused: false, pause_reason: None, .. } if follow_up.is_empty())).await;
    h.stop().await;

    let (mut h, queued) = fail_turn_with_queued(vec![answer("A done")], &["A"]).await;
    h.send(Op::SendQueuedNow {
        message_id: queued[0].message_id.clone(),
    })
    .await;
    let req_a = h.request().await;
    assert_eq!(users(&req_a), ["start", "A"]);
    h.end(TurnStatus::Completed).await;
    let (_, follow_up, paused, reason) = latest_queue(&h);
    assert!(follow_up.is_empty());
    assert!(!paused);
    assert_eq!(reason, None);
    h.stop().await;
}

#[tokio::test]
async fn reopen_preserves_failure_pause_and_uses_legacy_set_queue_paused_records() {
    let (mut h, queued) = fail_turn_with_queued(vec![], &["A"]).await;
    let store = h.snapshot().await;
    assert_eq!(
        stored_pause_updates(&store),
        [json!({
            "kind": "operation",
            "op": {"kind": "set_queue_paused", "paused": true},
            "pause_reason": "turn_failed"
        })]
    );

    let (mut reopened, shutdown, mut requests) = h
        .resume(
            vec![answer("retried"), answer("A done")],
            origin("a"),
            SessionEpoch(1),
        )
        .await;
    let (steering, follow_up, paused, reason) = wait_initial_queue(&mut reopened.events).await;
    assert!(steering.is_empty());
    assert_eq!(follow_up, queued);
    assert!(paused);
    assert_eq!(reason, Some(QueuePauseReason::TurnFailed));
    assert!(requests.try_recv().is_err());

    reopened
        .submissions
        .send(Box::new(Submission {
            id: SubmissionId("reopen-retry".into()),
            thread_id: h.thread.clone(),
            epoch: SessionEpoch(1),
            op: Op::Retry,
        }))
        .await
        .unwrap();
    let retry_req = recv(&mut requests).await;
    assert_eq!(users(&retry_req), ["start"]);
    let a_req = recv(&mut requests).await;
    assert_eq!(users(&a_req), ["start", "A"]);
    let mut completed = 0;
    while completed < 2 {
        let ev = tokio::time::timeout(Duration::from_secs(5), reopened.events.recv())
            .await
            .unwrap()
            .unwrap();
        if matches!(
            ev.event,
            EventKind::TurnCompleted {
                turn: Turn {
                    status: TurnStatus::Completed,
                    ..
                }
            }
        ) {
            completed += 1;
        }
    }
    h.handle = reopened;
    h.shutdown = shutdown;

    let store_after = h.snapshot().await;
    assert_eq!(
        stored_pause_updates(&store_after),
        [
            json!({"kind": "operation", "op": {"kind": "set_queue_paused", "paused": true}, "pause_reason": "turn_failed"}),
            json!({"kind": "operation", "op": {"kind": "set_queue_paused", "paused": false}}),
        ]
    );

    let (mut after, shutdown2, mut requests2) =
        h.resume(vec![], origin("a"), SessionEpoch(2)).await;
    let (_, follow_up, paused, reason) = wait_initial_queue(&mut after.events).await;
    assert!(follow_up.is_empty());
    assert!(!paused);
    assert_eq!(reason, None);
    assert!(requests2.try_recv().is_err());
    shutdown2.cancel();
    after.task.await.unwrap().unwrap();
}
