use super::*;
use tiechui_protocol::Event;

fn ci_result(event: &EventKind) -> Option<&Value> {
    match event {
        EventKind::Extension { name, data } if name == "tiechui.github.ci_result" => Some(data),
        _ => None,
    }
}

async fn next_ci(client: &mut Client) -> Value {
    let events = tokio::time::timeout(
        std::time::Duration::from_secs(12),
        client.until(|event| ci_result(event).is_some()),
    )
    .await
    .expect("no CI result for a linked pull request");
    ci_result(&events.last().unwrap().event.event)
        .unwrap()
        .clone()
}

#[tokio::test]
async fn a_combined_git_command_verifies_the_reported_push_before_tracking_ci() {
    let fixture = Fixture::new();
    fixture.script(json!({"turns":[{"steps":[
        {"op":"command","command":"git add guide && git commit -m docs && git push --force-with-lease origin HEAD:review",
            "output":"[docs bbbbbbb] docs\nTo github.com:docs/site.git\n + aaaaaaa...bbbbbbb HEAD -> review (forced update)"},
        {"op":"command","command":"echo 'git push origin bad'","output":"To github.com:docs/site.git\n  1111111..2222222 HEAD -> bad"}
    ]}]}));
    let path = support::github_path(
        fixture.root.path(),
        r#"
case "$*" in
  'pr list --repo docs/site --head review --state open '*)
echo '[{"number":34,"title":"Docs","url":"https://github.com/docs/site/pull/34","headRefOid":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","headRefName":"review","isCrossRepository":false,"additions":1,"deletions":0}]' ;;
  'api --method GET --paginate --slurp repos/docs/site/actions/runs?head_sha=bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb&per_page=100')
echo '[{"workflow_runs":[{"id":34,"run_attempt":1,"event":"push","head_branch":"review","head_sha":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","repository":{"full_name":"docs/site"},"pull_requests":[],"status":"completed","conclusion":"success"}]}]' ;;
  *) exit 2 ;;
esac
"#,
    );
    let mut client = fixture.client_on_path(path).await;
    let session = open_fake(&mut client, &fixture).await;
    submit_and_wait_for_pr(&mut client, &session, 34).await;
    let result = next_ci(&mut client).await;
    assert_eq!(result["repo"], "docs/site");
    assert_eq!(
        result["head_sha"],
        "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
    );
    let log = std::fs::read_to_string(fixture.root.path().join("gh-queries")).unwrap();
    assert!(!log.contains("bad"), "{log}");
}

#[tokio::test]
async fn a_late_creation_lookup_and_push_share_one_terminal_history_for_the_same_head() {
    let fixture = Fixture::new();
    let root = fixture.root.path();
    fixture.script(json!({"turns":[{"steps":[
        {"op":"command","command":"gh pr create","output":"https://github.com/acme/same/pull/17"},
        {"op":"command","command":"git push origin topic","output":"To git@github.com:acme/same.git\n   1111111..2222222 topic -> topic"}
    ]}]}));
    let path = support::github_path(
        root,
        r#"
pr='{"number":17,"title":"Same","url":"https://github.com/acme/same/pull/17","headRefOid":"2222222222222222222222222222222222222222","headRefName":"topic","isCrossRepository":false,"additions":1,"deletions":1}'
case "$*" in
  'pr view '*)
if test ! -e "$HOME/online"; then echo 'network error' >&2; exit 1; fi
echo "$pr" ;;
  'pr list '*) printf '[%s]\n' "$pr" ;;
  'api --method GET --paginate --slurp repos/acme/same/actions/runs?'*)
run='{"id":81,"run_attempt":1,"status":"completed","conclusion":"success","event":"push","head_branch":"topic","head_sha":"2222222222222222222222222222222222222222","repository":{"full_name":"acme/same"},"pull_requests":[]}'
if test -e "$HOME/again"; then
  printf '[{"workflow_runs":[%s,%s]}]\n' "$run" "$(echo "$run" | sed 's/"id":81/"id":82/')"
else
  printf '[{"workflow_runs":[%s]}]\n' "$run"
fi ;;
  *) exit 2 ;;
