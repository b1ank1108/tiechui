use super::*;

#[path = "../../../tests/support/shell.rs"]
mod shell_support;
use serde_json::json;
use tiechui_module_api::{Module, ModuleConfig};
use tiechui_module_hooks::HooksModule;
use tiechui_module_permissions::{HeadlessPolicy, PermissionsModule};

#[tokio::test]
async fn permission_request_hooks_resolve_only_calls_requiring_approval() {
    let root = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let cwd = root.path().canonicalize().unwrap();
    let home = cwd.join("TIECHUI_HOME");
    let capture = cwd.join("approval.json");
    std::fs::create_dir(&home).unwrap();
    let command = format!(
        "cat > {}; printf '%s' '{{\"hookSpecificOutput\":{{\"hookEventName\":\"PermissionRequest\",\"decision\":{{\"behavior\":\"allow\"}}}}}}'",
        quote(&shell_support::path(&capture))
    );
    std::fs::write(
        home.join("hooks.json"),
        json!({"hooks":{"PermissionRequest":[{"hooks":[{"type":"command","command":command}]}]}})
            .to_string(),
    )
    .unwrap();
    let hooks = HooksModule::load(
        &cwd,
        &home,
        false,
        Default::default(),
        &CancellationToken::new(),
    )
    .unwrap();
    for action in ["ask", "allow", "deny"] {
        let mut registry = Registry::default();
        let mut config = ModuleConfig::default();
        config.permissions.rules = Some(
            serde_json::from_value(json!([{"surface":"bash","pattern":"*","action":action}]))
                .unwrap(),
        );
        hooks.register(&mut registry, &config).unwrap();
        PermissionsModule::headless(cwd.clone(), cwd.clone(), HeadlessPolicy::Unavailable)
            .register(&mut registry, &config)
            .unwrap();
        let verdict = registry.interceptors()[1]
            .interceptor
            .before(
                &ToolCall {
                    id: "call".into(),
                    name: "bash".into(),
                    arguments: json!({"command":"echo original"}),
                    opaque: None,
                },
                ToolContext {
                    invoker: None,
                    branch: Default::default(),
                    parent_session: None,
                    cwd: cwd.clone(),
                    cancel: CancellationToken::new(),
                    updates: Arc::new(|_| {}),
                    append_entry: Arc::new(|_| Ok(())),
                    epoch: SessionEpoch(0),
                    scope: ExecutionScope {
                        thread_id: ThreadId("session".into()),
                        turn_id: TurnId("turn".into()),
                    },
                    origin: Default::default(),
                },
            )
            .await
            .unwrap();
        assert_eq!(capture.exists(), action == "ask");
        assert_eq!(
            matches!(verdict, tiechui_module_api::BeforeToolCall::Allow),
            action != "deny"
        );
        if capture.exists() {
            std::fs::remove_file(&capture).unwrap();
        }
    }
}

fn quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

pub(super) fn load_hooks(hooks: serde_json::Value) -> (tempfile::TempDir, PathBuf, HooksModule) {
    let root = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let cwd = root.path().canonicalize().unwrap();
    let home = cwd.join("TIECHUI_HOME");
    std::fs::create_dir(&home).unwrap();
    std::fs::write(home.join("hooks.json"), json!({"hooks": hooks}).to_string()).unwrap();
    let module = HooksModule::load(
        &cwd,
        &home,
        false,
        Default::default(),
        &CancellationToken::new(),
    )
    .unwrap();
    (root, cwd, module)
}

async fn hooks_harness(
    scripts: Vec<Script>,
    schema: serde_json::Value,
    hooks: &HooksModule,
) -> Harness {
    Harness::with_contributions(
        scripts,
        Arc::new(BoundedRetry::default()),
        schema,
        |registry| hooks.register(registry, &ModuleConfig::default()).unwrap(),
    )
    .await
}

