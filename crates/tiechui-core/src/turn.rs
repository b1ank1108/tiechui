use std::ops::ControlFlow;
use std::time::{Duration, Instant};

use tiechui_model::{Content, Message, ReasoningLevel, Role, StopReason, Usage};
use tiechui_module_api::{LifecycleEvent, RuntimeEvent};
use tiechui_protocol::*;
use tiechui_providers::{ErrorKind, ProviderError, TerminalRejection};
use tiechui_session::{EntryKind, ModelRef};
use tokio_util::sync::CancellationToken;

use super::compaction::CompactOutcome;
use super::loop_guard::LoopTrip;
use super::media_retry::{MAX_MEDIA_FALLBACK_STAGES, MediaFallbackState};
use super::runaway_guard::{RunawayGuard, ToolExecution};
use super::stream::{
    AttemptOutput, PreCommitBufferPolicy, RequestOutcome, ThinkingDropRetryContext,
};
use super::{
    RetryPolicy, SessionActor, TurnRequest, notification_history, provider_error,
    sleep_until_deadline, text_content, tool_calls,
};

pub(super) enum TurnSettlement {
    Completed,
    Interrupted,
    Failed(String, Option<TurnFailure>),
    BudgetExceeded(String),
    BudgetWrappedUp(String),
}

pub(super) fn provider_turn_failure(error: &ProviderError) -> Option<TurnFailure> {
    let (kind, resets_at) = match error.terminal_rejection {
        Some(TerminalRejection::Billing) => (TurnFailureKind::Billing, None),
        Some(TerminalRejection::UsageLimit) => (TurnFailureKind::UsageLimit, None),
        Some(TerminalRejection::ContentPolicy) => return None,
        None if error.kind == ErrorKind::RateLimit => {
            let resets_at = error.retry_after.map(|delay| {
                tiechui_session::now_ms()
                    .saturating_add(u64::try_from(delay.as_millis()).unwrap_or(u64::MAX))
            });
            (TurnFailureKind::RateLimit, resets_at)
        }
        None => return None,
    };
    Some(TurnFailure {
        kind,
        window_minutes: None,
        resets_at,
        login_command: None,
    })
}

pub(super) struct TurnLoopState {
    manual_retry: bool,
    continuation_active: bool,
    overflow_retried: bool,
    turn_started: Instant,
    tool_steps: u64,
    runaway_guard: RunawayGuard,
}

struct RequestResponse {
    message: Message,
    reason: StopReason,
    requested_model: ModelRef,
    origin: ModelRef,
    usage: Usage,
    reasoning: Option<ReasoningLevel>,
}

const MAX_ABNORMAL_COMPLETION_RETRIES: u32 = 2;

const THINKING_CONVERGENCE_HINT: &str = "Your previous attempt used the entire output token budget on internal reasoning without producing a visible response or tool call. Keep reasoning brief and directly provide the final answer or required tool call now.";

/// Step-scoped recovery budgets consumed across the current model step.
///
/// Overflow compaction never resets these counters. Policy `max_retries` bounds
/// transient backoff retries (including empty/thinking-only abnormal completions,
/// capped at 2). Structural recoveries—1 pre-commit thinking-loop silent retry and
/// up to 3 outbound media-degradation retries—use fixed per-step caps independent
/// of transient `max_retries` (so `max_retries = 0` disables transient/abnormal
/// retries while preserving bounded loop and media self-healing).
#[derive(Default)]
struct StepRecoveryBudget {
    retries: u32,
    ambiguous_retried: bool,
    abnormal_retries: u32,
    thinking_loop_retried: bool,
    media_fallback_retries: u8,
}

/// Request-copy state tied to the current message layout; reset when compaction rewrites messages.
#[derive(Default)]
struct RequestSlotState {
    convergence_hint: Option<&'static str>,
    media_fallback: MediaFallbackState,
}

#[derive(Default)]
struct RetryAttemptState {
    budget: StepRecoveryBudget,
    slots: RequestSlotState,
}

enum RequestErrorFlow {
    RetryNow,
    Settle(TurnSettlement),
}

enum RequestAttemptFlow {
    Done(RequestResponse),
    RetryNow,
    Settle(TurnSettlement),
}

