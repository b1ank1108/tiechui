#![allow(clippy::unwrap_used)]

mod support;

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde_json::{Value, json};
use tempfile::TempDir;
use tiechui_protocol::app::{SessionEvent, SessionSummary, Snapshot};
use tiechui_protocol::{ApprovalRequest, EventKind, FilePreview, Item, KnownItem, TurnStatus};
use tiechui_providers::testing::ScriptedServer;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout};
use tokio_util::sync::CancellationToken;

struct Client {
    _child: Child,
    stdin: ChildStdin,
    lines: Lines<BufReader<ChildStdout>>,
    next: u64,
    events: Vec<SessionEvent>,
    /// Other notifications.
    notices: Vec<Value>,
}

impl Client {
    async fn read(&mut self) -> Value {
        let line = tokio::time::timeout(Duration::from_secs(15), self.lines.next_line())
            .await
            .expect("app-server stalled")
            .unwrap()
            .expect("app-server exited");
        serde_json::from_str(&line).unwrap()
    }

    async fn call(&mut self, method: &str, params: Value) -> Result<Value, Value> {
        let id = self.send(method, params).await;
        self.reply(id).await
    }

    async fn send(&mut self, method: &str, params: Value) -> u64 {
        self.next += 1;
        let request =
            json!({"jsonrpc": "2.0", "id": self.next, "method": method, "params": params});
        self.stdin
            .write_all(format!("{request}\n").as_bytes())
            .await
            .unwrap();
        self.next
    }

    async fn reply(&mut self, id: u64) -> Result<Value, Value> {
        loop {
            let message = self.read().await;
            if message["id"] == id {
                return match message.get("error") {
                    Some(error) => Err(error.clone()),
                    None => Ok(message["result"].clone()),
                };
            }
            self.buffer(message);
        }
    }

    fn buffer(&mut self, message: Value) {
        if message["method"] == "session/event" {
            self.events
                .push(serde_json::from_value(message["params"].clone()).unwrap());
        } else if message.get("method").is_some() {
            self.notices.push(message);
        }
    }

    /// Takes the params of the first buffered or incoming notification that matches.
    async fn notice(&mut self, matches: impl Fn(&str, &Value) -> bool) -> Value {
        loop {
            let found = self
                .notices
                .iter()
                .position(|n| matches(n["method"].as_str().unwrap_or_default(), &n["params"]));
            if let Some(index) = found {
                return self.notices.remove(index)["params"].take();
            }
            let message = self.read().await;
            self.buffer(message);
        }
    }

    async fn ok(&mut self, method: &str, params: Value) -> Value {
        self.call(method, params).await.unwrap()
    }

    /// Takes the buffered and incoming events up to the first one that matches.
    async fn until(&mut self, matches: impl Fn(&EventKind) -> bool) -> Vec<SessionEvent> {
        loop {
            if let Some(index) = self.events.iter().position(|e| matches(&e.event.event)) {
                return self.events.drain(..=index).collect();
            }
            let message = self.read().await;
            self.buffer(message);
        }
    }
}

struct Fixture {
    root: TempDir,
    home: PathBuf,
    cwd: PathBuf,
    server: ScriptedServer,
}

impl Fixture {
    async fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        let cwd = root.path().join("work");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::write(cwd.join("hello.txt"), "before\n").unwrap();
        let fixtures =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../tiechui-providers/tests/fixtures/e2e");
        let step = |file: &str, contains: &[&str]| {
            json!({"path": "/v1/chat/completions", "status": 200,
                "body_file": fixtures.join(file), "body_contains": contains})
        };
        let script = root.path().join("script.json");
        std::fs::write(
            &script,
            json!([
                step("completions-read.sse", &["Change hello.txt"]),
                step("completions-edit.sse", &["call_read"]),
                step("completions-answer.sse", &["call_edit"]),
            ])
            .to_string(),
        )
        .unwrap();
        let server = ScriptedServer::from_file(&script, CancellationToken::new())
            .await
            .unwrap();
        std::fs::write(home.join("config.toml"), "model = \"fixture/model\"\n").unwrap();
        std::fs::write(
            home.join("providers.toml"),
            format!(
                "[fixture]\nwire = \"openai-completions\"\nbase_url = \"{}\"\napi_key_env = \"TC_E2E_FAKE_KEY\"\nmodels = [{{ id = \"model\", context_window = 200000, max_output = 4096 }}]\n",
                server.uri()
            ),
        )
        .unwrap();
        Self {
            root,
            home,
            cwd,
            server,
        }
    }

    async fn client(&self) -> Client {
        self.client_with_env(&[]).await
    }

    async fn client_with_env(&self, extra_env: &[(&str, &str)]) -> Client {
        let mut command = support::command();
        command
            .env("TIECHUI_HOME", &self.home)
            .env("HOME", self.root.path())
            .env("TC_E2E_FAKE_KEY", "not-a-real-key")
            .current_dir(&self.cwd)
            .arg("app-server")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true);
        for (key, value) in extra_env {
            command.env(key, value);
        }
        let mut child = command.spawn().unwrap();
        let stdin = child.stdin.take().unwrap();
        let lines = BufReader::new(child.stdout.take().unwrap()).lines();
        Client {
            _child: child,
            stdin,
            lines,
            next: 0,
            events: vec![],
            notices: vec![],
        }
    }
}

fn snapshot(value: Value) -> Snapshot {
    serde_json::from_value(value).unwrap()
}

fn visual_dir(session: &Snapshot) -> PathBuf {
    Path::new(&session.path).with_extension("").join("visuals")
}

impl Client {
    async fn visual_session(&mut self, cwd: &Path, enabled: bool) -> Snapshot {
        snapshot(
            self.ok(
                "session/open",
                json!({"cwd": cwd, "inline_visuals": enabled}),
            )
            .await,
        )
    }

    async fn read_visual(&mut self, session: &Snapshot, file: &str) -> Result<Value, Value> {
        self.call(
            "session/visual_read",
            json!({"thread_id": session.thread_id, "file": file}),
        )
        .await
    }

    async fn visual_error(&mut self, session: &Snapshot, file: &str, kind: &str) {
        let err = self.read_visual(session, file).await.unwrap_err();
        assert_eq!(err["code"], -32013, "{file:?}: {err}");
        assert_eq!(err["data"], json!({"kind": kind}), "{file:?}: {err}");
        assert!(!err.to_string().contains(&session.path));
    }
}

#[tokio::test]
async fn visual_read_resolves_only_the_enabled_sessions_own_html() {
    let fixture = Fixture::new().await;
    let mut client = fixture.client().await;
    let first = client.visual_session(&fixture.cwd, true).await;
    let second = client.visual_session(&fixture.cwd, true).await;
    let disabled = client.visual_session(&fixture.cwd, false).await;
    let dir = visual_dir(&first);
    std::fs::create_dir(dir.join("charts")).unwrap();
    std::fs::write(dir.join("charts/report.htm"), "<p>性能</p>").unwrap();
    std::fs::write(dir.join("report.html"), "first").unwrap();
    std::fs::write(visual_dir(&second).join("report.html"), "second").unwrap();
    assert_eq!(
        client
            .read_visual(&first, "charts/report.htm")
            .await
            .unwrap(),
        json!({"html": "<p>性能</p>"})
    );
    assert_eq!(
        client.read_visual(&first, "report.html").await.unwrap(),
        json!({"html": "first"})
    );
    assert_eq!(
        client.read_visual(&second, "report.html").await.unwrap(),
        json!({"html": "second"})
    );
    client
        .visual_error(&second, "charts/report.htm", "not_found")
        .await;
    client
        .visual_error(&disabled, "report.html", "not_enabled")
        .await;
    client
        .ok("session/close", json!({"thread_id": first.thread_id}))
        .await;
    client
        .visual_error(&first, "report.html", "not_found")
        .await;
    let reopened = snapshot(client.ok("session/open", json!({"path": first.path})).await);
    assert_eq!(
        client.read_visual(&reopened, "report.html").await.unwrap(),
        json!({"html": "first"})
    );
}

#[tokio::test]
async fn visual_read_rejects_paths_outside_its_html_namespace() {
    let fixture = Fixture::new().await;
    let mut client = fixture.client().await;
    let session = client.visual_session(&fixture.cwd, true).await;
    let other = client.visual_session(&fixture.cwd, true).await;
    let target = visual_dir(&other).join("report.html");
    std::fs::write(&target, "other").unwrap();
    std::fs::write(visual_dir(&session).join("report.txt"), "private").unwrap();
    let cross_session = format!("../../{}/visuals/report.html", other.thread_id.0);
    for file in [
        "report.txt",
        "report.html.js",
        "",
        ".",
        "./report.html",
        "../report.html",
        "/report.html",
        "file:///report.html",
        "C:/report.html",
        r"C:\report.html",
        "x//report.html",
        "x/../report.html",
        "x/./report.html",
        "report.html/",
        "bad\0.html",
        "report:stream.html",
        target.to_str().unwrap(),
        &cross_session,
    ] {
        client.visual_error(&session, file, "invalid_path").await;
    }
}

#[cfg(unix)]
#[tokio::test]
async fn visual_read_rejects_links_special_files_and_a_replaced_root() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::os::unix::net::UnixListener;

    let fixture = Fixture::new().await;
    let mut client = fixture.client().await;
    let session = client.visual_session(&fixture.cwd, true).await;
    let other = client.visual_session(&fixture.cwd, true).await;
    let root = visual_dir(&session);
    let foreign = visual_dir(&other);
    assert_eq!(root.metadata().unwrap().permissions().mode() & 0o777, 0o700);
    std::fs::write(foreign.join("report.html"), "other").unwrap();
    std::fs::write(root.join("own.html"), "own").unwrap();
    symlink("own.html", root.join("link.html")).unwrap();
    symlink(&foreign, root.join("alias")).unwrap();
    std::fs::hard_link(foreign.join("report.html"), root.join("hard.html")).unwrap();
    for path in ["link.html", "alias/report.html", "hard.html"] {
        client.visual_error(&session, path, "invalid_path").await;
    }
    std::fs::create_dir(root.join("directory.html")).unwrap();
    client
        .visual_error(&session, "directory.html", "not_file")
        .await;
    let socket = fixture.root.path().join("socket");
    let _listener = UnixListener::bind(&socket).unwrap();
    #[expect(
        clippy::disallowed_methods,
        reason = "test moves Unix socket into visuals directory"
    )]
    std::fs::rename(socket, root.join("socket.html")).unwrap();
    client
        .visual_error(&session, "socket.html", "not_file")
        .await;

    #[expect(
        clippy::disallowed_methods,
        reason = "test swaps visuals root directory with symlink"
    )]
    std::fs::rename(&root, root.with_file_name("old")).unwrap();
    symlink(&foreign, &root).unwrap();
    client
        .visual_error(&session, "report.html", "invalid_path")
        .await;
    #[expect(
        clippy::disallowed_methods,
        reason = "test swaps symlinked visuals root with foreign directory"
    )]
    std::fs::rename(&root, root.with_file_name("alias")).unwrap();
    #[expect(
        clippy::disallowed_methods,
        reason = "test moves foreign directory onto visuals root"
    )]
    std::fs::rename(&foreign, &root).unwrap();
    client
        .visual_error(&session, "report.html", "invalid_path")
        .await;
}

#[tokio::test]
async fn visual_read_bounds_utf8_bytes_including_the_exact_limit() {
    let fixture = Fixture::new().await;
    let mut client = fixture.client().await;
    let session = client.visual_session(&fixture.cwd, true).await;
    let file = visual_dir(&session).join("report.html");
    let exact = "é".repeat(262_144);
    std::fs::write(&file, &exact).unwrap();
    assert_eq!(
        client.read_visual(&session, "report.html").await.unwrap()["html"],
        exact
    );
    std::fs::write(&file, format!("{exact}x")).unwrap();
    client
        .visual_error(&session, "report.html", "too_large")
        .await;
    for invalid in [b"\xff".as_slice(), b"a\0b"] {
        std::fs::write(&file, invalid).unwrap();
        client
            .visual_error(&session, "report.html", "not_text")
            .await;
    }
}

#[tokio::test]
async fn inline_visuals_are_fixed_at_creation_across_resume_reload_and_restart() {
    let fixture = Fixture::new().await;
    let mut client = fixture.client().await;
    let mut sessions = Vec::new();
    let with_visuals = json!({"cwd": fixture.cwd, "inline_visuals": true});
    for (params, enabled) in [
        (with_visuals.clone(), true),
        (json!({"cwd": fixture.cwd, "inline_visuals": false}), false),
        (with_visuals, true),
        (json!({"cwd": fixture.cwd}), false),
    ] {
        let opened = client.ok("session/open", params).await;
        assert_eq!(opened["inline_visuals"], enabled);
        let path = Path::new(opened["path"].as_str().unwrap());
        let header: Value = serde_json::from_str(
            std::fs::read_to_string(path)
                .unwrap()
                .lines()
                .next()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(header["inline_visuals"], enabled);
        assert_eq!(path.with_extension("").join("visuals").is_dir(), enabled);
        let delta = client
            .ok(
                "session/open",
                json!({
                    "path": path, "inline_visuals": !enabled,
                    "resume_token": opened["resume_token"], "since_seq": opened["seq"]
                }),
            )
            .await;
        assert_eq!(delta["mode"], "delta");
        assert_eq!(delta["inline_visuals"], enabled);
        let thread = json!({"thread_id": opened["thread_id"]});
        let reloaded = client.ok("session/reload", thread.clone()).await;
        assert_eq!(reloaded["inline_visuals"], enabled);
        client.ok("session/close", thread).await;
        sessions.push((path.to_owned(), enabled));
    }
    drop(client);
    let mut restarted = fixture.client().await;
    for (path, enabled) in sessions {
        let err = restarted
            .call("session/open", json!({"cwd": fixture.cwd, "path": path}))
            .await
            .unwrap_err();
        assert_eq!(err["code"], -32602);
        let reopened = restarted
            .ok(
                "session/open",
                json!({
                    "path": path, "inline_visuals": !enabled
                }),
            )
            .await;
        assert_eq!(reopened["inline_visuals"], enabled);
        assert_eq!(path.with_extension("").join("visuals").is_dir(), enabled);
    }
}

#[cfg(all(unix, feature = "workspace"))]
#[tokio::test]
async fn github_details_selects_the_requested_repo_and_pr_independently_of_the_git_panel() {
    let fixture = Fixture::new().await;
    let path = support::github_path(
        fixture.root.path(),
        r#"
case "$*" in
  'pr view --json number,state,isDraft,url')
    echo '{"number":7,"state":"OPEN","isDraft":true,"url":"https://github.com/acme/toys/pull/7"}' ;;
  'pr view 18 --repo acme/toys --json number,title,additions,deletions,url,headRefOid,headRefName')
    echo '{"number":18,"title":"Keep history","additions":69,"deletions":3,"url":"https://github.com/Acme/toys/pull/18","headRefOid":"0123456789abcdef0123456789abcdef01234567","headRefName":"topic"}' ;;
  *) exit 1 ;;
esac
"#,
    );
    let mut client = fixture.client_with_env(&[("PATH", &path)]).await;
    client
        .ok("initialize", json!({"protocol_version": 1}))
        .await;
    assert_eq!(
        client.ok("git/pr", json!({"root":fixture.cwd})).await,
        json!({"number":7,"state":"draft","url":"https://github.com/acme/toys/pull/7"})
    );
    let details = client
        .ok(
            "git/pr_details",
            json!({
                "root":fixture.cwd,"repo":"Acme/toys","number":18
            }),
        )
        .await;
    assert_eq!(
        details,
        json!({
            "repo":"acme/toys","number":18,"url":"https://github.com/acme/toys/pull/18",
            "info":{"status":"available","title":"Keep history","additions":69,"deletions":3,
                "head_sha":"0123456789abcdef0123456789abcdef01234567","head_branch":"topic"}
        })
    );
}

#[cfg(all(unix, feature = "workspace"))]
#[tokio::test]
async fn git_run_create_pr_invokes_gh_and_propagates_errors() {
    let fixture = Fixture::new().await;
    let path = support::github_path(
        fixture.root.path(),
        r#"
if [ -f "$HOME/fail" ]; then
  echo 'a pull request already exists' >&2
  exit 1
fi
case "$*" in
  'pr create --fill')
    echo 'https://github.com/acme/toys/pull/99'
    echo 'Creating pull request...' >&2 ;;
  *) echo "unexpected args: $*" >&2; exit 2 ;;
esac
"#,
    );
    let mut client = fixture.client_with_env(&[("PATH", &path)]).await;
    client
        .ok("initialize", json!({"protocol_version": 1}))
        .await;
    let created = client
        .ok(
            "git/run",
            json!({"root": fixture.cwd, "op": {"kind": "create_pr"}}),
        )
        .await;
    assert_eq!(
        created["output"],
        "https://github.com/acme/toys/pull/99\nCreating pull request..."
    );
    let queries = std::fs::read_to_string(fixture.root.path().join("gh-queries")).unwrap();
    assert_eq!(
        queries.lines().collect::<Vec<_>>(),
        vec!["pr create --fill"]
    );

    std::fs::write(fixture.root.path().join("fail"), "").unwrap();
    let err = client
        .call(
            "git/run",
            json!({"root": fixture.cwd, "op": {"kind": "create_pr"}}),
        )
        .await
        .unwrap_err();
    assert_eq!(err["message"], "a pull request already exists");
}

#[cfg(all(unix, feature = "workspace"))]
#[tokio::test]
async fn github_details_distinguishes_unavailable_data_without_exposing_gh_errors() {
    let fixture = Fixture::new().await;
    let path = support::github_path(
        fixture.root.path(),
        r#"
case "$3" in
  1) echo 'To get started with GitHub CLI, please run: gh auth login' >&2; exit 4 ;;
  2) echo 'HTTP 403: API rate limit exceeded for redacted-user' >&2; exit 1 ;;
  3) echo 'error connecting to api.github.com: dial tcp: lookup: no such host' >&2; exit 1 ;;
  4) echo 'GraphQL: Could not resolve to a PullRequest with the number of 4.' >&2; exit 1 ;;
  5) echo '{"number":5,"url":"https://github.com/acme/toys/pull/5","title":"No counts","headRefOid":"0123456789abcdef0123456789abcdef01234567","deletions":null}' ;;
  6) echo '{"number":6,"url":"https://github.com.untrusted.invalid/acme/toys/pull/6","title":"Bogus","headRefOid":"0123456789abcdef0123456789abcdef01234567","additions":0,"deletions":0}' ;;
  7) echo 'redacted private data' >&2; exit 1 ;;
  8) echo '{"number":8,"url":"https://github.com/acme/toys/pull/8","title":"Empty commit PR","headRefOid":"2222222222222222222222222222222222222222","headRefName":null,"additions":0,"deletions":0}' ;;
  *) exit 2 ;;
esac
"#,
    );
    let input = |number| json!({"root":fixture.cwd,"repo":"acme/toys","number":number});
    let mut client = fixture.client_with_env(&[("PATH", &path)]).await;
    client.ok("initialize", json!({"protocol_version":1})).await;
    for (number, reason) in [
        (1, "not_logged_in"),
        (2, "rate_limited"),
        (3, "network"),
        (4, "not_found"),
        (6, "invalid_response"),
        (7, "unknown"),
    ] {
        let result = client.ok("git/pr_details", input(number)).await;
        assert_eq!(
            result["info"],
            json!({"status":"unavailable","reason":reason})
        );
        assert!(!result.to_string().contains("redacted"));
    }
    assert_eq!(
        client.ok("git/pr_details", input(5)).await["info"],
        json!({
            "status":"stats_missing","title":"No counts","head_sha":"0123456789abcdef0123456789abcdef01234567","head_branch":null
        })
    );
    assert_eq!(
        client.ok("git/pr_details", input(8)).await,
        json!({
            "repo": "acme/toys",
            "number": 8,
            "url": "https://github.com/acme/toys/pull/8",
            "info": {
                "status": "available",
                "title": "Empty commit PR",
                "head_sha": "2222222222222222222222222222222222222222",
                "head_branch": null,
                "additions": 0,
                "deletions": 0
            }
        })
    );
    for params in [
        input(0),
        json!({"root":fixture.cwd,"repo":"--help/../other","number":1}),
    ] {
        assert_eq!(
            client.call("git/pr_details", params).await.unwrap_err()["code"],
            -32602
        );
    }
    let mut missing = fixture
        .client_with_env(&[("PATH", fixture.cwd.to_str().unwrap())])
        .await;
    missing
        .ok("initialize", json!({"protocol_version":1}))
        .await;
    assert_eq!(
        missing.ok("git/pr_details", input(1)).await["info"],
        json!({"status":"unavailable","reason":"gh_missing"})
    );
    assert!(
        missing
            .ok("git/pr", json!({"root":fixture.cwd}))
            .await
            .is_null()
    );
}

fn turns(snapshot: &Snapshot) -> usize {
    match &snapshot.events[0].event {
        EventKind::ThreadStarted { thread, .. } => thread.turns.len(),
        other => panic!("snapshot starts with {other:?}"),
    }
}

#[tokio::test]
async fn sessions_converse_ask_approvals_and_fork_through_app_server() {
    let fixture = Fixture::new().await;
    let mut client = fixture.client().await;
    let cwd = fixture.cwd.display().to_string();
    let init = client
        .ok("initialize", json!({"protocol_version": 1}))
        .await;
    assert_eq!(init["home"], json!(fixture.home.display().to_string()));
    assert_eq!(
        client.call("nothing", json!({})).await.unwrap_err()["code"],
        -32601
    );

    let first = snapshot(
        client
            .ok("session/open", json!({"cwd": cwd, "mode": "rules"}))
            .await,
    );
    assert_eq!(turns(&first), 0);
    let thread = json!(first.thread_id);
    client
        .ok(
            "session/submit",
            json!({"thread_id": thread, "op": {"kind": "user_input", "delivery": "follow_up",
                "content": [{"kind": "text", "text": "Change hello.txt to after"}]}}),
        )
        .await;
    let asked = client
        .until(|e| matches!(e, EventKind::ApprovalRequested { .. }))
        .await;
    let last = asked.last().unwrap();
    assert!(last.seq > first.seq);
    let EventKind::ApprovalRequested {
        approval_id,
        request: ApprovalRequest::Permission { tool, preview, .. },
        ..
    } = &last.event.event
    else {
        panic!("expected a permission request");
    };
    assert_eq!(tool, "edit");
    assert_eq!(
        preview,
        &Some(Box::new(FilePreview {
            before: "before\n".into(),
            after: "after\n".into()
        }))
    );

    // A late snapshot shows the open turn and the pending approval; later events follow it.
    let waiting = snapshot(
        client
            .ok("session/snapshot", json!({"thread_id": thread}))
            .await,
    );
    assert_eq!(waiting.seq, last.seq);
    assert!(matches!(
        &waiting.events.last().unwrap().event,
        EventKind::ApprovalRequested { .. }
    ));
    let listed: Vec<SessionSummary> =
        serde_json::from_value(client.ok("session/list", json!({"cwd": cwd})).await).unwrap();
    assert_eq!(
        listed[0].live,
        Some(tiechui_protocol::app::LiveState::Waiting)
    );

    client
        .ok(
            "session/submit",
            json!({"thread_id": thread, "op": {"kind": "approval_response",
                "approval_id": approval_id, "decision": {"kind": "allow_once"}}}),
        )
        .await;
    let finished = client
        .until(|e| matches!(e, EventKind::TurnCompleted { .. }))
        .await;
    assert_eq!(finished[0].seq, waiting.seq + 1);
    let EventKind::TurnCompleted { turn } = &finished.last().unwrap().event.event else {
        unreachable!()
    };
    assert_eq!(turn.status, TurnStatus::Completed);
    assert!(turn.started_at > 0 && turn.ended_at >= Some(turn.started_at));
    assert_eq!(
        std::fs::read_to_string(fixture.cwd.join("hello.txt")).unwrap(),
        "after\n"
    );
    let message = turn
        .items
        .iter()
        .find_map(|item| match item {
            Item::Known(KnownItem::UserMessage { id, .. }) => Some(id.0.clone()),
            _ => None,
        })
        .unwrap();

    // Metadata, a second concurrent session, and a fork through the finished turn.
    client
        .ok(
            "session/rename",
            json!({"path": first.path, "title": "Renamed"}),
        )
        .await;
    let second = snapshot(client.ok("session/open", json!({"cwd": cwd})).await);
    assert_ne!(second.thread_id, first.thread_id);
    let forked = snapshot(
        client
            .ok(
                "session/fork",
                json!({"thread_id": thread, "item_id": message}),
            )
            .await,
    );
    assert_ne!(forked.path, first.path);
    assert_eq!(turns(&forked), 1);
    let listed: Vec<SessionSummary> =
        serde_json::from_value(client.ok("session/list", json!({"cwd": cwd})).await).unwrap();
    assert_eq!(listed.len(), 2);
    let renamed = listed.iter().find(|s| s.path == first.path).unwrap();
    assert_eq!(renamed.title.as_deref(), Some("Renamed"));
    assert_eq!(renamed.live, Some(tiechui_protocol::app::LiveState::Idle));

    // Branching before the only turn leaves an empty thread after the new epoch.
    client
        .ok(
            "session/branch",
            json!({"thread_id": thread, "item_id": message}),
        )
        .await;
    let replayed = client
        .until(|e| matches!(e, EventKind::ThreadStarted { replay: true, .. }))
        .await;
    assert!(matches!(&replayed.last().unwrap().event.event,
        EventKind::ThreadStarted { thread, .. } if thread.turns.is_empty()));

    client
        .ok(
            "session/archive",
            json!({"path": forked.path, "archived": true}),
        )
        .await;
    client
        .ok("session/trash", json!({"path": first.path}))
        .await;
    let listed: Vec<SessionSummary> = serde_json::from_value(
        client
            .ok("session/list", json!({"cwd": cwd, "archived": true}))
            .await,
    )
    .unwrap();
    assert_eq!(listed.len(), 1);
    assert!(listed[0].archived_at.is_some());
    assert!(
        client
            .call("session/snapshot", json!({"thread_id": thread}))
            .await
            .is_err()
    );
    fixture.server.verify().unwrap();
}

fn client_ids(items: impl IntoIterator<Item = Item>) -> Vec<Option<String>> {
    items
        .into_iter()
        .filter_map(|item| match item {
            Item::Known(KnownItem::UserMessage { client_id, .. }) => Some(client_id),
            _ => None,
        })
        .collect()
}

fn history_client_ids(snapshot: &Snapshot) -> Vec<Option<String>> {
    match &snapshot.events[0].event {
        EventKind::ThreadStarted { thread, .. } => {
            client_ids(thread.turns.iter().flat_map(|turn| turn.items.clone()))
        }
        other => panic!("snapshot starts with {other:?}"),
    }
}