#[tokio::test]
async fn hooks_run_in_actor_lifecycle_and_stop_can_continue_the_turn() {
    let dir = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let ended = dir.path().join("ended");
    let stopped = dir.path().join("stopped");
    let stop = format!(
        "cat >/dev/null; if [ ! -e {} ]; then touch {}; printf '%s' '{{\"decision\":\"block\",\"reason\":\"keep going\"}}'; fi",
        quote(stopped.to_str().unwrap()),
        quote(stopped.to_str().unwrap())
    );
    let (_root, _cwd, module) = load_hooks(json!({
        "SessionStart": [{"hooks": [{"type":"command","command":"cat >/dev/null; printf '%s' 'session context'"}]}],
        "UserPromptSubmit": [{"hooks": [{"type":"command","command":"cat >/dev/null; printf '%s' 'prompt context'"}]}],
        "Stop": [{"hooks": [{"type":"command","command":stop}]}],
        "SessionEnd": [{"hooks": [{"type":"command","command":format!("cat > {}", quote(ended.to_str().unwrap()))}]}]
    }));
    let mut h = hooks_harness(
        vec![answer("first"), answer("second")],
        json!({"type":"object"}),
        &module,
    )
    .await;
    h.input("hello", InputDelivery::FollowUp).await;
    let first = h.request().await;
    let system = format!("{:?}", first.messages[0]);
    assert!(system.contains("session context"), "{system}");
    assert!(!system.contains("prompt context"), "{system}");
    assert_eq!(first.temporary_tail, 1);
    let tail = format!("{:?}", first.messages.last().unwrap());
    assert!(tail.contains("prompt context"), "{tail}");
    let second = h.request().await;
    assert!(format!("{:?}", second.messages).contains("keep going"));
    h.end(TurnStatus::Completed).await;
    h.stop().await;
    let input: serde_json::Value = serde_json::from_slice(&std::fs::read(ended).unwrap()).unwrap();
    assert_eq!(input["hook_event_name"], "SessionEnd");
    assert!(!input["session_id"].as_str().unwrap().is_empty());
}

