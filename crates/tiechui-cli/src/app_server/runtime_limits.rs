use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use tiechui_protocol::{RuntimeLimitWindow, RuntimeLimits};
use tiechui_runtime::{Driver, Launch};
use tokio_util::sync::CancellationToken;

use super::lock;

pub(super) const RUNTIME_LIMITS_CHANGED: &str = "runtimes/limits_changed";

#[derive(Default)]
pub(super) struct RuntimeLimitsStore {
    entries: Mutex<HashMap<String, RuntimeLimits>>,
}

impl RuntimeLimitsStore {
    pub(super) fn get(&self, runtime: &str) -> RuntimeLimits {
        lock(&self.entries)
            .get(runtime)
            .cloned()
            .unwrap_or_else(|| RuntimeLimits {
                runtime: runtime.to_owned(),
                windows: Vec::new(),
                updated_at: None,
            })
    }

    pub(super) fn report(
        &self,
        runtime: &str,
        windows: Vec<RuntimeLimitWindow>,
    ) -> Option<RuntimeLimits> {
        self.report_at(runtime, windows, tiechui_session::now_ms())
    }

    fn report_at(
        &self,
        runtime: &str,
        windows: Vec<RuntimeLimitWindow>,
        now_ms: u64,
    ) -> Option<RuntimeLimits> {
        let mut entries = lock(&self.entries);
        let previous = entries
            .get(runtime)
            .map(|stored| stored.windows.as_slice())
            .unwrap_or(&[]);
        let merged = merge_windows(previous, windows, now_ms);
        let (updated, changed) = store_windows(&mut entries, runtime, merged, now_ms);
        changed.then_some(updated)
    }

    pub(super) fn replace(
        &self,
        runtime: &str,
        mut windows: Vec<RuntimeLimitWindow>,
    ) -> (RuntimeLimits, bool) {
        windows.sort_by(|a, b| a.id.cmp(&b.id));
        let mut entries = lock(&self.entries);
        store_windows(&mut entries, runtime, windows, tiechui_session::now_ms())
    }
}

pub(super) async fn query_driver(
    driver: Arc<dyn Driver>,
    launch: Launch,
    shutdown: CancellationToken,
) -> Result<Option<Vec<RuntimeLimitWindow>>, String> {
    tokio::select! {
        biased;
        () = shutdown.cancelled() => Err("server shutting down".to_owned()),
        res = driver.read_limits(&launch) => res,
    }
}

fn store_windows(
    entries: &mut HashMap<String, RuntimeLimits>,
    runtime: &str,
    windows: Vec<RuntimeLimitWindow>,
    now_ms: u64,
) -> (RuntimeLimits, bool) {
    let updated = RuntimeLimits {
        runtime: runtime.to_owned(),
        windows,
        updated_at: Some(now_ms),
    };
    let changed = entries
        .get(runtime)
        .map_or(!updated.windows.is_empty(), |previous| {
            previous.windows != updated.windows
        });
    entries.insert(runtime.to_owned(), updated.clone());
    (updated, changed)
}

fn merge_windows(
    previous: &[RuntimeLimitWindow],
    incoming: Vec<RuntimeLimitWindow>,
    now_ms: u64,
) -> Vec<RuntimeLimitWindow> {
    let mut merged: Vec<RuntimeLimitWindow> = previous
        .iter()
        .filter(|window| !is_expired(window, now_ms))
        .cloned()
        .collect();
    for window in incoming {
        if let Some(slot) = merged.iter_mut().find(|existing| existing.id == window.id) {
            *slot = window;
        } else {
            merged.push(window);
        }
    }
    merged.sort_by(|a, b| a.id.cmp(&b.id));
    merged
}

