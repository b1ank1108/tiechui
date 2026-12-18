use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::Command;

use tokio::sync::{mpsc, watch};
use tokio::time::advance;

use super::*;

const GH: &str = r#"#!/bin/sh
set -eu
pr='{"number":17,"title":"Docs","url":"https://github.com/acme/demo/pull/17","headRefOid":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","headRefName":"topic","isCrossRepository":false}'
case "$*" in
  'pr view 17 --repo acme/demo '*) echo "$pr" ;;
  'pr list --repo acme/demo --head topic '*) printf '[%s]\n' "$pr" ;;
  'api --method GET --paginate --slurp repos/acme/demo/actions/runs?head_sha=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa&per_page=100')
    echo "$*" >> queries
    cat runs.json ;;
  *) exit 1 ;;
esac
"#;

async fn check_runs(tracker: &mut Tracker<'_>, seconds: u64) {
    if seconds > 0 {
        assert!(tracker.next().now_or_never().is_none());
        advance(Duration::from_secs(seconds)).await;
    }
    if let Some(update) = tracker.polls.next().await {
        tracker.received(update).await;
    }
}

struct Fixture {
    server: Arc<Server>,
    live: Arc<Live>,
    _hold: tokio::sync::oneshot::Sender<()>,
}

impl Fixture {
    fn new() -> Option<Self> {
        const CHILD: &str = "TIECHUI_TEST_CI_POLLING";
        let Some(root) = std::env::var_os(CHILD).map(std::path::PathBuf::from) else {
            let dir = tempfile::tempdir().unwrap();
            let gh = dir.path().join("gh");
            fs::write(&gh, GH).unwrap();
            fs::set_permissions(&gh, fs::Permissions::from_mode(0o700)).unwrap();
            let output = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", std::thread::current().name().unwrap()])
                .env_clear()
                .env(CHILD, dir.path())
                .env("HOME", dir.path())
                .env("TIECHUI_HOME", dir.path())
                .env("PATH", format!("{}:/usr/bin:/bin", dir.path().display()))
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success() && stdout.contains("1 passed"),
                "{stdout}\n{}",
                String::from_utf8_lossy(&output.stderr)
            );
            return None;
        };

        // Tokio must not auto-advance past gh's timeout while the child process runs.
        let (hold, release) = tokio::sync::oneshot::channel::<()>();
        tokio::task::spawn_blocking(move || release.blocking_recv());
        let server = Server::new(root.clone());
        let live = Live::native_for_test(
            root.join("session.jsonl"),
            root,
            mpsc::channel(1).0,
            Default::default(),
            watch::channel(None).1,
        );
        Some(Self {
            server,
            live,
            _hold: hold,
        })
    }

    fn queries(&self) -> usize {
        fs::read_to_string(self.live.cwd.join("queries"))
            .unwrap()
            .lines()
            .count()
    }

    async fn created(&self) -> (Tracker<'_>, Turn) {
        let turn = turn(
            "create",
            "gh pr create",
            "https://github.com/acme/demo/pull/17",
        );
        let mut tracker = Tracker::new(&self.server, &self.live);
        tracker
            .observe(&EventKind::TurnCompleted { turn: turn.clone() })
            .await;
        let pr = tracker.next().await;
        tracker.received(pr).await;
        (tracker, turn)
    }
}

fn turn(id: &str, command: &str, output: &str) -> Turn {
    serde_json::from_value(json!({
        "id":id, "model":"fixture", "status":"completed", "items":[
            {"kind":"user_message", "id":id, "content":[]},
            {"kind":"tool_call", "id":format!("{id}-call"), "name":"bash", "arguments":{"command":command}},
            {"kind":"tool_result", "id":format!("{id}-result"), "call_id":format!("{id}-call"), "is_error":false,
             "output":output}
        ]
    })).unwrap()
}

#[tokio::test(start_paused = true)]
async fn ci_stops_after_an_idle_hour_and_resumes_on_reopen() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let (mut tracker, turn) = fixture.created().await;
    let runs = |status: &str, attempt: u32| {
        fs::write(
            fixture.live.cwd.join("runs.json"),
            json!([{"workflow_runs":[{
                "id":81, "run_attempt":attempt, "event":"pull_request", "status":status,
                "conclusion":(status == "completed").then_some("success"),
                "head_sha":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", "head_branch":"topic",
                "repository":{"full_name":"acme/demo"}, "pull_requests":[{"number":17}]
            }]}])
            .to_string(),
        )
        .unwrap();
    };
    runs("in_progress", 1);
    check_runs(&mut tracker, 0).await;
    check_runs(&mut tracker, 3700).await;
    runs("completed", 1);
    check_runs(&mut tracker, 30).await;
    assert_eq!(fixture.queries(), 3, "a pending run must keep polling");
    check_runs(&mut tracker, 3300).await;
    runs("completed", 2);
    check_runs(&mut tracker, 300).await;
    check_runs(&mut tracker, 3300).await;
    check_runs(&mut tracker, 300).await;
    assert_eq!(fixture.queries(), 7, "a new attempt resets the idle hour");
    runs("completed", 3);
    check_runs(&mut tracker, 3600).await;
    assert_eq!(
        fixture.queries(),
        7,
        "no actions/runs query after an idle hour"
    );

    let mut reopened = Tracker::new(&fixture.server, &fixture.live);
    reopened
        .observe(&EventKind::ThreadStarted {
            thread: Thread {
                id: fixture.live.thread_id.clone(),
                epoch: SessionEpoch(1),
                turns: vec![turn],
            },
            replay: false,
        })
        .await;
    check_runs(&mut reopened, 0).await;
    assert_eq!(fixture.queries(), 8);
    let attempts: Vec<_> = lock(&fixture.live.projection)
        .github
        .iter()
        .filter_map(|event| match &event.event {
            EventKind::Extension { name, data } if name == CI_RESULT_EVENT => {
                data["run_attempt"].as_u64()
            }
            _ => None,
        })
        .collect();
    assert_eq!(attempts, [1, 2, 3]);
}

#[tokio::test(start_paused = true)]
async fn ci_stops_for_an_empty_repository_and_resumes_on_a_new_push() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let (mut tracker, created) = fixture.created().await;
    fs::write(
        fixture.live.cwd.join("runs.json"),
        r#"[{"workflow_runs":[]}]"#,
    )
    .unwrap();
    check_runs(&mut tracker, 0).await;
    check_runs(&mut tracker, 3600).await;
    check_runs(&mut tracker, 3600).await;
    assert_eq!(fixture.queries(), 2, "an empty batch also expires");

    tracker
        .observe(&EventKind::TurnCompleted { turn: created })
        .await;
    check_runs(&mut tracker, 0).await;
    assert_eq!(fixture.queries(), 2, "replay must not wake the poller");

    let push = turn(
        "push",
        "git push origin topic",
        "To github.com:acme/demo.git\n   1111111..aaaaaaa topic -> topic",
    );
    tracker
        .observe(&EventKind::TurnCompleted { turn: push })
        .await;
    let pr = tracker.next().await;
    tracker.received(pr).await;
    check_runs(&mut tracker, 0).await;
    assert_eq!(
        fixture.queries(),
        3,
        "the push restarts tracking for the PR"
    );
}
