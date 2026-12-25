#![allow(clippy::unwrap_used)]

mod client;
#[path = "support/fake_agy.rs"]
mod fake_agy;
#[cfg(all(unix, feature = "workspace"))]
mod github;
#[path = "runtimes/models.rs"]
mod models;
#[path = "runtimes/plans.rs"]
mod plans;
#[cfg(unix)]
#[path = "runtimes/queue_recovery.rs"]
mod queue_recovery;
#[path = "support/runtime_e2e.rs"]
mod runtime_e2e;
mod support;
#[path = "runtimes/visuals.rs"]
mod visuals;

use std::path::PathBuf;

use client::Client;
use runtime_e2e::{is_completed, snapshot, submit_op, user_message_item_id};
use serde_json::{Value, json};
use tempfile::TempDir;
use tiechui_protocol::app::{SessionSummary, Snapshot};
use tiechui_protocol::{
    ApprovalRequest, CommandKind, DerivedReason, DerivedTurnMarker, EventKind, Item, KnownItem,
    PERMISSION_MODE_EVENT, RUNTIME_UNSUPPORTED_CODE, SteeringMode, SubagentItem, SubagentState,
    SubagentStatus, TurnStatus,
};

struct Fixture {
    root: TempDir,
    home: PathBuf,
    cwd: PathBuf,
    log: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        let cwd = root.path().join("work");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::write(home.join("config.toml"), "model = \"fixture/model\"\n").unwrap();
        std::fs::write(
            home.join("providers.toml"),
            "[fixture]\nwire = \"openai-completions\"\nbase_url = \"http://127.0.0.1:9\"\napi_key_env = \"TC_E2E_FAKE_KEY\"\nmodels = [{ id = \"model\", context_window = 200000, max_output = 4096 }]\n",
        )
        .unwrap();
        let log = root.path().join("fake.log");
        Self {
            root,
            home,
            cwd,
            log,
        }
    }

    fn script(&self, script: Value) {
        std::fs::write(self.root.path().join("script.json"), script.to_string()).unwrap();
    }

    fn log_lines(&self) -> Vec<String> {
        std::fs::read_to_string(&self.log)
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    async fn client(&self) -> Client {
        self.client_on_path(support::minimal_search_path(&[])).await
    }

    async fn client_on_path(&self, path: impl AsRef<std::ffi::OsStr>) -> Client {
        self.client_with_env(path, &[]).await
    }

    async fn client_with_env(
        &self,
        path: impl AsRef<std::ffi::OsStr>,
        extra_env: &[(&str, &str)],
    ) -> Client {
        let mut command = self.app_server();
        command.env("PATH", path);
        for (key, value) in extra_env {
            command.env(key, value);
        }
        Client::spawn(command)
    }

    fn app_server(&self) -> tokio::process::Command {
        let mut command = support::command();
        command
            .env("TIECHUI_HOME", &self.home)
            .env("HOME", self.root.path())
            .env("USERPROFILE", self.root.path())
            .env("TC_E2E_FAKE_KEY", "not-a-real-key")
            .env(
                "CHUI_FAKE_RUNTIME_SCRIPT",
                self.root.path().join("script.json"),
            )
            .env("CHUI_FAKE_RUNTIME_LOG", &self.log)
            .current_dir(&self.cwd)
            .arg("app-server");
        command
    }
}

fn user_input(text: &str) -> Value {
    json!({"kind": "user_input", "delivery": "follow_up", "content": [{"kind": "text", "text": text}]})
}

async fn open_fake(client: &mut Client, fixture: &Fixture) -> Snapshot {
    snapshot(
        client
            .ok(
                "session/open",
                json!({"cwd": fixture.cwd, "runtime": "fake"}),
            )
            .await,
    )
}

#[cfg(unix)]
fn stub(dir: &std::path::Path, name: &str, body: &str) {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join(name);
    std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    let _ = std::process::Command::new(&path).arg("--version").output();
}

fn runtime<'a>(list: &'a Value, id: &str) -> &'a Value {
    list.as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["id"] == id)
        .unwrap_or_else(|| panic!("runtimes/list has no {id}: {list}"))
}

#[tokio::test]
async fn runtimes_list_has_chui_and_reports_codex_unavailable_without_it_on_path() {
    let fixture = Fixture::new();
    fixture.script(json!({"turns": []}));
    let mut client = fixture.client().await;
    let list = client.ok("runtimes/list", json!({})).await;
    let chui = runtime(&list, "chui");
    assert_eq!(chui["available"], true);
    assert_eq!(chui["capabilities"]["steering"], "inject");
    assert_eq!(list[0]["id"], "chui", "chui is listed first");
    let codex = runtime(&list, "codex");
    assert_eq!(codex["available"], false);
    assert!(
        codex["reason"].as_str().unwrap().contains("not on PATH"),
        "{codex}"
    );
    assert!(codex.get("version").is_none() && codex.get("path").is_none());
}

#[cfg(unix)]
#[tokio::test]
async fn runtimes_list_probes_codex_version_on_the_daemon_path_without_side_effects() {
    let fixture = Fixture::new();
    fixture.script(json!({"turns": []}));
    let bin = fixture.root.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let marker = fixture.root.path().join("ran-with-other-args");
    stub(
        &bin,
        "codex",
        &format!(
            "if [ \"$1\" = \"--version\" ] && [ $# -eq 1 ]; then echo 'codex-cli 0.171.0'; else touch {}; fi",
            marker.display()
        ),
    );
    let path = format!("{}:/usr/bin:/bin", bin.display());
    let mut client = fixture.client_on_path(&path).await;
    let list = client.ok("runtimes/list", json!({})).await;
    let codex = runtime(&list, "codex");
    assert_eq!(codex["available"], true, "{codex}");
    assert_eq!(codex["version"], "0.171.0");
    assert_eq!(codex["path"], bin.join("codex").display().to_string());
    assert!(codex.get("reason").is_none());
    assert!(
        !marker.exists(),
        "the probe ran codex with more than --version"
    );

    stub(&bin, "codex", "echo broken >&2; exit 3");
    let list = client.ok("runtimes/list", json!({})).await;
    let codex = runtime(&list, "codex");
    assert_eq!(codex["available"], false);
    assert!(
        codex["reason"].as_str().unwrap().contains("exited"),
        "{codex}"
    );
}

#[tokio::test]
async fn opening_an_unknown_or_unimplemented_runtime_is_an_error_that_names_it() {
    let fixture = Fixture::new();
    fixture.script(json!({"turns": []}));
    let mut client = fixture.client().await;
    let error = client
        .call(
            "session/open",
            json!({"cwd": fixture.cwd, "runtime": "codex"}),
        )
        .await
        .unwrap_err();
    assert!(
        error["message"].as_str().unwrap().contains("codex"),
        "{error}"
    );
    let error = client
        .call(
            "session/open",
            json!({"cwd": fixture.cwd, "runtime": "nope"}),
        )
        .await
        .unwrap_err();
    assert!(
        error["message"]
            .as_str()
            .unwrap()
            .contains("unknown runtime")
    );
}

#[tokio::test]
async fn rejected_runtime_options_do_not_reach_the_driver_or_replace_either_selection() {
    let fixture = Fixture::new();
    fixture.script(json!({"turns": []}));
    let mut client = fixture.client().await;
    let opened = client
        .ok(
            "session/open",
            json!({
                "cwd": fixture.cwd, "runtime": "fake",
                "runtime_options": {"effort": "high", "service_tier": "fast"}
            }),
        )
        .await;
    let expected = json!({"effort": "high", "service_tier": "fast"});
    assert_eq!(opened["runtime_options"], expected);
    let thread = &opened["thread_id"];
    let before = fixture.log_lines();
    let receipt = client
        .ok(
            "session/submit",
            json!({
                "thread_id": thread, "op": {"kind": "set_runtime_options",
                    "options": {"effort": "low", "service_tier": "SHOULD_NOT_ARRIVE"}}
            }),
        )
        .await;
    let events = client
        .until(|event| {
            matches!(event, EventKind::Error { message }
        if message.contains("SHOULD_NOT_ARRIVE"))
        })
        .await;
    assert_eq!(
        json!(events.last().unwrap().event.submission_id),
        receipt["submission_id"]
    );
    let error = client
        .call(
            "session/open",
            json!({
                "path": opened["path"], "runtime_options": {"effort": "HIGH"}
            }),
        )
        .await
        .unwrap_err();
    assert!(error["message"].as_str().unwrap().contains("HIGH"));
    assert_eq!(fixture.log_lines(), before);
    let snap = client
        .ok("session/snapshot", json!({"thread_id": thread}))
        .await;
    assert_eq!(snap["runtime_options"], expected);
    let delta = client.ok("session/open", json!({
        "path": opened["path"], "resume_token": snap["resume_token"], "since_seq": snap["seq"]
    })).await;
    assert_eq!(delta["mode"], "delta");
    assert_eq!(delta["runtime_options"], expected);
    client
        .ok("session/close", json!({"thread_id": thread}))
        .await;
    let reopened = client
        .ok("session/open", json!({"path": opened["path"]}))
        .await;
    assert_eq!(reopened["runtime_options"], expected);
}

