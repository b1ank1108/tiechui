//! Unified usage log scanning, incremental caching, cross-source deduplication, and aggregation.

mod aggregate;
mod cache;
mod external_claude;
mod external_codex;
mod scanner;
mod tiechui_parser;
mod time;
mod types;

#[cfg(test)]
mod tests;

use std::sync::Mutex;
use std::time::Duration;

pub use aggregate::aggregate;
pub use cache::{load_cache, save_cache_atomic};
pub use external_claude::parse_claude_jsonl_file;
pub use external_codex::parse_codex_jsonl_file;
pub use scanner::{ScannedCorpus, ScannedSession, UsageScanPaths, scan_all};
pub use tiechui_parser::parse_tiechui_session_file;
pub use time::{LocalDate, parse_iso8601_to_unix_ms};
pub use types::{
    CachedFileEntry, FileFingerprint, ParsedUsageFile, ParsedUsageTurn, ScanStats, ScannedFileKind,
    USAGE_CACHE_PROJECTION_VERSION, UsageCacheFile, UsageDailyPoint, UsageHeatmapDay,
    UsageModelBreakdown, UsageProjectBreakdown, UsageProjectKind, UsageQueryParams, UsageRange,
    UsageRecentSession, UsageRecordSource, UsageScope, UsageSnapshot, UsageSource, UsageSummary,
    UsageTokens,
};

/// Default staleness window before `UsageService::snapshot` triggers an incremental disk rescan.
pub const DEFAULT_USAGE_TTL: Duration = Duration::from_secs(5 * 60);

#[derive(Default)]
struct ServiceState {
    corpus: Option<ScannedCorpus>,
    scanned_at_ms: Option<u64>,
    last_stats: Option<ScanStats>,
}

/// Stateful host-scoped usage service with TTL caching, ready for `chui app-server` RPC handlers.
pub struct UsageService {
    paths: UsageScanPaths,
    ttl_ms: u64,
    state: Mutex<ServiceState>,
}

impl UsageService {
    pub fn new(paths: UsageScanPaths) -> Self {
        Self::with_ttl(paths, DEFAULT_USAGE_TTL)
    }

    pub fn with_ttl(paths: UsageScanPaths, ttl: Duration) -> Self {
        let ttl_ms = u64::try_from(ttl.as_millis()).unwrap_or(u64::MAX);
        Self {
            paths,
            ttl_ms,
            state: Mutex::new(ServiceState::default()),
        }
    }

    /// Return a snapshot for `params`, running an incremental scan only when uninitialized or
    /// when the cached corpus is older than the configured TTL (5 minutes by default).
    pub fn snapshot(&self, host_id: &str, params: UsageQueryParams) -> UsageSnapshot {
        self.snapshot_at(host_id, params, tiechui_session::now_ms())
    }

    /// Deterministic-clock variant of [`Self::snapshot`].
    pub fn snapshot_at(
        &self,
        host_id: &str,
        params: UsageQueryParams,
        now_ms: u64,
    ) -> UsageSnapshot {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let stale = guard
            .scanned_at_ms
            .is_none_or(|scanned_at| now_ms.saturating_sub(scanned_at) >= self.ttl_ms);
        let (corpus, scanned_at) = match (&guard.corpus, guard.scanned_at_ms) {
            (Some(corpus), Some(scanned_at)) if !stale => (corpus, scanned_at),
            _ => {
                let (corpus, stats) = scan_all(&self.paths);
                guard.scanned_at_ms = Some(now_ms);
                guard.last_stats = Some(stats);
                (&*guard.corpus.insert(corpus), now_ms)
            }
        };
        aggregate(corpus, host_id, params, scanned_at, now_ms)
    }

    /// Force an incremental disk rescan and return a fresh snapshot for `params`.
    pub fn refresh(&self, host_id: &str, params: UsageQueryParams) -> UsageSnapshot {
        self.refresh_at(host_id, params, tiechui_session::now_ms())
    }

    /// Deterministic-clock variant of [`Self::refresh`].
    pub fn refresh_at(
        &self,
        host_id: &str,
        params: UsageQueryParams,
        now_ms: u64,
    ) -> UsageSnapshot {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let (corpus, stats) = scan_all(&self.paths);
        let snapshot = aggregate(&corpus, host_id, params, now_ms, now_ms);
        guard.corpus = Some(corpus);
        guard.scanned_at_ms = Some(now_ms);
        guard.last_stats = Some(stats);
        snapshot
    }

    /// Stats from the most recent incremental disk scan, if any has executed.
    pub fn last_scan_stats(&self) -> Option<ScanStats> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .last_stats
    }
}
