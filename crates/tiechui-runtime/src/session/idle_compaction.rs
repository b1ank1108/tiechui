use std::sync::Arc;

use tiechui_protocol::{
    CompactionReason, EventKind, IDLE_COMPACTION_EVENT, IdleCompactionEvent, IdleCompactionOutcome,
    IdleCompactionSkip, PromptCacheEvent, ThreadId, TurnStatus,
};
use tokio::sync::watch;

use super::{Session, turn_state::TurnLog};
use crate::claude::cache::{HOUR_SECS, now_ms, wait_until};

const HOUR_MS: u64 = HOUR_SECS * 1000;
const MIN_CONTEXT: u64 = 200_000;

type HostCheckFn = dyn Fn(&ThreadId) -> Option<IdleCompactionSkip> + Send + Sync;

#[derive(Clone)]
pub struct IdleCompactionPolicy {
    pub enabled: watch::Receiver<bool>,
    pub check_host: Arc<HostCheckFn>,
}

impl std::fmt::Debug for IdleCompactionPolicy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IdleCompactionPolicy")
            .field("enabled", &*self.enabled.borrow())
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Copy)]
pub(super) struct Request {
    last_request_at: u64,
    context_tokens: u64,
}

impl Request {
    fn ineligible_reason(self, ttl: Option<u64>, status: TurnStatus) -> Option<IdleCompactionSkip> {
        let now = now_ms();
        match ttl {
            None => Some(IdleCompactionSkip::NoEvidence),
            Some(ttl) if ttl != HOUR_SECS => Some(IdleCompactionSkip::ShortTtl),
            _ if self.context_tokens < MIN_CONTEXT => Some(IdleCompactionSkip::BelowThreshold),
            _ if status != TurnStatus::Completed => Some(IdleCompactionSkip::TurnFailed),
            _ if now >= self.expires_at() => Some(IdleCompactionSkip::Expired),
            _ if now > self.due_at() => Some(IdleCompactionSkip::Busy),
            _ => None,
        }
    }

    fn due_at(self) -> u64 {
        self.last_request_at.saturating_add(HOUR_MS * 9 / 10)
    }

    fn expires_at(self) -> u64 {
        self.last_request_at.saturating_add(HOUR_MS)
    }

    fn report(self, turns: &TurnLog, outcome: IdleCompactionOutcome) {
        let event = IdleCompactionEvent {
            last_request_at: self.last_request_at,
            context_tokens: self.context_tokens,
            at: now_ms(),
            outcome,
        };
        turns.emit_extension(IDLE_COMPACTION_EVENT.into(), serde_json::json!(event));
    }
}

#[derive(Default)]
pub(super) enum State {
    #[default]
    Inactive,
    Observed(Request, Option<u64>),
    Scheduled(Request),
    Sending(Request, u64),
    Sent(Request),
}

impl State {
    pub(super) fn observe(&mut self, event: PromptCacheEvent) {
        if self.in_flight() {
            return;
        }
        *self = match event {
            PromptCacheEvent::Measured {
                last_request_at,
                context_tokens,
                ttl_secs,
            } => Self::Observed(
                Request {
                    last_request_at,
                    context_tokens,
                },
                Some(ttl_secs),
            ),
            PromptCacheEvent::None {
                last_request_at,
                context_tokens,
            } => Self::Observed(
                Request {
                    last_request_at,
                    context_tokens,
                },
                None,
            ),
            PromptCacheEvent::Reset => Self::Inactive,
        };
    }

    pub(super) async fn wait(
        &self,
        policy: &mut Option<IdleCompactionPolicy>,
        thread: &ThreadId,
    ) -> Option<IdleCompactionSkip> {
        let (Self::Scheduled(request), Some(policy)) = (self, policy) else {
            return std::future::pending().await;
        };
        tokio::select! {
            biased;
            _ = policy.enabled.changed() => return Some(IdleCompactionSkip::Disabled),
            () = wait_until(request.due_at()) => {}
        }
        let check = policy.check_host.clone();
        let thread = thread.clone();
        tokio::task::spawn_blocking(move || check(&thread))
            .await
            .unwrap_or(Some(IdleCompactionSkip::ConfigUnavailable))
    }

    pub(super) fn accept(&mut self, id: u64, turns: &TurnLog) -> bool {
        if let Self::Sending(request, pending) = *self
            && pending == id
        {
            request.report(turns, IdleCompactionOutcome::Sent);
            *self = Self::Sent(request);
            return true;
        }
        false
    }

    pub(super) fn in_flight(&self) -> bool {
        matches!(self, Self::Sending(..) | Self::Sent(_))
    }

