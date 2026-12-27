mod prepare;

use super::*;
use tiechui_module_api::{
    CompactionConfig, CompactionContext, CompactionOutcome, CompactionPreparation,
    CompactionResult, RestoreContext, RestoredContext, ToolError,
};

/// Reductions of one operation's summary input; each omits at least one more round.
const MAX_SHRINKS: u32 = 2;
/// Consecutive automatic failures on one source state before automatic compaction pauses.
const MAX_FAILURES: u32 = 3;
/// Usage of a failed operation's summary requests; it counts toward the thread total but is
/// no context anchor.
pub(super) const FAILED_SUMMARY_USAGE: &str = "failed_summary_usage";

pub(super) fn should_compact(tokens: u64, window: u64, config: &CompactionConfig) -> bool {
    config.enabled
        && window > 0
        && (config.reserve_tokens > window || tokens > window.saturating_sub(config.reserve_tokens))
}

pub(super) fn cold_threshold(window: u64, config: &CompactionConfig) -> Option<u64> {
    let ratio = config.cold_threshold_ratio?;
    (config.enabled && window > 0 && ratio.is_finite() && ratio > 0.0 && ratio <= 1.0)
        .then(|| ((window as f64) * ratio).floor() as u64)
}

pub(super) fn should_compact_cold(
    tokens: u64,
    window: u64,
    config: &CompactionConfig,
    cache_cold: bool,
) -> bool {
    cache_cold && cold_threshold(window, config).is_some_and(|limit| tokens > limit)
}

fn text_tokens(text: &str) -> u64 {
    tiechui_providers::estimate::messages([&Message {
        role: Role::User,
        content: vec![text_content(text.to_owned())],
        opaque: None,
    }])
}

/// Pauses automatic compaction until the latest model-visible entry changes.
#[derive(Default)]
pub(super) struct Breaker {
    source: Option<String>,
    failures: u32,
    stalled: bool,
}

impl Breaker {
    fn paused(&self, source: &Option<String>) -> bool {
        self.source == *source && (self.failures >= MAX_FAILURES || self.stalled)
    }

    /// Returns whether this failure pauses automatic compaction.
    fn fail(&mut self, source: Option<String>) -> bool {
        if self.source != source {
            *self = Self {
                source,
                ..Self::default()
            };
        }
        self.failures += 1;
        self.failures == MAX_FAILURES
    }
}

pub(super) enum CompactOutcome {
    Compacted,
    NotCompacted,
    Stopped(String),
    Terminal(String, Option<TurnFailure>),
}

#[cfg(test)]
impl CompactOutcome {
    pub(super) fn is_compacted(&self) -> bool {
        matches!(self, Self::Compacted)
    }
}

enum CompactError {
    Cancelled,
    Stopped(String),
    Terminal(String, Option<TurnFailure>),
    Failed(String),
}

impl From<String> for CompactError {
    fn from(message: String) -> Self {
        if message == "Compaction cancelled" {
            Self::Cancelled
        } else {
            Self::Failed(message)
        }
    }
}

fn compaction_failure_prefix(reason: CompactionReason) -> &'static str {
    match reason {
        CompactionReason::Manual => "Compaction failed",
        CompactionReason::Threshold => "Auto-compaction failed",
        CompactionReason::Overflow => "Context overflow recovery failed",
    }
}

fn should_auto_compact(
    input_tokens: u64,
    prefix_tokens: u64,
    window: u64,
    settings: &CompactionConfig,
    cache_cold: bool,
) -> bool {
    let normal = should_compact(input_tokens, window, settings)
        && !should_compact(prefix_tokens, window, settings);
    let cold = should_compact_cold(input_tokens, window, settings, cache_cold)
        && !should_compact_cold(prefix_tokens, window, settings, cache_cold);
    normal || cold
}

/// One logical compaction; retries and shrinks share its request budget.
struct Operation {
    reason: CompactionReason,
    retries: u32,
    shrinks: u32,
    usage: Usage,
    omitted: Vec<serde_json::Value>,
}

impl SessionActor {
    fn compaction_settings(&self) -> CompactionConfig {
        self.config.compaction.for_model(&self.model.model.0)
    }

    pub(super) async fn context_tokens(&mut self, allow_project: bool) -> Result<u64, String> {
        let view = self
            .prepare_request_view(
                std::time::Instant::now(),
                allow_project,
                tool_window::WindowMode::Preview,
            )
            .await?;
        Ok(view.input_tokens)
    }

    /// Maintenance entries such as usage, recovery and checkpoints leave the source unchanged.
    fn compaction_source(&self) -> Result<Option<String>, String> {
        let store = self.store()?;
        Ok(store
            .path_to_root(store.current_leaf().unwrap_or(&store.header().id))
            .map_err(|error| error.to_string())?
            .into_iter()
            .rev()
            .find(|entry| {
                entry.kind.context_message().is_some() && !self.excluded.contains(&entry.id)
            })
            .map(|entry| entry.id.clone()))
    }

    fn progress(&self, operation: &Operation, phase: CompactionPhase) {
        self.emit(EventKind::CompactionProgress {
            reason: operation.reason,
            phase,
            retries: operation.retries,
            shrinks: operation.shrinks,
        });
    }

