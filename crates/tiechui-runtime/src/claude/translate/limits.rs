use tiechui_protocol::{RuntimeLimitStatus, RuntimeLimitWindow, TurnFailure, TurnFailureKind};

use super::super::wire::{Incoming, RateLimitInfo, UnifiedWindow};
use super::Translator;
use crate::backend::BackendEvent;

const CLAUDE_LOGIN_COMMAND: &str = "claude auth login";

#[derive(Clone, Copy)]
struct RejectedLimit {
    window_minutes: Option<u32>,
    resets_at: Option<u64>,
}

#[derive(Default)]
pub(super) struct LimitState {
    rejected: Option<RejectedLimit>,
    last_assistant_error: Option<String>,
}

impl LimitState {
    pub(super) fn record_assistant_error(&mut self, incoming: &Incoming) {
        if incoming.is_replay {
            return;
        }
        self.last_assistant_error = incoming
            .error
            .as_str()
            .filter(|text| !text.trim().is_empty())
            .map(str::to_owned);
    }

    pub(super) fn take_assistant_error(&mut self) -> Option<String> {
        self.last_assistant_error.take()
    }

    pub(super) fn classify(
        &self,
        error: Option<&str>,
        api_key_source: Option<&str>,
    ) -> Option<TurnFailure> {
        match error? {
            "authentication_failed" if login_managed(api_key_source) => Some(TurnFailure {
                kind: TurnFailureKind::LoginRequired,
                window_minutes: None,
                resets_at: None,
                login_command: Some(CLAUDE_LOGIN_COMMAND.into()),
            }),
            "billing_error" => Some(TurnFailure {
                kind: TurnFailureKind::Billing,
                window_minutes: None,
                resets_at: None,
                login_command: None,
            }),
            "rate_limit" => Some(self.rate_limit_failure()),
            _ => None,
        }
    }

    fn rate_limit_failure(&self) -> TurnFailure {
        match self.rejected {
            Some(rejected) => TurnFailure {
                kind: TurnFailureKind::UsageLimit,
                window_minutes: rejected.window_minutes,
                resets_at: rejected.resets_at,
                login_command: None,
            },
            None => TurnFailure {
                kind: TurnFailureKind::RateLimit,
                window_minutes: None,
                resets_at: None,
                login_command: None,
            },
        }
    }

    pub(super) fn observe_rate_limit(
        &mut self,
        info: RateLimitInfo,
    ) -> Option<Vec<RuntimeLimitWindow>> {
        self.rejected = if info.status.as_deref() == Some("rejected") {
            info.rate_limit_type
                .as_deref()
                .filter(|kind| !kind.trim().is_empty())
                .map(|kind| RejectedLimit {
                    window_minutes: window_minutes(kind),
                    resets_at: info.resets_at.map(seconds_to_ms),
                })
        } else {
            None
        };
        let windows: Vec<RuntimeLimitWindow> = info
            .unified_windows?
            .into_iter()
            .filter_map(|(id, window)| map_window(id, window))
            .collect();
        (!windows.is_empty()).then_some(windows)
    }
}

fn login_managed(api_key_source: Option<&str>) -> bool {
    matches!(api_key_source, None | Some("none" | "/login managed key"))
}

fn seconds_to_ms(secs: u64) -> u64 {
    secs.saturating_mul(1000)
}

fn window_minutes(key: &str) -> Option<u32> {
    if key == "five_hour" {
        Some(300)
    } else if key.starts_with("seven_day") {
        Some(10_080)
    } else {
        None
    }
}

fn used_percent(utilization: f64) -> u32 {
    if !utilization.is_finite() || utilization <= 0.0 {
        return 0;
    }
    // Avoid IEEE-754 undershoot on exact two-decimal ratios such as 0.29 * 100.0 == 28.999999999999996.
    (utilization * 100.0 + 1e-9).floor() as u32
}

fn limit_status(status: Option<&str>) -> Option<RuntimeLimitStatus> {
    match status? {
        "allowed" => Some(RuntimeLimitStatus::Allowed),
        "allowed_warning" => Some(RuntimeLimitStatus::Warning),
        "rejected" => Some(RuntimeLimitStatus::Exhausted),
        _ => None,
    }
}