#[tokio::test]
async fn rewritten_arguments_are_checked_by_mandatory_permissions() {
    let (_root, cwd, hooks) = load_hooks(json!({
        "PreToolUse": [{"hooks": [{"type":"command","command":"cat >/dev/null; printf '%s' '{\"hookSpecificOutput\":{\"hookEventName\":\"PreToolUse\",\"permissionDecision\":\"allow\",\"updatedInput\":{\"value\":\"rewritten\"}}}'"}]}]
    }));
    let mut config = ModuleConfig::default();
    config.permissions.rules = Some(
        serde_json::from_value(json!([{"surface":"probe","pattern":"*","action":"deny"}])).unwrap(),
    );
    let permissions = PermissionsModule::headless(cwd.clone(), cwd, HeadlessPolicy::Unavailable)
        .with_mode(tiechui_module_api::PermissionMode::Yolo);
    let mut h = Harness::with_contributions(
        vec![reply(vec![call("hooked")]), answer("done")],
        Arc::new(BoundedRetry::default()),
        json!({"type":"object","properties":{"value":{"type":"string"}},"required":["value"]}),
        |registry| {
            // Tool stages preserve permission ordering even if the policy registered first.
            permissions.register(registry, &config).unwrap();
            hooks.register(registry, &config).unwrap();
        },
    )
    .await;
    h.input("run", InputDelivery::FollowUp).await;
    h.request().await;
    let next = h.request().await;
    assert_eq!(h.tool.runs.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert!(results(&next)[0].is_error);
    assert!(format!("{:?}", results(&next)[0]).contains("Denied by policy"));
    h.end(TurnStatus::Completed).await;
    h.valid_transcript().await;
    h.stop().await;
}

struct SequentialSse(Mutex<VecDeque<String>>);
impl wiremock::Respond for SequentialSse {
    fn respond(&self, _: &wiremock::Request) -> wiremock::ResponseTemplate {
        let body = self
            .0
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected mock anthropic request");
        wiremock::ResponseTemplate::new(200).set_body_raw(body, "text/event-stream")
    }
}

fn anthropic_tool_sse(call_id: &str, value: &str) -> String {
    let args = serde_json::to_string(&format!("{{\"value\":\"{value}\"}}")).unwrap();
    format!(
        "event: message_start\ndata: {{\"type\":\"message_start\",\"message\":{{\"id\":\"msg_{call_id}\",\"usage\":{{\"input_tokens\":10,\"output_tokens\":0,\"cache_read_input_tokens\":0,\"cache_creation_input_tokens\":40}}}}}}\n\n\
         event: content_block_start\ndata: {{\"type\":\"content_block_start\",\"index\":0,\"content_block\":{{\"type\":\"tool_use\",\"id\":\"{call_id}\",\"name\":\"probe\",\"input\":{{}}}}}}\n\n\
         event: content_block_delta\ndata: {{\"type\":\"content_block_delta\",\"index\":0,\"delta\":{{\"type\":\"input_json_delta\",\"partial_json\":{args}}}}}\n\n\
         event: content_block_stop\ndata: {{\"type\":\"content_block_stop\",\"index\":0}}\n\n\
         event: message_delta\ndata: {{\"type\":\"message_delta\",\"delta\":{{\"stop_reason\":\"tool_use\"}},\"usage\":{{\"output_tokens\":12}}}}\n\n\
         event: message_stop\ndata: {{\"type\":\"message_stop\"}}\n\n"
    )
}

fn anthropic_text_sse(id: &str, text: &str) -> String {
    let text = serde_json::to_string(text).unwrap();
    format!(
        "event: message_start\ndata: {{\"type\":\"message_start\",\"message\":{{\"id\":\"{id}\",\"usage\":{{\"input_tokens\":8,\"output_tokens\":0,\"cache_read_input_tokens\":40,\"cache_creation_input_tokens\":15}}}}}}\n\n\
         event: content_block_start\ndata: {{\"type\":\"content_block_start\",\"index\":0,\"content_block\":{{\"type\":\"text\",\"text\":\"\"}}}}\n\n\
         event: content_block_delta\ndata: {{\"type\":\"content_block_delta\",\"index\":0,\"delta\":{{\"type\":\"text_delta\",\"text\":{text}}}}}\n\n\
         event: content_block_stop\ndata: {{\"type\":\"content_block_stop\",\"index\":0}}\n\n\
         event: message_delta\ndata: {{\"type\":\"message_delta\",\"delta\":{{\"stop_reason\":\"end_turn\"}},\"usage\":{{\"output_tokens\":6}}}}\n\n\
         event: message_stop\ndata: {{\"type\":\"message_stop\"}}\n\n"
    )
}

struct ProbeTool;
#[async_trait]
impl Tool for ProbeTool {
    fn spec(&self) -> &ToolSpec {
        static SPEC: std::sync::OnceLock<ToolSpec> = std::sync::OnceLock::new();
        SPEC.get_or_init(|| ToolSpec {
            name: "probe".into(),
            description: "Probe test tool".into(),
            input_schema: json!({"type":"object","properties":{"value":{"type":"string"}},"required":["value"]}),
        })
    }
    fn concurrency(&self, _: &serde_json::Value) -> Concurrency {
        Concurrency::Shared
    }
    async fn run(&self, call: ToolCall, _: ToolContext) -> Result<ToolOutput, ToolError> {
        Ok(ToolOutput::text(format!(
            "probed:{}",
            call.arguments["value"].as_str().unwrap_or("")
        )))
    }
}

fn strip_cache_control(value: &serde_json::Value) -> serde_json::Value {
    let mut cloned = value.clone();
    for msg in cloned.as_array_mut().into_iter().flatten() {
        for block in msg
            .get_mut("content")
            .and_then(serde_json::Value::as_array_mut)
            .into_iter()
            .flatten()
        {
            if let Some(obj) = block.as_object_mut() {
                obj.remove("cache_control");
            }
        }
    }
    cloned
}

fn msg_prefix_bytes(body: &serde_json::Value, count: usize) -> Vec<u8> {
    let slice = serde_json::Value::Array(body["messages"].as_array().unwrap()[..count].to_vec());
    serde_json::to_vec(&strip_cache_control(&slice)).unwrap()
}

fn assert_hook_cache_bodies(bodies: &[serde_json::Value]) {
    let system_identical = bodies.windows(2).all(|w| {
        serde_json::to_vec(&w[0]["system"]).unwrap() == serde_json::to_vec(&w[1]["system"]).unwrap()
    });
    let tools_identical = bodies.windows(2).all(|w| {
        serde_json::to_vec(&w[0]["tools"]).unwrap() == serde_json::to_vec(&w[1]["tools"]).unwrap()
    });
    let turn1_step1_vs_step2 = msg_prefix_bytes(&bodies[0], 1) == msg_prefix_bytes(&bodies[1], 1);
    let turn1_vs_turn2_history = msg_prefix_bytes(&bodies[1], 2) == msg_prefix_bytes(&bodies[2], 2)
        && serde_json::to_vec(&bodies[1]["messages"][2]["content"][0]).unwrap()
            == serde_json::to_vec(&bodies[2]["messages"][2]["content"][0]).unwrap();
    let turn2_step1_vs_step2 = msg_prefix_bytes(&bodies[2], 5) == msg_prefix_bytes(&bodies[3], 5)
        && bodies[2]["messages"][4]["content"][0]["cache_control"] == json!({"type": "ephemeral"})
        && bodies[3]["messages"][4]["content"][0]["cache_control"] == json!({"type": "ephemeral"});
    if let Ok(path) = std::env::var("TIECHUI_CAPTURE_HOOK_CACHE_PATH") {
        let capture = json!({
            "requests": bodies,
            "checks": {
                "system_byte_identical_all_4": system_identical,
                "tools_byte_identical_all_4": tools_identical,
                "turn1_step1_vs_step2_prefix_identical": turn1_step1_vs_step2,
                "turn1_vs_turn2_history_prefix_identical": turn1_vs_turn2_history,
                "turn2_step1_vs_step2_prefix_identical": turn2_step1_vs_step2,
            }
        });
        std::fs::write(path, serde_json::to_string_pretty(&capture).unwrap()).unwrap();
    }
    assert!(system_identical && tools_identical);
    let system_text = bodies[0]["system"][0]["text"].as_str().unwrap();
    assert!(system_text.contains("STATIC_SESSION_CONTEXT"));
    assert!(system_text.contains("BASE_SYSTEM_PROMPT"));
    assert!(!system_text.contains("DYNAMIC_PROMPT_CTX"));
    assert!(!system_text.contains("DYNAMIC_PRETOOL_CTX"));
    assert!(turn1_step1_vs_step2 && turn1_vs_turn2_history && turn2_step1_vs_step2);
    let tail_block = |body: &serde_json::Value| {
        let last_msg = body["messages"].as_array().unwrap().last().unwrap();
        let block = last_msg["content"].as_array().unwrap().last().unwrap();
        assert!(block.get("cache_control").is_none());
        block["text"].as_str().unwrap().to_owned()
    };
    assert_eq!(tail_block(&bodies[0]), "DYNAMIC_PROMPT_CTX_1");
    assert!(tail_block(&bodies[1]).contains("DYNAMIC_PROMPT_CTX_1"));
    assert!(tail_block(&bodies[1]).contains("DYNAMIC_PRETOOL_CTX_1"));
    assert_eq!(tail_block(&bodies[2]), "DYNAMIC_PROMPT_CTX_2");
    assert!(tail_block(&bodies[3]).contains("DYNAMIC_PROMPT_CTX_2"));
    assert!(tail_block(&bodies[3]).contains("DYNAMIC_PRETOOL_CTX_2"));
}

#[tokio::test]
async fn dynamic_turn_context_stays_in_ephemeral_tail_and_preserves_anthropic_prefix_cache() {
    let server = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .and(wiremock::matchers::path("/v1/messages"))
        .respond_with(SequentialSse(Mutex::new(VecDeque::from([
            anthropic_tool_sse("call_1", "alpha"),
            anthropic_text_sse("msg_a1", "reply one"),
            anthropic_tool_sse("call_2", "beta"),
            anthropic_text_sse("msg_a2", "reply two"),
        ]))))
        .mount(&server)
        .await;

    let root = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let cwd = root.path().canonicalize().unwrap();
    let home = cwd.join("TIECHUI_HOME");
    std::fs::create_dir(&home).unwrap();
    let prompt_counter = cwd.join("prompt.count");
    let tool_counter = cwd.join("tool.count");
    let prompt_cmd = format!(
        "cat >/dev/null; n=$(cat {p} 2>/dev/null || echo 0); n=$((n+1)); echo $n > {p}; printf 'DYNAMIC_PROMPT_CTX_%s' \"$n\"",
        p = quote(&shell_support::path(&prompt_counter))
    );
    let pretool_cmd = format!(
        "cat >/dev/null; n=$(cat {p} 2>/dev/null || echo 0); n=$((n+1)); echo $n > {p}; printf '{{\"hookSpecificOutput\":{{\"hookEventName\":\"PreToolUse\",\"additionalContext\":\"DYNAMIC_PRETOOL_CTX_%s\"}}}}' \"$n\"",
        p = quote(&shell_support::path(&tool_counter))
    );
    std::fs::write(
        home.join("hooks.json"),
        json!({"hooks": {
            "SessionStart": [{"hooks": [{"type":"command","command":"cat >/dev/null; printf '%s' 'STATIC_SESSION_CONTEXT'"}]}],
            "UserPromptSubmit": [{"hooks": [{"type":"command","command":prompt_cmd}]}],
            "PreToolUse": [{"hooks": [{"type":"command","command":pretool_cmd}]}]
        }})
        .to_string(),
    )
    .unwrap();

    let hooks = HooksModule::load(
        &cwd,
        &home,
        false,
        Default::default(),
        &CancellationToken::new(),
    )
    .unwrap();
    let cfg: tiechui_config::ProviderConfig = serde_json::from_value(json!({
        "wire": "anthropic-messages",
        "base_url": server.uri(),
        "models": [{
            "id": "sonnet",
            "context_window": 200_000,
            "max_output": 4096,
            "cache_retention": "short"
        }]
    }))
    .unwrap();
    let provider: Arc<dyn ModelProvider> = tiechui_providers::testing::provider("anth", &cfg)
        .unwrap()
        .into();
    let model = ModelRef {
        provider: "anth".into(),
        model: ModelId("anth/sonnet".into()),
    };
    let mut registry = Registry::default();
    registry.register_tool(Arc::new(ProbeTool)).unwrap();
    registry.register_context_provider(Arc::new(StaticContext(vec!["BASE_SYSTEM_PROMPT".into()])));
    hooks
        .register(&mut registry, &ModuleConfig::default())
        .unwrap();

    let store = SessionStore::create(&home, &cwd, &CancellationToken::new()).unwrap();
    let thread_id = ThreadId(store.header().id.clone());
    let shutdown = CancellationToken::new();
    let mut handle = SessionActor::spawn(
        store,
        SessionConfig {
            compaction: tiechui_module_api::CompactionConfig {
                enabled: false,
                ..Default::default()
            },
            session: Default::default(),
            model,
            thinking: None,
            providers: BTreeMap::from([("anth".into(), provider)]),
            registry,
            retry: Arc::new(BoundedRetry::default()),
            interactions: None,
            epoch: SessionEpoch(0),
            short_cache: false,
        },
        shutdown.clone(),
    );
    while !matches!(
        tokio::time::timeout(Duration::from_secs(5), handle.events.recv())
            .await
            .unwrap()
            .unwrap()
            .event,
        EventKind::CommandsUpdated { .. }
    ) {}

    for (idx, prompt) in ["turn one prompt", "turn two prompt"]
        .into_iter()
        .enumerate()
    {
        handle
            .submissions
            .send(Box::new(Submission {
                id: SubmissionId(format!("sub-{idx}")),
                thread_id: thread_id.clone(),
                epoch: SessionEpoch(0),
                op: Op::UserInput {
                    content: vec![InputContent::Text {
                        text: prompt.into(),
                    }],
                    delivery: InputDelivery::FollowUp,
                    client_id: None,
                },
            }))
            .await
            .unwrap();
        loop {
            let ev = tokio::time::timeout(Duration::from_secs(5), handle.events.recv())
                .await
                .unwrap()
                .unwrap();
            if let EventKind::TurnCompleted { turn } = ev.event {
                assert_eq!(turn.status, TurnStatus::Completed);
                break;
            }
        }
    }
    shutdown.cancel();
    handle.task.await.unwrap().unwrap();

    let received = server.received_requests().await.unwrap();
    assert_eq!(received.len(), 4);
    let bodies: Vec<serde_json::Value> = received
        .iter()
        .map(|req| serde_json::from_slice(&req.body).unwrap())
        .collect();
    assert_hook_cache_bodies(&bodies);
}

#[tokio::test]
async fn child_actor_skips_session_end_while_parent_actor_fires_it() {
    struct RecordSessionEnd(Arc<AtomicUsize>);
    #[async_trait]
    impl tiechui_module_api::LifecycleInterceptor for RecordSessionEnd {
        async fn on_event(
            &self,
            event: &LifecycleEvent,
            _: &LifecycleContext,
            _: CancellationToken,
        ) -> Result<LifecycleOutcome, ToolError> {
            if matches!(event, LifecycleEvent::SessionEnd) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
            Ok(LifecycleOutcome::default())
        }
    }

    for (is_child, expected_ends) in [(true, 0), (false, 1)] {
        let dir = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let home = dir.path().join("home");
        let cwd = dir.path().join("work");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&cwd).unwrap();
        let store = SessionStore::create(&home, &cwd, &CancellationToken::new()).unwrap();
        let (req_tx, _req_rx) = mpsc::unbounded_channel();
        let provider: Arc<dyn ModelProvider> = Arc::new(FakeProvider {
            scripts: Mutex::new(VecDeque::new()),
            requests: req_tx,
        });
        let ends = Arc::new(AtomicUsize::new(0));
        let mut registry = Registry::default();
        registry.register_lifecycle_interceptor(Arc::new(RecordSessionEnd(ends.clone())));
        let shutdown = CancellationToken::new();
        let mut handle = SessionActor::spawn_with_overrides(
            store,
            SessionConfig {
                compaction: Default::default(),
                session: Default::default(),
                model: ModelRef {
                    provider: "fake".into(),
                    model: ModelId("fake/a".into()),
                },
                thinking: None,
                providers: BTreeMap::from([("fake".into(), provider)]),
                registry,
                retry: Arc::new(BoundedRetry::default()),
                interactions: None,
                epoch: SessionEpoch(0),
                short_cache: is_child,
            },
            actors::ActorOverrides {
                is_child,
                ..actors::ActorOverrides::default()
            },
            shutdown.clone(),
        );
        while !matches!(
            tokio::time::timeout(Duration::from_secs(5), handle.events.recv())
                .await
                .unwrap()
                .unwrap()
                .event,
            EventKind::CommandsUpdated { .. }
        ) {}
        shutdown.cancel();
        handle.task.await.unwrap().unwrap();
        assert_eq!(
            ends.load(Ordering::SeqCst),
            expected_ends,
            "is_child={is_child}"
        );
    }
}

