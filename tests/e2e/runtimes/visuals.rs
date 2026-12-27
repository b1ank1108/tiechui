use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use tiechui_protocol::app::Snapshot;
use tiechui_protocol::{EventKind, TurnStatus};
use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

use super::{Client, Fixture, is_completed, snapshot, user_input};
use crate::runtime_e2e::{
    CLAUDE, CODEX, RuntimeFixture, assert_script_followed, codex_handshake, completed_status, emit,
    expect,
};

const DIRECTIVE: &str = r#"::tiechui-visual{file="report.html" title="性能分析报告"}"#;

fn directory(session: &Snapshot) -> PathBuf {
    Path::new(&session.path).with_extension("").join("visuals")
}

fn check_instructions(text: &str, session: &Snapshot) {
    for expected in [
        DIRECTIVE,
        "512 KiB",
        "at most 8 visuals",
        "inline scripts, styles and data",
        "Do not use the network, external assets",
        "title is optional",
        "own line",
        &json!(directory(session)).to_string(),
    ] {
        assert!(text.contains(expected), "missing {expected} in {text}");
    }
}

async fn start(
    client: &mut Client,
    cwd: &Path,
    runtime: &str,
    enabled: bool,
    mode: &str,
) -> Snapshot {
    let opened = snapshot(
        client
            .ok(
                "session/open",
                json!({
                    "cwd":cwd, "runtime":runtime, "inline_visuals":enabled, "mode":mode,
                }),
            )
            .await,
    );
    assert_eq!(opened.inline_visuals, enabled);
    assert_eq!(directory(&opened).is_dir(), enabled);
    opened
}

async fn ask(client: &mut Client, session: &Snapshot) {
    client
        .ok(
            "session/submit",
            json!({
                "thread_id": session.thread_id, "op":user_input("Show a report")
            }),
        )
        .await;
    let events = client
        .until(|event| is_completed(event) || matches!(event, EventKind::ApprovalRequested { .. }))
        .await;
    assert_eq!(
        completed_status(&events),
        TurnStatus::Completed,
        "{events:?}"
    );
}

async fn assert_page(client: &mut Client, session: &Snapshot, html: &str) {
    let result = client
        .ok(
            "session/visual_read",
            json!({
                "thread_id":session.thread_id, "file":"report.html"
            }),
        )
        .await;
    assert_eq!(result, json!({"html":html}));
}

async fn reopen(client: &mut Client, session: &Snapshot) {
    let result = snapshot(
        client
            .ok(
                "session/open",
                json!({
                    "path":session.path, "inline_visuals": !session.inline_visuals,
                }),
            )
            .await,
    );
    assert_eq!(result.inline_visuals, session.inline_visuals);
    assert_eq!(result.thread_id, session.thread_id);
}

fn flag<'a>(argv: &'a [Value], key: &str) -> Option<&'a str> {
    argv.windows(2)
        .find(|pair| pair[0] == key)
        .and_then(|pair| pair[1].as_str())
}

fn check_skill(root: &Path, session: &Snapshot) {
    let path = root.join("tiechui-visual/SKILL.md");
    let text = fs::read_to_string(&path).unwrap();
    assert!(text.starts_with("---\nname: tiechui-visual\n"));
    check_instructions(&text, session);
    assert!(!path.starts_with(directory(session)));
}

