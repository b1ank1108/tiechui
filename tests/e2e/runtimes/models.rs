use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use tempfile::TempDir;
use tiechui_protocol::app::{RuntimeModelsResult, Snapshot};
use tiechui_protocol::{EventKind, RUNTIME_UNSUPPORTED_CODE, ThinkingLevel, TurnStatus};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::client::Client;
use super::fake_agy;
use super::runtime_e2e::{is_completed, snapshot, submit_op};
use super::support;
use super::support::fake_runtime::{
    FAKE_CLAUDE_LOG, FAKE_CLAUDE_SCRIPT, FAKE_CLAUDE_VERSION, FAKE_CODEX_LOG, FAKE_CODEX_SCRIPT,
};

fn expect(frame: Value) -> Value {
    json!({ "expect": frame })
}

fn emit(frame: Value) -> Value {
    json!({ "emit": frame })
}

fn write_ndjson(path: &Path, steps: &[Value]) {
    let lines: Vec<String> = steps.iter().map(Value::to_string).collect();
    std::fs::write(path, lines.join("\n")).unwrap();
}

fn read_json_log(path: &Path) -> Vec<Value> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

pub(super) fn sse_reply(text: &str) -> ResponseTemplate {
    let body = format!(
        "data: {}\n\ndata: {{\"choices\":[{{\"index\":0,\"delta\":{{}},\"finish_reason\":\"stop\"}}]}}\n\ndata: {{\"choices\":[],\"usage\":{{\"prompt_tokens\":10,\"completion_tokens\":5}}}}\n\ndata: [DONE]\n",
        json!({"choices": [{"index": 0, "delta": {"content": text}, "finish_reason": null}]})
    );
    ResponseTemplate::new(200).set_body_raw(body, "text/event-stream")
}

struct ModelsFixture {
    root: TempDir,
    home: PathBuf,
    cwd: PathBuf,
    bin: PathBuf,
    codex_script: PathBuf,
    codex_log: PathBuf,
    claude_script: PathBuf,
    claude_log: PathBuf,
    agy_scenario: PathBuf,
    agy_log: PathBuf,
    fake_script: PathBuf,
    fake_log: PathBuf,
}

impl ModelsFixture {
    fn new(provider_uri: &str) -> Self {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        let cwd = root.path().join("work");
        let bin = root.path().join("bin");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::create_dir_all(&bin).unwrap();

        let codex_bin = bin.join(if cfg!(windows) { "codex.exe" } else { "codex" });
        let claude_bin = bin.join(if cfg!(windows) {
            "claude.exe"
        } else {
            "claude"
        });
        std::fs::copy(env!("CARGO_BIN_EXE_fake-codex"), &codex_bin).unwrap();
        std::fs::copy(env!("CARGO_BIN_EXE_fake-claude"), &claude_bin).unwrap();
        let _ = std::process::Command::new(&codex_bin)
            .arg("--version")
            .output();
        let _ = std::process::Command::new(&claude_bin)
            .arg("--version")
            .output();

        let agy_mjs = root.path().join("fake-agy.mjs");
        fake_agy::install_fake_agy(&bin, &agy_mjs);

        std::fs::write(
            home.join("config.toml"),
            "model = \"fixture/alpha\"\nthinking = \"low\"\n",
        )
        .unwrap();
        std::fs::write(
            home.join("providers.toml"),
            format!(
                "[fixture]\nwire = \"openai-completions\"\nbase_url = \"{provider_uri}\"\napi_key_env = \"TC_E2E_FAKE_KEY\"\nmodels = [\n  {{ id = \"alpha\", context_window = 200000, max_output = 4096, reasoning = true }},\n  {{ id = \"beta\", context_window = 200000, max_output = 4096, reasoning = true }}\n]\n"
            ),
        )
        .unwrap();

        let fake_script = root.path().join("fake.json");
        std::fs::write(&fake_script, json!({"turns": []}).to_string()).unwrap();
        let agy_scenario = root.path().join("agy-scenario.json");
        std::fs::write(&agy_scenario, "{}").unwrap();

        Self {
            codex_script: root.path().join("codex.ndjson"),
            codex_log: root.path().join("codex.log"),
            claude_script: root.path().join("claude.ndjson"),
            claude_log: root.path().join("claude.log"),
            agy_scenario,
            agy_log: root.path().join("agy.log"),
            fake_script,
            fake_log: root.path().join("fake.log"),
            root,
            home,
            cwd,
            bin,
        }
    }