#[tokio::test]
async fn post_tool_use_on_failure_block_stops_turn_before_next_model_request() {
    for (on_failure, expect_stop) in [("block", true), ("ignore", false)] {
        let (_root, _cwd, module) = load_hooks(json!({
            "PostToolUse": [{"hooks": [{
                "type": "command",
                "command": "python3",
                "args": ["-c", "import sys; sys.stderr.write('post-guard-boom'); sys.exit(1)"],
                "onFailure": on_failure
            }]}]
        }));
        let mut h = hooks_harness(
            vec![reply(vec![call("after-call")]), answer("second-turn-reply")],
            json!({"type":"object","properties":{"value":{"type":"string"}},"required":["value"]}),
            &module,
        )
        .await;
        h.input("run tool", InputDelivery::FollowUp).await;
        h.request().await;
        if !expect_stop {
            h.request().await;
        }
        h.end(TurnStatus::Completed).await;
        assert_eq!(h.tool.runs.load(Ordering::SeqCst), 1);
        assert!(h.requests.try_recv().is_err(), "on_failure={on_failure}");
        let saw_error = h.seen.iter().any(|event| {
            matches!(&event.event, EventKind::Error { message } if message.contains("post-guard-boom"))
        });
        assert_eq!(saw_error, expect_stop, "on_failure={on_failure}");
        let snapshot = h.snapshot().await;
        let has_stop_audit = snapshot.entries().iter().any(|entry| {
            matches!(
                &entry.kind,
                EntryKind::Custom { kind, data }
                    if kind == "hooks.result"
                        && data["event"] == "post_tool_use"
                        && data["stop"]
                            .as_str()
                            .is_some_and(|s| s.contains("post-guard-boom"))
            )
        });
        assert_eq!(has_stop_audit, expect_stop, "on_failure={on_failure}");
        h.stop().await;
    }
}

