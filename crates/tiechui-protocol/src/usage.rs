//! Read-only usage analytics contracts for `usage/snapshot` and `usage/refresh`.

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Source filter for a usage query.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum UsageSource {
    #[default]
    All,
    Tiechui,
    Claude,
    Codex,
    Agy,
}

/// Concrete runtime source of a usage record.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum UsageRecordSource {
    Tiechui,
    Claude,
    Codex,
    Agy,
}

impl UsageRecordSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Tiechui => "tiechui",
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Agy => "agy",
        }
    }

    pub fn matches_filter(self, filter: UsageSource) -> bool {
        match filter {
            UsageSource::All => true,
            UsageSource::Tiechui => self == Self::Tiechui,
            UsageSource::Claude => self == Self::Claude,
            UsageSource::Codex => self == Self::Codex,
            UsageSource::Agy => self == Self::Agy,
        }
    }
}

/// Scope filter: Tiechui-originated sessions only, or all records including external CLI logs.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum UsageScope {
    Tiechui,
    #[default]
    All,
}

/// Calendar range filter for a usage snapshot.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
pub enum UsageRange {
    #[serde(rename = "7d")]
    Days7,
    #[default]
    #[serde(rename = "30d")]
    Days30,
    #[serde(rename = "90d")]
    Days90,
    #[serde(rename = "all")]
    All,
}

impl UsageRange {
    pub fn window_days(self) -> Option<i64> {
        match self {
            Self::Days7 => Some(7),
            Self::Days30 => Some(30),
            Self::Days90 => Some(90),
            Self::All => None,
        }
    }
}

/// Classification of the project or assistant a session is attributed to.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum UsageProjectKind {
    Project,
    Bot,
    External,
}

/// Filter parameters for `usage/snapshot` and `usage/refresh`.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
pub struct UsageQueryParams {
    #[serde(default)]
    pub source: UsageSource,
    #[serde(default)]
    pub scope: UsageScope,
    #[serde(default)]
    pub range: UsageRange,
}

/// Normalized token counts. `reasoning` is a subset of `output` and is never added to `total`.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct UsageTokens {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub reasoning: u64,
    pub total: u64,
}

impl UsageTokens {
    pub fn from_parts(
        input: u64,
        output: u64,
        cache_read: u64,
        cache_write: u64,
        reasoning: u64,
    ) -> Self {
        let total = input
            .saturating_add(output)
            .saturating_add(cache_read)
            .saturating_add(cache_write);
        Self {
            input,
            output,
            cache_read,
            cache_write,
            reasoning,
            total,
        }
    }

    pub fn add_assign_tokens(&mut self, other: Self) {
        self.input = self.input.saturating_add(other.input);
        self.output = self.output.saturating_add(other.output);
        self.cache_read = self.cache_read.saturating_add(other.cache_read);
        self.cache_write = self.cache_write.saturating_add(other.cache_write);
        self.reasoning = self.reasoning.saturating_add(other.reasoning);
        self.total = self
            .input
            .saturating_add(self.output)
            .saturating_add(self.cache_read)
            .saturating_add(self.cache_write);
    }

    pub fn cache_reuse_rate(self) -> Option<f64> {
        let denom = self.input.saturating_add(self.cache_read);
        (denom > 0).then(|| self.cache_read as f64 / denom as f64)
    }