    pub(super) async fn auto_compact(
        &mut self,
        allow_project: bool,
    ) -> Result<CompactOutcome, String> {
        if self.cancel.is_cancelled() || !self.config.compaction.enabled {
            return Ok(CompactOutcome::NotCompacted);
        }
        let window = self.model_info(&self.model).context_window;
        let settings = self.compaction_settings();
        let now = std::time::Instant::now();
        let cache_cold = self.is_cache_cold(now);
        let view = self
            .prepare_request_view(now, allow_project, tool_window::WindowMode::Preview)
            .await?;
        if should_auto_compact(
            view.input_tokens,
            view.prefix_tokens,
            window,
            &settings,
            cache_cold,
        ) {
            return self.compact(CompactionReason::Threshold, None, false).await;
        }
        Ok(CompactOutcome::NotCompacted)
    }

    async fn prepare_compaction_input(&mut self) -> Result<Option<prepare::Prepared>, String> {
        let tokens_before = self.context_tokens(false).await?;
        Ok(prepare::prepare(
            self.store()?,
            &self.excluded,
            self.compaction_settings().keep_recent_tokens,
            tokens_before,
        ))
    }

    fn diagnose_empty_compaction(&self) -> Result<CompactError, String> {
        let already_compacted = self.store()?.entries().iter().any(|entry| {
            Some(entry.id.as_str()) == self.store.as_ref().and_then(|store| store.current_leaf())
                && matches!(entry.kind, EntryKind::Compaction { .. })
        });
        Ok(if already_compacted {
            CompactError::Failed("Already compacted".into())
        } else {
            CompactError::Failed("Nothing to compact (session too small)".into())
        })
    }

    async fn record_failed_summary_usage(&mut self, usage: Usage) -> Result<(), String> {
        self.append(EntryKind::Custom {
            kind: FAILED_SUMMARY_USAGE.into(),
            data: serde_json::to_value(usage).map_err(|e| e.to_string())?,
        })
        .await?;
        add_usage(&mut self.total, usage);
        self.publish_session();
        Ok(())
    }

    async fn execute_compaction_operation(
        &mut self,
        prepared: Option<prepare::Prepared>,
        reason: CompactionReason,
        instructions: Option<String>,
        will_retry: bool,
    ) -> Result<Result<(), CompactError>, String> {
        self.compacting = true;
        self.emit(EventKind::CompactionStarted { reason });
        let mut operation = Operation {
            reason,
            retries: 0,
            shrinks: 0,
            usage: Usage::default(),
            omitted: vec![],
        };
        let result = if let Some(prepared) = prepared {
            self.compact_inner(prepared, &mut operation, instructions, will_retry)
                .await
        } else {
            Err(self.diagnose_empty_compaction()?)
        };
        self.compacting = false;
        if result.is_err() && operation.usage != Usage::default() {
            self.record_failed_summary_usage(operation.usage).await?;
        }
        Ok(result)
    }

    pub(super) async fn compact(
        &mut self,
        reason: CompactionReason,
        instructions: Option<String>,
        will_retry: bool,
    ) -> Result<CompactOutcome, String> {
        let source = self.compaction_source()?;
        if reason == CompactionReason::Manual {
            self.breaker = Breaker::default();
        } else if self.breaker.paused(&source) {
            return Ok(CompactOutcome::NotCompacted);
        }
        let prepared = self.prepare_compaction_input().await?;
        if prepared.is_none() && reason != CompactionReason::Manual {
            return Ok(CompactOutcome::NotCompacted);
        }
        let result = self
            .execute_compaction_operation(prepared, reason, instructions, will_retry)
            .await?;
        self.settle_compact(reason, source, will_retry, result)
            .await
    }

    fn compaction_failure_paused(
        &mut self,
        reason: CompactionReason,
        source: Option<String>,
        resume: &str,
    ) -> Option<String> {
        (reason != CompactionReason::Manual && self.breaker.fail(source)).then(|| {
            format!(
                "Automatic compaction paused after {MAX_FAILURES} consecutive failures on the same history; {resume}."
            )
        })
    }

    async fn check_compaction_stalled(
        &mut self,
        source: Option<String>,
        resume: &str,
    ) -> Result<Option<String>, String> {
        let window = self.model_info(&self.model).context_window;
        let settings = self.compaction_settings();
        let tokens = self.context_tokens(false).await?;
        if should_compact(tokens, window, &settings) {
            self.breaker = Breaker {
                source,
                failures: 0,
                stalled: true,
            };
            Ok(Some(format!(
                "Automatic compaction paused: the context is still {tokens} tokens after the checkpoint, above the {} token threshold; {resume}.",
                window.saturating_sub(settings.reserve_tokens)
            )))
        } else {
            self.breaker = Breaker::default();
            Ok(None)
        }
    }