fn history_requests(thread: &str, item: &str, entry: &str) -> [(&'static str, Value); 4] {
    let at = json!({"thread_id": thread, "item_id": item});
    let rewind = json!({"thread_id": thread, "item_id": item, "mode": "chat_only"});
    let branch = json!({"thread_id": thread, "op": {"kind": "branch", "entry_id": entry}});
    [
        ("session/fork", at.clone()),
        ("session/branch", at),
        ("session/rewind", rewind),
        ("session/submit", branch),
    ]
}

#[tokio::test]
async fn external_history_capabilities_are_enabled_and_other_gates_still_apply() {
    let fixture = Fixture::new();
    fixture.script(json!({"turns": []}));
    let mut client = fixture.client().await;
    let list = client.ok("runtimes/list", json!({})).await;
    for id in ["codex", "claude", "agy"] {
        let caps = &runtime(&list, id)["capabilities"];
        for feature in ["branch", "fork", "rewind"] {
            assert_eq!(caps[feature], true, "{id} {feature}");
        }
    }
    let fake = open_fake(&mut client, &fixture).await;
    assert_eq!(fake.runtime.as_deref(), Some("fake"));
    let caps = fake.capabilities.unwrap();
    assert_eq!(caps.steering, SteeringMode::Inject);
    assert!(caps.branch && caps.fork && caps.rewind && !caps.shell);
    assert!(
        caps.commands && caps.permissions && !caps.thinking && caps.runtime_options && caps.model
    );
    let thread = fake.thread_id.0.clone();

    for (method, params) in history_requests(&thread, "x", "x") {
        let error = client.call(method, params).await.unwrap_err();
        assert_eq!(error["code"], -32000, "{method}: {error}");
        let expected = if method == "session/submit" {
            "x is not on the current branch"
        } else {
            "unknown message x"
        };
        assert_eq!(error["message"], expected, "{method}: {error}");
    }
    let refused = [
        ("btw/open", json!({"thread_id": thread})),
        ("btw/ask", json!({"thread_id": thread, "content": []})),
    ];
    for (method, params) in refused {
        let error = client.call(method, params).await.unwrap_err();
        assert_eq!(error["code"], RUNTIME_UNSUPPORTED_CODE, "{method}: {error}");
        assert_eq!(error["data"], json!({"runtime": "fake", "feature": method}));
        assert_eq!(
            error["message"],
            format!("runtime fake does not support {method}")
        );
    }
    let ops = [
        (json!({"kind": "retry"}), "retry"),
        (
            json!({"kind": "set_thinking", "level": "high"}),
            "set_thinking",
        ),
        (json!({"kind": "compact", "instructions": null}), "compact"),
        (json!({"kind": "run_shell", "command": "ls"}), "run_shell"),
    ];
    for (op, feature) in ops {
        let error = client
            .call("session/submit", json!({"thread_id": thread, "op": op}))
            .await
            .unwrap_err();
        assert_eq!(error["code"], RUNTIME_UNSUPPORTED_CODE, "{op}: {error}");
        assert_eq!(
            error["data"],
            json!({"runtime": "fake", "feature": feature})
        );
    }
    for op in [
        json!({"kind": "input_state", "blocked": false}),
        json!({"kind": "run_command", "name": "x", "arguments": ""}),
        json!({"kind": "command_input", "name": "x", "data": null}),
        json!({"kind": "set_runtime_options", "options": {"effort": "high"}}),
        json!({"kind": "set_model", "provider": "fake", "model": "fake-model"}),
    ] {
        client
            .ok("session/submit", json!({"thread_id": thread, "op": op}))
            .await;
    }

    let native = snapshot(client.ok("session/open", json!({"cwd": fixture.cwd})).await);
    assert_eq!(native.runtime.as_deref(), Some("chui"));
    let caps = native.capabilities.unwrap();
    assert!(caps.branch && caps.shell && caps.thinking && !caps.runtime_options);
    let error = client
        .call(
            "session/submit",
            json!({"thread_id": native.thread_id, "op": {
                "kind": "set_runtime_options", "options": {"effort": "high"}
            }}),
        )
        .await
        .unwrap_err();
    assert_eq!(error["code"], RUNTIME_UNSUPPORTED_CODE);
    assert_eq!(error["data"]["feature"], "set_runtime_options");
    client
        .ok(
            "session/submit",
            json!({"thread_id": native.thread_id, "op": {"kind": "set_thinking", "level": "off"}}),
        )
        .await;
}

async fn run_fake_turn(client: &mut Client, session: &Snapshot, text: &str) -> String {
    submit_op(client, &session.thread_id.0, user_input(text)).await;
    let events = client.until(is_completed).await;
    assert_eq!(
        runtime_e2e::completed_status(&events),
        TurnStatus::Completed
    );
    user_message_item_id(&events)
}

async fn three_turns(fixture: &Fixture) -> (Client, Snapshot, String, String) {
    fixture.script(json!({"turns": [
        {"steps": [{"op": "native_turn", "id": "n1"}, {"op": "text", "text": "first reply"}]},
        {"steps": [{"op": "native_turn", "id": "n2"}, {"op": "text", "text": "second reply"}]},
        {"steps": [{"op": "native_turn", "id": "n3"}, {"op": "text", "text": "third reply"}]},
    ]}));
    let mut client = fixture.client().await;
    let session = open_fake(&mut client, fixture).await;
    run_fake_turn(&mut client, &session, "ALPHA").await;
    let second = run_fake_turn(&mut client, &session, "BRAVO").await;
    let third = run_fake_turn(&mut client, &session, "CHARLIE").await;
    (client, session, second, third)
}

async fn current_snapshot(client: &mut Client, session: &Snapshot) -> Snapshot {
    let params = json!({"thread_id": session.thread_id});
    snapshot(client.ok("session/snapshot", params).await)
}

fn runtime_records(session: &Snapshot, kind: &str) -> Vec<Value> {
    runtime_e2e::entries(&session.path, "custom")
        .into_iter()
        .filter(|entry| entry["custom_kind"] == kind)
        .map(|mut entry| entry["data"].take())
        .collect()
}

fn logged_inputs(fixture: &Fixture) -> Vec<String> {
    fixture
        .log_lines()
        .iter()
        .filter_map(|line| line.strip_prefix("start_turn "))
        .map(|raw| serde_json::from_str(raw).unwrap())
        .collect()
}

async fn assert_retained_handoff(fixture: &Fixture, client: &mut Client, session: &Snapshot) {
    let threads = runtime_records(session, "runtime.thread");
    assert_eq!(threads.len(), 2);
    assert_ne!(threads[0]["id"], threads[1]["id"]);
    let handoffs = runtime_records(session, "runtime.handoff");
    assert_eq!(handoffs.len(), 1);
    let handoff = &handoffs[0];
    assert_eq!(handoff["from_runtime"], "fake");
    assert_eq!(handoff["to_runtime"], "fake");
    assert_eq!(handoff["from_thread_id"], threads[0]["id"]);
    assert_eq!(handoff["to_thread_id"], threads[1]["id"]);
    assert_eq!(handoff["strategy"], "full_thread_summary");
    assert_eq!(handoff["covered_turns"], 2);
    let messages = runtime_e2e::entries(&session.path, "message");
    assert_eq!(handoff["first_entry_id"], messages[0]["id"]);
    assert_eq!(handoff["last_entry_id"], messages[3]["id"]);
    let text = handoff["text"].as_str().unwrap();
    for retained in ["ALPHA", "first reply", "BRAVO", "second reply"] {
        assert!(text.contains(retained), "{text}");
    }
    assert!(
        !text.contains("CHARLIE") && !text.contains("third reply"),
        "{text}"
    );
    let EventKind::ThreadStarted { thread, .. } = &session.events[0].event else {
        panic!("missing thread replay");
    };
    let history = serde_json::to_string(&thread.turns).unwrap();
    assert!(!history.contains("CHARLIE") && !history.contains("third reply"));
    let divider = thread
        .turns
        .iter()
        .flat_map(|turn| &turn.items)
        .find_map(tiechui_protocol::RuntimeHandoff::from_item)
        .unwrap();
    assert_eq!(serde_json::to_value(divider).unwrap(), *handoff);

    run_fake_turn(client, session, "follow up").await;
    run_fake_turn(client, session, "again").await;
    let inputs = logged_inputs(fixture);
    assert_eq!(
        inputs[3..],
        [format!("{text}\n\nfollow up"), "again".into()]
    );
}

#[tokio::test]
async fn external_fork_hands_off_through_the_selected_turn_and_leaves_the_source_alone() {
    let fixture = Fixture::new();
    let (mut client, source, second, _) = three_turns(&fixture).await;
    let before = std::fs::read(&source.path).unwrap();
    let at = json!({"thread_id": source.thread_id, "item_id": second});
    let fork = snapshot(client.ok("session/fork", at).await);
    assert_ne!(fork.thread_id, source.thread_id);
    assert_eq!(fork.runtime.as_deref(), Some("fake"));
    assert_retained_handoff(&fixture, &mut client, &fork).await;
    assert_eq!(std::fs::read(&source.path).unwrap(), before);
}

#[tokio::test]
async fn external_fork_of_an_inherited_last_turn_cannot_copy_the_new_thread() {
    let fixture = Fixture::new();
    fixture.script(json!({
        "fork_thread": {"error": "the target belongs to the previous thread"},
        "turns": [{"steps": []}, {"steps": []}]
    }));
    let mut client = fixture.client().await;
    let session = open_fake(&mut client, &fixture).await;
    let first = run_fake_turn(&mut client, &session, "retained").await;
    let second = run_fake_turn(&mut client, &session, "discarded").await;
    let branch = json!({"thread_id": session.thread_id, "item_id": second});
    client.ok("session/branch", branch).await;
    let at = json!({"thread_id": session.thread_id, "item_id": first});
    let fork = snapshot(client.ok("session/fork", at).await);
    let handoffs = runtime_records(&fork, "runtime.handoff");
    assert_eq!(handoffs.len(), 1);
    assert_eq!(handoffs[0]["covered_turns"], 1);
    assert!(
        !fixture
            .log_lines()
            .iter()
            .any(|line| line.starts_with("fork_thread "))
    );
}

#[tokio::test]
async fn external_branch_hands_off_only_the_turns_before_the_edited_message() {
    let fixture = Fixture::new();
    let (mut client, session, _, third) = three_turns(&fixture).await;
    let at = json!({"thread_id": session.thread_id, "item_id": third});
    let result = client.ok("session/branch", at).await;
    assert!(result["submission_id"].is_string());
    let branched = current_snapshot(&mut client, &session).await;
    assert_eq!(branched.path, session.path);
    assert_retained_handoff(&fixture, &mut client, &branched).await;
}

#[tokio::test]
#[cfg(feature = "workspace")]
async fn external_rewind_restores_the_preflight_snapshot_and_hands_off_the_retained_turns() {
    let fixture = Fixture::new();
    runtime_e2e::init_git_repo_with_file(&fixture.cwd, "note.txt", "before\n");
    let (mut client, session, _, third) = three_turns(&fixture).await;
    let mut at = json!({"thread_id": session.thread_id, "item_id": third});
    let check = client.ok("turn/rewind_check", at.clone()).await;
    assert_eq!(check["mode"], "snapshot", "{check}");
    let note = fixture.cwd.join("note.txt");
    std::fs::write(&note, "after\n").unwrap();
    at["mode"] = check["mode"].clone();
    let result = client.ok("session/rewind", at).await;
    assert_eq!(result["mode"], "snapshot");
    assert_eq!(result["conflicts"], json!([]));
    assert!(result["submission_id"].is_string());
    assert_eq!(std::fs::read_to_string(&note).unwrap(), "before\n");
    let rewound = current_snapshot(&mut client, &session).await;
    assert_retained_handoff(&fixture, &mut client, &rewound).await;
}

#[tokio::test]
#[cfg(feature = "workspace")]
async fn external_snapshot_preflight_reports_a_shared_directory_before_rewind() {
    let fixture = Fixture::new();
    runtime_e2e::init_git_repo_with_file(&fixture.cwd, "note.txt", "before\n");
    fixture.script(json!({"turns": [{"steps": []}]}));
    let mut client = fixture.client().await;
    let session = open_fake(&mut client, &fixture).await;
    let item = run_fake_turn(&mut client, &session, "first").await;
    let other = open_fake(&mut client, &fixture).await;
    let mut at = json!({"thread_id": session.thread_id, "item_id": item});
    let check = client.ok("turn/rewind_check", at.clone()).await;
    assert_eq!(check["mode"], "chat_only", "{check}");
    assert_eq!(check["conflicting_session"]["thread_id"], other.thread_id.0);
    let before = std::fs::read(&session.path).unwrap();
    at["mode"] = json!("snapshot");
    let error = client.call("session/rewind", at).await.unwrap_err();
    assert_eq!(error["message"], check["reason"]);
    assert_eq!(std::fs::read(&session.path).unwrap(), before);
}

#[tokio::test]
async fn external_patch_rewind_skips_foreign_native_ids_and_reopens_with_the_retained_handoff() {
    let fixture = Fixture::new();
    fixture.script(json!({
        "revert_thread": {"error": "a different thread owns this id"},
        "turns": [
            {"steps": [{"op": "native_turn", "id": "old-1"}]},
            {"steps": [{"op": "native_turn", "id": "old-2"}]},
            {"steps": []}
        ]
    }));
    let mut client = fixture.client().await;
    let session = open_fake(&mut client, &fixture).await;
    let thread = &session.thread_id;
    run_fake_turn(&mut client, &session, "retained").await;
    let second = run_fake_turn(&mut client, &session, "old message").await;
    run_fake_turn(&mut client, &session, "no native id").await;
    let messages = runtime_e2e::entries(&session.path, "message");
    submit_op(
        &mut client,
        &thread.0,
        json!({"kind": "branch", "entry_id": messages[2]["parent_id"]}),
    )
    .await;
    let mut at = json!({"thread_id": thread, "item_id": second});
    let check = client.ok("turn/rewind_check", at.clone()).await;
    assert_eq!(check["mode"], "patch");
    at["mode"] = check["mode"].clone();
    let result = client.ok("session/rewind", at).await;
    assert_eq!(result["mode"], "patch");
    assert!(result["submission_id"].is_string());
    client
        .ok("session/close", json!({"thread_id": thread}))
        .await;
    let reopened = snapshot(
        client
            .ok("session/open", json!({"path": session.path}))
            .await,
    );
    run_fake_turn(&mut client, &reopened, "new message").await;
    let log = fixture.log_lines();
    assert!(!log.iter().any(|line| line.starts_with("revert_thread ")));
    let text = logged_inputs(&fixture).pop().unwrap();
    assert!(text.starts_with("Runtime context handoff (full_thread_summary)"));
    assert!(text.contains("retained") && text.ends_with("new message"));
    assert!(!text.contains("old message") && !text.contains("no native id"));
}

#[tokio::test]
async fn native_history_results_resume_the_fork_and_replay_the_original_without_handoff() {
    let fixture = Fixture::new();
    fixture.script(json!({
        "fork_thread": {"result": "copied-thread"},
        "revert_thread": {"result": null},
        "turns": [
            {"steps": [{"op": "native_turn", "id": "original-1"}]},
            {"steps": [{"op": "native_turn", "id": "original-2"}]},
            {"steps": [{"op": "native_turn", "id": "replacement"}]},
            {"steps": []},
        ]
    }));
    let mut client = fixture.client().await;
    let session = open_fake(&mut client, &fixture).await;
    let thread = &session.thread_id;
    let first = run_fake_turn(&mut client, &session, "retained").await;
    let second = run_fake_turn(&mut client, &session, "discarded").await;
    let at = json!({"thread_id": thread, "item_id": first});
    let fork = snapshot(client.ok("session/fork", at).await);
    assert_eq!(
        runtime_records(&fork, "runtime.thread").last().unwrap()["id"],
        "copied-thread"
    );
    assert!(
        fixture
            .log_lines()
            .iter()
            .any(|line| line.starts_with("start resume=copied-thread "))
    );
    let mut item = second;
    for method in ["session/branch", "session/rewind"] {
        let mut params = json!({"thread_id": thread, "item_id": item});
        if method == "session/rewind" {
            params["mode"] = json!("chat_only");
        }
        client.ok(method, params).await;
        let replay = current_snapshot(&mut client, &session).await;
        let EventKind::ThreadStarted {
            thread: history, ..
        } = &replay.events[0].event
        else {
            panic!("missing thread replay");
        };
        assert_eq!(history.turns.len(), 1);
        assert!(
            serde_json::to_string(&history.turns)
                .unwrap()
                .contains("retained")
        );
        item = run_fake_turn(&mut client, &session, "replacement").await;
    }
    assert!(runtime_records(&session, "runtime.handoff").is_empty());
    assert!(runtime_records(&fork, "runtime.handoff").is_empty());
    assert_eq!(runtime_records(&session, "runtime.thread").len(), 1);
    assert_eq!(
        fixture
            .log_lines()
            .iter()
            .filter(|line| line.starts_with("start "))
            .count(),
        2
    );
}

#[tokio::test]
async fn external_native_errors_leave_the_session_and_thread_unchanged() {
    let fixture = Fixture::new();
    fixture.script(json!({
        "fork_thread": {"error": "driver refused fork"},
        "revert_thread": {"error": "driver refused revert"},
        "turns": [
            {"steps": [{"op": "native_turn", "id": "native-1"}]},
            {"steps": [{"op": "native_turn", "id": "native-2"}]},
        ]
    }));
    let mut client = fixture.client().await;
    let session = open_fake(&mut client, &fixture).await;
    let first = run_fake_turn(&mut client, &session, "first").await;
    let second = run_fake_turn(&mut client, &session, "second").await;
    let before = std::fs::read(&session.path).unwrap();
    for (method, item, reason) in [
        ("session/fork", &first, "driver refused fork"),
        ("session/branch", &second, "driver refused revert"),
        ("session/rewind", &second, "driver refused revert"),
    ] {
        let mut params = json!({"thread_id": session.thread_id, "item_id": item});
        if method == "session/rewind" {
            params["mode"] = json!("chat_only");
        }
        let error = client.call(method, params).await.unwrap_err();
        assert_eq!(error["message"], reason, "{method}: {error}");
        assert_eq!(std::fs::read(&session.path).unwrap(), before, "{method}");
    }
    let sessions = client.ok("session/list", json!({"cwd": fixture.cwd})).await;
    assert_eq!(sessions.as_array().unwrap().len(), 1);
    let calls = fixture.log_lines();
    assert_eq!(
        calls
            .iter()
            .filter(|line| line.starts_with("start "))
            .count(),
        1
    );
    assert!(
        calls
            .iter()
            .any(|line| line == "fork_thread last=native-1 at_tip=false")
    );
    assert_eq!(
        calls
            .iter()
            .filter(|line| *line == "revert_thread before=native-2 last=native-1")
            .count(),
        2
    );
}

#[tokio::test]
async fn busy_gate_refuses_external_history_changes_without_writing_the_session() {
    for (step, reason) in [
        (json!({"op": "hang"}), "回合运行中"),
        (
            json!({"op": "approval", "tool": "bash", "values": ["echo SHOULD_NOT_ARRIVE"]}),
            "存在待决审批",
        ),
        (
            json!({"op": "subagent", "id": "child", "phase": "spawn"}),
            "后台子代理仍在运行",
        ),
    ] {
        let fixture = Fixture::new();
        fixture.script(json!({"turns": [{"steps": []}, {"steps": [step]}]}));
        let mut client = fixture.client().await;
        let session = open_fake(&mut client, &fixture).await;
        let thread = &session.thread_id.0;
        let item = run_fake_turn(&mut client, &session, "first").await;
        submit_op(&mut client, thread, user_input("busy")).await;
        client
            .until(|event| match step["op"].as_str().unwrap() {
                "hang" => matches!(
                    event,
                    EventKind::ItemCompleted {
                        item: Item::Known(KnownItem::UserMessage { .. }),
                        ..
                    }
                ),
                "approval" => matches!(event, EventKind::ApprovalRequested { .. }),
                _ => is_completed(event),
            })
            .await;

        let before = std::fs::read(&session.path).unwrap();
        for (method, params) in history_requests(thread, &item, thread) {
            let error = client.call(method, params).await.unwrap_err();
            assert!(
                error["message"].as_str().unwrap().contains(reason),
                "{method}: {error}"
            );
            assert_eq!(std::fs::read(&session.path).unwrap(), before, "{method}");
        }
    }
}

fn structure(events: &[tiechui_protocol::Event]) -> Vec<(String, String, Vec<String>)> {
    let describe = |item: &Item| match item {
        Item::Known(known) => serde_json::to_value(known).unwrap()["id"].to_string(),
        Item::Custom { kind, payload } => format!("{kind}:{}", payload["id"]),
    };
    let mut turns: Vec<(String, String, Vec<String>)> = vec![];
    for event in events {
        match &event.event {
            EventKind::ThreadStarted { thread, .. } => {
                turns = thread
                    .turns
                    .iter()
                    .map(|t| {
                        (
                            t.id.0.clone(),
                            format!("{:?}", t.status),
                            t.items.iter().map(describe).collect(),
                        )
                    })
                    .collect();
            }
            EventKind::TurnStarted { turn } => {
                turns.push((turn.id.0.clone(), "InProgress".into(), vec![]));
            }
            EventKind::ItemCompleted { turn_id, item } => {
                let turn = turns
                    .iter_mut()
                    .find(|t| t.0 == turn_id.0)
                    .expect("item outside a turn");
                let described = describe(item);
                let id = described.rsplit(':').next().unwrap().to_owned();
                match turn
                    .2
                    .iter()
                    .position(|d| d.rsplit(':').next() == Some(id.as_str()))
                {
                    Some(index) => turn.2[index] = described,
                    None => turn.2.push(described),
                }
            }
            EventKind::TurnCompleted { turn } => {
                let slot = turns
                    .iter_mut()
                    .find(|t| t.0 == turn.id.0)
                    .expect("unknown turn");
                *slot = (
                    turn.id.0.clone(),
                    format!("{:?}", turn.status),
                    turn.items.iter().map(describe).collect(),
                );
            }
            _ => {}
        }
    }
    turns
}

fn late_script() -> Value {
    json!({"turns": [{"steps": [
        {"op": "text", "text": "starting"},
        {"op": "subagent", "id": "a1", "name": "worker", "phase": "spawn"},
        {"op": "turn_end"},
        {"op": "sleep", "ms": 100},
        {"op": "subagent", "id": "a1", "phase": "output", "final": "completed", "steps": [
            {"op": "command", "command": "ls", "output": "a\n"},
            {"op": "text", "text": "child done"},
        ]},
        {"op": "approval", "tool": "bash", "values": ["touch x"], "agent": "a1"},
        {"op": "idle"},
    ]}]})
}

#[tokio::test]
async fn subagent_items_and_a_turn_after_turn_completed_have_one_structure_live_and_in_snapshots() {
    let fixture = Fixture::new();
    fixture.script(late_script());
    let mut client = fixture.client().await;
    let opened = open_fake(&mut client, &fixture).await;
    let thread = opened.thread_id.0.clone();
    let mut live: Vec<tiechui_protocol::Event> = opened.events.clone();
    client
        .ok(
            "session/submit",
            json!({"thread_id": thread, "op": user_input("go")}),
        )
        .await;
    live.extend(
        client
            .until(is_completed)
            .await
            .into_iter()
            .map(|e| e.event),
    );
    let seen = client
        .until(|kind| matches!(kind, EventKind::ApprovalRequested { .. }))
        .await;
    let approval = seen.last().unwrap().event.event.clone();
    live.extend(seen.into_iter().map(|e| e.event));
    let EventKind::ApprovalRequested {
        turn_id: Some(approval_turn),
        approval_id,
        request: ApprovalRequest::Permission { actor, .. },
    } = approval
    else {
        panic!("unexpected {approval:?}");
    };
    assert_eq!(actor.as_deref(), Some("a1"));

    let mid = snapshot(
        client
            .ok("session/snapshot", json!({"thread_id": thread}))
            .await,
    );
    let live_mid = structure(&live);
    assert_eq!(
        structure(&mid.events),
        live_mid,
        "mid-flight snapshot differs from live"
    );
    assert_eq!(live_mid.len(), 2, "{live_mid:?}");
    assert_eq!(live_mid[0].1, "Completed");
    assert_eq!(live_mid[1].0, approval_turn.0);
    assert_eq!(
        live_mid[1].1, "InProgress",
        "the derived turn stays open for its approval"
    );
    assert!(live_mid[1].2[0].starts_with("runtime.derived_turn:"));

    client
        .ok(
            "session/submit",
            json!({"thread_id": thread, "op": {"kind": "approval_response",
                "approval_id": approval_id, "decision": {"kind": "allow_once"}}}),
        )
        .await;
    live.extend(
        client
            .until(is_completed)
            .await
            .into_iter()
            .map(|e| e.event),
    );
    let done = snapshot(
        client
            .ok("session/snapshot", json!({"thread_id": thread}))
            .await,
    );
    let live_done = structure(&live);
    assert_eq!(
        structure(&done.events),
        live_done,
        "final snapshot differs from live"
    );
    assert_eq!(live_done[1].1, "Completed");

    let EventKind::ThreadStarted {
        thread: started, ..
    } = &done.events[0].event
    else {
        panic!("snapshot starts with {:?}", done.events[0].event);
    };
    let first = &started.turns[0];
    let derived = &started.turns[1];
    let marker =
        DerivedTurnMarker::from_item(&derived.items[0]).expect("derived turn marker first");
    assert_eq!(marker.derived_from, first.id);
    assert_eq!(marker.reason, DerivedReason::Subagent);
    let statuses: Vec<SubagentStatus> = first
        .items
        .iter()
        .chain(&derived.items)
        .filter_map(SubagentStatus::from_item)
        .collect();
    assert_eq!(
        statuses.len(),
        2,
        "one status item per update, per turn it arrived in"
    );
    assert_eq!(statuses[0].state, SubagentState::Running);
    assert_eq!(statuses[1].state, SubagentState::Completed);
    assert!(
        statuses
            .iter()
            .all(|s| s.agent_id == "a1" && s.parent_call_id.0 == "spawn-a1")
    );
    let children: Vec<SubagentItem> = derived
        .items
        .iter()
        .filter_map(SubagentItem::from_item)
        .collect();
    assert_eq!(children.len(), 3, "command call, its result and a text");
    assert!(
        children
            .iter()
            .all(|c| c.parent_call_id.0 == "spawn-a1" && c.agent_id == "a1")
    );
    assert!(first.items.iter().any(|item| matches!(item,
        Item::Known(KnownItem::ToolCall { id, name, .. }) if id.0 == "spawn-a1" && name == "spawn_agent")));
    assert_eq!(first.status, TurnStatus::Completed);
}

#[tokio::test]
async fn approval_answered_twice_at_once_reaches_the_backend_once() {
    let fixture = Fixture::new();
    fixture.script(json!({"turns": [{"steps": [
        {"op": "approval", "tool": "bash", "values": ["touch x"]},
    ]}]}));
    let mut client = fixture.client().await;
    let opened = open_fake(&mut client, &fixture).await;
    let thread = opened.thread_id.0.clone();
    client
        .ok(
            "session/submit",
            json!({"thread_id": thread, "op": user_input("go")}),
        )
        .await;
    let seen = client
        .until(|kind| matches!(kind, EventKind::ApprovalRequested { .. }))
        .await;
    let EventKind::ApprovalRequested { approval_id, .. } = &seen.last().unwrap().event.event else {
        unreachable!()
    };
    let answer = |decision: Value| {
        json!({"thread_id": thread, "op": {"kind": "approval_response",
            "approval_id": approval_id, "decision": decision}})
    };
    let first = client
        .send("session/submit", answer(json!({"kind": "allow_once"})))
        .await;
    let second = client
        .send(
            "session/submit",
            answer(json!({"kind": "deny", "reason": null})),
        )
        .await;
    client.reply(first).await.unwrap();
    client.reply(second).await.unwrap();
    client.until(is_completed).await;
    let answers: Vec<_> = fixture
        .log_lines()
        .into_iter()
        .filter(|line| line.starts_with("answer "))
        .collect();
    assert_eq!(answers.len(), 1, "{answers:?}");
}

#[tokio::test]
async fn reopening_by_path_restores_history_runtime_and_the_external_thread() {
    let fixture = Fixture::new();
    fixture.script(json!({"turns": [{"steps": [
        {"op": "text", "text": "remembered"},
        {"op": "usage", "input": 7, "output": 3},
    ]}]}));
    let (path, thread) = {
        let mut client = fixture.client().await;
        let opened = open_fake(&mut client, &fixture).await;
        client
            .ok(
                "session/submit",
                json!({"thread_id": opened.thread_id, "op": user_input("remember this")}),
            )
            .await;
        client.until(is_completed).await;
        let snap = snapshot(
            client
                .ok("session/snapshot", json!({"thread_id": opened.thread_id}))
                .await,
        );
        let usage = snap.events.iter().find_map(|e| match &e.event {
            EventKind::SessionUpdated { total, .. } => Some(*total),
            _ => None,
        });
        assert_eq!(
            usage.map(|u| (u.input, u.output)),
            Some((7, 3)),
            "snapshot keeps usage"
        );
        client
            .ok("session/close", json!({"thread_id": opened.thread_id}))
            .await;
        (opened.path, opened.thread_id)
    };
    let started: Vec<_> = fixture
        .log_lines()
        .into_iter()
        .filter(|line| line.starts_with("start "))
        .collect();
    assert_eq!(started.len(), 1);
    let external = started[0].rsplit("id=").next().unwrap().to_owned();

    let mut client = fixture.client().await;
    let listed: Vec<SessionSummary> =
        serde_json::from_value(client.ok("session/list", json!({"cwd": fixture.cwd})).await)
            .unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].runtime.as_deref(), Some("fake"));
    assert_eq!(listed[0].thread_id, thread);
    let reopened = snapshot(
        client
            .ok("session/open", json!({"path": path, "runtime": "chui"}))
            .await,
    );
    assert_eq!(reopened.runtime.as_deref(), Some("fake"));
    assert_eq!(reopened.thread_id, thread);
    let EventKind::ThreadStarted {
        thread: history, ..
    } = &reopened.events[0].event
    else {
        panic!("{:?}", reopened.events[0].event);
    };
    let text = serde_json::to_string(&history.turns).unwrap();
    assert!(
        text.contains("remember this") && text.contains("remembered"),
        "{text}"
    );
    let (total, context) = reopened
        .events
        .iter()
        .find_map(|e| match &e.event {
            EventKind::SessionUpdated { total, context, .. } => Some((*total, *context)),
            _ => None,
        })
        .unwrap();
    assert_eq!((total.input, total.output), (7, 3));
    assert_eq!(context.map(|c| c.input), Some(7));
    let starts: Vec<_> = fixture
        .log_lines()
        .into_iter()
        .filter(|line| line.starts_with("start "))
        .collect();
    assert_eq!(
        starts[1],
        format!("start resume={external} model=none id={external}")
    );
}