#[tokio::test]
async fn claude_visual_plugin_and_add_dir_follow_the_session_after_restart() {
    let fixture = RuntimeFixture::new(CLAUDE);
    let settings = fixture.path("user-claude");
    fs::create_dir(&settings).unwrap();
    fs::write(settings.join("settings.json"), "{}").unwrap();
    let env_log = fixture.path("env.log");
    let env = [
        ("CLAUDE_CONFIG_DIR", settings.to_str().unwrap()),
        ("FAKE_CLAUDE_ENV_LOG", env_log.to_str().unwrap()),
    ];
    let init = vec![
        expect(json!({"type":"control_request","request":{"subtype":"initialize"}})),
        emit(
            json!({"type":"control_response","response":{"subtype":"success","request_id":"$id","response":{"commands":[]}}}),
        ),
    ];
    fixture.script(init.clone());
    let mut client = fixture.client_with(&env);
    let disabled = start(&mut client, &fixture.cwd, "claude", false, "rules").await;
    let expected_config = format!("CLAUDE_CONFIG_DIR={}", settings.display());
    assert!(
        fs::read_to_string(&env_log)
            .unwrap()
            .lines()
            .any(|line| line == expected_config)
    );
    let enabled = start(&mut client, &fixture.cwd, "claude", true, "rules").await;
    assert!(client.finish().await.success());
    let mut client = fixture.client_with(&env);
    reopen(&mut client, &disabled).await;
    let mut render = init;
    render.extend([
        expect(json!({"type":"user"})),
        json!({"write_visual":{"path":"report.html","content":"<p>Claude</p>"}}),
        emit(json!({"type":"result","subtype":"success","is_error":false,"terminal_reason":"completed","result":DIRECTIVE})),
    ]);
    fixture.script_for_launch(3, render);
    reopen(&mut client, &enabled).await;
    let launches: Vec<_> = fixture
        .log()
        .into_iter()
        .filter_map(|entry| {
            let args = entry["argv"].as_array()?;
            (args[0] == "-p").then(|| args.clone())
        })
        .collect();
    assert_eq!(launches.len(), 4);
    for (i, argv) in launches.iter().enumerate() {
        assert_eq!(flag(argv, "--permission-mode"), Some("manual"));
        assert_eq!(flag(argv, "--resume").is_some(), i >= 2);
        assert!(!argv.iter().any(|v| v == "--strict-mcp-config"));
        if i % 2 == 0 {
            assert_eq!(flag(argv, "--plugin-dir"), None);
            assert_eq!(flag(argv, "--add-dir"), None);
        } else {
            assert_eq!(flag(argv, "--add-dir"), directory(&enabled).to_str());
            assert_eq!(argv.iter().filter(|v| **v == "--add-dir").count(), 1);
            let plugin = Path::new(flag(argv, "--plugin-dir").unwrap());
            check_skill(&plugin.join("skills"), &enabled);
        }
    }
    ask(&mut client, &enabled).await;
    assert_page(&mut client, &enabled, "<p>Claude</p>").await;
    assert!(!directory(&disabled).parent().unwrap().exists());
    assert!(
        fs::read_to_string(&env_log)
            .unwrap()
            .lines()
            .any(|line| line == expected_config)
    );
    assert_eq!(
        fs::read_to_string(settings.join("settings.json")).unwrap(),
        "{}"
    );
    assert_eq!(fs::read_dir(settings).unwrap().count(), 1);
    assert!(fs::read_dir(&fixture.cwd).unwrap().next().is_none());
    assert!(client.finish().await.success());
    assert_script_followed(&fixture);
}

pub(super) async fn native_server(fixture: &Fixture) -> MockServer {
    let server = MockServer::start().await;
    let config = fixture.home.join("providers.toml");
    let settings = fs::read_to_string(&config).unwrap();
    fs::write(
        config,
        settings.replace("http://127.0.0.1:9", &server.uri()),
    )
    .unwrap();
    server
}

fn codex_visual_handshake(method: &str) -> Vec<Value> {
    codex_handshake(
        method,
        vec![
            expect(json!({"method":"skills/extraRoots/set","params":{"extraRoots":["*"]}})),
            emit(json!({"id":"$id","result":{}})),
        ],
    )
}

