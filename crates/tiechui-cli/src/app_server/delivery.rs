use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tiechui_core::{SessionProjection, SubmissionReceipt};
use tiechui_protocol::{
    DERIVED_TURN_KIND, Event, EventKind, InputContent, InputDelivery, Item, KnownItem,
    NOTIFICATION_KIND, Op, QueuedInput, QueuedInputState, SessionEpoch, SteeringMode, SubmissionId,
    Turn, TurnId,
};

use super::projection::Projection;
use super::{Live, Server, lock};

const STEER_WAIT_DEFAULT: Duration = Duration::from_secs(5);
const STEER_WAIT_ENV: &str = "CHUI_SESSION_STEER_WAIT_MS";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Delivered {
    Sent,
    Steered,
    Queued,
    Interrupted,
}

impl Delivered {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Sent => "sent",
            Self::Steered => "steered",
            Self::Queued => "queued",
            Self::Interrupted => "interrupted",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct DeliveryReport {
    pub(super) delivered: Delivered,
    pub(super) pending: bool,
    pub(super) submission_id: SubmissionId,
    pub(super) client_id: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Placement {
    NotFound,
    OpenedTurn,
    JoinedTurn,
    SteeringPending,
    SteeringQueued { paused: bool },
    FollowUpQueued,
    FollowUpSending,
}

enum WaitStep {
    Done(Delivered, bool),
    PendingSteer,
    Waiting,
    Failed(String),
}

struct DispatchParams<'a> {
    epoch: SessionEpoch,
    delivery: InputDelivery,
    active_before: Option<&'a TurnId>,
    interrupted_turn: bool,
    wait: Duration,
}

struct TrackGuard<'a> {
    live: &'a Live,
    id: SubmissionId,
}

impl Drop for TrackGuard<'_> {
    fn drop(&mut self) {
        lock(&self.live.projection).untrack_submission(&self.id);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ClientIdLocation {
    Completed,
    Active,
    Queued,
    Absent,
}

pub(super) struct SendPayload {
    pub(super) text: String,
    pub(super) client_id: String,
}

impl SendPayload {
    pub(super) fn caller_prefix(caller_id: &str) -> String {
        format!("send-{caller_id}-")
    }

    pub(super) fn for_caller(caller_id: &str, text: String) -> Self {
        Self {
            text,
            client_id: format!(
                "{}{}",
                Self::caller_prefix(caller_id),
                tiechui_session::new_id()
            ),
        }
    }
}

impl From<String> for SendPayload {
    fn from(text: String) -> Self {
        Self {
            text,
            client_id: format!("send-{}", tiechui_session::new_id()),
        }
    }
}

impl From<&str> for SendPayload {
    fn from(text: &str) -> Self {
        Self::from(text.to_owned())
    }
}

pub(super) fn locate_client_id(core: &SessionProjection, client_id: &str) -> ClientIdLocation {
    if classify_in_completed(core.completed_turns(), client_id, None).is_some() {
        ClientIdLocation::Completed
    } else if classify_in_active(core.open_turn_events(), client_id, None).is_some() {
        ClientIdLocation::Active
    } else if classify_in_queue(core.queue_state(), client_id) != Placement::NotFound {
        ClientIdLocation::Queued
    } else {
        ClientIdLocation::Absent
    }
}

pub(super) async fn send_text(
    server: &Arc<Server>,
    live: &Arc<Live>,
    payload: SendPayload,
    interrupt: bool,
) -> Result<DeliveryReport, String> {
    let wait = tiechui_runtime::overridable(STEER_WAIT_DEFAULT, STEER_WAIT_ENV);
    let (epoch, active_before, was_paused) = read_pre_send_state(live)?;
    if interrupt && let Some(turn_id) = active_before {
        let server = Arc::clone(server);
        let live = Arc::clone(live);
        return tokio::spawn(async move {
            send_after_interrupt(&server, &live, epoch, turn_id, was_paused, payload, wait).await
        })
        .await
        .map_err(|err| format!("interrupt delivery task failed: {err}"))?;
    }
    if active_before.is_none() {
        live.wait_for_end_snapshots().await;
    }
    let (epoch, active_before, _) = read_pre_send_state(live)?;
    let delivery = choose_delivery(live, active_before.as_ref());
    let params = DispatchParams {
        epoch,
        delivery,
        active_before: active_before.as_ref(),
        interrupted_turn: false,
        wait,
    };
    submit_and_observe(server, live, payload, &params).await
}

fn choose_delivery(live: &Live, active_before: Option<&TurnId>) -> InputDelivery {
    if active_before.is_some() && live.capabilities.steering == SteeringMode::Inject {
        InputDelivery::Steer
    } else {
        InputDelivery::FollowUp
    }
}

fn read_pre_send_state(live: &Live) -> Result<(SessionEpoch, Option<TurnId>, bool), String> {
    check_live_open(live)?;
    let proj = lock(&live.projection);
    let core = proj.core();
    Ok((
        proj.epoch(),
        active_turn_id(core).cloned(),
        core.queue_state().2,
    ))
}

fn check_live_open(live: &Live) -> Result<(), String> {
    if live.shutdown.is_cancelled() || lock(&live.pump_exit).is_some() {
        return Err("session ended".into());
    }
    Ok(())
}

async fn send_after_interrupt(
    server: &Server,
    live: &Arc<Live>,
    epoch: SessionEpoch,
    turn_id: TurnId,
    was_paused: bool,
    payload: SendPayload,
    wait: Duration,
) -> Result<DeliveryReport, String> {
    let mut paused_by_us = false;
    if !was_paused {
        server
            .submit_with_receipt(live, epoch, Op::SetQueuePaused { paused: true }, false)
            .await
            .map_err(|err| err.message)?;
        paused_by_us = true;
    }
    let result = interrupt_and_send(server, live, epoch, turn_id, payload, wait).await;
    if paused_by_us {
        restore_queue_pause(server, live, epoch).await;
    }
    result
}

async fn interrupt_and_send(
    server: &Server,
    live: &Arc<Live>,
    epoch: SessionEpoch,
    turn_id: TurnId,
    payload: SendPayload,
    wait: Duration,
) -> Result<DeliveryReport, String> {
    server
        .submit_with_receipt(
            live,
            epoch,
            Op::Interrupt {
                turn_id: turn_id.clone(),
            },
            false,
        )
        .await
        .map_err(|err| err.message)?;
    wait_turn_ended(live, epoch, &turn_id).await?;
    live.wait_for_end_snapshots().await;
    let params = DispatchParams {
        epoch,
        delivery: InputDelivery::Steer,
        active_before: None,
        interrupted_turn: true,
        wait,
    };
    submit_and_observe(server, live, payload, &params).await
}

async fn restore_queue_pause(server: &Server, live: &Arc<Live>, epoch: SessionEpoch) {
    let should_unpause = check_live_open(live).is_ok() && {
        let proj = lock(&live.projection);
        proj.epoch() == epoch && proj.core().queue_state().2
    };
    if should_unpause {
        let _ = server
            .submit_with_receipt(live, epoch, Op::SetQueuePaused { paused: false }, false)
            .await;
    }
}

async fn wait_turn_ended(
    live: &Live,
    expected_epoch: SessionEpoch,
    turn_id: &TurnId,
) -> Result<(), String> {
    loop {
        let notified = live.applied.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if turn_ended_check(live, expected_epoch, turn_id)? {
            return Ok(());
        }
        tokio::select! {
            biased;
            _ = live.shutdown.cancelled() => return Err("session ended".into()),
            () = &mut notified => {}
        }
    }
}

fn turn_ended_check(
    live: &Live,
    expected_epoch: SessionEpoch,
    turn_id: &TurnId,
) -> Result<bool, String> {
    check_live_open(live)?;
    let proj = lock(&live.projection);
    if proj.epoch() != expected_epoch {
        return Err("session epoch changed while interrupting turn".into());
    }
    Ok(active_turn_id(proj.core()) != Some(turn_id))
}

struct ObserveContext<'a> {
    params: &'a DispatchParams<'a>,
    submission_id: &'a SubmissionId,
    client_id: &'a str,
    receipt: Option<SubmissionReceipt>,
}