fn option_entries(path: &str) -> Vec<Value> {
    jsonl_entries(path)
        .into_iter()
        .filter(|entry| entry["custom_kind"] == "runtime.options")
        .map(|entry| entry["data"].clone())
        .collect()
}

async fn until_options(client: &mut Client, id: &str, expected: Value) {
    client
        .until(|kind| {
            matches!(kind, EventKind::SessionUpdated {
        model, thinking: None, runtime_options: Some(options), ..
    } if model.id == id && json!(options) == expected)
        })
        .await;
}

#[tokio::test]
async fn runtime_options_are_persisted_and_restored_when_reopened_by_path() {
    let fixture = Fixture::new();
    fixture.script(json!({"turns": []}));
    let (path, thread) = {
        let mut client = fixture.client().await;
        let opened = open_fake(&mut client, &fixture).await;
        assert_eq!(json!(opened.runtime_options), json!({"effort": "off"}));
        assert!(option_entries(&opened.path).is_empty());
        for (patch, expected) in [
            (json!({"effort": "high"}), json!({"effort": "high"})),
            (
                json!({"service_tier": "fast"}),
                json!({"effort": "high", "service_tier": "fast"}),
            ),
        ] {
            client
                .ok(
                    "session/submit",
                    json!({"thread_id": opened.thread_id,
                "op": {"kind": "set_runtime_options", "options": patch}}),
                )
                .await;
            until_options(&mut client, "fake-model", expected).await;
        }
        assert_eq!(
            option_entries(&opened.path),
            [
                json!({"runtime": "fake", "options": {"effort": "high"}}),
                json!({"runtime": "fake", "options": {"effort": "high", "service_tier": "fast"}})
            ]
        );
        client
            .ok("session/close", json!({"thread_id": opened.thread_id}))
            .await;
        (opened.path, opened.thread_id)
    };

    let mut client = fixture.client().await;
    let reopened = snapshot(client.ok("session/open", json!({"path": path})).await);
    assert_eq!(reopened.thread_id, thread);
    let expected = json!({"effort": "high", "service_tier": "fast"});
    assert_eq!(json!(reopened.runtime_options), expected);
    assert_eq!(
        fixture.log_lines().last().unwrap(),
        &format!("set_runtime_options {expected}")
    );
    client
        .ok("session/close", json!({"thread_id": thread}))
        .await;
    let overridden = client
        .ok(
            "session/open",
            json!({"path": path, "runtime_options": {"effort": "low"}}),
        )
        .await;
    assert_eq!(
        overridden["runtime_options"],
        json!({"effort": "low", "service_tier": "fast"})
    );
    assert_eq!(
        option_entries(&path).last().unwrap()["options"],
        overridden["runtime_options"]
    );
}