    fn client(&self, extra_env: &[(&str, &str)], include_fake_script: bool) -> Client {
        let search = support::minimal_search_path(&[self.bin.as_path()]);
        let mut command = support::command();
        command
            .env("PATH", search)
            .env("TIECHUI_HOME", &self.home)
            .env("HOME", self.root.path())
            .env("USERPROFILE", self.root.path())
            .env("TC_E2E_FAKE_KEY", "not-a-real-key")
            .env(FAKE_CODEX_SCRIPT, &self.codex_script)
            .env(FAKE_CODEX_LOG, &self.codex_log)
            .env(FAKE_CLAUDE_SCRIPT, &self.claude_script)
            .env(FAKE_CLAUDE_LOG, &self.claude_log)
            .env("FAKE_AGY_SCENARIO", &self.agy_scenario)
            .env("FAKE_AGY_LOG", &self.agy_log)
            .env("CHUI_FAKE_RUNTIME_LOG", &self.fake_log)
            .current_dir(&self.cwd)
            .arg("app-server");
        if include_fake_script {
            command.env("CHUI_FAKE_RUNTIME_SCRIPT", &self.fake_script);
        }
        for (key, value) in extra_env {
            command.env(key, value);
        }
        Client::spawn(command)
    }

    fn assert_no_sessions_created(&self) {
        let sessions = self.home.join("sessions");
        assert!(
            !sessions.exists(),
            "runtimes/models must not create session files: {}",
            sessions.display()
        );
    }

    fn fake_log_lines(&self) -> Vec<String> {
        std::fs::read_to_string(&self.fake_log)
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }
}

fn parse_models_result(value: Value) -> RuntimeModelsResult {
    serde_json::from_value(value).unwrap()
}

async fn persist_initial_native_settings(client: &mut Client, thread: &str) {
    submit_op(
        client,
        thread,
        json!({"kind": "user_input", "delivery": "follow_up", "content": [{"kind": "text", "text": "hello 1"}]}),
    )
    .await;
    client.until(is_completed).await;
}

fn latest_session_updated(
    snap: &Snapshot,
) -> (&tiechui_protocol::ModelInfo, Option<ThinkingLevel>) {
    snap.events
        .iter()
        .rev()
        .find_map(|ev| match &ev.event {
            EventKind::SessionUpdated {
                model, thinking, ..
            } => Some((model, *thinking)),
            _ => None,
        })
        .expect("snapshot missing SessionUpdated")
}

#[tokio::test]
async fn runtimes_models_fake_caches_refreshes_and_creates_no_sessions() {
    let fixture = ModelsFixture::new("http://127.0.0.1:9");
    let mut client = fixture.client(&[], true);

    let first = parse_models_result(
        client
            .ok("runtimes/models", json!({"runtime": "fake"}))
            .await,
    );
    assert_eq!(first.runtime, "fake");
    assert_eq!(first.default_model.as_deref(), Some("fake-model"));
    let ids: Vec<&str> = first.models.iter().map(|m| m.id.as_str()).collect();
    assert_eq!(ids, vec!["fake-model", "fake-small"]);
    let opts = first.models[0].runtime_options.as_deref().unwrap();
    let efforts: Vec<&str> = opts.efforts.iter().map(|e| e.value.as_str()).collect();
    let tiers: Vec<&str> = opts
        .service_tiers
        .iter()
        .map(|t| t.value.as_str())
        .collect();
    assert_eq!(efforts, vec!["off", "low", "medium", "high"]);
    assert_eq!(tiers, vec!["fast", "ultra_fast"]);
    assert!(first.fetched_at > 0);
    fixture.assert_no_sessions_created();
    assert_eq!(fixture.fake_log_lines(), vec!["list_models"]);

    let second = parse_models_result(
        client
            .ok("runtimes/models", json!({"runtime": "fake"}))
            .await,
    );
    assert_eq!(second, first);
    assert_eq!(fixture.fake_log_lines(), vec!["list_models"]);

    let refreshed = parse_models_result(
        client
            .ok(
                "runtimes/models",
                json!({"runtime": "fake", "refresh": true}),
            )
            .await,
    );
    assert_eq!(refreshed.models, first.models);
    assert_eq!(fixture.fake_log_lines(), vec!["list_models", "list_models"]);

    let native = parse_models_result(
        client
            .ok("runtimes/models", json!({"runtime": "chui"}))
            .await,
    );
    assert_eq!(native.runtime, "chui");
    assert_eq!(native.default_model.as_deref(), Some("fixture/alpha"));
    let native_ids: Vec<&str> = native.models.iter().map(|m| m.id.as_str()).collect();
    assert_eq!(native_ids, vec!["alpha", "beta"]);

    let unknown = client
        .call("runtimes/models", json!({"runtime": "nope"}))
        .await
        .unwrap_err();
    assert!(
        unknown["message"]
            .as_str()
            .unwrap()
            .contains("unknown runtime"),
        "{unknown}"
    );
    let blank = client
        .call("runtimes/models", json!({"runtime": "  "}))
        .await
        .unwrap_err();
    assert_eq!(blank["code"], -32602);
    assert_eq!(blank["message"], "runtime must not be empty");
    fixture.assert_no_sessions_created();
    client.finish().await;

    let mut unavailable = fixture.client(&[], false);
    let err = unavailable
        .call("runtimes/models", json!({"runtime": "fake"}))
        .await
        .unwrap_err();
    assert!(
        err["message"]
            .as_str()
            .unwrap()
            .contains("CHUI_FAKE_RUNTIME_SCRIPT"),
        "{err}"
    );
    unavailable.finish().await;
}

