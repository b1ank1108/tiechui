//! A stand-in for `codex` in the end-to-end tests. `--version` prints a version; `app-server`
//! replays the ndjson script named by `FAKE_CODEX_SCRIPT` over stdio. Every inbound line is
//! appended to the file named by `FAKE_CODEX_LOG`, as are `thread/closed` emissions so their
//! order relative to requests in another process can be checked.
//!
//! Script steps, one JSON object per line:
//! - `{"expect": {..}}`: read one inbound line; it must contain every key of the object
//!   (objects match by subset, `"*"` matches anything). A mismatch is logged and exits with 3.
//! - `{"emit": {..}}`: write the frame; a top-level `"id": "$id"` takes the id of the last
//!   inbound request.
//! - `{"sleep_ms": n}`, `{"hang": true}`, `{"exit": code}`.
//! - `{"self_pid": "<file>"}`: write this process's pid to the file.
//! - `{"write": {"path": "<file>", "content": ".."}}`: write the file, relative to the working
//!   directory (a stand-in for Codex editing the workspace).
//! - `{"grandchild": "<file>"}`: start a long-lived child in this process group and write its
//!   pid to the file.
//!
//! When the script ends the fake keeps reading (and logging) stdin until it closes.

#![allow(clippy::unwrap_used, clippy::print_stdout, clippy::zombie_processes)]

#[path = "support/fake_runtime.rs"]
mod fake_runtime;

use std::collections::HashMap;
use std::io::{BufRead, Write};
use std::process::{Command, Stdio};
use std::time::Duration;

use fake_runtime::{FAKE_CODEX_LOG, FAKE_CODEX_SCRIPT, FAKE_CODEX_VERSION, WriteFile};
use serde::Deserialize;
use serde_json::Value;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ExpectStep {
    expect: Value,
    #[serde(default)]
    save_id: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
enum CodexAction {
    Emit(Value),
    SleepMs(u64),
    Hang(bool),
    CloseStdin(bool),
    Exit(i32),
    SelfPid(String),
    Write(WriteFile),
    WriteVisual(WriteFile),
    Mcp(Value),
    Remove(String),
    Grandchild(String),
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum CodexStep {
    Expect(ExpectStep),
    Action(CodexAction),
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("--version") => {
            log_argv(&args);
            let version = std::env::var(FAKE_CODEX_VERSION).unwrap_or("0.171.0".into());
            println!("codex-cli {version}");
        }
        Some("--sleeper") => std::thread::sleep(Duration::from_secs(600)),
        Some("app-server") => serve(&args),
        other => {
            eprintln!("fake codex: unexpected arguments {other:?}");
            std::process::exit(2);
        }
    }
}

fn log_argv(args: &[String]) {
    fake_runtime::log(
        &std::env::var(FAKE_CODEX_LOG).ok(),
        &serde_json::json!({
            "argv": args,
            "codex_home": std::env::var("CODEX_HOME").ok(),
        })
        .to_string(),
    );
}

fn call_mcp(args: &[String], request: Value) -> Value {
    let value = args
        .iter()
        .find_map(|arg| arg.strip_prefix("mcp_servers.tiechui.url="))
        .unwrap();
    let url: String = serde_json::from_str(value).unwrap();
    assert!(url.starts_with("http://127.0.0.1:"));
    let token = std::env::var("TIECHUI_MCP_TOKEN").unwrap();
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            reqwest::Client::builder()
                .no_proxy()
                .build()
                .unwrap()
                .post(url)
                .bearer_auth(token)
                .json(&request)
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .json()
                .await
                .unwrap()
        })
}

fn launch_index() -> usize {
    let Ok(path) = std::env::var(FAKE_CODEX_LOG) else {
        return 0;
    };
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter(|line| line.starts_with("{\"argv\":") && !line.contains("\"--version\""))
        .count()
}