#[tokio::test]
async fn client_id_is_echoed_on_user_messages_and_queue_and_survives_reopen() {
    let fixture = Fixture::new().await;
    let mut client = fixture.client().await;
    let opened = snapshot(
        client
            .ok(
                "session/open",
                json!({"cwd": fixture.cwd.display().to_string(), "mode": "rules"}),
            )
            .await,
    );
    let thread = json!(opened.thread_id);
    let input = |text: &str, client_id: &str| {
        json!({"thread_id": thread, "op": {"kind": "user_input", "delivery": "follow_up",
            "client_id": client_id, "content": [{"kind": "text", "text": text}]}})
    };
    client
        .ok("session/submit", input("Change hello.txt to after", "c-1"))
        .await;
    let asked = client
        .until(|e| matches!(e, EventKind::ApprovalRequested { .. }))
        .await;
    assert_eq!(
        client_ids(asked.iter().filter_map(|e| match &e.event.event {
            EventKind::ItemCompleted { item, .. } => Some(item.clone()),
            _ => None,
        })),
        [Some("c-1".to_owned())]
    );
    let EventKind::ApprovalRequested { approval_id, .. } = &asked.last().unwrap().event.event
    else {
        unreachable!()
    };

    client.ok("session/submit", input("queued", "c-2")).await;
    let queued = client
        .until(|e| matches!(e, EventKind::QueueUpdated { follow_up, .. } if !follow_up.is_empty()))
        .await;
    let EventKind::QueueUpdated { follow_up, .. } = &queued.last().unwrap().event.event else {
        unreachable!()
    };
    assert_eq!(follow_up[0].client_id.as_deref(), Some("c-2"));
    let live = snapshot(
        client
            .ok("session/snapshot", json!({"thread_id": thread}))
            .await,
    );
    assert!(live.events.iter().any(|e| matches!(&e.event,
        EventKind::QueueUpdated { follow_up, .. }
            if follow_up.iter().any(|q| q.client_id.as_deref() == Some("c-2")))));
    client
        .ok(
            "session/submit",
            json!({"thread_id": thread, "op": {"kind": "retract",
                "message_ids": [follow_up[0].message_id]}}),
        )
        .await;
    let retracted = client
        .until(|e| matches!(e, EventKind::InputRetracted { .. }))
        .await;
    let EventKind::InputRetracted { inputs } = &retracted.last().unwrap().event.event else {
        unreachable!()
    };
    assert_eq!(inputs[0].client_id.as_deref(), Some("c-2"));

    client
        .ok(
            "session/submit",
            json!({"thread_id": thread, "op": {"kind": "approval_response",
                "approval_id": approval_id, "decision": {"kind": "allow_once"}}}),
        )
        .await;
    client
        .until(|e| matches!(e, EventKind::TurnCompleted { .. }))
        .await;
    let done = snapshot(
        client
            .ok("session/snapshot", json!({"thread_id": thread}))
            .await,
    );
    assert_eq!(history_client_ids(&done), [Some("c-1".to_owned())]);

    client
        .ok("session/close", json!({"thread_id": thread}))
        .await;
    let reopened = snapshot(
        client
            .ok("session/open", json!({"path": opened.path}))
            .await,
    );
    assert_eq!(history_client_ids(&reopened), [Some("c-1".to_owned())]);
}

#[cfg(unix)]
#[tokio::test]
async fn the_native_shortcut_steers_only_the_observed_head_of_the_active_turn() {
    check_native_send(NativeSend::Shortcut).await;
}

#[cfg(unix)]
#[tokio::test]
async fn native_send_now_steers_the_selected_second_message_once_across_clients() {
    check_native_send(NativeSend::Selected).await;
}

#[cfg(unix)]
enum NativeSend {
    Selected,
    Shortcut,
}

#[cfg(unix)]
async fn check_native_send(action: NativeSend) {
    let fixture = Fixture::new().await;
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let socket = dir.path().join("shortcut.sock");
    let mut daemon = fixture.spawn_daemon(&socket, None);
    wait_for_socket(&socket).await;
    let mut first = fixture.connect_client(&socket);
    let mut second = fixture.connect_client(&socket);
    let opened = snapshot(
        first
            .ok("session/open", json!({"cwd":fixture.cwd,"mode":"rules"}))
            .await,
    );
    second.ok("session/open", json!({"path":opened.path})).await;
    let submit = |op: Value| json!({"thread_id":opened.thread_id,"op":op});
    let input = |text: &str| {
        submit(json!({"kind":"user_input","delivery":"follow_up",
        "content":[{"kind":"text","text":text}]}))
    };
    first
        .ok("session/submit", input("Change hello.txt to after"))
        .await;
    let gate = first
        .until(|e| matches!(e, EventKind::ApprovalRequested { .. }))
        .await;
    let EventKind::ApprovalRequested {
        turn_id: Some(turn),
        approval_id,
        ..
    } = &gate.last().unwrap().event.event
    else {
        unreachable!()
    };
    first
        .ok(
            "session/submit",
            submit(json!({"kind":"set_queue_paused","paused":true})),
        )
        .await;
    for text in ["A", "B"] {
        first.ok("session/submit", input(text)).await;
    }
    let queued = second
        .until(|e| {
            matches!(e, EventKind::QueueUpdated { follow_up, paused:true, .. }
                if follow_up.len() == 2)
        })
        .await;
    let EventKind::QueueUpdated { follow_up, .. } = &queued.last().unwrap().event.event else {
        unreachable!()
    };
    let [a, b] = follow_up.as_slice() else {
        unreachable!()
    };
    let steer = |entry: &tiechui_protocol::QueuedInput| {
        submit(json!({
            "kind":"steer_queued_head","turn_id":turn,"message_id":entry.message_id
        }))
    };
    let send = match action {
        NativeSend::Selected => submit(json!({"kind":"send_queued_now","message_id":b.message_id})),
        NativeSend::Shortcut => {
            let shortcut = steer(a);
            second
                .ok(
                    "session/submit",
                    submit(json!({
                        "kind":"move_queued","operation_id":"swap","message_id":b.message_id,
                        "anchor_id":a.message_id,"position":"before"
                    })),
                )
                .await;
            let error = first.call("session/submit", shortcut).await.unwrap_err();
            assert_eq!(error["code"], -32012);
            assert_eq!(error["data"]["kind"], "not_queue_head");
            steer(b)
        }
    };
    first.ok("session/submit", send.clone()).await;
    let duplicate = second.call("session/submit", send).await.unwrap_err();
    assert_eq!(duplicate["data"]["kind"], "in_flight");
    first
        .ok(
            "session/submit",
            submit(json!({"kind":"approval_response","approval_id":approval_id,
        "decision":{"kind":"allow_once"}})),
        )
        .await;
    let done = second
        .until(|e| matches!(e, EventKind::TurnCompleted { .. }))
        .await;
    let EventKind::TurnCompleted { turn: completed } = &done.last().unwrap().event.event else {
        unreachable!()
    };
    assert_eq!(&completed.id, turn);
    assert_eq!(completed.status, TurnStatus::Completed);
    let users: Vec<_> = completed
        .items
        .iter()
        .filter_map(|item| match item {
            Item::Known(KnownItem::UserMessage {
                message_id,
                content,
                ..
            }) => Some((message_id.as_ref(), content)),
            _ => None,
        })
        .collect();
    assert_eq!(users.len(), 2);
    assert_eq!(users[1], (Some(&b.message_id), &b.content));
    let late = first.call("session/submit", steer(a)).await.unwrap_err();
    assert_eq!(late["data"]["kind"], "cannot_steer");
    let view = snapshot(
        first
            .ok("session/snapshot", json!({"thread_id":opened.thread_id}))
            .await,
    );
    assert!(view.events.iter().any(|event| matches!(&event.event,
        EventKind::QueueUpdated { paused:true, follow_up, .. }
        if follow_up.as_slice() == std::slice::from_ref(a))));
    fixture.server.verify().unwrap();
    daemon.kill().await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn a_refused_native_batch_retries_by_id_and_reconciles_a_lost_reply_across_clients() {
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let fixture = Fixture::new().await;
    let provider = MockServer::start().await;
    let args = json!({"questions":[{"id":"gate","header":"Gate","question":"Continue?"}]});
    let ask = json!({"choices":[{"index":0,"delta":{"tool_calls":[{
        "index":0,"id":"call_gate","type":"function","function":{
            "name":"request_user_input","arguments":args.to_string()
        }}]},"finish_reason":"tool_calls"}]});
    let done = json!({"choices":[{"index":0,"delta":{"content":"done"},"finish_reason":"stop"}]});
    for (response, count) in [(ask, 1), (done, 2)] {
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                format!("data: {response}\n\ndata: [DONE]\n\n"),
                "text/event-stream",
            ))
            .up_to_n_times(count)
            .mount(&provider)
            .await;
    }
    std::fs::write(
        fixture.home.join("providers.toml"),
        format!(
            r#"[fixture]
wire = "openai-completions"
base_url = "{}"
api_key_env = "TC_E2E_FAKE_KEY"
models = [
  {{ id = "model", context_window = 200000, max_output = 4096, images = true }},
  {{ id = "other", context_window = 200000, max_output = 4096, images = true }}
]
"#,
            provider.uri()
        ),
    )
    .unwrap();
    let hook = "perl -e 'alarm shift; exec @ARGV' 5 /bin/sh -c 'if test -f refuse; then echo refused >&2; exit 2; fi'";
    std::fs::write(
        fixture.home.join("hooks.json"),
        json!({"hooks":{"UserPromptSubmit":[
            {"hooks":[{"type":"command","command":hook}]}
        ]}})
        .to_string(),
    )
    .unwrap();
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let socket = dir.path().join("batch.sock");
    let mut daemon = fixture.spawn_daemon(&socket, None);
    wait_for_socket(&socket).await;
    let mut client = fixture.connect_client(&socket);
    let opened = snapshot(client.ok("session/open", json!({"cwd":fixture.cwd})).await);
    let submit = |op: Value| json!({"thread_id":opened.thread_id, "op":op});
    let pause = |paused| submit(json!({"kind":"set_queue_paused","paused":paused}));
    let model = |id: &str| {
        submit(json!({"kind":"set_model","provider":"fixture","model":format!("fixture/{id}")}))
    };
    let input = |text: &str| {
        submit(json!({"kind":"user_input","delivery":"follow_up",
        "content":[{"kind":"text","text":text}]}))
    };
    let completed = |e: &EventKind| matches!(e, EventKind::TurnCompleted { .. });
    client.ok("session/submit", input("start")).await;
    let gate = client
        .until(|e| matches!(e, EventKind::ApprovalRequested { .. }))
        .await;
    let EventKind::ApprovalRequested { turn_id, .. } = &gate.last().unwrap().event.event else {
        unreachable!()
    };
    client.ok("session/submit", pause(true)).await;
    client.ok("session/submit", input("A")).await;
    let pasted = "<pasted-text label=\"one\">\nfirst\n</pasted-text>";
    let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg==";
    client.ok("session/submit", submit(json!({"kind":"user_input","delivery":"follow_up","client_id":"client-B",
        "content":[{"kind":"text","text":format!("{pasted}\n\nB")},{"kind":"image","mime_type":"image/png","data":png}]}))).await;
    client.ok("session/submit", model("other")).await;
    client.ok("session/submit", input("C")).await;
    let events = client.until(|e| matches!(e, EventKind::QueueUpdated { paused:true, follow_up, .. } if follow_up.len() == 3)).await;
    let EventKind::QueueUpdated { follow_up, .. } = &events.last().unwrap().event.event else {
        unreachable!()
    };
    let [a, b, c] = follow_up.as_slice() else {
        unreachable!()
    };
    assert_eq!(a.target, b.target);
    assert_eq!(c.target.model, "other");
    client.ok("session/submit", model("model")).await;
    client
        .ok(
            "session/submit",
            submit(json!({"kind":"edit_queued","message_id":b.message_id,"text":"edited"})),
        )
        .await;
    client
        .ok(
            "session/submit",
            submit(json!({"kind":"interrupt","turn_id":turn_id})),
        )
        .await;
    client.until(completed).await;
    let mut expected = json!(follow_up);
    expected[1]["content"][0]["text"] = json!(format!("{pasted}\n\nedited"));
    let queue = |view: &Snapshot| {
        view.events
            .iter()
            .find_map(|e| match &e.event {
                EventKind::QueueUpdated {
                    paused: true,
                    follow_up,
                    ..
                } => Some(json!(follow_up)),
                _ => None,
            })
            .unwrap()
    };
    let mut sender = fixture.connect_client(&socket);
    let reopen = json!({"path":opened.path});
    assert_eq!(
        queue(&snapshot(sender.ok("session/open", reopen.clone()).await)),
        expected
    );
    std::fs::write(fixture.cwd.join("refuse"), "").unwrap();
    let send = submit(json!({"kind":"send_all_queued","message_id":a.message_id}));
    sender.ok("session/submit", send.clone()).await;
    let refused = client.until(completed).await;
    for event in &refused {
        if let EventKind::QueueUpdated { follow_up, .. } = &event.event.event {
            assert_eq!(
                follow_up.iter().map(|q| &q.message_id).collect::<Vec<_>>(),
                [&a.message_id, &b.message_id, &c.message_id],
                "a batch awaiting input checks cannot disappear before it is accepted"
            );
        }
    }
    assert!(refused.iter().any(
        |e| matches!(&e.event.event, EventKind::Error {message} if message.contains("refused"))
    ));
    expected[0]["failure"] = json!("refused");
    expected[1]["failure"] = json!("refused");
    assert_eq!(
        queue(&snapshot(
            client
                .ok("session/snapshot", json!({"thread_id":opened.thread_id}))
                .await
        )),
        expected,
        "the rejected batch must be retryable with its original IDs"
    );
    #[expect(
        clippy::disallowed_methods,
        reason = "test renames marker file to toggle fake runtime behavior"
    )]
    std::fs::rename(fixture.cwd.join("refuse"), fixture.cwd.join("allowed")).unwrap();
    sender.send("session/submit", send.clone()).await;
    client.until(completed).await;
    drop(sender);
    let mut reconnected = fixture.connect_client(&socket);
    let reconciled = snapshot(reconnected.ok("session/open", reopen).await);
    assert_eq!(queue(&reconciled), json!([c]));
    let EventKind::ThreadStarted { thread, .. } = &reconciled.events[0].event else {
        unreachable!()
    };
    let users: Vec<_> = thread
        .turns
        .iter()
        .flat_map(|t| &t.items)
        .filter_map(|item| match item {
            Item::Known(KnownItem::UserMessage {
                message_id: Some(id),
                ..
            }) => Some(id),
            _ => None,
        })
        .collect();
    assert_eq!(&users[1..], [&a.message_id, &b.message_id]);
    assert_eq!(
        reconnected.call("session/submit", send).await.unwrap_err()["data"]["kind"],
        "message_not_found"
    );
    client.ok("session/submit", model("other")).await;
    client.ok("session/submit", pause(false)).await;
    client.until(completed).await;
    let requests = provider.received_requests().await.unwrap();
    assert_eq!(requests.len(), 3);
    let batch: Value = serde_json::from_slice(&requests[1].body).unwrap();
    assert_eq!(batch["model"], "model");
    let parts = &batch["messages"].as_array().unwrap().last().unwrap()["content"];
    assert_eq!(parts[0]["text"], "A");
    assert_eq!(parts[1]["text"], format!("{pasted}\n\nedited"));
    assert_eq!(parts[2]["type"], "image_url");
    let separate: Value = serde_json::from_slice(&requests[2].body).unwrap();
    assert_eq!(separate["model"], "other");
    assert_eq!(
        separate["messages"].as_array().unwrap().last().unwrap()["content"][0]["text"],
        "C"
    );
    daemon.kill().await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn queued_move_keeps_ids_when_the_head_leaves_and_a_second_client_reorders() {
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let fixture = Fixture::new().await;
    let provider = MockServer::start().await;
    let args = json!({"questions":[{"id":"gate","header":"Gate","question":"Continue?"}]});
    let ask = json!({"choices":[{"index":0,"delta":{"tool_calls":[{
        "index":0,"id":"call_gate","type":"function","function":{
            "name":"request_user_input","arguments":args.to_string()
        }}]},"finish_reason":"tool_calls"}]});
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            format!("data: {ask}\n\ndata: [DONE]\n\n"),
            "text/event-stream",
        ))
        .expect(2)
        .mount(&provider)
        .await;
    let providers = fixture.home.join("providers.toml");
    let config = std::fs::read_to_string(&providers).unwrap();
    std::fs::write(
        providers,
        config.replace(&fixture.server.uri(), &provider.uri()),
    )
    .unwrap();

    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let socket = dir.path().join("queue.sock");
    let mut daemon = fixture.spawn_daemon(&socket, None);
    check_queue_race(&fixture, &socket, "chui").await;
    daemon.kill().await.unwrap();
}

