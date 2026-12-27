use std::sync::Arc;

use tiechui_protocol::{CompactionReason, EventKind, RuntimeLimitWindow};

use super::{Session, turn_state::TurnLog};
use crate::backend::BackendEvent;

type LimitsHookFn = dyn Fn(&str, Vec<RuntimeLimitWindow>) + Send + Sync;

#[derive(Clone)]
pub struct LimitsHook(Arc<LimitsHookFn>);

impl LimitsHook {
    pub fn new(f: impl Fn(&str, Vec<RuntimeLimitWindow>) + Send + Sync + 'static) -> Self {
        Self(Arc::new(f))
    }

    pub fn report(&self, runtime: &str, windows: Vec<RuntimeLimitWindow>) {
        (self.0)(runtime, windows);
    }
}

impl std::fmt::Debug for LimitsHook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("LimitsHook(..)")
    }
}

#[derive(Default)]
pub(super) struct RuntimeCompaction {
    running: bool,
}

impl RuntimeCompaction {
    pub(super) fn is_running(&self) -> bool {
        self.running
    }

    pub(super) fn start(&mut self, turns: &TurnLog) {
        if !self.running {
            self.running = true;
            turns.emit(EventKind::CompactionStarted {
                reason: CompactionReason::Threshold,
            });
        }
    }

    pub(super) fn finish(&mut self, aborted: bool, error: Option<String>, turns: &TurnLog) {
        if self.running {
            self.running = false;
            turns.emit(EventKind::CompactionEnded {
                reason: CompactionReason::Threshold,
                aborted,
                error,
                will_retry: false,
                paused: None,
            });
        }
    }
}

impl Session {
    pub(super) fn abort_runtime_compaction(&mut self) {
        self.runtime_compaction.finish(true, None, &self.turns);
    }