fn codex_turn(script: &mut Vec<Value>, id: &str, actions: Vec<Value>) {
    let turn = json!({"id":id,"items":[],"status":"inProgress"});
    script.extend([
        expect(json!({"method":"turn/start"})),
        emit(json!({"id":"$id","result":{"turn":turn}})),
        emit(json!({"method":"turn/started","params":{"threadId":"root","turn":turn}})),
    ]);
    script.extend(actions);
    script.push(emit(json!({"method":"turn/completed","params":{
        "threadId":"root","turn":{"id":id,"items":[],"status":"completed"}
    }})));
}

#[cfg(unix)]
#[tokio::test]
async fn codex_never_grants_an_output_directory_replaced_between_turns() {
    let fixture = RuntimeFixture::new(CODEX);
    let mut script = codex_visual_handshake("thread/start");
    codex_turn(&mut script, "first", vec![]);
    codex_turn(&mut script, "next", vec![]);
    fixture.script(script);
    let mut client = fixture.client();
    let enabled = start(&mut client, &fixture.cwd, "codex", true, "auto").await;
    ask(&mut client, &enabled).await;
    let root = directory(&enabled);
    let saved = root.with_file_name("saved");
    #[expect(
        clippy::disallowed_methods,
        reason = "test moves visuals root to simulate symlink replacement"
    )]
    fs::rename(&root, &saved).unwrap();
    std::os::unix::fs::symlink(&fixture.cwd, &root).unwrap();
    client
        .ok(
            "session/submit",
            json!({
                "thread_id": enabled.thread_id, "op":user_input("echo SHOULD_NOT_ARRIVE")
            }),
        )
        .await;
    let failed = client.until(is_completed).await;
    assert_eq!(completed_status(&failed), TurnStatus::Failed);
    #[expect(
        clippy::disallowed_methods,
        reason = "test moves symlinked visuals root aside"
    )]
    fs::rename(&root, root.with_file_name("alias")).unwrap();
    #[expect(
        clippy::disallowed_methods,
        reason = "test restores saved visuals root directory"
    )]
    fs::rename(&saved, &root).unwrap();
    ask(&mut client, &enabled).await;
    assert_eq!(
        fixture
            .received()
            .iter()
            .filter(|v| v["method"] == "turn/start")
            .count(),
        2
    );
    assert!(client.finish().await.success());
    assert_script_followed(&fixture);
}