#[tokio::test]
async fn an_explicit_off_is_an_external_value_and_preserves_the_selected_speed() {
    let fixture = Fixture::new();
    fixture.script(json!({"turns": []}));
    let mut client = fixture.client().await;
    let opened = snapshot(
        client
            .ok(
                "session/open",
                json!({
                    "cwd": fixture.cwd, "runtime": "fake",
                    "runtime_options": {"effort":"medium", "service_tier":"fast"}
                }),
            )
            .await,
    );
    assert_eq!(
        json!(opened.runtime_options),
        json!({"effort":"medium", "service_tier":"fast"})
    );
    client
        .ok(
            "session/submit",
            json!({"thread_id": opened.thread_id,
        "op": {"kind": "set_runtime_options", "options": {"effort": "off"}}}),
        )
        .await;
    let expected = json!({"effort": "off", "service_tier": "fast"});
    until_options(&mut client, "fake-model", expected.clone()).await;
    assert_eq!(
        option_entries(&opened.path).last().unwrap()["options"],
        expected
    );
    client
        .ok("session/close", json!({"thread_id": opened.thread_id}))
        .await;
    let reopened = client
        .ok("session/open", json!({"path": opened.path}))
        .await;
    assert_eq!(reopened["runtime_options"], expected);
}

#[tokio::test]
async fn switching_models_restricts_both_options_without_overwriting_the_preference() {
    let fixture = Fixture::new();
    fixture.script(json!({"turns": []}));
    let mut client = fixture.client().await;
    let opened = open_fake(&mut client, &fixture).await;
    let submit = |op: Value| json!({"thread_id": opened.thread_id, "op": op});
    let model = |id: &str| json!({"kind": "set_model", "provider": "fake", "model": id});
    let options = json!({"effort": "high", "service_tier": "ultra_fast"});
    client
        .ok(
            "session/submit",
            submit(json!({"kind": "set_runtime_options", "options": options})),
        )
        .await;
    until_options(&mut client, "fake-model", options.clone()).await;
    client
        .ok("session/submit", submit(model("fake-small")))
        .await;
    until_options(&mut client, "fake-small", json!({"effort": "off"})).await;
    assert_eq!(
        option_entries(&opened.path),
        [json!({"runtime":"fake", "options":options})]
    );
    client
        .ok("session/submit", submit(model("fake-model")))
        .await;
    until_options(&mut client, "fake-model", options).await;
    assert_eq!(option_entries(&opened.path).len(), 1);
}

