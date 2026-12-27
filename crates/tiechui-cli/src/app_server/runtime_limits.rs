use std::collections::HashMap;
use std::sync::Mutex;

use tiechui_protocol::{RuntimeLimitWindow, RuntimeLimits};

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
        let updated = RuntimeLimits {
            runtime: runtime.to_owned(),
            windows,
            updated_at: Some(tiechui_session::now_ms()),
        };
        let mut entries = lock(&self.entries);
        let changed = entries
            .get(runtime)
            .map_or(!updated.windows.is_empty(), |previous| {
                previous.windows != updated.windows
            });
        entries.insert(runtime.to_owned(), updated.clone());
        changed.then_some(updated)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use tiechui_protocol::RuntimeLimitStatus;

    use super::*;
    use crate::app_server::{ExternalOpen, Server, SessionConfig};

    fn window(percent: u32, status: RuntimeLimitStatus) -> RuntimeLimitWindow {
        RuntimeLimitWindow {
            id: "five_hour".into(),
            window_minutes: Some(300),
            used_percent: percent,
            resets_at: Some(1_798_348_777_000),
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
