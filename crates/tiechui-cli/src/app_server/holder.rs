//! `session/check_holder`: detects whether an external runtime session is concurrently held
//! by a CLI process outside `chui`'s own process tree.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

use serde_json::Value;
use tiechui_protocol::DEFAULT_RUNTIME;
use tiechui_protocol::app::{SessionCheckHolderParams, SessionCheckHolderResult};
use tiechui_session::SessionStore;
use tokio_util::sync::CancellationToken;

use super::{Reply, Server, blocking, lock, parse, value};

pub(super) async fn check(server: &Arc<Server>, params: Value) -> Reply {
    let params: SessionCheckHolderParams = parse(params)?;
    let path: Option<PathBuf> = {
        let sessions = lock(&server.sessions);
        sessions.get(&params.thread_id).map(|live| live.path.clone())
    };
    let home = server.home.clone();
    let thread_id = params.thread_id.0;
    let result = blocking(move |cancel| check_blocking(&home, &thread_id, path, cancel)).await?;
    value(result)
}

fn check_blocking(
    home: &std::path::Path,
    thread_id: &str,
    known_path: Option<PathBuf>,
    cancel: &CancellationToken,
) -> Result<SessionCheckHolderResult, String> {
    let path = match known_path {
        Some(p) => p,
        None => match find_session_path(home, thread_id, cancel) {
            Some(p) => p,
            None => return Ok(SessionCheckHolderResult::not_held()),
        },
    };
    let store = match SessionStore::open_read_only(&path, cancel) {
        Ok(store) => store,
        Err(_) => return Ok(SessionCheckHolderResult::not_held()),
    };
    let runtime = store
        .header()
        .runtime
        .as_deref()
        .unwrap_or(DEFAULT_RUNTIME);
    if runtime == DEFAULT_RUNTIME {
        return Ok(SessionCheckHolderResult::not_held());
    }
    let Some(external_id) = tiechui_runtime::external_id_for(&store, runtime) else {
        return Ok(SessionCheckHolderResult::not_held());
    };
    if external_id.trim().is_empty() {
        return Ok(SessionCheckHolderResult::not_held());
    }
    Ok(detect_holder(runtime, &external_id))
}

fn find_session_path(
    home: &std::path::Path,
    thread_id: &str,
    cancel: &CancellationToken,
) -> Option<PathBuf> {
    let sessions_root = home.join("sessions");
    let dirs = std::fs::read_dir(&sessions_root).ok()?;
    for entry in dirs.flatten() {
        if cancel.is_cancelled() {
            return None;
        }
        let dir = entry.path();
        if !dir.is_dir() {
            continue;
        }
        let Ok(files) = std::fs::read_dir(&dir) else {
            continue;
        };
        for file in files.flatten() {
            let path = file.path();
            if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                continue;
            }
            if let Ok(store) = SessionStore::open_read_only(&path, cancel)
                && store.header().id == thread_id
            {
                return Some(path);
            }
        }
    }
    None
}

#[cfg(unix)]
fn detect_holder(runtime: &str, external_id: &str) -> SessionCheckHolderResult {
    let output = std::process::Command::new("ps")
        .args(["-eo", "pid=,ppid=,tty=,args="])
        .output();
    let Ok(output) = output else {
        return SessionCheckHolderResult::not_held();
    };
    if !output.status.success() {
        return SessionCheckHolderResult::not_held();
    }
    let text = String::from_utf8_lossy(&output.stdout);
    find_external_holder(&text, std::process::id(), runtime, external_id)
}

#[cfg(not(unix))]
fn detect_holder(_runtime: &str, _external_id: &str) -> SessionCheckHolderResult {
    SessionCheckHolderResult::not_held()
}

struct ProcRow<'a> {
    pid: u32,
    ppid: u32,
    tty: &'a str,
    args: &'a str,
}

