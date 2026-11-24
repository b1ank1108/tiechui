//! A stand-in for `claude` in the end-to-end tests. `--version` prints a version; any other
//! invocation replays the ndjson script named by `FAKE_CLAUDE_SCRIPT` over stdio. Every inbound
//! line is appended to the file named by `FAKE_CLAUDE_LOG`, preceded by one `{"argv": [..]}` line
//! per launch. When `FAKE_CLAUDE_ENV_LOG` is set the environment received is written to it as
//! `NAME=value` lines. A launch with index N (0-based, counted in the log) plays
//! `<script>.<N>` when that file exists, else `<script>`.
//!
//! Script steps, one JSON object per line:
//! - `{"expect": {..}}`: read one inbound line; it must contain every key of the object
//!   (objects match by subset). A mismatch is logged and exits with 3.
//! - `{"emit": {..}}`: write the frame; any string `"$id"` takes the `request_id` of the last
//!   inbound control request.
//! - `{"sleep_ms": n}`, `{"hang": true}`, `{"exit": code}`, `{"stderr": "text"}`.
//! - `{"self_pid": "<file>"}`: write this process's pid to the file.
//! - `{"write": {"path": "<file>", "content": ".."}}`: write the file, relative to the working
//!   directory (a stand-in for Claude editing the workspace).
//! - `{"grandchild": "<file>"}`: start a long-lived child in this process group and write its
//!   pid to the file.
//! - `{"close_stdin": true}`: stop reading input for good, so writes to this process fail (unix).

#![allow(clippy::unwrap_used, clippy::print_stdout, clippy::zombie_processes)]

use std::io::{BufRead, Write};
use std::process::{Command, Stdio};
use std::time::Duration;

use serde_json::Value;

fn matches(expected: &Value, actual: &Value) -> bool {
    match (expected, actual) {
        (Value::Object(expected), Value::Object(actual)) => expected
            .iter()
            .all(|(key, value)| actual.get(key).is_some_and(|found| matches(value, found))),
        (Value::Array(expected), Value::Array(actual)) => {
            expected.len() == actual.len()
                && expected.iter().zip(actual).all(|(e, a)| matches(e, a))
        }
        _ => expected == actual,
    }
}

fn log(path: &Option<String>, line: &str) {
    if let Some(path) = path
        && let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
    {
        let _ = writeln!(file, "{line}");
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("--version") => {
            log_argv(&args);
            let version = std::env::var("FAKE_CLAUDE_VERSION").unwrap_or("2.1.322".into());
            println!("{version} (Claude Code)");
        }
        #[cfg(unix)]
        Some("--sleeper") => sleep_while_server_lives(args[1].parse().unwrap()),
        #[cfg(not(unix))]
        Some("--sleeper") => std::thread::sleep(Duration::from_secs(600)),
        _ => serve(&args),
    }
}

fn log_argv(args: &[String]) {
    log(
        &std::env::var("FAKE_CLAUDE_LOG").ok(),
        &serde_json::json!({ "argv": args }).to_string(),
    );
}

fn launch_index() -> usize {
    let Ok(path) = std::env::var("FAKE_CLAUDE_LOG") else {
        return 0;
    };
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter(|line| line.starts_with("{\"argv\":") && !line.contains("\"--version\""))
        .count()
}

fn replace_id(value: &mut Value, id: &Value) {
    match value {
        Value::String(text) if text == "$id" => *value = id.clone(),
        Value::Array(items) => items.iter_mut().for_each(|item| replace_id(item, id)),
        Value::Object(fields) => fields.values_mut().for_each(|item| replace_id(item, id)),
        _ => {}
    }
}