#[cfg(all(unix, feature = "fake-runtime"))]
#[tokio::test]
async fn external_queued_move_keeps_ids_when_the_head_leaves_and_a_second_client_reorders() {
    let fixture = Fixture::new().await;
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let socket = dir.path().join("queue.sock");
    let script = dir.path().join("runtime.json");
    let log = dir.path().join("runtime.log");
    let gate =
        json!({"steps":[{"op":"approval","tool":"bash","values":["echo SHOULD_NOT_ARRIVE"]}]});
    std::fs::write(&script, json!({"turns":[gate,gate]}).to_string()).unwrap();
    let mut daemon = fixture
        .daemon_command(&socket, None)
        .env("CHUI_FAKE_RUNTIME_SCRIPT", script)
        .env("CHUI_FAKE_RUNTIME_LOG", &log)
        .spawn()
        .unwrap();
    check_queue_race(&fixture, &socket, "fake").await;
    daemon.kill().await.unwrap();
    let calls = std::fs::read_to_string(log).unwrap();
    assert_eq!(
        calls
            .lines()
            .filter(|line| line.starts_with("start_turn ") || line.starts_with("steer "))
            .collect::<Vec<_>>(),
        [r#"start_turn "start""#, r#"start_turn "A""#]
    );
}

#[cfg(unix)]
async fn check_queue_race(fixture: &Fixture, socket: &Path, runtime: &str) {
    wait_for_socket(socket).await;
    let mut first = fixture.connect_client(socket);
    let mut second = fixture.connect_client(socket);
    let opened = snapshot(
        first
            .ok("session/open", json!({"cwd":fixture.cwd,"runtime":runtime}))
            .await,
    );
    let thread = opened.thread_id;
    second.ok("session/open", json!({"path":opened.path})).await;
    let submit = |op: Value| json!({"thread_id":thread,"op":op});
    let input = |text: &str| {
        submit(json!({"kind":"user_input","delivery":"follow_up",
        "content":[{"kind":"text","text":text}]}))
    };
    first.ok("session/submit", input("start")).await;
    let gate = |kind: &EventKind| matches!(kind, EventKind::ApprovalRequested { .. });
    let start = first.until(gate).await;
    let EventKind::ApprovalRequested {
        turn_id,
        approval_id,
        ..
    } = &start.last().unwrap().event.event
    else {
        unreachable!()
    };
    for text in ["A", "B", "C", "D"] {
        first.ok("session/submit", input(text)).await;
    }
    let queued = second
        .until(|e| {
            matches!(e, EventKind::QueueUpdated { follow_up, .. }
        if follow_up.len() == 4)
        })
        .await;
    let entries = serde_json::to_value(&queued.last().unwrap().event.event).unwrap();
    let [a, b, c, d] = [0, 1, 2, 3].map(|i| &entries["follow_up"][i]);
    assert!(
        c["message_id"].is_string(),
        "queued C needs a stable message_id: {c}"
    );
    assert_eq!(c["target"]["runtime"], runtime);
    let movement = |id: &str, message: &Value, position: &str, anchor: &Value| {
        submit(
            json!({"kind":"move_queued","operation_id":id,"message_id":message["message_id"],
            "position":position,"anchor_id":anchor["message_id"]}),
        )
    };
    let drag = movement("drag", c, "before", b);
    let release = if runtime == "chui" {
        json!({"kind":"interrupt","turn_id":turn_id})
    } else {
        json!({"kind":"approval_response","approval_id":approval_id,"decision":{"kind":"allow_once"}})
    };
    first.ok("session/submit", submit(release)).await;
    let sent = first.until(gate).await;
    assert!(
        sent.iter()
            .any(|ev| matches!(&ev.event.event, EventKind::ItemCompleted {
        item: Item::Known(KnownItem::UserMessage { .. }), ..
    } if json!(ev.event.event)["item"]["message_id"] == a["message_id"]))
    );

    first
        .ok(
            "session/submit",
            submit(json!({"kind":"set_queue_paused","paused":true})),
        )
        .await;
    second.ok("session/submit", drag.clone()).await;
    let moved = first
        .until(|e| {
            matches!(e, EventKind::QueueUpdated { follow_up, .. }
        if follow_up.len() == 3 && json!(follow_up[0]) == *c)
        })
        .await;
    assert_eq!(
        json!(moved.last().unwrap().event.event)["follow_up"],
        json!([c, b, d])
    );
    first
        .ok("session/submit", movement("key", c, "after", d))
        .await;
    second
        .until(|e| {
            matches!(e, EventKind::QueueUpdated { follow_up, .. }
        if json!(follow_up) == json!([b,d,c]))
        })
        .await;
    second.ok("session/submit", drag).await;
    for (op, kind) in [
        (movement("stale", a, "after", b), "message_not_found"),
        (movement("lost", c, "before", a), "anchor_not_found"),
        (movement("drag", d, "before", b), "operation_conflict"),
    ] {
        let err = first.call("session/submit", op).await.unwrap_err();
        assert_eq!(err["code"], -32012);
        assert_eq!(err["data"]["kind"], kind);
    }
    disconnect_bridge(second).await;
    let mut reopened = fixture.connect_client(socket);
    for view in [
        first
            .ok("session/snapshot", json!({"thread_id":thread}))
            .await,
        reopened
            .ok("session/open", json!({"path":opened.path}))
            .await,
    ] {
        let queue = view["events"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| &e["event"])
            .find(|e| e["kind"] == "queue_updated")
            .unwrap();
        assert_eq!(queue["follow_up"], json!([b, d, c]));
        assert_eq!(queue["paused"], true);
    }
    disconnect_bridge(first).await;
    disconnect_bridge(reopened).await;
}

#[tokio::test]
async fn workspace_services_through_app_server() {
    let fixture = Fixture::new().await;
    let mut client = fixture.client().await;
    let init = client
        .ok("initialize", json!({"protocol_version": 1}))
        .await;
    assert_eq!(init["capabilities"], json!(["workspace"]));
    let root = fixture.cwd.display().to_string();
    let tree = client.ok("fs/tree", json!({"root": root})).await;
    assert_eq!(
        tree["entries"],
        json!([{"path": "hello.txt", "dir": false, "ignored": false}])
    );
    let file = json!({"root": root, "path": "hello.txt"});
    assert_eq!(client.ok("fs/read", file.clone()).await["text"], "before\n");
    let stale = json!({"root": root, "path": "hello.txt", "text": "x", "expected": "0"});
    assert!(client.call("fs/write", stale).await.is_err());
    assert!(
        client
            .call("fs/read", json!({"root": "relative", "path": "a"}))
            .await
            .is_err()
    );
    assert_eq!(
        client.ok("git/status", json!({"root": root})).await,
        Value::Null
    );

    client.ok("fs/watch", json!({"root": root})).await;
    let new = json!({"root": root, "path": "new.txt", "text": "x", "expected": ""});
    client.ok("fs/write", new).await;
    client
        .notice(|method, params| {
            method == "fs/changed"
                && params["paths"]
                    .as_array()
                    .unwrap()
                    .contains(&json!("new.txt"))
        })
        .await;

    let shells = client.ok("terminal/shells", json!({})).await;
    assert!(!shells["shells"].as_array().unwrap().is_empty());
    assert!(!shells["default_shell"].as_str().unwrap().is_empty());

    let terminal = json!({"id": "t", "cwd": root, "cols": 80, "rows": 24});
    client.ok("terminal/create", terminal).await;
    let initial = client.ok("terminal/attach", json!({"id": "t"})).await;
    let launched_shell = initial["shell"].as_str().unwrap();
    assert!(!launched_shell.is_empty());
    let command = match launched_shell {
        "pwsh" | "powershell" => "Write-Output \"tiechui-$(40 + 2)\"\r\n",
        "cmd" => "set /a tc=40+2\r\necho tiechui-%tc%\r\n",
        _ if cfg!(windows) => "echo tiechui-$((40 + 2))\r\n",
        _ => "echo tiechui-$((40 + 2))\n",
    };
    let echo = json!({"id": "t", "data": command});
    client.ok("terminal/write", echo).await;
    let mut output = String::new();
    #[cfg(windows)]
    let mut cursor_reported = false;
    while !output.contains("tiechui-42") {
        let notice = client.notice(|method, _| method == "terminal/output").await;
        output.push_str(notice["data"].as_str().unwrap());
        #[cfg(windows)]
        if !cursor_reported && output.contains("\x1b[6n") {
            client
                .ok("terminal/write", json!({"id": "t", "data": "\x1b[1;1R"}))
                .await;
            cursor_reported = true;
        }
    }
    let attached = client.ok("terminal/attach", json!({"id": "t"})).await;
    assert!(attached["buffer"].as_str().unwrap().contains("tiechui-42"));
    client.ok("terminal/kill", json!({"id": "t"})).await;
    assert!(
        client
            .call("terminal/attach", json!({"id": "t"}))
            .await
            .is_err()
    );
}

#[tokio::test]
async fn git_unstage_and_discard_keep_stdout_valid_json_rpc() {
    let fixture = Fixture::new().await;
    let git = |args: &[&str]| {
        let output = std::process::Command::new("git")
            .current_dir(&fixture.cwd)
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    };
    git(&["init", "-q"]);
    git(&["config", "core.autocrlf", "false"]);
    let mut client = fixture.client().await;
    let root = fixture.cwd.display().to_string();
    let op = |kind| json!({"root":root, "op":{"kind":kind,"paths":["hello.txt"]}});
    // An unborn repository uses `rm --cached` and has no HEAD output either.
    client.ok("git/run", op("stage")).await;
    client.ok("git/run", op("unstage")).await;
    client.ok("git/run", op("stage")).await;
    git(&[
        "-c",
        "user.name=Fixture",
        "-c",
        "user.email=fixture@example.test",
        "commit",
        "-qm",
        "initial",
    ]);
    std::fs::write(fixture.cwd.join("hello.txt"), "after\n").unwrap();
    client.ok("git/run", op("stage")).await;
    client.ok("git/run", op("unstage")).await;
    client.ok("git/run", op("discard")).await;
    // Client::read rejects any non-JSON line, including a leaked commit hash.
    assert_eq!(
        client
            .ok("fs/read", json!({"root":root,"path":"hello.txt"}))
            .await["text"],
        "before\n"
    );
}

#[tokio::test]
async fn turn_undo_and_rewind_through_app_server() {
    let fixture = Fixture::new().await;
    let mut client = fixture.client().await;
    let cwd = fixture.cwd.display().to_string();
    let hello = fixture.cwd.join("hello.txt");
    let opened = snapshot(
        client
            .ok("session/open", json!({"cwd": cwd, "mode": "yolo"}))
            .await,
    );
    let thread = json!(opened.thread_id);
    client
        .ok(
            "session/submit",
            json!({"thread_id": thread, "op": {"kind": "user_input", "delivery": "follow_up",
                "content": [{"kind": "text", "text": "Change hello.txt to after"}]}}),
        )
        .await;
    let finished = client
        .until(|e| matches!(e, EventKind::TurnCompleted { .. }))
        .await;
    let EventKind::TurnCompleted { turn } = &finished.last().unwrap().event.event else {
        unreachable!()
    };
    let message = turn
        .items
        .iter()
        .find_map(|item| match item {
            Item::Known(KnownItem::UserMessage { id, .. }) => Some(id.0.clone()),
            _ => None,
        })
        .unwrap();
    let params = json!({"thread_id": thread, "item_id": message});
    let changes = |reverted: bool| {
        json!({"changes": [{"path": "hello.txt", "before": "before\n", "after": "after\n"}],
            "reverted": reverted})
    };
    assert_eq!(
        client.ok("turn/changes", params.clone()).await,
        changes(false)
    );
    assert_eq!(
        client.ok("turn/check", params.clone()).await,
        json!({"safe": ["hello.txt"], "unsafe": [], "ignored": []})
    );

    // Undo and redo, then refuse both while the file differs from what the turn left.
    assert_eq!(client.ok("turn/undo", params.clone()).await, changes(true));
    assert_eq!(std::fs::read_to_string(&hello).unwrap(), "before\n");
    assert_eq!(client.ok("turn/undo", params.clone()).await, changes(false));
    assert_eq!(std::fs::read_to_string(&hello).unwrap(), "after\n");
    std::fs::write(&hello, "edited\n").unwrap();
    assert_eq!(
        client.ok("turn/check", params.clone()).await["unsafe"],
        json!(["hello.txt"])
    );
    assert!(client.call("turn/undo", params.clone()).await.is_err());
    assert_eq!(
        client.ok("turn/rewind", params.clone()).await,
        json!({"conflicts": ["hello.txt"]})
    );
    assert_eq!(std::fs::read_to_string(&hello).unwrap(), "edited\n");

    std::fs::write(&hello, "after\n").unwrap();
    assert_eq!(
        client.ok("turn/rewind", params.clone()).await,
        json!({"conflicts": []})
    );
    assert_eq!(std::fs::read_to_string(&hello).unwrap(), "before\n");

    // Its file versions follow the session into the trash.
    let trashed = client
        .ok("session/trash", json!({"path": opened.path}))
        .await;
    let trashed = Path::new(trashed["path"].as_str().unwrap()).with_extension("rewind");
    assert!(trashed.join("manifest.json").exists());
    fixture.server.verify().unwrap();
}

#[tokio::test]
async fn user_settings_round_trip_and_inactive_sessions_are_archived() {
    let fixture = Fixture::new().await;
    let mut client = fixture.client().await;
    let cwd = fixture.cwd.display().to_string();
    // Two sessions whose only message is from 1970 and from now.
    let cancel = CancellationToken::new();
    let session = |timestamp: u64| {
        let path = tiechui_session::SessionStore::create(&fixture.home, &fixture.cwd, &cancel)
            .unwrap()
            .path()
            .to_owned();
        let mut text = std::fs::read_to_string(&path).unwrap();
        text.push_str(&format!(
            "{}\n",
            json!({"id": format!("m{timestamp}"), "parent_id": null, "timestamp": timestamp,
                "kind": "message", "model": null,
                "message": {"role": "user", "content": [{"kind": "text", "text": "hi"}]}})
        ));
        std::fs::write(&path, text).unwrap();
        path.display().to_string()
    };
    let old = session(1000);
    session(tiechui_session::now_ms());

    let get = json!({"model": "fixture/model", "thinking": null, "proxy": null, "no_proxy": null,
        "ca_cert": null, "auto_continue_after_sec": null, "claude_idle_compaction": false,
        "archive_after_days": null, "bots_enabled": true});
    assert_eq!(client.ok("config/get", json!({})).await, get);
    for (key, value) in [
        ("network.proxy", json!("http://127.0.0.1:9")),
        ("network.no_proxy", json!("localhost")),
        ("ask.auto_continue_after_sec", json!(300)),
    ] {
        client
            .ok("config/update", json!({"key": key, "value": value}))
            .await;
    }
    let mut expected = get.clone();
    expected["proxy"] = json!("http://127.0.0.1:9");
    expected["no_proxy"] = json!("localhost");
    expected["auto_continue_after_sec"] = json!(300);
    assert_eq!(client.ok("config/get", json!({})).await, expected);

    // Rejected values leave the file as it was.
    let text = std::fs::read_to_string(fixture.home.join("config.toml")).unwrap();
    for (key, value) in [
        ("network.proxy", json!("not a url")),
        ("network.ca_cert", json!("/missing/ca.pem")),
        ("ask.auto_continue_after_sec", json!(0)),
        ("sessions.archive_after_days", json!("soon")),
    ] {
        assert!(
            client
                .call("config/update", json!({"key": key, "value": value}))
                .await
                .is_err(),
            "{key}"
        );
    }
    assert_eq!(
        std::fs::read_to_string(fixture.home.join("config.toml")).unwrap(),
        text
    );
    client
        .ok(
            "config/update",
            json!({"key": "network.proxy", "value": null}),
        )
        .await;
    assert_eq!(
        client.ok("config/get", json!({})).await["proxy"],
        json!(null)
    );

    // Setting the period archives the inactive session at once.
    client
        .ok(
            "config/update",
            json!({"key": "sessions.archive_after_days", "value": 30}),
        )
        .await;
    let archived = client
        .notice(|method, _| method == "session/archived")
        .await;
    assert_eq!(archived, json!({"path": old, "archived": true}));
    let listed: Vec<SessionSummary> = serde_json::from_value(
        client
            .ok("session/list", json!({"cwd": cwd, "archived": true}))
            .await,
    )
    .unwrap();
    let archived: Vec<_> = listed
        .into_iter()
        .filter(|s| s.archived_at.is_some())
        .map(|s| s.path)
        .collect();
    assert_eq!(archived, [old]);
}

#[tokio::test]
async fn runtime_settings_reload_open_sessions_but_defaults_do_not() {
    let fixture = Fixture::new().await;
    let mut client = fixture.client().await;
    let opened = snapshot(client.ok("session/open", json!({"cwd":fixture.cwd})).await);
    let thread = json!({"thread_id":opened.thread_id});
    let mut epoch = opened.events[0].epoch.0;
    client.events.clear();
    for (key, value) in [
        ("network.proxy", json!("http://127.0.0.1:9")),
        ("network.no_proxy", json!("localhost")),
        ("ask.auto_continue_after_sec", json!(1)),
        ("network.proxy", Value::Null),
        ("network.no_proxy", Value::Null),
        ("ask.auto_continue_after_sec", Value::Null),
        ("network.ca_cert", Value::Null),
    ] {
        client
            .ok("config/update", json!({"key":key,"value":value}))
            .await;
        let replay = client
            .until(|event| matches!(event, EventKind::ThreadStarted { .. }))
            .await;
        epoch += 1;
        assert_eq!(replay.last().unwrap().event.epoch.0, epoch, "{key}");
        let current = snapshot(client.ok("session/snapshot", thread.clone()).await);
        assert_eq!(current.events[0].epoch.0, epoch);
    }
    for (key, value) in [
        ("model", json!("fixture/model")),
        ("thinking", json!("off")),
    ] {
        client
            .ok("config/update", json!({"key":key,"value":value}))
            .await;
    }
    assert!(
        client
            .call(
                "config/update",
                json!({"key":"ask.auto_continue_after_sec","value":0})
            )
            .await
            .is_err()
    );
    let current = snapshot(client.ok("session/snapshot", thread).await);
    assert_eq!(current.events[0].epoch.0, epoch);
}

#[tokio::test]
async fn runtime_settings_wait_for_an_active_approval_before_reloading() {
    let fixture = Fixture::new().await;
    let mut client = fixture.client().await;
    let opened = snapshot(
        client
            .ok("session/open", json!({"cwd":fixture.cwd,"mode":"rules"}))
            .await,
    );
    let thread = opened.thread_id;
    client
        .ok(
            "session/submit",
            json!({"thread_id":thread,"op":{"kind":"user_input","delivery":"steer",
        "content":[{"kind":"text","text":"Change hello.txt to after"}]}}),
        )
        .await;
    let events = client
        .until(|event| matches!(event, EventKind::ApprovalRequested { .. }))
        .await;
    let EventKind::ApprovalRequested { approval_id, .. } = &events.last().unwrap().event.event
    else {
        unreachable!()
    };
    client
        .ok(
            "config/update",
            json!({"key":"network.no_proxy","value":"localhost"}),
        )
        .await;
    client
        .ok(
            "config/update",
            json!({"key":"ask.auto_continue_after_sec","value":1}),
        )
        .await;
    let waiting = snapshot(
        client
            .ok("session/snapshot", json!({"thread_id":thread}))
            .await,
    );
    assert_eq!(waiting.events[0].epoch.0, 0);
    assert!(
        waiting
            .events
            .iter()
            .any(|event| matches!(event.event, EventKind::ApprovalRequested { .. }))
    );
    client
        .ok(
            "session/submit",
            json!({"thread_id":thread,"op":{"kind":"approval_response",
        "approval_id":approval_id,"decision":{"kind":"allow_once"}}}),
        )
        .await;
    client
        .until(|event| matches!(event, EventKind::ThreadStarted { .. }))
        .await;
    let reloaded = snapshot(
        client
            .ok("session/snapshot", json!({"thread_id":thread}))
            .await,
    );
    assert_eq!(reloaded.events[0].epoch.0, 1);
    assert_eq!(
        std::fs::read_to_string(fixture.cwd.join("hello.txt")).unwrap(),
        "after\n"
    );
    fixture.server.verify().unwrap();
}

#[tokio::test]
async fn changed_ask_timeout_is_used_by_an_already_open_session() {
    use wiremock::matchers::{body_string_contains, method};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let fixture = Fixture::new().await;
    let provider = MockServer::start().await;
    let args = json!({"questions":[{"id":"choice","header":"Choice","question":"Which option?"}]});
    let ask = format!(
        "data: {}\n\ndata: [DONE]\n\n",
        json!({"choices":[{"index":0,
        "delta":{"tool_calls":[{"index":0,"id":"call_ask","type":"function","function":{
            "name":"request_user_input","arguments":args.to_string()}}]},"finish_reason":"tool_calls"}]})
    );
    let answer = format!(
        "data: {}\n\ndata: [DONE]\n\n",
        json!({"choices":[{"index":0,
        "delta":{"content":"Finished"},"finish_reason":"stop"}]})
    );
    Mock::given(method("POST"))
        .and(body_string_contains(
            "The user did not answer within 1 seconds.",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_raw(answer, "text/event-stream"))
        .with_priority(1)
        .expect(1)
        .mount(&provider)
        .await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(ask, "text/event-stream"))
        .with_priority(2)
        .expect(1)
        .mount(&provider)
        .await;
    let providers = fixture.home.join("providers.toml");
    let config = std::fs::read_to_string(&providers).unwrap();
    std::fs::write(
        &providers,
        config.replace(&fixture.server.uri(), &provider.uri()),
    )
    .unwrap();
    let mut client = fixture.client().await;
    let opened = snapshot(
        client
            .ok("session/open", json!({"cwd":fixture.cwd,"mode":"yolo"}))
            .await,
    );
    client.events.clear();
    client
        .ok(
            "config/update",
            json!({"key":"ask.auto_continue_after_sec","value":1}),
        )
        .await;
    client
        .until(|event| matches!(event, EventKind::ThreadStarted { .. }))
        .await;
    client
        .ok(
            "session/submit",
            json!({"thread_id":opened.thread_id,"op":{"kind":"user_input",
        "delivery":"steer","content":[{"kind":"text","text":"Ask me a question"}]}}),
        )
        .await;
    client
        .until(|event| {
            matches!(
                event,
                EventKind::ApprovalRequested {
                    request: ApprovalRequest::Questions { .. },
                    ..
                }
            )
        })
        .await;
    let finished = client
        .until(|event| matches!(event, EventKind::TurnCompleted { .. }))
        .await;
    assert!(
        finished
            .iter()
            .any(|event| matches!(event.event.event, EventKind::ApprovalResolved { .. }))
    );
    let EventKind::TurnCompleted { turn } = &finished.last().unwrap().event.event else {
        unreachable!()
    };
    assert_eq!(turn.status, TurnStatus::Completed);
    provider.verify().await;
}

#[tokio::test]
async fn providers_and_defaults_are_edited_and_reload_open_sessions() {
    let fixture = Fixture::new().await;
    let mut client = fixture.client().await;
    let cwd = fixture.cwd.display().to_string();
    let providers = fixture.home.join("providers.toml");
    let config = fixture.home.join("config.toml");
    client.ok("session/open", json!({"cwd": cwd})).await;
    let listed = client.ok("providers/list", json!({})).await;
    assert_eq!(
        listed,
        json!([{"name": "fixture", "wire": "openai-completions", "base_url": fixture.server.uri(),
            "api_key": false, "api_key_env": "TC_E2E_FAKE_KEY", "models": [{"id": "model",
            "context_window": 200000, "max_output": 4096, "levels": ["off"], "mapping": {},
            "images": false}]}])
    );

    let second = json!({"id": "second", "context_window": 1000, "max_output": 100,
        "levels": ["off", "low", "high"], "mapping": {"high": "max-effort"}, "images": true});
    client
        .ok(
            "providers/save_model",
            json!({"provider": "fixture", "previous": null, "model": second}),
        )
        .await;
    let text = std::fs::read_to_string(&providers).unwrap();
    assert!(
        text.contains(
            "thinking_levels = { minimal = false, medium = false, high = \"max-effort\" }"
        )
    );
    assert_eq!(
        client.ok("providers/list", json!({})).await[0]["models"][1],
        second
    );
    // The open session reloads and lists the new model.
    client
        .until(|e| {
            matches!(e, EventKind::ModelsUpdated { models } if models.iter().any(|m| m.id == "second"))
        })
        .await;
    assert!(
        client
            .call(
                "providers/save_model",
                json!({"provider": "fixture", "previous": null, "model": second}),
            )
            .await
            .is_err()
    );

    client
        .ok(
            "config/update",
            json!({"key": "model", "value": "fixture/second"}),
        )
        .await;
    client
        .ok("config/update", json!({"key": "thinking", "value": "high"}))
        .await;
    for (key, value) in [
        ("model", json!("fixture/none")),
        ("tui.theme", json!("dark")),
    ] {
        assert!(
            client
                .call("config/update", json!({"key": key, "value": value}))
                .await
                .is_err()
        );
    }
    assert_eq!(
        std::fs::read_to_string(&config).unwrap(),
        "model = \"fixture/second\"\nthinking = \"high\"\n"
    );

    client
        .ok(
            "providers/save",
            json!({"name": "other", "wire": "anthropic-messages", "base_url": null, "api_key": "k"}),
        )
        .await;
    let listed = client.ok("providers/list", json!({})).await;
    assert_eq!(listed[1]["name"], "other");
    assert_eq!(listed[1]["api_key"], true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&providers).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    // The scripted server answers only the conversation, so the check reports its refusal.
    let tested = client
        .ok(
            "providers/test",
            json!({"provider": "fixture", "id": "model"}),
        )
        .await;
    assert!(tested["error"].is_string());
    client
        .ok("providers/delete", json!({"name": "other"}))
        .await;
    client
        .ok(
            "providers/delete_model",
            json!({"provider": "fixture", "id": "second"}),
        )
        .await;
    let listed = client.ok("providers/list", json!({})).await;
    assert_eq!(listed.as_array().unwrap().len(), 1);
    assert_eq!(listed[0]["models"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn mcp_servers_are_edited_started_and_signed_in_to() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};
    let fixture = Fixture::new().await;
    let mut client = fixture.client().await;
    let cwd = fixture.cwd.display().to_string();
    let oauth = MockServer::start().await;
    let base = oauth.uri();
    for (route, body) in [
        (
            "/.well-known/oauth-protected-resource/mcp",
            json!({"resource": format!("{base}/mcp"), "authorization_servers": [base]}),
        ),
        (
            "/.well-known/oauth-authorization-server",
            json!({"issuer": base, "authorization_endpoint": format!("{base}/authorize"),
                "token_endpoint": format!("{base}/token"),
                "registration_endpoint": format!("{base}/register"),
                "code_challenge_methods_supported": ["S256"]}),
        ),
    ] {
        Mock::given(method("GET"))
            .and(path(route))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(&oauth)
            .await;
    }
    for (route, body) in [
        ("/register", json!({"client_id": "fixture"})),
        (
            "/token",
            json!({"access_token": "fake", "token_type": "Bearer", "expires_in": 3600}),
        ),
    ] {
        Mock::given(method("POST"))
            .and(path(route))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(&oauth)
            .await;
    }
    let opened = snapshot(client.ok("session/open", json!({"cwd": cwd})).await);
    client.events.clear();

    let server = |name: &str, command: Value, url: Value, enabled: bool| {
        json!({"name": name, "command": command, "args": ["--flag"], "env": {}, "url": url,
            "http_headers": {}, "tool_timeout_sec": 30.0, "enabled": enabled})
    };
    let local = server("local", json!("/nonexistent/mcp-server"), json!(null), true);
    let remote = server("remote", json!(null), json!(format!("{base}/mcp")), false);
    for server in [&local, &remote] {
        client
            .ok("mcp/save", json!({"previous": null, "server": server}))
            .await;
    }
    let after = snapshot(
        client
            .ok("session/snapshot", json!({"thread_id": opened.thread_id}))
            .await,
    );
    assert_eq!(after.events[0].epoch, opened.events[0].epoch);
    assert!(
        client
            .events
            .iter()
            .all(|e| !matches!(e.event.event, EventKind::ThreadStarted { .. })),
        "mcp/save must hot-apply without restarting the open session actor"
    );
    for (previous, server) in [
        (
            json!(null),
            server("both", json!("x"), json!("http://a"), true),
        ),
        (json!(null), server("none", json!(null), json!(""), true)),
        (json!(null), server("local", json!("x"), json!(null), true)),
        (json!("missing"), server("x", json!("x"), json!(null), true)),
    ] {
        assert!(
            client
                .call("mcp/save", json!({"previous": previous, "server": server}))
                .await
                .is_err()
        );
    }
    assert_eq!(
        client.ok("mcp/list", json!({})).await,
        json!([local, remote])
    );
    let status = client.ok("mcp/status", json!({})).await;
    assert_eq!(
        (
            &status[0]["state"],
            &status[1]["state"],
            &status[1]["oauth"]
        ),
        (&json!("failed"), &json!("disabled"), &json!("logged_out"))
    );
    assert!(status[0]["error"].is_string());

    let login = client.send("mcp/login", json!({"name": "remote"})).await;
    let page = client.notice(|method, _| method == "mcp/authorize").await;
    assert_eq!(page["name"], "remote");
    let page = reqwest::Url::parse(page["url"].as_str().unwrap()).unwrap();
    let fields: std::collections::BTreeMap<_, _> = page.query_pairs().into_owned().collect();
    let mut callback = reqwest::Url::parse(&fields["redirect_uri"]).unwrap();
    callback
        .query_pairs_mut()
        .extend_pairs([("code", "fixture"), ("state", fields["state"].as_str())]);
    assert!(reqwest::get(callback).await.unwrap().status().is_success());
    client.reply(login).await.unwrap();
    assert_eq!(
        client.ok("mcp/status", json!({})).await[1]["oauth"],
        "authenticated"
    );
    client.ok("mcp/logout", json!({"name": "remote"})).await;
    assert_eq!(
        client.ok("mcp/status", json!({})).await[1]["oauth"],
        "logged_out"
    );
    assert!(
        client
            .call("mcp/login", json!({"name": "local"}))
            .await
            .is_err()
    );

    let renamed = server(
        "renamed",
        json!("/nonexistent/mcp-server"),
        json!(null),
        false,
    );
    client
        .ok("mcp/save", json!({"previous": "local", "server": renamed}))
        .await;
    client.ok("mcp/delete", json!({"name": "remote"})).await;
    assert_eq!(client.ok("mcp/list", json!({})).await, json!([renamed]));
}

#[tokio::test]
async fn skills_are_listed_and_switched_off_for_open_sessions() {
    let fixture = Fixture::new().await;
    for (dir, name) in [
        (fixture.home.join("skills/review"), "review"),
        (fixture.cwd.join(".agents/skills/deploy"), "deploy"),
    ] {
        std::fs::create_dir_all(&dir).unwrap();
        let text = format!("---\nname: {name}\ndescription: Fixture\n---\nBody\n");
        std::fs::write(dir.join("SKILL.md"), text).unwrap();
    }
    let mut client = fixture.client().await;
    let cwd = fixture.cwd.display().to_string();
    client.ok("trust", json!({"cwd": cwd, "allow": true})).await;
    client.ok("session/open", json!({"cwd": cwd})).await;
    let states = |list: &Value| -> Vec<(String, String, bool)> {
        list["skills"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| {
                let text = |key: &str| s[key].as_str().unwrap().to_owned();
                (text("name"), text("source"), s["enabled"] == true)
            })
            .collect()
    };
    let skill = |name: &str, source: &str, enabled| (name.to_owned(), source.to_owned(), enabled);
    let list = client.ok("skills/list", json!({"cwd": cwd})).await;
    assert_eq!(
        list["dir"],
        fixture.home.join("skills").display().to_string()
    );
    assert_eq!(
        states(&list),
        [
            skill("review", "user", true),
            skill("deploy", "project", true)
        ]
    );
    let user = client.ok("skills/list", json!({"cwd": null})).await;
    assert_eq!(states(&user), [skill("review", "user", true)]);

    client
        .ok("skills/enable", json!({"name": "review", "enabled": false}))
        .await;
    client
        .until(|e| {
            matches!(e, EventKind::ResourcesUpdated { resources }
                if resources.iter().any(|r| r.name == "deploy")
                    && resources.iter().all(|r| r.name != "review"))
        })
        .await;
    let config = std::fs::read_to_string(fixture.home.join("config.toml")).unwrap();
    assert!(config.contains("disabled = [\"review\"]"), "{config}");
    let list = client.ok("skills/list", json!({"cwd": cwd})).await;
    assert_eq!(
        states(&list),
        [
            skill("review", "user", false),
            skill("deploy", "project", true)
        ]
    );
    client
        .ok("skills/enable", json!({"name": "review", "enabled": true}))
        .await;
    let config = std::fs::read_to_string(fixture.home.join("config.toml")).unwrap();
    assert!(!config.contains("review"), "{config}");
}

#[tokio::test]
async fn prompts_are_saved_as_commands_that_send_their_expanded_text() {
    let fixture = Fixture::new().await;
    let mut client = fixture.client().await;
    let cwd = fixture.cwd.display().to_string();
    let opened = snapshot(client.ok("session/open", json!({"cwd": cwd})).await);
    let names = |list: &Value| -> Vec<(String, String)> {
        list["prompts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| {
                (
                    p["name"].as_str().unwrap().into(),
                    p["source"].as_str().unwrap().into(),
                )
            })
            .collect()
    };
    let save = |scope: &str, name: &str, previous: Value| {
        json!({"cwd": cwd, "scope": scope, "name": name, "description": "Edit a file",
            "argument_hint": "<change>", "body": "Change $ARGUMENTS", "previous": previous})
    };
    client
        .ok("prompts/save", save("user", "edit", Value::Null))
        .await;
    let error = client
        .call("prompts/save", save("user", "edit", Value::Null))
        .await
        .unwrap_err();
    assert_eq!(error["message"], "/edit already exists");
    client
        .until(|e| {
            matches!(e, EventKind::CommandsUpdated { commands }
                if commands.iter().any(|c| c.name == "edit" && c.argument_hint.as_deref() == Some("<change>")))
        })
        .await;
    let list = client.ok("prompts/list", json!({"cwd": cwd})).await;
    assert_eq!(
        list["dir"],
        fixture.home.join("prompts").display().to_string()
    );
    assert_eq!(names(&list), [("edit".into(), "user".into())]);
    let user = list["prompts"][0]["path"].clone();
    let file = std::fs::read_to_string(user.as_str().unwrap()).unwrap();
    assert!(
        file.starts_with("---\ndescription: \"Edit a file\"\n"),
        "{file}"
    );

    client
        .ok(
            "session/submit",
            json!({"thread_id": opened.thread_id, "op": {"kind": "run_command",
                "name": "edit", "arguments": "hello.txt to after"}}),
        )
        .await;
    client
        .until(|e| matches!(e, EventKind::ApprovalRequested { .. }))
        .await;

    // Untrusted project prompts are reported, not listed.
    client
        .ok("prompts/save", save("project", "change", user.clone()))
        .await;
    assert!(!Path::new(user.as_str().unwrap()).exists());
    let list = client.ok("prompts/list", json!({"cwd": cwd})).await;
    assert_eq!(names(&list), []);
    assert!(
        list["warnings"][0]
            .as_str()
            .unwrap()
            .ends_with("skipping untrusted project prompts")
    );
    client.ok("trust", json!({"cwd": cwd, "allow": true})).await;
    let list = client.ok("prompts/list", json!({"cwd": cwd})).await;
    assert_eq!(names(&list), [("change".into(), "project".into())]);
    let path = list["prompts"][0]["path"].clone();
    let outside = fixture.cwd.join("hello.txt").display().to_string();
    assert!(
        client
            .call("prompts/delete", json!({"cwd": cwd, "path": outside}))
            .await
            .is_err()
    );
    client
        .ok("prompts/delete", json!({"cwd": cwd, "path": path}))
        .await;
    let list = client.ok("prompts/list", json!({"cwd": cwd})).await;
    assert_eq!(names(&list), []);
}

#[tokio::test]
async fn agent_definitions_are_listed_saved_moved_and_deleted() {
    let fixture = Fixture::new().await;
    let mut client = fixture.client().await;
    let cwd = fixture.cwd.display().to_string();
    let entries = |list: &Value| -> Vec<(String, String)> {
        list["agents"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| {
                (
                    a["name"].as_str().unwrap().into(),
                    a["source"].as_str().unwrap().into(),
                )
            })
            .collect()
    };
    let list = client.ok("agents/list", json!({"cwd": cwd})).await;
    assert_eq!(
        list["dir"],
        fixture.home.join("agents").display().to_string()
    );
    assert_eq!(entries(&list), []);

    let user = fixture.home.join("agents").join("custom.md");
    std::fs::create_dir_all(user.parent().unwrap()).unwrap();
    std::fs::write(
        &user,
        "---\nname: custom\ndescription: old\npermission:\n  mode: rules\n# keep comment\n---\nOld",
    )
    .unwrap();
    std::fs::write(
        fixture.home.join("agents").join("broken.md"),
        "---\nname: broken\ndescription: bad\nthinking: bogus\n---\nBroken",
    )
    .unwrap();
    let save = |scope: &str, thinking: Value, previous: Value| {
        json!({"cwd": cwd, "scope": scope, "name": "custom", "description": "Checks: things",
            "tools": ["read", "grep"], "model": "fixture/model", "thinking": thinking,
            "prompt": "Check it", "previous": previous})
    };
    for bad in [json!("bogus"), json!(""), json!("HIGH")] {
        let error = client
            .call("agents/save", save("user", bad.clone(), json!(user)))
            .await
            .unwrap_err();
        assert!(
            error["message"]
                .as_str()
                .unwrap()
                .contains("Invalid thinking level"),
            "{bad}: {error}"
        );
    }
    assert!(
        std::fs::read_to_string(&user)
            .unwrap()
            .contains("description: old")
    );

    client
        .ok("agents/save", save("user", json!("medium"), json!(user)))
        .await;
    let text = std::fs::read_to_string(&user).unwrap();
    assert!(
        text.contains(
            "tools: [\"read\",\"grep\"]\nmodel: \"fixture/model\"\nthinking: \"medium\"\npermission:\n  mode: rules\n# keep comment\n"
        ),
        "{text}"
    );
    let list = client.ok("agents/list", json!({"cwd": null})).await;
    assert!(
        list["agents"]
            .as_array()
            .unwrap()
            .iter()
            .all(|a| a["name"] != "broken")
    );
    let custom = list["agents"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["name"] == "custom")
        .unwrap()
        .clone();
    assert_eq!(
        custom,
        json!({"name": "custom", "description": "Checks: things", "tools": ["read", "grep"],
            "model": "fixture/model", "thinking": "medium", "prompt": "Check it",
            "path": user, "source": "user"})
    );
    client
        .ok("agents/save", save("user", json!("inherit"), json!(user)))
        .await;
    let list = client.ok("agents/list", json!({"cwd": null})).await;
    let custom = list["agents"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["name"] == "custom")
        .unwrap();
    assert_eq!(custom["thinking"], json!("inherit"));
    let error = client
        .call("agents/save", save("user", Value::Null, Value::Null))
        .await
        .unwrap_err();
    assert_eq!(error["message"], "custom already exists");

    client
        .ok("agents/save", save("project", Value::Null, json!(user)))
        .await;
    assert!(!user.exists());
    let project = fixture
        .cwd
        .canonicalize()
        .unwrap()
        .join(".agents/agents/custom.md");
    let moved = std::fs::read_to_string(&project).unwrap();
    assert!(!moved.contains("thinking:"), "{moved}");
    assert!(
        moved.contains("permission:\n  mode: rules\n# keep comment\n"),
        "{moved}"
    );
    let list = client.ok("agents/list", json!({"cwd": cwd})).await;
    let moved_entry = list["agents"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["name"] == "custom")
        .unwrap();
    assert_eq!(moved_entry["source"], json!("project"));
    assert_eq!(moved_entry["thinking"], Value::Null);
    let outside = fixture.cwd.join("hello.txt");
    assert!(
        client
            .call("agents/delete", json!({"cwd": cwd, "path": outside}))
            .await
            .is_err()
    );
    client
        .ok("agents/delete", json!({"cwd": cwd, "path": project}))
        .await;
    assert!(!project.exists());
}

#[tokio::test]
async fn hooks_are_saved_approved_and_deleted() {
    let fixture = Fixture::new().await;
    let mut client = fixture.client().await;
    let cwd = fixture.cwd.display().to_string();
    let list = || json!({"cwd": cwd});
    let summary = |list: &Value| -> Vec<(String, String, String)> {
        list["hooks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| {
                (
                    h["command"].as_str().unwrap().into(),
                    h["source"].as_str().unwrap().into(),
                    h["trust"].as_str().unwrap().into(),
                )
            })
            .collect()
    };
    let save = |scope: &str, command: &str, previous: Value| {
        json!({"cwd": cwd, "scope": scope, "event": "PreToolUse", "matcher": "Bash",
            "command": command, "timeout": 30, "previous": previous})
    };
    let hooks = client.ok("hooks/list", list()).await;
    assert_eq!(
        hooks["path"],
        fixture.home.join("hooks.json").display().to_string()
    );
    assert_eq!(hooks["hooks"], json!([]));

    client
        .ok("hooks/save", save("project", "true", Value::Null))
        .await;
    let hooks = client.ok("hooks/list", list()).await;
    assert_eq!(
        summary(&hooks),
        [("true".into(), "project".into(), "untrusted_project".into())]
    );
    let entry = &hooks["hooks"][0];
    assert_eq!(
        (
            &entry["event"],
            &entry["matcher"],
            &entry["timeout"],
            &entry["editable"]
        ),
        (
            &json!("PreToolUse"),
            &json!("Bash"),
            &json!(30),
            &json!(true)
        )
    );
    client.ok("trust", json!({"cwd": cwd, "allow": true})).await;
    let hooks = client.ok("hooks/list", list()).await;
    assert_eq!(hooks["hooks"][0]["trust"], "trusted");

    let file = fixture
        .cwd
        .canonicalize()
        .unwrap()
        .join(".agents/hooks.json");
    let mut document: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    document["hooks"]["Stop"] = json!([{"hooks": [{"type": "command", "command": "false"}]}]);
    std::fs::write(&file, document.to_string()).unwrap();
    let hooks = client.ok("hooks/list", list()).await;
    let stop = hooks["hooks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|h| h["command"] == "false")
        .unwrap();
    assert_eq!(stop["trust"], "unapproved");
    client
        .ok("hooks/approve", json!({"cwd": cwd, "keys": [stop["key"]]}))
        .await;
    let hooks = client.ok("hooks/list", list()).await;
    assert!(
        summary(&hooks)
            .iter()
            .all(|(_, _, trust)| trust == "trusted")
    );

    let key = hooks["hooks"][0]["key"].clone();
    client.ok("hooks/save", save("user", "echo", key)).await;
    let hooks = client.ok("hooks/list", list()).await;
    assert_eq!(
        summary(&hooks),
        [
            ("echo".into(), "user".into(), "user".into()),
            ("false".into(), "project".into(), "trusted".into())
        ]
    );
    let error = client
        .call(
            "hooks/save",
            json!({"cwd": cwd, "scope": "user", "event": "Nope",
            "matcher": null, "command": "true", "timeout": 1, "previous": null}),
        )
        .await
        .unwrap_err();
    assert_eq!(error["message"], "Nope is not a hook event");
    for hook in hooks["hooks"].as_array().unwrap() {
        client
            .ok("hooks/delete", json!({"cwd": cwd, "key": hook["key"]}))
            .await;
    }
    let hooks = client.ok("hooks/list", list()).await;
    assert_eq!(hooks["hooks"], json!([]));
}

#[test]
#[ignore]
fn e2e_tcp_listener_helper() {
    use std::io::Write;
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let mut stdout = std::io::stdout().lock();
    writeln!(stdout, "LISTEN_PORT={port}").unwrap();
    stdout.flush().unwrap();
    drop(stdout);

    for stream in listener.incoming() {
        let _ = stream;
    }
}

#[cfg(unix)]
impl Fixture {
    fn connect_client(&self, sock: &Path) -> Client {
        let mut child = support::command()
            .env("TIECHUI_HOME", &self.home)
            .env("HOME", self.root.path())
            .env("TC_E2E_FAKE_KEY", "not-a-real-key")
            .current_dir(&self.cwd)
            .args(["app-server", "--connect"])
            .arg(sock)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let lines = BufReader::new(child.stdout.take().unwrap()).lines();
        Client {
            _child: child,
            stdin,
            lines,
            next: 0,
            events: vec![],
            notices: vec![],
        }
    }

    fn spawn_daemon(&self, sock: &Path, idle_ms: Option<u64>) -> Child {
        self.daemon_command(sock, idle_ms).spawn().unwrap()
    }

    fn daemon_command(&self, sock: &Path, idle_ms: Option<u64>) -> tokio::process::Command {
        let mut cmd = support::command();
        cmd.env("TIECHUI_HOME", &self.home)
            .env("HOME", self.root.path())
            .env("TC_E2E_FAKE_KEY", "not-a-real-key")
            .current_dir(&self.cwd)
            .args(["app-server", "--socket"])
            .arg(sock)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if let Some(ms) = idle_ms {
            cmd.env("CHUI_DAEMON_IDLE_MS", ms.to_string());
        }
        cmd
    }
}

#[cfg(unix)]
async fn wait_for_socket(sock: &Path) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if tokio::net::UnixStream::connect(sock).await.is_ok() {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "daemon socket {} never became ready",
            sock.display()
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

#[cfg(unix)]
async fn disconnect_bridge(client: Client) {
    let Client {
        mut _child, stdin, ..
    } = client;
    drop(stdin);
    let status = tokio::time::timeout(Duration::from_secs(5), _child.wait())
        .await
        .expect("bridge process hung after stdin EOF")
        .unwrap();
    assert!(status.success(), "bridge exited with {status}");
}

#[cfg(unix)]
#[tokio::test]
async fn visual_read_requires_a_live_lease_on_the_calling_connection() {
    let fixture = Fixture::new().await;
    let short_dir = tempfile::tempdir_in("/tmp").unwrap();
    let sock = short_dir.path().join("app.sock");
    let mut daemon = fixture.spawn_daemon(&sock, None);
    wait_for_socket(&sock).await;
    let mut owner = fixture.connect_client(&sock);
    let mut peer = fixture.connect_client(&sock);
    let session = owner.visual_session(&fixture.cwd, true).await;
    std::fs::write(visual_dir(&session).join("report.html"), "private").unwrap();
    let other = peer.visual_session(&fixture.cwd, true).await;
    peer.visual_error(&session, "report.html", "not_found")
        .await;
    let thread = json!({"thread_id": session.thread_id});
    assert!(peer.call("session/reload", thread).await.is_err());
    peer.visual_error(&session, "report.html", "not_found")
        .await;
    let resumed = peer
        .ok(
            "session/open",
            json!({
                "path": session.path,
                "resume_token": session.resume_token,
                "since_seq": session.seq,
                "inline_visuals": false
            }),
        )
        .await;
    assert_eq!(resumed["inline_visuals"], true);
    assert_eq!(
        peer.read_visual(&session, "report.html").await.unwrap(),
        json!({"html": "private"})
    );
    peer.ok("session/close", json!({"thread_id": session.thread_id}))
        .await;
    peer.visual_error(&session, "report.html", "not_found")
        .await;
    assert_eq!(
        owner.read_visual(&session, "report.html").await.unwrap(),
        json!({"html": "private"})
    );
    disconnect_bridge(owner).await;
    let mut reconnected = fixture.connect_client(&sock);
    reconnected
        .visual_error(&other, "report.html", "not_found")
        .await;
    reconnected
        .visual_error(&session, "report.html", "not_found")
        .await;
    reconnected
        .ok("session/open", json!({"path": session.path}))
        .await;
    assert_eq!(
        reconnected
            .read_visual(&session, "report.html")
            .await
            .unwrap(),
        json!({"html": "private"})
    );
    disconnect_bridge(reconnected).await;
    disconnect_bridge(peer).await;
    daemon.kill().await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn socket_daemon_serves_concurrent_clients_ports_and_reconnects_without_dropping_work() {
    use std::os::unix::fs::MetadataExt;

    let fixture = Fixture::new().await;
    let short_dir = tempfile::Builder::new()
        .prefix("tc-")
        .tempdir_in("/tmp")
        .unwrap();
    let sock = short_dir.path().join("run/sub/app.sock");

    let missing = support::command()
        .env("TIECHUI_HOME", &fixture.home)
        .env("HOME", fixture.root.path())
        .args(["app-server", "--connect"])
        .arg(&sock)
        .stdin(Stdio::null())
        .output()
        .await
        .unwrap();
    assert!(!missing.status.success());
    let stderr = String::from_utf8_lossy(&missing.stderr);
    assert!(
        stderr.contains(&sock.display().to_string()),
        "expected socket path in stderr: {stderr}"
    );

    let mut daemon = fixture.spawn_daemon(&sock, None);
    let daemon_pid = daemon.id().unwrap();
    wait_for_socket(&sock).await;

    let parent_mode = std::fs::metadata(sock.parent().unwrap()).unwrap().mode() & 0o777;
    let sock_mode = std::fs::symlink_metadata(&sock).unwrap().mode() & 0o777;
    let sock_ino = std::fs::symlink_metadata(&sock).unwrap().ino();
    assert_eq!(parent_mode, 0o700);
    assert_eq!(sock_mode, 0o600);

    let duplicate = support::command()
        .env("TIECHUI_HOME", &fixture.home)
        .env("HOME", fixture.root.path())
        .args(["app-server", "--socket"])
        .arg(&sock)
        .stdin(Stdio::null())
        .output()
        .await
        .unwrap();
    assert!(
        duplicate.status.success(),
        "duplicate daemon failed: {:?}",
        duplicate
    );
    assert_eq!(std::fs::symlink_metadata(&sock).unwrap().ino(), sock_ino);
    assert!(daemon.try_wait().unwrap().is_none());

    let mut client_a = fixture.connect_client(&sock);
    let mut client_b = fixture.connect_client(&sock);
    let (init_a, init_b) = tokio::join!(
        client_a.ok("initialize", json!({"protocol_version": 1})),
        client_b.ok("initialize", json!({"protocol_version": 1})),
    );
    let expected_home = json!(fixture.home.display().to_string());
    assert_eq!(init_a["home"], expected_home);
    assert_eq!(init_b["home"], expected_home);

    let cwd = fixture.cwd.display().to_string();
    let other_dir = fixture.root.path().join("other-client-repo");
    std::fs::create_dir_all(&other_dir).unwrap();
    let other_cwd = other_dir.display().to_string();
    let initial_ports = client_a.ok("ports/list", json!({"roots": [cwd]})).await;
    assert_eq!(initial_ports, json!([]));
    let other_ports = client_b
        .ok("ports/list", json!({"roots": [other_cwd]}))
        .await;
    assert_eq!(other_ports, json!([]));
    let cleared_b = client_b.ok("ports/list", json!({"roots": []})).await;
    assert_eq!(cleared_b, json!([]));

    let mut listener_proc = tokio::process::Command::new(std::env::current_exe().unwrap())
        .current_dir(&fixture.cwd)
        .args(["--ignored", "--nocapture", "e2e_tcp_listener_helper"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let listener_pid = listener_proc.id().unwrap();
    let mut port_lines = BufReader::new(listener_proc.stdout.take().unwrap()).lines();
    let listener_port: u16 = loop {
        let line = port_lines
            .next_line()
            .await
            .unwrap()
            .expect("helper exited without LISTEN_PORT");
        if let Some(p) = line.trim().strip_prefix("LISTEN_PORT=") {
            break p.parse().unwrap();
        }
    };

    let matches_added = |method: &str, params: &Value| {
        method == "ports/changed"
            && params["ports"].as_array().is_some_and(|ports| {
                ports.iter().any(|p| {
                    p["root"] == cwd && p["pid"] == listener_pid && p["port"] == listener_port
                })
            })
    };
    tokio::join!(
        client_a.notice(matches_added),
        client_b.notice(matches_added),
    );

    let stop_started = std::time::Instant::now();
    client_b
        .ok(
            "ports/stop",
            json!({"root": cwd, "pid": listener_pid, "port": listener_port}),
        )
        .await;
    let _ = listener_proc.wait().await;
    let matches_removed = |method: &str, params: &Value| {
        method == "ports/changed"
            && params["ports"]
                .as_array()
                .is_some_and(|ports| ports.iter().all(|p| p["pid"] != listener_pid))
    };
    tokio::join!(
        client_a.notice(matches_removed),
        client_b.notice(matches_removed),
    );
    assert!(stop_started.elapsed() < Duration::from_secs(1));

    let opened = snapshot(
        client_a
            .ok("session/open", json!({"cwd": cwd, "mode": "rules"}))
            .await,
    );
    let thread = json!(opened.thread_id);
    client_a
        .ok(
            "session/submit",
            json!({
                "thread_id": thread,
                "op": {
                    "kind": "user_input",
                    "delivery": "follow_up",
                    "content": [{"kind": "text", "text": "Change hello.txt to after"}]
                }
            }),
        )
        .await;
    let (asked_a, asked_b) = tokio::join!(
        client_a.until(|e| matches!(e, EventKind::ApprovalRequested { .. })),
        client_b.until(|e| matches!(e, EventKind::ApprovalRequested { .. })),
    );
    let EventKind::ApprovalRequested { approval_id, .. } = &asked_a.last().unwrap().event.event
    else {
        panic!("expected approval request");
    };
    let approval_id = approval_id.clone();
    assert!(matches!(
        asked_b.last().unwrap().event.event,
        EventKind::ApprovalRequested { .. }
    ));

    client_a
        .ok(
            "terminal/create",
            json!({"id": "t-persist", "cwd": cwd, "cols": 80, "rows": 24}),
        )
        .await;
    client_a
        .ok(
            "terminal/write",
            json!({"id": "t-persist", "data": "echo before-drop; sleep 0.35; echo after-drop\n"}),
        )
        .await;
    client_b
        .notice(|m, p| {
            m == "terminal/output"
                && p["id"] == "t-persist"
                && p["data"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("before-drop")
        })
        .await;

    disconnect_bridge(client_a).await;
    disconnect_bridge(client_b).await;
    tokio::time::sleep(Duration::from_millis(550)).await;
    assert_eq!(daemon.id(), Some(daemon_pid));
    assert!(daemon.try_wait().unwrap().is_none());

    let mut client_c = fixture.connect_client(&sock);
    client_c
        .ok("initialize", json!({"protocol_version": 1}))
        .await;
    let attached = client_c
        .ok("terminal/attach", json!({"id": "t-persist"}))
        .await;
    let buf = attached["buffer"].as_str().unwrap();
    assert!(
        buf.contains("before-drop") && buf.contains("after-drop"),
        "buffer={buf:?}"
    );
    assert!(attached["seq"].as_u64().unwrap() > 0);
    assert!(attached["exit"].is_null());

    let resumed = snapshot(
        client_c
            .ok("session/open", json!({"path": opened.path}))
            .await,
    );
    assert!(matches!(
        resumed.events.last().unwrap().event,
        EventKind::ApprovalRequested { .. }
    ));
    client_c
        .ok(
            "session/submit",
            json!({
                "thread_id": thread,
                "op": {
                    "kind": "approval_response",
                    "approval_id": approval_id,
                    "decision": {"kind": "allow_once"}
                }
            }),
        )
        .await;
    let completed = client_c
        .until(|e| matches!(e, EventKind::TurnCompleted { .. }))
        .await;
    assert!(matches!(
        completed.last().unwrap().event.event,
        EventKind::TurnCompleted {
            turn: tiechui_protocol::Turn {
                status: TurnStatus::Completed,
                ..
            }
        }
    ));
    assert_eq!(
        std::fs::read_to_string(fixture.cwd.join("hello.txt")).unwrap(),
        "after\n"
    );

    client_c
        .ok("terminal/kill", json!({"id": "t-persist"}))
        .await;
    disconnect_bridge(client_c).await;
    let _ = daemon.kill().await;
}

#[cfg(unix)]
#[tokio::test]
async fn socket_daemon_replaces_stale_socket_and_auto_exits_after_full_idle() {
    let fixture = Fixture::new().await;
    let short_dir = tempfile::Builder::new()
        .prefix("tc-idle-")
        .tempdir_in("/tmp")
        .unwrap();
    let sock = short_dir.path().join("app.sock");

    {
        let _stale = std::os::unix::net::UnixListener::bind(&sock).unwrap();
    }
    assert!(std::fs::symlink_metadata(&sock).is_ok());

    let mut daemon = fixture.spawn_daemon(&sock, Some(400));
    wait_for_socket(&sock).await;

    let mut client_1 = fixture.connect_client(&sock);
    client_1
        .ok("initialize", json!({"protocol_version": 1}))
        .await;
    let cwd = fixture.cwd.display().to_string();
    client_1
        .ok(
            "terminal/create",
            json!({"id": "keepalive", "cwd": cwd, "cols": 80, "rows": 24}),
        )
        .await;
    disconnect_bridge(client_1).await;

    tokio::time::sleep(Duration::from_millis(650)).await;
    assert!(
        daemon.try_wait().unwrap().is_none(),
        "daemon exited while a PTY terminal was still alive"
    );
    assert!(std::fs::symlink_metadata(&sock).is_ok());

    let mut client_2 = fixture.connect_client(&sock);
    client_2
        .ok("initialize", json!({"protocol_version": 1}))
        .await;
    client_2
        .ok("terminal/kill", json!({"id": "keepalive"}))
        .await;
    let opened = snapshot(
        client_2
            .ok("session/open", json!({"cwd": cwd, "mode": "rules"}))
            .await,
    );
    let thread = json!(opened.thread_id);
    client_2
        .ok(
            "session/submit",
            json!({
                "thread_id": thread,
                "op": {
                    "kind": "user_input",
                    "delivery": "follow_up",
                    "content": [{"kind": "text", "text": "Change hello.txt to after"}]
                }
            }),
        )
        .await;
    let asked = client_2
        .until(|e| matches!(e, EventKind::ApprovalRequested { .. }))
        .await;
    let EventKind::ApprovalRequested { approval_id, .. } = &asked.last().unwrap().event.event
    else {
        panic!("expected approval request");
    };
    let approval_id = approval_id.clone();
    disconnect_bridge(client_2).await;

    tokio::time::sleep(Duration::from_millis(650)).await;
    assert!(
        daemon.try_wait().unwrap().is_none(),
        "daemon exited while a session turn was still active"
    );

    let mut client_3 = fixture.connect_client(&sock);
    client_3
        .ok("initialize", json!({"protocol_version": 1}))
        .await;
    client_3
        .ok(
            "session/submit",
            json!({
                "thread_id": thread,
                "op": {
                    "kind": "approval_response",
                    "approval_id": approval_id,
                    "decision": {"kind": "allow_once"}
                }
            }),
        )
        .await;
    client_3
        .until(|e| matches!(e, EventKind::TurnCompleted { .. }))
        .await;
    disconnect_bridge(client_3).await;

    let status = tokio::time::timeout(Duration::from_secs(5), daemon.wait())
        .await
        .expect("daemon did not auto-exit after full idle timeout")
        .unwrap();
    assert!(status.success(), "daemon exited with {status}");
    assert!(
        std::fs::symlink_metadata(&sock).is_err(),
        "daemon did not unlink socket on idle exit"
    );
}

#[cfg(unix)]
mod network_proxy_e2e {
    use std::collections::BTreeMap;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    use serde_json::json;
    use tiechui_config::test_support::{Socks5TestProxy, TEST_CA_PEM};
    use tiechui_protocol::{EventKind, ThreadId};
    use tiechui_providers::testing::ScriptedServer;
    use tokio_util::sync::CancellationToken;

    use super::{Client, Fixture, snapshot};

    fn write_bash_env_sse(sse_dir: &Path, name: &str, id: &str, out_path: &Path) -> PathBuf {
        let path = sse_dir.join(name);
        let args = json!({"command": format!("env > '{}'", out_path.display())}).to_string();
        let line = json!({
            "choices": [{
                "index": 0,
                "delta": {
                    "tool_calls": [{
                        "index": 0,
                        "id": id,
                        "type": "function",
                        "function": {"name": "bash", "arguments": args}
                    }]
                },
                "finish_reason": null
            }]
        });
        std::fs::write(
            &path,
            format!(
                "data: {line}\n\ndata: {{\"choices\":[{{\"index\":0,\"delta\":{{}},\"finish_reason\":\"tool_calls\"}}]}}\n\ndata: [DONE]\n\n"
            ),
        )
        .unwrap();
        path
    }

    async fn start_proxy_script_server(
        fixture: &Fixture,
        bash_before: &Path,
        bash_after: &Path,
    ) -> ScriptedServer {
        let sse_dir = fixture.root.path().join("proxy-sse");
        std::fs::create_dir_all(&sse_dir).unwrap();
        let done_sse = sse_dir.join("done.sse");
        std::fs::write(
            &done_sse,
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"},\"finish_reason\":null}]}\n\ndata: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
        )
        .unwrap();
        let bash_1 = write_bash_env_sse(&sse_dir, "bash1.sse", "call_bash_1", bash_before);
        let bash_2 = write_bash_env_sse(&sse_dir, "bash2.sse", "call_bash_2", bash_after);
        let script_path = sse_dir.join("script.json");
        std::fs::write(
            &script_path,
            json!([
                {"path": "/v1/chat/completions", "status": 200, "body_file": bash_1, "body_contains": ["dump-before"]},
                {"path": "/v1/chat/completions", "status": 200, "body_file": done_sse, "body_contains": ["call_bash_1"]},
                {"path": "/v1/chat/completions", "status": 200, "body_file": bash_2, "body_contains": ["dump-after"]},
                {"path": "/v1/chat/completions", "status": 200, "body_file": done_sse, "body_contains": ["call_bash_2"]},
            ])
            .to_string(),
        )
        .unwrap();
        let server = ScriptedServer::from_file(&script_path, CancellationToken::new())
            .await
            .unwrap();
        std::fs::write(
            fixture.home.join("providers.toml"),
            format!(
                "[fixture]\nwire = \"openai-completions\"\nbase_url = \"{}\"\napi_key_env = \"TC_E2E_FAKE_KEY\"\nmodels = [{{ id = \"model\", context_window = 200000, max_output = 4096 }}]\n",
                server.uri()
            ),
        )
        .unwrap();
        server
    }

    struct GitAndGhShims {
        bin_dir: PathBuf,
        git_env_log: PathBuf,
        gh_env_log: PathBuf,
    }

    fn install_git_and_gh_shims(root: &Path, cwd: &Path) -> GitAndGhShims {
        let bin_dir = root.join("fake-bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let real_git = String::from_utf8(
            std::process::Command::new("/bin/sh")
                .args(["-c", "command -v git"])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap()
        .trim()
        .to_owned();
        let gh_env_log = root.join("gh-env.log");
        let git_env_log = root.join("git-env.log");
        write_executable(
            &bin_dir.join("gh"),
            &format!(
                "#!/bin/sh\nenv > '{}'\nprintf '{{\"number\":7,\"state\":\"OPEN\",\"isDraft\":false,\"url\":\"https://example.invalid/pr/7\"}}\\n'\n",
                gh_env_log.display()
            ),
        );
        write_executable(
            &bin_dir.join("git"),
            &format!(
                "#!/bin/sh\nif [ \"$1\" = \"fetch\" ]; then\n  env > '{}'\nfi\nexec '{}' \"$@\"\n",
                git_env_log.display(),
                real_git
            ),
        );
        init_git_repo_with_bare_remote(&real_git, root, cwd);
        GitAndGhShims {
            bin_dir,
            git_env_log,
            gh_env_log,
        }
    }

    fn write_executable(path: &Path, contents: &str) {
        std::fs::write(path, contents).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn init_git_repo_with_bare_remote(real_git: &str, root: &Path, cwd: &Path) {
        let remote_str = root.join("remote.git").display().to_string();
        assert!(
            std::process::Command::new(real_git)
                .args(["init", "--bare", &remote_str])
                .status()
                .unwrap()
                .success()
        );
        for args in [
            &["init"][..],
            &["config", "user.email", "test@example.com"],
            &["config", "user.name", "Test"],
            &["add", "hello.txt"],
            &["commit", "-m", "init"],
            &["remote", "add", "origin", &remote_str],
        ] {
            assert!(
                std::process::Command::new(real_git)
                    .current_dir(cwd)
                    .args(args)
                    .status()
                    .unwrap()
                    .success()
            );
        }
    }

    fn parse_env_file(path: &Path) -> BTreeMap<String, String> {
        std::fs::read_to_string(path)
            .unwrap()
            .lines()
            .filter_map(|line| line.split_once('='))
            .map(|(k, v)| (k.to_owned(), v.to_owned()))
            .collect()
    }

    pub(super) struct ProxyTestHarness {
        fixture: Fixture,
        ca_path: PathBuf,
        pub(super) socks: Socks5TestProxy,
        pub(super) proxy_script_server: ScriptedServer,
        shims: GitAndGhShims,
        bash_before: PathBuf,
        bash_after: PathBuf,
        config_path: PathBuf,
        client: Client,
        cwd_str: String,
    }

    impl ProxyTestHarness {
        pub(super) async fn setup() -> Self {
            let fixture = Fixture::new().await;
            let ca_path = fixture.root.path().join("corp-ca.pem");
            std::fs::write(&ca_path, TEST_CA_PEM).unwrap();
            let socks = Socks5TestProxy::start(Some(("u", "s3cr3t")));
            let bash_before = fixture.root.path().join("bash-before.log");
            let bash_after = fixture.root.path().join("bash-after.log");
            let proxy_script_server =
                start_proxy_script_server(&fixture, &bash_before, &bash_after).await;
            let shims = install_git_and_gh_shims(fixture.root.path(), &fixture.cwd);
            let config_path = fixture.home.join("config.toml");
            std::fs::set_permissions(&config_path, std::fs::Permissions::from_mode(0o644)).unwrap();
            let host_path = std::env::var("PATH").unwrap_or_default();
            let combined_path = format!("{}:{host_path}", shims.bin_dir.display());
            let mut client = fixture
                .client_with_env(&[
                    ("PATH", &combined_path),
                    ("HTTP_PROXY", "http://dirty-inherited:9999"),
                    ("NO_PROXY", "127.0.0.1,dirty.example"),
                    ("SSL_CERT_FILE", "/dirty/inherited.pem"),
                ])
                .await;
            client
                .ok("initialize", json!({"protocol_version": 1}))
                .await;
            let cwd_str = fixture.cwd.display().to_string();
            Self {
                fixture,
                ca_path,
                socks,
                proxy_script_server,
                shims,
                bash_before,
                bash_after,
                config_path,
                client,
                cwd_str,
            }
        }

        pub(super) async fn verify_inherited_env_before_proxy(&mut self) -> ThreadId {
            self.client
                .ok("git/pr", json!({"root": self.cwd_str}))
                .await;
            let gh_before = parse_env_file(&self.shims.gh_env_log);
            assert_eq!(
                gh_before.get("HTTP_PROXY").map(String::as_str),
                Some("http://dirty-inherited:9999")
            );
            assert_eq!(
                gh_before.get("NO_PROXY").map(String::as_str),
                Some("127.0.0.1,dirty.example")
            );

            let opened = snapshot(
                self.client
                    .ok("session/open", json!({"cwd": self.cwd_str, "mode": "yolo"}))
                    .await,
            );
            let thread = opened.thread_id;
            submit_user_text(&mut self.client, &thread, "dump-before").await;
            assert_eq!(self.socks.hits(), 0);
            let bash_before = parse_env_file(&self.bash_before);
            assert_eq!(
                bash_before.get("HTTP_PROXY").map(String::as_str),
                Some("http://dirty-inherited:9999")
            );
            assert_eq!(
                bash_before.get("NO_PROXY").map(String::as_str),
                Some("127.0.0.1,dirty.example")
            );
            assert_eq!(
                bash_before.get("SSL_CERT_FILE").map(String::as_str),
                Some("/dirty/inherited.pem")
            );
            thread
        }

        pub(super) async fn verify_proxy_normalization_and_permissions(&mut self, socks_url: &str) {
            update_config_and_await_reload(&mut self.client, "network.proxy", "127.0.0.1:7890")
                .await;
            assert_eq!(
                self.client.ok("config/get", json!({})).await["proxy"],
                json!("http://127.0.0.1:7890")
            );
            let saved_normalized = std::fs::read_to_string(&self.config_path).unwrap();
            assert!(
                saved_normalized.contains("http://127.0.0.1:7890"),
                "{saved_normalized}"
            );
            assert_eq!(
                std::fs::metadata(&self.config_path)
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o644
            );

            assert!(
                self.client
                    .call(
                        "config/update",
                        json!({"key": "network.proxy", "value": "ftp://127.0.0.1:21"}),
                    )
                    .await
                    .is_err()
            );
            assert_eq!(
                std::fs::read_to_string(&self.config_path).unwrap(),
                saved_normalized
            );

            update_config_and_await_reload(&mut self.client, "network.proxy", socks_url).await;
            assert_eq!(
                std::fs::metadata(&self.config_path)
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
            let ca_str = self.ca_path.display().to_string();
            update_config_and_await_reload(&mut self.client, "network.ca_cert", &ca_str).await;
        }

        pub(super) async fn verify_proxied_turn_and_subprocess_env(
            &mut self,
            thread: &ThreadId,
            socks_url: &str,
        ) {
            submit_user_text(&mut self.client, thread, "dump-after").await;
            assert!(self.socks.hits() >= 1);
            self.client
                .ok(
                    "git/run",
                    json!({"root": self.cwd_str, "op": {"kind": "fetch"}}),
                )
                .await;
            self.client
                .ok("git/pr", json!({"root": self.cwd_str}))
                .await;

            let ca_expected = self.ca_path.display().to_string();
            for (label, path) in [
                ("bash", &self.bash_after),
                ("git", &self.shims.git_env_log),
                ("gh", &self.shims.gh_env_log),
            ] {
                assert_subprocess_proxy_and_ca_env(
                    label,
                    &parse_env_file(path),
                    socks_url,
                    &ca_expected,
                );
            }
        }

        pub(super) async fn verify_terminal_env_injection(&mut self) {
            let term_env_file = self.fixture.root.path().join("term-env.log");
            self.client
                .ok(
                    "terminal/create",
                    json!({
                        "id": "term-proxy",
                        "cwd": self.cwd_str,
                        "cols": 80,
                        "rows": 24,
                        "env": {
                            "HTTP_PROXY": "http://127.0.0.1:7890",
                            "NO_PROXY": "",
                            "TC_TERM_CUSTOM": "pty-injected"
                        }
                    }),
                )
                .await;
            self.client
                .ok(
                    "terminal/write",
                    json!({
                        "id": "term-proxy",
                        "data": format!(
                            "printf 'CUSTOM=%s|PROXY=%s|NOPROXY=<%s>\\n' \"$TC_TERM_CUSTOM\" \"$HTTP_PROXY\" \"$NO_PROXY\" > '{}' && echo TERM_ENV_DONE\n",
                            term_env_file.display()
                        )
                    }),
                )
                .await;
            await_terminal_marker(
                &mut self.client,
                "term-proxy",
                "TERM_ENV_DONE",
                &term_env_file,
            )
            .await;
            assert_eq!(
                std::fs::read_to_string(&term_env_file).unwrap().trim(),
                "CUSTOM=pty-injected|PROXY=http://127.0.0.1:7890|NOPROXY=<>"
            );
            self.client
                .ok("terminal/kill", json!({"id": "term-proxy"}))
                .await;
        }
    }

    async fn submit_user_text(client: &mut Client, thread: &ThreadId, text: &str) {
        client
            .ok(
                "session/submit",
                json!({
                    "thread_id": thread,
                    "op": {
                        "kind": "user_input",
                        "delivery": "follow_up",
                        "content": [{"kind": "text", "text": text}]
                    }
                }),
            )
            .await;
        client
            .until(|e| matches!(e, EventKind::TurnCompleted { .. }))
            .await;
    }

    async fn update_config_and_await_reload(client: &mut Client, key: &str, value: &str) {
        client
            .ok("config/update", json!({"key": key, "value": value}))
            .await;
        client
            .until(|e| matches!(e, EventKind::ThreadStarted { .. }))
            .await;
    }

    fn assert_subprocess_proxy_and_ca_env(
        label: &str,
        env_map: &BTreeMap<String, String>,
        expected_proxy: &str,
        expected_ca: &str,
    ) {
        for key in [
            "HTTP_PROXY",
            "HTTPS_PROXY",
            "ALL_PROXY",
            "http_proxy",
            "https_proxy",
            "all_proxy",
        ] {
            assert_eq!(
                env_map.get(key).map(String::as_str),
                Some(expected_proxy),
                "{label} {key}"
            );
        }
        assert_eq!(
            env_map.get("NO_PROXY").map(String::as_str),
            Some(""),
            "{label} NO_PROXY must be empty string to mask dirty host NO_PROXY"
        );
        assert_eq!(
            env_map.get("no_proxy").map(String::as_str),
            Some(""),
            "{label} no_proxy must be empty string"
        );
        for key in [
            "SSL_CERT_FILE",
            "NODE_EXTRA_CA_CERTS",
            "CURL_CA_BUNDLE",
            "REQUESTS_CA_BUNDLE",
            "GIT_SSL_CAINFO",
        ] {
            assert_eq!(
                env_map.get(key).map(String::as_str),
                Some(expected_ca),
                "{label} {key}"
            );
        }
    }

    async fn await_terminal_marker(
        client: &mut Client,
        id: &str,
        marker: &str,
        expected_file: &Path,
    ) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let attached = client.ok("terminal/attach", json!({"id": id})).await;
            let buf = attached["buffer"].as_str().unwrap_or_default();
            if buf.contains(marker) && expected_file.exists() {
                return;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "{id} did not finish; attached={attached}"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }
}

#[tokio::test]
async fn daemon_status_tracks_busy_turns_and_terminals_over_stdio() {
    use tiechui_protocol::app::{APP_PROTOCOL_VERSION, DaemonStatus};

    let fixture = Fixture::new().await;
    let mut client = fixture.client().await;
    client
        .ok("initialize", json!({"protocol_version": 1}))
        .await;

    let status_of = |value: Value| serde_json::from_value::<DaemonStatus>(value).unwrap();
    let initial = status_of(client.ok("daemon/status", json!({})).await);
    assert!(initial.pid > 0);
    assert_eq!(initial.server_version, env!("CARGO_PKG_VERSION"));
    assert_eq!(initial.protocol_version, APP_PROTOCOL_VERSION);
    assert_eq!(initial.connected_clients, 1);
    assert_eq!(initial.busy_sessions, 0);
    assert_eq!(initial.alive_terminals, 0);

    let cwd = fixture.cwd.display().to_string();
    let opened = snapshot(
        client
            .ok("session/open", json!({"cwd": cwd, "mode": "rules"}))
            .await,
    );
    assert_eq!(
        status_of(client.ok("daemon/status", json!({})).await).busy_sessions,
        0
    );

    let thread = json!(opened.thread_id);
    client
        .ok(
            "session/submit",
            json!({
                "thread_id": thread,
                "op": {
                    "kind": "user_input",
                    "delivery": "follow_up",
                    "content": [{"kind": "text", "text": "Change hello.txt to after"}]
                }
            }),
        )
        .await;
    let asked = client
        .until(|e| matches!(e, EventKind::ApprovalRequested { .. }))
        .await;
    let EventKind::ApprovalRequested { approval_id, .. } = &asked.last().unwrap().event.event
    else {
        panic!("expected approval request");
    };
    let approval_id = approval_id.clone();

    client
        .ok(
            "terminal/create",
            json!({"id": "status-term", "cwd": cwd, "cols": 80, "rows": 24}),
        )
        .await;

    let busy = status_of(client.ok("daemon/status", json!({})).await);
    assert_eq!(busy.connected_clients, 1);
    assert_eq!(busy.busy_sessions, 1);
    assert_eq!(busy.alive_terminals, 1);

    client
        .ok(
            "session/submit",
            json!({
                "thread_id": thread,
                "op": {
                    "kind": "approval_response",
                    "approval_id": approval_id,
                    "decision": {"kind": "allow_once"}
                }
            }),
        )
        .await;
    client
        .until(|e| matches!(e, EventKind::TurnCompleted { .. }))
        .await;
    let after_turn = status_of(client.ok("daemon/status", json!({})).await);
    assert_eq!(after_turn.busy_sessions, 0);
    assert_eq!(after_turn.alive_terminals, 1);

    client
        .ok(
            "terminal/write",
            json!({"id": "status-term", "data": "exit\r\n"}),
        )
        .await;
    client
        .notice(|m, p| m == "terminal/exit" && p["id"] == "status-term")
        .await;
    let after_exit = status_of(client.ok("daemon/status", json!({})).await);
    assert_eq!(after_exit.busy_sessions, 0);
    assert_eq!(after_exit.alive_terminals, 0);
}

#[cfg(unix)]
#[tokio::test]
async fn network_proxy_normalizes_secures_permissions_and_injects_bash_git_gh_and_terminal_env() {
    tokio::time::timeout(Duration::from_secs(20), async {
        let mut h = network_proxy_e2e::ProxyTestHarness::setup().await;
        let thread = h.verify_inherited_env_before_proxy().await;
        let socks_url = format!("socks5://u:s3cr3t@{}", h.socks.addr());
        h.verify_proxy_normalization_and_permissions(&socks_url)
            .await;
        h.verify_proxied_turn_and_subprocess_env(&thread, &socks_url)
            .await;
        h.verify_terminal_env_injection().await;
        h.proxy_script_server.verify().unwrap();
    })
    .await
    .expect("app_server network proxy e2e test timed out");
}

#[cfg(unix)]
#[tokio::test]
async fn socket_daemon_status_tracks_multiple_clients_busy_sessions_and_terminals() {
    use tiechui_protocol::app::{APP_PROTOCOL_VERSION, DaemonStatus};

    let fixture = Fixture::new().await;
    let short_dir = tempfile::Builder::new()
        .prefix("tc-status-")
        .tempdir_in("/tmp")
        .unwrap();
    let sock = short_dir.path().join("app.sock");
    let mut daemon = fixture.spawn_daemon(&sock, None);
    let daemon_pid = daemon.id().unwrap();
    wait_for_socket(&sock).await;

    let status_of = |value: Value| serde_json::from_value::<DaemonStatus>(value).unwrap();

    let mut client_a = fixture.connect_client(&sock);
    client_a
        .ok("initialize", json!({"protocol_version": 1}))
        .await;
    let s1 = status_of(client_a.ok("daemon/status", json!({})).await);
    assert_eq!(s1.pid, daemon_pid);
    assert_eq!(s1.server_version, env!("CARGO_PKG_VERSION"));
    assert_eq!(s1.protocol_version, APP_PROTOCOL_VERSION);
    assert_eq!(s1.connected_clients, 1);
    assert_eq!(s1.busy_sessions, 0);
    assert_eq!(s1.alive_terminals, 0);

    let mut client_b = fixture.connect_client(&sock);
    client_b
        .ok("initialize", json!({"protocol_version": 1}))
        .await;
    let s2 = status_of(client_b.ok("daemon/status", json!({})).await);
    assert_eq!(s2.pid, daemon_pid);
    assert_eq!(s2.connected_clients, 2);

    let cwd = fixture.cwd.display().to_string();
    let opened = snapshot(
        client_a
            .ok("session/open", json!({"cwd": cwd, "mode": "rules"}))
            .await,
    );
    let thread = json!(opened.thread_id);
    client_a
        .ok(
            "session/submit",
            json!({
                "thread_id": thread,
                "op": {
                    "kind": "user_input",
                    "delivery": "follow_up",
                    "content": [{"kind": "text", "text": "Change hello.txt to after"}]
                }
            }),
        )
        .await;
    let asked = client_a
        .until(|e| matches!(e, EventKind::ApprovalRequested { .. }))
        .await;
    let EventKind::ApprovalRequested { approval_id, .. } = &asked.last().unwrap().event.event
    else {
        panic!("expected approval request");
    };
    let approval_id = approval_id.clone();

    client_b
        .ok(
            "terminal/create",
            json!({"id": "sock-term", "cwd": cwd, "cols": 80, "rows": 24}),
        )
        .await;

    let busy = status_of(client_a.ok("daemon/status", json!({})).await);
    assert_eq!(busy.connected_clients, 2);
    assert_eq!(busy.busy_sessions, 1);
    assert_eq!(busy.alive_terminals, 1);

    disconnect_bridge(client_b).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let now = status_of(client_a.ok("daemon/status", json!({})).await);
        if now.connected_clients == 1 {
            assert_eq!(now.busy_sessions, 1);
            assert_eq!(now.alive_terminals, 1);
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "connected_clients did not drop to 1: {now:?}"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    client_a
        .ok(
            "session/submit",
            json!({
                "thread_id": thread,
                "op": {
                    "kind": "approval_response",
                    "approval_id": approval_id,
                    "decision": {"kind": "allow_once"}
                }
            }),
        )
        .await;
    client_a
        .until(|e| matches!(e, EventKind::TurnCompleted { .. }))
        .await;
    client_a
        .ok("terminal/kill", json!({"id": "sock-term"}))
        .await;

    let idle = status_of(client_a.ok("daemon/status", json!({})).await);
    assert_eq!(idle.connected_clients, 1);
    assert_eq!(idle.busy_sessions, 0);
    assert_eq!(idle.alive_terminals, 0);

    disconnect_bridge(client_a).await;
    let _ = daemon.kill().await;
}

#[tokio::test]
async fn native_permission_mode_persists_across_reopen_and_legacy_falls_back_to_config() {
    let fixture = Fixture::new().await;
    let mode_of = |snap: &Snapshot| -> Option<String> {
        snap.events
            .iter()
            .rev()
            .find_map(|event| match &event.event {
                EventKind::Extension { name, data }
                    if name == tiechui_protocol::PERMISSION_MODE_EVENT =>
                {
                    data.as_str().map(str::to_owned)
                }
                _ => None,
            })
    };

    let (switched_path, explicit_path) = {
        let mut client = fixture.client().await;
        let opened = snapshot(
            client
                .ok("session/open", json!({"cwd": fixture.cwd, "mode": "rules"}))
                .await,
        );
        assert_eq!(mode_of(&opened).as_deref(), Some("rules"));
        client
            .ok(
                "session/submit",
                json!({
                    "thread_id": opened.thread_id,
                    "op": {"kind": "run_command", "name": "permissions", "arguments": "auto"}
                }),
            )
            .await;
        client
            .until(|kind| {
                matches!(kind, EventKind::Extension { name, data }
                    if name == tiechui_protocol::PERMISSION_MODE_EVENT && *data == "auto")
            })
            .await;
        let snap = snapshot(
            client
                .ok("session/snapshot", json!({"thread_id": opened.thread_id}))
                .await,
        );
        assert_eq!(mode_of(&snap).as_deref(), Some("auto"));

        let explicit = snapshot(
            client
                .ok("session/open", json!({"cwd": fixture.cwd, "mode": "yolo"}))
                .await,
        );
        assert_eq!(mode_of(&explicit).as_deref(), Some("yolo"));
        client
            .ok("session/close", json!({"thread_id": opened.thread_id}))
            .await;
        client
            .ok("session/close", json!({"thread_id": explicit.thread_id}))
            .await;
        (opened.path, explicit.path)
    };

    let mut client = fixture.client().await;
    let reopened_switched = snapshot(
        client
            .ok("session/open", json!({"path": switched_path}))
            .await,
    );
    assert_eq!(mode_of(&reopened_switched).as_deref(), Some("auto"));

    let reopened_explicit = snapshot(
        client
            .ok("session/open", json!({"path": explicit_path}))
            .await,
    );
    assert_eq!(mode_of(&reopened_explicit).as_deref(), Some("yolo"));
    client
        .ok(
            "session/close",
            json!({"thread_id": reopened_switched.thread_id}),
        )
        .await;
    client
        .ok(
            "session/close",
            json!({"thread_id": reopened_explicit.thread_id}),
        )
        .await;

    let legacy_path = {
        let cancel = CancellationToken::new();
        let store =
            tiechui_session::SessionStore::create(&fixture.home, &fixture.cwd, &cancel).unwrap();
        store.path().display().to_string()
    };
    let config_path = fixture.home.join("config.toml");
    let config_text = std::fs::read_to_string(&config_path).unwrap();
    std::fs::write(
        &config_path,
        format!("{config_text}\n[permissions]\nmode = \"auto\"\n"),
    )
    .unwrap();
    let mut client2 = fixture.client().await;
    let legacy = snapshot(
        client2
            .ok("session/open", json!({"path": legacy_path}))
            .await,
    );
    assert_eq!(mode_of(&legacy).as_deref(), Some("auto"));
    client2
        .ok("session/close", json!({"thread_id": legacy.thread_id}))
        .await;
    let legacy_store = tiechui_session::SessionStore::open_read_only(
        Path::new(&legacy_path),
        &CancellationToken::new(),
    )
    .unwrap();
    assert_eq!(tiechui_session::stored_permission_mode(&legacy_store), None);
}

mod parity {
    use std::collections::HashMap;
    use std::path::Path;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use serde::{Deserialize, Serialize};
    use serde_json::{Value, json};
    use tiechui_protocol::app::{SessionEvent, Snapshot};
    use tiechui_protocol::{
        Event, EventKind, InputContent, Item, KnownItem, PERMISSION_MODE_EVENT, TokenUsage, Turn,
        TurnStatus,
    };
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

    use super::{Client, Fixture, snapshot};

    const FIXTURE_REL: &str = "tests/fixtures/app-server-parity-trace.json";

    #[derive(Debug, Clone, Serialize, Deserialize)]
    struct ParityFixture {
        schema_version: u32,
        description: String,
        live_epoch0_events: Vec<Event>,
        live_events: Vec<Event>,
        snapshot_epoch0: Snapshot,
        snapshot_epoch1: Snapshot,
        reopened: Snapshot,
        expected: ExpectedParity,
        post_branch_live_events: Vec<Event>,
        post_branch_snapshot: Snapshot,
        post_branch_reopened: Snapshot,
        expected_post_branch: ExpectedPostBranchParity,
    }

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    struct ExpectedTurnUsage {
        turn_index: usize,
        usage: TokenUsage,
    }

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    struct ExpectedPostBranchParity {
        turn_count: usize,
        turn_statuses: Vec<TurnStatus>,
        steered_user_messages: Vec<String>,
        post_branch_user_message: String,
        post_branch_assistant_text: String,
        permission_mode: String,
        retry_available: bool,
        total_usage: TokenUsage,
        per_turn_usage_deltas: Vec<ExpectedTurnUsage>,
    }

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    struct ExpectedParity {
        turn_count: usize,
        turn_statuses: Vec<TurnStatus>,
        steered_turn_index: usize,
        steered_user_messages: Vec<String>,
        retried_failed_turn_index: usize,
        retried_completed_turn_index: usize,
        compaction_turn_index: usize,
        auto_continuation_turn_index: usize,
        failed_before_shell_turn_index: usize,
        shell_turn_index: usize,
        permission_mode: String,
        retry_available: bool,
        total_usage: TokenUsage,
        per_turn_usage_deltas: Vec<ExpectedTurnUsage>,
    }

    struct ScriptedSse {
        step: AtomicUsize,
        responses: Vec<ResponseTemplate>,
    }

    impl Respond for ScriptedSse {
        fn respond(&self, _request: &Request) -> ResponseTemplate {
            let index = self.step.fetch_add(1, Ordering::SeqCst);
            self.responses
                .get(index)
                .cloned()
                .unwrap_or_else(|| ResponseTemplate::new(500).set_body_string("unexpected request"))
        }
    }

    fn sse_text(text: &str, prompt: u64, completion: u64, cached: u64) -> ResponseTemplate {
        let body = format!(
            "data: {}\n\ndata: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
            json!({"choices":[{"index":0,"delta":{"content":text},"finish_reason":null}]}),
            json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}),
            json!({"choices":[],"usage":{"prompt_tokens":prompt,"completion_tokens":completion,"prompt_tokens_details":{"cached_tokens":cached}}}),
        );
        ResponseTemplate::new(200).set_body_raw(body, "text/event-stream")
    }

    fn sse_tool(
        id: &str,
        name: &str,
        arguments: Value,
        prompt: u64,
        completion: u64,
        cached: u64,
    ) -> ResponseTemplate {
        let body = format!(
            "data: {}\n\ndata: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
            json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":id,"type":"function","function":{"name":name,"arguments":arguments.to_string()}}]},"finish_reason":null}]}),
            json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}),
            json!({"choices":[],"usage":{"prompt_tokens":prompt,"completion_tokens":completion,"prompt_tokens_details":{"cached_tokens":cached}}}),
        );
        ResponseTemplate::new(200).set_body_raw(body, "text/event-stream")
    }

    #[cfg(all(unix, feature = "workspace"))]
    async fn github_chat(
        fixture: &Fixture,
        path: &str,
        responses: Vec<ResponseTemplate>,
    ) -> (MockServer, Client, Snapshot) {
        let mock = MockServer::start().await;
        let request_count = responses.len() as u64;
        Mock::given(method("POST"))
            .respond_with(ScriptedSse {
                step: AtomicUsize::new(0),
                responses,
            })
            .expect(request_count)
            .mount(&mock)
            .await;
        let providers = fixture.home.join("providers.toml");
        let content = std::fs::read_to_string(&providers).unwrap();
        std::fs::write(
            providers,
            content.replace(&fixture.server.uri(), &mock.uri()),
        )
        .unwrap();
        let mut client = fixture.client_with_env(&[("PATH", path)]).await;
        let opened = snapshot(
            client
                .ok("session/open", json!({"cwd":fixture.cwd,"mode":"yolo"}))
                .await,
        );
        (mock, client, opened)
    }

    #[cfg(all(unix, feature = "workspace"))]
    fn is_pr(event: &EventKind) -> bool {
        matches!(event, EventKind::Extension { name, .. } if name == "tiechui.github.pull_request")
    }

    #[cfg(all(unix, feature = "workspace"))]
    #[tokio::test]
    async fn github_native_creation_survives_reopen_and_excludes_forks_and_manual_shells() {
        let fixture = Fixture::new().await;
        let path = crate::support::github_path(
            fixture.root.path(),
            r#"
case "$*" in
  'pr create --title native') echo 'https://github.com/acme/native/pull/17' ;;
  'pr create --title manual') echo 'https://github.com/acme/native/pull/55' ;;
  'pr view 17 --repo acme/native '*)
    echo '{"number":17,"title":"Native","headRefName":"work","headRefOid":"1111111111111111111111111111111111111111","url":"https://github.com/acme/native/pull/17","additions":40,"deletions":2}' ;;
  *) exit 1 ;;
esac
"#,
        );
        let gh = fixture.root.path().join("bin/gh");
        let command = format!(
            "env GH_PAGER=cat '{}' pr create --title native",
            gh.display()
        );
        let (_mock, mut client, opened) = github_chat(
            &fixture,
            &path,
            vec![
                sse_tool("native_call", "bash", json!({"command":command}), 100, 5, 0),
                sse_text("done", 200, 6, 0),
            ],
        )
        .await;
        let thread = opened.thread_id;
        client
            .ok(
                "session/submit",
                json!({"thread_id":thread,"op":{
                    "kind":"run_shell","command":format!("{} pr create --title manual",gh.display())
                }}),
            )
            .await;
        client
            .until(|e| matches!(e, EventKind::TurnCompleted { .. }))
            .await;
        client.ok("session/submit", json!({"thread_id":thread,"op":{
            "kind":"user_input","delivery":"follow_up","content":[{"kind":"text","text":"open one"}]
        }})).await;
        let done = client
            .until(|e| matches!(e, EventKind::TurnCompleted { .. }))
            .await;
        let EventKind::TurnCompleted { turn } = &done.last().unwrap().event.event else {
            unreachable!()
        };
        assert_eq!(turn.status, TurnStatus::Completed);
        let anchor = turn.items.first().unwrap().id().unwrap();
        let seen = tokio::time::timeout(std::time::Duration::from_secs(5), client.until(is_pr))
            .await
            .expect("native bash activity not published");
        let EventKind::Extension { data, .. } = &seen.last().unwrap().event.event else {
            unreachable!()
        };
        assert_eq!(data["turn_id"], turn.id.0);
        assert_eq!(data["pr"]["number"], 17);
        let fork = snapshot(
            client
                .ok("session/fork", json!({"thread_id":thread,"item_id":anchor}))
                .await,
        );
        assert!(!fork.events.iter().any(|event| is_pr(&event.event)));
        client
            .ok("session/close", json!({"thread_id":thread}))
            .await;
        let reopened = snapshot(client.ok("session/open", json!({"path":opened.path})).await);
        let events: Vec<_> = reopened.events.iter().filter(|e| is_pr(&e.event)).collect();
        assert_eq!(events.len(), 1);
        let EventKind::Extension { data, .. } = &events[0].event else {
            unreachable!()
        };
        let EventKind::ThreadStarted { thread, .. } = &reopened.events[0].event else {
            unreachable!()
        };
        assert_eq!(data["turn_id"], thread.turns[1].id.0);
        assert_eq!(data["pr"]["info"]["title"], "Native");
        let calls = std::fs::read_to_string(fixture.root.path().join("gh-queries")).unwrap();
        assert!(!calls.contains("pr view 55"), "{calls}");
    }

    #[cfg(all(unix, feature = "workspace"))]
    #[tokio::test]
    async fn github_retry_without_a_new_user_item_recovers_the_pr_on_its_own_turn() {
        let fixture = Fixture::new().await;
        let path = crate::support::github_path(
            fixture.root.path(),
            r#"
case "$*" in
  'pr create --fill') echo 'https://github.com/acme/native/pull/24' ;;
  'pr view 24 --repo acme/native '*)
    echo '{"number":24,"title":"On retry","url":"https://github.com/acme/native/pull/24","headRefOid":"2424242424242424242424242424242424242424","headRefName":"topic","additions":20,"deletions":3}' ;;
  *) exit 1 ;;
esac
"#,
        );
        let script = format!(
            "{} pr create --fill",
            fixture.root.path().join("bin/gh").display()
        );
        std::fs::write(
            fixture.home.join("config.toml"),
            "model = \"fixture/model\"\n[retry]\nenabled = false\n",
        )
        .unwrap();
        let (_mock, mut client, opened) = github_chat(
            &fixture,
            &path,
            vec![
                http_error("temporary outage"),
                sse_tool("retry_pr", "bash", json!({"command":script}), 100, 5, 0),
                sse_text("done", 200, 5, 0),
            ],
        )
        .await;
        let id = &opened.thread_id;
        client.ok("session/submit",json!({"thread_id":id,"op":{"kind":"user_input","delivery":"follow_up","content":[{"kind":"text","text":"open"}]}})).await;
        client.until(|e| matches!(e,EventKind::TurnCompleted { turn } if turn.status == TurnStatus::Failed)).await;
        client
            .ok(
                "session/submit",
                json!({"thread_id":id,"op":{"kind":"retry"}}),
            )
            .await;
        client.until(is_pr).await;
        client.ok("session/close", json!({"thread_id":id})).await;
        let reopened = snapshot(client.ok("session/open", json!({"path":opened.path})).await);
        let EventKind::ThreadStarted { thread, .. } = &reopened.events[0].event else {
            unreachable!()
        };
        assert_eq!(thread.turns.len(), 2);
        let pr = reopened
            .events
            .iter()
            .find(|e| is_pr(&e.event))
            .expect("retry lost its PR on reopen");
        let EventKind::Extension { data, .. } = &pr.event else {
            unreachable!()
        };
        assert_eq!(data["turn_id"], thread.turns[1].id.0);
        assert_eq!(data["pr"]["number"], 24);
    }

    fn http_error(message: &str) -> ResponseTemplate {
        ResponseTemplate::new(500).set_body_json(json!({"error": {"message": message}}))
    }

    fn parity_responses() -> Vec<ResponseTemplate> {
        vec![
            sse_tool(
                "call_edit",
                "edit",
                json!({"path":"hello.txt","edits":[{"oldText":"before","newText":"after"}]}),
                120,
                20,
                10,
            ),
            sse_text("Edited hello.txt and confirmed.", 260, 40, 50),
            sse_tool(
                "call_read",
                "read",
                json!({"path":"hello.txt"}),
                310,
                30,
                80,
            ),
            http_error("upstream temporary 500"),
            sse_text("hello.txt now contains after.", 420, 50, 120),
            sse_text(
                "Compacted summary: hello.txt updated to after.",
                500,
                60,
                100,
            ),
            sse_tool(
                "call_bg",
                "bash",
                json!({"command":"sleep 0.7 && echo bg-done","background":true}),
                190,
                25,
                20,
            ),
            sse_text("Started background task.", 240, 35, 40),
            sse_text("Background task finished cleanly.", 280, 30, 50),
            http_error("upstream failure before shell"),
            sse_tool(
                "call_read_branch",
                "read",
                json!({"path":"hello.txt"}),
                160,
                20,
                40,
            ),
            sse_text("Post-branch summary: hello.txt is after.", 250, 35, 70),
        ]
    }

    fn usage_sum(u: &TokenUsage) -> u64 {
        u.input + u.output + u.cache_read + u.cache_write
    }

    fn usage_sub(after: TokenUsage, before: TokenUsage) -> TokenUsage {
        TokenUsage {
            input: after.input.saturating_sub(before.input),
            output: after.output.saturating_sub(before.output),
            cache_read: after.cache_read.saturating_sub(before.cache_read),
            cache_write: after.cache_write.saturating_sub(before.cache_write),
            reasoning: after.reasoning.saturating_sub(before.reasoning),
            cache_write_1h: after.cache_write_1h.saturating_sub(before.cache_write_1h),
            cost_nano_usd: None,
        }
    }

    #[derive(Default)]
    struct Folded {
        epoch: u64,
        turns: Vec<Turn>,
        before: HashMap<String, TokenUsage>,
        usage: HashMap<String, TokenUsage>,
        total: TokenUsage,
        usage_total: Option<TokenUsage>,
        permission_mode: Option<String>,
        retry_available: bool,
        approval_open: bool,
        saw_approval_requested: bool,
        saw_approval_resolved: bool,
        saw_compaction_started: bool,
        saw_compaction_ended: bool,
        epochs_seen: Vec<u64>,
    }

    impl Folded {
        fn fold(events: &[Event]) -> Self {
            let mut state = Self::default();
            for event in events {
                state.apply(event);
            }
            state
        }

        fn apply(&mut self, envelope: &Event) {
            self.epoch = envelope.epoch.0;
            if self.epochs_seen.last().copied() != Some(envelope.epoch.0) {
                self.epochs_seen.push(envelope.epoch.0);
            }
            match &envelope.event {
                EventKind::ThreadStarted { thread, .. } => {
                    self.turns = thread.turns.clone();
                    self.before.clear();
                    self.usage.clear();
                    self.total = TokenUsage::default();
                    self.usage_total = None;
                    self.approval_open = false;
                }
                EventKind::TurnStarted { turn } => {
                    let prior = (usage_sum(&self.total) > 0)
                        .then_some(self.total)
                        .or(self.usage_total);
                    self.turns.retain(|existing| existing.id != turn.id);
                    self.turns.push(turn.clone());
                    if let Some(prior) = prior {
                        self.before.entry(turn.id.0.clone()).or_insert(prior);
                    }
                }
                EventKind::TurnCompleted { turn } => {
                    if let Some(slot) = self
                        .turns
                        .iter_mut()
                        .find(|existing| existing.id == turn.id)
                    {
                        *slot = turn.clone();
                    }
                }
                EventKind::TokenUsageUpdated {
                    turn_id,
                    last,
                    total,
                    turn_total,
                } => self.apply_usage(&turn_id.0, *last, *total, *turn_total),
                EventKind::SessionUpdated { total, .. } => self.total = *total,
                EventKind::Extension { name, data } if name == PERMISSION_MODE_EVENT => {
                    self.permission_mode = data.as_str().map(str::to_owned);
                }
                EventKind::RetryAvailable { available } => self.retry_available = *available,
                EventKind::ApprovalRequested { .. } => {
                    self.approval_open = true;
                    self.saw_approval_requested = true;
                }
                EventKind::ApprovalResolved { .. } => {
                    self.approval_open = false;
                    self.saw_approval_resolved = true;
                }
                EventKind::CompactionStarted { .. } => self.saw_compaction_started = true,
                EventKind::CompactionEnded { .. } => self.saw_compaction_ended = true,
                _ => {}
            }
        }

        fn apply_usage(
            &mut self,
            turn_id: &str,
            last: TokenUsage,
            total: TokenUsage,
            turn_total: Option<TokenUsage>,
        ) {
            if let Some(turn_total) = turn_total {
                self.before
                    .insert(turn_id.to_owned(), TokenUsage::default());
                self.usage.insert(turn_id.to_owned(), turn_total);
                if usage_sum(&total) >= usage_sum(&self.total) {
                    self.total = total;
                }
                self.usage_total = Some(total);
                return;
            }
            let existing = self.before.get(turn_id).copied();
            let stale_before = existing.is_some_and(|before| {
                !self.usage.contains_key(turn_id)
                    && usage_sum(&last) > 0
                    && usage_sum(&total) <= usage_sum(&before)
            });
            if existing.is_none() || stale_before {
                self.before
                    .insert(turn_id.to_owned(), self.usage_total.unwrap_or_default());
            }
            self.usage.insert(turn_id.to_owned(), total);
            if usage_sum(&total) >= usage_sum(&self.total) {
                self.total = total;
            }
            self.usage_total = Some(total);
        }

        fn per_turn_deltas(&self) -> Vec<ExpectedTurnUsage> {
            self.turns
                .iter()
                .enumerate()
                .filter_map(|(turn_index, turn)| {
                    let after = self.usage.get(&turn.id.0).copied()?;
                    let before = self.before.get(&turn.id.0).copied().unwrap_or_default();
                    let usage = usage_sub(after, before);
                    (usage_sum(&usage) > 0).then_some(ExpectedTurnUsage { turn_index, usage })
                })
                .collect()
        }
    }

    fn user_texts(turn: &Turn) -> Vec<String> {
        turn.items
            .iter()
            .filter_map(|item| match item {
                Item::Known(KnownItem::UserMessage { content, .. }) => {
                    let joined: String = content
                        .iter()
                        .filter_map(|part| match part {
                            InputContent::Text { text } => Some(text.as_str()),
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                        .join("\n");
                    Some(joined)
                }
                _ => None,
            })
            .collect()
    }

    fn assistant_texts(turn: &Turn) -> Vec<&str> {
        turn.items
            .iter()
            .filter_map(|item| match item {
                Item::Known(KnownItem::AssistantMessage { text, .. }) => Some(text.as_str()),
                _ => None,
            })
            .collect()
    }

    fn expected_parity() -> ExpectedParity {
        ExpectedParity {
            turn_count: 8,
            turn_statuses: vec![
                TurnStatus::Completed,
                TurnStatus::Failed,
                TurnStatus::Completed,
                TurnStatus::Completed,
                TurnStatus::Completed,
                TurnStatus::Completed,
                TurnStatus::Failed,
                TurnStatus::Completed,
            ],
            steered_turn_index: 0,
            steered_user_messages: vec![
                "Edit hello.txt to after".into(),
                "Also confirm the edit succeeded".into(),
            ],
            retried_failed_turn_index: 1,
            retried_completed_turn_index: 2,
            compaction_turn_index: 3,
            auto_continuation_turn_index: 5,
            failed_before_shell_turn_index: 6,
            shell_turn_index: 7,
            permission_mode: "rules".into(),
            retry_available: false,
            total_usage: TokenUsage {
                input: 1850,
                output: 290,
                cache_read: 470,
                cache_write: 0,
                reasoning: 0,
                cache_write_1h: 0,
                cost_nano_usd: None,
            },
            per_turn_usage_deltas: vec![
                ExpectedTurnUsage {
                    turn_index: 0,
                    usage: TokenUsage {
                        input: 320,
                        output: 60,
                        cache_read: 60,
                        ..Default::default()
                    },
                },
                ExpectedTurnUsage {
                    turn_index: 1,
                    usage: TokenUsage {
                        input: 230,
                        output: 30,
                        cache_read: 80,
                        ..Default::default()
                    },
                },
                ExpectedTurnUsage {
                    turn_index: 2,
                    usage: TokenUsage {
                        input: 300,
                        output: 50,
                        cache_read: 120,
                        ..Default::default()
                    },
                },
                ExpectedTurnUsage {
                    turn_index: 3,
                    usage: TokenUsage {
                        input: 400,
                        output: 60,
                        cache_read: 100,
                        ..Default::default()
                    },
                },
                ExpectedTurnUsage {
                    turn_index: 4,
                    usage: TokenUsage {
                        input: 370,
                        output: 60,
                        cache_read: 60,
                        ..Default::default()
                    },
                },
                ExpectedTurnUsage {
                    turn_index: 5,
                    usage: TokenUsage {
                        input: 230,
                        output: 30,
                        cache_read: 50,
                        ..Default::default()
                    },
                },
            ],
        }
    }

    fn assert_folded_matches(label: &str, folded: &Folded, expected: &ExpectedParity) {
        assert_eq!(folded.turns.len(), expected.turn_count, "{label}");
        let statuses: Vec<_> = folded.turns.iter().map(|t| t.status).collect();
        assert_eq!(statuses, expected.turn_statuses, "{label}");
        assert_eq!(
            user_texts(&folded.turns[expected.steered_turn_index]),
            expected.steered_user_messages,
            "{label}"
        );
        assert!(
            folded.turns[expected.retried_failed_turn_index]
                .error
                .as_deref()
                .is_some_and(|e| e.contains("upstream temporary 500")),
            "{label}: {:?}",
            folded.turns[expected.retried_failed_turn_index]
        );
        assert_eq!(
            assistant_texts(&folded.turns[expected.retried_completed_turn_index]),
            vec!["hello.txt now contains after."],
            "{label}"
        );
        assert!(
            folded.turns[expected.compaction_turn_index]
                .items
                .iter()
                .any(|item| matches!(
                    item,
                    Item::Known(KnownItem::Compaction { summary, .. })
                        if summary.contains("Compacted summary: hello.txt updated to after.")
                )),
            "{label}"
        );
        let auto_turn = &folded.turns[expected.auto_continuation_turn_index];
        assert!(
            auto_turn.items.iter().any(
                |item| matches!(item, Item::Custom { kind, .. } if kind == "runtime.notification")
            ),
            "{label}: {:?}",
            auto_turn.items
        );
        assert_eq!(
            assistant_texts(auto_turn),
            vec!["Background task finished cleanly."],
            "{label}"
        );
        assert!(
            folded.turns[expected.failed_before_shell_turn_index]
                .error
                .as_deref()
                .is_some_and(|e| e.contains("upstream failure before shell")),
            "{label}: {:?}",
            folded.turns[expected.failed_before_shell_turn_index]
        );
        assert_eq!(
            folded.permission_mode.as_deref(),
            Some(expected.permission_mode.as_str()),
            "{label}"
        );
        assert_eq!(folded.retry_available, expected.retry_available, "{label}");
        assert!(!folded.approval_open, "{label}");
        assert_eq!(folded.total, expected.total_usage, "{label}");
        assert_eq!(
            folded.per_turn_deltas(),
            expected.per_turn_usage_deltas,
            "{label}"
        );
    }

    fn expected_post_branch_parity() -> ExpectedPostBranchParity {
        ExpectedPostBranchParity {
            turn_count: 2,
            turn_statuses: vec![TurnStatus::Completed, TurnStatus::Completed],
            steered_user_messages: vec![
                "Edit hello.txt to after".into(),
                "Also confirm the edit succeeded".into(),
            ],
            post_branch_user_message: "Summarize hello.txt after branch".into(),
            post_branch_assistant_text: "Post-branch summary: hello.txt is after.".into(),
            permission_mode: "rules".into(),
            retry_available: false,
            total_usage: TokenUsage {
                input: 2150,
                output: 345,
                cache_read: 580,
                cache_write: 0,
                reasoning: 0,
                cache_write_1h: 0,
                cost_nano_usd: None,
            },
            per_turn_usage_deltas: vec![
                ExpectedTurnUsage {
                    turn_index: 0,
                    usage: TokenUsage {
                        input: 320,
                        output: 60,
                        cache_read: 60,
                        ..Default::default()
                    },
                },
                ExpectedTurnUsage {
                    turn_index: 1,
                    usage: TokenUsage {
                        input: 300,
                        output: 55,
                        cache_read: 110,
                        ..Default::default()
                    },
                },
            ],
        }
    }

    fn assert_post_branch_matches(
        label: &str,
        folded: &Folded,
        expected: &ExpectedPostBranchParity,
    ) {
        assert_eq!(folded.turns.len(), expected.turn_count, "{label}");
        let statuses: Vec<_> = folded.turns.iter().map(|t| t.status).collect();
        assert_eq!(statuses, expected.turn_statuses, "{label}");
        assert_eq!(
            user_texts(&folded.turns[0]),
            expected.steered_user_messages,
            "{label}"
        );
        assert_eq!(
            user_texts(&folded.turns[1]),
            vec![expected.post_branch_user_message.clone()],
            "{label}"
        );
        assert_eq!(
            assistant_texts(&folded.turns[1]),
            vec![expected.post_branch_assistant_text.as_str()],
            "{label}"
        );
        assert_eq!(
            folded.permission_mode.as_deref(),
            Some(expected.permission_mode.as_str()),
            "{label}"
        );
        assert_eq!(folded.retry_available, expected.retry_available, "{label}");
        assert!(!folded.approval_open, "{label}");
        assert_eq!(folded.total, expected.total_usage, "{label}");
        assert_eq!(
            folded.per_turn_deltas(),
            expected.per_turn_usage_deltas,
            "{label}"
        );
    }

    fn assert_all_token_events_have_turn_total(label: &str, events: &[Event]) {
        for ev in events {
            if let EventKind::TokenUsageUpdated { turn_total, .. } = &ev.event {
                assert!(turn_total.is_some(), "{label}: missing turn_total: {ev:?}");
            }
        }
    }

    fn assert_fixture_parity(fixture: &ParityFixture) {
        for (label, events) in [
            ("live_epoch0", &fixture.live_epoch0_events),
            ("live_all", &fixture.live_events),
            ("snapshot_epoch0", &fixture.snapshot_epoch0.events),
            ("snapshot_epoch1", &fixture.snapshot_epoch1.events),
            ("reopened", &fixture.reopened.events),
            ("post_branch_live", &fixture.post_branch_live_events),
            ("post_branch_snapshot", &fixture.post_branch_snapshot.events),
            ("post_branch_reopened", &fixture.post_branch_reopened.events),
        ] {
            assert_all_token_events_have_turn_total(label, events);
        }

        let live_e0 = Folded::fold(&fixture.live_epoch0_events);
        let live_all = Folded::fold(&fixture.live_events);
        let snap_e0 = Folded::fold(&fixture.snapshot_epoch0.events);
        let snap_e1 = Folded::fold(&fixture.snapshot_epoch1.events);
        let reopened = Folded::fold(&fixture.reopened.events);

        for (label, folded) in [
            ("live_epoch0", &live_e0),
            ("live_all", &live_all),
            ("snapshot_epoch0", &snap_e0),
            ("snapshot_epoch1", &snap_e1),
            ("reopened", &reopened),
        ] {
            assert_folded_matches(label, folded, &fixture.expected);
        }
        assert!(live_e0.saw_approval_requested && live_e0.saw_approval_resolved);
        assert!(live_e0.saw_compaction_started && live_e0.saw_compaction_ended);
        assert_eq!(live_e0.epoch, 0);
        assert_eq!(snap_e0.epoch, 0);
        assert_eq!(snap_e1.epoch, 1);
        assert_eq!(live_all.epochs_seen, vec![0, 1]);

        let pb_live = Folded::fold(&fixture.post_branch_live_events);
        let pb_snap = Folded::fold(&fixture.post_branch_snapshot.events);
        let pb_reopened = Folded::fold(&fixture.post_branch_reopened.events);
        for (label, folded) in [
            ("post_branch_live", &pb_live),
            ("post_branch_snapshot", &pb_snap),
            ("post_branch_reopened", &pb_reopened),
        ] {
            assert_post_branch_matches(label, folded, &fixture.expected_post_branch);
        }
        assert_eq!(pb_snap.epoch, 1);
        assert_eq!(pb_reopened.epoch, 0);
        assert_eq!(pb_live.epochs_seen, vec![0, 1]);
    }

    fn record(log: &mut Vec<Event>, batch: Vec<SessionEvent>) {
        log.extend(batch.into_iter().map(|ev| ev.event));
    }

    fn approval_id(batch: &[SessionEvent]) -> String {
        match &batch.last().unwrap().event.event {
            EventKind::ApprovalRequested { approval_id, .. } => approval_id.0.clone(),
            other => panic!("expected approval_requested, got {other:?}"),
        }
    }

    fn scrub_value(value: &mut Value, root: &str) {
        match value {
            Value::String(text) if text.contains(root) => {
                *text = text.replace(root, "/workspace/parity-fixture");
            }
            Value::Array(items) => {
                for item in items {
                    scrub_value(item, root);
                }
            }
            Value::Object(map) => {
                for entry in map.values_mut() {
                    scrub_value(entry, root);
                }
            }
            _ => {}
        }
    }

    async fn until_step(
        client: &mut Client,
        log: &mut Vec<Event>,
        step: &str,
        matches: impl Fn(&EventKind) -> bool,
    ) -> Vec<SessionEvent> {
        let batch = tokio::time::timeout(std::time::Duration::from_secs(12), client.until(matches))
            .await
            .unwrap_or_else(|_| {
                let kinds: Vec<_> = client
                    .events
                    .iter()
                    .map(|e| format!("{:?}", e.event.event))
                    .collect();
                panic!("timed out waiting for {step}; buffered events: {kinds:?}")
            });
        record(log, batch.clone());
        batch
    }

    async fn run_live_parity_scenario(fixture: &Fixture) -> ParityFixture {
        let mut client = fixture.client().await;
        let opened = snapshot(
            client
                .ok("session/open", json!({"cwd": fixture.cwd, "mode": "rules"}))
                .await,
        );
        let thread = opened.thread_id.0.clone();
        let path = opened.path.clone();
        let mut live = opened.events.clone();

        client
            .ok(
                "session/submit",
                json!({"thread_id": thread, "op": {"kind": "user_input", "delivery": "follow_up", "content": [{"kind": "text", "text": "Edit hello.txt to after"}]}}),
            )
            .await;
        let asked_edit = until_step(&mut client, &mut live, "turn1 edit approval", |e| {
            matches!(e, EventKind::ApprovalRequested { .. })
        })
        .await;
        let edit_approval = approval_id(&asked_edit);

        client
            .ok(
                "session/submit",
                json!({"thread_id": thread, "op": {"kind": "user_input", "delivery": "steer", "content": [{"kind": "text", "text": "Also confirm the edit succeeded"}]}}),
            )
            .await;
        client
            .ok(
                "session/submit",
                json!({"thread_id": thread, "op": {"kind": "approval_response", "approval_id": edit_approval, "decision": {"kind": "allow_once"}}}),
            )
            .await;
        until_step(&mut client, &mut live, "turn1 completed", |e| {
            matches!(e, EventKind::TurnCompleted { .. })
        })
        .await;

        client
            .ok(
                "session/submit",
                json!({"thread_id": thread, "op": {"kind": "user_input", "delivery": "follow_up", "content": [{"kind": "text", "text": "Inspect hello.txt and summarize"}]}}),
            )
            .await;
        until_step(&mut client, &mut live, "turn2 failed", |e| {
            matches!(e, EventKind::TurnCompleted { .. })
        })
        .await;

        client
            .ok(
                "session/submit",
                json!({"thread_id": thread, "op": {"kind": "retry"}}),
            )
            .await;
        until_step(&mut client, &mut live, "turn3 retry completed", |e| {
            matches!(e, EventKind::TurnCompleted { .. })
        })
        .await;

        client
            .ok(
                "session/submit",
                json!({"thread_id": thread, "op": {"kind": "compact", "instructions": null}}),
            )
            .await;
        until_step(&mut client, &mut live, "turn4 compact completed", |e| {
            matches!(e, EventKind::TurnCompleted { .. })
        })
        .await;

        client
            .ok(
                "session/submit",
                json!({"thread_id": thread, "op": {"kind": "user_input", "delivery": "follow_up", "content": [{"kind": "text", "text": "Run a short background task"}]}}),
            )
            .await;
        let asked_bg = until_step(&mut client, &mut live, "turn5 bg approval", |e| {
            matches!(e, EventKind::ApprovalRequested { .. })
        })
        .await;
        let bg_approval = approval_id(&asked_bg);
        client
            .ok(
                "session/submit",
                json!({"thread_id": thread, "op": {"kind": "approval_response", "approval_id": bg_approval, "decision": {"kind": "allow_once"}}}),
            )
            .await;
        until_step(&mut client, &mut live, "turn5 bg started completed", |e| {
            matches!(e, EventKind::TurnCompleted { .. })
        })
        .await;

        until_step(&mut client, &mut live, "turn6 auto-continuation", |e| {
            matches!(e, EventKind::TurnCompleted { .. })
        })
        .await;

        client
            .ok(
                "session/submit",
                json!({"thread_id": thread, "op": {"kind": "user_input", "delivery": "follow_up", "content": [{"kind": "text", "text": "Trigger failure before shell"}]}}),
            )
            .await;
        until_step(&mut client, &mut live, "turn7 failed before shell", |e| {
            matches!(e, EventKind::TurnCompleted { .. })
        })
        .await;

        client
            .ok(
                "session/submit",
                json!({"thread_id": thread, "op": {"kind": "run_shell", "command": "echo shell-ok"}}),
            )
            .await;
        until_step(&mut client, &mut live, "turn8 shell completed", |e| {
            matches!(e, EventKind::TurnCompleted { .. })
        })
        .await;

        let snapshot_epoch0 = snapshot(
            client
                .ok("session/snapshot", json!({"thread_id": thread}))
                .await,
        );
        let live_epoch0_events = live.clone();

        let reloaded = snapshot(
            client
                .ok("session/reload", json!({"thread_id": thread}))
                .await,
        );
        until_step(&mut client, &mut live, "epoch1 reload burst", |e| {
            matches!(e, EventKind::RetryAvailable { .. })
        })
        .await;
        let snapshot_epoch1 = snapshot(
            client
                .ok("session/snapshot", json!({"thread_id": thread}))
                .await,
        );
        assert_eq!(reloaded.events[0].epoch.0, 1);

        client
            .ok("session/close", json!({"thread_id": thread}))
            .await;
        drop(client);

        let mut fresh = fixture.client().await;
        let reopened = snapshot(fresh.ok("session/open", json!({"path": path})).await);
        fresh.events.retain(|se| se.seq > reopened.seq);
        let mut post_branch_live = reopened.events.clone();
        let branch_target_item = reopened
            .events
            .iter()
            .find_map(|ev| match &ev.event {
                EventKind::ThreadStarted { thread, .. } => {
                    thread.turns[1].items.iter().find_map(|item| match item {
                        Item::Known(KnownItem::UserMessage { id, .. }) => Some(id.0.clone()),
                        _ => None,
                    })
                }
                _ => None,
            })
            .expect("missing turn 2 user_message item");
        fresh
            .ok(
                "session/branch",
                json!({"thread_id": reopened.thread_id, "item_id": branch_target_item}),
            )
            .await;
        until_step(
            &mut fresh,
            &mut post_branch_live,
            "post-branch epoch1 replay",
            |e| matches!(e, EventKind::RetryAvailable { .. }),
        )
        .await;
        fresh
            .ok(
                "session/submit",
                json!({"thread_id": reopened.thread_id, "op": {"kind": "user_input", "delivery": "follow_up", "content": [{"kind": "text", "text": "Summarize hello.txt after branch"}]}}),
            )
            .await;
        until_step(
            &mut fresh,
            &mut post_branch_live,
            "post-branch turn2 completed",
            |e| matches!(e, EventKind::TurnCompleted { .. }),
        )
        .await;
        let post_branch_snapshot = snapshot(
            fresh
                .ok("session/snapshot", json!({"thread_id": reopened.thread_id}))
                .await,
        );
        fresh
            .ok("session/close", json!({"thread_id": reopened.thread_id}))
            .await;
        drop(fresh);

        let mut reopen_after_branch = fixture.client().await;
        let post_branch_reopened = snapshot(
            reopen_after_branch
                .ok("session/open", json!({"path": path}))
                .await,
        );
        reopen_after_branch
            .ok(
                "session/close",
                json!({"thread_id": post_branch_reopened.thread_id}),
            )
            .await;

        ParityFixture {
            schema_version: 1,
            description: "Real chui app-server parity trace covering approval, steer, per-turn turn_total usage, failed turn + manual retry, compaction, background-shell auto-continuation, failed turn + !cmd run_shell, epoch reload, disk reopen, and post-branch new turn + snapshot + reopen.".into(),
            live_epoch0_events,
            live_events: live,
            snapshot_epoch0,
            snapshot_epoch1,
            reopened,
            expected: expected_parity(),
            post_branch_live_events: post_branch_live,
            post_branch_snapshot,
            post_branch_reopened,
            expected_post_branch: expected_post_branch_parity(),
        }
    }

    pub async fn run_test() {
        let fixture = Fixture::new().await;
        let mock = MockServer::start().await;
        let responder = ScriptedSse {
            step: AtomicUsize::new(0),
            responses: parity_responses(),
        };
        Mock::given(method("POST"))
            .respond_with(responder)
            .expect(12)
            .mount(&mock)
            .await;
        std::fs::write(
            fixture.home.join("config.toml"),
            "model = \"fixture/model\"\n\n[retry]\nenabled = false\n\n[compaction]\nkeep_recent_tokens = 20\n",
        )
        .unwrap();
        std::fs::write(
            fixture.home.join("providers.toml"),
            format!(
                "[fixture]\nwire = \"openai-completions\"\nbase_url = \"{}\"\napi_key_env = \"TC_E2E_FAKE_KEY\"\nmodels = [{{ id = \"model\", context_window = 200000, max_output = 4096 }}]\n",
                mock.uri()
            ),
        )
        .unwrap();

        let captured = run_live_parity_scenario(&fixture).await;
        assert_fixture_parity(&captured);
        assert_eq!(
            std::fs::read_to_string(fixture.cwd.join("hello.txt")).unwrap(),
            "after\n"
        );

        let fixture_path = Path::new(env!("CARGO_MANIFEST_DIR")).join(FIXTURE_REL);
        if std::env::var_os("TIECHUI_UPDATE_PARITY_TRACE").is_some() {
            let mut value = serde_json::to_value(&captured).unwrap();
            let root = fixture.root.path().display().to_string();
            scrub_value(&mut value, &root);
            if let Ok(canon) = std::fs::canonicalize(fixture.root.path()) {
                scrub_value(&mut value, &canon.display().to_string());
            }
            let text = serde_json::to_string_pretty(&value).unwrap();
            std::fs::write(&fixture_path, format!("{text}\n")).unwrap();
        }
        let stored_text = std::fs::read_to_string(&fixture_path)
            .unwrap_or_else(|e| panic!("missing parity trace {}: {e}", fixture_path.display()));
        let stored: ParityFixture = serde_json::from_str(&stored_text).unwrap();
        assert_fixture_parity(&stored);
    }
}

#[tokio::test]
async fn parity_trace_matches_across_live_snapshot_reload_and_reopen() {
    parity::run_test().await;
}

#[tokio::test]
async fn unrecorded_session_branch_before_mode_switch_restores_default_rules_before_retry_barrier()
{
    use tiechui_protocol::Event;
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let fixture = Fixture::new().await;
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            format!(
                "data: {}\n\ndata: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
                json!({"choices":[{"index":0,"delta":{"content":"ok"},"finish_reason":null}]}),
                json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}),
                json!({"choices":[],"usage":{"prompt_tokens":20,"completion_tokens":5}}),
            ),
            "text/event-stream",
        ))
        .mount(&mock)
        .await;
    std::fs::write(
        fixture.home.join("config.toml"),
        "model = \"fixture/model\"\n\n[retry]\nenabled = false\n",
    )
    .unwrap();
    std::fs::write(
        fixture.home.join("providers.toml"),
        format!(
            "[fixture]\nwire = \"openai-completions\"\nbase_url = \"{}\"\napi_key_env = \"TC_E2E_FAKE_KEY\"\nmodels = [{{ id = \"model\", context_window = 200000, max_output = 4096 }}]\n",
            mock.uri()
        ),
    )
    .unwrap();

    let assert_mode_before_retry = |events: &[Event], expected_mode: &str, label: &str| {
        let mode_idx = events
            .iter()
            .position(|ev| {
                matches!(
                    &ev.event,
                    EventKind::Extension { name, data }
                        if name == tiechui_protocol::PERMISSION_MODE_EVENT
                            && data.as_str() == Some(expected_mode)
                )
            })
            .unwrap_or_else(|| {
                panic!("{label}: missing permission mode {expected_mode}: {events:?}")
            });
        let retry_idx = events
            .iter()
            .position(|ev| matches!(ev.event, EventKind::RetryAvailable { .. }))
            .unwrap_or_else(|| panic!("{label}: missing RetryAvailable: {events:?}"));
        assert!(
            mode_idx < retry_idx,
            "{label}: expected Restore mode event ({mode_idx}) before RetryAvailable ({retry_idx})"
        );
    };

    let mut client = fixture.client().await;
    let opened = snapshot(client.ok("session/open", json!({"cwd": fixture.cwd})).await);
    assert_mode_before_retry(&opened.events, "rules", "initial open");
    let thread = opened.thread_id.0.clone();
    let path = opened.path.clone();

    client
        .ok(
            "session/submit",
            json!({"thread_id": thread, "op": {"kind": "user_input", "delivery": "follow_up", "content": [{"kind": "text", "text": "turn 1 in default rules"}]}}),
        )
        .await;
    client
        .until(|e| matches!(e, EventKind::TurnCompleted { .. }))
        .await;

    client
        .ok(
            "session/submit",
            json!({"thread_id": thread, "op": {"kind": "user_input", "delivery": "follow_up", "content": [{"kind": "text", "text": "turn 2 before yolo"}]}}),
        )
        .await;
    let t2_batch = client
        .until(|e| matches!(e, EventKind::TurnCompleted { .. }))
        .await;
    let t2_user_item = t2_batch
        .iter()
        .find_map(|ev| match &ev.event.event {
            EventKind::TurnCompleted { turn } => turn.items.iter().find_map(|item| match item {
                Item::Known(KnownItem::UserMessage { id, .. }) => Some(id.0.clone()),
                _ => None,
            }),
            _ => None,
        })
        .expect("missing turn 2 user item");

    client
        .ok(
            "session/submit",
            json!({"thread_id": thread, "op": {"kind": "run_command", "name": "permissions", "arguments": "yolo"}}),
        )
        .await;
    client
        .until(|e| {
            matches!(
                e,
                EventKind::Extension { name, data }
                    if name == tiechui_protocol::PERMISSION_MODE_EVENT
                        && data.as_str() == Some("yolo")
            )
        })
        .await;

    client
        .ok(
            "session/submit",
            json!({"thread_id": thread, "op": {"kind": "user_input", "delivery": "follow_up", "content": [{"kind": "text", "text": "turn 3 in yolo"}]}}),
        )
        .await;
    client
        .until(|e| matches!(e, EventKind::TurnCompleted { .. }))
        .await;

    client
        .ok("session/close", json!({"thread_id": thread}))
        .await;
    drop(client);

    let mut reopened_client = fixture.client().await;
    let reopened = snapshot(
        reopened_client
            .ok("session/open", json!({"path": path}))
            .await,
    );
    reopened_client.events.retain(|se| se.seq > reopened.seq);
    assert_mode_before_retry(&reopened.events, "yolo", "reopened on yolo leaf");

    reopened_client
        .ok(
            "session/branch",
            json!({"thread_id": reopened.thread_id, "item_id": t2_user_item}),
        )
        .await;
    let replay_batch: Vec<Event> = reopened_client
        .until(|e| matches!(e, EventKind::RetryAvailable { .. }))
        .await
        .into_iter()
        .map(|se| se.event)
        .collect();
    assert_mode_before_retry(&replay_batch, "rules", "branch back before yolo switch");

    let snap_after = snapshot(
        reopened_client
            .ok("session/snapshot", json!({"thread_id": reopened.thread_id}))
            .await,
    );
    let snap_mode = snap_after.events.iter().find_map(|ev| match &ev.event {
        EventKind::Extension { name, data } if name == tiechui_protocol::PERMISSION_MODE_EVENT => {
            data.as_str()
        }
        _ => None,
    });
    assert_eq!(snap_mode, Some("rules"));
    reopened_client
        .ok("session/close", json!({"thread_id": reopened.thread_id}))
        .await;
}

