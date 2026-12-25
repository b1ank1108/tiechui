//! `session/check_holder`: detects whether an external runtime session is concurrently held
//! by a CLI process outside `chui`'s own process tree.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::Value;
use tiechui_protocol::app::{SessionCheckHolderParams, SessionCheckHolderResult};
use tiechui_protocol::{DEFAULT_RUNTIME, ThreadId};
use tiechui_session::{SessionInfo, read_header};
use tokio_util::sync::CancellationToken;

use super::{Reply, Server, blocking, lock, parse, value};

pub(super) async fn check(server: &Arc<Server>, params: Value) -> Reply {
    let params: SessionCheckHolderParams = parse(params)?;
    let server = server.clone();
    let result = blocking(move |cancel| {
        let target = external_thread(&server, &params.thread_id, cancel);
        Ok(match target {
            Some((runtime, id)) if !id.trim().is_empty() => detect_holder(&runtime, &id),
            _ => SessionCheckHolderResult::not_held(),
        })
    })
    .await?;
    value(result)
}

fn external_thread(
    server: &Server,
    thread_id: &ThreadId,
    cancel: &CancellationToken,
) -> Option<(String, String)> {
    if let Some(live) = lock(&server.sessions).get(thread_id) {
        return Some((live.runtime.clone(), live.external_id.clone()?));
    }
    let SessionInfo { path, header } = find_session(&server.home, &thread_id.0, cancel)?;
    let runtime = header
        .runtime
        .as_deref()
        .filter(|r| *r != DEFAULT_RUNTIME)?;
    let id = tiechui_runtime::read_external_id_for(&path, &header, runtime, cancel)?;
    Some((runtime.to_owned(), id))
}

fn find_session(home: &Path, thread_id: &str, cancel: &CancellationToken) -> Option<SessionInfo> {
    let dirs = std::fs::read_dir(home.join("sessions")).ok()?;
    for dir in dirs.flatten() {
        if cancel.is_cancelled() {
            return None;
        }
        let Ok(files) = std::fs::read_dir(dir.path()) else {
            continue;
        };
        for file in files.flatten() {
            if cancel.is_cancelled() {
                return None;
            }
            if let Some(session) = matching_session(file.path(), thread_id) {
                return Some(session);
            }
        }
    }
    None
}

fn matching_session(path: PathBuf, thread_id: &str) -> Option<SessionInfo> {
    if path.extension()? != "jsonl" {
        return None;
    }
    let header = read_header(&path).ok()?;
    (header.id == thread_id).then_some(SessionInfo { path, header })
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
            base.contains("agy") || base.contains("antigravity") || lower_args.contains("/agy ")
        }
        other => base == other.to_ascii_lowercase(),
    };
    matched.then_some(base)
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
    use serde_json::json;
    use tiechui_session::{EntryKind, SessionStore};
    use tokio::sync::{mpsc, watch};

    use super::*;
    use crate::app_server::Live;

    #[tokio::test]
    async fn missing_session_is_not_held() {
        let home = tempfile::tempdir().unwrap();
        let server = Server::new(home.path().to_owned());
        let result = check(&server, json!({"thread_id": "missing"}))
            .await
            .unwrap();
        assert_eq!(result, json!({"held_outside": false}));
        server.shutdown_all().await;
    }

    #[tokio::test]
    async fn native_session_is_not_held() {
        let home = tempfile::tempdir().unwrap();
        let server = Server::new(home.path().to_owned());
        let store =
            SessionStore::create(home.path(), home.path(), &CancellationToken::new()).unwrap();
        let result = check(&server, json!({"thread_id": store.header().id}))
            .await
            .unwrap();
        assert_eq!(result, json!({"held_outside": false}));
        server.shutdown_all().await;
    }

    #[tokio::test]
    async fn open_external_session_uses_live_id_without_a_file() {
        let home = tempfile::tempdir().unwrap();
        let server = Server::new(home.path().to_owned());
        let mut live = Live::native_for_test(
            home.path().join("absent.jsonl"),
            home.path().to_owned(),
            mpsc::channel(1).0,
            Default::default(),
            watch::channel(None).1,
        );
        let session = Arc::get_mut(&mut live).unwrap();
        session.runtime = "codex".into();
        session.external_id = Some("current-thread".into());
        let thread = live.thread_id.clone();
        lock(&server.sessions).insert(thread.clone(), live);
        assert_eq!(
            external_thread(&server, &thread, &CancellationToken::new()),
            Some(("codex".into(), "current-thread".into()))
        );
        server.shutdown_all().await;
    }

    #[tokio::test]
    async fn closed_external_session_uses_the_last_on_branch_thread() {
        let home = tempfile::tempdir().unwrap();
        let server = Server::new(home.path().to_owned());
        let cancel = CancellationToken::new();
        let mut store = SessionStore::create_for_runtime(
            home.path(),
            home.path(),
            Some("claude"),
            false,
            None,
            &cancel,
        )
        .unwrap();
        let thread = ThreadId(store.header().id.clone());
        let entry = |data| EntryKind::Custom {
            kind: tiechui_runtime::THREAD_ENTRY.into(),
            data,
        };
        let root = store
            .append(entry(json!({"id": "legacy"})), &cancel)
            .unwrap()
            .id
            .clone();
        store
            .append(
                entry(json!({"runtime": "claude", "id": "discarded"})),
                &cancel,
            )
            .unwrap();
        store.branch_to(&root).unwrap();
        store
            .append(entry(json!({"runtime": "codex", "id": "other"})), &cancel)
            .unwrap();
        let expected = tiechui_runtime::external_id_for(&store, "claude").unwrap();
        assert_eq!(expected, "legacy");
        drop(store);
        assert_eq!(
            external_thread(&server, &thread, &cancel),
            Some(("claude".into(), expected))
        );
        server.shutdown_all().await;
    }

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
