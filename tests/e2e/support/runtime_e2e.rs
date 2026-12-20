#![allow(dead_code, clippy::unwrap_used)]

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Value, json};
use tempfile::TempDir;
use tiechui_protocol::app::{SessionEvent, Snapshot};
use tiechui_protocol::{
    ApprovalRequest, CommandInfo, EventKind, Item, KnownItem, ModelInfo, PERMISSION_MODE_EVENT,
    TurnStatus,
};

use crate::client::Client;
use crate::support;

pub struct RuntimeSpec {
    pub runtime_id: &'static str,
    pub bin_name: &'static str,
    pub fake_exe: &'static str,
    pub script_env: &'static str,
    pub log_env: &'static str,
}

pub const CLAUDE: RuntimeSpec = RuntimeSpec {
    runtime_id: "claude",
    bin_name: if cfg!(windows) {
        "claude.exe"
    } else {
        "claude"
    },
    fake_exe: env!("CARGO_BIN_EXE_fake-claude"),
    script_env: support::fake_runtime::FAKE_CLAUDE_SCRIPT,
    log_env: support::fake_runtime::FAKE_CLAUDE_LOG,
};

pub const CODEX: RuntimeSpec = RuntimeSpec {
    runtime_id: "codex",
    bin_name: if cfg!(windows) { "codex.exe" } else { "codex" },
    fake_exe: env!("CARGO_BIN_EXE_fake-codex"),
    script_env: support::fake_runtime::FAKE_CODEX_SCRIPT,
    log_env: support::fake_runtime::FAKE_CODEX_LOG,
};

pub struct RuntimeFixture {
    pub root: TempDir,
    pub cwd: PathBuf,
    spec: RuntimeSpec,
}

fn binary_stamp(path: &Path) -> String {
    let meta = std::fs::metadata(path).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        format!("{}-{}-{}", meta.dev(), meta.ino(), meta.len())
    }
    #[cfg(not(unix))]
    {
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_nanos());
        format!("{}-{mtime}", meta.len())
    }
}

fn same_binary(src: &Path, dst: &Path) -> bool {
    let (Ok(a), Ok(b)) = (std::fs::metadata(src), std::fs::metadata(dst)) else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        a.dev() == b.dev() && a.ino() == b.ino() && a.len() == b.len()
    }
    #[cfg(not(unix))]
    {
        a.len() == b.len() && a.modified().ok() == b.modified().ok()
    }
}

fn ensure_warm_shared_exe(spec: &RuntimeSpec) -> PathBuf {
    let src = Path::new(spec.fake_exe);
    let shared_dir = src.parent().unwrap().join("e2e-shims");
    let shared_exe = shared_dir.join(spec.bin_name);
    let stamp = binary_stamp(src);
    let marker = shared_dir.join(format!(".{}-{stamp}.warm", spec.runtime_id));
    if marker.is_file() && same_binary(src, &shared_exe) {
        return shared_exe;
    }
    std::fs::create_dir_all(&shared_dir).unwrap();
    let lock_path = shared_dir.join(format!("{}.lock", spec.runtime_id));
    let lock_file = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)
        .unwrap();
    lock_file.lock().unwrap();
    if !(marker.is_file() && same_binary(src, &shared_exe)) {
        if !same_binary(src, &shared_exe) {
            let _ = std::fs::remove_file(&shared_exe);
            if std::fs::hard_link(src, &shared_exe).is_err() {
                std::fs::copy(src, &shared_exe).unwrap();
            }
        }
        std::process::Command::new(&shared_exe)
            .arg("--version")
            .output()
            .unwrap();
        std::fs::write(&marker, b"warm\n").unwrap();
    }
    shared_exe
}

fn link_fake_runtime(shared_exe: &Path, target: &Path) {
    #[cfg(unix)]
    std::os::unix::fs::symlink(shared_exe, target).unwrap();
    #[cfg(not(unix))]
    if std::fs::hard_link(shared_exe, target).is_err() {
        std::fs::copy(shared_exe, target).unwrap();
    }
}

impl RuntimeFixture {
    pub fn new(spec: RuntimeSpec) -> Self {
        let root = tempfile::tempdir().unwrap();
        let cwd = root.path().join("work");
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::create_dir_all(root.path().join("home")).unwrap();
        std::fs::create_dir_all(root.path().join("bin")).unwrap();
        let shared_exe = ensure_warm_shared_exe(&spec);
        let fake = root.path().join("bin").join(spec.bin_name);
        link_fake_runtime(&shared_exe, &fake);
        Self { root, cwd, spec }
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.root.path().join(name)
    }

