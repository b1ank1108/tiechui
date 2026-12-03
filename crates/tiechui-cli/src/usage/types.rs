//! Data types for usage scanning, incremental caching, and snapshot aggregation.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
pub use tiechui_protocol::usage::{
    UsageDailyPoint, UsageHeatmapDay, UsageModelBreakdown, UsageProjectBreakdown, UsageProjectKind,
    UsageQueryParams, UsageRange, UsageRecentSession, UsageRecordSource, UsageScope, UsageSnapshot,
    UsageSource, UsageSummary, UsageTokens,
};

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
