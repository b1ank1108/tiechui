use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use serde_json::Value;
use tokio::io::{AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time::Instant;

use super::debug;
use super::items::Pending;
use super::wire::ControlResponse;
use crate::backend::{BackendEvent, SteerOutcome};
use crate::process::Process;

const WRITE_TIMEOUT: Duration = Duration::from_secs(10);

/// Claude answers `initialize` once it is up and, when resuming, has found the conversation;
/// otherwise it reports an error `result` or exits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Handshake {
    Pending,
    Ready,
    Failed(String),
}

pub enum SupervisorCommand {
    ReapAfter(Duration),
    Close(oneshot::Sender<()>),
}

#[derive(Clone, Copy, PartialEq)]
pub enum ActiveTurn {
    User,
    PreviousIdentity,
    Reset,
    IdleCompaction,
    Compacted,
}

#[derive(Debug, Clone)]
pub struct UnreadSteer {
    pub id: u64,
    pub uuid: String,
    pub cancel_requested: bool,
}

impl UnreadSteer {
    pub fn exit_outcome(&self, interrupted: bool, reason: impl FnOnce() -> String) -> SteerOutcome {
        if interrupted || self.cancel_requested {
            SteerOutcome::Withdrawn
        } else {
            SteerOutcome::Rejected(reason())
        }
    }
}

pub struct Shared {
    pub handshake: watch::Sender<Handshake>,
    pub initialize_request_id: String,
    pub resume_at: Arc<Mutex<Option<String>>>,
    pub user_message_sent: AtomicBool,
    starting: Mutex<Option<u64>>,
    /// A turn was started (or joined) and its `result` has not arrived.
    turn: Mutex<Option<ActiveTurn>>,
    pub claude_turn: AtomicBool,
    pub interrupt_sent: AtomicBool,
    pub usable: AtomicBool,
    /// Sub-agents still running or waiting, a background one included.
    pub live_agents: AtomicUsize,
    background_tasks: Mutex<HashSet<String>>,
    unread_steers: Mutex<Vec<UnreadSteer>>,
    pub supervisor: mpsc::UnboundedSender<SupervisorCommand>,
    answered_agents: mpsc::UnboundedSender<String>,
    pending_by_approval_id: Mutex<BTreeMap<String, Pending>>,
    /// The driver's own control requests, by request id, until Claude answers them.
    awaiting_replies: Mutex<HashMap<String, oneshot::Sender<ControlResponse>>>,
}

impl Shared {
    pub fn new(
        initialize_request_id: String,
        resume_at: Arc<Mutex<Option<String>>>,
    ) -> (
        Arc<Self>,
        mpsc::UnboundedReceiver<SupervisorCommand>,
        mpsc::UnboundedReceiver<String>,
    ) {
        let (supervisor, commands) = mpsc::unbounded_channel();
        let (answered_agents, answered) = mpsc::unbounded_channel();
        let shared = Arc::new(Self {
            handshake: watch::channel(Handshake::Pending).0,
            initialize_request_id,
            resume_at,
            user_message_sent: AtomicBool::new(false),
            starting: Mutex::default(),
            turn: Mutex::default(),
            claude_turn: AtomicBool::new(false),
            interrupt_sent: AtomicBool::new(false),
            usable: AtomicBool::new(true),
            live_agents: AtomicUsize::new(0),
            background_tasks: Mutex::default(),
            unread_steers: Mutex::default(),
            supervisor,
            answered_agents,
            pending_by_approval_id: Mutex::default(),
            awaiting_replies: Mutex::default(),
        });
        (shared, commands, answered)
    }

    pub fn try_finish_handshake(&self, outcome: Handshake) -> bool {
        self.handshake.send_if_modified(|state| {
            let waiting = *state == Handshake::Pending;
            if waiting {
                *state = outcome;
            }
            waiting
        })
    }

    pub fn is_usable(&self) -> bool {
        self.usable.load(Ordering::SeqCst)
    }

    pub fn turn_active(&self) -> bool {
        self.turn().is_some()
    }

    pub fn turn(&self) -> MutexGuard<'_, Option<ActiveTurn>> {
        self.turn.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn invalidate_turn_identity(&self) {
        let mut turn = self.turn();
        if matches!(*turn, Some(ActiveTurn::User | ActiveTurn::Reset)) {
            *turn = Some(ActiveTurn::PreviousIdentity);
        }
    }