    pub fn write_script(&self, name: &str, steps: &[Value]) {
        let text: Vec<String> = steps.iter().map(Value::to_string).collect();
        std::fs::write(self.path(name), text.join("\n")).unwrap();
    }

    pub fn script(&self, steps: Vec<Value>) {
        self.write_script("script.ndjson", &steps);
    }

    pub fn script_for_launch(&self, zero_based_launch: usize, steps: Vec<Value>) {
        self.write_script(&format!("script.ndjson.{zero_based_launch}"), &steps);
    }

    pub fn log(&self) -> Vec<Value> {
        std::fs::read_to_string(self.path("fake.log"))
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect()
    }

    pub fn received(&self) -> Vec<Value> {
        self.log()
            .into_iter()
            .filter(|line| line.get("argv").is_none())
            .collect()
    }

    pub fn mismatches(&self) -> Vec<String> {
        std::fs::read_to_string(self.path("fake.log"))
            .unwrap_or_default()
            .lines()
            .filter(|line| line.starts_with("MISMATCH") || line.starts_with("EOF"))
            .map(str::to_owned)
            .collect()
    }

    pub fn app_server(&self) -> tokio::process::Command {
        let bin = self.path("bin");
        let search = support::minimal_search_path(&[bin.as_path()]);
        let mut command = support::command();
        command
            .env("PATH", search)
            .env("TIECHUI_HOME", self.path("home"))
            .env("HOME", self.root.path())
            .env("USERPROFILE", self.root.path())
            .env(self.spec.script_env, self.path("script.ndjson"))
            .env(self.spec.log_env, self.path("fake.log"))
            .current_dir(&self.cwd)
            .arg("app-server");
        command
    }

    pub fn client(&self) -> Client {
        self.client_with(&[])
    }

    pub fn client_with(&self, env: &[(&str, &str)]) -> Client {
        let mut command = self.app_server();
        for (key, value) in env {
            command.env(key, value);
        }
        Client::spawn(command)
    }

    #[cfg(unix)]
    pub fn daemon(&self, socket: &Path) -> tokio::process::Child {
        let mut command = self.app_server();
        command
            .arg("--socket")
            .arg(socket)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .kill_on_drop(true);
        command.spawn().unwrap()
    }

    #[cfg(unix)]
    pub fn connect(&self, socket: &Path) -> Client {
        let mut command = self.app_server();
        command.arg("--connect").arg(socket);
        Client::spawn(command)
    }

    pub fn runtime_id(&self) -> &'static str {
        self.spec.runtime_id
    }
}

pub fn expect(frame: Value) -> Value {
    json!({ "expect": frame })
}

pub fn emit(frame: Value) -> Value {
    json!({ "emit": frame })
}

pub fn codex_handshake(method: &str, setup: Vec<Value>) -> Vec<Value> {
    let reply = |result: Value| emit(json!({"id":"$id","result":result}));
    let mut frames = vec![
        expect(json!({"method":"initialize"})),
        reply(json!({"userAgent":"fake/0.171.0 (test)"})),
        expect(json!({"method":"initialized"})),
    ];
    frames.extend(setup);
    frames.extend([
        expect(json!({"method":method})),
        reply(json!({"thread":{"id":"root","turns":[]},"model":"gpt-fake"})),
        expect(json!({"method":"model/list"})),
        reply(json!({"data":[],"nextCursor":null})),
        expect(json!({"method":"skills/list"})),
        reply(json!({"data":[]})),
        expect(json!({"method":"thread/goal/get"})),
        reply(json!({"goal":null})),
    ]);
    frames
}

pub fn snapshot(value: Value) -> Snapshot {
    serde_json::from_value(value).unwrap()
}

pub async fn open(client: &mut Client, fixture: &RuntimeFixture, mode: Option<&str>) -> Snapshot {
    snapshot(
        client
            .ok(
                "session/open",
                json!({"cwd": fixture.cwd, "runtime": fixture.runtime_id(), "mode": mode}),
            )
            .await,
    )
}

pub async fn submit(client: &mut Client, thread: &str, text: &str, delivery: &str) {
    client
        .ok(
            "session/submit",
            json!({"thread_id": thread, "op": {"kind": "user_input", "delivery": delivery,
                "content": [{"kind": "text", "text": text}]}}),
        )
        .await;
}

pub async fn submit_op(client: &mut Client, thread: &str, op: Value) {
    client
        .ok("session/submit", json!({"thread_id": thread, "op": op}))
        .await;
}

pub async fn follow_ups(client: &mut Client, count: usize) -> Vec<tiechui_protocol::QueuedInput> {
    let mut events = client
        .until(|kind| {
            matches!(kind, EventKind::QueueUpdated { follow_up, .. } if follow_up.len() == count)
        })
        .await;
    let EventKind::QueueUpdated { follow_up, .. } = events.pop().unwrap().event.event else {
        unreachable!()
    };
    follow_up
}