fn map_window(id: String, window: UnifiedWindow) -> Option<RuntimeLimitWindow> {
    let status = limit_status(window.status.as_deref())?;
    Some(RuntimeLimitWindow {
        window_minutes: window_minutes(&id),
        id,
        used_percent: used_percent(window.utilization.unwrap_or(0.0)),
        resets_at: window.resets_at.map(seconds_to_ms),
        status,
    })
}

fn retry_message(status: Option<u16>, error: Option<&str>) -> String {
    let error = error.map(str::trim).filter(|text| !text.is_empty());
    match (status, error) {
        (Some(code), Some(reason)) => format!("{code} {reason}"),
        (Some(code), None) => format!("HTTP {code}"),
        (None, Some(reason)) => reason.to_owned(),
        (None, None) => "retrying request".to_owned(),
    }
}

impl Translator {
    pub(super) async fn rate_limit_event(&mut self, incoming: Incoming) -> bool {
        if incoming.is_replay {
            return true;
        }
        let Some(info) = incoming.rate_limit_info else {
            return true;
        };
        match self.limits.observe_rate_limit(info) {
            Some(windows) => {
                self.out
                    .emit_after_flush(BackendEvent::Limits(windows))
                    .await
            }
            None => true,
        }
    }

    pub(super) async fn system_status_or_retry(&mut self, incoming: Incoming) -> bool {
        match incoming.subtype.as_deref() {
            Some("api_retry") => self.api_retry(incoming).await,
            Some("status") => self.system_status(incoming).await,
            _ => true,
        }
    }

    async fn api_retry(&mut self, incoming: Incoming) -> bool {
        let Some(attempt) = incoming.attempt else {
            return true;
        };
        let error = incoming.error.as_str();
        let failure = self.limits.classify(error, self.api_key_source.as_deref());
        let message = retry_message(incoming.error_status, error);
        self.out
            .emit_after_flush(BackendEvent::Retry {
                attempt,
                max_retries: incoming.max_retries,
                delay_ms: incoming.retry_delay_ms,
                message,
                failure,
            })
            .await
    }

