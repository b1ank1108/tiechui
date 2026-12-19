use tiechui_model::Role;
use tiechui_protocol::{IdleCompactionSkip, SubmissionId, TurnId};
use tiechui_session::{Entry, EntryKind};
use tokio::sync::{mpsc, oneshot};

use super::{Session, SessionOrigin};
use crate::{NativeOutcome, history};

pub struct SessionHistory(mpsc::Sender<Request>);

pub(super) enum Request {
    Fork {
        turn: TurnId,
        end: String,
        reply: oneshot::Sender<Result<SessionOrigin, String>>,
    },
    Branch {
        entry_id: String,
        submission: SubmissionId,
        reply: oneshot::Sender<Result<Option<SessionOrigin>, String>>,
    },
}

pub(super) fn channel() -> (SessionHistory, mpsc::Receiver<Request>) {
    let (tx, rx) = mpsc::channel(1);
    (SessionHistory(tx), rx)
}

impl SessionHistory {
    async fn request<T>(
        &self,
        make: impl FnOnce(oneshot::Sender<Result<T, String>>) -> Request,
    ) -> Result<T, String> {
        let (reply, result) = oneshot::channel();
        self.0
            .send(make(reply))
            .await
            .map_err(|_| "session ended")?;
        result.await.map_err(|_| "session ended")?
    }

    pub async fn fork(&self, turn: TurnId, end: String) -> Result<SessionOrigin, String> {
        self.request(|reply| Request::Fork { turn, end, reply })
            .await
    }

    /// Native reverts replay the current session. A returned origin requires reopening it.
    pub async fn branch(
        &self,
        entry_id: String,
        submission: SubmissionId,
    ) -> Result<Option<SessionOrigin>, String> {
        self.request(|reply| Request::Branch {
            entry_id,
            submission,
            reply,
        })
        .await
    }
}

impl Session {
    pub(super) async fn handle_history(&mut self, request: Request) {
        match request {
            Request::Fork { turn, end, reply } => {
                let _ = reply.send(self.fork_thread(turn, &end).await);
            }
            Request::Branch {
                entry_id,
                submission,
                reply,
            } => {
                let _ = reply.send(self.branch_to(entry_id, submission).await);
            }
        }
    }

    fn check_history_idle(&self) -> Result<(), String> {
        match self.pending_work() {
            Some(IdleCompactionSkip::PendingApproval) => Err("存在待决审批".into()),
            Some(IdleCompactionSkip::BackgroundWork) => Err("后台子代理仍在运行".into()),
            Some(IdleCompactionSkip::Busy) => Err("回合运行中".into()),
            None if !self.compaction.in_flight() => Ok(()),
            _ => Err("当前会话忙".into()),
        }
    }

    async fn fork_thread(&mut self, turn: TurnId, end: &str) -> Result<SessionOrigin, String> {
        self.check_history_idle()?;
        let store = self.store()?;
        let at_tip = store.current_leaf() == Some(end);
        let native = history::native_turn_for(store, &turn);
        let last = match &native {
            Some(turn) if turn.thread == self.started.external_id => Some(turn.id.as_str()),
            None if at_tip => None,
            _ => return Ok(self.handoff_origin(None)),
        };
        Ok(match self.backend.fork_thread(last, at_tip).await? {
            NativeOutcome::Native(thread_id) => SessionOrigin::Fork {
                thread_id,
                source: native,
            },
            NativeOutcome::Handoff => self.handoff_origin(None),
        })
    }

    fn handoff_origin(&self, branch_to: Option<String>) -> SessionOrigin {
        SessionOrigin::Handoff {
            from_thread_id: self.started.external_id.clone(),
            branch_to,
        }
    }

    async fn branch_to(
        &mut self,
        entry_id: String,
        submission: SubmissionId,
    ) -> Result<Option<SessionOrigin>, String> {
        self.check_history_idle()?;
        if self.revert_thread(&entry_id).await? == NativeOutcome::Handoff {
            return Ok(Some(self.handoff_origin(Some(entry_id))));
        }
        self.apply_branch(&entry_id, submission).await?;
        Ok(None)
    }

    async fn revert_thread(&mut self, entry_id: &str) -> Result<NativeOutcome<()>, String> {
        let store = self.store()?;
        let branch = store
            .path_to_root(store.current_leaf().unwrap_or(&store.header().id))
            .map_err(|error| error.to_string())?;
        let keep = if entry_id == store.header().id {
            0
        } else {
            branch
                .iter()
                .position(|e| e.id == entry_id)
                .ok_or_else(|| format!("{entry_id} is not on the current branch"))?
                + 1
        };
        let native_id = |entry: &&Entry| {
            history::native_turn_for(store, &TurnId(entry.id.clone()))
                .filter(|native| native.thread == self.started.external_id)
                .map(|native| native.id)
        };
        let Some(before) = branch
            .get(keep)
            .filter(|entry| starts_turn(entry))
            .and_then(native_id)
        else {
            return Ok(NativeOutcome::Handoff);
        };
        let last = branch[..keep]
            .iter()
            .rev()
            .find(|entry| starts_turn(entry))
            .and_then(native_id);
        self.backend.revert_thread(&before, last.as_deref()).await
    }

    async fn apply_branch(
        &mut self,
        entry_id: &str,
        submission: SubmissionId,
    ) -> Result<(), String> {
        self.store
            .as_mut()
            .ok_or("session store unavailable")?
            .branch_to(entry_id)
            .map_err(|error| error.to_string())?;
        self.append(EntryKind::Custom {
            kind: history::BRANCH_ENTRY.into(),
            data: serde_json::Value::Null,
        })
        .await?;
        (self.context, self.total) = history::usage(self.store()?);
        self.pending_handoff = crate::handoff::pending_handoff_for(
            self.store()?,
            &self.runtime,
            &self.started.external_id,
        );
        self.compaction = Default::default();
        self.turns.advance_epoch();
        let previous = self.turns.set_submission(Some(submission));
        let result = self.publish_thread(true).await;
        self.turns.set_submission(previous);
        result
    }
}

/// A root user message starts a turn. Steering input belongs to the running turn.
pub fn starts_turn(entry: &Entry) -> bool {
    matches!(
        &entry.kind,
        EntryKind::Message { message, details, .. }
            if message.role == Role::User
                && details.as_ref().and_then(|d| d.get("runtime.steer")) != Some(&serde_json::Value::Bool(true))
    )
}