    pub fn compacted(&self) {
        let mut turn = self.turn();
        *turn = match *turn {
            Some(ActiveTurn::Reset) => Some(ActiveTurn::User),
            Some(ActiveTurn::IdleCompaction) => Some(ActiveTurn::Compacted),
            other => other,
        };
    }

    pub fn starting(&self) -> MutexGuard<'_, Option<u64>> {
        self.starting.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn claude_turn(&self) -> bool {
        self.claude_turn.load(Ordering::SeqCst)
    }

    pub fn claude_turn_or_unread_steers(&self) -> bool {
        self.claude_turn() || self.has_unread_steers()
    }

    pub fn background_tasks(&self) -> MutexGuard<'_, HashSet<String>> {
        self.background_tasks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    pub fn has_background_work(&self) -> bool {
        self.claude_turn()
            || !self.background_tasks().is_empty()
            || self.live_agents.load(Ordering::SeqCst) > 0
            || !self.approvals().is_empty()
            || self.has_unread_steers()
    }

    fn unread_steers(&self) -> MutexGuard<'_, Vec<UnreadSteer>> {
        self.unread_steers.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn push_unread_steer(&self, id: u64, uuid: String) {
        self.unread_steers().push(UnreadSteer {
            id,
            uuid,
            cancel_requested: false,
        });
    }

    pub fn has_unread_steers(&self) -> bool {
        !self.unread_steers().is_empty()
    }

    pub fn has_unread_steer_uuid(&self, uuid: &str) -> bool {
        self.unread_steers().iter().any(|steer| steer.uuid == uuid)
    }

    pub fn mark_unread_steers_cancelled(&self) -> Vec<String> {
        let mut steers = self.unread_steers();
        let mut uuids = Vec::with_capacity(steers.len());
        for steer in steers.iter_mut() {
            steer.cancel_requested = true;
            uuids.push(steer.uuid.clone());
        }
        uuids
    }

    pub fn take_steer_by_id(&self, id: u64) -> Option<UnreadSteer> {
        let mut steers = self.unread_steers();
        let index = steers.iter().position(|steer| steer.id == id)?;
        Some(steers.remove(index))
    }

    pub fn take_steer_by_uuid(&self, uuid: &str) -> Option<UnreadSteer> {
        let mut steers = self.unread_steers();
        let index = steers.iter().position(|steer| steer.uuid == uuid)?;
        Some(steers.remove(index))
    }

    pub fn take_next_unread_steer(&self) -> Option<UnreadSteer> {
        let mut steers = self.unread_steers();
        (!steers.is_empty()).then(|| steers.remove(0))
    }

    pub fn take_all_unread_steers(&self) -> Vec<UnreadSteer> {
        std::mem::take(&mut *self.unread_steers())
    }

    pub fn approvals(&self) -> MutexGuard<'_, BTreeMap<String, Pending>> {
        self.pending_by_approval_id
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    fn replies(&self) -> MutexGuard<'_, HashMap<String, oneshot::Sender<ControlResponse>>> {
        self.awaiting_replies
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    /// `None` once Claude has exited: nothing would answer.
    pub fn expect_reply(&self, id: &str) -> Option<oneshot::Receiver<ControlResponse>> {
        let (reply, answer) = oneshot::channel();
        self.replies().insert(id.to_owned(), reply);
        if self.is_usable() {
            return Some(answer);
        }
        self.forget_reply(id);
        None
    }

    pub fn forget_reply(&self, id: &str) {
        self.replies().remove(id);
    }

    pub fn deliver_reply(&self, response: ControlResponse) {
        let reply = response
            .request_id
            .as_deref()
            .and_then(|id| self.replies().remove(id));
        if let Some(reply) = reply {
            let _ = reply.send(response);
        }
    }

    /// Called after the run is marked unusable, so no request waits for an answer that cannot
    /// come.
    pub fn drop_replies(&self) {
        self.replies().clear();
    }

    pub fn take_approval(&self, id: &str) -> Option<Pending> {
        self.approvals().remove(id)
    }

    pub fn take_for_answer(&self, id: &str) -> Option<Pending> {
        let pending = self.take_approval(id)?;
        if let Some(agent) = &pending.subagent_id {
            let _ = self.answered_agents.send(agent.clone());
        }
        Some(pending)
    }
}

pub enum UserWrite {
    Start(u64),
    Steer(u64),
}