esac
"#,
    );
    let mut client = fixture.client_on_path(&path).await;
    let session = open_fake(&mut client, &fixture).await;
    submit_and_wait_for_pr(&mut client, &session, 17).await;
    assert_eq!(next_ci(&mut client).await["run_id"], "81");
    std::fs::write(root.join("online"), "").unwrap();
    client.until(|e| matches!(e,EventKind::Extension {name,data} if
        name=="tiechui.github.pull_request" && data["action"] == "created" && data["pr"]["info"]["status"]=="available"
    )).await;
    assert!(client.finish().await.success());
    std::fs::write(root.join("again"), "").unwrap();
    let mut client = fixture.client_on_path(path).await;
    client
        .ok("session/open", json!({"path":session.path}))
        .await;
    client
        .until(|e| ci_result(e).is_some_and(|data| data["run_id"] == "82"))
        .await;
    let snap = snapshot(
        client
            .ok("session/snapshot", json!({"thread_id":session.thread_id}))
            .await,
    );
    let mut runs: Vec<_> = snap
        .events
        .iter()
        .filter_map(|e| ci_result(&e.event))
        .map(|data| data["run_id"].as_str().unwrap())
        .collect();
    runs.sort();
    assert_eq!(runs, ["81", "82"]);
}

#[tokio::test]
async fn ci_keeps_both_pushed_commits_when_the_pr_head_has_already_advanced() {
    let fixture = Fixture::new();
    let root = fixture.root.path();
    let push = |range: &str| {
        json!({
            "op":"command","command":"git push origin topic",
            "output":format!("To git@github.com:acme/fast.git\n  {range} topic -> topic")
        })
    };
    fixture.script(json!({"turns":[{"steps":[
        push("1111111..aaaaaaa"), push("aaaaaaa..bbbbbbb")
    ]}]}));
    let path = support::github_path(
        root,
        r#"
case "$*" in
  'pr list --repo acme/fast --head topic '*)
echo '[{"number":6,"title":"Fast","url":"https://github.com/acme/fast/pull/6","headRefOid":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","headRefName":"topic","isCrossRepository":false,"additions":6,"deletions":1}]' ;;
  'api --method GET repos/acme/fast/commits/aaaaaaa '*)
echo '{"sha":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}' ;;
  'api --method GET repos/acme/fast/commits/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/pulls')
echo '[{"number":6,"state":"open","head":{"ref":"topic"},"base":{"repo":{"full_name":"acme/fast"}}}]' ;;
  'api --method GET --paginate --slurp repos/acme/fast/actions/runs?head_sha='*)
case "$6" in
  *"head_sha=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa&"*) id=1; sha=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa ;;
  *"head_sha=bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb&"*) id=2; sha=bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb ;;
  *) exit 1 ;;
esac
printf '[{"workflow_runs":[{"id":%s,"run_attempt":1,"event":"push","head_sha":"%s","head_branch":"topic","repository":{"full_name":"acme/fast"},"pull_requests":[],"status":"completed","conclusion":"success"}]}]\n' "$id" "$sha" ;;
  *) exit 2 ;;
esac
"#,
    );
    let mut client = fixture.client_on_path(path).await;
    let opened = open_fake(&mut client, &fixture).await;
    submit_and_wait_for_pr(&mut client, &opened, 6).await;
    let mut results = [next_ci(&mut client).await, next_ci(&mut client).await];
    results.sort_by_key(|r| r["run_id"].to_string());
    assert_eq!(
        results[0]["head_sha"],
        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
    );
    assert_eq!(
        results[1]["head_sha"],
        "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
    );
    let snap = snapshot(
        client
            .ok("session/snapshot", json!({"thread_id":opened.thread_id}))
            .await,
    );
    let prs = pull_requests(&snap.events);
    assert_eq!(prs.len(), 2);
    assert!(prs.iter().all(|pr| pr["action"] == "pushed"));
    assert_eq!(prs[0]["pr"]["info"]["status"], "stats_missing");
    assert_eq!(prs[1]["pr"]["info"]["additions"], 6);
}

