//! `btw/*` and `turn/approve`: side conversations and interactive approvals on open sessions.

use std::sync::Arc;

use serde_json::Value;
use tiechui_module_btw::{BtwRpcError, BtwRpcOp, prepare_rpc};
use tiechui_protocol::app::{
    ApprovalParams, BtwAskParams, BtwModelParams, BtwOpenParams, ThreadParams,
};
use tiechui_protocol::{
    ApprovalId, BtwView, InputContent, Op, SessionEpoch, ThreadId, TurnId, rpc,
};
use tokio_util::sync::CancellationToken;

use super::projection::Projection;
use super::{Live, Reply, Server, internal, invalid, lock, parse, value};

pub(super) fn handles(method: &str) -> bool {
    matches!(
        method,
        "btw/open"
            | "btw/ask"
            | "btw/stop"
            | "btw/share"
            | "btw/model"
            | "btw/set_model"
            | "btw/close"
            | "turn/approve"
    )
}

pub(super) async fn handle(server: &Arc<Server>, method: &str, params: Value) -> Reply {
    match method {
        "turn/approve" => approve(server, params).await,
        "btw/open" => open(server, params).await,
        "btw/ask" => ask(server, params).await,
        "btw/stop" => stop(server, params).await,
        "btw/share" => share(server, params).await,
        "btw/model" | "btw/set_model" => set_model(server, params).await,
        "btw/close" => close(server, params).await,
        _ => Err(internal(format!("unhandled btw method {method}"))),
    }
}

fn check_approval_turn(
    projection: &Projection,
    approval_id: &ApprovalId,
    provided: &TurnId,
) -> Result<(), rpc::Error> {
    let Some(expected) = projection.pending_approval_turn(approval_id) else {
        return Err(invalid(format!(
            "approval {} is no longer pending (turn {})",
            approval_id.0, provided.0
        )));
    };
    if expected != Some(provided) {
        let expected = expected.map_or("none", |turn| turn.0.as_str());
        return Err(invalid(format!(
            "approval {} belongs to turn {expected}, not {}",
            approval_id.0, provided.0
        )));
    }
    Ok(())
}

async fn approve(server: &Server, params: Value) -> Reply {
    let p: ApprovalParams = parse(params)?;
    if let Some(provided) = &p.turn_id {
        let live = server.live(&p.thread_id)?;
        check_approval_turn(&lock(&live.projection), &p.approval_id, provided)?;
    }
    server
        .submit(
            &p.thread_id,
            Op::ApprovalResponse {
                approval_id: p.approval_id,
                turn_id: p.turn_id,
                decision: p.decision,
            },
        )
        .await
        .and_then(value)
}

async fn open(server: &Server, params: Value) -> Reply {
    let p: BtwOpenParams = parse(params)?;
    let out = call_btw(server, &p.thread_id, BtwRpcOp::Open { create: p.create }).await?;
    value(out.view)
}

async fn ask(server: &Server, params: Value) -> Reply {
    let p: BtwAskParams = parse(params)?;
    let (live, expected_epoch) = server.live_with_epoch(&p.thread_id)?;
    if !lock(&live.projection).has_command("btw") {
        return Err(invalid("btw module is disabled"));
    }
    let out = ask_with_normalizer(
        server,
        &p.thread_id,
        live,
        expected_epoch,
        p.content,
        super::media::normalize_input_content,
    )
    .await?;
    require_view(out.view).and_then(value)
}

async fn ask_with_normalizer<F, Fut>(
    server: &Server,
    thread_id: &ThreadId,
    live: Arc<Live>,
    expected_epoch: SessionEpoch,
    content: Vec<InputContent>,
    normalize: F,
) -> Result<ResolvedBtw, rpc::Error>
where
    F: FnOnce(Vec<InputContent>, CancellationToken) -> Fut,
    Fut: std::future::Future<Output = Result<Vec<InputContent>, rpc::Error>>,
{
    let content = normalize(content, live.shutdown.child_token()).await?;
    call_btw_on(
        server,
        thread_id,
        live,
        Some(expected_epoch),
        BtwRpcOp::Ask { content },
    )
    .await
}