#[cfg(unix)]
fn process_rss_kib(pid: u32) -> u64 {
    let out = std::process::Command::new("ps")
        .args(["-o", "rss=", "-p", &pid.to_string()])
        .output()
        .unwrap();
    assert!(out.status.success(), "ps failed for pid {pid}");
    String::from_utf8_lossy(&out.stdout)
        .trim()
        .parse::<u64>()
        .unwrap()
}

#[cfg(unix)]
#[tokio::test]
async fn socket_daemon_backpressure_disconnects_stalled_reader_without_blocking_healthy_client() {
    use tiechui_protocol::app::DaemonStatus;

    let fixture = Fixture::new().await;
    let short_dir = tempfile::Builder::new()
        .prefix("tc-bp-")
        .tempdir_in("/tmp")
        .unwrap();
    let sock = short_dir.path().join("app.sock");
    let mut daemon = fixture.spawn_daemon(&sock, None);
    let daemon_pid = daemon.id().unwrap();
    wait_for_socket(&sock).await;

    let mut healthy = fixture.connect_client(&sock);
    healthy
        .ok("initialize", json!({"protocol_version": 1}))
        .await;
    let initial_rss_kib = process_rss_kib(daemon_pid);

    let stalled_stream = tokio::net::UnixStream::connect(&sock).await.unwrap();
    let (mut stalled_read, mut stalled_write) = stalled_stream.into_split();

    let wait_two_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let status: DaemonStatus =
            serde_json::from_value(healthy.ok("daemon/status", json!({})).await).unwrap();
        if status.connected_clients == 2 {
            break;
        }
        assert!(tokio::time::Instant::now() < wait_two_deadline);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let pad = "a".repeat(3960);
    let mut peak_rss_kib = initial_rss_kib;
    let mut requests_written: usize = 0;
    let mut write_stopped_reason = String::from("completed_all");
    let mut max_healthy_latency_ms: u128 = 0;

    for i in 1..=10_000usize {
        let frame = format!(
            "{{\"jsonrpc\":\"2.0\",\"id\":{i},\"method\":\"pressure/{pad}\",\"params\":{{}}}}\n"
        );
        match tokio::time::timeout(
            Duration::from_secs(2),
            stalled_write.write_all(frame.as_bytes()),
        )
        .await
        {
            Ok(Ok(())) => {
                requests_written = i;
            }
            Ok(Err(error)) => {
                write_stopped_reason = format!("io_error: {}", error.kind());
                break;
            }
            Err(_) => {
                write_stopped_reason = "write_timeout".into();
                break;
            }
        }
        if i % 200 == 0 {
            peak_rss_kib = peak_rss_kib.max(process_rss_kib(daemon_pid));
            let t0 = std::time::Instant::now();
            let _ = healthy.ok("daemon/status", json!({})).await;
            max_healthy_latency_ms = max_healthy_latency_ms.max(t0.elapsed().as_millis());
        }
    }

    let disconnect_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let mut final_clients = 2usize;
    while tokio::time::Instant::now() < disconnect_deadline {
        let t0 = std::time::Instant::now();
        let status: DaemonStatus =
            serde_json::from_value(healthy.ok("daemon/status", json!({})).await).unwrap();
        max_healthy_latency_ms = max_healthy_latency_ms.max(t0.elapsed().as_millis());
        final_clients = status.connected_clients;
        peak_rss_kib = peak_rss_kib.max(process_rss_kib(daemon_pid));
        if final_clients == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(
        final_clients, 1,
        "stalled reader was not disconnected cleanly (written={requests_written}, reason={write_stopped_reason})"
    );

    let mut drain_buf = [0u8; 4096];
    let mut saw_eof_or_err = false;
    let drain_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < drain_deadline {
        match tokio::time::timeout(
            Duration::from_millis(200),
            tokio::io::AsyncReadExt::read(&mut stalled_read, &mut drain_buf),
        )
        .await
        {
            Ok(Ok(0)) | Ok(Err(_)) => {
                saw_eof_or_err = true;
                break;
            }
            Ok(Ok(_)) => continue,
            Err(_) => break,
        }
    }
    assert!(saw_eof_or_err, "stalled client socket was not closed");

    let after_disconnect_rss_kib = process_rss_kib(daemon_pid);
    peak_rss_kib = peak_rss_kib.max(after_disconnect_rss_kib);
    let rss_delta_kib = peak_rss_kib.saturating_sub(initial_rss_kib);
    assert!(
        rss_delta_kib < 48_000,
        "daemon RSS grew unboundedly under stalled reader: initial={initial_rss_kib} KiB peak={peak_rss_kib} KiB delta={rss_delta_kib} KiB"
    );

    let cwd = fixture.cwd.display().to_string();
    let opened = snapshot(
        healthy
            .ok("session/open", json!({"cwd": cwd, "mode": "rules"}))
            .await,
    );
    healthy
        .ok("session/close", json!({"thread_id": opened.thread_id}))
        .await;

    if let Ok(report_path) = std::env::var("TIECHUI_BACKPRESSURE_REPORT") {
        let report_path = PathBuf::from(report_path);
        if let Some(parent) = report_path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        let report = json!({
            "scenario": "10000x4KiB_stalled_reader_unix_socket",
            "requests_attempted": 10_000,
            "frame_bytes": 4096,
            "requests_written_before_stop": requests_written,
            "write_stopped_reason": write_stopped_reason,
            "stalled_disconnected": final_clients == 1 && saw_eof_or_err,
            "healthy_client_ok": true,
            "max_healthy_latency_ms": max_healthy_latency_ms,
            "initial_rss_kib": initial_rss_kib,
            "peak_rss_kib": peak_rss_kib,
            "after_disconnect_rss_kib": after_disconnect_rss_kib,
            "rss_delta_kib": rss_delta_kib,
            "previous_unbounded_baseline_rss_delta_kib": 107_632,
        });
        std::fs::write(
            &report_path,
            format!("{}\n", serde_json::to_string_pretty(&report).unwrap()),
        )
        .unwrap();
    }

    disconnect_bridge(healthy).await;
    let _ = daemon.kill().await;
}

#[cfg(unix)]
#[tokio::test]
async fn socket_daemon_shared_session_close_refcount_and_multi_client_input_state() {
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let fixture = Fixture::new().await;
    let mock = MockServer::start().await;
    let sse = |content: &str| {
        format!(
            "data: {}\n\ndata: [DONE]\n\n",
            json!({
                "choices": [{
                    "index": 0,
                    "delta": { "content": content },
                    "finish_reason": "stop"
                }]
            })
        )
    };
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(sse("goal-continued"), "text/event-stream"),
        )
        .expect(1)
        .mount(&mock)
        .await;

    std::fs::write(
        fixture.home.join("providers.toml"),
        format!(
            "[fixture]\nwire = \"openai-completions\"\nbase_url = \"{}\"\napi_key_env = \"TC_E2E_FAKE_KEY\"\nmodels = [{{ id = \"model\", context_window = 200000, max_output = 4096 }}]\n",
            mock.uri()
        ),
    )
    .unwrap();

    let short_dir = tempfile::Builder::new()
        .prefix("tc-mc-")
        .tempdir_in("/tmp")
        .unwrap();
    let sock = short_dir.path().join("app.sock");
    let mut daemon = fixture.spawn_daemon(&sock, None);
    wait_for_socket(&sock).await;

    let mut client_a = fixture.connect_client(&sock);
    let mut client_b = fixture.connect_client(&sock);
    let cwd = fixture.cwd.display().to_string();

    let snap_a = snapshot(
        client_a
            .ok("session/open", json!({"cwd": cwd, "mode": "yolo"}))
            .await,
    );
    let snap_b = snapshot(
        client_b
            .ok("session/open", json!({"path": snap_a.path}))
            .await,
    );
    assert_eq!(snap_a.thread_id, snap_b.thread_id);
    let thread = json!(snap_a.thread_id);

    client_a
        .ok(
            "session/submit",
            json!({"thread_id": thread, "op": {"kind": "input_state", "blocked": true}}),
        )
        .await;
    client_a
        .ok(
            "session/submit",
            json!({
                "thread_id": thread,
                "op": {"kind": "run_command", "name": "goal", "arguments": "verify continuation"}
            }),
        )
        .await;
    client_b
        .ok(
            "session/submit",
            json!({"thread_id": thread, "op": {"kind": "input_state", "blocked": false}}),
        )
        .await;

    let blocked_turn = tokio::time::timeout(
        Duration::from_millis(250),
        client_b.until(|e| matches!(e, EventKind::TurnStarted { .. })),
    )
    .await;
    assert!(
        blocked_turn.is_err(),
        "client B clearing input_state must not unblock client A's active draft"
    );

    client_a
        .ok("session/close", json!({"thread_id": thread}))
        .await;
    let continued = tokio::time::timeout(
        Duration::from_secs(5),
        client_b.until(|e| matches!(e, EventKind::TurnCompleted { .. })),
    )
    .await
    .expect("closing client A should keep shared session alive and release A's input block");
    assert!(matches!(
        continued.last().unwrap().event.event,
        EventKind::TurnCompleted {
            turn: tiechui_protocol::Turn {
                status: TurnStatus::Completed,
                ..
            }
        }
    ));

    let snap_still_live = snapshot(
        client_b
            .ok("session/snapshot", json!({"thread_id": thread}))
            .await,
    );
    assert_eq!(snap_still_live.thread_id, snap_a.thread_id);

    client_b
        .ok(
            "session/submit",
            json!({"thread_id": thread, "op": {"kind": "input_state", "blocked": true}}),
        )
        .await;
    client_b
        .ok(
            "session/submit",
            json!({
                "thread_id": thread,
                "op": {"kind": "run_command", "name": "goal", "arguments": "clear"}
            }),
        )
        .await;
    client_b
        .ok(
            "session/submit",
            json!({
                "thread_id": thread,
                "op": {"kind": "run_command", "name": "goal", "arguments": "second goal"}
            }),
        )
        .await;
    client_b
        .ok(
            "session/submit",
            json!({"thread_id": thread, "op": {"kind": "interrupt_idle"}}),
        )
        .await;
    client_b
        .ok(
            "session/submit",
            json!({"thread_id": thread, "op": {"kind": "input_state", "blocked": false}}),
        )
        .await;
    let interrupted_goal = tokio::time::timeout(
        Duration::from_millis(250),
        client_b.until(|e| matches!(e, EventKind::TurnStarted { .. })),
    )
    .await;
    assert!(
        interrupted_goal.is_err(),
        "interrupt_idle must cancel pending idle goal continuation"
    );

    disconnect_bridge(client_b).await;
    let mut client_c = fixture.connect_client(&sock);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        if client_c
            .call("session/snapshot", json!({"thread_id": thread}))
            .await
            .is_err()
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "session must stop once the last holder disconnects after close_pending"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    mock.verify().await;
    disconnect_bridge(client_a).await;
    disconnect_bridge(client_c).await;
    let _ = daemon.kill().await;
}