#[tokio::test]
async fn ci_fetches_an_attempt_missed_while_the_session_was_closed() {
    let fixture = Fixture::new();
    let root = fixture.root.path();
    fixture.script(json!({"turns":[{"steps":[
        {"op":"command","command":"gh pr create","output":"https://github.com/owner/repo/pull/27"}
    ]}]}));
    let path = support::github_path(
        root,
        r#"
case "$*" in
  'pr view 27 --repo owner/repo '*)
echo '{"number":27,"title":"History","url":"https://github.com/owner/repo/pull/27","headRefOid":"2718271827182718271827182718271827182718","headRefName":"topic","additions":2,"deletions":0}' ;;
  'api --method GET --paginate --slurp repos/owner/repo/actions/runs?head_sha=2718271827182718271827182718271827182718&per_page=100')
if test -f "$HOME/rerun"; then
  echo '[{"workflow_runs":[{"id":23,"run_attempt":2,"event":"pull_request","status":"completed","conclusion":"success","head_sha":"2718271827182718271827182718271827182718","head_branch":"topic","repository":{"full_name":"owner/repo"},"pull_requests":[{"number":27}]}]}]'
else
  echo '[{"workflow_runs":[]}]'
fi ;;
  'api --method GET repos/owner/repo/actions/runs/23/attempts/1')
echo '{"id":23,"run_attempt":1,"event":"pull_request","status":"completed","conclusion":"failure","head_sha":"2718271827182718271827182718271827182718","head_branch":"topic","repository":{"full_name":"owner/repo"},"pull_requests":[{"number":27}]}' ;;
  *) exit 2 ;;
esac
"#,
    );
    let mut client = fixture.client_on_path(&path).await;
    let session = open_fake(&mut client, &fixture).await;
    submit_and_wait_for_pr(&mut client, &session, 27).await;
    assert!(client.finish().await.success());
    std::fs::write(root.join("rerun"), "").unwrap();
    let mut client = fixture.client_on_path(path).await;
    client
        .ok("session/open", json!({"path":session.path}))
        .await;
    client
        .until(|e| ci_result(e).is_some_and(|data| data["run_attempt"] == 2))
        .await;
    let snap = snapshot(
        client
            .ok("session/snapshot", json!({"thread_id":session.thread_id}))
            .await,
    );
    let results: Vec<_> = snap
        .events
        .iter()
        .filter_map(|e| ci_result(&e.event))
        .collect();
    assert_eq!(results.len(), 2, "missing earlier attempt {results:?}");
    assert!(results.iter().any(|data| data["run_id"] == "23"
        && data["run_attempt"] == 1
        && data["conclusion"] == "failed"));
    assert!(results.iter().any(|data| data["run_id"] == "23"
        && data["run_attempt"] == 2
        && data["conclusion"] == "passed"));
}

#[tokio::test]
async fn ci_recovers_an_offline_creation_without_duplicate_cards_or_blocking_chat() {
    let fixture = Fixture::new();
    let root = fixture.root.path();
    fixture.script(json!({"turns":[{"steps":[
        {"op":"command","command":"gh pr create --fill","output":"https://github.com/acme/retry/pull/18"}
    ]},{"steps":[{"op":"text","text":"still chatting"}]}]}));
    let path = support::github_path(
        root,
        r#"
case "$*" in
  'pr view 18 --repo acme/retry '*)
if test ! -e "$HOME/online"; then echo 'error connecting to api.github.com' >&2; exit 1; fi
echo '{"number":18,"title":"Recovered","url":"https://github.com/acme/retry/pull/18","headRefOid":"1234567890123456789012345678901234567890","headRefName":"dev"}' ;;
  'api --method GET --paginate --slurp repos/acme/retry/actions/runs?head_sha=1234567890123456789012345678901234567890&per_page=100')
echo '[{"workflow_runs":[{"id":7,"run_attempt":1,"event":"pull_request","head_branch":"dev","head_sha":"1234567890123456789012345678901234567890","repository":{"full_name":"acme/retry"},"pull_requests":[{"number":18}],"status":"completed","conclusion":"success"}]}]' ;;
  *) exit 2 ;;
