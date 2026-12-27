use serde_json::Value;
use tiechui_protocol::{RuntimeLimitStatus, RuntimeLimitWindow, TurnFailure, TurnFailureKind};

use super::super::wire::{
    CodexErrorInfo, ErrorNotification, RateLimitSnapshot, RateLimitWindow, RateLimitsNotification,
    TurnError,
};
use super::Translator;
use crate::backend::BackendEvent;

const CODEX_LOGIN_COMMAND: &str = "codex login";

#[derive(Default)]
pub(super) struct LimitState {
    primary: Option<RuntimeLimitWindow>,
    secondary: Option<RuntimeLimitWindow>,
}

impl LimitState {
    pub(super) fn observe_rate_limits(
        &mut self,
        snapshot: RateLimitSnapshot,
    ) -> Option<Vec<RuntimeLimitWindow>> {
        let windows = map_snapshot(snapshot)?;
        for window in &windows {
            match window.id.as_str() {
                "primary" => self.primary = Some(window.clone()),
                "secondary" => self.secondary = Some(window.clone()),
                _ => {}
            }
        }
        Some(windows)
    }

    pub(super) fn classify(
        &self,
        error: &TurnError,
        model_provider: Option<&str>,
    ) -> Option<TurnFailure> {
        let info = error.codex_error_info.as_ref()?;
        let billing_hint = has_billing_hint(error);
        self.classify_info(info, billing_hint, model_provider)
    }

    fn classify_info(
        &self,
        info: &CodexErrorInfo,
        billing_hint: bool,
        model_provider: Option<&str>,
    ) -> Option<TurnFailure> {
        match info.kind.as_deref() {
            Some("usageLimitExceeded") if billing_hint => {
                Some(simple_failure(TurnFailureKind::Billing))
            }
            Some("usageLimitExceeded") => Some(self.usage_limit_failure()),
            Some(kind) if kind.ends_with("SpendLimitExceeded") => Some(self.usage_limit_failure()),
            Some("rateLimitExceeded") => Some(simple_failure(TurnFailureKind::RateLimit)),
            Some("unauthorized") => Some(login_failure()),
            _ => classify_http_status(info.http_status_code?, billing_hint, model_provider),
        }
    }

    fn usage_limit_failure(&self) -> TurnFailure {
        let exhausted = [self.primary.as_ref(), self.secondary.as_ref()]
            .into_iter()
            .flatten()
            .filter(|w| w.status == RuntimeLimitStatus::Exhausted)
            .max_by_key(|w| (w.resets_at, w.window_minutes));
        TurnFailure {
            kind: TurnFailureKind::UsageLimit,
            window_minutes: exhausted.and_then(|w| w.window_minutes),
            resets_at: exhausted.and_then(|w| w.resets_at),
            login_command: None,
        }
    }
}

pub(in crate::codex) fn map_snapshot(
    snapshot: RateLimitSnapshot,
) -> Option<Vec<RuntimeLimitWindow>> {
    if !matches!(snapshot.limit_id.as_deref(), None | Some("codex")) {
        return None;
    }
    let mut windows = Vec::new();
    if let Some(primary) = snapshot.primary {
        windows.push(map_window("primary", primary));
    }
    if let Some(secondary) = snapshot.secondary {
        windows.push(map_window("secondary", secondary));
    }
    (!windows.is_empty()).then_some(windows)
}

fn used_percent(raw: f64) -> u32 {
    if !raw.is_finite() || raw <= 0.0 {
        return 0;
    }
    raw.floor() as u32
}

fn limit_status(percent: u32) -> RuntimeLimitStatus {
    if percent >= 100 {
        RuntimeLimitStatus::Exhausted
    } else if percent >= 90 {
        RuntimeLimitStatus::Warning
    } else {
        RuntimeLimitStatus::Allowed
    }
}