impl UserWrite {
    async fn report(
        self,
        shared: &Shared,
        events: &mpsc::Sender<BackendEvent>,
        outcome: SteerOutcome,
    ) {
        let Ok(permit) = events.reserve().await else {
            return;
        };
        match self {
            Self::Steer(id) => {
                if shared.take_steer_by_id(id).is_some() {
                    permit.send(BackendEvent::SteerResolved { id, outcome });
                }
            }
            Self::Start(id) => {
                let mut starting = shared.starting();
                if starting.take_if(|pending| *pending == id).is_none() {
                    return;
                }
                let rejected = matches!(outcome, SteerOutcome::Rejected(_));
                permit.send(match outcome {
                    SteerOutcome::Accepted => BackendEvent::TurnStartAccepted { id },
                    SteerOutcome::Rejected(error) | SteerOutcome::Unconfirmed(error) => {
                        shared.turn().take();
                        BackendEvent::TurnStartFailed {
                            id,
                            error,
                            rejected,
                        }
                    }
                    SteerOutcome::Withdrawn => return,
                });
            }
        }
    }
}

struct Outbound {
    line: Vec<u8>,
    user: Option<UserWrite>,
}

/// Nothing that handles Claude's output may wait on its input: a full pipe in both directions
/// would deadlock both sides.
#[derive(Clone)]
pub struct Writer {
    queue: mpsc::UnboundedSender<Outbound>,
}

impl Writer {
    /// When a write fails or times out the writer stops and the run becomes unusable, so the
    /// next turn starts a new process.
    pub fn spawn(
        mut stdin: impl AsyncWrite + Unpin + Send + 'static,
        shared: Arc<Shared>,
        events: mpsc::Sender<BackendEvent>,
    ) -> (Self, JoinHandle<()>) {
        let (queue, mut lines) = mpsc::unbounded_channel::<Outbound>();
        let task = tokio::spawn(async move {
            while let Some(Outbound { line, user }) = lines.recv().await {
                let write = async {
                    stdin.write_all(&line).await?;
                    stdin.flush().await
                };
                let failure = match tokio::time::timeout(WRITE_TIMEOUT, write).await {
                    Ok(Ok(())) => {
                        if let Some(UserWrite::Start(id)) = user {
                            UserWrite::Start(id)
                                .report(&shared, &events, SteerOutcome::Accepted)
                                .await;
                        }
                        continue;
                    }
                    Ok(Err(error)) => format!("cannot write to claude: {error}"),
                    Err(_) => "claude stopped reading its input".to_owned(),
                };
                debug(&failure);
                shared.usable.store(false, Ordering::SeqCst);
                lines.close();
                if let Some(user) = user {
                    user.report(&shared, &events, SteerOutcome::Unconfirmed(failure.clone()))
                        .await;
                }
                while let Some(frame) = lines.recv().await {
                    if let Some(user) = frame.user {
                        user.report(&shared, &events, SteerOutcome::Rejected(failure.clone()))
                            .await;
                    }
                }
                return;
            }
        });
        (Self { queue }, task)
    }

    pub fn send(&self, frame: &Value) -> Result<(), String> {
        self.enqueue(frame, None)
    }

    pub fn enqueue(&self, frame: &Value, user: Option<UserWrite>) -> Result<(), String> {
        let mut line = serde_json::to_vec(frame).map_err(|error| error.to_string())?;
        line.push(b'\n');
        self.queue
            .send(Outbound { line, user })
            .map_err(|_| "claude is not taking input".to_owned())
    }
}

pub async fn supervise(
    mut process: Process,
    mut commands: mpsc::UnboundedReceiver<SupervisorCommand>,
    shared: Arc<Shared>,
) {
    let mut reap_at: Option<Instant> = None;
    let mut closing: Option<oneshot::Sender<()>> = None;
    loop {
        let due = async {
            match reap_at {
                Some(at) => tokio::time::sleep_until(at).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            _ = process.child.wait() => break,
            command = commands.recv() => match command {
                Some(SupervisorCommand::ReapAfter(grace)) => {
                    reap_at = Some(Instant::now() + grace);
                }
                Some(SupervisorCommand::Close(ack)) => {
                    closing = Some(ack);
                    break;
                }
                None => break,
            },
            () = due => break,
        }
    }
    shared.usable.store(false, Ordering::SeqCst);
    process.close().await;
    if let Some(ack) = closing {
        let _ = ack.send(());
    }
}