pub fn is_completed(kind: &EventKind) -> bool {
    matches!(kind, EventKind::TurnCompleted { .. })
}

#[cfg(unix)]
pub async fn assert_batch_unconfirmed_after_disconnect(fixture: &RuntimeFixture) {
    let mut client = fixture.client();
    let opened = open(&mut client, fixture, None).await;
    let thread = &opened.thread_id.0;
    submit(&mut client, thread, "start", "follow_up").await;
    client.until(is_completed).await;
    submit_op(
        &mut client,
        thread,
        json!({"kind":"set_queue_paused","paused":true}),
    )
    .await;
    for text in ["A", "B"] {
        submit(&mut client, thread, text, "follow_up").await;
    }
    let mut queued = follow_ups(&mut client, 2).await;
    let send = json!({"thread_id":thread,"op":{"kind":"send_all_queued","message_id":queued[0].message_id}});
    client.ok("session/submit", send.clone()).await;
    let lost = client.until(is_completed).await;
    assert_eq!(completed_status(&lost), TurnStatus::Failed);
    assert!(
        !known(&lost)
            .iter()
            .any(|item| matches!(item, KnownItem::UserMessage { .. })),
        "enqueueing a frame on the writer is not a delivery receipt"
    );
    let view = snapshot(client.ok("session/open", json!({"path":opened.path})).await);
    for input in &mut queued {
        input.state = tiechui_protocol::QueuedInputState::Sending;
    }
    assert!(
        view.events.iter().any(|e| matches!(&e.event,
            EventKind::QueueUpdated { follow_up, paused:true, .. } if follow_up == &queued)),
        "a lost connection must not offer a retry before reconciliation"
    );
    assert_eq!(
        client.call("session/submit", send).await.unwrap_err()["data"]["kind"],
        "in_flight"
    );
    assert!(client.finish().await.success());
    assert_script_followed(fixture);
}

pub fn completed_status(events: &[SessionEvent]) -> TurnStatus {
    match &events.last().unwrap().event.event {
        EventKind::TurnCompleted { turn } => turn.status,
        other => panic!("{other:?}"),
    }
}

pub fn known(events: &[SessionEvent]) -> Vec<KnownItem> {
    events
        .iter()
        .filter_map(|e| match &e.event.event {
            EventKind::ItemCompleted {
                item: Item::Known(item),
                ..
            } => Some(item.clone()),
            _ => None,
        })
        .collect()
}

pub fn errors(events: &[SessionEvent]) -> Vec<String> {
    event_errors(events.iter().map(|e| &e.event))
}

pub fn event_errors<'a>(events: impl Iterator<Item = &'a tiechui_protocol::Event>) -> Vec<String> {
    events
        .filter_map(|e| match &e.event {
            EventKind::Error { message } => Some(message.clone()),
            _ => None,
        })
        .collect()
}

pub fn user_message_item_id(events: &[SessionEvent]) -> String {
    events
        .iter()
        .find_map(|e| match &e.event.event {
            EventKind::ItemCompleted {
                item: Item::Known(KnownItem::UserMessage { id, .. }),
                ..
            } => Some(id.0.clone()),
            _ => None,
        })
        .unwrap()
}

pub async fn next_approval(client: &mut Client) -> (Vec<SessionEvent>, String, ApprovalRequest) {
    let seen = client
        .until(|kind| matches!(kind, EventKind::ApprovalRequested { .. }))
        .await;
    let EventKind::ApprovalRequested {
        approval_id,
        request,
        ..
    } = &seen.last().unwrap().event.event
    else {
        unreachable!()
    };
    let (id, request) = (approval_id.0.clone(), request.clone());
    (seen, id, request)
}

pub async fn until_error(client: &mut Client, needle: &str) -> String {
    let events = client
        .until(|kind| matches!(kind, EventKind::Error { message } if message.contains(needle)))
        .await;
    match &events.last().unwrap().event.event {
        EventKind::Error { message } => message.clone(),
        other => panic!("{other:?}"),
    }
}

pub async fn until_model(client: &mut Client, id: &str) -> String {
    let events = client
        .until(|kind| matches!(kind, EventKind::SessionUpdated { model, .. } if model.id == id))
        .await;
    match &events.last().unwrap().event.event {
        EventKind::SessionUpdated {
            runtime_options: Some(options),
            ..
        } => options.effort.clone().unwrap(),
        other => panic!("{other:?}"),
    }
}

pub fn effort_op(value: &str) -> Value {
    json!({"kind": "set_runtime_options", "options": {"effort": value}})
}

