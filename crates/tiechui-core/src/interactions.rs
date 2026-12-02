//! Permission approvals and MCP elicitations wait in one queue; clients see only its head,
//! so prompts never overlap.

use std::collections::VecDeque;
use std::collections::hash_map::RandomState;
use std::hash::BuildHasher;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;

use tiechui_protocol::{ApprovalDecision, ApprovalId, ApprovalRequest, TurnId};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

pub(crate) enum Message {
    Ask(Box<Prompt>),
    Withdraw(ApprovalId),
}

/// The asking side, shared by the modules that prompt.
#[derive(Clone)]
pub struct Interactions {
    tx: mpsc::UnboundedSender<Message>,
    instance: Arc<str>,
    next: Arc<AtomicU64>,
}

/// The session side, handed to the actor through `SessionConfig`.
pub struct Inbox(pub(crate) mpsc::UnboundedReceiver<Message>);

fn instance_id() -> Arc<str> {
    static INSTANCE_SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = INSTANCE_SEQ.fetch_add(1, Ordering::Relaxed);
    let token = RandomState::new().hash_one((SystemTime::now(), std::process::id(), seq));
    Arc::from(format!("{token:016x}"))
}

impl Interactions {
    pub fn new() -> (Self, Inbox) {
        let (tx, rx) = mpsc::unbounded_channel();
        let interactions = Self {
            tx,
            instance: instance_id(),
            next: Arc::default(),
        };
        (interactions, Inbox(rx))
    }

    /// The client's decision; `None` once cancelled or when the session is gone.
    pub async fn ask(
        &self,
        request: ApprovalRequest,
        cancel: CancellationToken,
    ) -> Option<ApprovalDecision> {
        self.ask_prompt(None, true, request, cancel).await
    }

    pub async fn ask_for_turn(
        &self,
        turn_id: Option<TurnId>,
        request: ApprovalRequest,
        cancel: CancellationToken,
    ) -> Option<ApprovalDecision> {
        self.ask_prompt(turn_id, false, request, cancel).await
    }

    async fn ask_prompt(
        &self,
        turn_id: Option<TurnId>,
        bind_active_turn: bool,
        request: ApprovalRequest,
        cancel: CancellationToken,
    ) -> Option<ApprovalDecision> {
        let id = ApprovalId(format!(
            "approval-{}-{}",
            self.instance,
            self.next.fetch_add(1, Ordering::Relaxed) + 1
        ));
        let (reply, answer) = oneshot::channel();
        self.tx
            .send(Message::Ask(Box::new(Prompt {
                id: id.clone(),
                turn_id,
                bind_active_turn,
                request,
                reply,
            })))
            .ok()?;
        // Withdraws on every exit, including a dropped future; answered ids are ignored.
        let _withdraw = Withdraw(&self.tx, id);
        tokio::select! {
            biased;
            _ = cancel.cancelled() => None,
            decision = answer => decision.ok(),
        }
    }
}

struct Withdraw<'a>(&'a mpsc::UnboundedSender<Message>, ApprovalId);

impl Drop for Withdraw<'_> {
    fn drop(&mut self) {
        let _ = self.0.send(Message::Withdraw(self.1.clone()));
    }
}

pub(crate) struct Prompt {
    pub id: ApprovalId,
    pub turn_id: Option<TurnId>,
    pub bind_active_turn: bool,
    pub request: ApprovalRequest,
    pub(crate) reply: oneshot::Sender<ApprovalDecision>,
}

/// The actor's queue; the head is the request shown to the client.
#[derive(Default)]
pub(crate) struct Queue(VecDeque<Prompt>);

impl Queue {
    pub fn update(&mut self, id: &ApprovalId, request: ApprovalRequest) {
        if let Some(prompt) = self.0.iter_mut().find(|prompt| &prompt.id == id) {
            prompt.request = request;
        }
    }
    pub fn head(&self) -> Option<&Prompt> {
        self.0.front()
    }

    pub fn apply(&mut self, message: Message) {
        match message {
            Message::Ask(prompt) => self.0.push_back(*prompt),
            Message::Withdraw(id) => self.settle(&id, None),
        }
    }