fn is_expired(window: &RuntimeLimitWindow, now_ms: u64) -> bool {
    window
        .resets_at
        .is_some_and(|resets_at| resets_at <= now_ms)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use tiechui_protocol::RuntimeLimitStatus;

    use super::*;
    use crate::app_server::{ExternalOpen, Server, SessionConfig};

    fn window(percent: u32, status: RuntimeLimitStatus) -> RuntimeLimitWindow {
        window_with(
            "five_hour",
            Some(300),
            percent,
            Some(1_798_348_777_000),
            status,
        )
    }

    fn window_with(
        id: &str,
        window_minutes: Option<u32>,
        used_percent: u32,
        resets_at: Option<u64>,
        status: RuntimeLimitStatus,
    ) -> RuntimeLimitWindow {
        RuntimeLimitWindow {
            id: id.into(),
            window_minutes,
            used_percent,
            resets_at,
            status,
        }
    }

    #[test]
    fn runtime_limits_store_dedups_and_updates_timestamp() {
        let store = RuntimeLimitsStore::default();
        let empty = store.get("claude");
        assert!(empty.windows.is_empty());
        assert_eq!(empty.updated_at, None);

        let first = store
            .report("claude", vec![window(93, RuntimeLimitStatus::Warning)])
            .expect("first non-empty report changes");
        assert!(first.updated_at.is_some());

        let duplicate = store.report("claude", vec![window(93, RuntimeLimitStatus::Warning)]);
        assert_eq!(duplicate, None);
        let stored = store.get("claude");
        assert!(stored.updated_at >= first.updated_at);

        let changed = store
            .report("claude", vec![window(100, RuntimeLimitStatus::Exhausted)])
            .expect("different window changes");
        assert_eq!(changed.windows[0].used_percent, 100);
    }

    #[test]
    fn runtime_limits_store_merges_by_id_drops_expired_and_replaces_on_query() {
        let store = RuntimeLimitsStore::default();
        let primary_initial = window_with(
            "primary",
            Some(300),
            93,
            Some(10_000),
            RuntimeLimitStatus::Warning,
        );
        let secondary_initial = window_with(
            "secondary",
            Some(10_080),
            40,
            Some(50_000),
            RuntimeLimitStatus::Allowed,
        );
        let no_reset = window_with("extra", None, 20, None, RuntimeLimitStatus::Allowed);

        let first = store
            .report_at(
                "codex",
                vec![secondary_initial.clone(), primary_initial, no_reset.clone()],
                5_000,
            )
            .expect("initial report changes");
        assert_eq!(
            first
                .windows
                .iter()
                .map(|w| w.id.as_str())
                .collect::<Vec<_>>(),
            vec!["extra", "primary", "secondary"]
        );

        let primary_updated = window_with(
            "primary",
            Some(300),
            100,
            Some(20_000),
            RuntimeLimitStatus::Exhausted,
        );
        let merged = store
            .report_at("codex", vec![primary_updated.clone()], 15_000)
            .expect("partial update replaces primary while keeping unexpired windows");
        assert_eq!(
            merged.windows,
            vec![no_reset.clone(), primary_updated, secondary_initial]
        );

        let secondary_updated = window_with(
            "secondary",
            Some(10_080),
            55,
            Some(60_000),
            RuntimeLimitStatus::Allowed,
        );
        let pruned = store
            .report_at("codex", vec![secondary_updated.clone()], 20_000)
            .expect("expired primary is dropped when not reported");
        assert_eq!(pruned.windows, vec![no_reset, secondary_updated]);

        let replaced_only = window_with(
            "primary",
            Some(300),
            10,
            Some(90_000),
            RuntimeLimitStatus::Allowed,
        );
        let (replaced, changed) = store.replace("codex", vec![replaced_only.clone()]);
        assert!(changed);
        assert_eq!(replaced.windows, vec![replaced_only.clone()]);

        let (_, unchanged) = store.replace("codex", vec![replaced_only]);
        assert!(!unchanged);

        let (cleared, changed) = store.replace("codex", Vec::new());
        assert!(changed);
        assert!(cleared.windows.is_empty());

        let (_, unchanged) = store.replace("codex", Vec::new());
        assert!(!unchanged);
    }

    #[tokio::test]
    async fn runtime_limits_hook_does_not_keep_server_alive() {
        let home = tempfile::tempdir().unwrap();
        let server = Server::new(home.path().to_owned());
        let weak = Arc::downgrade(&server);
        let mut config = SessionConfig::new(
            home.path().to_owned(),
            ExternalOpen::New {
                cwd: home.path().to_owned(),
                inline_visuals: false,
                origin: None,
            },
        );
        server.configure_external_limits(&mut config);
        let hook = config.limits_hook.expect("limits hook configured");
        server.shutdown_all().await;
        drop(server);
        assert_eq!(weak.strong_count(), 0);
        hook.report("claude", vec![window(50, RuntimeLimitStatus::Allowed)]);
    }
}
