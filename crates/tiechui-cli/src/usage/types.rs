//! Data types for usage scanning, incremental caching, and snapshot aggregation.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// Source filter for a usage query.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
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
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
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
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UsageScope {
    Tiechui,
    #[default]
    All,
}

/// Calendar range filter for a usage snapshot.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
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

/// Filter parameters for querying a usage snapshot.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct UsageQueryParams {
    #[serde(default)]
    pub source: UsageSource,
    #[serde(default)]
    pub scope: UsageScope,
    #[serde(default)]
    pub range: UsageRange,
}

/// Classification of the project or assistant a session is attributed to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UsageProjectKind {
    Project,
    Bot,
    External,
}

/// Normalized token counts. `reasoning` is a subset of `output` and is never added to `total`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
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

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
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

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageDailyPoint {
    pub date: String,
    pub tokens: UsageTokens,
    pub sessions: u64,
    pub turns: u64,
    pub cost_usd: Option<f64>,
    pub by_model: BTreeMap<String, u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageHeatmapDay {
    pub date: String,
    pub total_tokens: u64,
    pub sessions: u64,
    pub turns: u64,
    pub cost_usd: Option<f64>,
    pub level: u8,
    pub is_peak: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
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

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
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

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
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

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageSnapshot {
    pub host_id: String,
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

/// Counters produced by one incremental scan pass.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ScanStats {
    pub files_discovered: usize,
    pub files_scanned: usize,
    pub cache_hits: usize,
    pub files_removed: usize,
    pub parse_errors: usize,
}

/// Persisted incremental cache schema version. Bump whenever parsed turn layout changes.
pub const USAGE_CACHE_PROJECTION_VERSION: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScannedFileKind {
    TiechuiSession,
    TiechuiSubagent,
    ExternalClaude,
    ExternalCodex,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileFingerprint {
    pub byte_len: u64,
    pub mtime_secs: i64,
    pub mtime_nanos: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dev: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ino: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub canonical_path: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParsedUsageTurn {
    pub timestamp_ms: u64,
    pub model: String,
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    #[serde(default)]
    pub cache_write_1h: u64,
    #[serde(default)]
    pub reasoning: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_nano_usd: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dedupe_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
}

impl ParsedUsageTurn {
    pub fn usage_tokens(&self) -> UsageTokens {
        UsageTokens::from_parts(
            self.input,
            self.output,
            self.cache_read,
            self.cache_write,
            self.reasoning,
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParsedUsageFile {
    pub session_id: String,
    pub source: UsageRecordSource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub runtime_thread_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_message: Option<String>,
    pub turns: Vec<ParsedUsageTurn>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CachedFileEntry {
    pub kind: ScannedFileKind,
    pub fingerprint: FileFingerprint,
    pub parsed: ParsedUsageFile,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageCacheFile {
    pub projection_version: u32,
    pub files: BTreeMap<String, CachedFileEntry>,
}

impl Default for UsageCacheFile {
    fn default() -> Self {
        Self {
            projection_version: USAGE_CACHE_PROJECTION_VERSION,
            files: BTreeMap::new(),
        }
    }
}