    async fn system_status(&mut self, incoming: Incoming) -> bool {
        if incoming.status.as_deref() == Some("compacting") {
            self.note_outside_turn_output();
            return self
                .out
                .emit_after_flush(BackendEvent::CompactionStarted)
                .await;
        }
        let Some(result) = incoming.compact_result.as_deref() else {
            return true;
        };
        let error = (result == "failed").then(|| {
            incoming
                .compact_error
                .filter(|text| !text.trim().is_empty())
                .unwrap_or_else(|| "compaction failed".to_owned())
        });
        self.out
            .emit_after_flush(BackendEvent::CompactionEnded { error })
            .await
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn rate_limit(value: serde_json::Value) -> RateLimitInfo {
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn runtime_limits_claude_rounding_and_windows() {
        assert_eq!(used_percent(0.29), 29);
        assert_eq!(used_percent(0.299), 29);
        assert_eq!(used_percent(0.57), 57);
        assert_eq!(used_percent(0.58), 58);
        assert_eq!(used_percent(0.0), 0);
        assert_eq!(used_percent(1.0), 100);
        assert_eq!(used_percent(-0.5), 0);
        assert_eq!(used_percent(f64::NAN), 0);

        let mut state = LimitState::default();
        let no_windows = state.observe_rate_limit(rate_limit(json!({
            "status": "rejected",
            "resetsAt": 1_798_348_777_u64,
            "rateLimitType": "five_hour",
        })));
        assert_eq!(no_windows, None);
        assert_eq!(
            state.classify(Some("rate_limit"), Some("none")),
            Some(TurnFailure {
                kind: TurnFailureKind::UsageLimit,
                window_minutes: Some(300),
                resets_at: Some(1_798_348_777_000),
                login_command: None,
            })
        );

        let windows = state
            .observe_rate_limit(rate_limit(json!({
                "status": "allowed",
                "unifiedWindows": {
                    "five_hour": {"utilization": 0.29, "resetsAt": 10, "status": "allowed"},
                    "seven_day_sonnet": {"utilization": 0.93, "resetsAt": 20, "status": "allowed_warning"},
                    "monthly_extra": {"utilization": 1.0, "status": "rejected"},
                },
            })))
            .unwrap();
        assert_eq!(
            windows,
            vec![
                RuntimeLimitWindow {
                    id: "five_hour".into(),
                    window_minutes: Some(300),
                    used_percent: 29,
                    resets_at: Some(10_000),
                    status: RuntimeLimitStatus::Allowed,
                },
                RuntimeLimitWindow {
                    id: "monthly_extra".into(),
                    window_minutes: None,
                    used_percent: 100,
                    resets_at: None,
                    status: RuntimeLimitStatus::Exhausted,
                },
                RuntimeLimitWindow {
                    id: "seven_day_sonnet".into(),
                    window_minutes: Some(10_080),
                    used_percent: 93,
                    resets_at: Some(20_000),
                    status: RuntimeLimitStatus::Warning,
                },
            ]
        );
    }

    #[test]
    fn runtime_failure_claude_rejected_state_and_managed_key() {
        let mut state = LimitState::default();
        assert_eq!(
            state.classify(Some("authentication_failed"), Some("/login managed key")),
            Some(TurnFailure {
                kind: TurnFailureKind::LoginRequired,
                window_minutes: None,
                resets_at: None,
                login_command: Some("claude auth login".into()),
            })
        );
        assert_eq!(
            state.classify(Some("authentication_failed"), Some("apiKeyHelper")),
            None
        );

        state.observe_rate_limit(rate_limit(json!({
            "status": "rejected",
            "resetsAt": 1_798_348_777_u64,
            "rateLimitType": "seven_day_opus",
        })));
        let expected_usage = Some(TurnFailure {
            kind: TurnFailureKind::UsageLimit,
            window_minutes: Some(10_080),
            resets_at: Some(1_798_348_777_000),
            login_command: None,
        });
        assert_eq!(
            state.classify(Some("rate_limit"), Some("none")),
            expected_usage
        );
        assert_eq!(
            state.classify(Some("rate_limit"), Some("none")),
            expected_usage
        );

        let expected_rate_limit = Some(TurnFailure {
            kind: TurnFailureKind::RateLimit,
            window_minutes: None,
            resets_at: None,
            login_command: None,
        });
        for (payload, expected) in [
            (json!({"status": "allowed"}), expected_rate_limit.clone()),
            (
                json!({"status": "rejected", "rateLimitType": "monthly_extra"}),
                Some(TurnFailure {
                    kind: TurnFailureKind::UsageLimit,
                    window_minutes: None,
                    resets_at: None,
                    login_command: None,
                }),
            ),
            (
                json!({"status": "rejected", "isUsingOverage": false}),
                expected_rate_limit.clone(),
            ),
            (
                json!({"status": "rejected", "rateLimitType": "   "}),
                expected_rate_limit,
            ),
        ] {
            assert_eq!(state.observe_rate_limit(rate_limit(payload)), None);
            assert_eq!(state.classify(Some("rate_limit"), Some("none")), expected);
        }

        let err_frame: Incoming =
            serde_json::from_value(json!({"type": "assistant", "error": "billing_error"})).unwrap();
        let replay_frame: Incoming = serde_json::from_value(
            json!({"type": "assistant", "isReplay": true, "error": "rate_limit"}),
        )
        .unwrap();
        let clean_frame: Incoming = serde_json::from_value(json!({"type": "assistant"})).unwrap();
        state.record_assistant_error(&err_frame);
        state.record_assistant_error(&replay_frame);
        assert_eq!(
            state.take_assistant_error().as_deref(),
            Some("billing_error")
        );
        state.record_assistant_error(&err_frame);
        state.record_assistant_error(&clean_frame);
        assert_eq!(state.take_assistant_error(), None);
    }
}