fn serve(args: &[String]) {
    let mut sleeper = Command::new(std::env::current_exe().unwrap());
    sleeper
        .arg("--sleeper")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(unix)]
    sleeper.arg(watch_parent().to_string());
    let base = std::env::var("FAKE_CLAUDE_SCRIPT").unwrap();
    let numbered = format!("{base}.{}", launch_index());
    let script = std::fs::read_to_string(&numbered)
        .or_else(|_| std::fs::read_to_string(&base))
        .unwrap();
    let log_path = std::env::var("FAKE_CLAUDE_LOG").ok();
    log_argv(args);
    if let Ok(path) = std::env::var("FAKE_CLAUDE_ENV_LOG") {
        let lines: Vec<String> = std::env::vars().map(|(k, v)| format!("{k}={v}")).collect();
        std::fs::write(path, lines.join("\n")).unwrap();
    }
    let stdin = std::io::stdin();
    let mut inbound = stdin.lock().lines();
    let mut stdout = std::io::stdout();
    let mut last_id = Value::Null;
    for line in script.lines().filter(|line| !line.trim().is_empty()) {
        let step: Value = serde_json::from_str(line).unwrap();
        if let Some(expected) = step.get("expect") {
            let actual = expect(&mut inbound, &log_path, expected);
            if let Some(id) = actual.get("request_id") {
                last_id = id.clone();
            }
        } else if let Some(frame) = step.get("emit") {
            let mut frame = frame.clone();
            replace_id(&mut frame, &last_id);
            writeln!(stdout, "{frame}").unwrap();
            stdout.flush().unwrap();
        } else {
            act(&step, &mut sleeper);
        }
    }
    for text in inbound.map_while(Result::ok) {
        log(&log_path, &text);
    }
}

fn expect(
    inbound: &mut impl Iterator<Item = std::io::Result<String>>,
    log_path: &Option<String>,
    expected: &Value,
) -> Value {
    let Some(Ok(text)) = inbound.next() else {
        log(log_path, "EOF while expecting");
        std::process::exit(4);
    };
    log(log_path, &text);
    let actual: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
    if !matches(expected, &actual) {
        log(log_path, &format!("MISMATCH expected {expected}"));
        eprintln!("fake claude: expected {expected}, got {text}");
        std::process::exit(3);
    }
    actual
}

fn act(step: &Value, sleeper: &mut Command) {
    if let Some(ms) = step.get("sleep_ms").and_then(Value::as_u64) {
        std::thread::sleep(Duration::from_millis(ms));
    } else if step.get("hang").is_some() {
        loop {
            std::thread::sleep(Duration::from_secs(3600));
        }
    } else if let Some(text) = step.get("stderr").and_then(Value::as_str) {
        eprintln!("{text}");
    } else if let Some(code) = step.get("exit").and_then(Value::as_i64) {
        std::process::exit(code as i32);
    } else if let Some(file) = step.get("self_pid").and_then(Value::as_str) {
        std::fs::write(file, std::process::id().to_string()).unwrap();
    } else if let Some(write) = step.get("write") {
        std::fs::write(
            write["path"].as_str().unwrap(),
            write["content"].as_str().unwrap(),
        )
        .unwrap();
    } else if let Some(file) = step.get("grandchild").and_then(Value::as_str) {
        let child = sleeper.spawn().unwrap();
        std::fs::write(file, child.id().to_string()).unwrap();
    } else if step.get("close_stdin").is_some() {
        close_stdin();
    }
}

/// Replaces stdin with `/dev/null`, which closes this end of the pipe while descriptor 0 stays
/// valid.
#[cfg(unix)]
fn close_stdin() {
    use std::os::fd::AsRawFd;
    let null = std::fs::File::open("/dev/null").unwrap();
    // SAFETY: both descriptors are open; dup2 only swaps what descriptor 0 refers to.
    assert_eq!(unsafe { libc::dup2(null.as_raw_fd(), 0) }, 0);
}

#[cfg(not(unix))]
fn close_stdin() {
    unimplemented!("close_stdin is unix-only");
}

#[cfg(unix)]
fn watch_parent() -> libc::pid_t {
    let parent = unsafe { libc::getppid() };
    if parent <= 1 {
        kill_self_group();
    }
    std::thread::spawn(move || {
        loop {
            std::thread::sleep(Duration::from_millis(50));
            if unsafe { libc::getppid() } != parent {
                kill_self_group();
            }
        }
    });
    parent
}

#[cfg(unix)]
fn kill_self_group() -> ! {
    unsafe {
        let pid = libc::getpid();
        if libc::getpgrp() == pid {
            libc::kill(-pid, libc::SIGKILL);
        }
    }
    std::process::exit(1);
}

// EOF can make the fake exit before its watchdog runs. Watching the app-server also leaves
// group cleanup to session/close while the server is alive.
#[cfg(unix)]
fn sleep_while_server_lives(server: libc::pid_t) {
    let deadline = std::time::Instant::now() + Duration::from_secs(600);
    while std::time::Instant::now() < deadline && unsafe { libc::kill(server, 0) } == 0 {
        std::thread::sleep(Duration::from_millis(50));
    }
}