    fn settle_compact_error(
        &mut self,
        reason: CompactionReason,
        source: Option<String>,
        resume: &str,
        cancelled: bool,
        error: CompactError,
    ) -> (bool, Option<String>, Option<String>, CompactOutcome) {
        if cancelled {
            return (true, None, None, CompactOutcome::NotCompacted);
        }
        match error {
            CompactError::Cancelled => (true, None, None, CompactOutcome::NotCompacted),
            CompactError::Stopped(message) => (
                false,
                Some(format!("{}: {message}", compaction_failure_prefix(reason))),
                None,
                CompactOutcome::Stopped(message),
            ),
            CompactError::Terminal(message, failure) => (
                false,
                Some(format!("{}: {message}", compaction_failure_prefix(reason))),
                self.compaction_failure_paused(reason, source, resume),
                CompactOutcome::Terminal(message, failure),
            ),
            CompactError::Failed(message) => (
                false,
                Some(format!("{}: {message}", compaction_failure_prefix(reason))),
                self.compaction_failure_paused(reason, source, resume),
                CompactOutcome::NotCompacted,
            ),
        }
    }

    async fn settle_compact(
        &mut self,
        reason: CompactionReason,
        source: Option<String>,
        will_retry: bool,
        result: Result<(), CompactError>,
    ) -> Result<CompactOutcome, String> {
        let resume = "it resumes after new input or a model response, or run /compact";
        let cancelled = self.cancel.is_cancelled();
        let compacted = result.is_ok();
        let (aborted, error, paused, outcome) = match result {
            Ok(()) => {
                let paused = if cancelled {
                    None
                } else {
                    self.check_compaction_stalled(source, resume).await?
                };
                (cancelled, None, paused, CompactOutcome::Compacted)
            }
            Err(error) => self.settle_compact_error(reason, source, resume, cancelled, error),
        };
        self.emit(EventKind::CompactionEnded {
            reason,
            aborted,
            error,
            will_retry: compacted && will_retry,
            paused,
        });
        Ok(outcome)
    }