#[tokio::test]
async fn switching_to_native_and_back_keeps_external_options_out_of_native_thinking() {
    let fixture = Fixture::new();
    fixture.script(json!({"turns": []}));
    let mut client = fixture.client().await;
    let options = json!({"effort":"high","service_tier":"fast"});
    let opened = snapshot(
        client
            .ok(
                "session/open",
                json!({
                    "cwd": fixture.cwd, "runtime": "fake", "runtime_options": options
                }),
            )
            .await,
    );
    for runtime in ["chui", "fake"] {
        client
            .ok(
                "session/submit",
                json!({
                    "thread_id": opened.thread_id, "op": {"kind":"switch_runtime","runtime":runtime}
                }),
            )
            .await;
        let snap = snapshot(
            client
                .ok("session/snapshot", json!({"thread_id":opened.thread_id}))
                .await,
        );
        assert_eq!(snap.runtime.as_deref(), Some(runtime));
        if runtime == "chui" {
            assert_eq!(snap.runtime_options, None);
            assert!(snap.events.iter().any(
                |event| matches!(&event.event, EventKind::SessionUpdated {
                model, thinking: Some(_), runtime_options: None, ..
            } if model.runtime_options.is_none() && !model.thinking_levels.is_empty())
            ));
        } else {
            assert_eq!(json!(snap.runtime_options), options);
        }
    }
    assert_eq!(option_entries(&opened.path).len(), 1);
}

#[tokio::test]
async fn the_permissions_command_switches_the_mode_and_other_commands_reach_the_backend() {
    let fixture = Fixture::new();
    fixture.script(json!({"turns": []}));
    let mut client = fixture.client().await;
    let opened = open_fake(&mut client, &fixture).await;
    let initial_mode = opened.events.iter().find_map(|e| match &e.event {
        EventKind::Extension { name, data } if name == PERMISSION_MODE_EVENT => {
            data.as_str().map(str::to_owned)
        }
        _ => None,
    });
    assert_eq!(initial_mode.as_deref(), Some("rules"));
    let commands = opened
        .events
        .iter()
        .find_map(|e| match &e.event {
            EventKind::CommandsUpdated { commands } => Some(commands.clone()),
            _ => None,
        })
        .unwrap();
    let kinds: Vec<_> = commands.iter().map(|command| command.kind).collect();
    assert!(kinds.contains(&CommandKind::Skill), "{commands:?}");
    assert!(kinds.contains(&CommandKind::Command), "{commands:?}");

    client
        .ok(
            "session/submit",
            json!({"thread_id": opened.thread_id, "op": {"kind": "run_command", "name": "permissions", "arguments": "auto"}}),
        )
        .await;
    let events = client
        .until(|kind| {
            matches!(kind, EventKind::Extension { name, data }
                if name == PERMISSION_MODE_EVENT && *data == "auto")
        })
        .await;
    assert!(!events.is_empty());
    assert!(
        fixture
            .log_lines()
            .contains(&"run_command permissions auto".to_owned())
    );
    client
        .ok("session/close", json!({"thread_id": opened.thread_id}))
        .await;
    let reopened = snapshot(
        client
            .ok("session/open", json!({"path": opened.path}))
            .await,
    );
    let restored_mode = reopened.events.iter().rev().find_map(|e| match &e.event {
        EventKind::Extension { name, data } if name == PERMISSION_MODE_EVENT => {
            data.as_str().map(str::to_owned)
        }
        _ => None,
    });
    assert_eq!(restored_mode.as_deref(), Some("auto"));
}

#[tokio::test]
async fn a_bot_session_may_run_on_an_external_or_native_runtime_in_the_bot_home_dir() {
    let fixture = Fixture::new();
    fixture.script(json!({"turns": []}));
    let defaults = json!({"effort":"high", "service_tier":"fast"});
    let mut client = fixture.client().await;
    let bot: tiechui_protocol::app::BotRecord = serde_json::from_value(
        client
            .ok(
                "bots/create",
                json!({"name": "Runtime Bot", "runtime": "fake", "runtime_options": defaults}),
            )
            .await,
    )
    .unwrap();
    assert_eq!(bot.runtime, "fake");
    assert_eq!(json!(bot.runtime_options), defaults);
    let opened = snapshot(
        client
            .ok("session/open", json!({"cwd": bot.path, "runtime": "fake"}))
            .await,
    );
    assert_eq!(opened.runtime.as_deref(), Some("fake"));
    assert_eq!(
        std::fs::canonicalize(&opened.cwd).unwrap(),
        std::fs::canonicalize(&bot.path).unwrap()
    );
    let listed: Vec<SessionSummary> =
        serde_json::from_value(client.ok("session/list", json!({"cwd": bot.path})).await).unwrap();
    assert_eq!(listed.len(), 1, "{listed:?}");
    assert_eq!(listed[0].thread_id, opened.thread_id);
    assert_eq!(listed[0].runtime.as_deref(), Some("fake"));

    let reset: tiechui_protocol::app::BotResetHomeResult = serde_json::from_value(
        client
            .ok(
                "bots/reset_home",
                json!({"bot_id": bot.id, "runtime": "fake"}),
            )
            .await,
    )
    .unwrap();
    let reopened_reset = snapshot(
        client
            .ok("session/open", json!({"path": reset.session.path}))
            .await,
    );
    assert_eq!(reopened_reset.runtime.as_deref(), Some("fake"));
    assert_eq!(reopened_reset.thread_id, reset.session.thread_id);
    assert_eq!(json!(reopened_reset.runtime_options), defaults);

    let native = snapshot(client.ok("session/open", json!({"cwd": bot.path})).await);
    assert_eq!(native.runtime.as_deref(), Some("chui"));
    assert_eq!(native.cwd, opened.cwd);
    let error = client
        .call("session/open", json!({"cwd": bot.path, "runtime": "nope"}))
        .await
        .unwrap_err();
    assert!(
        error["message"]
            .as_str()
            .unwrap()
            .contains("unknown runtime nope"),
        "{error}"
    );
}

fn thread_turns(events: &[tiechui_protocol::Event]) -> Vec<(TurnStatus, Option<String>)> {
    let EventKind::ThreadStarted { thread, .. } = &events[0].event else {
        panic!("expected ThreadStarted first: {:?}", events[0].event);
    };
    thread
        .turns
        .iter()
        .map(|turn| (turn.status, turn.error.clone()))
        .collect()
}

fn jsonl_entries(path: &str) -> Vec<Value> {
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect()
}

fn write_jsonl(path: &str, entries: &[Value]) {
    let body = entries
        .iter()
        .map(|entry| serde_json::to_string(entry).unwrap())
        .collect::<Vec<_>>()
        .join("\n");
    std::fs::write(path, format!("{body}\n")).unwrap();
}

#[tokio::test]
async fn reopening_restores_distinct_failed_errors_interrupted_and_completed_turns() {
    let fixture = Fixture::new();
    fixture.script(json!({"turns": [
        {"steps": [{"op": "text", "text": "ok"}]},
    ]}));
    let path = {
        let mut client = fixture.client().await;
        let opened = open_fake(&mut client, &fixture).await;
        let thread = opened.thread_id.0.clone();

        let mut completed = Vec::new();
        for prompt in ["turn 1", "turn 2"] {
            client
                .ok(
                    "session/submit",
                    json!({"thread_id": thread, "op": user_input(prompt)}),
                )
                .await;
            let seen = client.until(is_completed).await;
            let EventKind::TurnCompleted { turn } = &seen.last().unwrap().event.event else {
                unreachable!()
            };
            completed.push((turn.status, turn.error.clone()));
        }
        assert_eq!(
            completed,
            vec![
                (TurnStatus::Completed, None),
                (TurnStatus::Failed, Some("the script has no turn 1".into())),
            ]
        );
        client
            .ok("session/close", json!({"thread_id": thread}))
            .await;
        opened.path
    };

    fixture.script(json!({"turns": [
        {"steps": [{"op": "turn_end", "status": "interrupted"}]},
        {"steps": [{"op": "text", "text": "ok again"}]},
    ]}));
    let expected = vec![
        (TurnStatus::Completed, None),
        (TurnStatus::Failed, Some("the script has no turn 1".into())),
        (TurnStatus::Interrupted, None),
        (TurnStatus::Completed, None),
        (TurnStatus::Failed, Some("the script has no turn 2".into())),
    ];
    {
        let mut client = fixture.client().await;
        let reopened = snapshot(client.ok("session/open", json!({"path": path})).await);
        let thread = reopened.thread_id.0.clone();
        assert_eq!(thread_turns(&reopened.events), expected[..2]);

        for prompt in ["turn 3", "turn 4", "turn 5"] {
            client
                .ok(
                    "session/submit",
                    json!({"thread_id": thread, "op": user_input(prompt)}),
                )
                .await;
            client.until(is_completed).await;
        }
        let snap = snapshot(
            client
                .ok("session/snapshot", json!({"thread_id": thread}))
                .await,
        );
        assert_eq!(thread_turns(&snap.events), expected);
        client
            .ok("session/close", json!({"thread_id": thread}))
            .await;
    }

    let mut client = fixture.client().await;
    let reopened = snapshot(client.ok("session/open", json!({"path": path})).await);
    assert_eq!(thread_turns(&reopened.events), expected);
}