    pub(super) fn handle_runtime_status(&mut self, event: BackendEvent) -> Result<(), String> {
        match event {
            BackendEvent::Retry {
                attempt,
                max_retries,
                delay_ms,
                message,
                failure,
            } => {
                if let Some(turn_id) = self.turns.turn_id() {
                    self.turns.emit(EventKind::RequestRetry {
                        turn_id,
                        attempt,
                        max_retries,
                        delay_ms,
                        message,
                        failure,
                    });
                }
            }
            BackendEvent::CompactionStarted => {
                if !self.compaction.in_flight() {
                    self.runtime_compaction.start(&self.turns);
                }
            }
            BackendEvent::CompactionEnded { error } => {
                if !self.compaction.in_flight() {
                    self.runtime_compaction.finish(false, error, &self.turns);
                }
            }
            BackendEvent::Limits(windows) => {
                if let Some(hook) = &self.limits_hook {
                    hook.report(&self.runtime, windows);
                }
            }
            BackendEvent::ItemStarted(_)
            | BackendEvent::ItemDelta { .. }
            | BackendEvent::ItemCompleted(_)
            | BackendEvent::Plan(_)
            | BackendEvent::PromptCache(_)
            | BackendEvent::PromptCacheInvalidated(_)
            | BackendEvent::IdleCompactionRejected(_)
            | BackendEvent::Usage(_)
            | BackendEvent::ContextWindow(_)
            | BackendEvent::Commands(_)
            | BackendEvent::Models(_)
            | BackendEvent::OptionsNotRestored { .. }
            | BackendEvent::Extension { .. }
            | BackendEvent::Approval { .. }
            | BackendEvent::ApprovalWithdrawn { .. }
            | BackendEvent::Subagent(_)
            | BackendEvent::TurnActivity(_)
            | BackendEvent::NativeTurnId(_)
            | BackendEvent::TurnCompleted { .. }
            | BackendEvent::TurnSettings { .. }
            | BackendEvent::TurnStartAccepted { .. }
            | BackendEvent::TurnStartFailed { .. }
            | BackendEvent::SteerResolved { .. }
            | BackendEvent::Idle
            | BackendEvent::Exited(_)
            | BackendEvent::Error(_) => {}
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use tiechui_protocol::{
        InputDelivery, RuntimeCapabilities, RuntimeOption, RuntimeOptions, TurnFailure,
        TurnFailureKind, TurnStatus,
    };

    use super::super::tests::{WINDOW, completed, harness, is_turn_completed, started};
    use super::*;
    use crate::backend::{Steered, TurnStart};

    #[tokio::test]
    async fn runtime_retry_dropped_without_open_turn() {
        let mut h = harness(Steered::Accepted, RuntimeCapabilities::minimal(), WINDOW).await;
        h.backend
            .send(BackendEvent::Retry {
                attempt: 1,
                max_retries: Some(3),
                delay_ms: Some(500),
                message: "529 overloaded".into(),
                failure: None,
            })
            .await
            .unwrap();
        h.input("hello", InputDelivery::FollowUp).await;
        let seen = h.until(started).await;
        assert!(
            seen.iter()
                .all(|ev| !matches!(ev, EventKind::RequestRetry { .. })),
            "retry without an open turn must be dropped: {seen:?}"
        );
        h.backend.send(completed()).await.unwrap();
        h.until(is_turn_completed).await;
        h.shutdown.cancel();
        let _ = h.task.await;
    }

    #[tokio::test]
    async fn runtime_compaction_pairs_and_aborts_on_idle() {
        let mut h = harness(Steered::Accepted, RuntimeCapabilities::minimal(), WINDOW).await;
        for event in [
            BackendEvent::CompactionEnded {
                error: Some("stray".into()),
            },
            BackendEvent::CompactionStarted,
            BackendEvent::CompactionStarted,
            BackendEvent::Idle,
        ] {
            h.backend.send(event).await.unwrap();
        }
        let seen = h
            .until(|ev| matches!(ev, EventKind::CompactionEnded { .. }))
            .await;
        let starts = seen
            .iter()
            .filter(|ev| matches!(ev, EventKind::CompactionStarted { .. }))
            .count();
        let ends: Vec<_> = seen
            .iter()
            .filter_map(|ev| match ev {
                EventKind::CompactionEnded { aborted, error, .. } => {
                    Some((*aborted, error.clone()))
                }
                _ => None,
            })
            .collect();
        assert_eq!(starts, 1, "duplicate start must be ignored: {seen:?}");
        assert_eq!(ends, vec![(true, None)], "{seen:?}");
        h.shutdown.cancel();
        let _ = h.task.await;
    }

    #[tokio::test]
    async fn runtime_failure_cleared_when_options_rejected() {
        let mut h = harness(
            Steered::Accepted,
            RuntimeCapabilities {
                runtime_options: true,
                ..RuntimeCapabilities::minimal()
            },
            WINDOW,
        )
        .await;
        let mut model = crate::options::model_without_options("mock", "m", 0);
        model.runtime_options = Some(Box::new(tiechui_protocol::RuntimeModelOptions {
            efforts: vec![
                RuntimeOption {
                    value: "low".into(),
                    label: "low".into(),
                    description: None,
                },
                RuntimeOption {
                    value: "high".into(),
                    label: "high".into(),
                    description: None,
                },
            ],
            default_effort: Some("low".into()),
            service_tiers: Vec::new(),
            default_service_tier: None,
        }));
        h.backend
            .send(BackendEvent::Models(vec![model]))
            .await
            .unwrap();
        h.until(|ev| matches!(ev, EventKind::ModelsUpdated { .. }))
            .await;
        h.starts
            .lock()
            .unwrap()
            .push_back(Ok(TurnStart::Pending(7)));
        h.input("go", InputDelivery::FollowUp).await;
        h.until(started).await;
        h.backend
            .send(BackendEvent::TurnSettings {
                id: 7,
                options: RuntimeOptions {
                    effort: Some("high".into()),
                    service_tier: None,
                },
            })
            .await
            .unwrap();
        h.backend
            .send(BackendEvent::TurnCompleted {
                status: TurnStatus::Failed,
                error: Some("rate limited".into()),
                failure: Some(TurnFailure {
                    kind: TurnFailureKind::RateLimit,
                    window_minutes: None,
                    resets_at: None,
                    login_command: None,
                }),
            })
            .await
            .unwrap();
        let seen = h.until(is_turn_completed).await;
        let EventKind::TurnCompleted { turn } = seen.last().unwrap() else {
            panic!("missing TurnCompleted");
        };
        assert_eq!(turn.status, TurnStatus::Failed);
        assert!(
            turn.error.as_deref().is_some_and(|msg| msg.contains("low")),
            "{:?}",
            turn.error
        );
        assert_eq!(turn.failure, None);
        h.shutdown.cancel();
        let _ = h.task.await;
    }
}