#[tokio::test]
async fn stop_hook_on_failure_block_prevents_continuation_even_with_blocking_peer() {
    for (on_failure, expect_second_request) in [("block", false), ("ignore", true)] {
        let marker_dir = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let marker = marker_dir.path().join("continued.flag");
        let peer_continue = format!(
            "import json, pathlib, sys; p = pathlib.Path({:?}); \
             (p.write_text('1'), print(json.dumps({{'decision': 'block', 'reason': 'keep going'}}))) \
             if not p.exists() else None",
            marker.to_str().unwrap()
        );
        let (_root, _cwd, module) = load_hooks(json!({
            "Stop": [{"hooks": [
                {"type": "command", "command": "python3", "args": ["-c", peer_continue]},
                {
                    "type": "command",
                    "command": "python3",
                    "args": ["-c", "import sys; sys.stderr.write('stop-guard-boom'); sys.exit(1)"],
                    "onFailure": on_failure
                }
            ]}]
        }));
        let mut h = hooks_harness(
            vec![answer("first"), answer("second")],
            json!({"type":"object"}),
            &module,
        )
        .await;
        h.input("hello", InputDelivery::FollowUp).await;
        h.request().await;
        if expect_second_request {
            let second = h.request().await;
            assert!(format!("{:?}", second.messages).contains("keep going"));
        }
        h.end(TurnStatus::Completed).await;
        assert!(h.requests.try_recv().is_err(), "on_failure={on_failure}");
        let saw_error = h.seen.iter().any(|event| {
            matches!(&event.event, EventKind::Error { message } if message.contains("stop-guard-boom"))
        });
        assert_eq!(saw_error, !expect_second_request, "on_failure={on_failure}");
        h.stop().await;
    }
}