fn serve(args: &[String]) {
    let base = std::env::var(FAKE_CODEX_SCRIPT).unwrap();
    let numbered = format!("{base}.{}", launch_index());
    let script = std::fs::read_to_string(&numbered)
        .or_else(|_| std::fs::read_to_string(&base))
        .unwrap();
    let log_path = std::env::var(FAKE_CODEX_LOG).ok();
    log_argv(args);
    let mut sleeper = Command::new(std::env::current_exe().unwrap());
    sleeper
        .arg("--sleeper")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let stdin = std::io::stdin();
    let mut inbound = stdin.lock().lines();
    let mut stdout = std::io::stdout();
    let mut last_id = Value::Null;
    let mut sandbox = Value::Null;
    let mut saved_ids: HashMap<String, Value> = HashMap::new();
    for (index, line) in script.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let step: CodexStep = match serde_json::from_str(line) {
            Ok(step) => step,
            Err(error) => {
                let message = format!(
                    "fake codex: invalid script step on line {}: {error}",
                    index + 1
                );
                fake_runtime::log(&log_path, &message);
                eprintln!("{message}");
                std::process::exit(2);
            }
        };
        match step {
            CodexStep::Expect(ExpectStep { expect, save_id }) => {
                let actual = fake_runtime::expect_frame(
                    &mut inbound,
                    &log_path,
                    &expect,
                    true,
                    "fake codex",
                );
                if let Some(id) = actual.get("id") {
                    last_id = id.clone();
                    if let Some(alias) = save_id {
                        saved_ids.insert(alias, id.clone());
                    }
                }
                if actual["method"] == "turn/start" {
                    sandbox = actual["params"]["sandboxPolicy"].clone();
                }
            }
            CodexStep::Action(CodexAction::Emit(mut frame)) => {
                if frame["method"] == "thread/closed" {
                    fake_runtime::log(&log_path, line);
                }
                if let Some(raw_id) = frame.get("id").and_then(Value::as_str) {
                    if raw_id == "$id" {
                        frame["id"] = last_id.clone();
                    } else if let Some(alias) = raw_id.strip_prefix('$')
                        && let Some(saved) = saved_ids.get(alias)
                    {
                        frame["id"] = saved.clone();
                    }
                }
                writeln!(stdout, "{frame}").unwrap();
                stdout.flush().unwrap();
            }
            CodexStep::Action(CodexAction::SleepMs(ms)) => fake_runtime::sleep_ms(ms),
            CodexStep::Action(CodexAction::Hang(true)) => fake_runtime::hang(),
            CodexStep::Action(CodexAction::Hang(false)) => {}
            CodexStep::Action(CodexAction::CloseStdin(true)) => fake_runtime::close_stdin(),
            CodexStep::Action(CodexAction::CloseStdin(false)) => {}
            CodexStep::Action(CodexAction::Exit(code)) => std::process::exit(code),
            CodexStep::Action(CodexAction::SelfPid(file)) => fake_runtime::write_self_pid(&file),
            CodexStep::Action(CodexAction::Write(write)) => fake_runtime::write_file(&write),
            CodexStep::Action(CodexAction::WriteVisual(write)) => {
                assert_eq!(sandbox["type"], "workspaceWrite");
                let roots = sandbox["writableRoots"].as_array().unwrap();
                assert_eq!(roots.len(), 1);
                let dir = std::path::Path::new(roots[0].as_str().unwrap());
                std::fs::write(dir.join(write.path), write.content).unwrap();
            }
            CodexStep::Action(CodexAction::Mcp(request)) => {
                let reply = call_mcp(args, request);
                fake_runtime::log(&log_path, &serde_json::json!({"mcp":reply}).to_string());
            }
            CodexStep::Action(CodexAction::Remove(path)) => std::fs::remove_file(path).unwrap(),
            CodexStep::Action(CodexAction::Grandchild(file)) => {
                fake_runtime::spawn_grandchild(&mut sleeper, &file);
            }
        }
    }
    fake_runtime::drain_inbound(inbound, &log_path);
}