    pub fn answer(
        &mut self,
        id: &ApprovalId,
        turn_id: Option<&TurnId>,
        decision: ApprovalDecision,
    ) -> Result<(), String> {
        if let Some(provided) = turn_id {
            let Some(prompt) = self.0.iter().find(|prompt| &prompt.id == id) else {
                return Err(format!(
                    "Approval {} is no longer pending (turn {})",
                    id.0, provided.0
                ));
            };
            if prompt.turn_id.as_ref() != Some(provided) {
                let expected = prompt
                    .turn_id
                    .as_ref()
                    .map_or("none", |turn| turn.0.as_str());
                return Err(format!(
                    "Approval {} belongs to turn {expected}, not {}",
                    id.0, provided.0
                ));
            }
        }
        if self.head().is_some_and(|prompt| &prompt.id == id) {
            self.settle(id, Some(decision));
        }
        Ok(())
    }

    pub fn clear_turn(&mut self, turn_id: &TurnId) {
        let mut kept = VecDeque::with_capacity(self.0.len());
        for prompt in self.0.drain(..) {
            if prompt.turn_id.as_ref() == Some(turn_id) {
                let _ = prompt.reply.send(ApprovalDecision::Cancel);
            } else {
                kept.push_back(prompt);
            }
        }
        self.0 = kept;
    }

    /// Cancels everything, as when the thread changes.
    pub fn clear(&mut self) {
        for prompt in self.0.drain(..) {
            let _ = prompt.reply.send(ApprovalDecision::Cancel);
        }
    }

    fn settle(&mut self, id: &ApprovalId, decision: Option<ApprovalDecision>) {
        if let Some(index) = self.0.iter().position(|prompt| &prompt.id == id)
            && let Some(prompt) = self.0.remove(index)
            && let Some(decision) = decision
        {
            let _ = prompt.reply.send(decision);
        }
    }
}

/// The next message, or never once every asking side is gone.
pub(crate) async fn next(inbox: &mut Option<Inbox>) -> Option<Message> {
    match inbox {
        Some(Inbox(rx)) => rx.recv().await,
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info_request() -> ApprovalRequest {
        ApprovalRequest::Information {
            title: "t".into(),
            text: "body".into(),
        }
    }

    async fn next_prompt_id(interactions: &Interactions, inbox: &mut Inbox) -> ApprovalId {
        let cancel = CancellationToken::new();
        let mut fut = Box::pin(interactions.ask(info_request(), cancel.clone()));
        assert!(futures::poll!(&mut fut).is_pending());
        let Some(Message::Ask(prompt)) = inbox.0.recv().await else {
            panic!("expected Ask prompt");
        };
        let id = prompt.id;
        cancel.cancel();
        let _ = fut.await;
        id
    }

    #[tokio::test]
    async fn interactions_instances_generate_distinct_approval_ids() {
        let (first, mut first_inbox) = Interactions::new();
        let (second, mut second_inbox) = Interactions::new();

        let first_a = next_prompt_id(&first, &mut first_inbox).await;
        let second_a = next_prompt_id(&second, &mut second_inbox).await;
        assert!(first_a.0.starts_with("approval-"));
        assert!(second_a.0.starts_with("approval-"));
        assert_ne!(first_a, second_a);
    }

    #[test]
    fn queue_answer_errors_for_unknown_or_resolved_approval_when_turn_id_present() {
        let (reply, mut answer_rx) = oneshot::channel();
        let mut queue = Queue::default();
        let id = ApprovalId("approval-test-1".into());
        let turn = TurnId("turn-1".into());
        queue.apply(Message::Ask(Box::new(Prompt {
            id: id.clone(),
            turn_id: Some(turn.clone()),
            bind_active_turn: false,
            request: info_request(),
            reply,
        })));

        let unknown = ApprovalId("approval-unknown".into());
        let err = queue
            .answer(&unknown, Some(&turn), ApprovalDecision::AllowOnce)
            .expect_err("unknown approval with turn_id must error");
        assert!(err.contains("approval-unknown") && err.contains("no longer pending"));
        assert!(
            queue
                .answer(&unknown, None, ApprovalDecision::AllowOnce)
                .is_ok()
        );

        queue
            .answer(&id, Some(&turn), ApprovalDecision::AllowOnce)
            .expect("matching approval settles");
        assert_eq!(answer_rx.try_recv().ok(), Some(ApprovalDecision::AllowOnce));

        let expired = queue
            .answer(&id, Some(&turn), ApprovalDecision::AllowOnce)
            .expect_err("already resolved approval with turn_id must error");
        assert!(expired.contains(&id.0) && expired.contains("no longer pending"));
        assert!(queue.answer(&id, None, ApprovalDecision::AllowOnce).is_ok());
    }
}