async fn stop(server: &Server, params: Value) -> Reply {
    let p: ThreadParams = parse(params)?;
    let out = call_btw(server, &p.thread_id, BtwRpcOp::Stop).await?;
    let view = if out.settled {
        lock(&out.live.projection).btw_view()
    } else {
        out.view
    };
    value(view)
}

async fn share(server: &Server, params: Value) -> Reply {
    let p: ThreadParams = parse(params)?;
    let out = call_btw(server, &p.thread_id, BtwRpcOp::Share).await?;
    require_view(out.view).and_then(value)
}

async fn set_model(server: &Server, params: Value) -> Reply {
    let p: BtwModelParams = parse(params)?;
    let out = call_btw(
        server,
        &p.thread_id,
        BtwRpcOp::Model {
            model: p.model,
            thinking: p.thinking,
        },
    )
    .await?;
    require_view(out.view).and_then(value)
}

async fn close(server: &Server, params: Value) -> Reply {
    let p: ThreadParams = parse(params)?;
    call_btw(server, &p.thread_id, BtwRpcOp::Close).await?;
    Ok(Value::Null)
}

fn require_view(view: Option<BtwView>) -> Result<BtwView, rpc::Error> {
    view.ok_or_else(|| internal("missing side conversation view"))
}

fn map_error(error: BtwRpcError) -> rpc::Error {
    if error.invalid {
        invalid(error.message)
    } else {
        internal(error.message)
    }
}

struct ResolvedBtw {
    live: Arc<Live>,
    view: Option<BtwView>,
    settled: bool,
}

async fn call_btw(
    server: &Server,
    thread_id: &ThreadId,
    op: BtwRpcOp,
) -> Result<ResolvedBtw, rpc::Error> {
    let live = server.live(thread_id)?;
    call_btw_on(server, thread_id, live, None, op).await
}

async fn call_btw_on(
    server: &Server,
    thread_id: &ThreadId,
    live: Arc<Live>,
    expected_epoch: Option<SessionEpoch>,
    op: BtwRpcOp,
) -> Result<ResolvedBtw, rpc::Error> {
    if !lock(&live.projection).has_command("btw") {
        return Err(invalid("btw module is disabled"));
    }
    let (data, ticket) = prepare_rpc(op);
    let sub_id = server
        .submit_tracked(
            thread_id,
            &live,
            expected_epoch,
            Op::CommandInput {
                name: "btw".into(),
                data,
            },
        )
        .await?;
    let received = tokio::select! {
        biased;
        res = ticket.recv() => res,
        _ = live.shutdown.cancelled() => Err(BtwRpcError {
            invalid: false,
            message: "session ended".into(),
        }),
    };
    let outcome = match received {
        Ok(outcome) => outcome,
        Err(error) => {
            lock(&live.projection).untrack_submission(&sub_id);
            return Err(map_error(error));
        }
    };
    sync_btw_submission(&live, &sub_id, outcome.emitted).await?;
    let settled = await_btw_settle(&live, outcome.settle).await?;
    Ok(ResolvedBtw {
        live,
        view: outcome.view,
        settled,
    })
}

pub(super) async fn sync_btw_submission(
    live: &Live,
    sub_id: &tiechui_protocol::SubmissionId,
    emitted: u32,
) -> Result<(), rpc::Error> {
    let target = live.state.watermark();
    let sync = if emitted > 0 {
        wait_projection(live, |p| p.submission_ready(sub_id, emitted, target)).await
    } else {
        Ok(())
    };
    lock(&live.projection).untrack_submission(sub_id);
    sync
}

async fn await_btw_settle(
    live: &Live,
    settle: Option<tokio::sync::watch::Receiver<bool>>,
) -> Result<bool, rpc::Error> {
    let Some(mut settle) = settle else {
        return Ok(false);
    };
    let _ = settle.wait_for(|done| *done).await;
    wait_projection(live, |p| !p.side_busy()).await?;
    Ok(true)
}