pub async fn until_effort(client: &mut Client, effort: &str) {
    client
        .until(|kind| {
            matches!(kind, EventKind::SessionUpdated {
        runtime_options: Some(options), thinking: None, ..
    } if options.effort.as_deref() == Some(effort))
        })
        .await;
}

pub fn recorded_efforts(path: &str) -> Vec<Value> {
    entries(path, "custom")
        .into_iter()
        .filter(|entry| entry["custom_kind"] == "runtime.options")
        .map(|entry| entry["data"]["options"]["effort"].clone())
        .collect()
}

pub fn recorded_native_turns(path: &str) -> Vec<Value> {
    entries(path, "custom")
        .into_iter()
        .filter(|entry| entry["custom_kind"] == "runtime.turn_end")
        .map(|entry| entry["data"]["native_turn"].clone())
        .collect()
}

pub async fn until_turn_started(client: &mut Client) -> tiechui_protocol::TurnId {
    let mut events = client
        .until(|kind| matches!(kind, EventKind::TurnStarted { .. }))
        .await;
    let EventKind::TurnStarted { turn } = events.pop().unwrap().event.event else {
        unreachable!()
    };
    turn.id
}

pub fn entries(path: &str, kind: &str) -> Vec<Value> {
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|entry| entry["kind"] == kind)
        .collect()
}

pub fn session_state(events: &[tiechui_protocol::Event]) -> (ModelInfo, &str) {
    events
        .iter()
        .rev()
        .find_map(|e| match &e.event {
            EventKind::SessionUpdated {
                model,
                runtime_options: Some(options),
                thinking: None,
                ..
            } => Some((model.clone(), options.effort.as_deref().unwrap())),
            _ => None,
        })
        .unwrap()
}

pub fn permission_mode_of(snap: &Snapshot) -> Option<String> {
    snap.events
        .iter()
        .rev()
        .find_map(|event| match &event.event {
            EventKind::Extension { name, data } if name == PERMISSION_MODE_EVENT => {
                data.as_str().map(str::to_owned)
            }
            _ => None,
        })
}

pub async fn listed(client: &mut Client, opened: &Snapshot) -> (Vec<ModelInfo>, Vec<CommandInfo>) {
    fn note(
        kind: &EventKind,
        models: &mut Option<Vec<ModelInfo>>,
        commands: &mut Option<Vec<CommandInfo>>,
    ) {
        match kind {
            EventKind::ModelsUpdated { models: listed } if listed.len() > 1 => {
                *models = Some(listed.clone());
            }
            EventKind::CommandsUpdated { commands: listed } if !listed.is_empty() => {
                *commands = Some(listed.clone());
            }
            _ => {}
        }
    }
    let (mut models, mut commands) = (None, None);
    for event in &opened.events {
        note(&event.event, &mut models, &mut commands);
    }
    while models.is_none() || commands.is_none() {
        let events = client
            .until(|kind| {
                matches!(
                    kind,
                    EventKind::ModelsUpdated { .. } | EventKind::CommandsUpdated { .. }
                )
            })
            .await;
        note(
            &events.last().unwrap().event.event,
            &mut models,
            &mut commands,
        );
    }
    (models.unwrap(), commands.unwrap())
}

pub fn assert_script_followed(fixture: &RuntimeFixture) {
    assert!(
        fixture.mismatches().is_empty(),
        "{:?}",
        fixture.mismatches()
    );
}

pub fn git(dir: &Path, args: &[&str]) -> String {
    let output = std::process::Command::new("git")
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(output.status.success(), "git {args:?}: {output:?}");
    String::from_utf8_lossy(&output.stdout).into_owned()
}

pub fn init_git_repo_with_file(cwd: &Path, rel_path: &str, content: &str) {
    git(cwd, &["init", "-q"]);
    let target = cwd.join(rel_path);
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(target, content).unwrap();
    git(cwd, &["add", "."]);
    git(cwd, &["commit", "-q", "-m", "init"]);
}

pub fn runtime_entry<'a>(list: &'a Value, id: &str) -> &'a Value {
    list.as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["id"] == id)
        .unwrap()
}

#[cfg(unix)]
pub fn alive(pid: i32) -> bool {
    // SAFETY: signal 0 only checks that the process exists.
    unsafe { libc::kill(pid, 0) == 0 }
}

#[cfg(unix)]
pub async fn gone_within(pid: i32, limit: Duration) -> bool {
    let deadline = std::time::Instant::now() + limit;
    while std::time::Instant::now() < deadline {
        if !alive(pid) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    false
}

#[cfg(unix)]
pub fn pid_in(path: &Path) -> i32 {
    std::fs::read_to_string(path)
        .unwrap()
        .trim()
        .parse()
        .unwrap()
}