    async fn run_before_compact_hooks(
        &mut self,
        context: &CompactionContext,
    ) -> Result<Option<CompactionResult>, CompactError> {
        let mut supplied = None;
        for compactor in self.registry.clone().compactors() {
            let cancel = self.cancel.child_token();
            let deadline = self.turn_deadline;
            let outcome = self
                .drive(async {
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => Err(ToolError("Compaction cancelled".into())),
                        _ = sleep_until_deadline(deadline) => {
                            cancel.cancel();
                            Err(ToolError("Compaction cancelled".into()))
                        }
                        result = compactor.before_compact(context, cancel.clone()) => result,
                    }
                })
                .await?
                .map_err(|e| e.to_string())?;
            match outcome {
                CompactionOutcome::Continue => {}
                CompactionOutcome::Cancel => return Err(CompactError::Cancelled),
                CompactionOutcome::Stop(reason) => return Err(CompactError::Stopped(reason)),
                CompactionOutcome::Summary(result) => supplied = Some(result),
            }
        }
        Ok(supplied)
    }

    fn build_compaction_context(
        &self,
        preparation: CompactionPreparation,
        instructions: Option<String>,
        reason: CompactionReason,
        will_retry: bool,
    ) -> Result<CompactionContext, CompactError> {
        let store = self.store()?;
        Ok(CompactionContext {
            lifecycle: LifecycleContext {
                session_id: self.thread.0.clone(),
                turn_id: self
                    .turn
                    .as_ref()
                    .map(|turn| turn.id.0.clone())
                    .unwrap_or_default(),
                cwd: store.header().cwd.clone(),
                transcript_path: Some(store.path().to_owned()),
                model: self.model.model.0.clone(),
            },
            branch: self.branch_view()?,
            preparation,
            instructions,
            reason,
            will_retry,
        })
    }

    async fn resolve_compaction_summary(
        &mut self,
        context: &CompactionContext,
        sources: &[String],
        has_retained: bool,
        operation: &mut Operation,
    ) -> Result<(CompactionResult, bool), CompactError> {
        self.progress(operation, CompactionPhase::Prepare);
        let supplied = self.run_before_compact_hooks(context).await?;
        if supplied
            .as_ref()
            .is_some_and(|result| result.summary.trim().is_empty())
        {
            return Err(CompactError::Failed(
                "Extension supplied an empty summary".into(),
            ));
        }
        let from_extension = supplied.is_some();
        self.progress(operation, CompactionPhase::Summarize);
        let result = if let Some(result) = supplied {
            result
        } else {
            self.generate_summary(
                &context.preparation,
                sources,
                has_retained,
                context.instructions.as_deref(),
                operation,
            )
            .await?
        };
        Ok((result, from_extension))
    }

    fn verify_compaction_branch(
        &self,
        model: &ModelRef,
        messages: &[Message],
        first_kept_entry_id: &str,
    ) -> Result<(), CompactError> {
        if self.model != *model || self.store()?.build_context_excluding(&self.excluded) != messages
        {
            return Err(CompactError::Failed(
                "Session changed during compaction".into(),
            ));
        }
        let store = self.store()?;
        if !store
            .path_to_root(store.current_leaf().unwrap_or(&self.thread.0))
            .map_err(|e| e.to_string())?
            .iter()
            .any(|entry| entry.id == first_kept_entry_id)
        {
            return Err(CompactError::Failed(
                "First kept entry is not on the current branch".into(),
            ));
        }
        Ok(())
    }

    fn record_compaction_usage(&mut self, usage: Usage) {
        add_usage(&mut self.total, usage);
        if self.turn.is_some() {
            add_usage(&mut self.turn_total, usage);
        }
        if is_non_zero_usage(usage)
            && let Some(turn) = &self.turn
        {
            self.emit(EventKind::TokenUsageUpdated {
                turn_id: turn.id.clone(),
                last: tokens(usage),
                total: tokens(self.total),
                turn_total: Some(tokens(self.turn_total)),
            });
        }
    }

    async fn commit_compaction_checkpoint(
        &mut self,
        mut result: CompactionResult,
        restored: Vec<RestoredContext>,
        from_extension: bool,
    ) -> Result<(), CompactError> {
        attach_restored_details(&mut result.details, &restored);
        let degraded = result.details["degraded"] == true;
        let id = self
            .append(EntryKind::Compaction {
                summary: result.summary.clone(),
                first_kept_entry_id: Some(result.first_kept_entry_id),
                system_message: None,
                tokens_before: result.tokens_before,
                usage: result.usage,
                details: result.details,
                from_extension,
            })
            .await?;
        self.notify_prefix_window_reset("compaction").await?;
        if let Some(usage) = result.usage {
            self.record_compaction_usage(usage);
        }
        self.context = None;
        self.last_request = None;
        self.cached_projection = None;
        self.cache_touch.clear();
        self.clear_fork_snapshot();
        self.usage_prefixes.clear();
        self.retry_available = false;
        self.emit(EventKind::RetryAvailable { available: false });
        self.item(KnownItem::Compaction {
            id: ItemId(id),
            summary: result.summary,
            tokens_before: result.tokens_before,
            degraded,
        });
        self.publish_session();
        Ok(())
    }

    async fn compact_inner(
        &mut self,
        prepared: prepare::Prepared,
        operation: &mut Operation,
        instructions: Option<String>,
        will_retry: bool,
    ) -> Result<(), CompactError> {
        let messages = self.store()?.build_context_excluding(&self.excluded);
        let model = self.model.clone();
        let context = self.build_compaction_context(
            prepared.preparation,
            instructions,
            operation.reason,
            will_retry,
        )?;
        let (result, from_extension) = self
            .resolve_compaction_summary(
                &context,
                &prepared.sources,
                !prepared.retained.is_empty(),
                operation,
            )
            .await?;
        if self.cancel.is_cancelled() {
            return Err(CompactError::Cancelled);
        }
        self.progress(operation, CompactionPhase::Restore);
        let restored = self
            .restore_context(
                &context,
                prepared.retained,
                prepared.restored,
                &result.summary,
            )
            .await?;
        if self.cancel.is_cancelled() {
            return Err(CompactError::Cancelled);
        }
        self.verify_compaction_branch(&model, &messages, &result.first_kept_entry_id)?;
        self.progress(operation, CompactionPhase::Commit);
        self.commit_compaction_checkpoint(result, restored, from_extension)
            .await
    }

    /// Contributors re-supply context the checkpoint loses, within half the remaining headroom.
    async fn restore_context(
        &mut self,
        context: &CompactionContext,
        retained: Vec<Message>,
        previous: Vec<RestoredContext>,
        summary: &str,
    ) -> Result<Vec<RestoredContext>, String> {
        let window = self.model_info(&self.model).context_window;
        let threshold = window.saturating_sub(self.compaction_settings().reserve_tokens);
        let base = text_tokens(summary) + tiechui_providers::estimate::messages(&retained);
        let total_tokens = (window / 10).min(threshold.saturating_sub(base) / 2);
        if total_tokens == 0 {
            return Ok(vec![]);
        }
        let restore = RestoreContext {
            lifecycle: context.lifecycle.clone(),
            summarized: context
                .preparation
                .messages
                .iter()
                .chain(&context.preparation.turn_prefix)
                .cloned()
                .collect(),
            retained,
            previous,
            item_tokens: (window / 40).min(total_tokens),
            total_tokens,
            estimate: text_tokens,
        };
        let mut items = Vec::new();
        for compactor in self.registry.clone().compactors() {
            let cancel = self.cancel.child_token();
            let deadline = self.turn_deadline;
            items.extend(
                self.drive(async {
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => Err(ToolError("Compaction cancelled".into())),
                        _ = sleep_until_deadline(deadline) => {
                            cancel.cancel();
                            Err(ToolError("Compaction cancelled".into()))
                        }
                        result = compactor.restore(&restore, cancel.clone()) => result,
                    }
                })
                .await?
                .map_err(|e| e.to_string())?,
            );
        }
        let mut keys = HashSet::new();
        let mut spent = 0;
        items.retain(|item| {
            let tokens = text_tokens(&item.text);
            let keep = tokens <= restore.item_tokens
                && spent + tokens <= restore.total_tokens
                && keys.insert(item.key.clone());
            if keep {
                spent += tokens;
            }
            keep
        });
        Ok(items)
    }

    async fn generate_summary(
        &mut self,
        preparation: &CompactionPreparation,
        sources: &[String],
        has_retained: bool,
        instructions: Option<&str>,
        operation: &mut Operation,
    ) -> Result<CompactionResult, CompactError> {
        let (history_sources, prefix_sources) = sources.split_at(preparation.messages.len());
        let history = self
            .summarize_history(
                preparation,
                history_sources,
                has_retained,
                instructions,
                operation,
            )
            .await?;
        let summary = if preparation.turn_prefix.is_empty() {
            history
        } else {
            let text = self
                .summarize(
                    &preparation.turn_prefix,
                    prefix_sources,
                    None,
                    instructions,
                    true,
                    operation,
                )
                .await?;
            format!("{history}\n\n---\n\n**Turn Context (split turn):**\n\n{text}")
        };
        Ok(finalize_summary(summary, preparation, operation))
    }

    async fn summarize_history(
        &mut self,
        preparation: &CompactionPreparation,
        history_sources: &[String],
        has_retained: bool,
        instructions: Option<&str>,
        operation: &mut Operation,
    ) -> Result<String, CompactError> {
        if preparation.messages.is_empty() {
            return Ok(preparation
                .previous_summary
                .clone()
                .unwrap_or_else(|| "No prior history.".into()));
        }
        if preparation.turn_prefix.is_empty()
            && let Some(summary) = self
                .try_warm_summary(
                    preparation.previous_summary.as_deref(),
                    instructions,
                    has_retained,
                    operation,
                )
                .await?
        {
            return Ok(summary);
        }
        self.summarize(
            &preparation.messages,
            history_sources,
            preparation.previous_summary.as_deref(),
            instructions,
            false,
            operation,
        )
        .await
    }

    async fn run_summary_request(
        &mut self,
        provider: Arc<dyn ModelProvider>,
        request: ModelRequest,
    ) -> Result<Result<(Message, StopReason, Usage), ProviderError>, String> {
        let cancel = self.cancel.child_token();
        let deadline = self.turn_deadline;
        self.drive(async move {
            tokio::select! {
                biased;
                _ = sleep_until_deadline(deadline) => {
                    cancel.cancel();
                    Err(provider_error(ErrorKind::Cancelled, "Compaction cancelled"))
                }
                result = complete(provider, request, cancel.clone()) => result,
            }
        })
        .await
    }

    fn check_summary_error(&self, label: &str, error: &ProviderError) -> Result<(), CompactError> {
        if self.cancel.is_cancelled() || error.kind == ErrorKind::Cancelled {
            return Err(CompactError::Cancelled);
        }
        if error.is_terminal_rejection() {
            return Err(CompactError::Terminal(
                format!("{label} failed: {error}"),
                turn::provider_turn_failure(error),
            ));
        }
        Ok(())
    }

    fn fit_summary_request(
        &self,
        label: &str,
        omittable_costs: &[u64],
        target: u64,
        omitted: &mut usize,
        operation: &mut Operation,
        build: impl Fn(usize) -> ModelRequest,
    ) -> Result<(ModelRequest, u64), CompactError> {
        let start = *omitted;
        let mut request = build(*omitted);
        let mut tokens = tiechui_providers::estimate::messages(&request.messages);
        while tokens > target && *omitted < omittable_costs.len() {
            let mut excess = tokens - target;
            while excess > 0 && *omitted < omittable_costs.len() {
                excess = excess.saturating_sub(omittable_costs[*omitted].max(1));
                *omitted += 1;
            }
            request = build(*omitted);
            tokens = tiechui_providers::estimate::messages(&request.messages);
        }
        if tokens > target {
            return Err(CompactError::Failed(format!(
                "{label} input is about {tokens} tokens, above its {target} token budget, and no earlier round can be omitted"
            )));
        }
        if *omitted > start {
            if operation.shrinks == MAX_SHRINKS {
                return Err(CompactError::Failed(format!(
                    "{label} input still does not fit after {MAX_SHRINKS} reductions"
                )));
            }
            operation.shrinks += 1;
            self.progress(operation, CompactionPhase::Summarize);
        }
        Ok((request, tokens))
    }

    fn shrink_summary_target(
        &self,
        label: &str,
        error: &ProviderError,
        next_target: Option<u64>,
        operation: &mut Operation,
    ) -> Result<u64, CompactError> {
        // The estimate undercounted this input: omit half of what may still be omitted.
        let Some(next_target) = next_target else {
            return Err(CompactError::Failed(format!("{label} failed: {error}")));
        };
        if operation.shrinks == MAX_SHRINKS
            || self
                .config
                .retry
                .max_retries()
                .is_some_and(|max| operation.retries >= max)
        {
            return Err(CompactError::Failed(format!("{label} failed: {error}")));
        }
        operation.retries += 1;
        Ok(next_target)
    }

    async fn recover_summary_error(
        &mut self,
        label: &str,
        error: &ProviderError,
        next_target: Option<u64>,
        target: &mut u64,
        ambiguous: &mut bool,
        operation: &mut Operation,
    ) -> Result<(), CompactError> {
        self.check_summary_error(label, error)?;
        if error.kind == ErrorKind::ContextOverflow {
            *target = self.shrink_summary_target(label, error, next_target, operation)?;
            return Ok(());
        }
        if self.wait_summary_retry(error, ambiguous, operation).await? {
            return Ok(());
        }
        Err(CompactError::Failed(format!("{label} failed: {error}")))
    }

    /// Omits the oldest whole rounds after the opening request until the input fits, at most
    /// `MAX_SHRINKS` times per operation. Only this request copy changes; the session does not.
    async fn summarize(
        &mut self,
        messages: &[Message],
        sources: &[String],
        previous: Option<&str>,
        instructions: Option<&str>,
        split: bool,
        operation: &mut Operation,
    ) -> Result<String, CompactError> {
        let label = if split {
            "Turn prefix summarization"
        } else {
            "Summarization"
        };
        let provider = self
            .config
            .providers
            .get(&self.model.provider)
            .cloned()
            .ok_or_else(|| CompactError::Failed("unknown provider".into()))?;
        let rounds = prepare::rounds(messages);
        let parts: Vec<_> = rounds
            .iter()
            .map(|round| prepare::serialize(&messages[round.clone()]))
            .collect();
        let costs: Vec<_> = parts.iter().map(|part| text_tokens(part)).collect();
        // The opening request carries the intent and the last round the latest state.
        let pinned = usize::from(messages.first().is_some_and(|m| m.role == Role::User));
        let last = rounds.len().saturating_sub(1).max(pinned);
        // The summary needs output room, but never more than the model can generate.
        let mut target = self.summary_target(provider.as_ref());
        let mut omitted = 0;
        let mut ambiguous = false;
        loop {
            if self.cancel.is_cancelled() {
                return Err(CompactError::Cancelled);
            }
            let (request, tokens) = self.fit_summary_request(
                label,
                &costs[pinned..last],
                target,
                &mut omitted,
                operation,
                |omitted| {
                    let count = omitted_message_count(&rounds, pinned, omitted);
                    self.summary_request(prepare::prompt(
                        &prepare::conversation(&parts, pinned, omitted, count),
                        previous,
                        instructions,
                        split,
                    ))
                },
            )?;
            match self.run_summary_request(provider.clone(), request).await? {
                Ok((message, reason, usage)) => {
                    add_usage(&mut operation.usage, usage);
                    return finish_summary_response(
                        label,
                        &message,
                        reason,
                        &rounds[pinned..pinned + omitted],
                        sources,
                        operation,
                    );
                }
                Err(error) => {
                    let spare: u64 = costs[pinned + omitted..last].iter().sum();
                    let next_target = (spare > 0).then(|| tokens.saturating_sub(spare.div_ceil(2)));
                    self.recover_summary_error(
                        label,
                        &error,
                        next_target,
                        &mut target,
                        &mut ambiguous,
                        operation,
                    )
                    .await?;
                }
            }
        }
    }

    fn summary_target(&self, provider: &dyn ModelProvider) -> u64 {
        let capabilities = provider.capabilities(&self.model.model);
        capabilities.context_window.saturating_sub(
            self.compaction_settings()
                .reserve_tokens
                .min(capabilities.max_output),
        )
    }

    fn warm_summary_reasoning(&self, provider: &dyn ModelProvider) -> Option<ReasoningLevel> {
        if self.thinking.is_some() && provider.warm_cache_preserves_thinking(&self.model.model) {
            self.levels(&self.model)
                .into_iter()
                .flatten()
                .next()
                .or(self.thinking)
        } else {
            None
        }
    }

    fn can_warm_summarize_projections(
        &self,
        now: std::time::Instant,
        tools: &[tiechui_model::ToolSpec],
        system: Option<&Message>,
    ) -> Result<bool, String> {
        if self.registry.projections().is_empty() {
            return Ok(true);
        }
        if self.has_fold_barrier()? {
            return Ok(false);
        }
        let key = self.projection_key(now, tools, system)?;
        Ok(self
            .try_reuse_projection(&key, false)?
            .is_some_and(|(_, _, projected)| !projected))
    }

    async fn build_warm_summary_request(
        &mut self,
        provider: &dyn ModelProvider,
        previous: Option<&str>,
        instructions: Option<&str>,
        has_retained: bool,
        target: u64,
    ) -> Result<Option<ModelRequest>, String> {
        let Some(committed) = self
            .last_committed_prefix
            .as_ref()
            .filter(|prefix| prefix.model == self.model)
            .cloned()
        else {
            return Ok(None);
        };
        let now = std::time::Instant::now();
        if !self.can_warm_summarize_projections(now, &committed.tools, committed.system.as_ref())? {
            return Ok(None);
        }
        let model = self.model.clone();
        let view = self
            .assemble_request_view_for_model(
                now,
                false,
                &model,
                tool_window::WindowMode::ReadOnly,
                committed.tools,
                committed.system,
            )
            .await?;
        if view.projected {
            return Ok(None);
        }
        let mut messages = view.messages[..view.durable].to_vec();
        if !messages.iter().any(|m| m.role != Role::System) {
            return Ok(None);
        }
        let mut media_fallback = crate::media_retry::MediaFallbackState::default();
        media_fallback.prepare_outbound(&mut messages, &self.model, &self.media_cache);
        messages.push(Message {
            role: Role::User,
            content: vec![text_content(warm_summary_prompt(
                previous,
                instructions,
                has_retained,
            ))],
            opaque: None,
        });
        let tokens = tiechui_providers::estimate::input(&messages, &view.tools);
        if tokens > target {
            return Ok(None);
        }
        let cache_key = self
            .overrides
            .cache_key
            .clone()
            .or_else(|| Some(self.thread.0.clone()));
        Ok(Some(ModelRequest {
            disable_cache: false,
            short_cache: self.config.short_cache,
            temporary_tail: 1,
            cache_key,
            model: self.model.model.clone(),
            messages,
            input_tokens: Some(tokens),
            tools: view.tools,
            forbid_tools: true,
            max_output: None,
            reasoning: self.warm_summary_reasoning(provider),
        }))
    }

    async fn wait_summary_retry(
        &mut self,
        error: &ProviderError,
        ambiguous: &mut bool,
        operation: &mut Operation,
    ) -> Result<bool, String> {
        let retryable = matches!(
            error.kind,
            ErrorKind::RateLimit
                | ErrorKind::Overloaded
                | ErrorKind::TransientNetwork
                | ErrorKind::AmbiguousRequest
        ) && !(*ambiguous && error.kind == ErrorKind::AmbiguousRequest);
        let delay = retryable
            .then(|| self.config.retry.delay(error, operation.retries))
            .flatten();
        let Some(delay) = delay else {
            return Ok(false);
        };
        *ambiguous |= error.kind == ErrorKind::AmbiguousRequest;
        operation.retries += 1;
        self.retry_event(operation.retries, Some(delay), &error.message);
        self.progress(operation, CompactionPhase::Summarize);
        let cancel = self.cancel.clone();
        let deadline = self.turn_deadline;
        self.drive(async move {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => {},
                _ = sleep_until_deadline(deadline) => {},
                _ = tokio::time::sleep(delay) => {},
            }
        })
        .await?;
        if self.cancel.is_cancelled()
            || self
                .turn_deadline
                .is_some_and(|d| tokio::time::Instant::now() >= d)
        {
            return Err("Compaction cancelled".into());
        }
        self.retry_event(operation.retries, None, &error.message);
        Ok(true)
    }

    async fn execute_warm_summary(
        &mut self,
        provider: Arc<dyn ModelProvider>,
        request: ModelRequest,
        operation: &mut Operation,
    ) -> Result<Option<String>, CompactError> {
        let mut ambiguous = false;
        loop {
            if self.cancel.is_cancelled() {
                return Err(CompactError::Cancelled);
            }
            let error = match self
                .run_summary_request(provider.clone(), request.clone())
                .await?
            {
                Ok((message, reason, usage)) => {
                    add_usage(&mut operation.usage, usage);
                    return Ok(valid_summary_text(&message, reason));
                }
                Err(error) => error,
            };
            self.check_summary_error("Summarization", &error)?;
            if matches!(
                error.kind,
                ErrorKind::ContextOverflow
                    | ErrorKind::InvalidRequest
                    | ErrorKind::AmbiguousRequest
            ) {
                return Ok(None);
            }
            if !self
                .wait_summary_retry(&error, &mut ambiguous, operation)
                .await?
            {
                return Err(CompactError::Failed(format!(
                    "Summarization failed: {error}"
                )));
            }
        }
    }

    async fn try_warm_summary(
        &mut self,
        previous: Option<&str>,
        instructions: Option<&str>,
        has_retained: bool,
        operation: &mut Operation,
    ) -> Result<Option<String>, CompactError> {
        if operation.reason == CompactionReason::Overflow
            || !self.is_cache_warm(std::time::Instant::now())
        {
            return Ok(None);
        }
        let provider = self
            .config
            .providers
            .get(&self.model.provider)
            .cloned()
            .ok_or_else(|| CompactError::Failed("unknown provider".into()))?;
        let target = self.summary_target(provider.as_ref());
        let Some(request) = self
            .build_warm_summary_request(
                provider.as_ref(),
                previous,
                instructions,
                has_retained,
                target,
            )
            .await?
        else {
            return Ok(None);
        };
        self.execute_warm_summary(provider, request, operation)
            .await
    }

    fn summary_request(&self, prompt: String) -> ModelRequest {
        ModelRequest {
            disable_cache: true,
            short_cache: false,
            temporary_tail: 0,
            cache_key: None,
            model: self.model.model.clone(),
            messages: vec![
                Message {
                    role: Role::System,
                    content: vec![text_content(include_str!("system.txt").into())],
                    opaque: None,
                },
                Message {
                    role: Role::User,
                    content: vec![text_content(prompt)],
                    opaque: None,
                },
            ],
            tools: vec![],
            forbid_tools: false,
            input_tokens: None,
            max_output: None,
            reasoning: self.thinking,
        }
    }
}