esac
"#,
    );
    let mut client = fixture.client_on_path(path).await;
    let session = open_fake(&mut client, &fixture).await;
    submit_and_wait_for_pr(&mut client, &session, 18).await;
    let state = |thread_id: &tiechui_protocol::ThreadId| json!({"thread_id":thread_id});
    let prior = snapshot(
        client
            .ok("session/snapshot", state(&session.thread_id))
            .await,
    );
    assert_eq!(
        pull_requests(&prior.events)[0]["pr"]["info"],
        json!({"status":"unavailable","reason":"network"})
    );
    client
        .ok(
            "session/submit",
            json!({"thread_id":session.thread_id,"op":user_input("continue")}),
        )
        .await;
    let events = client.until(is_completed).await;
    assert!(events.iter().all(|e| ci_result(&e.event.event).is_none()));
    assert!(
        serde_json::to_string(&events)
            .unwrap()
            .contains("still chatting")
    );
    std::fs::write(root.join("online"), "").unwrap();
    let result = next_ci(&mut client).await;
    assert_eq!(result["conclusion"], "passed");
    assert_eq!(
        result["turn_id"],
        pull_requests(&prior.events)[0]["turn_id"]
    );
    let after = snapshot(
        client
            .ok("session/snapshot", state(&session.thread_id))
            .await,
    );
    let prs = pull_requests(&after.events);
    assert_eq!(prs.len(), 1);
    assert_eq!(prs[0]["pr"]["info"]["status"], "stats_missing");
    assert_eq!(prs[0]["pr"]["info"]["title"], "Recovered");
}

#[tokio::test]
async fn ci_retries_and_keeps_reverse_completion_and_reruns_on_the_original_push() {
    let fixture = Fixture::new();
    let root = fixture.root.path();
    let first = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let second = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    let push = |range: &str| {
        json!({"steps":[{
            "op":"command","command":"git push origin topic",
            "output":format!("To https://github.com/acme/demo.git\n  {range}  topic -> topic")
        }]})
    };
    fixture.script(json!({"turns":[push("1111111..aaaaaaa"),push("aaaaaaa..bbbbbbb")]}));
    let path = support::github_path(
        root,
        r#"
first=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
second=bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb
case "$*" in
  'pr list --repo acme/demo --head topic '*)
sha=$first
if test -f "$HOME/second"; then sha=$second; fi
printf '[{"number":8,"title":"Update","url":"https://github.com/acme/demo/pull/8","headRefOid":"%s","headRefName":"topic","isCrossRepository":false,"additions":6,"deletions":1}]\n' "$sha" ;;
  'api --method GET --paginate --slurp repos/acme/demo/actions/runs?head_sha='*)
status=completed
attempt=1
case "$6" in
  *"head_sha=$first&"*)
    id=81; sha=$first; conclusion=cancelled
    if test ! -e "$HOME/failed"; then
      : > "$HOME/failed"
      echo 'network is unreachable' >&2
      exit 1
    elif test ! -e "$HOME/running" || test ! -e "$HOME/finish-old"; then
      : > "$HOME/running"
      status=in_progress
    elif test -e "$HOME/rerun"; then
      attempt=2; conclusion=success
    fi ;;
  *"head_sha=$second&"*) id=82; sha=$second; conclusion=failure ;;
  *) exit 2 ;;
esac
printf '[{"workflow_runs":[{"id":%s,"run_attempt":%s,"status":"%s","conclusion":"%s","event":"push","head_sha":"%s","head_branch":"topic","repository":{"full_name":"acme/demo"},"pull_requests":[]}]}]\n' "$id" "$attempt" "$status" "$conclusion" "$sha" ;;
  *) exit 2 ;;