fn parse_ps_rows(ps_output: &str) -> Vec<ProcRow<'_>> {
    let mut rows = Vec::new();
    for line in ps_output.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let Some(pid_s) = parts.next() else {
            continue;
        };
        let Some(ppid_s) = parts.next() else {
            continue;
        };
        let Some(tty) = parts.next() else {
            continue;
        };
        let (Ok(pid), Ok(ppid)) = (pid_s.parse::<u32>(), ppid_s.parse::<u32>()) else {
            continue;
        };
        let rest_offset = trimmed
            .find(tty)
            .map(|idx| idx + tty.len())
            .unwrap_or(trimmed.len());
        let args = trimmed[rest_offset..].trim_start();
        if !args.is_empty() {
            rows.push(ProcRow {
                pid,
                ppid,
                tty,
                args,
            });
        }
    }
    rows
}

fn collect_descendants(rows: &[ProcRow<'_>], root_pid: u32) -> HashSet<u32> {
    let mut by_parent: HashMap<u32, Vec<u32>> = HashMap::new();
    for row in rows {
        by_parent.entry(row.ppid).or_default().push(row.pid);
    }
    let mut owned = HashSet::new();
    let mut stack = vec![root_pid];
    while let Some(pid) = stack.pop() {
        if owned.insert(pid)
            && let Some(children) = by_parent.get(&pid)
        {
            stack.extend(children.iter().copied());
        }
    }
    owned
}

fn runtime_matches_args(runtime: &str, args: &str) -> Option<String> {
    let head = args.split_whitespace().next().unwrap_or("");
    let base = std::path::Path::new(head)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(head)
        .to_ascii_lowercase();
    let lower_args = args.to_ascii_lowercase();
    let matched = match runtime {
        "codex" => base.contains("codex") || lower_args.contains("/codex "),
        "claude" => base.contains("claude") || lower_args.contains("/claude "),
        "agy" => {
            base.contains("agy")
                || base.contains("antigravity")
                || lower_args.contains("/agy ")
        }
        other => base == other.to_ascii_lowercase(),
    };
    matched.then(|| base)
}

pub(crate) fn find_external_holder(
    ps_output: &str,
    self_pid: u32,
    runtime: &str,
    external_id: &str,
) -> SessionCheckHolderResult {
    let rows = parse_ps_rows(ps_output);
    let owned = collect_descendants(&rows, self_pid);
    for row in &rows {
        if owned.contains(&row.pid) {
            continue;
        }
        if !row.args.contains(external_id) {
            continue;
        }
        if let Some(proc_name) = runtime_matches_args(runtime, row.args) {
            let tty = (!matches!(row.tty, "?" | "??" | "-")).then(|| row.tty.to_owned());
            return SessionCheckHolderResult {
                held_outside: true,
                process: Some(proc_name),
                pid: Some(row.pid),
                tty,
            };
        }
    }
    SessionCheckHolderResult::not_held()
}

trait HolderExt {
    fn not_held() -> Self;
}

impl HolderExt for SessionCheckHolderResult {
    fn not_held() -> Self {
        Self {
            held_outside: false,
            process: None,
            pid: None,
            tty: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn external_holder_detects_outside_cli_and_ignores_own_descendants() {
        let ps = "\
  100     1 ??       /usr/local/bin/chui app-server
  101   100 ??       /usr/local/bin/claude --resume sess-abc-123 --output-format stream-json
  102   101 ??       node helper sess-abc-123
  500   499 ttys004  /opt/homebrew/bin/claude --resume sess-abc-123
  600   599 ttys005  /usr/local/bin/codex resume thr-other
";
        let hit = find_external_holder(ps, 100, "claude", "sess-abc-123");
        assert!(hit.held_outside);
        assert_eq!(hit.process.as_deref(), Some("claude"));
        assert_eq!(hit.pid, Some(500));
        assert_eq!(hit.tty.as_deref(), Some("ttys004"));

        let ps_only_own = "\
  100     1 ??       /usr/local/bin/chui app-server
  101   100 ??       /usr/local/bin/claude --resume sess-abc-123 --output-format stream-json
  102   101 ??       node helper sess-abc-123
";
        let none = find_external_holder(ps_only_own, 100, "claude", "sess-abc-123");
        assert!(!none.held_outside);
        assert!(none.pid.is_none());

        let codex_hit = find_external_holder(ps, 100, "codex", "thr-other");
        assert!(codex_hit.held_outside);
        assert_eq!(codex_hit.process.as_deref(), Some("codex"));
        assert_eq!(codex_hit.pid, Some(600));
        assert_eq!(codex_hit.tty.as_deref(), Some("ttys005"));
    }
}