async fn submit_and_observe(
    server: &Server,
    live: &Arc<Live>,
    payload: SendPayload,
    params: &DispatchParams<'_>,
) -> Result<DeliveryReport, String> {
    let SendPayload { text, client_id } = payload;
    let op = Op::UserInput {
        content: vec![InputContent::Text { text }],
        delivery: params.delivery,
        client_id: Some(client_id.clone()),
    };
    let (submission_id, receipt) = server
        .submit_with_receipt(live, params.epoch, op, true)
        .await
        .map_err(|err| err.message)?;
    let _guard = TrackGuard {
        live,
        id: submission_id.clone(),
    };
    let ctx = ObserveContext {
        params,
        submission_id: &submission_id,
        client_id: &client_id,
        receipt,
    };
    let (delivered, pending) = wait_delivery_outcome(live, &ctx).await?;
    Ok(DeliveryReport {
        delivered,
        pending,
        submission_id,
        client_id,
    })
}

async fn wait_delivery_outcome(
    live: &Live,
    ctx: &ObserveContext<'_>,
) -> Result<(Delivered, bool), String> {
    let deadline = tokio::time::Instant::now() + ctx.params.wait;
    loop {
        let notified = live.applied.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        let pending_steer = match inspect_wait_step(live, ctx) {
            WaitStep::Done(delivered, pending) => return Ok((delivered, pending)),
            WaitStep::Failed(message) => return Err(message),
            WaitStep::PendingSteer => true,
            WaitStep::Waiting => false,
        };
        if tokio::time::Instant::now() >= deadline {
            return Ok(timeout_outcome(ctx, pending_steer));
        }
        wait_next_projection_or_deadline(live, &mut notified, deadline).await?;
    }
}

async fn wait_next_projection_or_deadline(
    live: &Live,
    notified: &mut std::pin::Pin<&mut tokio::sync::futures::Notified<'_>>,
    deadline: tokio::time::Instant,
) -> Result<(), String> {
    tokio::select! {
        biased;
        _ = live.shutdown.cancelled() => Err("session ended".into()),
        () = notified => Ok(()),
        () = tokio::time::sleep_until(deadline) => Ok(()),
    }
}

fn timeout_outcome(ctx: &ObserveContext<'_>, pending_steer: bool) -> (Delivered, bool) {
    if pending_steer
        || (ctx.params.delivery == InputDelivery::Steer
            && ctx.params.active_before.is_some()
            && ctx.receipt != Some(SubmissionReceipt::Accepted))
    {
        (Delivered::Steered, true)
    } else {
        (
            resolve_opened_turn(ctx.receipt, ctx.params.interrupted_turn),
            false,
        )
    }
}

fn inspect_wait_step(live: &Live, ctx: &ObserveContext<'_>) -> WaitStep {
    if let Err(err) = check_live_open(live) {
        return WaitStep::Failed(err);
    }
    let proj = lock(&live.projection);
    if proj.epoch() != ctx.params.epoch {
        return WaitStep::Failed("session epoch changed while sending message".into());
    }
    let placement = classify_client_id(proj.core(), ctx.client_id, ctx.params.active_before);
    if let Some((delivered, pending)) =
        resolve_placement(placement, ctx.receipt, ctx.params.interrupted_turn)
    {
        return WaitStep::Done(delivered, pending);
    }
    if placement == Placement::SteeringPending {
        return WaitStep::PendingSteer;
    }
    if let Some(err) = rejected_submission_error(&proj, ctx.submission_id) {
        return WaitStep::Failed(err);
    }
    WaitStep::Waiting
}

fn rejected_submission_error(proj: &Projection, submission_id: &SubmissionId) -> Option<String> {
    if active_turn_id(proj.core()).is_some() {
        return None;
    }
    proj.tracked_submission_error(submission_id)
        .map(str::to_owned)
}

fn resolve_opened_turn(receipt: Option<SubmissionReceipt>, interrupted_turn: bool) -> Delivered {
    if receipt == Some(SubmissionReceipt::QueueApplied) {
        Delivered::Queued
    } else if interrupted_turn {
        Delivered::Interrupted
    } else {
        Delivered::Sent
    }
}

fn resolve_placement(
    placement: Placement,
    receipt: Option<SubmissionReceipt>,
    interrupted_turn: bool,
) -> Option<(Delivered, bool)> {
    match placement {
        Placement::OpenedTurn => Some((resolve_opened_turn(receipt, interrupted_turn), false)),
        Placement::JoinedTurn | Placement::SteeringQueued { paused: false } => {
            Some((Delivered::Steered, false))
        }
        Placement::SteeringQueued { paused: true }
        | Placement::FollowUpQueued
        | Placement::FollowUpSending => Some((Delivered::Queued, false)),
        Placement::SteeringPending | Placement::NotFound => None,
    }
}

pub(super) fn active_turn_id(core: &SessionProjection) -> Option<&TurnId> {
    core.open_turn_events()
        .iter()
        .find_map(|event| match &event.event {
            EventKind::TurnStarted { turn } => Some(&turn.id),
            _ => None,
        })
}

fn classify_client_id(
    core: &SessionProjection,
    client_id: &str,
    active_before: Option<&TurnId>,
) -> Placement {
    classify_in_completed(core.completed_turns(), client_id, active_before)
        .or_else(|| classify_in_active(core.open_turn_events(), client_id, active_before))
        .unwrap_or_else(|| classify_in_queue(core.queue_state(), client_id))
}

fn is_prior_turn_opener(item: &Item) -> bool {
    matches!(item, Item::Known(KnownItem::UserMessage { .. }))
        || matches!(
            item,
            Item::Custom { kind, .. }
                if kind == DERIVED_TURN_KIND || kind == NOTIFICATION_KIND
        )
}

fn matches_client_id(item: &Item, client_id: &str) -> bool {
    matches!(
        item,
        Item::Known(KnownItem::UserMessage {
            client_id: Some(id),
            ..
        }) if id == client_id
    )
}

