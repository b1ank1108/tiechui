//! Structured turn failure categories and runtime quota window types.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Category of a failed turn or failing retry attempt.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TurnFailureKind {
    UsageLimit,
    RateLimit,
    Billing,
    LoginRequired,
}

/// Structured failure details on a failed turn or failing retry attempt.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TurnFailure {
    pub kind: TurnFailureKind,
    /// Length of the exhausted quota window in minutes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub window_minutes: Option<u32>,
    /// Unix milliseconds when the limit resets.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub resets_at: Option<u64>,
    /// Command to run on the execution host to re-authenticate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub login_command: Option<String>,
}

/// Parameters for `runtimes/limits`.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RuntimeLimitsParams {
    pub runtime: String,
    #[serde(default, skip_serializing_if = "crate::is_false")]
    #[cfg_attr(feature = "typescript", ts(optional, as = "Option<bool>"))]
    pub refresh: bool,
}

/// Usage state of one quota window.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeLimitStatus {
    Allowed,
    Warning,
    Exhausted,
}

/// One quota window reported by a runtime.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RuntimeLimitWindow {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub window_minutes: Option<u32>,
    /// Percentage of the window consumed, rounded down.
    pub used_percent: u32,
    /// Unix milliseconds when this window resets.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub resets_at: Option<u64>,
    pub status: RuntimeLimitStatus,
}

/// Result of `runtimes/limits` and payload of `runtimes/limits_changed`.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RuntimeLimits {
    pub runtime: String,
    pub windows: Vec<RuntimeLimitWindow>,
    /// Unix milliseconds when this snapshot was last updated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub updated_at: Option<u64>,
}