#[tokio::test]
async fn codex_read_only_writes_only_fresh_html_via_its_own_mcp_lease() {
    let fixture = RuntimeFixture::new(CODEX);
    let list = json!({"mcp":{"jsonrpc":"2.0","id":1,"method":"tools/list"}});
    let write = |file: &str, html: &str| {
        json!({"mcp":{
            "jsonrpc":"2.0","id":2,"method":"tools/call","params":{
                "name":"write_visual","arguments":{"file":file,"html":html}
            }
        }})
    };
    let mut enabled_script = codex_visual_handshake("thread/start");
    codex_turn(
        &mut enabled_script,
        "reports",
        vec![
            list.clone(),
            write("report.html", "<p>Read only</p>"),
            write("report.html", "changed"),
            write("report.md", "other"),
            write("../escape.html", "outside"),
            write("large.html", &"a".repeat(524_289)),
        ],
    );
    fixture.script_for_launch(0, enabled_script);
    let mut plain_script = codex_handshake("thread/start", vec![]);
    codex_turn(
        &mut plain_script,
        "plain",
        vec![list, write("report.html", "disabled")],
    );
    fixture.script_for_launch(1, plain_script);
    let mut client = fixture.client();
    let enabled = start(&mut client, &fixture.cwd, "codex", true, "rules").await;
    ask(&mut client, &enabled).await;
    let disabled = start(&mut client, &fixture.cwd, "codex", false, "rules").await;
    ask(&mut client, &disabled).await;
    let received = fixture.received();
    let replies: Vec<_> = received
        .iter()
        .filter_map(|v| v.get("mcp").map(|m| &m["result"]))
        .collect();
    assert_eq!(replies.len(), 8);
    let exposes_writer = |v: &Value| {
        v["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["name"] == "write_visual")
    };
    assert!(exposes_writer(replies[0]));
    assert!(!exposes_writer(replies[6]));
    assert_eq!(replies[1]["isError"], false);
    for index in [2, 3, 4, 5, 7] {
        assert_eq!(replies[index]["isError"], true);
    }
    for turn in received.iter().filter(|v| v["method"] == "turn/start") {
        assert_eq!(turn["params"]["sandboxPolicy"], json!({"type":"readOnly"}));
        assert_eq!(turn["params"]["approvalPolicy"], "untrusted");
    }
    assert_page(&mut client, &enabled, "<p>Read only</p>").await;
    let root = directory(&enabled);
    assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
    assert!(!root.with_file_name("escape.html").exists());
    assert!(!directory(&disabled).parent().unwrap().exists());
    assert!(fs::read_dir(&fixture.cwd).unwrap().next().is_none());
    assert!(client.finish().await.success());
    assert_script_followed(&fixture);
}

#[tokio::test]
async fn codex_visual_skill_and_writable_root_survive_resume_without_changing_sandbox() {
    let fixture = RuntimeFixture::new(CODEX);
    let config = fixture.path("codex-profile");
    fs::create_dir(&config).unwrap();
    fs::write(config.join("config.toml"), "# keep\n").unwrap();
    let env = [("CODEX_HOME", config.to_str().unwrap())];
    let mut script = codex_visual_handshake("thread/start");
    codex_turn(
        &mut script,
        "page",
        vec![json!({"write_visual":{
            "path":"report.html","content":"<p>Codex</p>"
        }})],
    );
    fixture.script_for_launch(0, script);
    fixture.script_for_launch(1, codex_visual_handshake("thread/resume"));
    let mut no_skill = codex_handshake("thread/start", vec![]);
    codex_turn(&mut no_skill, "plain", vec![]);
    fixture.script_for_launch(2, no_skill);
    fixture.script_for_launch(3, codex_handshake("thread/resume", vec![]));
    let mut client = fixture.client_with(&env);
    let enabled = start(&mut client, &fixture.cwd, "codex", true, "auto").await;
    ask(&mut client, &enabled).await;
    assert!(client.finish().await.success());
    let mut client = fixture.client_with(&env);
    reopen(&mut client, &enabled).await;
    assert_page(&mut client, &enabled, "<p>Codex</p>").await;
    let disabled = start(&mut client, &fixture.cwd, "codex", false, "auto").await;
    ask(&mut client, &disabled).await;
    assert!(client.finish().await.success());
    let mut client = fixture.client_with(&env);
    reopen(&mut client, &disabled).await;
    assert!(!directory(&disabled).parent().unwrap().exists());
    assert!(client.finish().await.success());
    let received = fixture.received();
    let roots: Vec<_> = received
        .iter()
        .filter(|v| v["method"] == "skills/extraRoots/set")
        .collect();
    let launches: Vec<_> = fixture
        .log()
        .into_iter()
        .filter(|v| v["argv"][0] == "app-server")
        .collect();
    assert_eq!(launches.len(), 4);
    for launch in launches {
        assert_eq!(launch["codex_home"], json!(config));
        let argv = launch["argv"].as_array().unwrap();
        assert_eq!(
            &argv[..3],
            &[json!("app-server"), json!("--listen"), json!("stdio://")]
        );
        for option in argv[3..].chunks(2) {
            assert_eq!(option[0], "-c");
            assert!(
                option[1]
                    .as_str()
                    .unwrap()
                    .starts_with("mcp_servers.tiechui.")
            );
        }
    }
    assert_eq!(roots.len(), 2);
    for entry in roots {
        let root = Path::new(entry["params"]["extraRoots"][0].as_str().unwrap());
        check_skill(root, &enabled);
    }
    let turns: Vec<_> = received
        .iter()
        .filter(|v| v["method"] == "turn/start")
        .map(|v| &v["params"])
        .collect();
    assert_eq!(turns.len(), 2);
    assert_eq!(
        turns[0]["sandboxPolicy"],
        json!({"type":"workspaceWrite","writableRoots":[directory(&enabled)]})
    );
    assert_eq!(turns[1]["sandboxPolicy"], json!({"type":"workspaceWrite"}));
    for turn in turns {
        assert_eq!(turn["approvalPolicy"], "on-request");
        assert_eq!(turn["approvalsReviewer"], "auto_review");
    }
    for request in received
        .iter()
        .filter(|v| v["method"] == "thread/start" || v["method"] == "thread/resume")
    {
        assert_eq!(request["params"]["sandbox"], "workspace-write");
    }
    assert_eq!(
        fs::read_to_string(config.join("config.toml")).unwrap(),
        "# keep\n"
    );
    assert_eq!(fs::read_dir(config).unwrap().count(), 1);
    assert!(fs::read_dir(&fixture.cwd).unwrap().next().is_none());
    assert_script_followed(&fixture);
}

async fn native_reply(server: &MockServer, delta: Value, reason: &str) {
    let chunk = json!({"choices":[{"index":0,"delta":delta,"finish_reason":reason}]});
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            format!("data: {chunk}\n\ndata: [DONE]\n\n"),
            "text/event-stream",
        ))
        .up_to_n_times(1)
        .mount(server)
        .await;
}