async fn wait_projection(
    live: &Live,
    mut ready: impl FnMut(&Projection) -> bool,
) -> Result<(), rpc::Error> {
    loop {
        let notified = live.applied.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if ready(&lock(&live.projection)) {
            return Ok(());
        }
        if live.shutdown.is_cancelled() {
            return Err(internal("session ended"));
        }
        tokio::select! {
            biased;
            _ = live.shutdown.cancelled() => return Err(internal("session ended")),
            () = &mut notified => {}
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use std::sync::Mutex;

    use tokio::sync::{Notify, mpsc, watch};

    use super::*;

    const PNG_1X1_B64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg==";

    #[tokio::test]
    async fn btw_ask_rejects_stale_image_on_branch_switch_or_live_reload() {
        let home = tempfile::tempdir().unwrap();
        let server = Arc::new(Server::new(home.path().to_owned()));
        let thread = ThreadId("btw-race".into());

        let (tx, mut rx) = mpsc::channel(4);
        let projection = Arc::new(Mutex::new(Projection::default()));
        lock(&projection).set_epoch(SessionEpoch(1));
        let (_, started) = watch::channel(Some(SessionEpoch(1)));
        let live = Live::native_for_test(
            home.path().join("s.jsonl"),
            home.path().to_path_buf(),
            tx,
            projection.clone(),
            started,
        );
        lock(&server.sessions).insert(thread.clone(), live.clone());

        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let (captured_live, captured_epoch) = server.live_with_epoch(&thread).unwrap();

        let server_task = server.clone();
        let thread_task = thread.clone();
        let entered_task = entered.clone();
        let release_task = release.clone();
        let content = vec![InputContent::Image {
            mime_type: "image/png".into(),
            data: PNG_1X1_B64.into(),
        }];
        let handle = tokio::spawn(async move {
            ask_with_normalizer(
                &server_task,
                &thread_task,
                captured_live,
                captured_epoch,
                content,
                move |content, cancel| async move {
                    entered_task.notify_one();
                    release_task.notified().await;
                    super::super::media::normalize_input_content(content, cancel).await
                },
            )
            .await
        });

        entered.notified().await;
        lock(&projection).set_epoch(SessionEpoch(2));
        release.notify_one();

        let err = match handle.await.unwrap() {
            Ok(_) => panic!("expected stale epoch error"),
            Err(err) => err,
        };
        assert_eq!(err.code, -32602);
        assert!(err.message.contains("epoch"), "{}", err.message);
        assert!(rx.try_recv().is_err());

        // Reload swaps Live in server.sessions while btw/ask is normalizing.
        let (tx_new, mut rx_new) = mpsc::channel(4);
        let proj_new = Arc::new(Mutex::new(Projection::default()));
        lock(&proj_new).set_epoch(SessionEpoch(2));
        let (_, started_new) = watch::channel(Some(SessionEpoch(2)));
        let live_new = Live::native_for_test(
            home.path().join("s.jsonl"),
            home.path().to_path_buf(),
            tx_new,
            proj_new,
            started_new,
        );

        let entered2 = Arc::new(Notify::new());
        let release2 = Arc::new(Notify::new());
        let (captured_live2, captured_epoch2) = server.live_with_epoch(&thread).unwrap();
        let server_task2 = server.clone();
        let thread_task2 = thread.clone();
        let entered_task2 = entered2.clone();
        let release_task2 = release2.clone();
        let content2 = vec![InputContent::Image {
            mime_type: "image/png".into(),
            data: PNG_1X1_B64.into(),
        }];
        let handle2 = tokio::spawn(async move {
            ask_with_normalizer(
                &server_task2,
                &thread_task2,
                captured_live2,
                captured_epoch2,
                content2,
                move |content, cancel| async move {
                    entered_task2.notify_one();
                    release_task2.notified().await;
                    super::super::media::normalize_input_content(content, cancel).await
                },
            )
            .await
        });

        entered2.notified().await;
        lock(&server.sessions).insert(thread.clone(), live_new);
        release2.notify_one();

        let err2 = match handle2.await.unwrap() {
            Ok(_) => panic!("expected live changed error"),
            Err(err) => err,
        };
        assert!(err2.message.contains("changed"), "{}", err2.message);
        assert!(rx.try_recv().is_err());
        assert!(rx_new.try_recv().is_err());
    }

    #[tokio::test]
    async fn btw_ask_returns_epoch_error_without_hanging_when_actor_rejects_after_precheck() {
        let home = tempfile::tempdir().unwrap();
        let server = Arc::new(Server::new(home.path().to_owned()));
        let thread = ThreadId("btw-actor-race".into());

        let (tx, mut rx) = mpsc::channel(4);
        let (bus, _events_rx, state) = tiechui_core::EventBus::new_with_receipts(16);
        let projection = Arc::new(Mutex::new(Projection::default()));
        lock(&projection).set_epoch(SessionEpoch(1));
        let (_, started) = watch::channel(Some(SessionEpoch(1)));
        let live = Live::native_with_state_for_test(
            home.path().join("s.jsonl"),
            home.path().to_path_buf(),
            tx,
            state,
            projection,
            started,
        );
        lock(&server.sessions).insert(thread.clone(), live);

        let actor = tokio::spawn(async move {
            let sub = rx.recv().await.unwrap();
            assert_eq!(sub.epoch, SessionEpoch(1));
            bus.resolve_receipt(&sub.id, tiechui_core::SubmissionReceipt::EpochMismatch);
        });

        let (captured_live, captured_epoch) = server.live_with_epoch(&thread).unwrap();
        let res = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            ask_with_normalizer(
                &server,
                &thread,
                captured_live,
                captured_epoch,
                vec![InputContent::Image {
                    mime_type: "image/png".into(),
                    data: PNG_1X1_B64.into(),
                }],
                super::super::media::normalize_input_content,
            ),
        )
        .await
        .expect("btw/ask must not hang when actor rejects stale epoch");
        actor.await.unwrap();
        let err = match res {
            Ok(_) => panic!("expected stale epoch error"),
            Err(err) => err,
        };
        assert_eq!(err.code, -32602);
        assert!(err.message.contains("epoch"), "{}", err.message);
    }

    #[tokio::test]
    async fn btw_ask_returns_invalid_without_hanging_when_modal_command_rejects_submission() {
        let home = tempfile::tempdir().unwrap();
        let server = Arc::new(Server::new(home.path().to_owned()));
        let thread = ThreadId("btw-modal-rejected".into());

        let (tx, mut rx) = mpsc::channel(4);
        let (bus, _events_rx, state) = tiechui_core::EventBus::new_with_receipts(16);
        let projection = Arc::new(Mutex::new(Projection::default()));
        lock(&projection).set_epoch(SessionEpoch(1));
        let (_, started) = watch::channel(Some(SessionEpoch(1)));
        let live = Live::native_with_state_for_test(
            home.path().join("s.jsonl"),
            home.path().to_path_buf(),
            tx,
            state,
            projection,
            started,
        );
        lock(&server.sessions).insert(thread.clone(), live);

        const BLOCKED: &str =
            "Finish or cancel the open command before sending input or changing the session.";
        let actor = tokio::spawn(async move {
            let sub = rx.recv().await.unwrap();
            assert_eq!(sub.epoch, SessionEpoch(1));
            bus.resolve_receipt(&sub.id, tiechui_core::SubmissionReceipt::Rejected(BLOCKED));
        });

        let (captured_live, captured_epoch) = server.live_with_epoch(&thread).unwrap();
        let res = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            ask_with_normalizer(
                &server,
                &thread,
                captured_live,
                captured_epoch,
                vec![InputContent::Image {
                    mime_type: "image/png".into(),
                    data: PNG_1X1_B64.into(),
                }],
                super::super::media::normalize_input_content,
            ),
        )
        .await
        .expect("btw/ask must not hang when modal command rejects CommandInput");
        actor.await.unwrap();
        let err = match res {
            Ok(_) => panic!("expected modal command rejection error"),
            Err(err) => err,
        };
        assert_eq!(err.code, -32602);
        assert!(err.message.contains("open command"), "{}", err.message);
    }
}