fn classify_in_items<'a>(
    items: impl IntoIterator<Item = &'a Item>,
    turn_id: &TurnId,
    client_id: &str,
    active_before: Option<&TurnId>,
) -> Option<Placement> {
    let mut prior_opener = false;
    for item in items {
        if matches_client_id(item, client_id) {
            let joined = prior_opener || active_before == Some(turn_id);
            return Some(if joined {
                Placement::JoinedTurn
            } else {
                Placement::OpenedTurn
            });
        }
        if is_prior_turn_opener(item) {
            prior_opener = true;
        }
    }
    None
}

fn classify_in_completed(
    turns: &[Turn],
    client_id: &str,
    active_before: Option<&TurnId>,
) -> Option<Placement> {
    for turn in turns.iter().rev() {
        if let Some(placement) = classify_in_items(&turn.items, &turn.id, client_id, active_before)
        {
            return Some(placement);
        }
    }
    None
}

fn classify_in_active(
    events: &[Event],
    client_id: &str,
    active_before: Option<&TurnId>,
) -> Option<Placement> {
    let active_turn = events.iter().find_map(|event| match &event.event {
        EventKind::TurnStarted { turn } => Some(turn),
        _ => None,
    })?;
    let items =
        active_turn
            .items
            .iter()
            .chain(events.iter().filter_map(|event| match &event.event {
                EventKind::ItemStarted { turn_id, item }
                | EventKind::ItemCompleted { turn_id, item }
                    if turn_id == &active_turn.id =>
                {
                    Some(item)
                }
                _ => None,
            }));
    classify_in_items(items, &active_turn.id, client_id, active_before)
}

fn find_queued<'a>(entries: &'a [QueuedInput], client_id: &str) -> Option<&'a QueuedInput> {
    entries
        .iter()
        .find(|entry| entry.client_id.as_deref() == Some(client_id))
}

fn classify_steering_entry(entry: &QueuedInput, paused: bool) -> Placement {
    match entry.state {
        QueuedInputState::Sending => Placement::SteeringPending,
        QueuedInputState::Queued => Placement::SteeringQueued { paused },
    }
}

fn classify_follow_up_entry(entry: &QueuedInput) -> Placement {
    match entry.state {
        QueuedInputState::Queued => Placement::FollowUpQueued,
        QueuedInputState::Sending => Placement::FollowUpSending,
    }
}

fn classify_in_queue(
    (steering, follow_up, paused): (&[QueuedInput], &[QueuedInput], bool),
    client_id: &str,
) -> Placement {
    if let Some(entry) = find_queued(steering, client_id) {
        return classify_steering_entry(entry, paused);
    }
    if let Some(entry) = find_queued(follow_up, client_id) {
        return classify_follow_up_entry(entry);
    }
    Placement::NotFound
}

#[cfg(test)]
pub(super) mod tests {
    use std::collections::{BTreeMap, VecDeque};
    use std::fs;
    use std::path::Path;
    #[cfg(feature = "fake-runtime")]
    use std::path::PathBuf;
    use std::sync::Mutex;
    #[cfg(all(unix, feature = "workspace", feature = "fake-runtime"))]
    use std::time::Instant;

    use futures::stream::BoxStream;
    #[cfg(feature = "fake-runtime")]
    use serde_json::Value;
    use serde_json::json;
    #[cfg(feature = "fake-runtime")]
    use tiechui_core::EventBus;
    use tiechui_core::{BoundedRetry, SessionActor, SessionConfig};
    use tiechui_model::{ModelCapabilities, ModelId, ModelRequest, StopReason, StreamEvent, Usage};
    use tiechui_module_api::Registry as ModuleRegistry;
    use tiechui_protocol::app::LiveState;
    #[cfg(feature = "fake-runtime")]
    use tiechui_protocol::{ApprovalDecision, ApprovalId, Thread, TurnStatus};
    use tiechui_protocol::{
        DEFAULT_RUNTIME, EventKind, InputContent, InputDelivery, Item, KnownItem, Op,
        QueuePauseReason, RuntimeCapabilities, SessionEpoch, SubmissionId, ThreadId, Turn,
    };
    use tiechui_providers::{ErrorKind, ModelProvider, ProviderError};
    use tiechui_session::{ModelRef, SessionStore};
    use tokio::sync::Notify;
    use tokio_util::sync::CancellationToken;

    use super::*;
    use crate::app_server::bot_sessions::fold_snapshot_events;
    #[cfg(feature = "fake-runtime")]
    use crate::app_server::bot_sessions::live_state_name;
    use crate::app_server::{AttachHolder, Attached, wait_projection};

    #[cfg(all(unix, feature = "workspace", feature = "fake-runtime"))]
    use crate::app_server::bot_sessions::bot_permission_tests::{
        codex_handshake_steps, codex_turn_done, codex_turn_start, install_fake_agy,
        install_fake_codex_script, open_live_with_mode, write_test_home,
    };

    #[test]
    fn session_delivery_json_contract() {
        for (variant, expected) in [
            (Delivered::Sent, "sent"),
            (Delivered::Steered, "steered"),
            (Delivered::Queued, "queued"),
            (Delivered::Interrupted, "interrupted"),
        ] {
            assert_eq!(serde_json::to_value(variant).unwrap(), json!(expected));
            assert_eq!(variant.as_str(), expected);
        }
        let report = DeliveryReport {
            delivered: Delivered::Steered,
            pending: true,
            submission_id: SubmissionId("sub-1".into()),
            client_id: "send-1".into(),
        };
        assert_eq!(
            serde_json::to_value(&report).unwrap(),
            json!({
                "delivered": "steered",
                "pending": true,
                "submission_id": "sub-1",
                "client_id": "send-1"
            })
        );
    }

    fn queue_snapshot_of(proj: &Projection) -> (Vec<String>, bool, Option<QueuePauseReason>) {
        let events = proj.core().snapshot();
        events
            .iter()
            .rev()
            .find_map(|event| match &event.event {
                EventKind::QueueUpdated {
                    follow_up,
                    paused,
                    pause_reason,
                    ..
                } => Some((
                    follow_up.iter().map(queued_text).collect(),
                    *paused,
                    *pause_reason,
                )),
                _ => None,
            })
            .unwrap_or_default()
    }

    fn queue_snapshot(live: &Live) -> (Vec<String>, bool, Option<QueuePauseReason>) {
        queue_snapshot_of(&lock(&live.projection))
    }

    fn queued_text(input: &QueuedInput) -> String {
        input_texts(&input.content)
    }