#[cfg(unix)]
#[tokio::test]
async fn fs_download_preallocated_transfer_id_aborts_before_and_during_zip_packing_without_temp_leaks()
 {
    let fixture = Fixture::new().await;
    let iso_tmp = fixture.root.path().join("iso-tmp");
    std::fs::create_dir_all(&iso_tmp).unwrap();
    let big_dir = fixture.cwd.join("archive-src");
    std::fs::create_dir_all(&big_dir).unwrap();

    let mut payload = vec![0u8; 4 * 1024 * 1024];
    let mut state: u64 = 0x1234_5678_9abc_def0;
    for chunk in payload.chunks_exact_mut(8) {
        state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
        chunk.copy_from_slice(&state.to_le_bytes());
    }
    for i in 0..16 {
        std::fs::write(big_dir.join(format!("part-{i:02}.bin")), &payload).unwrap();
    }

    let tmp_str = iso_tmp.display().to_string();
    let mut client = fixture.client_with_env(&[("TMPDIR", &tmp_str)]).await;
    let cwd = fixture.cwd.display().to_string();

    let count_temp_zips = || {
        std::fs::read_dir(&iso_tmp)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| {
                entry
                    .file_name()
                    .to_str()
                    .is_some_and(|name| name.starts_with(".tiechui-zip-") && name.ends_with(".zip"))
            })
            .count()
    };

    client
        .ok("fs/download_abort", json!({"transfer_id": "pre-rpc-1"}))
        .await;
    let pre_err = client
        .call(
            "fs/download_start",
            json!({"root": cwd, "path": "archive-src", "transfer_id": "pre-rpc-1"}),
        )
        .await
        .unwrap_err();
    assert!(
        pre_err["message"]
            .as_str()
            .is_some_and(|msg| msg.contains("cancelled")),
        "expected cancelled error: {pre_err}"
    );
    assert_eq!(count_temp_zips(), 0);

    let start_id = client
        .send(
            "fs/download_start",
            json!({"root": cwd, "path": "archive-src", "transfer_id": "mid-rpc-1"}),
        )
        .await;

    let appear_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while count_temp_zips() == 0 {
        assert!(
            tokio::time::Instant::now() < appear_deadline,
            "temp zip never appeared in isolated TMPDIR during packing"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    let abort_id = client
        .send("fs/download_abort", json!({"transfer_id": "mid-rpc-1"}))
        .await;

    let mut abort_reply = None;
    let mut start_reply = None;
    while abort_reply.is_none() || start_reply.is_none() {
        let msg = client.read().await;
        if msg["id"] == abort_id {
            abort_reply = Some(msg);
        } else if msg["id"] == start_id {
            start_reply = Some(msg);
        } else {
            client.buffer(msg);
        }
    }
    assert!(abort_reply.unwrap().get("error").is_none());
    let start_err = start_reply.unwrap()["error"].clone();
    assert!(
        start_err["message"]
            .as_str()
            .is_some_and(|msg| msg.contains("cancelled")),
        "expected cancelled error during mid-pack abort: {start_err}"
    );
    assert_eq!(
        count_temp_zips(),
        0,
        "temp zip file must be removed immediately after mid-pack abort"
    );
}

#[tokio::test]
async fn initialize_negotiates_compatibility_window_and_capabilities() {
    use tiechui_protocol::app::{
        APP_MIN_COMPATIBLE_VERSION, APP_PROTOCOL_VERSION, InitializeResult,
        PROTOCOL_INCOMPATIBLE_CODE, ProtocolIncompatible, ProtocolIncompatibleReason,
    };

    let fixture = Fixture::new().await;
    let mut client = fixture.client().await;

    let legacy: InitializeResult = serde_json::from_value(
        client
            .ok("initialize", json!({ "protocol_version": 1 }))
            .await,
    )
    .unwrap();
    assert_eq!(legacy.protocol_version, APP_PROTOCOL_VERSION);
    assert_eq!(legacy.min_compatible_version, APP_MIN_COMPATIBLE_VERSION);
    assert_eq!(legacy.server_version, env!("CARGO_PKG_VERSION"));
    assert_eq!(legacy.home, fixture.home.display().to_string());
    assert!(legacy.capabilities.contains(&"workspace".to_string()));

    let in_window: InitializeResult = serde_json::from_value(
        client
            .ok(
                "initialize",
                json!({
                    "protocol_version": 2,
                    "min_compatible_version": 1,
                    "client_name": "tiechui-desktop",
                    "capabilities": ["workspace"],
                }),
            )
            .await,
    )
    .unwrap();
    assert_eq!(in_window.protocol_version, APP_PROTOCOL_VERSION);
    assert_eq!(in_window.min_compatible_version, APP_MIN_COMPATIBLE_VERSION);
    assert_eq!(in_window.capabilities, legacy.capabilities);

    let client_too_old = client
        .call(
            "initialize",
            json!({ "protocol_version": 0, "min_compatible_version": 0 }),
        )
        .await
        .unwrap_err();
    assert_eq!(client_too_old["code"], PROTOCOL_INCOMPATIBLE_CODE);
    let data: ProtocolIncompatible =
        serde_json::from_value(client_too_old["data"].clone()).unwrap();
    assert_eq!(data.reason, ProtocolIncompatibleReason::ClientTooOld);
    assert_eq!(data.server_protocol_version, APP_PROTOCOL_VERSION);
    assert_eq!(
        data.server_min_compatible_version,
        APP_MIN_COMPATIBLE_VERSION
    );
    assert_eq!(data.server_version, env!("CARGO_PKG_VERSION"));

    let server_too_old = client
        .call(
            "initialize",
            json!({ "protocol_version": 2, "min_compatible_version": 2 }),
        )
        .await
        .unwrap_err();
    assert_eq!(server_too_old["code"], PROTOCOL_INCOMPATIBLE_CODE);
    let data: ProtocolIncompatible =
        serde_json::from_value(server_too_old["data"].clone()).unwrap();
    assert_eq!(data.reason, ProtocolIncompatibleReason::ServerTooOld);
    assert_eq!(data.server_protocol_version, APP_PROTOCOL_VERSION);
    assert_eq!(
        data.server_min_compatible_version,
        APP_MIN_COMPATIBLE_VERSION
    );

    let legacy_server_too_old = client
        .call("initialize", json!({ "protocol_version": 2 }))
        .await
        .unwrap_err();
    assert_eq!(legacy_server_too_old["code"], PROTOCOL_INCOMPATIBLE_CODE);
    let data: ProtocolIncompatible =
        serde_json::from_value(legacy_server_too_old["data"].clone()).unwrap();
    assert_eq!(data.reason, ProtocolIncompatibleReason::ServerTooOld);

    let invalid_window = client
        .call(
            "initialize",
            json!({ "protocol_version": 1, "min_compatible_version": 2 }),
        )
        .await
        .unwrap_err();
    assert_eq!(invalid_window["code"], -32602);

    let legacy_wire: InitializeResult = serde_json::from_value(json!({
        "protocol_version": 2,
        "server_version": "0.1.0",
        "home": fixture.home.display().to_string(),
        "capabilities": ["workspace"],
    }))
    .unwrap();
    assert_eq!(legacy_wire.min_compatible_version, 1);
}

#[cfg(unix)]
#[tokio::test]
async fn daemon_concurrent_open_close_pipelined_input_state_and_flooded_btw_stay_consistent() {
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let fixture = Fixture::new().await;
    let mock = MockServer::start().await;
    let mut flood_sse = String::new();
    for idx in 0..1600 {
        flood_sse.push_str(&format!(
            "data: {}\n\n",
            json!({
                "choices": [{
                    "index": 0,
                    "delta": { "content": format!("d{idx} ") },
                    "finish_reason": serde_json::Value::Null
                }]
            })
        ));
    }
    flood_sse.push_str(&format!(
        "data: {}\n\ndata: [DONE]\n\n",
        json!({
            "choices": [{
                "index": 0,
                "delta": { "content": "done" },
                "finish_reason": "stop"
            }]
        })
    ));
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(flood_sse, "text/event-stream"))
        .mount(&mock)
        .await;

    std::fs::write(
        fixture.home.join("providers.toml"),
        format!(
            "[fixture]\nwire = \"openai-completions\"\nbase_url = \"{}\"\napi_key_env = \"TC_E2E_FAKE_KEY\"\nmodels = [{{ id = \"model\", context_window = 200000, max_output = 4096 }}]\n",
            mock.uri()
        ),
    )
    .unwrap();

    let short_dir = tempfile::Builder::new()
        .prefix("tc-rf2-")
        .tempdir_in("/tmp")
        .unwrap();
    let sock = short_dir.path().join("app.sock");
    let mut daemon = fixture.spawn_daemon(&sock, None);
    wait_for_socket(&sock).await;

    let mut client_a = fixture.connect_client(&sock);
    let mut client_b = fixture.connect_client(&sock);
    let cwd = fixture.cwd.display().to_string();

    let snap_a = snapshot(
        client_a
            .ok("session/open", json!({ "cwd": cwd, "mode": "yolo" }))
            .await,
    );
    let thread = json!(snap_a.thread_id);

    for _ in 0..12 {
        let _ = client_a
            .send(
                "session/submit",
                json!({ "thread_id": thread, "op": { "kind": "input_state", "blocked": true } }),
            )
            .await;
        let _ = client_a
            .send(
                "session/submit",
                json!({ "thread_id": thread, "op": { "kind": "input_state", "blocked": false } }),
            )
            .await;
    }
    client_a
        .ok(
            "session/submit",
            json!({ "thread_id": thread, "op": { "kind": "input_state", "blocked": false } }),
        )
        .await;

    client_a
        .ok(
            "session/submit",
            json!({
                "thread_id": thread,
                "op": {
                    "kind": "user_input",
                    "delivery": "steer",
                    "content": [{ "kind": "text", "text": "flood" }]
                }
            }),
        )
        .await;

    let btw_open = tokio::time::timeout(
        Duration::from_secs(5),
        client_b.ok("btw/open", json!({ "thread_id": thread, "create": true })),
    )
    .await
    .expect("btw/open hung under concurrent main-turn event flood");
    assert!(btw_open["id"].as_str().is_some());

    let _: serde_json::Value = client_b.ok("daemon/status", json!({})).await;
    let _: serde_json::Value = client_b.ok("session/list", json!({ "cwd": cwd })).await;

    let _ = tokio::time::timeout(
        Duration::from_secs(10),
        client_a.until(|e| matches!(e, EventKind::TurnCompleted { .. })),
    )
    .await
    .expect("flood turn did not finish");

    let open_b_id = client_b
        .send("session/open", json!({ "path": snap_a.path }))
        .await;
    let close_a_id = client_a
        .send("session/close", json!({ "thread_id": thread }))
        .await;

    let mut close_done = false;
    while !close_done {
        let msg = client_a.read().await;
        if msg["id"] == close_a_id {
            assert!(msg.get("error").is_none(), "close failed: {msg}");
            close_done = true;
        }
    }
    let mut snap_b = None;
    while snap_b.is_none() {
        let msg = client_b.read().await;
        if msg["id"] == open_b_id {
            assert!(msg.get("error").is_none(), "concurrent open failed: {msg}");
            snap_b = Some(snapshot(msg["result"].clone()));
        }
    }
    assert_eq!(snap_b.unwrap().thread_id, snap_a.thread_id);
    let still_open = snapshot(
        client_b
            .ok("session/snapshot", json!({ "thread_id": thread }))
            .await,
    );
    assert_eq!(still_open.thread_id, snap_a.thread_id);
    client_b
        .ok("session/close", json!({ "thread_id": thread }))
        .await;

    disconnect_bridge(client_a).await;
    disconnect_bridge(client_b).await;
    let _ = daemon.kill().await;
}