fn map_window(id: &str, window: RateLimitWindow) -> RuntimeLimitWindow {
    let percent = used_percent(window.used_percent);
    RuntimeLimitWindow {
        id: id.into(),
        window_minutes: window
            .window_duration_mins
            .and_then(|mins| u32::try_from(mins).ok()),
        used_percent: percent,
        resets_at: window.resets_at.map(|secs| secs.saturating_mul(1000)),
        status: limit_status(percent),
    }
}

fn simple_failure(kind: TurnFailureKind) -> TurnFailure {
    TurnFailure {
        kind,
        window_minutes: None,
        resets_at: None,
        login_command: None,
    }
}

fn login_failure() -> TurnFailure {
    TurnFailure {
        login_command: Some(CODEX_LOGIN_COMMAND.into()),
        ..simple_failure(TurnFailureKind::LoginRequired)
    }
}

fn mentions_billing(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("billing") || lower.contains("out of credits")
}

fn has_billing_hint(error: &TurnError) -> bool {
    mentions_billing(&error.message)
        || error
            .additional_details
            .as_deref()
            .is_some_and(mentions_billing)
}

fn classify_http_status(
    status: u16,
    billing_hint: bool,
    model_provider: Option<&str>,
) -> Option<TurnFailure> {
    match status {
        402 => Some(simple_failure(TurnFailureKind::Billing)),
        403 | 429 if billing_hint => Some(simple_failure(TurnFailureKind::Billing)),
        429 => Some(simple_failure(TurnFailureKind::RateLimit)),
        401 if model_provider == Some("openai") => Some(login_failure()),
        _ => None,
    }
}

fn parse_retry_count(message: &str) -> Option<(u32, u32)> {
    let rest = message.trim().strip_prefix("Reconnecting...")?.trim();
    let (attempt, max) = rest.split_once('/')?;
    let attempt = attempt.trim().parse::<u32>().ok().filter(|&n| n > 0)?;
    let max = max.trim().parse::<u32>().ok().filter(|&n| n > 0)?;
    Some((attempt, max))
}

fn retry_message(error: &TurnError) -> String {
    error
        .additional_details
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .unwrap_or(&error.message)
        .to_owned()
}

impl Translator {
    pub(super) async fn on_error(&mut self, params: Value) -> bool {
        let Some(note) = Self::parse::<ErrorNotification>(params, "error") else {
            return true;
        };
        if !note.will_retry || !self.is_root(&note.thread_id) {
            return true;
        }
        if self.shared.turn.borrow().active.as_deref() != Some(note.turn_id.as_str()) {
            return true;
        }
        let Some((attempt, max_retries)) = parse_retry_count(&note.error.message) else {
            return true;
        };
        let provider = self.shared.model_provider();
        let failure = self.limits.classify(&note.error, provider.as_deref());
        self.out
            .emit_after_flush(BackendEvent::Retry {
                attempt,
                max_retries: Some(max_retries),
                delay_ms: None,
                message: retry_message(&note.error),
                failure,
            })
            .await
    }

    pub(super) async fn on_rate_limits_updated(&mut self, params: Value) -> bool {
        let Some(note) =
            Self::parse::<RateLimitsNotification>(params, "account/rateLimits/updated")
        else {
            return true;
        };
        match self.limits.observe_rate_limits(note.rate_limits) {
            Some(windows) => {
                self.out
                    .emit_after_flush(BackendEvent::Limits(windows))
                    .await
            }
            None => true,
        }
    }