    fn input_texts(content: &[InputContent]) -> String {
        content
            .iter()
            .filter_map(|part| match part {
                InputContent::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn turn_user_texts(turn: &Turn) -> Vec<String> {
        turn.items
            .iter()
            .filter_map(|item| match item {
                Item::Known(KnownItem::UserMessage { content, .. }) => Some(input_texts(content)),
                _ => None,
            })
            .collect()
    }

    fn completed_turns(live: &Live) -> Vec<Turn> {
        fold_snapshot_events(&lock(&live.projection).snapshot()).turns
    }

    #[cfg(feature = "fake-runtime")]
    fn first_pending_approval(live: &Live) -> Option<ApprovalId> {
        let events = lock(&live.projection).core().snapshot();
        events.iter().find_map(|event| match &event.event {
            EventKind::ApprovalRequested { approval_id, .. } => Some(approval_id.clone()),
            _ => None,
        })
    }

    #[cfg(feature = "fake-runtime")]
    pub(in crate::app_server) async fn allow_next_approval(
        server: &Server,
        tid: &ThreadId,
        live: &Live,
    ) {
        wait_projection(live, |p| p.has_pending_approval())
            .await
            .unwrap();
        let approval_id = first_pending_approval(live).unwrap();
        server
            .submit(
                tid,
                Op::ApprovalResponse {
                    approval_id,
                    turn_id: None,
                    decision: ApprovalDecision::AllowOnce,
                },
            )
            .await
            .unwrap();
    }

    async fn wait_idle_with_turns(live: &Live, count: usize) {
        wait_projection(live, |p| {
            p.state() == LiveState::Idle && fold_snapshot_events(&p.snapshot()).turns.len() >= count
        })
        .await
        .unwrap();
    }

    async fn assert_turn_failed_send_opens_turn(
        server: &Arc<Server>,
        live: &Arc<Live>,
        text: &str,
    ) {
        wait_projection(live, |p| {
            p.state() != LiveState::Running
                && queue_snapshot_of(p).2 == Some(QueuePauseReason::TurnFailed)
        })
        .await
        .unwrap();
        let after_fail = send_text(server, live, text.into(), false).await.unwrap();
        assert_eq!(after_fail.delivered, Delivered::Sent);
        assert!(!after_fail.pending);
        wait_idle_with_turns(live, 2).await;
        assert_eq!(turn_user_texts(&completed_turns(live)[1]), vec![text]);
    }

    #[cfg(feature = "fake-runtime")]
    async fn wait_running(live: &Live) {
        wait_projection(live, |p| p.state() == LiveState::Running)
            .await
            .unwrap();
    }

    pub(in crate::app_server) async fn submit_follow_up(
        server: &Server,
        thread: &ThreadId,
        text: &str,
    ) {
        server
            .submit(
                thread,
                Op::UserInput {
                    content: vec![InputContent::Text { text: text.into() }],
                    delivery: InputDelivery::FollowUp,
                    client_id: None,
                },
            )
            .await
            .unwrap();
    }

    #[cfg(all(unix, feature = "workspace", feature = "fake-runtime"))]
    pub(in crate::app_server) fn setup_bin_env(root: &Path, home: &Path) -> (PathBuf, PathBuf) {
        let (proj, bin) = (root.join("proj"), root.join("bin"));
        fs::create_dir_all(&proj).unwrap();
        fs::create_dir_all(&bin).unwrap();
        write_test_home(home, Some("rules"));
        (proj, bin)
    }

    #[cfg(all(unix, feature = "workspace", feature = "fake-runtime"))]
    pub(in crate::app_server) fn server_with_bin(home: &Path, bin: &Path) -> Arc<Server> {
        let search = std::env::join_paths([bin, Path::new("/usr/bin"), Path::new("/bin")]).unwrap();
        Server::with_runtimes(
            home.to_path_buf(),
            Arc::new(tiechui_runtime::Registry::builtin(
                tiechui_runtime::Launch { path: Some(search) },
            )),
        )
    }

    #[cfg(all(unix, feature = "workspace", feature = "fake-runtime"))]
    fn codex_steer_case_steps(thread: &str, accept: bool) -> Vec<Value> {
        let mut steps = codex_handshake_steps(thread);
        steps.extend(codex_turn_start(thread, "first", "turn-1"));
        steps.push(json!({"expect": {"method": "turn/steer", "params": {
            "threadId": thread,
            "expectedTurnId": "turn-1",
            "input": [{"type": "text", "text": "steer-msg"}]
        }}}));
        if accept {
            steps.push(json!({"emit": {"id": "$id", "result": {"turnId": "turn-1"}}}));
            steps.push(codex_turn_done(thread, "turn-1"));
        } else {
            steps.push(json!({"emit": {"id": "$id", "error": {"code": -32600, "message": "turn is not steerable"}}}));
            steps.push(codex_turn_done(thread, "turn-1"));
            steps.extend(codex_turn_start(thread, "steer-msg", "turn-2"));
            steps.push(codex_turn_done(thread, "turn-2"));
        }
        steps
    }

    #[cfg(all(unix, feature = "workspace", feature = "fake-runtime"))]
    async fn open_running_codex(
        root: &Path,
        home: &Path,
        steps: &[Value],
    ) -> (Arc<Server>, ThreadId, Arc<Live>) {
        let (proj, bin) = setup_bin_env(root, home);
        let _log = install_fake_codex_script(root, &bin, steps);
        let server = server_with_bin(home, &bin);
        let (tid, live) = open_live_with_mode(&server, Some("codex"), proj, "rules").await;
        submit_follow_up(&server, &tid, "first").await;
        wait_running(&live).await;
        (server, tid, live)
    }

    #[cfg(all(unix, feature = "workspace", feature = "fake-runtime"))]
    #[tokio::test]
    async fn session_delivery_codex_accepted_and_refused_steer() {
        for (accept, expected, expected_turns) in
            [(true, Delivered::Steered, 1), (false, Delivered::Queued, 2)]
        {
            let dir = tempfile::tempdir().unwrap();
            let home = dir.path().join("home");
            let steps = codex_steer_case_steps("thr-case", accept);
            let (server, _tid, live) = open_running_codex(dir.path(), &home, &steps).await;

            let report = send_text(&server, &live, "steer-msg".into(), false)
                .await
                .unwrap();
            assert_eq!(report.delivered, expected, "accept={accept}");
            assert!(!report.pending);
            assert!(report.client_id.starts_with("send-"));

            wait_idle_with_turns(&live, expected_turns).await;
            let turns = completed_turns(&live);
            assert_eq!(turns.len(), expected_turns);
            if accept {
                assert_eq!(turn_user_texts(&turns[0]), vec!["first", "steer-msg"]);
            } else {
                assert_eq!(turn_user_texts(&turns[1]), vec!["steer-msg"]);
            }
            server.shutdown_all().await;
        }
    }

    #[cfg(all(unix, feature = "workspace", feature = "fake-runtime"))]
    fn slow_codex_steer_steps(thread: &str) -> Vec<Value> {
        let mut steps = codex_handshake_steps(thread);
        steps.extend(codex_turn_start(thread, "first", "turn-1"));
        steps.extend([
            json!({
                "expect": {"method": "turn/steer", "params": {
                    "threadId": thread,
                    "expectedTurnId": "turn-1",
                    "input": [{"type": "text", "text": "slow-msg"}]
                }},
                "save_id": "steer"
            }),
            json!({"emit": {"id": 7, "method": "item/commandExecution/requestApproval", "params": {
                "threadId": thread,
                "turnId": "turn-1",
                "itemId": "call-7",
                "command": "echo ok"
            }}}),
            json!({"expect": {"id": 7, "result": {"decision": "accept"}}}),
            json!({"emit": {"id": "$steer", "error": {"code": -32600, "message": "turn is not steerable"}}}),
            codex_turn_done(thread, "turn-1"),
        ]);
        steps.extend(codex_turn_start(thread, "slow-msg", "turn-2"));
        steps.push(codex_turn_done(thread, "turn-2"));
        steps
    }

    #[cfg(all(unix, feature = "workspace", feature = "fake-runtime"))]
    #[tokio::test]
    async fn session_delivery_codex_slow_steer_reports_pending_then_queues_on_refusal() {
        let Some(home) = crate::app_server::tests::isolated_home_child_with(
            "TC_SESSION_DELIVERY_SLOW_STEER",
            "app_server::delivery::tests::session_delivery_codex_slow_steer_reports_pending_then_queues_on_refusal",
            |cmd, _| {
                cmd.env(STEER_WAIT_ENV, "120");
            },
        ) else {
            return;
        };
        let root = home.parent().unwrap();
        let steps = slow_codex_steer_steps("thr-slow");
        let (server, tid, live) = open_running_codex(root, &home, &steps).await;
        let started = Instant::now();
        let report = send_text(&server, &live, "slow-msg".into(), false)
            .await
            .unwrap();
        assert_eq!(report.delivered, Delivered::Steered);
        assert!(report.pending);
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "slow steer waited {:?}, expected overridden wait",
            started.elapsed()
        );

        allow_next_approval(&server, &tid, &live).await;
        wait_idle_with_turns(&live, 2).await;
        assert_eq!(
            turn_user_texts(&completed_turns(&live)[1]),
            vec!["slow-msg"]
        );
        server.shutdown_all().await;
    }

    #[cfg(all(unix, feature = "workspace", feature = "fake-runtime"))]
    #[tokio::test]
    async fn session_delivery_idle_and_non_steering_agy_queue() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let (proj, bin) = setup_bin_env(dir.path(), &home);
        let _log = install_fake_agy(dir.path(), &bin);
        fs::write(
            dir.path().join("agy-scenario.json"),
            json!({
                "cliVersion": "1.5.14",
                "turns": [
                    { "echoPrompt": true },
                    { "delayMs": 350, "echoPrompt": true },
                    { "echoPrompt": true }
                ]
            })
            .to_string(),
        )
        .unwrap();
        let server = server_with_bin(&home, &bin);
        let (_tid, live) = open_live_with_mode(&server, Some("agy"), proj, "rules").await;

        let idle_report = send_text(&server, &live, "idle-first".into(), false)
            .await
            .unwrap();
        assert_eq!(idle_report.delivered, Delivered::Sent);
        assert!(!idle_report.pending);
        wait_idle_with_turns(&live, 1).await;

        let slow_report = send_text(&server, &live, "slow-second".into(), false)
            .await
            .unwrap();
        assert_eq!(slow_report.delivered, Delivered::Sent);
        assert_ne!(idle_report.client_id, slow_report.client_id);
        wait_running(&live).await;

        let queued_report = send_text(&server, &live, "queued-third".into(), false)
            .await
            .unwrap();
        assert_eq!(queued_report.delivered, Delivered::Queued);
        assert!(!queued_report.pending);

        wait_idle_with_turns(&live, 3).await;
        assert_eq!(
            turn_user_texts(&completed_turns(&live)[2]),
            vec!["queued-third"]
        );
        server.shutdown_all().await;
    }

    #[cfg(feature = "fake-runtime")]
    async fn start_fake_session(server: &Arc<Server>, proj: PathBuf) -> (ThreadId, Arc<Live>) {
        fs::create_dir_all(&proj).unwrap();
        server
            .start_new(
                Some("fake"),
                proj,
                crate::app_server::SessionConfigParams::default(),
                false,
                None,
                AttachHolder::Headless,
            )
            .await
            .unwrap()
    }

    #[cfg(feature = "fake-runtime")]
    async fn open_fake_session(home: &Path) -> (Arc<Server>, ThreadId, Arc<Live>) {
        let server = Server::new(home.to_path_buf());
        let (tid, live) = start_fake_session(&server, home.parent().unwrap().join("proj")).await;
        (server, tid, live)
    }

    #[cfg(feature = "fake-runtime")]
    fn fake_turn_log(path: &Path) -> Vec<String> {
        fs::read_to_string(path)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| line.strip_prefix("start_turn "))
            .map(str::to_owned)
            .collect()
    }

