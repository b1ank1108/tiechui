use std::time::Duration;

pub(crate) const HOUR_SECS: u64 = 3600;

#[cfg(feature = "fake-runtime")]
static CLOCK_FILE: std::sync::LazyLock<Option<std::path::PathBuf>> =
    std::sync::LazyLock::new(|| {
        std::env::var_os("CHUI_CLAUDE_CLOCK_FILE").map(std::path::PathBuf::from)
    });

pub(crate) fn now_ms() -> u64 {
    #[cfg(feature = "fake-runtime")]
    if let Some(path) = CLOCK_FILE.as_ref() {
        return std::fs::read_to_string(path)
            .expect("read Claude test clock")
            .trim()
            .parse()
            .expect("Claude test clock is Unix milliseconds");
    }
    tiechui_session::now_ms()
}

pub(crate) async fn wait_until(due_at: u64) {
    // A monotonic sleep may pause while the machine sleeps. Cache expiry follows wall time.
    let max_sleep_ms = 30_000;
    #[cfg(feature = "fake-runtime")]
    let max_sleep_ms = if CLOCK_FILE.is_some() {
        10
    } else {
        max_sleep_ms
    };
    loop {
        let remaining = due_at.saturating_sub(now_ms());
        if remaining == 0 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(remaining.min(max_sleep_ms))).await;
    }
}