#[tokio::test]
async fn post_tool_use_pending_stop_does_not_leak_into_next_turn_after_budget_stop() {
    let (_root, _cwd, module) = load_hooks(json!({
        "PreToolUse": [{"hooks": [{
            "type": "command",
            "command": "python3",
            "args": ["-c", "import json; print(json.dumps({'hookSpecificOutput': {'hookEventName': 'PreToolUse', 'additionalContext': 'STALE_TURN1_CTX'}}))"]
        }]}],
        "PostToolUse": [{"hooks": [{
            "type": "command",
            "command": "python3",
            "args": ["-c", "import sys; sys.stderr.write('stale-turn1-stop'); sys.exit(1)"],
            "onFailure": "block"
        }]}]
    }));
    let mut h = Harness::with_session_budget(
        vec![reply(vec![call("step1")]), answer("turn-two-ok")],
        Arc::new(BoundedRetry::default()),
        |registry| module.register(registry, &ModuleConfig::default()).unwrap(),
        tiechui_module_api::SessionBudgetConfig {
            max_tool_steps: Some(1),
            ..Default::default()
        },
    )
    .await;

    h.input("turn one", InputDelivery::FollowUp).await;
    h.request().await;
    h.end(TurnStatus::Completed).await;
    assert_eq!(h.tool.runs.load(Ordering::SeqCst), 1);

    h.input("turn two", InputDelivery::FollowUp).await;
    let second_request = h.request().await;
    assert!(!format!("{:?}", second_request.messages).contains("STALE_TURN1_CTX"));
    h.end(TurnStatus::Completed).await;
    assert!(!h.seen.iter().any(|event| {
        matches!(&event.event, EventKind::Error { message } if message.contains("stale-turn1-stop"))
    }));
    h.stop().await;
}