#[tokio::test]
async fn derived_turn_persists_turn_end_and_crash_truncated_derived_turn_reopens_interrupted() {
    let fixture = Fixture::new();
    fixture.script(late_script());
    let path = {
        let mut client = fixture.client().await;
        let opened = open_fake(&mut client, &fixture).await;
        let thread = opened.thread_id.0.clone();
        client
            .ok(
                "session/submit",
                json!({"thread_id": thread, "op": user_input("go")}),
            )
            .await;
        client.until(is_completed).await;
        let seen = client
            .until(|kind| matches!(kind, EventKind::ApprovalRequested { .. }))
            .await;
        let EventKind::ApprovalRequested { approval_id, .. } = &seen.last().unwrap().event.event
        else {
            unreachable!()
        };
        client
            .ok(
                "session/submit",
                json!({"thread_id": thread, "op": {"kind": "approval_response",
                    "approval_id": approval_id, "decision": {"kind": "allow_once"}}}),
            )
            .await;
        client.until(is_completed).await;
        client
            .ok("session/close", json!({"thread_id": thread}))
            .await;
        opened.path
    };

    let entries = jsonl_entries(&path);
    let turn_ends: Vec<_> = entries
        .iter()
        .filter(|entry| {
            entry.get("custom_kind").and_then(Value::as_str) == Some("runtime.turn_end")
        })
        .collect();
    assert_eq!(
        turn_ends.len(),
        2,
        "both root and derived turns persist runtime.turn_end: {turn_ends:?}"
    );

    let mut client = fixture.client().await;
    let reopened = snapshot(client.ok("session/open", json!({"path": path})).await);
    assert_eq!(
        thread_turns(&reopened.events),
        vec![(TurnStatus::Completed, None), (TurnStatus::Completed, None)]
    );
    client
        .ok("session/close", json!({"thread_id": reopened.thread_id}))
        .await;

    let truncated = entries[..entries.len() - 1].to_vec();
    write_jsonl(&path, &truncated);
    let crashed = snapshot(client.ok("session/open", json!({"path": path})).await);
    assert_eq!(
        thread_turns(&crashed.events),
        vec![
            (TurnStatus::Completed, None),
            (TurnStatus::Interrupted, None),
        ]
    );
}

#[tokio::test]
async fn crash_truncated_new_session_and_legacy_session_reopen_with_expected_statuses() {
    let fixture = Fixture::new();
    fixture.script(json!({"turns": [
        {"steps": [{"op": "text", "text": "hello"}]},
    ]}));
    let path = {
        let mut client = fixture.client().await;
        let opened = open_fake(&mut client, &fixture).await;
        client
            .ok(
                "session/submit",
                json!({"thread_id": opened.thread_id, "op": user_input("first")}),
            )
            .await;
        client.until(is_completed).await;
        client
            .ok("session/close", json!({"thread_id": opened.thread_id}))
            .await;
        opened.path
    };

    let entries = jsonl_entries(&path);
    assert_eq!(
        entries
            .last()
            .and_then(|e| e.get("custom_kind"))
            .and_then(Value::as_str),
        Some("runtime.turn_end")
    );

    let crashed_entries = entries[..entries.len() - 1].to_vec();
    write_jsonl(&path, &crashed_entries);
    let mut client = fixture.client().await;
    let crashed = snapshot(client.ok("session/open", json!({"path": path})).await);
    assert_eq!(
        thread_turns(&crashed.events),
        vec![(TurnStatus::Interrupted, None)]
    );
    client
        .ok("session/close", json!({"thread_id": crashed.thread_id}))
        .await;

    let mut legacy_entries = crashed_entries;
    for entry in &mut legacy_entries {
        if entry.get("custom_kind").and_then(Value::as_str) == Some("runtime.thread")
            && let Some(data) = entry.get_mut("data").and_then(Value::as_object_mut)
        {
            data.remove("turn_end");
        }
    }
    write_jsonl(&path, &legacy_entries);

    let legacy = snapshot(client.ok("session/open", json!({"path": path})).await);
    assert_eq!(
        thread_turns(&legacy.events),
        vec![(TurnStatus::Completed, None)]
    );
    client
        .ok(
            "session/submit",
            json!({"thread_id": legacy.thread_id, "op": user_input("second")}),
        )
        .await;
    client.until(is_completed).await;
    client
        .ok("session/close", json!({"thread_id": legacy.thread_id}))
        .await;

    let upgraded = jsonl_entries(&path);
    let reopened = snapshot(client.ok("session/open", json!({"path": path})).await);
    assert_eq!(
        thread_turns(&reopened.events),
        vec![(TurnStatus::Completed, None), (TurnStatus::Completed, None)]
    );
    client
        .ok("session/close", json!({"thread_id": reopened.thread_id}))
        .await;

    write_jsonl(&path, &upgraded[..upgraded.len() - 1]);
    let legacy_then_crashed = snapshot(client.ok("session/open", json!({"path": path})).await);
    assert_eq!(
        thread_turns(&legacy_then_crashed.events),
        vec![
            (TurnStatus::Completed, None),
            (TurnStatus::Interrupted, None),
        ]
    );
}

#[tokio::test]
async fn async_steer_does_not_block_approval_and_rejected_steer_runs_as_follow_up() {
    let fixture = Fixture::new();
    fixture.script(json!({
        "steer": "reject",
        "steer_delay_ms": 500,
        "turns": [
            {"steps": [
                {"op": "approval", "tool": "bash", "values": ["touch x"]},
                {"op": "text", "text": "turn 1 done"},
            ]},
            {"steps": [
                {"op": "text", "text": "turn 2 ran"},
            ]}
        ]
    }));
    let mut client = fixture.client().await;
    let opened = open_fake(&mut client, &fixture).await;
    let thread = opened.thread_id.0.clone();

    client
        .ok(
            "session/submit",
            json!({"thread_id": thread, "op": user_input("first")}),
        )
        .await;
    let seen = client
        .until(|kind| matches!(kind, EventKind::ApprovalRequested { .. }))
        .await;
    let EventKind::ApprovalRequested { approval_id, .. } = &seen.last().unwrap().event.event else {
        unreachable!()
    };

    let steer_sent = std::time::Instant::now();
    client
        .ok(
            "session/submit",
            json!({"thread_id": thread, "op": {
                "kind": "user_input",
                "delivery": "steer",
                "content": [{"kind": "text", "text": "second"}]
            }}),
        )
        .await;
    client
        .ok(
            "session/submit",
            json!({"thread_id": thread, "op": {
                "kind": "approval_response",
                "approval_id": approval_id,
                "decision": {"kind": "allow_once"}
            }}),
        )
        .await;
    client
        .until(|kind| matches!(kind, EventKind::ApprovalResolved { .. }))
        .await;
    assert!(
        steer_sent.elapsed() < std::time::Duration::from_millis(400),
        "approval response waited for pending steer: {:?}",
        steer_sent.elapsed()
    );

    client.until(is_completed).await;
    let second = client.until(is_completed).await;
    assert!(
        second.iter().any(|e| matches!(
            &e.event.event,
            EventKind::ItemCompleted {
                item: Item::Known(KnownItem::AssistantMessage { text, .. }),
                ..
            } if text == "turn 2 ran"
        )),
        "rejected async steer did not run as follow-up: {second:?}"
    );
}