esac
"#,
    );
    let mut client = fixture.client_on_path(&path).await;
    let opened = open_fake(&mut client, &fixture).await;
    submit_and_wait_for_pr(&mut client, &opened, 8).await;
    std::fs::write(root.join("second"), "").unwrap();
    submit_and_wait_for_pr(&mut client, &opened, 8).await;
    let newest = next_ci(&mut client).await;
    assert_eq!(newest["run_id"], "82");
    assert_eq!(newest["conclusion"], "failed");
    assert_eq!(newest["head_sha"], second);
    std::fs::write(root.join("finish-old"), "").unwrap();
    let oldest = next_ci(&mut client).await;
    assert_eq!(oldest["run_id"], "81");
    assert_eq!(oldest["conclusion"], "cancelled");
    assert_eq!(oldest["head_sha"], first);
    assert_eq!(oldest["run_attempt"], 1);
    assert!(root.join("running").exists());
    let before = snapshot(
        client
            .ok("session/snapshot", json!({"thread_id":opened.thread_id}))
            .await,
    );
    let EventKind::ThreadStarted { thread, .. } = &before.events[0].event else {
        unreachable!()
    };
    assert_eq!(oldest["turn_id"], thread.turns[0].id.0);
    assert_eq!(newest["turn_id"], thread.turns[1].id.0);
    assert!(client.finish().await.success());

    std::fs::write(root.join("rerun"), "").unwrap();
    let mut client = fixture.client_on_path(&path).await;
    let after = snapshot(
        client
            .ok(
                "session/open",
                json!({
                    "path":opened.path,"resume_token":before.resume_token,"since_seq":before.seq
                }),
            )
            .await,
    );
    assert_eq!(after.mode, Some(tiechui_protocol::app::ResumeMode::Full));
    let EventKind::ThreadStarted { thread, .. } = &after.events[0].event else {
        unreachable!()
    };
    for turn in &thread.turns {
        assert_eq!(
            turn.items
                .iter()
                .filter(|item| matches!(
                    item,
                    Item::Known(KnownItem::ToolResult {
                        is_error: false,
                        ..
                    })
                ))
                .count(),
            1
        );
    }
    assert_eq!(pull_requests(&after.events).len(), 2);
    let rerun = next_ci(&mut client).await;
    assert_eq!(rerun["run_attempt"], 2);
    assert_eq!(rerun["conclusion"], "passed");
    assert_eq!(rerun["run_id"], "81");
    assert_eq!(rerun["head_sha"], first);
    assert_eq!(rerun["turn_id"], oldest["turn_id"]);
    let full = snapshot(
        client
            .ok("session/snapshot", json!({"thread_id":opened.thread_id}))
            .await,
    );
    let results: Vec<_> = full
        .events
        .iter()
        .filter_map(|e| ci_result(&e.event))
        .cloned()
        .collect();
    assert_eq!(results.len(), 3, "{results:?}");
    assert!(results.contains(&newest) && results.contains(&oldest) && results.contains(&rerun));
    assert_eq!(
        fixture
            .log_lines()
            .iter()
            .filter(|line| line.starts_with("start_turn "))
            .count(),
        2
    );
}

#[tokio::test]
async fn ci_only_publishes_distinct_terminal_runs_for_the_created_pr_without_a_model_turn() {
    let fixture = Fixture::new();
    fixture.script(json!({"turns":[{"steps":[
        {"op":"command","command":"gh pr create --fill","output":"https://github.com/acme/toys/pull/17"}
    ]}]}));
    let path = support::github_path(
        fixture.root.path(),
        r#"
case "$*" in
  'pr view 17 --repo acme/toys '*)
echo '{"number":17,"title":"One","additions":40,"deletions":2,"url":"https://github.com/acme/toys/pull/17","headRefOid":"1111111111111111111111111111111111111111","headRefName":"topic"}' ;;
  'api --method GET --paginate --slurp repos/acme/toys/actions/runs?head_sha=1111111111111111111111111111111111111111&per_page=100')
cat "$HOME/runs.json" ;;
  *) exit 1 ;;