fn finalize_summary(
    mut summary: String,
    preparation: &CompactionPreparation,
    operation: &Operation,
) -> CompactionResult {
    let mut details = serde_json::json!({"read_files": preparation.read_files, "modified_files": preparation.modified_files});
    if !operation.omitted.is_empty() {
        let count: u64 = operation
            .omitted
            .iter()
            .filter_map(|range| range["messages"].as_u64())
            .sum();
        summary = format!(
            "Note: {count} earlier messages did not fit the summary request and are not covered by this summary; they remain in the session history and can be recovered with history tools.\n\n{summary}"
        );
        details["degraded"] = true.into();
        details["omitted"] = serde_json::json!(operation.omitted);
    }
    for (tag, files) in [
        ("read-files", &preparation.read_files),
        ("modified-files", &preparation.modified_files),
    ] {
        if !files.is_empty() {
            summary.push_str(&format!("\n\n<{tag}>\n{}\n</{tag}>", files.join("\n")));
        }
    }
    CompactionResult {
        summary,
        first_kept_entry_id: preparation.first_kept_entry_id.clone(),
        tokens_before: preparation.tokens_before,
        usage: Some(operation.usage),
        details,
    }
}

fn warm_summary_prompt(
    previous: Option<&str>,
    instructions: Option<&str>,
    has_retained: bool,
) -> String {
    let mut text = format!("{}\n\n", include_str!("system.txt"));
    if previous.is_some() {
        text.push_str(
            "The conversation above starts with a previous checkpoint summary followed by new exchanges. Update that summary with the new exchanges.\n\n",
        );
        text.push_str(include_str!("update.txt"));
    } else {
        text.push_str(include_str!("summary.txt"));
    }
    if has_retained {
        text.push_str(
            "\n\nNote: the most recent exchange(s) will remain verbatim after this checkpoint; focus on preserving earlier context, decisions, and file state.",
        );
    }
    if let Some(instructions) = instructions.filter(|s| !s.is_empty()) {
        text.push_str(&format!("\n\nAdditional focus: {instructions}"));
    }
    text
}