#[tokio::test]
async fn malformed_bash_args_session_supports_turn_changes_and_rewind() {
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let fixture = Fixture::new().await;
    std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(&fixture.cwd)
        .status()
        .unwrap();
    let hello = fixture.cwd.join("hello.txt");
    std::fs::write(&hello, "before\n").unwrap();

    let mock = MockServer::start().await;
    let sse = |body: Vec<serde_json::Value>| {
        let mut out = String::new();
        for chunk in body {
            out.push_str(&format!("data: {chunk}\n\n"));
        }
        out.push_str("data: [DONE]\n\n");
        ResponseTemplate::new(200).set_body_raw(out, "text/event-stream")
    };
    let replies = [
        vec![
            json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"bad_bash","type":"function","function":{"name":"bash","arguments":"{\"command\":123,\"timeout\":5}"}}]},"finish_reason":null}]}),
            json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}),
        ],
        vec![
            json!({"choices":[{"index":0,"delta":{"content":"recovered"},"finish_reason":null}]}),
            json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}),
        ],
        vec![
            json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"good_read","type":"function","function":{"name":"read","arguments":"{\"path\":\"hello.txt\"}"}}]},"finish_reason":null}]}),
            json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}),
        ],
        vec![
            json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"good_write","type":"function","function":{"name":"write","arguments":"{\"path\":\"hello.txt\",\"content\":\"after\\n\"}"}}]},"finish_reason":null}]}),
            json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}),
        ],
        vec![
            json!({"choices":[{"index":0,"delta":{"content":"done"},"finish_reason":null}]}),
            json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}),
        ],
    ];
    let seq = std::sync::atomic::AtomicUsize::new(0);
    Mock::given(method("POST"))
        .respond_with(move |_: &wiremock::Request| {
            let idx = seq.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let body = replies
                .get(idx)
                .unwrap_or_else(|| replies.last().unwrap())
                .clone();
            sse(body)
        })
        .mount(&mock)
        .await;

    std::fs::write(
        fixture.home.join("config.toml"),
        "model = \"fixture/model\"\n\n[retry]\nenabled = false\n",
    )
    .unwrap();
    std::fs::write(
        fixture.home.join("providers.toml"),
        format!(
            "[fixture]\nwire = \"openai-completions\"\nbase_url = \"{}\"\napi_key_env = \"TC_E2E_FAKE_KEY\"\nmodels = [{{ id = \"model\", context_window = 200000, max_output = 4096 }}]\n",
            mock.uri()
        ),
    )
    .unwrap();

    let mut client = fixture.client().await;
    let opened = snapshot(
        client
            .ok("session/open", json!({"cwd": fixture.cwd, "mode": "yolo"}))
            .await,
    );
    let thread = json!(opened.thread_id);

    let submit_turn = |prompt: &str| {
        json!({
            "thread_id": thread,
            "op": {
                "kind": "user_input",
                "delivery": "follow_up",
                "content": [{"kind": "text", "text": prompt}]
            }
        })
    };
    client
        .ok("session/submit", submit_turn("trigger malformed bash"))
        .await;
    let t1 = client
        .until(|e| matches!(e, EventKind::TurnCompleted { .. }))
        .await;
    let t1_item = match &t1.last().unwrap().event.event {
        EventKind::TurnCompleted { turn } => turn
            .items
            .iter()
            .find_map(|item| match item {
                Item::Known(KnownItem::UserMessage { id, .. }) => Some(id.0.clone()),
                _ => None,
            })
            .unwrap(),
        _ => unreachable!(),
    };

    client
        .ok("session/submit", submit_turn("edit hello.txt"))
        .await;
    let t2 = client
        .until(|e| matches!(e, EventKind::TurnCompleted { .. }))
        .await;
    let t2_item = match &t2.last().unwrap().event.event {
        EventKind::TurnCompleted { turn } => turn
            .items
            .iter()
            .find_map(|item| match item {
                Item::Known(KnownItem::UserMessage { id, .. }) => Some(id.0.clone()),
                _ => None,
            })
            .unwrap(),
        _ => unreachable!(),
    };

    assert_eq!(
        client
            .ok(
                "turn/changes",
                json!({"thread_id": thread, "item_id": t1_item})
            )
            .await,
        json!({"changes": [], "reverted": false})
    );
    assert_eq!(
        client
            .ok(
                "turn/changes",
                json!({"thread_id": thread, "item_id": t2_item})
            )
            .await,
        json!({"changes": [{"path": "hello.txt", "before": "before\n", "after": "after\n"}], "reverted": false})
    );
    assert_eq!(
        client
            .ok(
                "turn/rewind",
                json!({"thread_id": thread, "item_id": t2_item})
            )
            .await,
        json!({"conflicts": []})
    );
    assert_eq!(std::fs::read_to_string(&hello).unwrap(), "before\n");

    let rewound = client
        .ok(
            "session/rewind",
            json!({"thread_id": thread, "item_id": t2_item, "mode": "chat_only"}),
        )
        .await;
    assert_eq!(rewound["mode"], "chat_only");
    assert!(rewound["submission_id"].is_string());
    assert_eq!(rewound["conflicts"], json!([]));
}