esac
"#,
    );
    let run = |id: u64, state: &str, conclusion: &str| {
        json!({
            "id":id,"run_attempt":1,"event":"pull_request","status":state,"conclusion":conclusion,
            "head_branch":"topic","head_sha":"1111111111111111111111111111111111111111",
            "repository":{"full_name":"acme/toys"},"pull_requests":[{"number":17}]
        })
    };
    let passed = run(9007199254740993, "completed", "success");
    let mut failed = run(21, "completed", "failure");
    failed["pull_requests"] = json!([]);
    failed["event"] = json!("push");
    let mut wrong_branch = failed.clone();
    wrong_branch["id"] = json!(31);
    wrong_branch["head_branch"] = json!("unrelated");
    let mut other_pr = run(32, "completed", "success");
    other_pr["pull_requests"] = json!([{"number":18}]);
    let mut other_repo = run(33, "completed", "success");
    other_repo["repository"]["full_name"] = json!("other/toys");
    let mut wrong_commit = run(34, "completed", "success");
    wrong_commit["head_sha"] = json!("9999999999999999999999999999999999999999");
    std::fs::write(fixture.root.path().join("runs.json"),json!([
        {"workflow_runs":[wrong_branch,other_pr,other_repo,wrong_commit,run(35,"in_progress","success"),run(36,"completed","skipped"),passed]},
        {"workflow_runs":[passed,failed,run(22,"completed","cancelled")]}
    ]).to_string()).unwrap();
    let mut client = fixture.client_on_path(path).await;
    let session = open_fake(&mut client, &fixture).await;
    submit_and_wait_for_pr(&mut client, &session, 17).await;
    let mut results = Vec::new();
    for _ in 0..3 {
        results.push(next_ci(&mut client).await);
    }
    let snap = snapshot(
        client
            .ok("session/snapshot", json!({"thread_id":session.thread_id}))
            .await,
    );
    let EventKind::ThreadStarted { thread, .. } = &snap.events[0].event else {
        unreachable!()
    };
    assert_eq!(thread.turns.len(), 1);
    for (id, conclusion) in [
        ("9007199254740993", "passed"),
        ("21", "failed"),
        ("22", "cancelled"),
    ] {
        assert!(results.contains(&json!({"repo":"acme/toys","number":17,"turn_id":thread.turns[0].id,
            "head_sha":"1111111111111111111111111111111111111111","run_id":id,"run_attempt":1,"conclusion":conclusion
        })), "{results:?}");
    }
    let saved: Vec<_> = snap
        .events
        .iter()
        .filter_map(|e| ci_result(&e.event))
        .cloned()
        .collect();
    assert_eq!(saved, results);
    assert_eq!(
        fixture
            .log_lines()
            .iter()
            .filter(|line| line.starts_with("start_turn "))
            .count(),
        1
    );
    let delta = snapshot(
        client
            .ok(
                "session/open",
                json!({
                    "path":session.path, "resume_token":session.resume_token,"since_seq":session.seq
                }),
            )
            .await,
    );
    assert_eq!(delta.mode, Some(tiechui_protocol::app::ResumeMode::Delta));
    assert_eq!(
        delta
            .events
            .iter()
            .filter_map(|e| ci_result(&e.event))
            .cloned()
            .collect::<Vec<_>>(),
        results
    );
}

fn pull_requests(events: &[Event]) -> Vec<Value> {
    events
        .iter()
        .filter_map(|event| match &event.event {
            EventKind::Extension { name, data } if name == "tiechui.github.pull_request" => {
                Some(data.clone())
            }
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn same_number_on_two_hosts_stays_scoped_and_reopen_uses_the_proven_url() {
    let hosts = [Fixture::new(), Fixture::new()];
    for (fixture, repo, outcome, expected) in [
        (&hosts[0], "local/tools", "success", "passed"),
        (&hosts[1], "remote/tools", "failure", "failed"),
    ] {
        let root = fixture.root.path();
        std::fs::write(root.join("repo"), repo).unwrap();
        std::fs::write(root.join("outcome"), outcome).unwrap();
        let path = support::github_path(
            root,
            r#"
repo=$(cat "$HOME/repo")
case "$*" in
  "pr view 17 --repo $repo "*)
printf '{"number":17,"title":"%s","url":"https://github.com/%s/pull/17","headRefOid":"1111111111111111111111111111111111111111","headRefName":"topic","additions":1,"deletions":1}\n' "$repo" "$repo" ;;
  "api --method GET --paginate --slurp repos/$repo/actions/runs?"*)
printf '[{"workflow_runs":[{"id":81,"run_attempt":1,"status":"completed","conclusion":"%s","event":"push","head_sha":"1111111111111111111111111111111111111111","head_branch":"topic","repository":{"full_name":"%s"},"pull_requests":[]}]}]\n' "$(cat "$HOME/outcome")" "$repo" ;;
  *) exit 2 ;;
esac
"#,
        );
        let url = format!("https://github.com/{repo}/pull/17");
        fixture.script(json!({"turns":[{"steps":[{"op":"command","command":"gh pr create --fill","output":url}]}]}));
        let mut client = fixture.client_on_path(&path).await;
        let first = open_fake(&mut client, fixture).await;
        submit_and_wait_for_pr(&mut client, &first, 17).await;
        let result = next_ci(&mut client).await;
        assert_eq!(result["repo"], repo);
        assert_eq!(result["conclusion"], expected);

        fixture.script(json!({"turns":[{"steps":[{"op":"text","text":url}]}]}));
        let other = open_fake(&mut client, fixture).await;
        client
            .ok(
                "session/submit",
                json!({"thread_id":other.thread_id,"op":user_input(&url)}),
            )
            .await;
        client.until(is_completed).await;
        let snap = snapshot(
            client
                .ok("session/snapshot", json!({"thread_id":other.thread_id}))
                .await,
        );
        assert!(pull_requests(&snap.events).is_empty());
        assert!(snap.events.iter().all(|e| ci_result(&e.event).is_none()));
        assert!(client.finish().await.success());

        tiechui_session::update_meta(std::path::Path::new(&first.path), |meta| {
            let stored = meta.github.as_mut().unwrap();
            let tampered = stored.to_string().replace(
                &url,
                "https://github.com.untrusted.invalid/other/tools/pull/17",
            );
            *stored = serde_json::from_str(&tampered).unwrap();
        })
        .unwrap();
        let mut client = fixture.client_on_path(&path).await;
        let reopened = snapshot(client.ok("session/open", json!({"path":first.path})).await);
        assert_eq!(pull_requests(&reopened.events)[0]["pr"]["url"], url);
        assert_eq!(
            reopened
                .events
                .iter()
                .filter_map(|e| ci_result(&e.event))
                .collect::<Vec<_>>(),
            [&result]
        );
    }
}