    #[cfg(feature = "fake-runtime")]
    #[tokio::test]
    async fn session_delivery_paused_idle_queue_user_vs_turn_failed() {
        let Some(home) = crate::app_server::tests::isolated_home_child_with(
            "TC_SESSION_DELIVERY_PAUSED_IDLE",
            "app_server::delivery::tests::session_delivery_paused_idle_queue_user_vs_turn_failed",
            |cmd, home| {
                let script = home.parent().unwrap().join("fake-paused.json");
                fs::write(
                    &script,
                    json!({
                        "steer": "reject",
                        "turns": [
                            { "steps": [
                                { "op": "approval", "tool": "bash", "values": ["fail"] },
                                { "op": "turn_end", "status": "failed" }
                            ]},
                            { "steps": [{ "op": "text", "text": "after-failure" }] }
                        ]
                    })
                    .to_string(),
                )
                .unwrap();
                cmd.env(tiechui_runtime::fake::SCRIPT_ENV, &script);
            },
        ) else {
            return;
        };

        let (server, tid, live) = open_fake_session(&home).await;
        server
            .submit(&tid, Op::SetQueuePaused { paused: true })
            .await
            .unwrap();
        let user_paused = send_text(&server, &live, "held-by-user".into(), false)
            .await
            .unwrap();
        assert_eq!(user_paused.delivered, Delivered::Queued);
        assert!(!user_paused.pending);
        assert_eq!(
            queue_snapshot(&live),
            (
                vec!["held-by-user".into()],
                true,
                Some(QueuePauseReason::User)
            )
        );
        server
            .submit(&tid, Op::SetQueuePaused { paused: false })
            .await
            .unwrap();
        wait_projection(&live, |p| p.has_pending_approval())
            .await
            .unwrap();
        submit_follow_up(&server, &tid, "blocked-by-failure").await;
        wait_projection(&live, |p| queue_snapshot_of(p).0.len() == 1)
            .await
            .unwrap();
        allow_next_approval(&server, &tid, &live).await;
        assert_turn_failed_send_opens_turn(&server, &live, "new-after-fail").await;
        server.shutdown_all().await;
    }