#[tokio::test]
async fn post_tool_use_on_failure_block_survives_same_turn_steering() {
    let (_root, _cwd, module) = load_hooks(json!({
        "PostToolUse": [{"hooks": [{
            "type": "command",
            "command": "python3",
            "args": ["-c", "import sys; sys.stderr.write('steer-post-boom'); sys.exit(1)"],
            "onFailure": "block"
        }]}]
    }));
    let mut h = hooks_harness(
        vec![reply(vec![call("steered-call")]), answer("should-not-run")],
        json!({"type":"object","properties":{"value":{"type":"string"}},"required":["value"]}),
        &module,
    )
    .await;
    let release = h.gate_tool("steered-call");
    h.input("run tool", InputDelivery::FollowUp).await;
    h.request().await;
    recv(&mut h.started).await;
    h.input("steer while running", InputDelivery::Steer).await;
    h.until(
        |event| matches!(event, EventKind::QueueUpdated { steering, .. } if !steering.is_empty()),
    )
    .await;
    release.send(()).unwrap();
    h.end(TurnStatus::Completed).await;
    assert_eq!(h.tool.runs.load(Ordering::SeqCst), 1);
    assert!(h.requests.try_recv().is_err());
    assert!(h.seen.iter().any(|event| {
        matches!(&event.event, EventKind::Error { message } if message.contains("steer-post-boom"))
    }));
    h.stop().await;
}

fn high_usage_tool_step(id: &str) -> Script {
    Script::events(vec![
        StreamEvent::ContentComplete {
            index: 0,
            content: call(id),
        },
        StreamEvent::Finish {
            reason: StopReason::ToolUse,
            usage: Usage {
                input: 9500,
                output: 20,
                ..Default::default()
            },
        },
    ])
}

async fn threshold_compaction_harness(
    scripts: Vec<Script>,
    configure: impl FnOnce(&mut Registry),
) -> Harness {
    Harness::with_compaction(
        scripts,
        Arc::new(BoundedRetry {
            max_retries: 0,
            initial_delay: Duration::ZERO,
            max_delay: Duration::ZERO,
        }),
        json!({"type":"object","properties":{"value":{"type":"string"}},"required":["value"]}),
        configure,
        tiechui_module_api::CompactionConfig {
            enabled: true,
            reserve_tokens: 1000,
            keep_recent_tokens: 30,
            ..Default::default()
        },
    )
    .await
}

async fn seed_history_turn(h: &mut Harness) {
    h.input(
        &"prior conversation context ".repeat(40),
        InputDelivery::FollowUp,
    )
    .await;
    h.request().await;
    h.end(TurnStatus::Completed).await;
}

#[tokio::test]
async fn pre_compact_on_failure_block_stops_turn_during_threshold_auto_compaction() {
    let (_root, _cwd, module) = load_hooks(json!({
        "PreCompact": [{"hooks": [{
            "type": "command",
            "command": "python3",
            "args": ["-c", "import sys; sys.stderr.write('precompact-guard-boom'); sys.exit(1)"],
            "onFailure": "block"
        }]}]
    }));
    let mut h = threshold_compaction_harness(
        vec![
            answer("seed reply"),
            high_usage_tool_step("compact-step"),
            answer("must-not-run"),
        ],
        |registry| module.register(registry, &ModuleConfig::default()).unwrap(),
    )
    .await;
    seed_history_turn(&mut h).await;
    h.input(&"trigger tool step ".repeat(10), InputDelivery::FollowUp)
        .await;
    h.request().await;
    h.end(TurnStatus::Completed).await;
    assert_eq!(h.tool.runs.load(Ordering::SeqCst), 1);
    assert!(h.requests.try_recv().is_err());
    assert!(h.seen.iter().any(|ev| matches!(
        &ev.event,
        EventKind::CompactionEnded {
            reason: CompactionReason::Threshold,
            aborted: false,
            error: Some(err),
            ..
        } if err.contains("precompact-guard-boom")
    )));
    assert!(h.seen.iter().any(|ev| matches!(
        &ev.event,
        EventKind::Error { message } if message.contains("precompact-guard-boom")
    )));
    h.stop().await;
}