async fn submit_and_wait_for_pr(client: &mut Client, session: &Snapshot, number: u32) {
    client
        .ok(
            "session/submit",
            json!({"thread_id":session.thread_id,"op":user_input("go")}),
        )
        .await;
    let turn = client.until(is_completed).await;
    tokio::time::timeout(
        std::time::Duration::from_secs(15),
        client.until(|event| {
            matches!(event, EventKind::Extension { name, data }
           if name == "tiechui.github.pull_request" && data["pr"]["number"] == number)
        }),
    )
    .await
    .unwrap_or_else(|_| {
        let root = std::path::Path::new(&session.cwd).parent().unwrap();
        let log = std::fs::read_to_string(root.join("gh-queries")).unwrap_or_default();
        panic!(
            "missing PR #{number}, queries {log:?}, completed {:?}",
            turn.last()
        );
    });
}

#[tokio::test]
async fn a_push_with_no_matching_pr_is_not_reassigned_on_reopen() {
    let fixture = Fixture::new();
    let path = support::github_path(
        fixture.root.path(),
        r#"
case "$*" in
  'pr list --repo acme/demo --head release '*)
if test -f "$HOME/later"; then
  echo '[{"number":9,"title":"Later","url":"https://github.com/acme/demo/pull/9","headRefOid":"2222222222222222222222222222222222222222","headRefName":"release","isCrossRepository":false}]'
else
  echo '[]'
fi ;;
  'pr view '*)
printf '{"number":%s,"title":"Created","url":"https://github.com/acme/demo/pull/%s","headRefOid":"3333333333333333333333333333333333333333","headRefName":"other"}\n' "$3" "$3" ;;
  *) exit 1 ;;
esac
"#,
    );
    fixture.script(json!({"turns":[{"steps":[
        {"op":"command","command":"git push origin release","output":"To https://github.com/acme/demo.git\n  1111111..2222222  release -> release"},
        {"op":"command","command":"gh pr create","output":"https://github.com/acme/demo/pull/12"}
    ]}]}));
    let mut client = fixture.client_on_path(&path).await;
    let opened = open_fake(&mut client, &fixture).await;
    submit_and_wait_for_pr(&mut client, &opened, 12).await;
    assert!(client.finish().await.success());
    std::fs::write(fixture.root.path().join("later"), "").unwrap();
    fixture.script(json!({"turns":[{"steps":[
        {"op":"command","command":"gh pr create","output":"https://github.com/acme/demo/pull/14"}
    ]}]}));
    let mut client = fixture.client_on_path(&path).await;
    let reopened = snapshot(client.ok("session/open", json!({"path":opened.path})).await);
    submit_and_wait_for_pr(&mut client, &reopened, 14).await;
    let log = std::fs::read_to_string(fixture.root.path().join("gh-queries")).unwrap();
    assert_eq!(
        log.lines()
            .filter(|line| line.starts_with("pr list "))
            .count(),
        1,
        "{log}"
    );
    let snap = snapshot(
        client
            .ok("session/snapshot", json!({"thread_id":opened.thread_id}))
            .await,
    );
    assert!(
        pull_requests(&snap.events)
            .iter()
            .all(|e| e["action"] == "created")
    );
}