    pub(super) async fn on_compaction_item(&mut self, started: bool) -> bool {
        let event = if started {
            BackendEvent::CompactionStarted
        } else {
            BackendEvent::CompactionEnded { error: None }
        };
        self.out.emit_after_flush(event).await
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn turn_error(value: Value) -> TurnError {
        serde_json::from_value(value).unwrap()
    }

    fn snapshot(value: Value) -> RateLimitSnapshot {
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn runtime_failure_codex_unknown_shapes_spend_limits_and_exhausted_window_selection() {
        let mut state = LimitState::default();
        for shape in [
            json!(null),
            json!("futureUnknownError"),
            json!({"futureVariant": {"extra": true}}),
            json!({"a": 1, "b": 2}),
            json!([1, 2]),
            json!(42),
            json!(true),
        ] {
            let err = turn_error(json!({
                "message": "unexpected",
                "codexErrorInfo": shape,
                "additionalDetails": null,
            }));
            assert_eq!(state.classify(&err, Some("openai")), None);
        }

        let no_window_usage = turn_error(json!({
            "message": "You\u{2019}ve hit your usage limit.",
            "codexErrorInfo": "usageLimitExceeded",
            "additionalDetails": null,
        }));
        assert_eq!(
            state.classify(&no_window_usage, Some("openai")),
            Some(simple_failure(TurnFailureKind::UsageLimit))
        );

        state.observe_rate_limits(snapshot(json!({
            "limitId": "codex",
            "primary": {"usedPercent": 100, "windowDurationMins": 300, "resetsAt": 1_000},
            "secondary": {"usedPercent": 95, "windowDurationMins": 10080, "resetsAt": 9_000},
        })));
        assert_eq!(
            state.classify(&no_window_usage, Some("openai")),
            Some(TurnFailure {
                kind: TurnFailureKind::UsageLimit,
                window_minutes: Some(300),
                resets_at: Some(1_000_000),
                login_command: None,
            })
        );

        state.observe_rate_limits(snapshot(json!({
            "limitId": "codex",
            "primary": {"usedPercent": 100, "windowDurationMins": 300, "resetsAt": 1_000},
            "secondary": {"usedPercent": 100, "windowDurationMins": 10080, "resetsAt": 9_000},
        })));
        for kind in [
            "usageLimitExceeded",
            "apiKeySpendLimitExceeded",
            "projectSpendLimitExceeded",
            "organizationSpendLimitExceeded",
            "gatewaySpendLimitExceeded",
        ] {
            let err = turn_error(json!({"message": "limit", "codexErrorInfo": kind}));
            assert_eq!(
                state.classify(&err, Some("probe")),
                Some(TurnFailure {
                    kind: TurnFailureKind::UsageLimit,
                    window_minutes: Some(10_080),
                    resets_at: Some(9_000_000),
                    login_command: None,
                }),
                "{kind}"
            );
        }

        let out_of_credits = turn_error(json!({
            "message": "Request blocked: account is out of credits.",
            "codexErrorInfo": "usageLimitExceeded",
        }));
        assert_eq!(
            state.classify(&out_of_credits, Some("openai")),
            Some(simple_failure(TurnFailureKind::Billing))
        );

        let http_402 = turn_error(json!({
            "message": "payment required",
            "codexErrorInfo": {"httpConnectionFailed": {"httpStatusCode": 402}},
        }));
        assert_eq!(
            state.classify(&http_402, Some("probe")),
            Some(simple_failure(TurnFailureKind::Billing))
        );

        let plain_403 = turn_error(json!({
            "message": "access denied",
            "codexErrorInfo": {"httpConnectionFailed": {"httpStatusCode": 403}},
        }));
        assert_eq!(state.classify(&plain_403, Some("openai")), None);

        let billing_429 = turn_error(json!({
            "message": "You are out of credits for this project",
            "codexErrorInfo": {"responseTooManyFailedAttempts": {"httpStatusCode": 429}},
        }));
        assert_eq!(
            state.classify(&billing_429, Some("probe")),
            Some(simple_failure(TurnFailureKind::Billing))
        );

        let unauth = turn_error(json!({
            "message": "sign in again",
            "codexErrorInfo": "unauthorized",
        }));
        assert_eq!(
            state.classify(&unauth, Some("probe")),
            Some(login_failure())
        );
    }

    #[test]
    fn runtime_limits_codex_bucket_filtering_and_thresholds() {
        let mut state = LimitState::default();
        assert_eq!(
            state.observe_rate_limits(snapshot(json!({
                "limitId": "gpt-5.3-codex-spark",
                "primary": {"usedPercent": 100, "windowDurationMins": 300, "resetsAt": 10},
            }))),
            None
        );

        let first = state
            .observe_rate_limits(snapshot(json!({
                "limitId": null,
                "primary": {"usedPercent": 89, "windowDurationMins": 300, "resetsAt": 10},
                "secondary": {"usedPercent": 90, "windowDurationMins": 10080, "resetsAt": 20},
            })))
            .unwrap();
        assert_eq!(
            first,
            vec![
                RuntimeLimitWindow {
                    id: "primary".into(),
                    window_minutes: Some(300),
                    used_percent: 89,
                    resets_at: Some(10_000),
                    status: RuntimeLimitStatus::Allowed,
                },
                RuntimeLimitWindow {
                    id: "secondary".into(),
                    window_minutes: Some(10_080),
                    used_percent: 90,
                    resets_at: Some(20_000),
                    status: RuntimeLimitStatus::Warning,
                },
            ]
        );

        let partial = state
            .observe_rate_limits(snapshot(json!({
                "limitId": "codex",
                "primary": {"usedPercent": 100, "windowDurationMins": 300, "resetsAt": 30},
                "secondary": null,
            })))
            .unwrap();
        assert_eq!(partial.len(), 1);
        assert_eq!(partial[0].status, RuntimeLimitStatus::Exhausted);

        assert_eq!(
            state.observe_rate_limits(snapshot(json!({
                "limitId": "codex",
                "primary": null,
                "secondary": null,
            }))),
            None
        );
        let usage = turn_error(json!({"message": "limit", "codexErrorInfo": "usageLimitExceeded"}));
        assert_eq!(
            state.classify(&usage, Some("openai")),
            Some(TurnFailure {
                kind: TurnFailureKind::UsageLimit,
                window_minutes: Some(300),
                resets_at: Some(30_000),
                login_command: None,
            })
        );
        assert_eq!(used_percent(-1.0), 0);
        assert_eq!(used_percent(f64::NAN), 0);
        assert_eq!(limit_status(99), RuntimeLimitStatus::Warning);
    }

    #[tokio::test]
    async fn runtime_retry_codex_ignores_uncounted_and_other_turn_or_thread() {
        let (shared, mut translator, mut out_rx, _child) =
            super::super::tests::test_translator("thr-root");
        shared.turn.send_modify(|state| {
            state.active = Some("turn-1".into());
        });

        for ignored in [
            json!({
                "error": {"message": "Reconnecting...", "codexErrorInfo": null, "additionalDetails": "dropped"},
                "willRetry": true,
                "threadId": "thr-root",
                "turnId": "turn-1",
            }),
            json!({
                "error": {"message": "Reconnecting... 1/3", "codexErrorInfo": null, "additionalDetails": null},
                "willRetry": true,
                "threadId": "thr-child",
                "turnId": "turn-1",
            }),
            json!({
                "error": {"message": "Reconnecting... 1/3", "codexErrorInfo": null, "additionalDetails": null},
                "willRetry": true,
                "threadId": "thr-root",
                "turnId": "turn-other",
            }),
            json!({
                "error": {"message": "Reconnecting... 1/3", "codexErrorInfo": null, "additionalDetails": null},
                "willRetry": false,
                "threadId": "thr-root",
                "turnId": "turn-1",
            }),
        ] {
            assert!(translator.on_error(ignored).await);
        }
        assert!(out_rx.try_recv().is_err());

        assert!(
            translator
                .on_error(json!({
                    "error": {"message": "Reconnecting... 1/3", "codexErrorInfo": null, "additionalDetails": null},
                    "willRetry": true,
                    "threadId": "thr-root",
                    "turnId": "turn-1",
                }))
                .await
        );
        assert_eq!(
            out_rx.try_recv().ok(),
            Some(BackendEvent::Retry {
                attempt: 1,
                max_retries: Some(3),
                delay_ms: None,
                message: "Reconnecting... 1/3".into(),
                failure: None,
            })
        );
    }
}