    pub fn overview_cache_ratio(self) -> Option<f64> {
        let cache_tokens = self.cache_read.saturating_add(self.cache_write);
        let denom = self.input.saturating_add(cache_tokens);
        (denom > 0).then(|| cache_tokens as f64 / denom as f64)
    }
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct UsageSummary {
    pub tokens: UsageTokens,
    pub sessions: u64,
    pub turns: u64,
    pub active_days: u64,
    pub zero_cache_read_turns: u64,
    pub cache_reuse_rate: Option<f64>,
    pub overview_cache_ratio: Option<f64>,
    pub zero_cache_read_rate: Option<f64>,
    pub cost_usd: Option<f64>,
    pub priced_models: usize,
    pub unpriced_models: Vec<String>,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct UsageDailyPoint {
    pub date: String,
    pub tokens: UsageTokens,
    pub sessions: u64,
    pub turns: u64,
    pub cost_usd: Option<f64>,
    pub by_model: BTreeMap<String, u64>,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct UsageHeatmapDay {
    pub date: String,
    pub total_tokens: u64,
    pub sessions: u64,
    pub turns: u64,
    pub cost_usd: Option<f64>,
    /// Intensity bucket (`0..=4`) relative to the 42-day peak day.
    #[cfg_attr(feature = "typescript", ts(type = "0 | 1 | 2 | 3 | 4"))]
    pub level: u8,
    pub is_peak: bool,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct UsageModelBreakdown {
    pub model: String,
    pub tokens: UsageTokens,
    pub sessions: u64,
    pub turns: u64,
    pub cache_reuse_rate: Option<f64>,
    pub overview_cache_ratio: Option<f64>,
    pub cost_usd: Option<f64>,
    pub unpriced: bool,
    pub share: f64,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct UsageProjectBreakdown {
    pub id: String,
    pub name: String,
    pub kind: UsageProjectKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar: Option<String>,
    pub tokens: UsageTokens,
    pub sessions: u64,
    pub turns: u64,
    pub cache_reuse_rate: Option<f64>,
    pub overview_cache_ratio: Option<f64>,
    pub cost_usd: Option<f64>,
    pub has_unpriced: bool,
    pub share: f64,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct UsageRecentSession {
    pub id: String,
    pub session_id: Option<String>,
    pub session_path: Option<String>,
    pub title: String,
    /// Unix milliseconds of the most recent turn in range.
    pub timestamp: u64,
    pub project_name: String,
    pub project_kind: UsageProjectKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot_avatar: Option<String>,
    pub source: UsageRecordSource,
    pub external_cli: bool,
    pub model: String,
    pub turns: u64,
    pub tokens: UsageTokens,
    pub cache_reuse_rate: Option<f64>,
    pub cost_usd: Option<f64>,
    pub unpriced: bool,
}

/// Host-scoped usage snapshot returned by `usage/snapshot` and `usage/refresh`.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct UsageSnapshot {
    pub source: UsageSource,
    pub scope: UsageScope,
    pub range: UsageRange,
    /// Unix milliseconds when the underlying disk scan completed.
    pub scanned_at: u64,
    pub top_models: Vec<String>,
    pub summary: UsageSummary,
    pub daily: Vec<UsageDailyPoint>,
    pub heatmap: Vec<UsageHeatmapDay>,
    pub by_model: Vec<UsageModelBreakdown>,
    pub by_project: Vec<UsageProjectBreakdown>,
    pub recent_sessions: Vec<UsageRecentSession>,
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn usage_enums_and_query_params_use_exact_wire_names() {
        let sources = [
            UsageSource::All,
            UsageSource::Tiechui,
            UsageSource::Claude,
            UsageSource::Codex,
            UsageSource::Agy,
        ];
        assert_eq!(
            serde_json::to_value(sources).unwrap(),
            json!(["all", "tiechui", "claude", "codex", "agy"])
        );

        let record_sources = [
            UsageRecordSource::Tiechui,
            UsageRecordSource::Claude,
            UsageRecordSource::Codex,
            UsageRecordSource::Agy,
        ];
        assert_eq!(
            serde_json::to_value(record_sources).unwrap(),
            json!(["tiechui", "claude", "codex", "agy"])
        );

        let scopes = [UsageScope::Tiechui, UsageScope::All];
        assert_eq!(
            serde_json::to_value(scopes).unwrap(),
            json!(["tiechui", "all"])
        );

        let ranges = [
            UsageRange::Days7,
            UsageRange::Days30,
            UsageRange::Days90,
            UsageRange::All,
        ];
        assert_eq!(
            serde_json::to_value(ranges).unwrap(),
            json!(["7d", "30d", "90d", "all"])
        );

        let kinds = [
            UsageProjectKind::Project,
            UsageProjectKind::Bot,
            UsageProjectKind::External,
        ];
        assert_eq!(
            serde_json::to_value(kinds).unwrap(),
            json!(["project", "bot", "external"])
        );

        let defaults: UsageQueryParams = serde_json::from_value(json!({})).unwrap();
        assert_eq!(
            defaults,
            UsageQueryParams {
                source: UsageSource::All,
                scope: UsageScope::All,
                range: UsageRange::Days30,
            }
        );
    }

    #[test]
    fn usage_snapshot_round_trips_and_omits_optional_avatars_when_none() {
        let mut by_model_day = BTreeMap::new();
        by_model_day.insert("claude-sonnet-4-5".into(), 6500);
        let tokens = UsageTokens::from_parts(1000, 400, 5000, 100, 150);
        let snapshot = UsageSnapshot {
            source: UsageSource::All,
            scope: UsageScope::All,
            range: UsageRange::Days30,
            scanned_at: 1_796_299_200_000,
            top_models: vec!["claude-sonnet-4-5".into()],
            summary: UsageSummary {
                tokens,
                sessions: 1,
                turns: 2,
                active_days: 1,
                zero_cache_read_turns: 1,
                cache_reuse_rate: tokens.cache_reuse_rate(),
                overview_cache_ratio: tokens.overview_cache_ratio(),
                zero_cache_read_rate: Some(0.5),
                cost_usd: Some(0.05),
                priced_models: 1,
                unpriced_models: vec![],
            },
            daily: vec![UsageDailyPoint {
                date: "2026-12-03".into(),
                tokens,
                sessions: 1,
                turns: 2,
                cost_usd: Some(0.05),
                by_model: by_model_day,
            }],
            heatmap: vec![UsageHeatmapDay {
                date: "2026-12-03".into(),
                total_tokens: tokens.total,
                sessions: 1,
                turns: 2,
                cost_usd: Some(0.05),
                level: 4,
                is_peak: true,
            }],
            by_model: vec![UsageModelBreakdown {
                model: "claude-sonnet-4-5".into(),
                tokens,
                sessions: 1,
                turns: 2,
                cache_reuse_rate: tokens.cache_reuse_rate(),
                overview_cache_ratio: tokens.overview_cache_ratio(),
                cost_usd: Some(0.05),
                unpriced: false,
                share: 1.0,
            }],
            by_project: vec![UsageProjectBreakdown {
                id: "project:/tmp/app".into(),
                name: "app".into(),
                kind: UsageProjectKind::Project,
                avatar: None,
                tokens,
                sessions: 1,
                turns: 2,
                cache_reuse_rate: tokens.cache_reuse_rate(),
                overview_cache_ratio: tokens.overview_cache_ratio(),
                cost_usd: Some(0.05),
                has_unpriced: false,
                share: 1.0,
            }],
            recent_sessions: vec![UsageRecentSession {
                id: "sess-1".into(),
                session_id: Some("sess-1".into()),
                session_path: Some("/tmp/sess-1.jsonl".into()),
                title: "Implement usage".into(),
                timestamp: 1_796_299_200_000,
                project_name: "app".into(),
                project_kind: UsageProjectKind::Project,
                bot_avatar: None,
                source: UsageRecordSource::Tiechui,
                external_cli: false,
                model: "claude-sonnet-4-5".into(),
                turns: 2,
                tokens,
                cache_reuse_rate: tokens.cache_reuse_rate(),
                cost_usd: Some(0.05),
                unpriced: false,
            }],
        };

        let encoded = serde_json::to_value(&snapshot).unwrap();
        assert!(encoded.get("host_id").is_none());
        assert!(encoded["by_project"][0].get("avatar").is_none());
        assert!(encoded["recent_sessions"][0].get("bot_avatar").is_none());

        let decoded: UsageSnapshot = serde_json::from_value(encoded).unwrap();
        assert_eq!(decoded, snapshot);
    }

    #[cfg(feature = "typescript")]
    #[test]
    fn usage_typescript_declarations_match_wire_contract() {
        use ts_rs::{Config, TS};

        let cfg = Config::default().with_large_int("number");
        let snapshot_decl = UsageSnapshot::decl(&cfg);
        assert!(!snapshot_decl.contains("host_id"), "{snapshot_decl}");
        assert!(!snapshot_decl.contains("bigint"), "{snapshot_decl}");

        let heatmap_decl = UsageHeatmapDay::decl(&cfg);
        assert!(
            heatmap_decl.contains("level: 0 | 1 | 2 | 3 | 4"),
            "{heatmap_decl}"
        );
        assert!(!heatmap_decl.contains("bigint"), "{heatmap_decl}");

        let daily_decl = UsageDailyPoint::decl(&cfg);
        assert!(
            daily_decl.contains("by_model: { [key in string]: number }"),
            "{daily_decl}"
        );

        let project_decl = UsageProjectBreakdown::decl(&cfg);
        assert!(
            project_decl.contains("avatar?: string | null"),
            "{project_decl}"
        );

        let recent_decl = UsageRecentSession::decl(&cfg);
        assert!(
            recent_decl.contains("bot_avatar?: string | null"),
            "{recent_decl}"
        );
        assert!(
            recent_decl.contains("session_id: string | null"),
            "{recent_decl}"
        );
    }
}