    pub(super) fn finish(&mut self, outcome: IdleCompactionOutcome, turns: &TurnLog) {
        let (Self::Sending(request, _) | Self::Sent(request)) = *self else {
            return;
        };
        *self = Self::Inactive;
        turns.emit(EventKind::CompactionEnded {
            reason: CompactionReason::Threshold,
            aborted: !matches!(outcome, IdleCompactionOutcome::Succeeded),
            error: match &outcome {
                IdleCompactionOutcome::Failed { reason }
                | IdleCompactionOutcome::Rejected { reason } => Some(reason.clone()),
                _ => None,
            },
            will_retry: false,
            paused: None,
        });
        request.report(turns, outcome);
    }
}

impl Session {
    pub(super) fn cancel_compaction(&mut self, reason: IdleCompactionSkip) {
        let (State::Scheduled(request) | State::Observed(request, _)) = self.compaction else {
            return;
        };
        if matches!(self.compaction, State::Scheduled(_)) || self.compaction_enabled() {
            request.report(&self.turns, IdleCompactionOutcome::Skipped { reason });
        }
        self.compaction = State::Inactive;
    }

    fn compaction_enabled(&self) -> bool {
        self.idle_compaction.as_ref().is_some_and(|policy| {
            matches!(policy.enabled.has_changed(), Ok(false)) && *policy.enabled.borrow()
        })
    }

    pub(super) fn schedule_compaction(&mut self, status: TurnStatus) {
        let State::Observed(request, ttl) = self.compaction else {
            return;
        };
        self.compaction = State::Inactive;
        let Some(policy) = &mut self.idle_compaction else {
            return;
        };
        if !*policy.enabled.borrow_and_update() {
            return;
        }
        let reason = request
            .ineligible_reason(ttl, status)
            .or_else(|| (!self.queue.is_empty()).then_some(IdleCompactionSkip::Queued))
            .or_else(|| {
                (!self.backend.idle_compaction_available())
                    .then_some(IdleCompactionSkip::Unsupported)
            });
        if let Some(reason) = reason {
            request.report(&self.turns, IdleCompactionOutcome::Skipped { reason });
            return;
        }
        self.compaction = State::Scheduled(request);
        request.report(
            &self.turns,
            IdleCompactionOutcome::Scheduled {
                due_at: request.due_at(),
                expires_at: request.expires_at(),
            },
        );
    }

    fn compaction_blocker(&self, request: Request, now: u64) -> Option<IdleCompactionSkip> {
        if !self.compaction_enabled() {
            return Some(IdleCompactionSkip::Disabled);
        }
        if now >= request.expires_at() {
            return Some(IdleCompactionSkip::Expired);
        }
        if !self.backend.idle_compaction_available() {
            return Some(IdleCompactionSkip::Unsupported);
        }
        self.pending_work()
    }

    fn has_queued_or_pending(&self) -> bool {
        !self.queue.is_empty()
            || !self.pending_steers.is_empty()
            || self.session_inbox.has_pending()
    }

    pub(super) fn pending_work(&self) -> Option<IdleCompactionSkip> {
        if self.has_queued_or_pending() {
            return Some(IdleCompactionSkip::Queued);
        }
        if !self.approvals.is_empty() {
            return Some(IdleCompactionSkip::PendingApproval);
        }
        if !self.active_subagents.is_empty() {
            return Some(IdleCompactionSkip::BackgroundWork);
        }
        if self.turns.is_open() || self.starting_turn.is_some() || self.interrupt_at.is_some() {
            return Some(IdleCompactionSkip::Busy);
        }
        self.backend
            .has_background_work()
            .then_some(IdleCompactionSkip::BackgroundWork)
    }

    pub(super) fn try_idle_compaction(&mut self, host_blocker: Option<IdleCompactionSkip>) {
        let State::Scheduled(request) = self.compaction else {
            return;
        };
        let now = now_ms();
        if let Some(reason) = host_blocker.or_else(|| self.compaction_blocker(request, now)) {
            self.compaction = State::Inactive;
            request.report(&self.turns, IdleCompactionOutcome::Skipped { reason });
            return;
        }
        if now < request.due_at() {
            return;
        }
        self.compaction = State::Inactive;
        match self.backend.start_idle_compaction() {
            Ok(id) => {
                self.compaction = State::Sending(request, id);
                self.turns.emit(EventKind::CompactionStarted {
                    reason: CompactionReason::Threshold,
                });
            }
            Err(reason) => request.report(&self.turns, IdleCompactionOutcome::Failed { reason }),
        }
    }
}