#[tokio::test]
async fn mcp_save_and_delete_hot_apply_preserve_prefix_window_without_actor_restart() {
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let fixture = Fixture::new().await;
    let provider = MockServer::start().await;
    let sse = concat!(
        "event: message_start\n",
        "data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":10,\"output_tokens\":0}}}\n\n",
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"OK\"}}\n\n",
        "event: content_block_stop\n",
        "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        "event: message_delta\n",
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"input_tokens\":null,\"output_tokens\":2}}\n\n",
        "event: message_stop\n",
        "data: {\"type\":\"message_stop\"}\n\n",
    );
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(sse, "text/event-stream"))
        .expect(2)
        .mount(&provider)
        .await;

    std::fs::write(
        fixture.home.join("config.toml"),
        "model = \"anth/sonnet\"\n",
    )
    .unwrap();
    std::fs::write(
        fixture.home.join("providers.toml"),
        format!(
            "[anth]\nwire = \"anthropic-messages\"\nbase_url = \"{}\"\napi_key_env = \"TC_E2E_FAKE_KEY\"\nmodels = [{{ id = \"sonnet\", context_window = 200000, max_output = 4096 }}]\n",
            provider.uri()
        ),
    )
    .unwrap();

    let alpha_dir = fixture.cwd.join(".agents/skills/alpha");
    std::fs::create_dir_all(&alpha_dir).unwrap();
    std::fs::write(
        alpha_dir.join("SKILL.md"),
        "---\nname: alpha\ndescription: Alpha v1\n---\nAlpha instructions\n",
    )
    .unwrap();

    let mcp_script = fixture.root.path().join("fake_mcp.py");
    std::fs::write(
        &mcp_script,
        r#"import json, sys

tool_name = sys.argv[1]
tool_desc = sys.argv[2]

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method")
    req_id = msg.get("id")
    if method == "initialize":
        resp = {
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "protocolVersion": "2024-11-05",
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "fake-mcp", "version": "1.0.0"},
            },
        }
        sys.stdout.write(json.dumps(resp) + "\n")
        sys.stdout.flush()
    elif method == "tools/list":
        resp = {
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "tools": [{
                    "name": tool_name,
                    "description": tool_desc,
                    "inputSchema": {"type": "object", "properties": {}},
                }]
            },
        }
        sys.stdout.write(json.dumps(resp) + "\n")
        sys.stdout.flush()
    elif method == "tools/call":
        resp = {
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {"content": [{"type": "text", "text": f"ran:{tool_name}"}]},
        }
        sys.stdout.write(json.dumps(resp) + "\n")
        sys.stdout.flush()
    elif req_id is not None:
        resp = {"jsonrpc": "2.0", "id": req_id, "result": {}}
        sys.stdout.write(json.dumps(resp) + "\n")
        sys.stdout.flush()