fn user_client_ids(items: impl IntoIterator<Item = Item>) -> Vec<Option<String>> {
    items
        .into_iter()
        .filter_map(|item| match item {
            Item::Known(KnownItem::UserMessage { client_id, .. }) => Some(client_id),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn editing_a_paused_external_message_preserves_attachments_identity_and_execution_options() {
    let fixture = Fixture::new();
    fixture.script(json!({"turns": []}));
    let mut client = fixture.client().await;
    let options = json!({"effort":"high","service_tier":"fast"});
    let opened = snapshot(
        client
            .ok(
                "session/open",
                json!({
                    "cwd":fixture.cwd,"runtime":"fake","runtime_options":options
                }),
            )
            .await,
    );
    let submit = |op: Value| json!({"thread_id":opened.thread_id, "op":op});
    client
        .ok(
            "session/submit",
            submit(json!({"kind":"set_queue_paused","paused":true})),
        )
        .await;
    let attachments = "<pasted-text label=\"one\">\nfirst\n</pasted-text>\n\n<pasted-text-2 label=\"two\">\nsecond </pasted-text>\n</pasted-text-2>";
    let original = format!("{attachments}\n\nB");
    let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg==";
    let submitted = client.ok("session/submit", submit(json!({
        "kind":"user_input","delivery":"follow_up","client_id":"client-B",
        "content":[{"kind":"text","text":original},{"kind":"image","mime_type":"image/png","data":png}]
    }))).await;
    let events = client
        .until(|event| {
            matches!(event,
        EventKind::QueueUpdated { paused: true, follow_up, .. } if follow_up.len() == 1)
        })
        .await;
    let EventKind::QueueUpdated { follow_up, .. } = &events.last().unwrap().event.event else {
        unreachable!()
    };
    let input = &follow_up[0];
    assert_eq!(json!(input.submission_id), submitted["submission_id"]);
    assert_eq!(input.client_id.as_deref(), Some("client-B"));
    assert_eq!(
        json!(input.target),
        json!({"runtime":"fake","provider":"fake","model":"fake-model","runtime_options":options})
    );
    assert_eq!(json!(input.content)[1]["kind"], "image");

    client
        .ok(
            "session/submit",
            submit(json!({"kind":"set_runtime_options","options":{"effort":"low"}})),
        )
        .await;
    until_options(
        &mut client,
        "fake-model",
        json!({"effort":"low","service_tier":"fast"}),
    )
    .await;
    client
        .ok(
            "session/submit",
            submit(json!({"kind":"edit_queued","message_id":input.message_id,"text":"B edited"})),
        )
        .await;
    let rejected = client
        .call(
            "session/submit",
            submit(json!({"kind":"send_queued_now","message_id":input.message_id})),
        )
        .await
        .unwrap_err();
    assert_eq!(rejected["data"]["kind"], "target_mismatch");
    let view = client
        .ok(
            "session/open",
            json!({"path":opened.path,"defer_images":true}),
        )
        .await;
    let queue = view["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| &e["event"])
        .find(|e| e["kind"] == "queue_updated")
        .unwrap();
    let mut expected = json!(input);
    expected["content"][0]["text"] = json!(format!("{attachments}\n\nB edited"));
    assert_eq!(
        queue,
        &json!({"kind":"queue_updated","paused":true,"pause_reason":"user","steering":[],"follow_up":[expected]})
    );
    assert!(
        !fixture
            .log_lines()
            .iter()
            .any(|line| line.starts_with("start_turn ") || line.starts_with("steer "))
    );
}

#[tokio::test]
async fn send_all_keeps_the_paused_external_batch_and_stops_at_the_first_option_change() {
    let fixture = Fixture::new();
    fixture.script(json!({"turns":[
        {"steps":[{"op":"approval","tool":"bash","values":["echo SHOULD_NOT_ARRIVE"]}]},
        {"steps":[{"op":"text","text":"merged"}]},
        {"steps":[{"op":"text","text":"separate"}]}
    ]}));
    let mut client = fixture.client().await;
    let opened = open_fake(&mut client, &fixture).await;
    let submit = |op: Value| json!({"thread_id":opened.thread_id, "op":op});
    let pause = |paused| submit(json!({"kind":"set_queue_paused","paused":paused}));
    let effort =
        |value: &str| submit(json!({"kind":"set_runtime_options","options":{"effort":value}}));
    client
        .ok("session/submit", submit(user_input("start")))
        .await;
    let gate = client
        .until(|e| matches!(e, EventKind::ApprovalRequested { .. }))
        .await;
    let EventKind::ApprovalRequested { approval_id, .. } = &gate.last().unwrap().event.event else {
        unreachable!()
    };
    client.ok("session/submit", pause(true)).await;
    let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg==";
    let pasted = "<pasted-text label=\"clip\">\nkeep\n</pasted-text>\n\nB";
    for (id, text) in [("client-A", "A"), ("client-B", pasted)] {
        client.ok("session/submit", submit(json!({
            "kind":"user_input","delivery":"follow_up","client_id":id,
            "content":[{"kind":"text","text":text},{"kind":"image","mime_type":"image/png","data":png}]
        }))).await;
    }
    client.ok("session/submit", effort("high")).await;
    until_options(&mut client, "fake-model", json!({"effort":"high"})).await;
    client.ok("session/submit", submit(user_input("C"))).await;
    let events = client
        .until(|e| {
            matches!(e, EventKind::QueueUpdated {
        follow_up, paused:true, ..
    } if follow_up.len() == 3)
        })
        .await;
    let EventKind::QueueUpdated { follow_up, .. } = &events.last().unwrap().event.event else {
        unreachable!()
    };
    let [a, b, c] = follow_up.as_slice() else {
        unreachable!()
    };
    assert_eq!(a.target, b.target);
    assert_ne!(b.target, c.target);
    client
        .ok(
            "session/submit",
            submit(json!({"kind":"approval_response","approval_id":approval_id,
        "decision":{"kind":"allow_once"}})),
        )
        .await;
    client.until(is_completed).await;
    let send = submit(json!({"kind":"send_all_queued","message_id":a.message_id}));
    let stale = submit(json!({"kind":"send_all_queued","message_id":b.message_id}));
    for (request, reason) in [(stale, "not_queue_head"), (send.clone(), "target_mismatch")] {
        let error = client.call("session/submit", request).await.unwrap_err();
        assert_eq!(error["code"], -32012);
        assert_eq!(error["data"]["kind"], reason);
    }
    let view = snapshot(client.ok("session/open", json!({"path":opened.path})).await);
    assert!(view.events.iter().any(|e| matches!(&e.event,
        EventKind::QueueUpdated { paused:true, follow_up: remaining, .. } if remaining == follow_up)));
    client.ok("session/submit", effort("off")).await;
    until_options(&mut client, "fake-model", json!({"effort":"off"})).await;
    client.ok("session/submit", send.clone()).await;
    let done = client.until(is_completed).await;
    let EventKind::TurnCompleted { turn } = &done.last().unwrap().event.event else {
        unreachable!()
    };
    let receipts = |turn: &tiechui_protocol::Turn| {
        turn.items
            .iter()
            .filter_map(|item| match item {
                Item::Known(KnownItem::UserMessage {
                    message_id,
                    client_id,
                    content,
                    ..
                }) => Some(json!([message_id, client_id, content])),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    let merged = vec![
        json!([a.message_id, "client-A", a.content]),
        json!([b.message_id, "client-B", b.content]),
    ];
    assert_eq!(receipts(turn), merged);
    let stale = client.call("session/submit", send).await.unwrap_err();
    assert_eq!(stale["data"]["kind"], "message_not_found");
    let view = snapshot(
        client
            .ok("session/snapshot", json!({"thread_id":opened.thread_id}))
            .await,
    );
    assert!(view.events.iter().any(|e| matches!(&e.event,
        EventKind::QueueUpdated { paused:true, follow_up, .. } if follow_up.as_slice() == std::slice::from_ref(c))));
    client.ok("session/submit", effort("high")).await;
    until_options(&mut client, "fake-model", json!({"effort":"high"})).await;
    client.ok("session/submit", pause(false)).await;
    client.until(is_completed).await;
    client
        .ok("session/close", json!({"thread_id":opened.thread_id}))
        .await;
    let replay = snapshot(client.ok("session/open", json!({"path":opened.path})).await);
    let EventKind::ThreadStarted { thread, .. } = &replay.events[0].event else {
        unreachable!()
    };
    assert_eq!(thread.turns.len(), 3);
    assert_eq!(receipts(&thread.turns[1]), merged);
    assert_eq!(
        receipts(&thread.turns[2]),
        [json!([c.message_id, null, c.content])]
    );
    let delivered: Vec<_> = fixture
        .log_lines()
        .into_iter()
        .filter(|line| line.starts_with("start_turn ") || line.starts_with("steer "))
        .collect();
    assert_eq!(
        delivered,
        [
            r#"start_turn "start""#.to_owned(),
            format!("start_turn {}", json!(format!("A\n\n{pasted}"))),
            r#"start_turn "C""#.to_owned()
        ]
    );
}

#[tokio::test]
async fn send_now_injects_only_the_selected_message_and_resume_drains_the_rest() {
    let fixture = Fixture::new();
    fixture.script(json!({"turns":[
        {"steps":[{"op":"approval","tool":"bash","values":["echo SHOULD_NOT_ARRIVE"]}]},
        {"steps":[{"op":"text","text":"done"}]}
    ]}));
    let mut client = fixture.client().await;
    let opened = open_fake(&mut client, &fixture).await;
    let submit = |op: Value| json!({"thread_id":opened.thread_id, "op":op});
    client
        .ok("session/submit", submit(user_input("start")))
        .await;
    let events = client
        .until(|kind| matches!(kind, EventKind::ApprovalRequested { .. }))
        .await;
    let EventKind::ApprovalRequested { approval_id, .. } = &events.last().unwrap().event.event
    else {
        unreachable!()
    };
    let pause = |paused: bool| submit(json!({"kind":"set_queue_paused","paused":paused}));
    client.ok("session/submit", pause(true)).await;
    for text in ["A", "B", "C"] {
        client.ok("session/submit", submit(user_input(text))).await;
    }
    let queued = client
        .until(|kind| {
            matches!(kind, EventKind::QueueUpdated {
        follow_up, paused: true, ..
    } if follow_up.len() == 3)
        })
        .await;
    let EventKind::QueueUpdated { follow_up, .. } = &queued.last().unwrap().event.event else {
        unreachable!()
    };
    let [a, b, c] = follow_up.as_slice() else {
        unreachable!()
    };
    client
        .ok(
            "session/submit",
            submit(json!({"kind":"delete_queued","message_id":c.message_id})),
        )
        .await;
    let send = submit(json!({"kind":"send_queued_now","message_id":b.message_id}));
    client.ok("session/submit", send.clone()).await;
    let duplicate = client.call("session/submit", send).await.unwrap_err();
    assert_eq!(duplicate["data"]["kind"], "message_not_found");
    client
        .ok(
            "session/submit",
            submit(json!({"kind":"approval_response","approval_id":approval_id,
        "decision":{"kind":"allow_once"}})),
        )
        .await;
    client.until(is_completed).await;
    let paused = snapshot(
        client
            .ok("session/snapshot", json!({"thread_id":opened.thread_id}))
            .await,
    );
    assert!(paused.events.iter().any(|event| matches!(&event.event,
        EventKind::QueueUpdated { steering, follow_up, paused: true, .. }
            if steering.is_empty() && follow_up.as_slice() == std::slice::from_ref(a))));
    client.ok("session/submit", pause(false)).await;
    client.until(is_completed).await;
    let log = fixture.log_lines();
    let delivered: Vec<_> = log
        .iter()
        .filter(|s| s.starts_with("start_turn ") || s.starts_with("steer "))
        .map(String::as_str)
        .collect();
    assert_eq!(
        delivered,
        [r#"start_turn "start""#, "steer B", r#"start_turn "A""#]
    );
    client
        .ok("session/close", json!({"thread_id":opened.thread_id}))
        .await;
    let replay = snapshot(client.ok("session/open", json!({"path":opened.path})).await);
    let EventKind::ThreadStarted { thread, .. } = &replay.events[0].event else {
        unreachable!()
    };
    let ids: Vec<_> = thread
        .turns
        .iter()
        .flat_map(|turn| &turn.items)
        .filter_map(|item| match item {
            Item::Known(KnownItem::UserMessage { message_id, .. }) => message_id.as_ref(),
            _ => None,
        })
        .collect();
    assert_eq!(ids.len(), 3);
    assert_eq!(ids[1..], [&b.message_id, &a.message_id]);
}

#[tokio::test]
async fn client_id_is_echoed_on_external_user_messages_queue_steer_and_reopen() {
    let fixture = Fixture::new();
    fixture.script(json!({
        "turns": [
            {"steps": [
                {"op": "approval", "tool": "bash", "values": ["touch x"]},
                {"op": "text", "text": "turn 1 done"},
            ]},
            {"steps": [{"op": "text", "text": "turn 2 ran"}]}
        ]
    }));
    let mut client = fixture.client().await;
    let opened = open_fake(&mut client, &fixture).await;
    let thread = opened.thread_id.0.clone();
    let input = |text: &str, delivery: &str, client_id: &str| {
        json!({"thread_id": thread, "op": {"kind": "user_input", "delivery": delivery,
            "client_id": client_id, "content": [{"kind": "text", "text": text}]}})
    };
    client
        .ok("session/submit", input("first", "follow_up", "c-1"))
        .await;
    let mut events = client
        .until(|kind| matches!(kind, EventKind::ApprovalRequested { .. }))
        .await;
    let EventKind::ApprovalRequested { approval_id, .. } = &events.last().unwrap().event.event
    else {
        unreachable!()
    };
    let approval_id = approval_id.clone();
    client
        .ok("session/submit", input("steered", "steer", "c-2"))
        .await;
    client
        .ok("session/submit", input("queued", "follow_up", "c-3"))
        .await;
    events.extend(
        client
            .until(|kind| {
                matches!(kind, EventKind::QueueUpdated { follow_up, .. }
                    if follow_up.iter().any(|q| q.client_id.as_deref() == Some("c-3")))
            })
            .await,
    );
    client
        .ok(
            "session/submit",
            json!({"thread_id": thread, "op": {
                "kind": "approval_response",
                "approval_id": approval_id,
                "decision": {"kind": "allow_once"}
            }}),
        )
        .await;
    events.extend(client.until(is_completed).await);
    events.extend(client.until(is_completed).await);
    let live = user_client_ids(events.iter().filter_map(|e| match &e.event.event {
        EventKind::ItemCompleted { item, .. } => Some(item.clone()),
        _ => None,
    }));
    for id in ["c-1", "c-2", "c-3"] {
        assert!(
            live.contains(&Some(id.to_owned())),
            "{id} missing in {live:?}"
        );
    }

    client
        .ok("session/close", json!({"thread_id": thread}))
        .await;
    let reopened = snapshot(
        client
            .ok("session/open", json!({"path": opened.path}))
            .await,
    );
    let EventKind::ThreadStarted {
        thread: history, ..
    } = &reopened.events[0].event
    else {
        panic!("{:?}", reopened.events[0].event);
    };
    let replayed = user_client_ids(history.turns.iter().flat_map(|turn| turn.items.clone()));
    for id in ["c-1", "c-2", "c-3"] {
        assert!(
            replayed.contains(&Some(id.to_owned())),
            "{id} missing in {replayed:?}"
        );
    }
}

#[tokio::test]
async fn delayed_end_snapshot_emits_turn_completed_immediately_while_turn_changes_waits() {
    let fixture = Fixture::new();
    let git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .current_dir(&fixture.cwd)
            .args(args)
            .env("GIT_AUTHOR_NAME", "Tiechui")
            .env("GIT_AUTHOR_EMAIL", "tiechui@example.com")
            .env("GIT_COMMITTER_NAME", "Tiechui")
            .env("GIT_COMMITTER_EMAIL", "tiechui@example.com")
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
    };
    git(&["init", "-q"]);
    std::fs::write(fixture.cwd.join("note.txt"), "before\n").unwrap();
    git(&["add", "."]);
    git(&["commit", "-q", "-m", "init"]);

    fixture.script(json!({"turns": [
        {"steps": [{"op": "text", "text": "done 1"}]},
        {"steps": [{"op": "text", "text": "done 2"}]}
    ]}));
    let mut client = fixture
        .client_with_env(
            support::minimal_search_path(&[]),
            &[("CHUI_EXTERNAL_END_SNAPSHOT_DELAY_MS", "500")],
        )
        .await;
    let opened = open_fake(&mut client, &fixture).await;
    let thread = opened.thread_id.0.clone();

    client
        .ok(
            "session/submit",
            json!({"thread_id": thread, "op": user_input("turn 1")}),
        )
        .await;
    let before_done = client
        .until(|kind| {
            matches!(
                kind,
                EventKind::ItemCompleted {
                    item: Item::Known(KnownItem::AssistantMessage { .. }),
                    ..
                }
            )
        })
        .await;
    let after_msg = std::time::Instant::now();
    let item1 = before_done
        .iter()
        .find_map(|e| match &e.event.event {
            EventKind::ItemCompleted {
                item: Item::Known(KnownItem::UserMessage { id, .. }),
                ..
            } => Some(id.0.clone()),
            _ => None,
        })
        .unwrap();

    client.until(is_completed).await;
    let completed_latency = after_msg.elapsed();
    assert!(
        completed_latency < std::time::Duration::from_millis(50),
        "TurnCompleted waited on end snapshot: {completed_latency:?}"
    );

    let after_done = std::time::Instant::now();
    let changes = client
        .ok(
            "turn/changes",
            json!({"thread_id": thread, "item_id": item1}),
        )
        .await;
    assert!(
        after_done.elapsed() >= std::time::Duration::from_millis(400),
        "turn/changes did not wait for delayed end snapshot: {:?}",
        after_done.elapsed()
    );
    assert_eq!(changes, json!({"changes": [], "reverted": false}));
}

#[cfg(unix)]
#[tokio::test]
async fn external_fake_bot_session_cli_commands_steer_interrupt_enforce_credentials_and_cleanup() {
    use std::os::unix::fs::PermissionsExt;
    use tiechui_protocol::ApprovalDecision;
    use tiechui_protocol::app::BotRecord;

    let fixture = Fixture::new();

    let no_cred = support::command()
        .env("HOME", fixture.root.path())
        .env("TIECHUI_HOME", &fixture.home)
        .env_remove("CHUI_BOT_SESSION_FILE")
        .args(["bot", "session", "list"])
        .output()
        .await
        .unwrap();
    assert!(!no_cred.status.success(), "expected non-Bot CLI to fail");
    assert!(
        !String::from_utf8_lossy(&no_cred.stderr).trim().is_empty(),
        "expected stderr diagnostic when CHUI_BOT_SESSION_FILE is absent"
    );

    fixture.script(json!({
        "steer": "accept",
        "turns": [
            { "steps": [{ "op": "hang" }] }
        ]
    }));

    let mut client = fixture.client().await;

    let target = open_fake(&mut client, &fixture).await;
    let target_id = target.thread_id.0.clone();
    client
        .ok(
            "session/submit",
            json!({ "thread_id": &target_id, "op": user_input("target working") }),
        )
        .await;
    client
        .until(|kind| matches!(kind, EventKind::TurnStarted { .. }))
        .await;

    let bot: BotRecord = serde_json::from_value(
        client
            .ok(
                "bots/create",
                json!({ "name": "外部巡检 Bot", "runtime": "fake" }),
            )
            .await,
    )
    .unwrap();
    let agents_md = std::fs::read_to_string(bot.path.join("AGENTS.md")).unwrap();
    assert!(agents_md.contains("bot session list"), "{agents_md}");
    assert!(agents_md.contains("bot session read"), "{agents_md}");
    assert!(agents_md.contains("bot session send"), "{agents_md}");
    assert!(agents_md.contains("bot session stop"), "{agents_md}");

    let chui_bin = env!("CARGO_BIN_EXE_chui");
    let env_dump_path = fixture.root.path().join("bot-subproc-env.txt");
    let list_out_path = fixture.root.path().join("bot-list.json");
    let read_out_path = fixture.root.path().join("bot-read.json");

    let inspect_cmd = format!(
        "env > '{}' && '{}' bot session list --json > '{}' && '{}' bot session read '{}' --limit 5 --json > '{}'",
        env_dump_path.display(),
        chui_bin,
        list_out_path.display(),
        chui_bin,
        target_id,
        read_out_path.display()
    );
    let intervene_cmd = format!(
        "'{}' bot session send '{}' '外部插话纠偏' && '{}' bot session stop '{}'",
        chui_bin, target_id, chui_bin, target_id
    );

    fixture.script(json!({
        "turns": [
            {
                "steps": [
                    { "op": "command", "command": inspect_cmd, "exec": true },
                    { "op": "approval", "tool": "bash", "values": [&intervene_cmd] },
                    { "op": "command", "command": intervene_cmd, "exec": true },
                    { "op": "text", "text": "external intervention complete" }
                ]
            }
        ]
    }));

    let bot_snap: Snapshot = snapshot(
        client
            .ok(
                "session/open",
                json!({ "cwd": bot.path, "runtime": "fake" }),
            )
            .await,
    );
    let bot_sess_id = bot_snap.thread_id.0.clone();
    let cred_file = fixture
        .home
        .join("run")
        .join(format!("bot-session-{bot_sess_id}.json"));
    assert!(cred_file.is_file(), "missing {}", cred_file.display());
    let mode = std::fs::metadata(&cred_file).unwrap().permissions().mode() & 0o7777;
    assert_eq!(mode, 0o600);
    let saved_cred_bytes = std::fs::read(&cred_file).unwrap();
    let cred_val: Value = serde_json::from_slice(&saved_cred_bytes).unwrap();
    let token_str = cred_val["token"].as_str().unwrap().to_owned();

    client
        .ok(
            "session/submit",
            json!({ "thread_id": &bot_sess_id, "op": user_input("巡检并中断卡死会话") }),
        )
        .await;
    let approval_events = client
        .until(|kind| matches!(kind, EventKind::ApprovalRequested { .. }))
        .await;
    let approval_id = approval_events
        .iter()
        .find_map(|ev| match &ev.event.event {
            EventKind::ApprovalRequested { approval_id, .. } => Some(approval_id.clone()),
            _ => None,
        })
        .unwrap();
    client
        .ok(
            "session/submit",
            json!({
                "thread_id": &bot_sess_id,
                "op": {
                    "kind": "approval_response",
                    "approval_id": approval_id,
                    "decision": ApprovalDecision::AllowOnce
                }
            }),
        )
        .await;

    let mut saw_target_interrupted = false;
    let mut saw_bot_completed = false;
    while !saw_target_interrupted || !saw_bot_completed {
        let batch = client.until(is_completed).await;
        for ev in batch {
            if let EventKind::TurnCompleted { turn } = &ev.event.event {
                if ev.event.thread_id.0 == target_id {
                    assert_eq!(turn.status, TurnStatus::Interrupted);
                    let turn_dump = format!("{:?}", turn.items);
                    assert!(turn_dump.contains("[来自 Bot 外部巡检 Bot]"), "{turn_dump}");
                    assert!(turn_dump.contains("外部插话纠偏"), "{turn_dump}");
                    saw_target_interrupted = true;
                } else if ev.event.thread_id.0 == bot_sess_id {
                    assert_eq!(turn.status, TurnStatus::Completed);
                    saw_bot_completed = true;
                }
            }
        }
    }

    let env_dump = std::fs::read_to_string(&env_dump_path).unwrap();
    assert!(
        env_dump.contains(&format!("CHUI_BOT_SESSION_FILE={}", cred_file.display())),
        "{env_dump}"
    );
    assert!(
        !env_dump.contains(&token_str),
        "plaintext token leaked into subprocess env: {env_dump}"
    );

    let list_json: Value =
        serde_json::from_str(&std::fs::read_to_string(&list_out_path).unwrap()).unwrap();
    assert!(
        list_json["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["session_id"] == target_id),
        "{list_json}"
    );
    let read_json: Value =
        serde_json::from_str(&std::fs::read_to_string(&read_out_path).unwrap()).unwrap();
    assert_eq!(read_json["session_id"], target_id);

    let self_send = support::command()
        .env("CHUI_BOT_SESSION_FILE", &cred_file)
        .args(["bot", "session", "send", &bot_sess_id, "self"])
        .output()
        .await
        .unwrap();
    assert!(!self_send.status.success());
    let self_stop = support::command()
        .env("CHUI_BOT_SESSION_FILE", &cred_file)
        .args(["bot", "session", "stop", &bot_sess_id])
        .output()
        .await
        .unwrap();
    assert!(!self_stop.status.success());

    client
        .ok("session/close", json!({ "thread_id": &bot_sess_id }))
        .await;
    assert!(
        !cred_file.exists(),
        "bot-session-*.json still exists after close"
    );

    let replay_cred = fixture.root.path().join("replayed-cred.json");
    std::fs::write(&replay_cred, &saved_cred_bytes).unwrap();
    std::fs::set_permissions(&replay_cred, std::fs::Permissions::from_mode(0o600)).unwrap();
    let replayed = support::command()
        .env("CHUI_BOT_SESSION_FILE", &replay_cred)
        .args(["bot", "session", "list"])
        .output()
        .await
        .unwrap();
    assert!(
        !replayed.status.success(),
        "revoked credential token was still accepted after session/close"
    );
}
