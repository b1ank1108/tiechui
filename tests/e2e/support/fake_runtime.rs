#![allow(dead_code, clippy::unwrap_used, clippy::zombie_processes)]

use std::io::Write;
use std::process::Command;
use std::time::Duration;

use serde::Deserialize;
use serde_json::Value;

pub const FAKE_CLAUDE_SCRIPT: &str = "FAKE_CLAUDE_SCRIPT";
pub const FAKE_CLAUDE_LOG: &str = "FAKE_CLAUDE_LOG";
pub const FAKE_CLAUDE_ENV_LOG: &str = "FAKE_CLAUDE_ENV_LOG";
pub const FAKE_CLAUDE_VERSION: &str = "FAKE_CLAUDE_VERSION";

pub const FAKE_CODEX_SCRIPT: &str = "FAKE_CODEX_SCRIPT";
pub const FAKE_CODEX_LOG: &str = "FAKE_CODEX_LOG";
pub const FAKE_CODEX_VERSION: &str = "FAKE_CODEX_VERSION";

/// Closes the pipe while keeping descriptor 0 valid.
#[cfg(unix)]
pub fn close_stdin() {
    use std::os::fd::AsRawFd;
    let null = std::fs::File::open("/dev/null").unwrap();
    // SAFETY: both descriptors are open; dup2 only swaps what descriptor 0 refers to.
    assert_eq!(unsafe { libc::dup2(null.as_raw_fd(), 0) }, 0);
}

#[cfg(not(unix))]
pub fn close_stdin() {
    unimplemented!("close_stdin is unix-only");
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WriteFile {
    pub path: String,
    pub content: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum ClaudeStep {
    Expect(Value),
    Emit(Value),
    SleepMs(u64),
    Hang(bool),
    Stderr(String),
    Exit(i32),
    SelfPid(String),
    Write(WriteFile),
    WriteVisual(WriteFile),
    Grandchild(String),
    CloseStdin(bool),
}

pub fn matches(expected: &Value, actual: &Value, allow_wildcard: bool) -> bool {
    match (expected, actual) {
        (Value::String(text), _) if allow_wildcard && text == "*" => true,
        (Value::Object(expected), Value::Object(actual)) => expected.iter().all(|(key, value)| {
            actual
                .get(key)
                .is_some_and(|found| matches(value, found, allow_wildcard))
        }),
        (Value::Array(expected), Value::Array(actual)) => {
            expected.len() == actual.len()
                && expected
                    .iter()
                    .zip(actual)
                    .all(|(e, a)| matches(e, a, allow_wildcard))
        }
        _ => expected == actual,
    }
}

pub fn log(path: &Option<String>, line: &str) {
    if let Some(path) = path
        && let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
    {
        let _ = writeln!(file, "{line}");
    }
}

pub fn expect_frame(
    inbound: &mut impl Iterator<Item = std::io::Result<String>>,
    log_path: &Option<String>,
    expected: &Value,
    allow_wildcard: bool,
    label: &str,
) -> Value {
    let Some(Ok(text)) = inbound.next() else {
        log(log_path, "EOF while expecting");
        std::process::exit(4);
    };
    log(log_path, &text);
    let actual: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
    if !matches(expected, &actual, allow_wildcard) {
        log(log_path, &format!("MISMATCH expected {expected}"));
        eprintln!("{label}: expected {expected}, got {text}");
        std::process::exit(3);
    }
    actual
}

pub fn drain_inbound(
    inbound: impl Iterator<Item = std::io::Result<String>>,
    log_path: &Option<String>,
) {
    for text in inbound.map_while(Result::ok) {
        log(log_path, &text);
    }
}

pub fn sleep_ms(ms: u64) {
    std::thread::sleep(Duration::from_millis(ms));
}

pub fn hang() -> ! {
    loop {
        std::thread::sleep(Duration::from_secs(3600));
    }
}

pub fn write_self_pid(file: &str) {
    std::fs::write(file, std::process::id().to_string()).unwrap();
}

pub fn write_file(write: &WriteFile) {
    std::fs::write(&write.path, &write.content).unwrap();
}

pub fn spawn_grandchild(sleeper: &mut Command, file: &str) {
    let child = sleeper.spawn().unwrap();
    std::fs::write(file, child.id().to_string()).unwrap();
}