    #[cfg(feature = "fake-runtime")]
    #[tokio::test]
    async fn session_delivery_interrupt_running_and_idle() {
        let Some(home) = crate::app_server::tests::isolated_home_child_with(
            "TC_SESSION_DELIVERY_INTERRUPT",
            "app_server::delivery::tests::session_delivery_interrupt_running_and_idle",
            |cmd, home| {
                let script = home.parent().unwrap().join("fake-interrupt.json");
                let log = home.parent().unwrap().join("fake-interrupt.log");
                fs::write(
                    &script,
                    json!({
                        "turns": [
                            { "steps": [{ "op": "text", "text": "idle-reply" }] },
                            { "steps": [{ "op": "hang" }] },
                            { "steps": [{ "op": "text", "text": "urgent-1-reply" }] },
                            { "steps": [{ "op": "text", "text": "old-1-reply" }] },
                            { "steps": [{ "op": "text", "text": "old-2-reply" }] },
                            { "steps": [{ "op": "hang" }] },
                            { "steps": [{ "op": "text", "text": "urgent-2-reply" }] }
                        ]
                    })
                    .to_string(),
                )
                .unwrap();
                cmd.env(tiechui_runtime::fake::SCRIPT_ENV, &script);
                cmd.env(tiechui_runtime::fake::LOG_ENV, &log);
            },
        ) else {
            return;
        };

        let log_path = home.parent().unwrap().join("fake-interrupt.log");
        let (server, tid, live) = open_fake_session(&home).await;

        let idle = send_text(&server, &live, "idle-interrupt".into(), true)
            .await
            .unwrap();
        assert_eq!(idle.delivered, Delivered::Sent);
        assert!(!idle.pending);
        wait_idle_with_turns(&live, 1).await;

        submit_follow_up(&server, &tid, "hang-1").await;
        wait_running(&live).await;
        submit_follow_up(&server, &tid, "old-1").await;
        submit_follow_up(&server, &tid, "old-2").await;
        wait_projection(&live, |p| queue_snapshot_of(p).0.len() == 2)
            .await
            .unwrap();

        let int_unpaused = send_text(&server, &live, "urgent-1".into(), true)
            .await
            .unwrap();
        assert_eq!(int_unpaused.delivered, Delivered::Interrupted);
        assert!(!int_unpaused.pending);
        wait_idle_with_turns(&live, 5).await;
        assert!(!queue_snapshot(&live).1);
        assert_eq!(
            fake_turn_log(&log_path),
            vec![
                "\"idle-interrupt\"",
                "\"hang-1\"",
                "\"urgent-1\"",
                "\"old-1\"",
                "\"old-2\""
            ]
        );

        let (tid2, live2) =
            start_fake_session(&server, home.parent().unwrap().join("proj-paused")).await;
        submit_follow_up(&server, &tid2, "warmup").await;
        wait_idle_with_turns(&live2, 1).await;
        submit_follow_up(&server, &tid2, "hang-2").await;
        wait_running(&live2).await;
        server
            .submit(&tid2, Op::SetQueuePaused { paused: true })
            .await
            .unwrap();
        submit_follow_up(&server, &tid2, "paused-old-1").await;
        submit_follow_up(&server, &tid2, "paused-old-2").await;
        wait_projection(&live2, |p| queue_snapshot_of(p).0.len() == 2)
            .await
            .unwrap();

        let int_paused = send_text(&server, &live2, "urgent-2".into(), true)
            .await
            .unwrap();
        assert_eq!(int_paused.delivered, Delivered::Interrupted);
        assert!(!int_paused.pending);
        wait_idle_with_turns(&live2, 3).await;
        assert_eq!(
            queue_snapshot(&live2),
            (
                vec!["paused-old-1".into(), "paused-old-2".into()],
                true,
                Some(QueuePauseReason::User)
            )
        );
        assert_eq!(live_state_name(lock(&live2.projection).state()), "idle");
        server.shutdown_all().await;
    }