fn valid_summary_text(message: &Message, reason: StopReason) -> Option<String> {
    if reason == StopReason::Length || !tool_calls(message).is_empty() {
        return None;
    }
    let text = message
        .content
        .iter()
        .filter_map(|part| match part {
            Content::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    (!text.trim().is_empty()).then_some(text)
}

fn attach_restored_details(details: &mut serde_json::Value, restored: &[RestoredContext]) {
    if restored.is_empty() {
        return;
    }
    if details.is_null() {
        *details = serde_json::json!({});
    }
    if let Some(details) = details.as_object_mut() {
        let items = restored.iter().map(|item| {
            serde_json::json!({
                "source": item.source,
                "key": item.key,
                "version": item.version,
                "text": item.text,
            })
        });
        details.insert("restored".into(), items.collect());
    }
}

fn omitted_message_count(
    rounds: &[std::ops::Range<usize>],
    pinned: usize,
    omitted: usize,
) -> usize {
    rounds[pinned..pinned + omitted]
        .iter()
        .map(ExactSizeIterator::len)
        .sum()
}

fn validate_summary_response(
    label: &str,
    message: &Message,
    reason: StopReason,
) -> Result<String, CompactError> {
    if reason == StopReason::Length {
        return Err(CompactError::Failed(format!(
            "{label} failed: generation hit the token cap and the summary is incomplete"
        )));
    }
    if !tool_calls(message).is_empty() {
        return Err(CompactError::Failed(format!(
            "{label} attempted to call a tool"
        )));
    }
    let text = message
        .content
        .iter()
        .filter_map(|part| match part {
            Content::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    if text.trim().is_empty() {
        return Err(CompactError::Failed(format!(
            "{label} failed: the model returned no summary text"
        )));
    }
    Ok(text)
}

fn finish_summary_response(
    label: &str,
    message: &Message,
    reason: StopReason,
    omitted_rounds: &[std::ops::Range<usize>],
    sources: &[String],
    operation: &mut Operation,
) -> Result<String, CompactError> {
    let text = validate_summary_response(label, message, reason)?;
    if let (Some(first), Some(last)) = (omitted_rounds.first(), omitted_rounds.last()) {
        operation.omitted.push(serde_json::json!({
            "from": sources[first.start],
            "to": sources[last.end - 1],
            "messages": last.end - first.start,
        }));
    }
    Ok(text)
}

fn finish_summary_stream(
    provider: &dyn ModelProvider,
    model: &tiechui_model::ModelId,
    response: stream::Response,
    reason: StopReason,
    mut usage: Usage,
) -> Result<(Message, StopReason, Usage), ProviderError> {
    if reason == StopReason::Cancelled {
        return Err(provider_error(ErrorKind::Cancelled, "Compaction cancelled"));
    }
    if reason == StopReason::Error {
        return Err(provider_error(
            ErrorKind::InvalidRequest,
            "provider ended with an error",
        ));
    }
    if usage.cost_nano_usd.is_none() {
        usage.cost_nano_usd = provider.cost_nano_usd(model, usage);
    }
    Ok((response.message(), reason, usage))
}

async fn complete(
    provider: Arc<dyn ModelProvider>,
    request: ModelRequest,
    cancel: CancellationToken,
) -> Result<(Message, StopReason, Usage), ProviderError> {
    let model = request.model.clone();
    let cancelled = || provider_error(ErrorKind::Cancelled, "Compaction cancelled");
    let mut stream = tokio::select! { biased; _ = cancel.cancelled() => return Err(cancelled()), result = provider.stream(request, cancel.clone()) => result? };
    let mut response = stream::Response::default();
    let mut model = model;
    loop {
        let event = tokio::select! { biased; _ = cancel.cancelled() => return Err(cancelled()), event = stream.next() => event };
        match event {
            Some(Ok(StreamEvent::Finish { reason, usage })) => {
                return finish_summary_stream(provider.as_ref(), &model, response, reason, usage);
            }
            Some(Ok(StreamEvent::ResponseModel { model: next })) => model = next,
            Some(Ok(event)) => response.apply(event),
            Some(Err(error)) => return Err(error),
            None => {
                return Err(provider_error(
                    ErrorKind::TransientNetwork,
                    "stream ended without finish",
                ));
            }
        }
    }
}