impl From<RequestErrorFlow> for RequestAttemptFlow {
    fn from(flow: RequestErrorFlow) -> Self {
        match flow {
            RequestErrorFlow::RetryNow => Self::RetryNow,
            RequestErrorFlow::Settle(settlement) => Self::Settle(settlement),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AbnormalCompletion {
    EmptyEndTurn,
    PureThinkingMaxTokens,
}

fn has_visible_text_or_tool_call(message: &Message) -> bool {
    message.content.iter().any(|part| match part {
        Content::Text { text, .. } => !text.trim().is_empty(),
        Content::ToolCall(_) => true,
        _ => false,
    })
}

fn has_thinking(message: &Message, usage: Usage) -> bool {
    usage.reasoning > 0
        || message.content.iter().any(|part| match part {
            Content::Thinking {
                text,
                redacted,
                opaque,
            } => *redacted || !text.trim().is_empty() || opaque.is_some(),
            _ => false,
        })
}

fn classify_abnormal_completion(
    message: &Message,
    reason: StopReason,
    usage: Usage,
) -> Option<AbnormalCompletion> {
    if has_visible_text_or_tool_call(message) {
        return None;
    }
    match reason {
        StopReason::EndTurn => Some(AbnormalCompletion::EmptyEndTurn),
        StopReason::Length if has_thinking(message, usage) => {
            Some(AbnormalCompletion::PureThinkingMaxTokens)
        }
        _ => None,
    }
}

fn abnormal_completion_error(kind: AbnormalCompletion) -> ProviderError {
    let message = match kind {
        AbnormalCompletion::EmptyEndTurn => "empty response",
        AbnormalCompletion::PureThinkingMaxTokens => {
            "response exhausted output budget during reasoning"
        }
    };
    provider_error(ErrorKind::TransientNetwork, message)
}

fn decide_abnormal_retry_delay(
    error: &ProviderError,
    retries: u32,
    abnormal_retries: u32,
    manual_retry: bool,
    cancelled: bool,
    policy: &dyn RetryPolicy,
) -> Option<Duration> {
    if manual_retry || cancelled || abnormal_retries >= MAX_ABNORMAL_COMPLETION_RETRIES {
        return None;
    }
    policy.delay(error, retries)
}

/// Pure retry-delay decision for a failed model request.
pub(super) fn decide_retry_delay(
    error: &ProviderError,
    retries: u32,
    manual_retry: bool,
    ambiguous_retried: bool,
    policy: &dyn RetryPolicy,
) -> Option<Duration> {
    if !super::retry::is_retryable_error(error)
        || manual_retry
        || (error.kind == ErrorKind::AmbiguousRequest && ambiguous_retried)
    {
        return None;
    }
    policy.delay(error, retries)
}

fn assistant_text(message: &Message) -> String {
    message
        .content
        .iter()
        .filter_map(|part| match part {
            Content::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

impl SessionActor {
    fn cancelled_or_completed(&self) -> TurnSettlement {
        if self.cancel.is_cancelled() {
            TurnSettlement::Interrupted
        } else {
            TurnSettlement::Completed
        }
    }

    pub(super) async fn settle_turn(&mut self, settlement: TurnSettlement) -> Result<(), String> {
        match settlement {
            TurnSettlement::Completed => {
                self.complete(TurnStatus::Completed).await;
                Ok(())
            }
            TurnSettlement::Interrupted => {
                self.complete(TurnStatus::Interrupted).await;
                Ok(())
            }
            TurnSettlement::Failed(message, failure) => {
                self.fail_turn(message, failure).await;
                Ok(())
            }
            TurnSettlement::BudgetExceeded(reason) => self.stop_for_budget(reason).await,
            TurnSettlement::BudgetWrappedUp(reason) => self.finish_budget_wrap_up(reason).await,
        }
    }

    async fn open_turn_submission(
        &mut self,
        submission: TurnRequest,
        context: Vec<String>,
        previous_notification: Option<String>,
    ) -> Result<ControlFlow<TurnSettlement, bool>, String> {
        let model = super::model_display_id(&self.model);
        match submission {
            TurnRequest::Retry(id) => {
                self.open_turn(&id, model);
                self.turn_is_retry = true;
                self.record_manual_retry_anchor(previous_notification)
                    .await?;
                self.turn_context = context;
                if self.overrides.system.is_none() {
                    self.system_stale = true;
                }
                Ok(ControlFlow::Continue(true))
            }
            TurnRequest::Input(input) => {
                self.open_turn(&input.first().submission_id, model);
                self.retry_available = false;
                self.emit(EventKind::RetryAvailable { available: false });
                if !self.user(input, InputDelivery::FollowUp).await? {
                    return Ok(ControlFlow::Break(self.cancelled_or_completed()));
                }
                Ok(ControlFlow::Continue(false))
            }
        }
    }

    async fn apply_begin_turn_compaction(
        &mut self,
        state: &mut TurnLoopState,
    ) -> Result<Option<TurnSettlement>, String> {
        match self.auto_compact(true).await? {
            CompactOutcome::Stopped(message) => {
                self.emit(EventKind::Error { message });
                Ok(Some(TurnSettlement::Completed))
            }
            CompactOutcome::Terminal(message, failure) => {
                self.runtime(RuntimeEvent::Failure(message.clone())).await?;
                Ok(Some(TurnSettlement::Failed(message, failure)))
            }
            CompactOutcome::Compacted => self.apply_post_compaction_steering(state).await,
            CompactOutcome::NotCompacted => Ok(None),
        }
    }

    pub(super) async fn begin_turn(
        &mut self,
        submission: TurnRequest,
    ) -> Result<ControlFlow<TurnSettlement, TurnLoopState>, String> {
        let context = std::mem::take(&mut self.turn_context);
        let previous_notification = self.notification_turn.take();
        let manual_retry = match self
            .open_turn_submission(submission, context, previous_notification)
            .await?
        {
            ControlFlow::Continue(manual_retry) => manual_retry,
            ControlFlow::Break(settlement) => return Ok(ControlFlow::Break(settlement)),
        };
        let turn_started = Instant::now();
        self.turn_deadline = self
            .config
            .session
            .max_turn_duration_sec
            .map(|secs| tokio::time::Instant::now() + Duration::from_secs(secs));
        if let Some(reason) = self.duration_budget_exceeded(turn_started) {
            return Ok(ControlFlow::Break(TurnSettlement::BudgetExceeded(reason)));
        }
        let mut state = TurnLoopState {
            manual_retry,
            continuation_active: false,
            overflow_retried: false,
            turn_started,
            tool_steps: 0,
            runaway_guard: RunawayGuard::default(),
        };
        if let Some(settlement) = self.apply_begin_turn_compaction(&mut state).await? {
            return Ok(ControlFlow::Break(settlement));
        }
        if !self.cancel.is_cancelled()
            && let Some(reason) = self.duration_budget_exceeded(turn_started)
        {
            return Ok(ControlFlow::Break(TurnSettlement::BudgetExceeded(reason)));
        }
        Ok(ControlFlow::Continue(state))
    }

    async fn record_manual_retry_anchor(
        &mut self,
        previous_notification: Option<String>,
    ) -> Result<(), String> {
        if let Some(previous) = previous_notification {
            let id = self
                .append(EntryKind::Custom {
                    kind: notification_history::RETRY.into(),
                    data: serde_json::json!({ "previous": previous }),
                })
                .await?;
            self.notification_turn = Some(id.clone());
            self.turn_anchor = Some(id);
        } else {
            let id = self
                .append(EntryKind::Custom {
                    kind: notification_history::TURN_RETRY.into(),
                    data: serde_json::json!({}),
                })
                .await?;
            self.turn_anchor = Some(id);
        }
        Ok(())
    }

    pub(super) async fn run_turn_loop(
        &mut self,
        mut state: TurnLoopState,
    ) -> Result<TurnSettlement, String> {
        loop {
            self.drain_submissions().await?;
            if self.cancel.is_cancelled() {
                return Ok(TurnSettlement::Interrupted);
            }
            if let Some(reason) = self.duration_budget_exceeded(state.turn_started) {
                return Ok(TurnSettlement::BudgetExceeded(reason));
            }
            let response = match self.request_with_recovery(&mut state).await? {
                ControlFlow::Continue(response) => response,
                ControlFlow::Break(settlement) => return Ok(settlement),
            };
            if let ControlFlow::Break(settlement) =
                self.finish_turn_step(response, &mut state).await?
            {
                return Ok(settlement);
            }
        }
    }

    async fn request_with_recovery(
        &mut self,
        state: &mut TurnLoopState,
    ) -> Result<ControlFlow<TurnSettlement, RequestResponse>, String> {
        let mut attempt = RetryAttemptState::default();
        loop {
            match self.run_request_attempt(state, &mut attempt).await? {
                RequestAttemptFlow::Done(response) => return Ok(ControlFlow::Continue(response)),
                RequestAttemptFlow::RetryNow => {}
                RequestAttemptFlow::Settle(settlement) => {
                    return Ok(ControlFlow::Break(settlement));
                }
            }
        }
    }

    async fn handle_budget_timeout(
        &mut self,
        output: AttemptOutput,
        turn_started: Instant,
    ) -> Result<RequestAttemptFlow, String> {
        self.discard_staged_prefix_windows().await?;
        self.clear_fork_snapshot();
        self.audit_partial(
            output.message,
            output.origin,
            output.usage,
            output.reasoning,
            true,
        )
        .await?;
        self.clear_retry_available();
        let reason = self
            .duration_budget_exceeded(turn_started)
            .unwrap_or_else(|| {
                "Stopped tool loop after reaching session.max_turn_duration_sec.".into()
            });
        Ok(RequestAttemptFlow::Settle(TurnSettlement::BudgetExceeded(
            reason,
        )))
    }

    async fn run_request_attempt(
        &mut self,
        state: &mut TurnLoopState,
        attempt: &mut RetryAttemptState,
    ) -> Result<RequestAttemptFlow, String> {
        if let Some(reason) = self.duration_budget_exceeded(state.turn_started) {
            return Ok(RequestAttemptFlow::Settle(TurnSettlement::BudgetExceeded(
                reason,
            )));
        }
        let wrap_up_limit = self.budget_wrap_up_limit(state.tool_steps);
        let (output, outcome) = match self
            .execute_attempt_with_request_context(state, wrap_up_limit, attempt)
            .await?
        {
            ControlFlow::Continue(result) => result,
            ControlFlow::Break(settlement) => return Ok(RequestAttemptFlow::Settle(settlement)),
        };
        match outcome {
            RequestOutcome::Finished(reason) => {
                self.handle_request_completion(
                    RequestResponse {
                        message: output.message,
                        reason,
                        requested_model: output.requested_model,
                        origin: output.origin,
                        usage: output.usage,
                        reasoning: output.reasoning,
                    },
                    state,
                    attempt,
                )
                .await
            }
            RequestOutcome::LoopDetected(trip) => {
                self.handle_loop_detected(output, trip, state, attempt)
                    .await
            }
            RequestOutcome::BudgetTimeout => {
                self.handle_budget_timeout(output, state.turn_started).await
            }
            RequestOutcome::Error(error) => Ok(self
                .handle_request_error(output, error, state, attempt)
                .await?
                .into()),
        }
    }

    fn push_ephemeral_turn_hints(
        &mut self,
        state: &TurnLoopState,
        wrap_up_limit: Option<u64>,
        convergence_hint: Option<&'static str>,
    ) {
        if let Some(hint) = convergence_hint {
            self.turn_context.push(hint.into());
        }
        if let Some(limit) = wrap_up_limit {
            self.turn_context
                .push(Self::budget_wrap_up_instruction(state.tool_steps, limit));
        } else if let Some(reminder) = state.runaway_guard.pending_reminder() {
            self.turn_context.push(reminder.to_owned());
        }
    }

    fn pre_commit_buffer_policy(
        &self,
        state: &TurnLoopState,
        attempt: &RetryAttemptState,
    ) -> PreCommitBufferPolicy {
        if self.cancel.is_cancelled() {
            return PreCommitBufferPolicy::default();
        }
        let can_retry_drop = !state.manual_retry
            && self
                .config
                .retry
                .max_retries()
                .is_none_or(|max| attempt.budget.retries < max);
        PreCommitBufferPolicy {
            silent_thinking_loop: !attempt.budget.thinking_loop_retried,
            silent_thinking_drop: can_retry_drop.then_some(ThinkingDropRetryContext {
                retries: attempt.budget.retries,
                turn_started: state.turn_started,
            }),
        }
    }

    async fn execute_attempt_with_request_context(
        &mut self,
        state: &TurnLoopState,
        wrap_up_limit: Option<u64>,
        attempt: &mut RetryAttemptState,
    ) -> Result<ControlFlow<TurnSettlement, (AttemptOutput, RequestOutcome)>, String> {
        let turn_context_len = self.turn_context.len();
        if let Some(settlement) = self.run_before_request().await? {
            self.turn_context.truncate(turn_context_len);
            return Ok(ControlFlow::Break(settlement));
        }
        self.push_ephemeral_turn_hints(state, wrap_up_limit, attempt.slots.convergence_hint);
        let pre_commit = self.pre_commit_buffer_policy(state, attempt);
        let response = self
            .execute_model_request(
                &mut attempt.slots.media_fallback,
                pre_commit,
                wrap_up_limit.is_some(),
            )
            .await;
        self.turn_context.truncate(turn_context_len);
        Ok(ControlFlow::Continue(response?))
    }

    async fn settle_abnormal_completion(
        &mut self,
        response: RequestResponse,
        error: ProviderError,
        state: &mut TurnLoopState,
    ) -> Result<RequestAttemptFlow, String> {
        self.clear_fork_snapshot();
        let cancelled = self.cancel.is_cancelled();
        self.audit_partial(
            response.message,
            response.origin,
            response.usage,
            response.reasoning,
            cancelled,
        )
        .await?;
        if cancelled {
            return Ok(RequestAttemptFlow::Settle(TurnSettlement::Interrupted));
        }
        if let Some(settlement) = self.budget_failure_settlement(state, &error.to_string()) {
            return Ok(RequestAttemptFlow::Settle(settlement));
        }
        self.record_error_recovery_state(&error).await?;
        Ok(RequestAttemptFlow::Settle(
            self.fail_request_error(&error).await?,
        ))
    }

    async fn handle_request_completion(
        &mut self,
        response: RequestResponse,
        state: &mut TurnLoopState,
        attempt: &mut RetryAttemptState,
    ) -> Result<RequestAttemptFlow, String> {
        let Some(kind) =
            classify_abnormal_completion(&response.message, response.reason, response.usage)
        else {
            self.record_request_success(
                &response.requested_model,
                &response.origin,
                response.usage,
                state,
                &attempt.slots.media_fallback,
            )
            .await?;
            return Ok(RequestAttemptFlow::Done(response));
        };
        self.discard_staged_prefix_windows().await?;
        let error = abnormal_completion_error(kind);
        let Some(delay) = decide_abnormal_retry_delay(
            &error,
            attempt.budget.retries,
            attempt.budget.abnormal_retries,
            state.manual_retry,
            self.cancel.is_cancelled(),
            self.config.retry.as_ref(),
        ) else {
            return self
                .settle_abnormal_completion(response, error, state)
                .await;
        };
        self.clear_fork_snapshot();
        self.audit_partial(
            response.message,
            response.origin,
            response.usage,
            response.reasoning,
            false,
        )
        .await?;
        if let Some(reason) = self.duration_budget_exceeded(state.turn_started) {
            self.clear_retry_available();
            return Ok(RequestAttemptFlow::Settle(TurnSettlement::BudgetExceeded(
                reason,
            )));
        }
        attempt.budget.abnormal_retries += 1;
        if kind == AbnormalCompletion::PureThinkingMaxTokens {
            attempt.slots.convergence_hint = Some(THINKING_CONVERGENCE_HINT);
        }
        Ok(self
            .wait_retry_backoff(&error, delay, state.turn_started, attempt)
            .await?
            .into())
    }

    async fn handle_loop_detected(
        &mut self,
        output: AttemptOutput,
        trip: LoopTrip,
        state: &mut TurnLoopState,
        attempt: &mut RetryAttemptState,
    ) -> Result<RequestAttemptFlow, String> {
        if trip.pre_commit_thinking
            && !attempt.budget.thinking_loop_retried
            && !self.cancel.is_cancelled()
        {
            attempt.budget.thinking_loop_retried = true;
            self.discard_staged_prefix_windows().await?;
            self.clear_fork_snapshot();
            return Ok(RequestAttemptFlow::RetryNow);
        }
        let error = provider_error(ErrorKind::InvalidRequest, &trip.error_message());
        Ok(self
            .handle_request_error(output, error, state, attempt)
            .await?
            .into())
    }

    async fn run_before_request(&mut self) -> Result<Option<TurnSettlement>, String> {
        let outcome = self
            .lifecycle(LifecycleEvent::BeforeRequest, self.cancel.clone())
            .await?;
        self.turn_context.extend(outcome.context);
        if let Some(message) = outcome.stop {
            self.emit(EventKind::Error { message });
            return Ok(Some(TurnSettlement::Completed));
        }
        if self.cancel.is_cancelled() {
            return Ok(Some(TurnSettlement::Interrupted));
        }
        Ok(None)
    }

    async fn execute_model_request(
        &mut self,
        media_fallback: &mut MediaFallbackState,
        pre_commit: PreCommitBufferPolicy,
        forbid_tools: bool,
    ) -> Result<(AttemptOutput, RequestOutcome), String> {
        let (output, mut outcome) = self
            .request_attempt(Instant::now(), media_fallback, pre_commit, forbid_tools)
            .await?;
        if self.should_treat_length_as_overflow(
            &output.origin,
            &output.message,
            &outcome,
            output.usage,
        ) {
            outcome = RequestOutcome::Error(provider_error(
                ErrorKind::ContextOverflow,
                "Truncated response",
            ));
        }
        self.runtime(RuntimeEvent::Assistant {
            id: format!(
                "{}-{}-request-{}",
                self.thread.0, self.epoch.0, self.request_sequence
            ),
            usage: Some(output.usage),
            tools: outcome.is_ok() && !forbid_tools && !tool_calls(&output.message).is_empty(),
        })
        .await?;
        Ok((output, outcome))
    }

    fn should_treat_length_as_overflow(
        &self,
        origin: &ModelRef,
        message: &Message,
        outcome: &RequestOutcome,
        usage: Usage,
    ) -> bool {
        self.config.compaction.enabled
            && *origin == self.model
            && outcome.is_length()
            && !matches!(
                classify_abnormal_completion(message, StopReason::Length, usage),
                Some(AbnormalCompletion::PureThinkingMaxTokens)
            )
            && self
                .config
                .providers
                .get(&origin.provider)
                .is_some_and(|provider| {
                    usage.output < provider.capabilities(&origin.model).max_output
                })
    }

    async fn record_request_success(
        &mut self,
        requested_model: &ModelRef,
        origin: &ModelRef,
        usage: Usage,
        state: &mut TurnLoopState,
        media_fallback: &MediaFallbackState,
    ) -> Result<(), String> {
        self.commit_staged_prefix_windows().await?;
        media_fallback.record_success(requested_model, &self.media_cache);
        if usage.cache_read > 0 || usage.cache_write > 0 {
            self.touch_cache(origin.clone(), Instant::now());
        }
        self.retry_available = false;
        self.emit(EventKind::RetryAvailable { available: false });
        state.manual_retry = false;
        state.runaway_guard.consume_reminder();
        Ok(())
    }

    fn check_error_duration_budget(&mut self, turn_started: Instant) -> Option<RequestErrorFlow> {
        if !self.cancel.is_cancelled()
            && let Some(reason) = self.duration_budget_exceeded(turn_started)
        {
            self.clear_retry_available();
            return Some(RequestErrorFlow::Settle(TurnSettlement::BudgetExceeded(
                reason,
            )));
        }
        None
    }

    async fn handle_request_error(
        &mut self,
        output: AttemptOutput,
        error: ProviderError,
        state: &mut TurnLoopState,
        attempt: &mut RetryAttemptState,
    ) -> Result<RequestErrorFlow, String> {
        self.discard_staged_prefix_windows().await?;
        self.clear_fork_snapshot();
        let same_model = output.requested_model == self.model && output.origin == self.model;
        let same_requested_model = output.requested_model == self.model;
        let output_empty = output.message.content.is_empty();
        let cancelled = error.kind == ErrorKind::Cancelled || self.cancel.is_cancelled();
        self.audit_partial(
            output.message,
            output.origin,
            output.usage,
            output.reasoning,
            cancelled,
        )
        .await?;
        if let Some(flow) = self.check_error_duration_budget(state.turn_started) {
            return Ok(flow);
        }
        if let Some(flow) = self
            .try_overflow_recovery(&error, same_model, state, attempt)
            .await?
        {
            return Ok(flow);
        }
        if let Some(flow) = self.try_media_fallback(
            &error,
            &output.requested_model,
            same_requested_model,
            output_empty,
            attempt,
        ) {
            return Ok(flow);
        }
        self.resolve_retry_or_fail(&error, output.silent_drop_retry_delay, state, attempt)
            .await
    }

    fn try_media_fallback(
        &self,
        error: &ProviderError,
        requested_model: &ModelRef,
        same_requested_model: bool,
        output_empty: bool,
        attempt: &mut RetryAttemptState,
    ) -> Option<RequestErrorFlow> {
        if error.is_terminal_rejection()
            || !output_empty
            || !same_requested_model
            || self.cancel.is_cancelled()
            || attempt.budget.media_fallback_retries >= MAX_MEDIA_FALLBACK_STAGES
        {
            return None;
        }
        if attempt.slots.media_fallback.advance_on_rejection(
            error,
            requested_model,
            &self.media_cache,
        ) {
            attempt.budget.media_fallback_retries += 1;
            Some(RequestErrorFlow::RetryNow)
        } else {
            None
        }
    }

    fn clear_retry_available(&mut self) {
        if self.retry_available {
            self.retry_available = false;
            self.emit(EventKind::RetryAvailable { available: false });
        }
    }

    fn budget_failure_settlement(
        &mut self,
        state: &TurnLoopState,
        error_detail: &str,
    ) -> Option<TurnSettlement> {
        if let Some(reason) = self.duration_budget_exceeded(state.turn_started) {
            self.clear_retry_available();
            return Some(TurnSettlement::BudgetExceeded(reason));
        }
        if let Some(limit) = self.budget_wrap_up_limit(state.tool_steps) {
            self.clear_retry_available();
            return Some(TurnSettlement::BudgetExceeded(
                Self::budget_wrap_up_failure_reason(limit, error_detail),
            ));
        }
        None
    }

    async fn resolve_retry_or_fail(
        &mut self,
        error: &ProviderError,
        precomputed_delay: Option<Duration>,
        state: &TurnLoopState,
        attempt: &mut RetryAttemptState,
    ) -> Result<RequestErrorFlow, String> {
        if self.cancel.is_cancelled() || error.kind == ErrorKind::Cancelled {
            return Ok(RequestErrorFlow::Settle(TurnSettlement::Interrupted));
        }
        let delay = precomputed_delay.or_else(|| {
            decide_retry_delay(
                error,
                attempt.budget.retries,
                state.manual_retry,
                attempt.budget.ambiguous_retried,
                self.config.retry.as_ref(),
            )
        });
        if let Some(delay) = delay {
            self.record_error_recovery_state(error).await?;
            return self
                .wait_retry_backoff(error, delay, state.turn_started, attempt)
                .await;
        }
        if let Some(settlement) = self.budget_failure_settlement(state, &error.to_string()) {
            return Ok(RequestErrorFlow::Settle(settlement));
        }
        self.record_error_recovery_state(error).await?;
        Ok(RequestErrorFlow::Settle(
            self.fail_request_error(error).await?,
        ))
    }

    fn settle_overflow_compaction(
        &mut self,
        outcome: CompactOutcome,
        attempt: &mut RetryAttemptState,
    ) -> Option<RequestErrorFlow> {
        match outcome {
            CompactOutcome::Compacted => {
                // Only reset slot/prompt state tied to the rewritten message layout;
                // step-scoped recovery budgets remain consumed across compaction.
                attempt.slots.convergence_hint = None;
                attempt.slots.media_fallback.reset_slots();
                Some(RequestErrorFlow::RetryNow)
            }
            CompactOutcome::Stopped(message) => {
                self.emit(EventKind::Error { message });
                Some(RequestErrorFlow::Settle(TurnSettlement::Completed))
            }
            CompactOutcome::Terminal(message, failure) => Some(RequestErrorFlow::Settle(
                TurnSettlement::Failed(message, failure),
            )),
            CompactOutcome::NotCompacted => None,
        }
    }

    fn prepare_overflow_recovery(
        &self,
        error: &ProviderError,
        same_model: bool,
        state: &mut TurnLoopState,
    ) -> bool {
        if error.kind != ErrorKind::ContextOverflow || !same_model {
            return false;
        }
        if state.overflow_retried {
            self.emit_overflow_recovery_failed(&error.message);
            return false;
        }
        if !self.config.compaction.enabled || self.cancel.is_cancelled() {
            return false;
        }
        state.overflow_retried = true;
        true
    }

    async fn finalize_overflow_flow(
        &mut self,
        flow: Option<RequestErrorFlow>,
        state: &mut TurnLoopState,
    ) -> Result<Option<RequestErrorFlow>, String> {
        if matches!(flow, Some(RequestErrorFlow::RetryNow))
            && let Some(settlement) = self.apply_post_compaction_steering(state).await?
        {
            return Ok(Some(RequestErrorFlow::Settle(settlement)));
        }
        if let Some(RequestErrorFlow::Settle(TurnSettlement::Failed(ref message, _))) = flow {
            if let Some(settlement) = self.budget_failure_settlement(state, message) {
                return Ok(Some(RequestErrorFlow::Settle(settlement)));
            }
            self.runtime(RuntimeEvent::Failure(message.clone())).await?;
        }
        Ok(flow)
    }

    async fn try_overflow_recovery(
        &mut self,
        error: &ProviderError,
        same_model: bool,
        state: &mut TurnLoopState,
        attempt: &mut RetryAttemptState,
    ) -> Result<Option<RequestErrorFlow>, String> {
        if !self.prepare_overflow_recovery(error, same_model, state) {
            return Ok(None);
        }
        let outcome = self.compact(CompactionReason::Overflow, None, true).await?;
        if let Some(flow) = self.check_error_duration_budget(state.turn_started) {
            return Ok(Some(flow));
        }
        let flow = self.settle_overflow_compaction(outcome, attempt);
        self.finalize_overflow_flow(flow, state).await
    }

    fn emit_overflow_recovery_failed(&self, error_message: &str) {
        let detail = if error_message == "Truncated response" {
            "Truncated response recovery failed after one compact-and-retry attempt."
        } else {
            "Context overflow recovery failed after one compact-and-retry attempt. Try reducing context or switching to a larger-context model."
        };
        self.emit(EventKind::CompactionEnded {
            reason: CompactionReason::Overflow,
            aborted: false,
            error: Some(detail.into()),
            will_retry: false,
            paused: None,
        });
    }

    async fn record_error_recovery_state(&mut self, error: &ProviderError) -> Result<(), String> {
        if !self.cancel.is_cancelled() && error.kind != ErrorKind::Cancelled {
            self.retry_available = true;
        }
        if self.retry_available {
            self.record_recovery(error).await?;
            self.emit(EventKind::RetryAvailable { available: true });
        }
        Ok(())
    }

    async fn wait_retry_backoff(
        &mut self,
        error: &ProviderError,
        delay: Duration,
        turn_started: Instant,
        attempt: &mut RetryAttemptState,
    ) -> Result<RequestErrorFlow, String> {
        if let Some(reason) = self.duration_budget_exceeded(turn_started) {
            self.clear_retry_available();
            return Ok(RequestErrorFlow::Settle(TurnSettlement::BudgetExceeded(
                reason,
            )));
        }
        attempt.budget.ambiguous_retried |= error.kind == ErrorKind::AmbiguousRequest;
        attempt.budget.retries += 1;
        self.retry_event(attempt.budget.retries, Some(delay), &error.message);
        let cancel = self.cancel.clone();
        let wake = CancellationToken::new();
        let deadline = self.turn_deadline;
        self.retry_wake = Some(wake.clone());
        self.drive(async move {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => {},
                _ = wake.cancelled() => {},
                _ = sleep_until_deadline(deadline) => {},
                _ = tokio::time::sleep(delay) => {},
            }
        })
        .await?;
        self.retry_wake = None;
        if self.cancel.is_cancelled() {
            return Ok(RequestErrorFlow::Settle(TurnSettlement::Interrupted));
        }
        if let Some(reason) = self.duration_budget_exceeded(turn_started) {
            self.clear_retry_available();
            return Ok(RequestErrorFlow::Settle(TurnSettlement::BudgetExceeded(
                reason,
            )));
        }
        self.retry_event(attempt.budget.retries, None, &error.message);
        Ok(RequestErrorFlow::RetryNow)
    }

    async fn fail_request_error(
        &mut self,
        error: &ProviderError,
    ) -> Result<TurnSettlement, String> {
        if error.kind != ErrorKind::ContextOverflow
            && !error.is_terminal_rejection()
            && let CompactOutcome::Stopped(message) | CompactOutcome::Terminal(message, _) =
                self.auto_compact(false).await?
        {
            self.emit(EventKind::Error { message });
        }
        let message = error.to_string();
        self.runtime(RuntimeEvent::Failure(message.clone())).await?;
        Ok(TurnSettlement::Failed(
            message,
            provider_turn_failure(error),
        ))
    }

    async fn finish_turn_step(
        &mut self,
        response: RequestResponse,
        state: &mut TurnLoopState,
    ) -> Result<ControlFlow<TurnSettlement, ()>, String> {
        let wrap_up_limit = self.budget_wrap_up_limit(state.tool_steps);
        let last_message = assistant_text(&response.message);
        let has_tools = self
            .execute_response_tools(response, state, wrap_up_limit.is_some())
            .await?;
        if let Some(settlement) = self.post_tools_maintenance(has_tools, state).await? {
            return Ok(ControlFlow::Break(settlement));
        }
        if let Some(limit) = wrap_up_limit {
            return self.finish_wrap_up_step(last_message, limit, state).await;
        }
        self.continue_or_stop_turn(has_tools, last_message, state)
            .await
    }

    async fn continue_or_stop_turn(
        &mut self,
        has_tools: bool,
        last_message: String,
        state: &mut TurnLoopState,
    ) -> Result<ControlFlow<TurnSettlement, ()>, String> {
        match self.apply_steering_submission(state).await? {
            ControlFlow::Break(settlement) => Ok(ControlFlow::Break(settlement)),
            ControlFlow::Continue(true) => Ok(ControlFlow::Continue(())),
            ControlFlow::Continue(false) if has_tools => Ok(ControlFlow::Continue(())),
            ControlFlow::Continue(false) => self.check_before_stop(last_message, state).await,
        }
    }

    async fn finish_wrap_up_step(
        &mut self,
        last_message: String,
        limit: u64,
        state: &mut TurnLoopState,
    ) -> Result<ControlFlow<TurnSettlement, ()>, String> {
        if let Some(reason) = self.duration_budget_exceeded(state.turn_started) {
            return Ok(ControlFlow::Break(TurnSettlement::BudgetExceeded(reason)));
        }
        let settlement = match self.check_before_stop(last_message, state).await? {
            ControlFlow::Break(TurnSettlement::Completed) | ControlFlow::Continue(()) => {
                if let Some(reason) = self.duration_budget_exceeded(state.turn_started) {
                    TurnSettlement::BudgetExceeded(reason)
                } else {
                    TurnSettlement::BudgetWrappedUp(Self::budget_wrap_up_reason(limit))
                }
            }
            ControlFlow::Break(settlement) => settlement,
        };
        Ok(ControlFlow::Break(settlement))
    }

    async fn reject_budget_tool_calls(
        &mut self,
        calls: &[tiechui_model::ToolCall],
        detail: &str,
    ) -> Result<(), String> {
        for call in calls {
            let message = format!("Tool call \"{}\" was not executed: {detail}.", call.name);
            self.tool_result(call, super::error_output(message)).await?;
        }
        Ok(())
    }

    fn pending_turn_stop(&self, take: bool) -> Result<Option<String>, String> {
        let Some(turn) = &self.turn else {
            return Ok(None);
        };
        let mut stop = None;
        for interceptor in self.registry.lifecycle_interceptors() {
            if let Some(reason) = interceptor
                .pending_stop(&turn.id.0, take)
                .map_err(|error| error.to_string())?
                && stop.is_none()
            {
                stop = Some(reason);
            }
        }
        Ok(stop)
    }

    async fn check_post_tools_limits(
        &mut self,
        has_tools: bool,
        state: &TurnLoopState,
    ) -> Result<Option<TurnSettlement>, String> {
        self.drain_submissions().await?;
        if self.cancel.is_cancelled() {
            return Ok(Some(TurnSettlement::Interrupted));
        }
        if let Some(reason) = self.duration_budget_exceeded(state.turn_started) {
            return Ok(Some(TurnSettlement::BudgetExceeded(reason)));
        }
        if has_tools && let Some(reason) = self.steps_budget_exceeded(state.tool_steps) {
            return Ok(Some(TurnSettlement::BudgetExceeded(reason)));
        }
        Ok(None)
    }

    async fn run_post_tools_compaction(
        &mut self,
        allow_project: bool,
        turn_started: Instant,
    ) -> Result<Option<TurnSettlement>, String> {
        match self.auto_compact(allow_project).await? {
            CompactOutcome::Stopped(message) => {
                self.emit(EventKind::Error { message });
                return Ok(Some(TurnSettlement::Completed));
            }
            CompactOutcome::Terminal(message, failure) => {
                self.runtime(RuntimeEvent::Failure(message.clone())).await?;
                return Ok(Some(TurnSettlement::Failed(message, failure)));
            }
            CompactOutcome::Compacted => {
                self.drain_submissions().await?;
            }
            CompactOutcome::NotCompacted => {}
        }
        if self.cancel.is_cancelled() {
            return Ok(Some(TurnSettlement::Interrupted));
        }
        Ok(self
            .duration_budget_exceeded(turn_started)
            .map(TurnSettlement::BudgetExceeded))
    }

    async fn post_tools_maintenance(
        &mut self,
        has_tools: bool,
        state: &TurnLoopState,
    ) -> Result<Option<TurnSettlement>, String> {
        if let Some(settlement) = self.check_post_tools_limits(has_tools, state).await? {
            return Ok(Some(settlement));
        }
        let steering = self.queue.steering_ready(&self.queue_target());
        if has_tools && let Some(message) = self.pending_turn_stop(!steering)? {
            if !steering {
                self.emit(EventKind::Error { message });
                return Ok(Some(TurnSettlement::Completed));
            }
            return Ok(None);
        }
        self.run_post_tools_compaction(has_tools && !steering, state.turn_started)
            .await
    }

    fn budget_tool_rejection_detail(
        &self,
        state: &TurnLoopState,
        wrap_up: bool,
    ) -> Option<(&'static str, bool)> {
        if wrap_up {
            return Some((
                "tool calling is disabled during the final budget wrap-up step",
                true,
            ));
        }
        if self.steps_budget_exceeded(state.tool_steps).is_some() {
            return Some(("tool-step budget has been reached", false));
        }
        if self.duration_budget_exceeded(state.turn_started).is_some() {
            return Some(("turn duration budget has been exceeded", false));
        }
        None
    }

    async fn run_response_tool_calls(
        &mut self,
        response: &RequestResponse,
        calls: Vec<tiechui_model::ToolCall>,
    ) -> Result<Vec<ToolExecution>, String> {
        self.capture_fork_snapshot(
            &response.message,
            &response.origin,
            response.reason,
            response.reasoning,
        );
        self.last_wire_request = None;
        let fork_guard = ForkSnapshotReset(self.fork_snapshot.clone());
        let exec_result = self.execute(calls, response.reason).await;
        drop(fork_guard);
        exec_result
    }

    async fn execute_response_tools(
        &mut self,
        response: RequestResponse,
        state: &mut TurnLoopState,
        wrap_up: bool,
    ) -> Result<bool, String> {
        let calls = tool_calls(&response.message);
        let has_tools = !calls.is_empty();
        self.persist_assistant(
            response.message.clone(),
            response.origin.clone(),
            response.reason,
            response.usage,
            response.reasoning,
        )
        .await?;
        self.drain_submissions().await?;
        if !has_tools {
            self.clear_fork_snapshot();
            state.runaway_guard.clear_streaks();
            if wrap_up {
                state.tool_steps += 1;
            }
        } else if let Some((detail, count_step)) = self.budget_tool_rejection_detail(state, wrap_up)
        {
            self.clear_fork_snapshot();
            self.reject_budget_tool_calls(&calls, detail).await?;
            if count_step {
                state.tool_steps += 1;
            }
        } else {
            let executed = self.run_response_tool_calls(&response, calls).await?;
            state.tool_steps += 1;
            state.runaway_guard.observe_step(&executed);
        }
        Ok(has_tools)
    }

    async fn apply_post_compaction_steering(
        &mut self,
        state: &mut TurnLoopState,
    ) -> Result<Option<TurnSettlement>, String> {
        self.drain_submissions().await?;
        if self.cancel.is_cancelled() {
            return Ok(Some(TurnSettlement::Interrupted));
        }
        if let Some(reason) = self.duration_budget_exceeded(state.turn_started) {
            return Ok(Some(TurnSettlement::BudgetExceeded(reason)));
        }
        match self.apply_steering_submission(state).await? {
            ControlFlow::Break(settlement) => Ok(Some(settlement)),
            ControlFlow::Continue(_) => Ok(None),
        }
    }

    async fn apply_steering_submission(
        &mut self,
        state: &mut TurnLoopState,
    ) -> Result<ControlFlow<TurnSettlement, bool>, String> {
        let Some(steering) = self
            .queue
            .take_native(&self.queue_target(), InputDelivery::Steer)
        else {
            return Ok(ControlFlow::Continue(false));
        };
        self.publish_queue();
        if !self.user(steering, InputDelivery::Steer).await? {
            return Ok(ControlFlow::Break(self.cancelled_or_completed()));
        }
        state.continuation_active = false;
        state.runaway_guard.reset();
        Ok(ControlFlow::Continue(true))
    }

    async fn check_before_stop(
        &mut self,
        last_message: String,
        state: &mut TurnLoopState,
    ) -> Result<ControlFlow<TurnSettlement, ()>, String> {
        let outcome = self
            .lifecycle(
                LifecycleEvent::BeforeStop {
                    active: state.continuation_active,
                    last_message: Some(last_message),
                },
                self.cancel.clone(),
            )
            .await?;
        self.turn_context.extend(outcome.context);
        if self.cancel.is_cancelled() {
            return Ok(ControlFlow::Break(TurnSettlement::Interrupted));
        }
        if let Some(message) = outcome.stop {
            self.emit(EventKind::Error { message });
            return Ok(ControlFlow::Break(TurnSettlement::Completed));
        }
        if let Some(reason) = outcome.block {
            if let Some(budget_reason) = self.budget_exceeded(state.tool_steps, state.turn_started)
            {
                return Ok(ControlFlow::Break(TurnSettlement::BudgetExceeded(
                    budget_reason,
                )));
            }
            self.append_continuation_message(reason).await?;
            state.continuation_active = true;
            return Ok(ControlFlow::Continue(()));
        }
        Ok(ControlFlow::Break(TurnSettlement::Completed))
    }

    async fn append_continuation_message(&mut self, reason: String) -> Result<(), String> {
        self.append(EntryKind::Message {
            reasoning: None,
            usage: None,
            stop_reason: None,
            details: None,
            message: Message {
                role: Role::User,
                content: vec![text_content(reason)],
                opaque: None,
            },
            model: None,
        })
        .await?;
        Ok(())
    }
}

struct ForkSnapshotReset(
    std::sync::Arc<std::sync::Mutex<Option<std::sync::Arc<super::actors::ForkSnapshot>>>>,
);

impl Drop for ForkSnapshotReset {
    fn drop(&mut self) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct AlwaysRetry;
    impl RetryPolicy for AlwaysRetry {
        fn delay(&self, _: &ProviderError, _: u32) -> Option<Duration> {
            Some(Duration::from_millis(50))
        }
    }

    #[test]
    fn decide_retry_delay_enforces_manual_ambiguous_and_kind_guards() {
        let policy = AlwaysRetry;
        let rate_limit = provider_error(ErrorKind::RateLimit, "slow down");
        assert_eq!(
            decide_retry_delay(&rate_limit, 0, false, false, &policy),
            Some(Duration::from_millis(50))
        );
        assert_eq!(
            decide_retry_delay(&rate_limit, 0, true, false, &policy),
            None
        );

        let ambiguous = provider_error(ErrorKind::AmbiguousRequest, "unknown");
        assert_eq!(
            decide_retry_delay(&ambiguous, 0, false, false, &policy),
            Some(Duration::from_millis(50))
        );
        assert_eq!(
            decide_retry_delay(&ambiguous, 1, false, true, &policy),
            None
        );

        let auth = provider_error(ErrorKind::Auth, "bad key");
        assert_eq!(decide_retry_delay(&auth, 0, false, false, &policy), None);
        let overflow = provider_error(ErrorKind::ContextOverflow, "too big");
        assert_eq!(
            decide_retry_delay(&overflow, 0, false, false, &policy),
            None
        );
        let terminal = ProviderError::new(ErrorKind::RateLimit, "limit")
            .with_terminal_rejection(tiechui_providers::TerminalRejection::UsageLimit);
        assert_eq!(
            decide_retry_delay(&terminal, 0, false, false, &policy),
            None
        );
    }

    #[test]
    fn decide_retry_delay_stops_when_should_retry_is_false() {
        let policy = AlwaysRetry;
        for kind in [
            ErrorKind::RateLimit,
            ErrorKind::Overloaded,
            ErrorKind::TransientNetwork,
            ErrorKind::AmbiguousRequest,
        ] {
            let denied = ProviderError::new(kind, "stop").with_should_retry(false);
            assert_eq!(decide_retry_delay(&denied, 0, false, false, &policy), None);
            let allowed = ProviderError::new(kind, "retry").with_should_retry(true);
            assert_eq!(
                decide_retry_delay(&allowed, 0, false, false, &policy),
                Some(Duration::from_millis(50))
            );
        }
    }

    fn assistant_message(content: Vec<Content>) -> Message {
        Message {
            role: Role::Assistant,
            content,
            opaque: None,
        }
    }

    #[test]
    fn classify_abnormal_completion_distinguishes_empty_and_pure_thinking_cases() {
        let zero = Usage::default();
        let hidden_reasoning = Usage {
            output: 1000,
            reasoning: 1000,
            ..Usage::default()
        };
        let empty = assistant_message(vec![]);
        let whitespace = assistant_message(vec![text_content(" \n\t ".into())]);
        let thinking = assistant_message(vec![Content::Thinking {
            text: "reasoning".into(),
            redacted: false,
            opaque: None,
        }]);
        let redacted = assistant_message(vec![Content::Thinking {
            text: String::new(),
            redacted: true,
            opaque: None,
        }]);
        let encrypted_opaque = assistant_message(vec![Content::Thinking {
            text: String::new(),
            redacted: false,
            opaque: Some(tiechui_model::OpaqueData("encrypted_blob".into())),
        }]);
        let visible = assistant_message(vec![text_content("answer".into())]);
        let thinking_and_text = assistant_message(vec![
            Content::Thinking {
                text: "reasoning".into(),
                redacted: false,
                opaque: None,
            },
            text_content("partial".into()),
        ]);
        let tool = assistant_message(vec![Content::ToolCall(tiechui_model::ToolCall {
            id: "c1".into(),
            name: "read".into(),
            arguments: serde_json::json!({}),
            opaque: None,
        })]);

        assert_eq!(
            classify_abnormal_completion(&empty, StopReason::EndTurn, zero),
            Some(AbnormalCompletion::EmptyEndTurn)
        );
        assert_eq!(
            classify_abnormal_completion(&whitespace, StopReason::EndTurn, zero),
            Some(AbnormalCompletion::EmptyEndTurn)
        );
        assert_eq!(
            classify_abnormal_completion(&thinking, StopReason::EndTurn, zero),
            Some(AbnormalCompletion::EmptyEndTurn)
        );
        assert_eq!(
            classify_abnormal_completion(&visible, StopReason::EndTurn, zero),
            None
        );
        assert_eq!(
            classify_abnormal_completion(&tool, StopReason::EndTurn, zero),
            None
        );
        assert_eq!(
            classify_abnormal_completion(&thinking, StopReason::Length, zero),
            Some(AbnormalCompletion::PureThinkingMaxTokens)
        );
        assert_eq!(
            classify_abnormal_completion(&redacted, StopReason::Length, zero),
            Some(AbnormalCompletion::PureThinkingMaxTokens)
        );
        assert_eq!(
            classify_abnormal_completion(&encrypted_opaque, StopReason::Length, zero),
            Some(AbnormalCompletion::PureThinkingMaxTokens)
        );
        assert_eq!(
            classify_abnormal_completion(&empty, StopReason::Length, hidden_reasoning),
            Some(AbnormalCompletion::PureThinkingMaxTokens)
        );
        assert_eq!(
            classify_abnormal_completion(&empty, StopReason::Length, zero),
            None
        );
        assert_eq!(
            classify_abnormal_completion(&thinking_and_text, StopReason::Length, hidden_reasoning),
            None
        );
        assert_eq!(
            classify_abnormal_completion(&tool, StopReason::Length, hidden_reasoning),
            None
        );
    }

    #[test]
    fn decide_abnormal_retry_delay_enforces_cap_manual_cancel_and_policy_budget() {
        let policy = AlwaysRetry;
        let error = abnormal_completion_error(AbnormalCompletion::EmptyEndTurn);
        assert_eq!(
            decide_abnormal_retry_delay(&error, 0, 0, false, false, &policy),
            Some(Duration::from_millis(50))
        );
        assert_eq!(
            decide_abnormal_retry_delay(&error, 1, 1, false, false, &policy),
            Some(Duration::from_millis(50))
        );
        assert_eq!(
            decide_abnormal_retry_delay(&error, 2, 2, false, false, &policy),
            None
        );
        assert_eq!(
            decide_abnormal_retry_delay(&error, 0, 0, true, false, &policy),
            None
        );
        assert_eq!(
            decide_abnormal_retry_delay(&error, 0, 0, false, true, &policy),
            None
        );

        let zero = crate::BoundedRetry {
            max_retries: 0,
            initial_delay: Duration::ZERO,
            max_delay: Duration::ZERO,
        };
        assert_eq!(
            decide_abnormal_retry_delay(&error, 0, 0, false, false, &zero),
            None
        );
    }
}