#[tokio::test]
async fn runtimes_models_codex_fetches_without_opening_thread_caches_and_recovers_after_error() {
    let fixture = ModelsFixture::new("http://127.0.0.1:9");

    write_ndjson(
        &fixture.codex_script.with_extension("ndjson.0"),
        &[
            expect(json!({"method": "initialize"})),
            emit(json!({"id": "$id", "result": {"userAgent": "fake/0.171.0"}})),
            expect(json!({"method": "initialized"})),
            expect(json!({"method": "model/list"})),
            emit(
                json!({"id": "$id", "error": {"code": -32001, "message": "temporary auth error"}}),
            ),
        ],
    );
    write_ndjson(
        &fixture.codex_script.with_extension("ndjson.1"),
        &[
            expect(json!({"method": "initialize"})),
            emit(json!({"id": "$id", "result": {"userAgent": "fake/0.171.0"}})),
            expect(json!({"method": "initialized"})),
            expect(json!({"method": "model/list"})),
            emit(json!({"id": "$id", "result": {
                "data": [
                    {"id": "hidden-model", "model": "hidden-model", "hidden": true, "isDefault": true},
                    {
                        "id": "gpt-5.5-codex",
                        "model": "gpt-5.5-codex",
                        "hidden": false,
                        "isDefault": true,
                        "supportedReasoningEfforts": [
                            {"reasoningEffort": "high", "label": "High", "description": "Deep"},
                            {"reasoningEffort": "persistent", "label": "Persistent"}
                        ],
                        "defaultReasoningEffort": "high",
                        "serviceTiers": [{"id": "fast", "name": "Fast"}],
                        "defaultServiceTier": "fast"
                    }
                ],
                "nextCursor": "p2"
            }})),
            expect(json!({"method": "model/list", "params": {"cursor": "p2"}})),
            emit(json!({"id": "$id", "result": {
                "data": [{"id": "gpt-5.4-mini", "model": "gpt-5.4-mini", "hidden": false}],
                "nextCursor": null
            }})),
        ],
    );
    write_ndjson(
        &fixture.codex_script.with_extension("ndjson.2"),
        &[
            expect(json!({"method": "initialize"})),
            emit(json!({"id": "$id", "result": {"userAgent": "fake/0.171.0"}})),
            expect(json!({"method": "initialized"})),
            expect(json!({"method": "model/list"})),
            emit(json!({"id": "$id", "result": {
                "data": [{"id": "gpt-refreshed", "model": "gpt-refreshed", "hidden": false, "isDefault": true}],
                "nextCursor": null
            }})),
        ],
    );

    let mut client = fixture.client(&[], true);
    let err = client
        .call("runtimes/models", json!({"runtime": "codex"}))
        .await
        .unwrap_err();
    assert!(
        err["message"]
            .as_str()
            .unwrap()
            .contains("temporary auth error"),
        "{err}"
    );

    let loaded = parse_models_result(
        client
            .ok("runtimes/models", json!({"runtime": "codex"}))
            .await,
    );
    let ids: Vec<&str> = loaded.models.iter().map(|m| m.id.as_str()).collect();
    assert_eq!(ids, vec!["gpt-5.5-codex", "gpt-5.4-mini"]);
    assert_eq!(loaded.default_model.as_deref(), Some("gpt-5.5-codex"));
    let opts = loaded.models[0].runtime_options.as_deref().unwrap();
    assert_eq!(opts.default_effort.as_deref(), Some("high"));
    assert_eq!(opts.default_service_tier.as_deref(), Some("fast"));

    let cached = parse_models_result(
        client
            .ok("runtimes/models", json!({"runtime": "codex"}))
            .await,
    );
    assert_eq!(cached, loaded);

    let refreshed = parse_models_result(
        client
            .ok(
                "runtimes/models",
                json!({"runtime": "codex", "refresh": true}),
            )
            .await,
    );
    let ids: Vec<&str> = refreshed.models.iter().map(|m| m.id.as_str()).collect();
    assert_eq!(ids, vec!["gpt-refreshed"]);

    let log = read_json_log(&fixture.codex_log);
    assert!(
        log.iter()
            .all(|entry| entry["method"] != "thread/start" && entry["method"] != "thread/resume"),
        "codex model probe must never open a thread: {log:?}"
    );
    fixture.assert_no_sessions_created();
    client.finish().await;
}