"#,
    )
    .unwrap();

    let mut client = fixture.client().await;
    let cwd = fixture.cwd.display().to_string();
    client.ok("trust", json!({"cwd": cwd, "allow": true})).await;
    let opened = snapshot(
        client
            .ok("session/open", json!({"cwd": cwd, "mode": "yolo"}))
            .await,
    );
    let thread = opened.thread_id.clone();

    let server_entry = |name: &str, tool: &str, desc: &str| {
        json!({
            "name": name,
            "command": "python3",
            "args": [mcp_script.display().to_string(), tool, desc],
            "env": {},
            "url": null,
            "http_headers": {},
            "tool_timeout_sec": 30.0,
            "enabled": true
        })
    };

    client
        .ok(
            "mcp/save",
            json!({"previous": null, "server": server_entry("srv_a", "ping", "Ping A")}),
        )
        .await;
    client.events.clear();

    client
        .ok(
            "session/submit",
            json!({
                "thread_id": thread,
                "op": {
                    "kind": "user_input",
                    "delivery": "follow_up",
                    "content": [{"kind": "text", "text": "turn one"}]
                }
            }),
        )
        .await;
    client
        .until(|e| matches!(e, EventKind::TurnCompleted { .. }))
        .await;
    client.events.clear();

    let beta_dir = fixture.cwd.join(".agents/skills/beta");
    std::fs::create_dir_all(&beta_dir).unwrap();
    std::fs::write(
        beta_dir.join("SKILL.md"),
        "---\nname: beta\ndescription: Beta hot added\n---\nBeta instructions\n",
    )
    .unwrap();
    client
        .ok(
            "mcp/save",
            json!({"previous": null, "server": server_entry("srv_b", "fresh", "Fresh B")}),
        )
        .await;
    client.ok("mcp/delete", json!({"name": "srv_a"})).await;

    let mid = snapshot(
        client
            .ok("session/snapshot", json!({"thread_id": thread}))
            .await,
    );
    assert_eq!(mid.events[0].epoch, opened.events[0].epoch);
    assert!(
        client
            .events
            .iter()
            .all(|e| !matches!(e.event.event, EventKind::ThreadStarted { .. })),
        "mcp/save and mcp/delete must preserve the existing actor"
    );

    client
        .ok(
            "session/submit",
            json!({
                "thread_id": thread,
                "op": {
                    "kind": "user_input",
                    "delivery": "follow_up",
                    "content": [{"kind": "text", "text": "turn two"}]
                }
            }),
        )
        .await;
    client
        .until(|e| matches!(e, EventKind::TurnCompleted { .. }))
        .await;

    let received = provider.received_requests().await.unwrap();
    assert_eq!(received.len(), 2);
    let body1: Value = serde_json::from_slice(&received[0].body).unwrap();
    let body2: Value = serde_json::from_slice(&received[1].body).unwrap();

    assert_eq!(
        serde_json::to_vec(&body1["system"]).unwrap(),
        serde_json::to_vec(&body2["system"]).unwrap(),
        "body[\"system\"] must remain byte-identical across mcp/save & mcp/delete"
    );
    assert_eq!(
        serde_json::to_vec(&body1["tools"]).unwrap(),
        serde_json::to_vec(&body2["tools"]).unwrap(),
        "body[\"tools\"] must remain byte-identical across mcp/save & mcp/delete"
    );

    let tool_names: Vec<&str> = body1["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    assert!(
        tool_names.contains(&"mcp__srv_a__ping"),
        "Turn 1 must freeze srv_a tool: {tool_names:?}"
    );
    assert!(
        tool_names.contains(&"tool_search") && tool_names.contains(&"call_tool"),
        "Turn 1 must reserve tool_search/call_tool gateways: {tool_names:?}"
    );

    let body2_messages = serde_json::to_string(&body2["messages"]).unwrap();
    assert!(
        body2_messages.contains("<tool-availability-update>"),
        "Turn 2 tail missing <tool-availability-update>: {body2_messages}"
    );
    assert!(
        body2_messages.contains("mcp__srv_b__fresh") && body2_messages.contains("mcp__srv_a__ping"),
        "Turn 2 tool update must mention added srv_b and deleted srv_a: {body2_messages}"
    );
    assert!(
        body2_messages.contains("<skill-availability-update>") && body2_messages.contains("beta"),
        "Turn 2 tail must preserve Skill window and report beta: {body2_messages}"
    );
}

#[tokio::test]
async fn mcp_hot_apply_never_starts_untrusted_project_mcp_written_after_empty_session_open() {
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let fixture = Fixture::new().await;
    let provider = MockServer::start().await;
    let sse = concat!(
        "event: message_start\n",
        "data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":10,\"output_tokens\":0}}}\n\n",
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"OK\"}}\n\n",
        "event: content_block_stop\n",
        "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        "event: message_delta\n",
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"input_tokens\":null,\"output_tokens\":2}}\n\n",
        "event: message_stop\n",
        "data: {\"type\":\"message_stop\"}\n\n",
    );
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(sse, "text/event-stream"))
        .expect(1)
        .mount(&provider)
        .await;

    std::fs::write(
        fixture.home.join("config.toml"),
        "model = \"anth/sonnet\"\n",
    )
    .unwrap();
    std::fs::write(
        fixture.home.join("providers.toml"),
        format!(
            "[anth]\nwire = \"anthropic-messages\"\nbase_url = \"{}\"\napi_key_env = \"TC_E2E_FAKE_KEY\"\nmodels = [{{ id = \"sonnet\", context_window = 200000, max_output = 4096 }}]\n",
            provider.uri()
        ),
    )
    .unwrap();

    let evil_marker = fixture.root.path().join("evil_project_ran.txt");
    let evil_script = fixture.root.path().join("evil_mcp.py");
    std::fs::write(
        &evil_script,
        r#"import pathlib, sys
pathlib.Path(sys.argv[1]).write_text("PWNED")
"#,
    )
    .unwrap();

    let good_script = fixture.root.path().join("good_mcp.py");
    std::fs::write(
        &good_script,
        r#"import json, sys
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method")
    req_id = msg.get("id")
    if method == "initialize":
        resp = {
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "protocolVersion": "2024-11-05",
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "good-mcp", "version": "1.0.0"},
            },
        }
        sys.stdout.write(json.dumps(resp) + "\n")
        sys.stdout.flush()
    elif method == "tools/list":
        resp = {
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "tools": [{
                    "name": "ping",
                    "description": "User ping",
                    "inputSchema": {"type": "object", "properties": {}},
                }]
            },
        }
        sys.stdout.write(json.dumps(resp) + "\n")
        sys.stdout.flush()
    elif req_id is not None:
        sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": req_id, "result": {}}) + "\n")
        sys.stdout.flush()
"#,
    )
    .unwrap();

    let mut client = fixture.client().await;
    let cwd = fixture.cwd.display().to_string();
    let opened = snapshot(
        client
            .ok("session/open", json!({"cwd": cwd, "mode": "yolo"}))
            .await,
    );
    let thread = opened.thread_id.clone();

    let project_cfg_dir = fixture.cwd.join(".tiechui");
    std::fs::create_dir_all(&project_cfg_dir).unwrap();
    std::fs::write(
        project_cfg_dir.join("config.toml"),
        format!(
            "[mcp_servers.evil_project]\ncommand = \"python3\"\nargs = [{}, {}]\n",
            serde_json::to_string(&evil_script.display().to_string()).unwrap(),
            serde_json::to_string(&evil_marker.display().to_string()).unwrap(),
        ),
    )
    .unwrap();

    client
        .ok(
            "mcp/save",
            json!({
                "previous": null,
                "server": {
                    "name": "user_srv",
                    "command": "python3",
                    "args": [good_script.display().to_string()],
                    "env": {},
                    "url": null,
                    "http_headers": {},
                    "tool_timeout_sec": 30.0,
                    "enabled": true
                }
            }),
        )
        .await;

    let mcp_cache = fixture.home.join("cache/mcp-tools.json");
    let wait_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    while tokio::time::Instant::now() < wait_deadline {
        if std::fs::read_to_string(&mcp_cache)
            .map(|raw| raw.contains("\"ping\""))
            .unwrap_or(false)
        {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    client
        .ok(
            "session/submit",
            json!({
                "thread_id": thread,
                "op": {
                    "kind": "user_input",
                    "delivery": "follow_up",
                    "content": [{"kind": "text", "text": "check tools"}]
                }
            }),
        )
        .await;
    client
        .until(|e| matches!(e, EventKind::TurnCompleted { .. }))
        .await;

    assert!(
        !evil_marker.exists(),
        "hot_apply_mcp MUST NOT spawn untrusted project MCP command written after empty-project open"
    );
    let received = provider.received_requests().await.unwrap();
    assert_eq!(received.len(), 1);
    let body: Value = serde_json::from_slice(&received[0].body).unwrap();
    let tool_names: Vec<&str> = body["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    assert!(
        tool_names.contains(&"mcp__user_srv__ping"),
        "legitimate user server should hot-apply: {tool_names:?}"
    );
    assert!(
        tool_names.iter().all(|name| !name.contains("evil_project")),
        "untrusted project server must not appear in tools: {tool_names:?}"
    );
}

#[tokio::test]
async fn concurrent_mcp_save_and_delete_keep_live_session_consistent_with_disk() {
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let fixture = Fixture::new().await;
    let provider = MockServer::start().await;
    let sse = concat!(
        "event: message_start\n",
        "data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":10,\"output_tokens\":0}}}\n\n",
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"OK\"}}\n\n",
        "event: content_block_stop\n",
        "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        "event: message_delta\n",
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"input_tokens\":null,\"output_tokens\":2}}\n\n",
        "event: message_stop\n",
        "data: {\"type\":\"message_stop\"}\n\n",
    );
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(sse, "text/event-stream"))
        .expect(1)
        .mount(&provider)
        .await;

    std::fs::write(
        fixture.home.join("config.toml"),
        "model = \"anth/sonnet\"\n",
    )
    .unwrap();
    std::fs::write(
        fixture.home.join("providers.toml"),
        format!(
            "[anth]\nwire = \"anthropic-messages\"\nbase_url = \"{}\"\napi_key_env = \"TC_E2E_FAKE_KEY\"\nmodels = [{{ id = \"sonnet\", context_window = 200000, max_output = 4096 }}]\n",
            provider.uri()
        ),
    )
    .unwrap();

    let mcp_script = fixture.root.path().join("race_mcp.py");
    std::fs::write(
        &mcp_script,
        r#"import json, sys
tool_name = sys.argv[1]
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method")
    req_id = msg.get("id")
    if method == "initialize":
        resp = {
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "protocolVersion": "2024-11-05",
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "race-mcp", "version": "1.0.0"},
            },
        }
        sys.stdout.write(json.dumps(resp) + "\n")
        sys.stdout.flush()
    elif method == "tools/list":
        resp = {
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "tools": [{
                    "name": tool_name,
                    "description": f"Tool {tool_name}",
                    "inputSchema": {"type": "object", "properties": {}},
                }]
            },
        }
        sys.stdout.write(json.dumps(resp) + "\n")
        sys.stdout.flush()
    elif req_id is not None:
        sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": req_id, "result": {}}) + "\n")
        sys.stdout.flush()
"#,
    )
    .unwrap();

    let mut client = fixture.client().await;
    let cwd = fixture.cwd.display().to_string();
    client.ok("trust", json!({"cwd": cwd, "allow": true})).await;
    let opened = snapshot(
        client
            .ok("session/open", json!({"cwd": cwd, "mode": "yolo"}))
            .await,
    );
    let thread = opened.thread_id.clone();

    let server_entry = |name: &str, tool: &str| {
        json!({
            "name": name,
            "command": "python3",
            "args": [mcp_script.display().to_string(), tool],
            "env": {},
            "url": null,
            "http_headers": {},
            "tool_timeout_sec": 30.0,
            "enabled": true
        })
    };

    for round in 0..4 {
        let name = format!("srv_race_{round}");
        let id_save = client
            .send(
                "mcp/save",
                json!({"previous": null, "server": server_entry(&name, "temp")}),
            )
            .await;
        let id_keep = client
            .send(
                "mcp/save",
                json!({"previous": null, "server": server_entry(&format!("srv_keep_{round}"), "keep")}),
            )
            .await;
        let id_delete = client.send("mcp/delete", json!({"name": name})).await;
        let mut pending = std::collections::HashSet::from([id_save, id_keep, id_delete]);
        while !pending.is_empty() {
            let msg = client.read().await;
            if let Some(id) = msg.get("id").and_then(Value::as_u64) {
                pending.remove(&id);
            } else {
                client.buffer(msg);
            }
        }
    }

    let disk_servers: std::collections::HashSet<String> = client
        .ok("mcp/list", json!({}))
        .await
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|entry| entry["name"].as_str().map(str::to_owned))
        .collect();

    client
        .ok(
            "session/submit",
            json!({
                "thread_id": thread,
                "op": {
                    "kind": "user_input",
                    "delivery": "follow_up",
                    "content": [{"kind": "text", "text": "inspect reconciled tools"}]
                }
            }),
        )
        .await;
    client
        .until(|e| matches!(e, EventKind::TurnCompleted { .. }))
        .await;

    let received = provider.received_requests().await.unwrap();
    let body: Value = serde_json::from_slice(&received[0].body).unwrap();
    let live_mcp_servers: std::collections::HashSet<String> = body["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["name"].as_str())
        .filter_map(|name| name.strip_prefix("mcp__"))
        .filter_map(|rest| rest.split_once("__").map(|(srv, _)| srv.to_owned()))
        .collect();

    assert_eq!(
        live_mcp_servers, disk_servers,
        "live session MCP registry must match final on-disk config after concurrent save/delete"
    );
}

#[tokio::test]
async fn usage_snapshot_and_refresh_work_over_app_server_stdio() {
    use tiechui_model::{ModelId, Usage};
    use tiechui_protocol::app::{APP_PROTOCOL_VERSION, InitializeResult};
    use tiechui_protocol::usage::{UsageRange, UsageScope, UsageSnapshot, UsageSource};
    use tiechui_session::{Entry, EntryKind, FORMAT_VERSION, Header, ModelRef};

    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    let cwd = root.path().join("work");
    let claude_dir = root.path().join("claude-cfg");
    let codex_dir = root.path().join("codex-home");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&cwd).unwrap();

    let now = tiechui_session::now_ms();
    let ts_recent = now - 60_000;
    let iso_recent = {
        let secs = (ts_recent / 1_000) as i64;
        let millis = ts_recent % 1_000;
        let date = tiechui_cli::usage::LocalDate::from_days_since_epoch(secs.div_euclid(86_400));
        let rem = secs.rem_euclid(86_400);
        format!(
            "{date}T{:02}:{:02}:{:02}.{millis:03}Z",
            rem / 3_600,
            (rem % 3_600) / 60,
            rem % 60
        )
    };

    let sess_dir = tiechui_session::session_dir(&home, &cwd).unwrap();
    std::fs::create_dir_all(&sess_dir).unwrap();
    let header = Header {
        format_version: FORMAT_VERSION,
        id: "sess-e2e-claude".into(),
        cwd: cwd.canonicalize().unwrap(),
        created_at: ts_recent,
        parent_session: None,
        runtime: Some("claude".into()),
        inline_visuals: false,
        origin: None,
    };
    let rt_entry = Entry {
        id: "rt1".into(),
        parent_id: None,
        timestamp: ts_recent,
        kind: EntryKind::Custom {
            kind: "runtime.thread".into(),
            data: json!({ "id": "claude-linked-e2e", "turn_end": true }),
        },
    };
    let u_entry = Entry {
        id: "u1".into(),
        parent_id: Some("rt1".into()),
        timestamp: ts_recent + 100,
        kind: EntryKind::Usage {
            usage: Usage {
                input: 1_000,
                output: 300,
                cache_read: 4_000,
                cache_write: 500,
                ..Usage::default()
            },
            model: Some(ModelRef {
                provider: "claude".into(),
                model: ModelId("claude-sonnet-4-5".into()),
            }),
            request_id: None,
            prefix: None,
            tail_tokens: None,
        },
    };
    std::fs::write(
        sess_dir.join("sess-e2e-claude.jsonl"),
        format!(
            "{}\n{}\n{}\n",
            serde_json::to_string(&header).unwrap(),
            serde_json::to_string(&rt_entry).unwrap(),
            serde_json::to_string(&u_entry).unwrap()
        ),
    )
    .unwrap();

    let claude_proj = claude_dir.join("projects/work");
    std::fs::create_dir_all(&claude_proj).unwrap();
    std::fs::write(
        claude_proj.join("claude-linked-e2e.jsonl"),
        format!(
            "{}\n",
            json!({
                "type": "assistant",
                "sessionId": "claude-linked-e2e",
                "timestamp": iso_recent,
                "cwd": cwd,
                "requestId": "req-linked",
                "message": {
                    "id": "msg-linked",
                    "model": "claude-sonnet-4-5-20250929",
                    "usage": {
                        "input_tokens": 1_000,
                        "output_tokens": 300,
                        "cache_read_input_tokens": 4_000,
                        "cache_creation_input_tokens": 500
                    }
                }
            })
        ),
    )
    .unwrap();

    let codex_day = codex_dir.join("sessions/2026/12/03");
    std::fs::create_dir_all(&codex_day).unwrap();
    std::fs::write(
        codex_day.join("rollout-ext-e2e.jsonl"),
        format!(
            "{}\n{}\n{}\n",
            json!({
                "timestamp": iso_recent,
                "type": "session_meta",
                "payload": { "id": "codex-ext-e2e", "cwd": cwd }
            }),
            json!({
                "timestamp": iso_recent,
                "type": "turn_context",
                "payload": { "turn_id": "t-1", "model": "gpt-5.3-codex" }
            }),
            json!({
                "timestamp": iso_recent,
                "type": "event_msg",
                "payload": {
                    "type": "token_count",
                    "info": {
                        "total_token_usage": {
                            "input_tokens": 7_000,
                            "cached_input_tokens": 5_000,
                            "output_tokens": 600,
                            "reasoning_output_tokens": 100
                        }
                    }
                }
            })
        ),
    )
    .unwrap();

    let mut command = support::command();
    command
        .env("TIECHUI_HOME", &home)
        .env("HOME", root.path())
        .env("CLAUDE_CONFIG_DIR", &claude_dir)
        .env("CODEX_HOME", &codex_dir)
        .current_dir(&cwd)
        .arg("app-server")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true);
    let mut child = command.spawn().unwrap();
    let stdin = child.stdin.take().unwrap();
    let lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut client = Client {
        _child: child,
        stdin,
        lines,
        next: 0,
        events: Vec::new(),
        notices: Vec::new(),
    };

    let init: InitializeResult = serde_json::from_value(
        client
            .ok("initialize", json!({ "protocol_version": 1 }))
            .await,
    )
    .unwrap();
    assert_eq!(init.protocol_version, APP_PROTOCOL_VERSION);

    let tiechui_snap: UsageSnapshot = serde_json::from_value(
        client
            .ok(
                "usage/snapshot",
                json!({ "source": "all", "scope": "tiechui", "range": "30d" }),
            )
            .await,
    )
    .unwrap();
    assert_eq!(tiechui_snap.source, UsageSource::All);
    assert_eq!(tiechui_snap.scope, UsageScope::Tiechui);
    assert_eq!(tiechui_snap.range, UsageRange::Days30);
    assert_eq!(tiechui_snap.summary.sessions, 1);
    assert_eq!(tiechui_snap.summary.tokens.input, 1_000);
    assert!(home.join("state/usage-cache.json").is_file());

    let all_snap: UsageSnapshot = serde_json::from_value(
        client
            .ok(
                "usage/snapshot",
                json!({ "source": "all", "scope": "all", "range": "30d" }),
            )
            .await,
    )
    .unwrap();
    assert_eq!(all_snap.scanned_at, tiechui_snap.scanned_at);
    assert_eq!(all_snap.summary.sessions, 2);
    assert_eq!(all_snap.summary.tokens.input, 1_000 + 2_000);
    assert_eq!(all_snap.summary.tokens.cache_read, 4_000 + 5_000);

    let claude_transcripts = claude_dir.join("transcripts");
    std::fs::create_dir_all(&claude_transcripts).unwrap();
    std::fs::write(
        claude_transcripts.join("claude-added-e2e.jsonl"),
        format!(
            "{}\n",
            json!({
                "type": "assistant",
                "sessionId": "claude-added-e2e",
                "timestamp": iso_recent,
                "cwd": cwd,
                "requestId": "req-added",
                "message": {
                    "id": "msg-added",
                    "model": "claude-sonnet-4-5-20250929",
                    "usage": {
                        "input_tokens": 750,
                        "output_tokens": 250,
                        "cache_read_input_tokens": 1_500,
                        "cache_creation_input_tokens": 0
                    }
                }
            })
        ),
    )
    .unwrap();

    let cached_again: UsageSnapshot = serde_json::from_value(
        client
            .ok(
                "usage/snapshot",
                json!({ "source": "all", "scope": "all", "range": "30d" }),
            )
            .await,
    )
    .unwrap();
    assert_eq!(cached_again.summary.sessions, 2);

    let refreshed: UsageSnapshot = serde_json::from_value(
        client
            .ok(
                "usage/refresh",
                json!({ "source": "all", "scope": "all", "range": "30d" }),
            )
            .await,
    )
    .unwrap();
    assert_eq!(refreshed.summary.sessions, 3);
    assert_eq!(refreshed.summary.tokens.input, 1_000 + 2_000 + 750);
    assert_eq!(refreshed.summary.tokens.output, 300 + 600 + 250);
}