async fn native_write(server: &MockServer, html: &str) {
    let args = json!({"file":"report.html","html":html});
    native_reply(
        server,
        json!({"role":"assistant","tool_calls":[{
            "index":0, "id":"visual", "type":"function",
            "function":{"name":"write_visual","arguments":args.to_string()}
        }]}),
        "tool_calls",
    )
    .await;
    native_reply(
        server,
        json!({"role":"assistant","content":DIRECTIVE}),
        "stop",
    )
    .await;
}

#[tokio::test]
async fn agy_session_instructions_stay_in_its_added_workspace_across_resume() {
    let fixture = Fixture::new();
    let server = native_server(&fixture).await;
    let bin = fixture.root.path().join("bin");
    fs::create_dir(&bin).unwrap();
    super::fake_agy::install_fake_agy(&bin, &fixture.root.path().join("fake-agy.mjs"));
    let scenario = fixture.root.path().join("script.json");
    let log = fixture.root.path().join("agy.ndjson");
    fixture.script(json!({"turns":[{"steps":[
        {"writeVisual":{"file":"report.html","html":"<p>agy</p>"}}
    ]}]}));
    let path = crate::support::minimal_search_path(&[&bin]);
    let env = [
        ("FAKE_AGY_SCENARIO", scenario.to_str().unwrap()),
        ("FAKE_AGY_LOG", log.to_str().unwrap()),
        ("GEMINI_API_KEY", "SHOULD_NOT_ARRIVE"),
        ("GOOGLE_API_KEY", "SHOULD_NOT_ARRIVE"),
    ];
    let mut client = fixture.client_with_env(&path, &env).await;
    let enabled = start(&mut client, &fixture.cwd, "agy", true, "auto").await;
    let disabled = start(&mut client, &fixture.cwd, "agy", false, "auto").await;
    assert!(client.finish().await.success());
    let mut client = fixture.client_with_env(&path, &env).await;
    reopen(&mut client, &enabled).await;
    reopen(&mut client, &disabled).await;
    let events: Vec<Value> = fs::read_to_string(&log)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let launches: Vec<_> = events
        .iter()
        .filter(|v| v["kind"] == "spawn" && v["argv"][0] == "acp")
        .collect();
    assert_eq!(launches.len(), 4);
    for (index, event) in launches.iter().enumerate() {
        let expected = if index % 2 == 0 {
            json!(["acp", "--add-dir", directory(&enabled)])
        } else {
            json!(["acp"])
        };
        assert_eq!(event["argv"], expected);
        assert_eq!(event["env"]["AGY_CLI_DISABLE_AUTO_UPDATE"], "true");
        assert!(event["env"]["GOOGLE_API_KEY"].is_null());
        assert!(event["env"]["GEMINI_API_KEY"].is_null());
    }
    let instructions: Vec<_> = events
        .iter()
        .filter(|v| v["kind"] == "instructions")
        .collect();
    assert_eq!(instructions.len(), 2);
    for entry in instructions {
        check_instructions(entry["text"].as_str().unwrap(), &enabled);
    }
    let modes: Vec<_> = events
        .iter()
        .filter(|v| v["msg"]["method"] == "session/set_mode")
        .map(|v| v["msg"]["params"]["modeId"].as_str().unwrap())
        .collect();
    assert_eq!(modes, ["accept-edits"; 4]);
    ask(&mut client, &enabled).await;
    assert_page(&mut client, &enabled, "<p>agy</p>").await;
    for session in [&disabled, &enabled] {
        client
            .ok(
                "session/submit",
                json!({
                    "thread_id":session.thread_id, "op":{"kind":"switch_runtime","runtime":"chui"}
                }),
            )
            .await;
        let switched = snapshot(
            client
                .ok("session/snapshot", json!({"thread_id":session.thread_id}))
                .await,
        );
        assert_eq!(switched.runtime.as_deref(), Some("chui"));
        assert_eq!(switched.inline_visuals, session.inline_visuals);
        native_reply(
            &server,
            json!({"role":"assistant","content":"done"}),
            "stop",
        )
        .await;
        ask(&mut client, &switched).await;
        let requests = server.received_requests().await.unwrap();
        let body: Value = requests.last().unwrap().body_json().unwrap();
        let system = body["messages"][0]["content"].as_str().unwrap();
        let writer = body["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["function"]["name"] == "write_visual");
        assert_eq!(writer, session.inline_visuals);
        if session.inline_visuals {
            check_instructions(system, session);
            assert_page(&mut client, &switched, "<p>agy</p>").await;
        } else {
            assert!(!system.contains("tiechui-visual"));
            assert!(!system.contains(&enabled.thread_id.0));
        }
    }
    let catalog = client.ok("skills/list", json!({"cwd":fixture.cwd})).await;
    assert_eq!(catalog["skills"], json!([]));
    assert!(!directory(&disabled).parent().unwrap().exists());
    assert!(fs::read_dir(&fixture.cwd).unwrap().next().is_none());
    assert!(client.finish().await.success());
}

#[tokio::test]
async fn native_visual_roots_isolate_identical_names_and_keep_the_project_clean() {
    let fixture = Fixture::new();
    let server = native_server(&fixture).await;
    let mut client = fixture.client().await;
    let first = start(&mut client, &fixture.cwd, "chui", true, "rules").await;
    let second = start(&mut client, &fixture.cwd, "chui", true, "rules").await;
    for (session, html) in [(&first, "<p>one</p>"), (&second, "<p>two</p>")] {
        native_write(&server, html).await;
        ask(&mut client, session).await;
    }
    let requests = server.received_requests().await.unwrap();
    for (request, session, other) in [
        (&requests[0], &first, &second),
        (&requests[2], &second, &first),
    ] {
        let body: Value = request.body_json().unwrap();
        let system = body["messages"][0]["content"].as_str().unwrap();
        check_instructions(system, session);
        assert!(!system.contains(&other.thread_id.0));
        assert!(
            body["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|t| t["function"]["name"] == "write_visual")
        );
    }
    assert_page(&mut client, &first, "<p>one</p>").await;
    assert_page(&mut client, &second, "<p>two</p>").await;
    assert!(fs::read_dir(&fixture.cwd).unwrap().next().is_none());
    assert!(client.finish().await.success());
}