#[tokio::test]
async fn runtimes_models_claude_rejects_below_2_1_322_and_probes_2_1_322_without_persistence() {
    let fixture = ModelsFixture::new("http://127.0.0.1:9");
    write_ndjson(
        &fixture.claude_script,
        &[
            expect(json!({"type": "control_request", "request": {"subtype": "initialize"}})),
            emit(json!({"type": "control_response", "response": {
                "subtype": "success",
                "request_id": "$id",
                "response": {
                    "commands": [],
                    "models": [
                        {
                            "value": "default",
                            "resolvedModel": "claude-sonnet-4-6",
                            "supportsEffort": true,
                            "supportedEffortLevels": ["low", "medium", "high"]
                        },
                        {
                            "value": "opus",
                            "resolvedModel": "claude-opus-4-6",
                            "supportsEffort": true,
                            "supportedEffortLevels": ["low", "high", "xhigh"]
                        }
                    ]
                }
            }})),
        ],
    );

    let mut old_client = fixture.client(&[(FAKE_CLAUDE_VERSION, "2.1.310")], true);
    let err = old_client
        .call("runtimes/models", json!({"runtime": "claude"}))
        .await
        .unwrap_err();
    assert_eq!(
        err["message"].as_str(),
        Some("claude 2.1.310 is older than the minimum supported version 2.1.322")
    );
    let old_log = read_json_log(&fixture.claude_log);
    assert!(
        old_log
            .iter()
            .all(|entry| entry["argv"] == json!(["--version"])),
        "old claude must never spawn -p: {old_log:?}"
    );
    old_client.finish().await;

    let _ = std::fs::remove_file(&fixture.claude_log);
    let mut ok_client = fixture.client(&[(FAKE_CLAUDE_VERSION, "2.1.322")], true);
    let loaded = parse_models_result(
        ok_client
            .ok("runtimes/models", json!({"runtime": "claude"}))
            .await,
    );
    let ids: Vec<&str> = loaded.models.iter().map(|m| m.id.as_str()).collect();
    assert_eq!(ids, vec!["default", "opus"]);
    assert_eq!(loaded.default_model.as_deref(), Some("default"));
    let default_opts = loaded.models[0].runtime_options.as_deref().unwrap();
    let efforts: Vec<&str> = default_opts
        .efforts
        .iter()
        .map(|e| e.value.as_str())
        .collect();
    assert_eq!(efforts, vec!["off", "low", "medium", "high"]);
    assert_eq!(default_opts.default_effort.as_deref(), Some("high"));

    let cached = parse_models_result(
        ok_client
            .ok("runtimes/models", json!({"runtime": "claude"}))
            .await,
    );
    assert_eq!(cached, loaded);

    let ok_log = read_json_log(&fixture.claude_log);
    let probe_launches: Vec<&Value> = ok_log
        .iter()
        .filter(|entry| entry["argv"].is_array() && entry["argv"] != json!(["--version"]))
        .collect();
    assert_eq!(
        probe_launches.len(),
        1,
        "cache hit must reuse single probe: {ok_log:?}"
    );
    let argv: Vec<&str> = probe_launches[0]["argv"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(argv.contains(&"--no-session-persistence"), "{argv:?}");
    assert!(argv.contains(&"--strict-mcp-config"), "{argv:?}");
    assert!(!argv.contains(&"--session-id"), "{argv:?}");
    assert!(!argv.contains(&"--resume"), "{argv:?}");
    fixture.assert_no_sessions_created();
    ok_client.finish().await;
}

#[tokio::test]
async fn runtimes_models_agy_fetches_cli_models_without_acp_and_caches() {
    let fixture = ModelsFixture::new("http://127.0.0.1:9");
    std::fs::write(
        &fixture.agy_scenario,
        json!({"modelsExitCode": 1}).to_string(),
    )
    .unwrap();
    let mut client = fixture.client(&[], true);

    let err = client
        .call("runtimes/models", json!({"runtime": "agy"}))
        .await
        .unwrap_err();
    assert!(err["message"].as_str().unwrap().contains("exited"), "{err}");

    std::fs::write(&fixture.agy_scenario, "{}").unwrap();
    let loaded = parse_models_result(
        client
            .ok("runtimes/models", json!({"runtime": "agy"}))
            .await,
    );
    let ids: Vec<&str> = loaded.models.iter().map(|m| m.id.as_str()).collect();
    assert_eq!(
        ids,
        vec![
            "gemini-4-neon-high",
            "gemini-3.8-flash-low",
            "claude-opus-5-5-high"
        ]
    );
    assert_eq!(loaded.default_model, None);
    let cached = parse_models_result(
        client
            .ok("runtimes/models", json!({"runtime": "agy"}))
            .await,
    );
    assert_eq!(cached, loaded);

    let refreshed = parse_models_result(
        client
            .ok(
                "runtimes/models",
                json!({"runtime": "agy", "refresh": true}),
            )
            .await,
    );
    assert_eq!(refreshed.models, loaded.models);

    let log = read_json_log(&fixture.agy_log);
    let model_spawns = log
        .iter()
        .filter(|entry| entry["kind"] == "spawn" && entry["argv"] == json!(["models"]))
        .count();
    let acp_spawns = log
        .iter()
        .filter(|entry| entry["kind"] == "spawn" && entry["argv"][0] == "acp")
        .count();
    assert_eq!(
        model_spawns, 3,
        "expected failed + initial + refresh agy models spawns: {log:?}"
    );
    assert_eq!(
        acp_spawns, 0,
        "agy model probe must not spawn agy acp: {log:?}"
    );
    fixture.assert_no_sessions_created();
    client.finish().await;
}

#[tokio::test]
async fn runtimes_switch_runtime_applies_thinking_and_runtime_options_atomically() {
    let mock_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(sse_reply("turn-1-chui"))
        .up_to_n_times(1)
        .mount(&mock_server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(sse_reply("turn-3-chui-beta"))
        .mount(&mock_server)
        .await;

    let fixture = ModelsFixture::new(&mock_server.uri());
    std::fs::write(
        &fixture.fake_script,
        json!({
            "turns": [
                { "steps": [{ "op": "text", "text": "turn-2-fake" }] }
            ]
        })
        .to_string(),
    )
    .unwrap();

    let mut client = fixture.client(&[], true);
    let opened = snapshot(
        client
            .ok(
                "session/open",
                json!({
                    "cwd": fixture.cwd,
                    "model": "fixture/alpha",
                    "thinking": "low"
                }),
            )
            .await,
    );
    let thread = opened.thread_id.0.clone();
    let session_path = opened.path.clone();

    persist_initial_native_settings(&mut client, &thread).await;

    let bad_thinking = client
        .call(
            "session/submit",
            json!({
                "thread_id": thread,
                "op": {"kind": "switch_runtime", "runtime": "fake", "thinking": "high"}
            }),
        )
        .await
        .unwrap_err();
    assert_eq!(bad_thinking["code"], RUNTIME_UNSUPPORTED_CODE);
    assert_eq!(bad_thinking["data"]["feature"], "set_thinking");

    let bad_opts = client
        .call(
            "session/submit",
            json!({
                "thread_id": thread,
                "op": {"kind": "switch_runtime", "runtime": "chui", "runtime_options": {"effort": "high"}}
            }),
        )
        .await
        .unwrap_err();
    assert_eq!(bad_opts["code"], RUNTIME_UNSUPPORTED_CODE);
    assert_eq!(bad_opts["data"]["feature"], "set_runtime_options");

    let rejected_opt = client
        .call(
            "session/submit",
            json!({
                "thread_id": thread,
                "op": {
                    "kind": "switch_runtime",
                    "runtime": "fake",
                    "model": "fake/fake-model",
                    "runtime_options": {"effort": "not-supported"}
                }
            }),
        )
        .await
        .unwrap_err();
    assert!(
        rejected_opt["message"]
            .as_str()
            .unwrap()
            .contains("not-supported"),
        "{rejected_opt}"
    );
    let still_chui = snapshot(
        client
            .ok("session/snapshot", json!({"thread_id": thread}))
            .await,
    );
    assert_eq!(still_chui.runtime.as_deref(), Some("chui"));

    submit_op(
        &mut client,
        &thread,
        json!({
            "kind": "switch_runtime",
            "runtime": "fake",
            "model": "fake/fake-model",
            "runtime_options": {"effort": "high", "service_tier": "fast"}
        }),
    )
    .await;
    let fake_snap = snapshot(
        client
            .ok("session/snapshot", json!({"thread_id": thread}))
            .await,
    );
    assert_eq!(fake_snap.runtime.as_deref(), Some("fake"));
    assert_eq!(
        fake_snap
            .runtime_options
            .as_ref()
            .and_then(|o| o.effort.as_deref()),
        Some("high")
    );
    assert_eq!(
        fake_snap
            .runtime_options
            .as_ref()
            .and_then(|o| o.service_tier.as_deref()),
        Some("fast")
    );
    let (fake_model, _) = latest_session_updated(&fake_snap);
    assert_eq!(fake_model.id, "fake-model");

    submit_op(
        &mut client,
        &thread,
        json!({"kind": "user_input", "delivery": "follow_up", "content": [{"kind": "text", "text": "hello 2"}]}),
    )
    .await;
    client.until(is_completed).await;
    let log = fixture.fake_log_lines();
    let set_opts_idx = log
        .iter()
        .position(|line| {
            line.contains("set_runtime_options")
                && line.contains("\"effort\":\"high\"")
                && line.contains("\"service_tier\":\"fast\"")
        })
        .unwrap_or_else(|| panic!("expected set_runtime_options in fake log: {log:?}"));
    let start_turn_idx = log
        .iter()
        .position(|line| line.starts_with("start_turn "))
        .unwrap_or_else(|| panic!("expected start_turn in fake log: {log:?}"));
    assert!(
        set_opts_idx < start_turn_idx,
        "runtime_options must apply before first turn: {log:?}"
    );

    submit_op(
        &mut client,
        &thread,
        json!({
            "kind": "switch_runtime",
            "runtime": "chui",
            "model": "fixture/beta",
            "thinking": "high"
        }),
    )
    .await;
    let chui_snap = snapshot(
        client
            .ok("session/snapshot", json!({"thread_id": thread}))
            .await,
    );
    assert_eq!(chui_snap.runtime.as_deref(), Some("chui"));
    let (native_model, native_thinking) = latest_session_updated(&chui_snap);
    assert_eq!(native_model.id, "beta");
    assert_eq!(native_thinking, Some(ThinkingLevel::High));

    submit_op(
        &mut client,
        &thread,
        json!({"kind": "user_input", "delivery": "follow_up", "content": [{"kind": "text", "text": "hello 3"}]}),
    )
    .await;
    let done = client.until(is_completed).await;
    assert!(done.iter().any(|ev| matches!(
        &ev.event.event,
        EventKind::TurnCompleted { turn } if turn.status == TurnStatus::Completed
    )));
    let requests = mock_server.received_requests().await.unwrap();
    let last_body: Value = serde_json::from_slice(&requests.last().unwrap().body).unwrap();
    assert_eq!(last_body["model"], "beta", "{last_body}");
    assert_eq!(last_body["reasoning_effort"], "high", "{last_body}");

    client
        .ok("session/close", json!({"thread_id": thread}))
        .await;
    let reopened = snapshot(
        client
            .ok("session/open", json!({"path": session_path}))
            .await,
    );
    let (reopened_model, reopened_thinking) = latest_session_updated(&reopened);
    assert_eq!(reopened_model.id, "beta");
    assert_eq!(reopened_thinking, Some(ThinkingLevel::High));
    client.finish().await;
}

#[tokio::test]
async fn runtimes_switch_runtime_to_codex_sends_model_and_options_on_first_turn() {
    let fixture = ModelsFixture::new("http://127.0.0.1:9");
    let thread_id = "thr-switch-codex";
    write_ndjson(
        &fixture.codex_script,
        &[
            expect(json!({"method": "initialize"})),
            emit(json!({"id": "$id", "result": {"userAgent": "fake/0.171.0"}})),
            expect(json!({"method": "initialized"})),
            expect(json!({"method": "thread/start", "params": {"model": "gpt-5.5-codex"}})),
            emit(json!({"id": "$id", "result": {
                "thread": {"id": thread_id, "turns": []},
                "model": "gpt-5.5-codex",
                "reasoningEffort": "medium",
                "serviceTier": "standard"
            }})),
            expect(json!({"method": "model/list"})),
            emit(json!({"id": "$id", "result": {
                "data": [
                    {
                        "id": "gpt-5.5-codex",
                        "model": "gpt-5.5-codex",
                        "hidden": false,
                        "isDefault": true,
                        "supportedReasoningEfforts": [
                            {"reasoningEffort": "medium"},
                            {"reasoningEffort": "persistent"}
                        ],
                        "defaultReasoningEffort": "medium",
                        "serviceTiers": [{"id": "standard"}, {"id": "fast"}],
                        "defaultServiceTier": "standard"
                    },
                    {
                        "id": "gpt-5.4-mini",
                        "model": "gpt-5.4-mini",
                        "hidden": false,
                        "supportedReasoningEfforts": [{"reasoningEffort": "low"}],
                        "defaultReasoningEffort": "low",
                        "serviceTiers": []
                    }
                ],
                "nextCursor": null
            }})),
            expect(json!({"method": "skills/list"})),
            emit(json!({"id": "$id", "result": {"data": []}})),
            expect(json!({"method": "thread/goal/get", "params": {"threadId": thread_id}})),
            emit(json!({"id": "$id", "result": {"goal": null}})),
            expect(json!({
                "method": "turn/start",
                "params": {
                    "threadId": thread_id,
                    "model": "gpt-5.5-codex",
                    "effort": "persistent",
                    "serviceTier": "fast"
                }
            })),
            emit(
                json!({"id": "$id", "result": {"turn": {"id": "ct-1", "items": [], "status": "inProgress"}}}),
            ),
            emit(
                json!({"method": "turn/started", "params": {"threadId": thread_id, "turn": {"id": "ct-1", "items": [], "status": "inProgress"}}}),
            ),
            emit(
                json!({"method": "item/completed", "params": {"threadId": thread_id, "turnId": "ct-1", "item": {"type": "agentMessage", "id": "m1", "text": "codex ok"}}}),
            ),
            emit(
                json!({"method": "turn/completed", "params": {"threadId": thread_id, "turn": {"id": "ct-1", "items": [], "status": "completed"}}}),
            ),
        ],
    );

    let mut client = fixture.client(&[], true);
    let opened = snapshot(client.ok("session/open", json!({"cwd": fixture.cwd})).await);
    let thread = opened.thread_id.0.clone();

    submit_op(
        &mut client,
        &thread,
        json!({
            "kind": "switch_runtime",
            "runtime": "codex",
            "model": "codex/gpt-5.5-codex",
            "runtime_options": {"effort": "persistent", "service_tier": "fast"}
        }),
    )
    .await;
    let switched = snapshot(
        client
            .ok("session/snapshot", json!({"thread_id": thread}))
            .await,
    );
    assert_eq!(switched.runtime.as_deref(), Some("codex"));
    assert_eq!(
        switched
            .runtime_options
            .as_ref()
            .and_then(|o| o.effort.as_deref()),
        Some("persistent")
    );
    assert_eq!(
        switched
            .runtime_options
            .as_ref()
            .and_then(|o| o.service_tier.as_deref()),
        Some("fast")
    );

    submit_op(
        &mut client,
        &thread,
        json!({"kind": "user_input", "delivery": "follow_up", "content": [{"kind": "text", "text": "run on codex"}]}),
    )
    .await;
    client.until(is_completed).await;

    submit_op(
        &mut client,
        &thread,
        json!({
            "kind": "switch_runtime",
            "runtime": "codex",
            "model": "gpt-5.4-mini",
            "runtime_options": {"effort": "low"}
        }),
    )
    .await;
    let updated = snapshot(
        client
            .ok("session/snapshot", json!({"thread_id": thread}))
            .await,
    );
    let (model, _) = latest_session_updated(&updated);
    assert_eq!(model.id, "gpt-5.4-mini");
    assert_eq!(
        updated
            .runtime_options
            .as_ref()
            .and_then(|o| o.effort.as_deref()),
        Some("low")
    );
    assert_eq!(
        updated
            .runtime_options
            .as_ref()
            .and_then(|o| o.service_tier.as_deref()),
        None
    );
    client.finish().await;
}

#[tokio::test]
async fn runtimes_switch_runtime_rejects_unknown_native_model_without_closing_or_writing_handoff() {
    let fixture = ModelsFixture::new("http://127.0.0.1:9");
    std::fs::write(
        &fixture.fake_script,
        json!({
            "turns": [
                { "steps": [{ "op": "text", "text": "turn-1-fake" }] },
                { "steps": [{ "op": "text", "text": "turn-2-fake-still-alive" }] }
            ]
        })
        .to_string(),
    )
    .unwrap();

    let mut client = fixture.client(&[], true);
    let opened = snapshot(
        client
            .ok(
                "session/open",
                json!({
                    "cwd": fixture.cwd,
                    "runtime": "fake",
                    "model": "fake/fake-model"
                }),
            )
            .await,
    );
    let thread = opened.thread_id.0.clone();
    let session_path = opened.path.clone();

    submit_op(
        &mut client,
        &thread,
        json!({"kind": "user_input", "delivery": "follow_up", "content": [{"kind": "text", "text": "first fake turn"}]}),
    )
    .await;
    client.until(is_completed).await;

    let starts_before = fixture
        .fake_log_lines()
        .iter()
        .filter(|line| line.starts_with("start "))
        .count();
    assert_eq!(starts_before, 1);

    let unknown_model_err = client
        .call(
            "session/submit",
            json!({
                "thread_id": thread,
                "op": {
                    "kind": "switch_runtime",
                    "runtime": "chui",
                    "model": "fixture/does-not-exist"
                }
            }),
        )
        .await
        .unwrap_err();
    assert!(
        unknown_model_err["message"]
            .as_str()
            .unwrap()
            .contains("unknown model"),
        "{unknown_model_err}"
    );

    let unknown_provider_err = client
        .call(
            "session/submit",
            json!({
                "thread_id": thread,
                "op": {
                    "kind": "switch_runtime",
                    "runtime": "chui",
                    "model": "missing-provider/alpha"
                }
            }),
        )
        .await
        .unwrap_err();
    assert!(
        unknown_provider_err["message"]
            .as_str()
            .unwrap()
            .contains("unknown provider"),
        "{unknown_provider_err}"
    );

    let still_fake = snapshot(
        client
            .ok("session/snapshot", json!({"thread_id": thread}))
            .await,
    );
    assert_eq!(still_fake.runtime.as_deref(), Some("fake"));

    let starts_after = fixture
        .fake_log_lines()
        .iter()
        .filter(|line| line.starts_with("start "))
        .count();
    assert_eq!(
        starts_after,
        1,
        "rejected switch must not close and restart active external runtime: {:?}",
        fixture.fake_log_lines()
    );

    let entries = read_json_log(Path::new(&session_path));
    let switch_or_handoff: Vec<&Value> = entries
        .iter()
        .filter(|entry| {
            matches!(
                entry.get("custom_kind").and_then(Value::as_str),
                Some("runtime.switch" | "runtime.handoff")
            )
        })
        .collect();
    assert!(
        switch_or_handoff.is_empty(),
        "rejected switch must write zero runtime.switch/runtime.handoff entries: {switch_or_handoff:?}"
    );

    submit_op(
        &mut client,
        &thread,
        json!({"kind": "user_input", "delivery": "follow_up", "content": [{"kind": "text", "text": "second fake turn"}]}),
    )
    .await;
    let done = client.until(is_completed).await;
    assert!(done.iter().any(|ev| matches!(
        &ev.event.event,
        EventKind::TurnCompleted { turn } if turn.status == TurnStatus::Completed
    )));
    client.finish().await;
}