    pub(in crate::app_server) enum NativeAction {
        Text(&'static str),
        Fail(&'static str),
        ToolCalls(Vec<tiechui_model::ToolCall>),
        WaitAndText(Arc<Notify>, Arc<Notify>, &'static str),
        WaitAndFail(Arc<Notify>, Arc<Notify>, &'static str),
        HoldUntilRelease(Arc<Notify>, Arc<Notify>),
    }

    pub(in crate::app_server) struct InMemoryProvider {
        actions: Mutex<VecDeque<NativeAction>>,
        prompts: Mutex<Vec<String>>,
    }

    impl InMemoryProvider {
        pub(in crate::app_server) fn new(actions: Vec<NativeAction>) -> Arc<Self> {
            Arc::new(Self {
                actions: Mutex::new(VecDeque::from(actions)),
                prompts: Mutex::default(),
            })
        }

        pub(in crate::app_server) fn prompts(&self) -> Vec<String> {
            self.prompts.lock().unwrap().clone()
        }

        pub(in crate::app_server) fn push(&self, action: NativeAction) {
            self.actions.lock().unwrap().push_back(action);
        }
    }

    #[tiechui_module_api::async_trait]
    impl ModelProvider for InMemoryProvider {
        fn capabilities(&self, _model: &ModelId) -> ModelCapabilities {
            ModelCapabilities {
                context_window: 128_000,
                max_output: 4096,
                reasoning: false,
                images: false,
            }
        }

        fn models(&self) -> Vec<ModelId> {
            vec![ModelId("m1".into())]
        }

        async fn stream(
            &self,
            request: ModelRequest,
            cancel: CancellationToken,
        ) -> Result<BoxStream<'static, Result<StreamEvent, ProviderError>>, ProviderError> {
            self.prompts
                .lock()
                .unwrap()
                .push(format!("{:?}", request.messages.last()));
            let action = self
                .actions
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(NativeAction::Text("ok"));
            let events = match action {
                NativeAction::Text(text) => text_stream_events(text),
                NativeAction::Fail(msg) => {
                    return Err(ProviderError::new(ErrorKind::InvalidRequest, msg));
                }
                NativeAction::ToolCalls(calls) => tool_call_stream_events(calls),
                NativeAction::WaitAndText(entered, release, text) => {
                    wait_gate_or_cancel(&entered, &release, &cancel).await?;
                    text_stream_events(text)
                }
                NativeAction::WaitAndFail(entered, release, msg) => {
                    wait_gate_or_cancel(&entered, &release, &cancel).await?;
                    return Err(ProviderError::new(ErrorKind::InvalidRequest, msg));
                }
                NativeAction::HoldUntilRelease(entered, release) => {
                    entered.notify_one();
                    release.notified().await;
                    if cancel.is_cancelled() {
                        return Err(ProviderError::new(ErrorKind::Cancelled, "cancelled"));
                    }
                    text_stream_events("held")
                }
            };
            Ok(Box::pin(futures::stream::iter(events)))
        }
    }

    async fn wait_gate_or_cancel(
        entered: &Notify,
        release: &Notify,
        cancel: &CancellationToken,
    ) -> Result<(), ProviderError> {
        entered.notify_one();
        tokio::select! {
            () = release.notified() => Ok(()),
            () = cancel.cancelled() => Err(ProviderError::new(ErrorKind::Cancelled, "cancelled")),
        }
    }

    fn text_stream_events(text: &str) -> Vec<Result<StreamEvent, ProviderError>> {
        vec![
            Ok(StreamEvent::TextDelta {
                index: 0,
                delta: text.into(),
            }),
            Ok(StreamEvent::Finish {
                reason: StopReason::EndTurn,
                usage: Usage::default(),
            }),
        ]
    }

    fn tool_call_stream_events(
        calls: Vec<tiechui_model::ToolCall>,
    ) -> Vec<Result<StreamEvent, ProviderError>> {
        calls
            .into_iter()
            .enumerate()
            .map(|(idx, call)| {
                Ok(StreamEvent::ContentComplete {
                    index: idx as u32,
                    content: tiechui_model::Content::ToolCall(call),
                })
            })
            .chain(std::iter::once(Ok(StreamEvent::Finish {
                reason: StopReason::ToolUse,
                usage: Usage::default(),
            })))
            .collect()
    }

    pub(in crate::app_server) async fn attach_in_memory_native(
        server: &Arc<Server>,
        home: &Path,
        cwd: &Path,
        provider: Arc<InMemoryProvider>,
        origin: Option<tiechui_session::SessionOrigin>,
        background_work: Option<tiechui_runtime::BackgroundWork>,
    ) -> (ThreadId, Arc<Live>) {
        attach_in_memory_native_with(
            server,
            home,
            cwd,
            provider,
            origin,
            background_work,
            |_, _| None,
        )
        .await
    }

    pub(in crate::app_server) async fn attach_in_memory_native_with(
        server: &Arc<Server>,
        home: &Path,
        cwd: &Path,
        provider: Arc<dyn ModelProvider>,
        origin: Option<tiechui_session::SessionOrigin>,
        background_work: Option<tiechui_runtime::BackgroundWork>,
        setup: impl FnOnce(&str, &mut ModuleRegistry) -> Option<tiechui_core::Inbox>,
    ) -> (ThreadId, Arc<Live>) {
        let store = SessionStore::create_for_runtime(
            home,
            cwd,
            None,
            false,
            origin.clone(),
            &CancellationToken::new(),
        )
        .unwrap();
        let id = store.header().id.clone();
        let path = store.path().to_path_buf();
        let shutdown = CancellationToken::new();
        let mut registry = ModuleRegistry::default();
        let interactions = setup(&id, &mut registry);
        let mut providers: BTreeMap<String, Arc<dyn ModelProvider>> = BTreeMap::new();
        providers.insert("mem".into(), provider);
        let config = SessionConfig {
            compaction: Default::default(),
            session: Default::default(),
            model: ModelRef {
                provider: "mem".into(),
                model: ModelId("m1".into()),
            },
            thinking: None,
            providers,
            registry,
            retry: Arc::new(BoundedRetry {
                max_retries: 0,
                ..BoundedRetry::default()
            }),
            interactions,
            epoch: SessionEpoch(1),
            short_cache: false,
        };
        let handle = SessionActor::spawn(store, config, shutdown.clone());
        let attached = Attached {
            handle,
            visuals: None,
            id,
            cwd: cwd.to_path_buf(),
            path,
            origin,
            runtime: DEFAULT_RUNTIME.into(),
            external_id: None,
            history: None,
            capabilities: RuntimeCapabilities::native(),
            end_snapshots: None,
            background_work,
            bot_lease: None,
            task_lease: None,
            mcp_lease: None,
            mcp_hot: None,
            subagents: None,
        };
        let (tid, live, mut started) =
            server.spawn_attached_live(attached, shutdown, SessionEpoch(1), None);
        let _ = started
            .wait_for(|epoch| *epoch == Some(SessionEpoch(1)))
            .await;
        server.register_attached_session(&tid, &live, AttachHolder::Headless);
        (tid, live)
    }

    async fn open_in_memory_native(
        actions: Vec<NativeAction>,
    ) -> (tempfile::TempDir, Arc<Server>, ThreadId, Arc<Live>) {
        let dir = tempfile::tempdir().unwrap();
        let (home, cwd) = (dir.path().join("home"), dir.path().join("proj"));
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&cwd).unwrap();
        let server = Server::new(home.clone());
        let (tid, live) = attach_in_memory_native(
            &server,
            &home,
            &cwd,
            InMemoryProvider::new(actions),
            None,
            None,
        )
        .await;
        (dir, server, tid, live)
    }

    #[tokio::test]
    async fn session_delivery_native_idle_steer_paused_and_interrupt() {
        let steer_entered = Arc::new(Notify::new());
        let steer_release = Arc::new(Notify::new());
        let int_entered = Arc::new(Notify::new());
        let int_release = Arc::new(Notify::new());
        let (_dir, server, tid, live) = open_in_memory_native(vec![
            NativeAction::Text("r1"),
            NativeAction::WaitAndText(steer_entered.clone(), steer_release.clone(), "r2a"),
            NativeAction::Text("r2b"),
            NativeAction::WaitAndText(int_entered.clone(), int_release.clone(), "never"),
            NativeAction::Text("urgent"),
            NativeAction::Text("old-1"),
        ])
        .await;

        let sent = send_text(&server, &live, "idle".into(), false)
            .await
            .unwrap();
        assert_eq!(sent.delivered, Delivered::Sent);
        assert!(!sent.pending);
        wait_idle_with_turns(&live, 1).await;

        submit_follow_up(&server, &tid, "slow").await;
        steer_entered.notified().await;
        let steered = send_text(&server, &live, "mid-turn".into(), false)
            .await
            .unwrap();
        assert_eq!(steered.delivered, Delivered::Steered);
        assert!(!steered.pending);
        steer_release.notify_one();
        wait_idle_with_turns(&live, 2).await;
        assert_eq!(
            turn_user_texts(&completed_turns(&live)[1]),
            vec!["slow", "mid-turn"]
        );

        start_running_turn_with_queued(&server, &tid, &live, &int_entered, "hang", "old-1").await;
        let interrupted = send_text(&server, &live, "urgent".into(), true)
            .await
            .unwrap();
        assert_eq!(interrupted.delivered, Delivered::Interrupted);
        assert!(!interrupted.pending);
        wait_idle_with_turns(&live, 5).await;
        assert!(!queue_snapshot(&live).1);
        assert_eq!(turn_user_texts(&completed_turns(&live)[3]), vec!["urgent"]);
        assert_eq!(turn_user_texts(&completed_turns(&live)[4]), vec!["old-1"]);

        server
            .submit(&tid, Op::SetQueuePaused { paused: true })
            .await
            .unwrap();
        let paused = send_text(&server, &live, "user-held".into(), false)
            .await
            .unwrap();
        assert_eq!(paused.delivered, Delivered::Queued);
        assert_eq!(
            queue_snapshot(&live),
            (vec!["user-held".into()], true, Some(QueuePauseReason::User))
        );
        server.shutdown_all().await;
    }

    async fn start_running_turn_with_queued(
        server: &Server,
        tid: &ThreadId,
        live: &Live,
        entered: &Notify,
        running_text: &str,
        queued_text: &str,
    ) {
        submit_follow_up(server, tid, running_text).await;
        entered.notified().await;
        submit_follow_up(server, tid, queued_text).await;
        wait_projection(live, |p| queue_snapshot_of(p).0 == vec![queued_text])
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn session_delivery_native_turn_failed_pause_allows_sent() {
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let (_dir, server, tid, live) = open_in_memory_native(vec![
            NativeAction::WaitAndFail(entered.clone(), release.clone(), "boom"),
            NativeAction::Text("recovered"),
        ])
        .await;

        start_running_turn_with_queued(
            &server,
            &tid,
            &live,
            &entered,
            "will-fail",
            "queued-behind-failure",
        )
        .await;
        release.notify_one();
        assert_turn_failed_send_opens_turn(&server, &live, "after-fail").await;
        assert_eq!(
            queue_snapshot(&live),
            (
                vec!["queued-behind-failure".into()],
                true,
                Some(QueuePauseReason::TurnFailed)
            )
        );
        server.shutdown_all().await;
    }

    #[tokio::test]
    async fn session_delivery_dropped_interrupt_completes_and_restores_queue() {
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let (_dir, server, tid, live) = open_in_memory_native(vec![
            NativeAction::HoldUntilRelease(entered.clone(), release.clone()),
            NativeAction::Text("urgent-reply"),
            NativeAction::Text("old-reply"),
        ])
        .await;

        start_running_turn_with_queued(&server, &tid, &live, &entered, "hang", "old-1").await;

        let mut send = Box::pin(send_text(&server, &live, "urgent".into(), true));
        tokio::select! {
            res = &mut send => panic!("send_text returned before interrupted turn ended: {res:?}"),
            paused = wait_projection(&live, |p| queue_snapshot_of(p).1) => paused.unwrap(),
        }
        drop(send);
        release.notify_one();

        if tokio::time::timeout(Duration::from_secs(2), wait_idle_with_turns(&live, 3))
            .await
            .is_err()
        {
            let (queued, paused, _) = queue_snapshot(&live);
            panic!(
                "dropped interrupt left target stuck: turns={}, paused={paused}, queued={queued:?}",
                completed_turns(&live).len()
            );
        }
        assert_eq!(queue_snapshot(&live), (Vec::new(), false, None));
        let turns = completed_turns(&live);
        assert_eq!(turn_user_texts(&turns[1]), vec!["urgent"]);
        assert_eq!(turn_user_texts(&turns[2]), vec!["old-1"]);
        server.shutdown_all().await;
    }

    #[cfg(feature = "fake-runtime")]
    fn stub_event(thread: &ThreadId, event: EventKind) -> Event {
        Event {
            thread_id: thread.clone(),
            epoch: SessionEpoch(1),
            submission_id: None,
            event,
        }
    }

    #[cfg(feature = "fake-runtime")]
    fn stub_turn(id: &str, status: TurnStatus) -> Turn {
        Turn {
            id: TurnId(id.into()),
            status,
            items: Vec::new(),
            started_at: 0,
            ended_at: None,
            error: None,
            model: None,
        }
    }

    #[cfg(feature = "fake-runtime")]
    fn apply_stub_event(live: &Live, event: EventKind) {
        let ev = stub_event(&live.thread_id, event);
        lock(&live.projection).apply(&ev);
        live.applied.notify_waiters();
    }

    #[cfg(feature = "fake-runtime")]
    fn attach_stub_live(
        server: &Arc<Server>,
        home: &Path,
        receipts: Vec<SubmissionReceipt>,
    ) -> (Arc<Live>, tokio::task::JoinHandle<()>) {
        let (bus, _rx, state) = EventBus::new_with_receipts(16);
        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        let tid = ThreadId("t-stub".into());
        let mut proj = Projection::default();
        let started_ev = stub_event(
            &tid,
            EventKind::ThreadStarted {
                thread: Thread {
                    id: tid.clone(),
                    epoch: SessionEpoch(1),
                    turns: Vec::new(),
                },
                replay: false,
            },
        );
        bus.emit(started_ev.clone());
        proj.apply(&started_ev);
        let (_started_tx, started_rx) = tokio::sync::watch::channel(Some(SessionEpoch(1)));
        let live = Live::native_with_state_for_test(
            home.join("stub.jsonl"),
            home.to_path_buf(),
            tx,
            state,
            Arc::new(Mutex::new(proj)),
            started_rx,
        );
        server.register_attached_session(&tid, &live, AttachHolder::Headless);
        let live_bg = Arc::clone(&live);
        let mut queue = VecDeque::from(receipts);
        let driver = tokio::spawn(async move {
            while let Some(sub) = rx.recv().await {
                match sub.op {
                    Op::SetQueuePaused { paused } => {
                        apply_stub_event(
                            &live_bg,
                            EventKind::QueueUpdated {
                                steering: Vec::new(),
                                follow_up: Vec::new(),
                                paused,
                                pause_reason: paused.then_some(QueuePauseReason::User),
                            },
                        );
                        bus.resolve_receipt(&sub.id, SubmissionReceipt::QueueApplied);
                    }
                    Op::Interrupt { turn_id } => {
                        apply_stub_event(
                            &live_bg,
                            EventKind::TurnCompleted {
                                turn: stub_turn(&turn_id.0, TurnStatus::Interrupted),
                            },
                        );
                        bus.resolve_receipt(&sub.id, SubmissionReceipt::Accepted);
                    }
                    Op::UserInput { .. } => {
                        let receipt = queue.pop_front().unwrap_or(SubmissionReceipt::Accepted);
                        bus.resolve_receipt(&sub.id, receipt);
                    }
                    _ => bus.resolve_receipt(&sub.id, SubmissionReceipt::Accepted),
                }
            }
        });
        (live, driver)
    }

    #[cfg(feature = "fake-runtime")]
    #[tokio::test]
    async fn session_delivery_observation_deadline_falls_back_to_receipt() {
        let Some(home) = crate::app_server::tests::isolated_home_child_with(
            "TC_SESSION_DELIVERY_OBSERVE_DEADLINE",
            "app_server::delivery::tests::session_delivery_observation_deadline_falls_back_to_receipt",
            |cmd, _| {
                cmd.env(STEER_WAIT_ENV, "80");
            },
        ) else {
            return;
        };
        let server = Server::new(home.clone());
        let (live, driver) = attach_stub_live(
            &server,
            &home,
            vec![
                SubmissionReceipt::Accepted,
                SubmissionReceipt::QueueApplied,
                SubmissionReceipt::QueueApplied,
                SubmissionReceipt::Accepted,
            ],
        );

        for (open_turn, interrupt, expected, expected_pending) in [
            (false, false, Delivered::Sent, false),
            (false, false, Delivered::Queued, false),
            (true, false, Delivered::Steered, true),
            (true, true, Delivered::Interrupted, false),
        ] {
            if open_turn && active_turn_id(lock(&live.projection).core()).is_none() {
                apply_stub_event(
                    &live,
                    EventKind::TurnStarted {
                        turn: stub_turn("turn-stub", TurnStatus::InProgress),
                    },
                );
            }
            let report = tokio::time::timeout(
                Duration::from_secs(1),
                send_text(&server, &live, "never-projected".into(), interrupt),
            )
            .await
            .expect("send_text waited without bound when message never appeared in projection")
            .unwrap();
            assert_eq!(report.delivered, expected);
            assert_eq!(report.pending, expected_pending);
        }

        server.shutdown_all().await;
        driver.abort();
    }
}