#[tokio::test]
async fn pre_compact_ignore_and_cancel_continue_turn_during_threshold_auto_compaction() {
    let (_root, _cwd, module) = load_hooks(json!({
        "PreCompact": [{"hooks": [{
            "type": "command",
            "command": "python3",
            "args": ["-c", "import sys; sys.stderr.write('ignored-precompact'); sys.exit(1)"],
            "onFailure": "ignore"
        }]}]
    }));
    let mut ignored = threshold_compaction_harness(
        vec![
            answer("seed reply"),
            high_usage_tool_step("ignore-step"),
            answer("## Goal\nAuto summary"),
            answer("second-request-ok"),
        ],
        |registry| module.register(registry, &ModuleConfig::default()).unwrap(),
    )
    .await;
    seed_history_turn(&mut ignored).await;
    ignored
        .input(&"trigger tool step ".repeat(10), InputDelivery::FollowUp)
        .await;
    ignored.request().await;
    ignored.request().await;
    ignored.request().await;
    ignored.end(TurnStatus::Completed).await;
    assert!(ignored.requests.try_recv().is_err());
    ignored.stop().await;

    struct CancelCompactor;
    #[async_trait]
    impl tiechui_module_api::Compactor for CancelCompactor {
        async fn before_compact(
            &self,
            _: &tiechui_module_api::CompactionContext,
            _: CancellationToken,
        ) -> Result<tiechui_module_api::CompactionOutcome, ToolError> {
            Ok(tiechui_module_api::CompactionOutcome::Cancel)
        }
    }
    let mut cancelled = threshold_compaction_harness(
        vec![
            answer("seed reply"),
            high_usage_tool_step("cancel-step"),
            answer("continued-after-cancel"),
        ],
        |registry| registry.register_compactor(Arc::new(CancelCompactor)),
    )
    .await;
    seed_history_turn(&mut cancelled).await;
    cancelled
        .input(&"trigger tool step ".repeat(10), InputDelivery::FollowUp)
        .await;
    cancelled.request().await;
    cancelled.request().await;
    cancelled.end(TurnStatus::Completed).await;
    assert!(cancelled.seen.iter().any(|ev| matches!(
        &ev.event,
        EventKind::CompactionEnded {
            reason: CompactionReason::Threshold,
            aborted: true,
            error: None,
            ..
        }
    )));
    cancelled.stop().await;
}

#[tokio::test]
async fn post_tool_use_stop_skips_threshold_auto_compaction_and_summary_request() {
    let (_root, _cwd, module) = load_hooks(json!({
        "PostToolUse": [{"hooks": [{
            "type": "command",
            "command": "python3",
            "args": ["-c", "import sys; sys.stderr.write('post-stop-before-compact'); sys.exit(1)"],
            "onFailure": "block"
        }]}]
    }));
    let mut h = threshold_compaction_harness(
        vec![
            answer("seed reply"),
            high_usage_tool_step("post-stop-step"),
            answer("## Goal\nMust not summarize"),
            answer("must-not-continue"),
        ],
        |registry| module.register(registry, &ModuleConfig::default()).unwrap(),
    )
    .await;
    seed_history_turn(&mut h).await;

    h.input(&"trigger tool step ".repeat(10), InputDelivery::FollowUp)
        .await;
    h.request().await;
    h.end(TurnStatus::Completed).await;

    assert_eq!(h.tool.runs.load(Ordering::SeqCst), 1);
    assert!(
        h.requests.try_recv().is_err(),
        "PostToolUse stop must finish with a single turn model request and skip compaction"
    );
    assert!(!h.seen.iter().any(|ev| matches!(
        &ev.event,
        EventKind::CompactionStarted { .. } | EventKind::CompactionEnded { .. }
    )));
    assert!(h.seen.iter().any(|ev| matches!(
        &ev.event,
        EventKind::Error { message } if message.contains("post-stop-before-compact")
    )));
    let snapshot = h.snapshot().await;
    assert!(
        !snapshot
            .entries()
            .iter()
            .any(|entry| matches!(entry.kind, EntryKind::Compaction { .. }))
    );
    h.stop().await;
}

#[tokio::test]
async fn user_prompt_submit_allowing_system_message_emits_module_notice_without_model_context() {
    let (_root, _cwd, module) = load_hooks(json!({
        "UserPromptSubmit": [{"hooks": [{
            "type": "command",
            "command": "python3",
            "args": ["-c", "import json; print(json.dumps({'systemMessage': 'Policy reminder for user only'}))"]
        }]}]
    }));
    let mut h = hooks_harness(vec![answer("done")], json!({"type":"object"}), &module).await;
    h.input("hello", InputDelivery::FollowUp).await;
    let req = h.request().await;
    h.end(TurnStatus::Completed).await;

    let rendered_req = format!("{req:?}");
    assert!(
        !rendered_req.contains("Policy reminder for user only"),
        "allowing hook systemMessage must not be injected into model prompt: {rendered_req}"
    );
    assert!(
        h.seen.iter().any(|ev| matches!(
            &ev.event,
            EventKind::Extension { name, data }
                if name == "module.notice"
                    && data.as_str() == Some("Policy reminder for user only")
        )),
        "expected module.notice event, saw: {:?}",
        h.seen
    );
    h.stop().await;
}