#[tokio::test]
async fn two_created_prs_stay_on_their_turn_after_branch_switch_and_reopen() {
    let fixture = Fixture::new();
    for args in [&["init", "-q"][..], &["checkout", "-qb", "topic"]] {
        assert!(
            std::process::Command::new("git")
                .args(args)
                .current_dir(&fixture.cwd)
                .status()
                .unwrap()
                .success()
        );
    }
    fixture.script(json!({"turns":[{"steps":[
        {"op":"command","command":"gh pr create --fill","output":"https://github.com/ACME/toys/pull/17\n"},
        {"op":"command","command":"gh pr create --fill","output":"https://github.com/acme/toys/pull/17\n"},
        {"op":"command","command":"gh pr create --title 'Second PR' --body 'see #17'","output":"https://github.com/acme/toys/pull/18\n"},
        {"op":"text","text":"done"}
    ]}]}));
    let path = support::github_path(
        fixture.root.path(),
        r#"
case "$*" in
  'pr view 17 --repo acme/toys '*)
echo '{"number":17,"title":"One","additions":40,"deletions":2,"url":"https://github.com/acme/toys/pull/17","headRefOid":"1111111111111111111111111111111111111111","headRefName":"topic"}' ;;
  'pr view 18 --repo acme/toys '*)
echo '{"number":18,"title":"Two","additions":69,"deletions":3,"url":"https://github.com/acme/toys/pull/18","headRefOid":"2222222222222222222222222222222222222222","headRefName":"other"}' ;;
  *) exit 1 ;;
esac
"#,
    );
    let mut client = fixture.client_on_path(&path).await;
    let opened = open_fake(&mut client, &fixture).await;
    client
        .ok(
            "session/submit",
            json!({"thread_id":opened.thread_id,"op":user_input("open two")}),
        )
        .await;
    let events = client.until(is_completed).await;
    let EventKind::TurnCompleted { turn } = &events.last().unwrap().event.event else {
        unreachable!()
    };
    let turn_id = &turn.id;
    let mut live = Vec::new();
    for _ in 0..2 {
        let events = tokio::time::timeout(std::time::Duration::from_secs(15),
            client.until(|event| matches!(event, EventKind::Extension { name, .. } if name == "tiechui.github.pull_request"))
        ).await.expect("missing PR activity for the completed turn");
        live.push(events.last().unwrap().event.clone());
    }
    let prs = pull_requests(&live);
    for (number, title, added, removed) in [(17, "One", 40, 2), (18, "Two", 69, 3)] {
        let record = prs.iter().find(|e| e["pr"]["number"] == number).unwrap();
        assert_eq!(record["turn_id"], turn_id.0);
        assert_eq!(record["action"], "created");
        let pr = &record["pr"];
        assert_eq!(pr["repo"], "acme/toys");
        assert_eq!(
            pr["url"],
            format!("https://github.com/acme/toys/pull/{number}")
        );
        assert_eq!(pr["info"]["title"], title);
        assert_eq!(pr["info"]["additions"], added);
        assert_eq!(pr["info"]["deletions"], removed);
    }
    let snap = snapshot(
        client
            .ok("session/snapshot", json!({"thread_id":opened.thread_id}))
            .await,
    );
    let before = pull_requests(&snap.events);
    assert_eq!(before.len(), 2);
    assert!(prs.iter().all(|pr| before.contains(pr)));
    client
        .ok("session/close", json!({"thread_id":opened.thread_id}))
        .await;
    assert!(client.finish().await.success());
    assert!(
        std::process::Command::new("git")
            .args(["checkout", "-qb", "different"])
            .current_dir(&fixture.cwd)
            .status()
            .unwrap()
            .success()
    );
    let mut client = fixture.client_on_path(&path).await;
    let reopened = snapshot(client.ok("session/open", json!({"path":opened.path})).await);
    assert_eq!(pull_requests(&reopened.events), before);
    let calls = std::fs::read_to_string(fixture.root.path().join("gh-queries")).unwrap();
    assert_eq!(
        calls
            .lines()
            .filter(|line| line.starts_with("pr view "))
            .count(),
        2,
        "{calls}"
    );
}
