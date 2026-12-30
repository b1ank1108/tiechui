use super::*;
use tiechui_config::{ModelConfig, ProviderConfig, Thinking, Wire};
use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

const WIRES: [Wire; 2] = [Wire::AnthropicMessages, Wire::OpenaiCompletions];
/// The wires whose replayed requests the encoding tests read.
const ENCODERS: [Wire; 4] = [
    Wire::AnthropicMessages,
    Wire::OpenaiCompletions,
    Wire::OpenaiResponses,
    Wire::GoogleGemini,
];

#[tokio::test]
async fn context_inspection_preserves_http_request_bodies_on_both_wires() {
    use tiechui_module_api::{Module, ModuleConfig};
    for wire in WIRES {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(plain(wire), "text/event-stream"))
            .expect(4)
            .mount(&server)
            .await;
        let root = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        for inspect in [false, true] {
            let store =
                SessionStore::create(root.path(), root.path(), &CancellationToken::new()).unwrap();
            let thread_id = ThreadId(store.header().id.clone());
            let mut cfg = config(provider(wire, &server.uri()));
            cfg.registry
                .register_context_provider(Arc::new(StaticContext(vec![
                    "Unchanged instructions".into(),
                ])));
            tiechui_module_context::ContextModule
                .register(&mut cfg.registry, &ModuleConfig::default())
                .unwrap();
            let shutdown = CancellationToken::new();
            let mut handle = SessionActor::spawn(store, cfg, shutdown.clone());
            while !matches!(event(&mut handle).await, EventKind::CommandsUpdated { .. }) {}
            for prompt in ["first", "second"] {
                if inspect {
                    handle
                        .submissions
                        .send(Box::new(Submission {
                            id: SubmissionId("inspect".into()),
                            thread_id: thread_id.clone(),
                            epoch: SessionEpoch(0),
                            op: Op::RunCommand {
                                name: "context".into(),
                                arguments: "injections".into(),
                            },
                        }))
                        .await
                        .unwrap();
                    while !matches!(event(&mut handle).await, EventKind::CommandPanel { .. }) {}
                }
                handle
                    .submissions
                    .send(Box::new(Submission {
                        id: SubmissionId(prompt.into()),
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
                while !matches!(event(&mut handle).await, EventKind::TurnCompleted { .. }) {}
            }
            shutdown.cancel();
            handle.task.await.unwrap().unwrap();
        }
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 4);
        assert_eq!(requests[0].body, requests[2].body);
        assert_eq!(requests[1].body, requests[3].body);
    }
}

#[tokio::test]
async fn priced_usage_and_legacy_entries_count_after_resume_on_both_wires() {
    for wire in WIRES {
        let server = MockServer::start().await;
        let body = plain(wire)
            .replace("\"id\":\"fixture_plain\"", "\"id\":\"fixture_plain\",\"model\":\"backup\"")
            .replace("\"cache_creation_input_tokens\":5", "\"cache_creation_input_tokens\":5,\"cache_creation\":{\"ephemeral_1h_input_tokens\":3},\"output_tokens_details\":{\"thinking_tokens\":1}")
            .replace("\"completion_tokens\":2", "\"completion_tokens\":2,\"completion_tokens_details\":{\"reasoning_tokens\":1}");
        responses(
            &server,
            vec![ResponseTemplate::new(200).set_body_raw(body, "text/event-stream")],
        )
        .await;
        let rates =
            serde_json::json!({"input":2.0,"output":10.0,"cache_read":0.2,"cache_write":2.5});
        let mut cfg: ProviderConfig = serde_json::from_value(serde_json::json!({
            "wire": wire, "base_url":server.uri(), "models":[
                {"id":"model","context_window":200000,"max_output":4096,"prices":rates},
                {"id":"backup","context_window":200000,"max_output":4096,"prices":rates}
            ]
        }))
        .unwrap();
        if wire == Wire::AnthropicMessages {
            cfg.models[0].prices.as_mut().unwrap().input = 200.0;
        }
        let adapter: Arc<dyn ModelProvider> = tiechui_providers::testing::provider("fixture", &cfg)
            .unwrap()
            .into();
        let (_root, store, events) = recovered_request(config(adapter.clone()), false).await;
        let expected = Usage {
            partial: false,
            input: 7,
            output: 2,
            cache_read: 11,
            cache_write: 5,
            reasoning: 1,
            cache_write_1h: if wire == Wire::AnthropicMessages {
                3
            } else {
                0
            },
            cost_nano_usd: Some(if wire == Wire::AnthropicMessages {
                53_200
            } else {
                48_700
            }),
        };
        assert!(events.iter().any(|event| matches!(event, EventKind::TokenUsageUpdated {total, ..} if *total == tokens(expected))));
        assert!(store.entries().iter().any(|entry| matches!(&entry.kind, EntryKind::Message {message, usage:Some(usage), ..} if message.role == Role::Assistant && *usage == expected)));
        // Legacy entries have neither model nor request identity nor the new usage fields.
        let legacy: EntryKind = serde_json::from_value(serde_json::json!({"kind":"usage", "usage":{"input":1,"output":2,"cache_read":3,"cache_write":4}})).unwrap();
        let path = store.path().to_owned();
        drop(store);
        let mut store = SessionStore::open(&path, &CancellationToken::new()).unwrap();
        store.append(legacy, &CancellationToken::new()).unwrap();
        drop(store);
        let store = SessionStore::open(&path, &CancellationToken::new()).unwrap();
        let shutdown = CancellationToken::new();
        let mut handle = SessionActor::spawn(store, config(adapter), shutdown.clone());
        let total = loop {
            if let EventKind::SessionUpdated { total, .. } = event(&mut handle).await {
                break total;
            }
        };
        assert_eq!(
            total,
            tokens(Usage {
                input: 8,
                output: 4,
                cache_read: 14,
                cache_write: 9,
                ..expected
            })
        );
        shutdown.cancel();
        handle.task.await.unwrap().unwrap();
    }
}

fn provider(wire: Wire, base: &str) -> Arc<dyn ModelProvider> {
    tiechui_providers::testing::provider(
        "fixture",
        &ProviderConfig {
            wire,
            base_url: Some(base.into()),
            api_key: None,
            api_key_env: None,
            compat: Default::default(),
            models: vec![ModelConfig {
                prices: None,
                cache_retention: Default::default(),
                fallback_models: vec![],
                id: "model".into(),
                context_window: 200_000,
                max_output: 4096,
                reasoning: false,
                thinking: Thinking::Budget,
                thinking_levels: None,
                compat: None,
                images: true,
            }],
        },
    )
    .unwrap()
    .into()
}

fn fixture_model() -> ModelRef {
    ModelRef {
        provider: "fixture".into(),
        model: ModelId("fixture/model".into()),
    }
}

fn plain(wire: Wire) -> &'static str {
    match wire {
        Wire::AnthropicMessages => {
            include_str!("../../tiechui-providers/tests/fixtures/anthropic/plain_text.sse")
        }
        Wire::OpenaiCompletions => {
            include_str!("../../tiechui-providers/tests/fixtures/openai-completions/plain_text.sse")
        }
        Wire::OpenaiResponses => {
            include_str!("../../tiechui-providers/tests/fixtures/openai-responses/plain_text.sse")
        }
        Wire::GoogleGemini => {
            include_str!("../../tiechui-providers/tests/fixtures/gemini/plain_text.sse")
        }
    }
}

async fn encode_with(
    wire: Wire,
    model: ModelId,
    make_provider: impl FnOnce(&str) -> Arc<dyn ModelProvider>,
    messages: Vec<Message>,
) -> serde_json::Value {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(plain(wire), "text/event-stream"))
        .expect(1)
        .mount(&server)
        .await;
    let events: Vec<_> = make_provider(&server.uri())
        .stream(
            ModelRequest {
                disable_cache: false,
                short_cache: false,
                temporary_tail: 0,
                cache_key: None,
                input_tokens: None,
                model,
                messages,
                tools: vec![],
                forbid_tools: false,
                reasoning: None,
                max_output: None,
            },
            CancellationToken::new(),
        )
        .await
        .unwrap()
        .collect()
        .await;
    assert!(events.iter().all(Result::is_ok));
    serde_json::from_slice(&server.received_requests().await.unwrap()[0].body).unwrap()
}

async fn encode(wire: Wire, messages: Vec<Message>) -> serde_json::Value {
    encode_with(
        wire,
        fixture_model().model,
        |uri| provider(wire, uri),
        messages,
    )
    .await
}

fn prepare_store(store: &SessionStore, adapter: &dyn ModelProvider) -> Vec<Message> {
    let target = fixture_model();
    replay::prepare(
        store.build_context_with_origins(&HashSet::new()),
        &target,
        true,
        adapter.error_tool_images(),
        adapter.foreign_tool_call_opaque(&target.model).as_ref(),
        |id| adapter.normalize_tool_call_id(id),
    )
    .into_iter()
    .map(|(message, _)| message)
    .collect()
}

fn load(name: &str) -> (tempfile::TempDir, SessionStore) {
    let fixture = std::fs::read_to_string(
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join(format!("tests/fixtures/replay/{name}.jsonl")),
    )
    .unwrap();
    let (header, entries) = fixture.split_once('\n').unwrap();
    let mut header: serde_json::Value = serde_json::from_str(header).unwrap();
    let temp = tempfile::tempdir().unwrap();
    header["cwd"] = json!(temp.path().canonicalize().unwrap());
    let path = temp.path().join("session.jsonl");
    std::fs::write(&path, format!("{header}\n{entries}")).unwrap();
    let store = SessionStore::open_read_only(&path, &CancellationToken::new()).unwrap();
    (temp, store)
}

fn encoded_messages(body: &serde_json::Value) -> &[serde_json::Value] {
    body["messages"]
        .as_array()
        .or(body["input"].as_array())
        .or(body["contents"].as_array())
        .unwrap()
}

fn assert_encoded_tool_results(
    wire: Wire,
    name: &str,
    body: &serde_json::Value,
    expected: &[(&str, &str)],
) {
    let messages = encoded_messages(body);
    let synthetic_error = matches!(name, "killed-before-result" | "parallel-crash");
    match wire {
        Wire::AnthropicMessages => {
            let results: Vec<_> = messages
                .iter()
                .flat_map(|m| m["content"].as_array().unwrap())
                .filter(|b| b["type"] == "tool_result")
                .map(|b| {
                    (
                        b["tool_use_id"].as_str().unwrap(),
                        b["content"][0]["text"].as_str().unwrap(),
                    )
                })
                .collect();
            assert_eq!(results, expected, "{name}: {body}");
            if synthetic_error {
                let blocks = messages.last().unwrap()["content"].as_array().unwrap();
                assert_eq!(blocks.last().unwrap()["is_error"], true);
            }
        }
        Wire::OpenaiCompletions => {
            let results: Vec<_> = messages
                .iter()
                .filter(|m| m["role"] == "tool")
                .map(|m| {
                    (
                        m["tool_call_id"].as_str().unwrap(),
                        m["content"].as_str().unwrap(),
                    )
                })
                .collect();
            assert_eq!(results, expected, "{name}: {body}");
        }
        Wire::OpenaiResponses => {
            let results: Vec<_> = messages
                .iter()
                .filter(|m| m["type"] == "function_call_output")
                .map(|m| {
                    (
                        m["call_id"].as_str().unwrap(),
                        m["output"].as_str().unwrap(),
                    )
                })
                .collect();
            assert_eq!(results, expected, "{name}: {body}");
        }
        Wire::GoogleGemini => {
            let responses: Vec<_> = messages
                .iter()
                .flat_map(|m| m["parts"].as_array().unwrap())
                .filter_map(|p| p.get("functionResponse"))
                .collect();
            assert!(responses.iter().all(|r| r.get("id").is_none()));
            let results: Vec<_> = responses
                .iter()
                .map(|r| {
                    let text = r["response"]["output"]
                        .as_str()
                        .or_else(|| r["response"]["error"].as_str())
                        .unwrap();
                    (r["name"].as_str().unwrap(), text)
                })
                .collect();
            let expected_gemini: Vec<_> = if name == "systems-and-orphans" {
                vec![("read", "contents a"), ("read", "contents b")]
            } else {
                expected.iter().map(|(_, text)| ("read", *text)).collect()
            };
            assert_eq!(results, expected_gemini, "{name}: {body}");
            if synthetic_error {
                assert!(responses.last().unwrap()["response"].get("error").is_some());
            }
        }
    }
}

#[tokio::test]
async fn interrupted_disk_sessions_encode_on_each_wire() {
    for wire in ENCODERS {
        let adapter = provider(wire, "http://127.0.0.1:1");
        for (name, expected) in [
            ("esc-stream", vec![]),
            ("error-stream", vec![]),
            ("esc-tool", vec![("a", "Operation aborted")]),
            ("killed-before-result", vec![("a", "No result provided")]),
            (
                "parallel-crash",
                vec![
                    ("a", "contents a"),
                    ("b", "No result provided"),
                    ("c", "No result provided"),
                ],
            ),
            (
                "systems-and-orphans",
                vec![("b", "contents b"), ("a", "contents a")],
            ),
        ] {
            let (_temp, store) = load(name);
            let target = fixture_model();
            let messages: Vec<Message> = replay::prepare(
                store.build_context_with_origins(&HashSet::new()),
                &target,
                true,
                adapter.error_tool_images(),
                adapter.foreign_tool_call_opaque(&target.model).as_ref(),
                |id| adapter.normalize_tool_call_id(id),
            )
            .into_iter()
            .map(|(message, _)| message)
            .collect();
            if name == "systems-and-orphans" {
                assert_eq!(
                    messages.iter().map(|m| m.role).collect::<Vec<_>>(),
                    [
                        Role::User,
                        Role::Assistant,
                        Role::Tool,
                        Role::Tool,
                        Role::System,
                        Role::System
                    ]
                );
            }
            let body = encode(wire, messages).await;
            assert_encoded_tool_results(wire, name, &body, &expected);
            assert!(!body.to_string().contains("partial"));
            assert!(!body.to_string().contains("orphan result"));
        }
    }
}

#[tokio::test]
async fn error_images_follow_all_results_on_each_wire() {
    for wire in ENCODERS {
        let adapter = provider(wire, "http://127.0.0.1:1");
        let (_temp, store) = load("error-images");
        let messages = prepare_store(&store, adapter.as_ref());
        let body = encode(wire, messages).await;
        let messages = encoded_messages(&body);
        match wire {
            Wire::AnthropicMessages => {
                assert_eq!(messages.len(), 3);
                let blocks = messages[2]["content"].as_array().unwrap();
                assert_eq!(
                    blocks
                        .iter()
                        .map(|b| b["type"].as_str().unwrap())
                        .collect::<Vec<_>>(),
                    ["tool_result", "tool_result", "text", "image", "image"]
                );
                assert_eq!(
                    blocks[0]["content"][1]["text"],
                    "(image attached after the tool results)"
                );
                assert_eq!(
                    blocks[2]["text"],
                    "Images from the error result of tool call a (read):"
                );
            }
            Wire::OpenaiCompletions => {
                assert_eq!(messages[2]["role"], "tool");
                assert_eq!(messages[3]["role"], "tool");
                assert_eq!(messages[4]["role"], "user");
                assert_eq!(messages[4]["content"][1]["type"], "image_url");
                assert_eq!(messages[4]["content"][2]["type"], "image_url");
            }
            // Function call outputs carry images, so they stay with the error result.
            Wire::OpenaiResponses => {
                assert_eq!(
                    messages[3]["output"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|part| part["type"].as_str().unwrap())
                        .collect::<Vec<_>>(),
                    ["input_text", "input_image", "input_image"]
                );
                assert_eq!(messages[4]["output"], "contents b");
            }
            Wire::GoogleGemini => {
                assert_eq!(messages.len(), 3);
                assert_eq!(messages[2]["role"], "user");
                let parts = messages[2]["parts"].as_array().unwrap();
                assert_eq!(parts.len(), 5);
                assert_eq!(parts[0]["functionResponse"]["name"], "read");
                assert_eq!(
                    parts[0]["functionResponse"]["response"]["error"],
                    "failed screenshot"
                );
                assert_eq!(parts[1]["functionResponse"]["name"], "read");
                assert_eq!(
                    parts[1]["functionResponse"]["response"]["output"],
                    "contents b"
                );
                assert_eq!(
                    parts[2]["text"],
                    "Attached image(s) from function response #1 (read):"
                );
                assert_eq!(parts[3]["inlineData"]["mimeType"], "image/png");
                assert_eq!(parts[4]["inlineData"]["mimeType"], "image/png");
            }
        }
    }
}

fn gemini_preset_provider(model_id: &str, base: &str) -> Arc<dyn ModelProvider> {
    let model = tiechui_providers::model_preset(model_id)
        .unwrap()
        .to_model_config_for_wire(model_id, Wire::GoogleGemini);
    tiechui_providers::testing::provider(
        "google",
        &ProviderConfig {
            wire: Wire::GoogleGemini,
            base_url: Some(base.into()),
            api_key: None,
            api_key_env: None,
            compat: Default::default(),
            models: vec![model],
        },
    )
    .unwrap()
    .into()
}

async fn encode_gemini_preset(model_id: &str, messages: Vec<Message>) -> serde_json::Value {
    encode_with(
        Wire::GoogleGemini,
        ModelId(format!("google/{model_id}")),
        |uri| gemini_preset_provider(model_id, uri),
        messages,
    )
    .await
}

#[tokio::test]
async fn gemini_thought_signatures_survive_same_model_replay_and_strip_across_models() {
    let origin = ModelRef {
        provider: "google".into(),
        model: ModelId("google/gemini-2.5-pro".into()),
    };
    let g25 = gemini_preset_provider("gemini-2.5-pro", "http://127.0.0.1:1");
    let assistant_blocks = vec![
        Content::Thinking {
            text: "plan".into(),
            redacted: false,
            opaque: Some(OpaqueData("c2lnLXRoaW5r".into())),
        },
        Content::Text {
            text: "checking".into(),
            opaque: Some(OpaqueData("c2lnLXRleHQ=".into())),
        },
        Content::ToolCall(ToolCall {
            id: "call_gemini_1".into(),
            name: "read".into(),
            arguments: json!({"path": "a.txt"}),
            opaque: Some(OpaqueData("c2lnLWNhbGw=".into())),
        }),
    ];
    let history = vec![
        (
            Message {
                role: Role::User,
                content: vec![text_content("inspect".into())],
                opaque: None,
            },
            None,
            None,
        ),
        (
            Message {
                role: Role::Assistant,
                content: assistant_blocks.clone(),
                opaque: None,
            },
            Some(origin.clone()),
            Some(StopReason::ToolUse),
        ),
        (
            Message {
                role: Role::Tool,
                content: vec![Content::ToolResult(ToolResult {
                    call_id: "call_gemini_1".into(),
                    content: vec![text_content("done".into())],
                    is_error: false,
                })],
                opaque: None,
            },
            None,
            None,
        ),
    ];

    let same_messages: Vec<Message> = replay::prepare(
        history.clone(),
        &origin,
        true,
        g25.error_tool_images(),
        g25.foreign_tool_call_opaque(&origin.model).as_ref(),
        |id| g25.normalize_tool_call_id(id),
    )
    .into_iter()
    .map(|(message, _)| message)
    .collect();
    assert_eq!(same_messages[1].content, assistant_blocks);
    let same_body = encode_gemini_preset("gemini-2.5-pro", same_messages).await;
    let same_parts = same_body["contents"][1]["parts"].as_array().unwrap();
    assert_eq!(same_parts.len(), 3);
    assert_eq!(same_parts[0]["thought"], true);
    assert_eq!(same_parts[0]["thoughtSignature"], "c2lnLXRoaW5r");
    assert_eq!(same_parts[1]["thoughtSignature"], "c2lnLXRleHQ=");
    assert_eq!(same_parts[2]["thoughtSignature"], "c2lnLWNhbGw=");

    let g25_flash = gemini_preset_provider("gemini-2.5-flash", "http://127.0.0.1:1");
    let flash_ref = ModelRef {
        provider: "google".into(),
        model: ModelId("google/gemini-2.5-flash".into()),
    };
    let cross_messages: Vec<Message> = replay::prepare(
        history,
        &flash_ref,
        true,
        g25_flash.error_tool_images(),
        g25_flash
            .foreign_tool_call_opaque(&flash_ref.model)
            .as_ref(),
        |id| g25_flash.normalize_tool_call_id(id),
    )
    .into_iter()
    .map(|(message, _)| message)
    .collect();
    assert_eq!(
        cross_messages[1].content,
        vec![
            Content::Text {
                text: "checking".into(),
                opaque: None,
            },
            Content::ToolCall(ToolCall {
                id: "call_gemini_1".into(),
                name: "read".into(),
                arguments: json!({"path": "a.txt"}),
                opaque: None,
            }),
        ]
    );
    let cross_body = encode_gemini_preset("gemini-2.5-flash", cross_messages).await;
    let cross_parts = cross_body["contents"][1]["parts"].as_array().unwrap();
    assert_eq!(cross_parts.len(), 2);
    assert!(!cross_body.to_string().contains("thoughtSignature"));
    assert!(!cross_body.to_string().contains("c2ln"));
}

#[tokio::test]
async fn mid_tool_turn_switch_to_gemini_3_and_4_migrates_only_first_current_turn_call() {
    let foreign = ModelRef {
        provider: "anthropic".into(),
        model: ModelId("anthropic/claude-sonnet-4-6".into()),
    };
    let history = vec![
        (
            Message {
                role: Role::User,
                content: vec![text_content("earlier turn".into())],
                opaque: None,
            },
            None,
            None,
        ),
        (
            Message {
                role: Role::Assistant,
                content: vec![Content::ToolCall(ToolCall {
                    id: "old_1".into(),
                    name: "read".into(),
                    arguments: json!({"path": "old.txt"}),
                    opaque: Some(OpaqueData("Zm9yZWlnbi1vbGQ=".into())),
                })],
                opaque: None,
            },
            Some(foreign.clone()),
            Some(StopReason::ToolUse),
        ),
        (
            Message {
                role: Role::Tool,
                content: vec![Content::ToolResult(ToolResult {
                    call_id: "old_1".into(),
                    content: vec![text_content("old data".into())],
                    is_error: false,
                })],
                opaque: None,
            },
            None,
            None,
        ),
        (
            Message {
                role: Role::Assistant,
                content: vec![text_content("completed earlier turn".into())],
                opaque: None,
            },
            Some(foreign.clone()),
            Some(StopReason::EndTurn),
        ),
        (
            Message {
                role: Role::User,
                content: vec![text_content("current turn".into())],
                opaque: None,
            },
            None,
            None,
        ),
        (
            Message {
                role: Role::Assistant,
                content: vec![
                    Content::Thinking {
                        text: "foreign thoughts".into(),
                        redacted: false,
                        opaque: Some(OpaqueData("Zm9yZWlnbi10aGluaw==".into())),
                    },
                    Content::Text {
                        text: "calling tools".into(),
                        opaque: Some(OpaqueData("Zm9yZWlnbi10ZXh0".into())),
                    },
                    Content::ToolCall(ToolCall {
                        id: "cur_1".into(),
                        name: "read".into(),
                        arguments: json!({"path": "a.txt"}),
                        opaque: Some(OpaqueData("Zm9yZWlnbi1jMQ==".into())),
                    }),
                    Content::ToolCall(ToolCall {
                        id: "cur_2".into(),
                        name: "read".into(),
                        arguments: json!({"path": "b.txt"}),
                        opaque: Some(OpaqueData("Zm9yZWlnbi1jMg==".into())),
                    }),
                ],
                opaque: None,
            },
            Some(foreign),
            Some(StopReason::ToolUse),
        ),
        (
            Message {
                role: Role::Tool,
                content: vec![
                    Content::ToolResult(ToolResult {
                        call_id: "cur_1".into(),
                        content: vec![text_content("a data".into())],
                        is_error: false,
                    }),
                    Content::ToolResult(ToolResult {
                        call_id: "cur_2".into(),
                        content: vec![text_content("b data".into())],
                        is_error: false,
                    }),
                ],
                opaque: None,
            },
            None,
            None,
        ),
    ];

    for target_id in ["gemini-3-pro", "gemini-4-argon"] {
        let adapter = gemini_preset_provider(target_id, "http://127.0.0.1:1");
        let target_ref = ModelRef {
            provider: "google".into(),
            model: ModelId(format!("google/{target_id}")),
        };
        let prepared: Vec<Message> = replay::prepare(
            history.clone(),
            &target_ref,
            true,
            adapter.error_tool_images(),
            adapter.foreign_tool_call_opaque(&target_ref.model).as_ref(),
            |id| adapter.normalize_tool_call_id(id),
        )
        .into_iter()
        .map(|(message, _)| message)
        .collect();
        let body = encode_gemini_preset(target_id, prepared).await;
        let contents = body["contents"].as_array().unwrap();
        assert!(contents[1]["parts"][0].get("thoughtSignature").is_none());
        let current_parts = contents[5]["parts"].as_array().unwrap();
        assert_eq!(current_parts.len(), 3);
        assert_eq!(current_parts[0], json!({"text": "calling tools"}));
        assert_eq!(
            current_parts[1]["thoughtSignature"],
            "skip_thought_signature_validator"
        );
        assert!(current_parts[2].get("thoughtSignature").is_none());
        assert!(!body.to_string().contains("Zm9yZWlnbi"));
        assert!(!body.to_string().contains("foreign thoughts"));
    }
}

fn config(adapter: Arc<dyn ModelProvider>) -> SessionConfig {
    SessionConfig {
        compaction: Default::default(),
        session: Default::default(),
        model: fixture_model(),
        thinking: None,
        providers: BTreeMap::from([("fixture".into(), adapter)]),
        registry: Registry::default(),
        retry: Arc::new(BoundedRetry {
            max_retries: 0,
            ..Default::default()
        }),
        interactions: None,
        epoch: SessionEpoch(0),
        short_cache: false,
    }
}

async fn event(handle: &mut SessionHandle) -> EventKind {
    tokio::time::timeout(Duration::from_secs(5), handle.events.recv())
        .await
        .unwrap()
        .unwrap()
        .event
}

#[tokio::test]
async fn failed_request_resumes_manually_without_a_user_message_on_both_wires() {
    for wire in WIRES {
        let server = MockServer::start().await;
        responses(
            &server,
            vec![
                ResponseTemplate::new(400)
                    .set_body_json(json!({"error":{"message":"invalid request"}})),
                ResponseTemplate::new(200).set_body_raw(plain(wire), "text/event-stream"),
            ],
        )
        .await;
        let adapter = provider(wire, &server.uri());
        let (_root, store, events) = recovered_request(config(adapter.clone()), false).await;
        assert!(
            matches!(events.last(), Some(EventKind::TurnCompleted { turn }) if turn.status == TurnStatus::Failed)
        );
        let path = store.path().to_owned();
        drop(store);
        let cancel = CancellationToken::new();
        let mut store = SessionStore::open(&path, &cancel).unwrap();
        store
            .append(
                EntryKind::Custom {
                    kind: "ui.elapsed".into(),
                    data: json!(10),
                },
                &cancel,
            )
            .unwrap();
        let thread_id = ThreadId(store.header().id.clone());
        let mut handle = SessionActor::spawn(store, config(adapter), cancel.clone());
        loop {
            if let EventKind::RetryAvailable { available } = event(&mut handle).await {
                assert!(available);
                break;
            }
        }
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
        handle
            .submissions
            .send(Box::new(Submission {
                id: SubmissionId("retry".into()),
                thread_id,
                epoch: SessionEpoch(0),
                op: Op::Retry,
            }))
            .await
            .unwrap();
        loop {
            if let EventKind::TurnCompleted { turn } = event(&mut handle).await {
                assert_eq!(turn.status, TurnStatus::Completed);
                break;
            }
        }
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(
            requests[0].body_json::<serde_json::Value>().unwrap()["messages"],
            requests[1].body_json::<serde_json::Value>().unwrap()["messages"]
        );
        cancel.cancel();
        handle.task.await.unwrap().unwrap();
    }
}

#[tokio::test]
async fn context_clamping_uses_successful_usage_and_only_estimates_trailing_messages() {
    fn message_entry(
        role: Role,
        text: String,
        reason: Option<StopReason>,
        usage: Option<Usage>,
    ) -> EntryKind {
        EntryKind::Message {
            reasoning: None,
            message: Message {
                role,
                content: vec![text_content(text)],
                opaque: None,
            },
            model: (role == Role::Assistant).then(fixture_model),
            stop_reason: reason,
            usage,
            details: None,
        }
    }
    let usage = Usage {
        input: 5000,
        output: 100,
        cache_read: 200,
        cache_write: 300,
        ..Default::default()
    };
    for wire in WIRES {
        for (cjk, success, legacy, failed, empty_failure, expected) in [
            (false, true, false, None, false, 302),
            (true, true, false, None, false, 302),
            (true, true, true, None, false, 302),
            (true, false, false, None, false, 3044),
            (true, true, false, Some(StopReason::Error), false, 302),
            (true, true, false, Some(StopReason::Cancelled), false, 302),
            (true, false, false, Some(StopReason::Error), false, 3044),
            (true, false, false, Some(StopReason::Cancelled), false, 3044),
            (true, false, false, Some(StopReason::Error), true, 3043),
            (true, true, false, Some(StopReason::Error), true, 301),
        ] {
            let server = MockServer::start().await;
            responses(
                &server,
                vec![ResponseTemplate::new(200).set_body_raw(plain(wire), "text/event-stream")],
            )
            .await;
            let root = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
            let cancel = CancellationToken::new();
            let mut store =
                SessionStore::create(&root.path().join("home"), root.path(), &cancel).unwrap();
            store
                .append(
                    message_entry(
                        Role::User,
                        if cjk {
                            "汉".repeat(10000)
                        } else {
                            "short".into()
                        },
                        None,
                        None,
                    ),
                    &cancel,
                )
                .unwrap();
            if success {
                store
                    .append(
                        EntryKind::Usage {
                            usage,
                            request_id: None,
                            model: Some(fixture_model()),
                            prefix: None,
                            tail_tokens: None,
                        },
                        &cancel,
                    )
                    .unwrap();
                store
                    .append(
                        message_entry(
                            Role::Assistant,
                            "ok".into(),
                            Some(StopReason::EndTurn),
                            (!legacy).then_some(usage),
                        ),
                        &cancel,
                    )
                    .unwrap();
            }
            if let Some(reason) = failed {
                let failed_usage = Usage {
                    input: 9500,
                    ..Usage::default()
                };
                store
                    .append(
                        EntryKind::Usage {
                            usage: failed_usage,
                            request_id: None,
                            model: Some(fixture_model()),
                            prefix: None,
                            tail_tokens: None,
                        },
                        &cancel,
                    )
                    .unwrap();
                store
                    .append(
                        message_entry(
                            Role::Assistant,
                            if empty_failure { "ok" } else { "failed" }.into(),
                            Some(if empty_failure {
                                StopReason::EndTurn
                            } else {
                                reason
                            }),
                            Some(if empty_failure {
                                Usage::default()
                            } else {
                                failed_usage
                            }),
                        ),
                        &cancel,
                    )
                    .unwrap();
            }
            let path = store.path().to_owned();
            drop(store);
            let store = SessionStore::open(&path, &cancel).unwrap();
            let thread_id = ThreadId(store.header().id.clone());
            let provider_config = serde_json::from_value(json!({
                "wire": wire, "base_url": server.uri(),
                "models": [{"id":"model", "context_window":10000, "max_output":4096}]
            }))
            .unwrap();
            let provider = tiechui_providers::testing::provider("fixture", &provider_config)
                .unwrap()
                .into();
            let mut handle = SessionActor::spawn(store, config(provider), cancel.clone());
            handle
                .submissions
                .send(Box::new(Submission {
                    id: SubmissionId("trailing".into()),
                    thread_id,
                    epoch: SessionEpoch(0),
                    op: Op::UserInput {
                        content: vec![InputContent::Text {
                            text: "1234567".into(),
                        }],
                        delivery: InputDelivery::Steer,
                        client_id: None,
                    },
                }))
                .await
                .unwrap();
            loop {
                if let EventKind::TurnCompleted { turn } = event(&mut handle).await {
                    assert_eq!(turn.status, TurnStatus::Completed);
                    break;
                }
            }
            cancel.cancel();
            handle.task.await.unwrap().unwrap();
            let requests = server.received_requests().await.unwrap();
            assert_eq!(requests.len(), 1);
            let body: serde_json::Value = serde_json::from_slice(&requests[0].body).unwrap();
            let field = if wire == Wire::AnthropicMessages {
                "max_tokens"
            } else {
                "max_completion_tokens"
            };
            assert_eq!(
                body[field], expected,
                "{wire:?}, cjk={cjk}, success={success}, legacy={legacy}, failed={failed:?}"
            );
            assert!(body.get("input_tokens").is_none());
            let saved = SessionStore::open_read_only(&path, &CancellationToken::new()).unwrap();
            let last_message = saved
                .entries()
                .iter()
                .rev()
                .find(|entry| matches!(entry.kind, EntryKind::Message { .. }))
                .unwrap();
            assert!(matches!(
                &last_message.kind,
                EntryKind::Message {
                    usage: Some(Usage {
                        input: 7,
                        output: 2,
                        cache_read: 11,
                        cache_write: 5,
                        ..
                    }),
                    ..
                }
            ));
        }
    }
}

async fn recovered_request(
    mut config: SessionConfig,
    interrupt: bool,
) -> (tempfile::TempDir, SessionStore, Vec<EventKind>) {
    let root = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let cancel = CancellationToken::new();
    let store = SessionStore::create(&root.path().join("home"), root.path(), &cancel).unwrap();
    let path = store.path().to_owned();
    let thread_id = ThreadId(store.header().id.clone());
    config.retry = Arc::new(BoundedRetry {
        max_retries: 2,
        initial_delay: Duration::from_millis(if interrupt { 30000 } else { 1 }),
        max_delay: Duration::from_secs(60),
    });
    let mut handle = SessionActor::spawn(store, config, cancel.clone());
    handle
        .submissions
        .send(Box::new(Submission {
            id: SubmissionId("input".into()),
            thread_id: thread_id.clone(),
            epoch: SessionEpoch(0),
            op: Op::UserInput {
                content: vec![InputContent::Text {
                    text: "hello".into(),
                }],
                delivery: InputDelivery::Steer,
                client_id: None,
            },
        }))
        .await
        .unwrap();
    let mut events = Vec::new();
    loop {
        let next = event(&mut handle).await;
        if interrupt
            && let EventKind::RequestRetry {
                turn_id,
                delay_ms: Some(_),
                ..
            } = &next
        {
            handle
                .submissions
                .send(Box::new(Submission {
                    id: SubmissionId("esc".into()),
                    thread_id: thread_id.clone(),
                    epoch: SessionEpoch(0),
                    op: Op::Interrupt {
                        turn_id: turn_id.clone(),
                    },
                }))
                .await
                .unwrap();
        }
        let done = matches!(next, EventKind::TurnCompleted { .. });
        events.push(next);
        if done {
            break;
        }
    }
    cancel.cancel();
    handle.task.await.unwrap().unwrap();
    // Reopen the actual transcript, rather than inspecting actor memory.
    let store = SessionStore::open_read_only(&path, &CancellationToken::new()).unwrap();
    (root, store, events)
}

async fn responses(server: &MockServer, replies: Vec<ResponseTemplate>) {
    let replies = Mutex::new(VecDeque::from(replies));
    Mock::given(method("POST"))
        .respond_with(move |_: &wiremock::Request| {
            replies
                .lock()
                .unwrap()
                .pop_front()
                .expect("unexpected retry")
        })
        .mount(server)
        .await;
}

#[tokio::test]
async fn both_wires_retry_http_classes_limits_and_interrupt_wait() {
    for wire in WIRES {
        for status in [408, 409, 429, 500, 502, 503, 504, 529] {
            let server = MockServer::start().await;
            let error = ResponseTemplate::new(status)
                .set_body_json(json!({"error":{"message":"temporary failure"}}))
                .insert_header("retry-after-ms", "2");
            responses(&server, vec![error.clone(), error.clone(), error]).await;
            let (_root, store, events) =
                recovered_request(config(provider(wire, &server.uri())), false).await;
            assert_eq!(server.received_requests().await.unwrap().len(), 3);
            let attempts: Vec<_> = events
                .iter()
                .filter_map(|event| match event {
                    EventKind::RequestRetry {
                        attempt,
                        max_retries,
                        delay_ms: Some(ms),
                        ..
                    } => Some((*attempt, *max_retries, *ms)),
                    _ => None,
                })
                .collect();
            assert_eq!(attempts, [(1, Some(2), 2), (2, Some(2), 2)]);
            assert!(
                matches!(events.last(), Some(EventKind::TurnCompleted { turn }) if turn.status == TurnStatus::Failed)
            );
            assert_eq!(store.build_context_with_origins(&HashSet::new()).len(), 1);
        }
        for (status, code, retry_after) in [
            (401, "authentication_error", "0"),
            (400, "context_length_exceeded", "0"),
            (429, "insufficient_quota", "0"),
            (429, "rate_limit_error", "121000"),
            (429, "org_limit_exceeded", "1000"),
            (429, "content_policy_violation", "1000"),
        ] {
            let server = MockServer::start().await;
            responses(
                &server,
                vec![
                    ResponseTemplate::new(status)
                        .set_body_json(json!({"error":{"type":code,"message":code}}))
                        .insert_header("retry-after-ms", retry_after),
                ],
            )
            .await;
            let (_, _, events) =
                recovered_request(config(provider(wire, &server.uri())), false).await;
            assert!(
                !events
                    .iter()
                    .any(|event| matches!(event, EventKind::RequestRetry { .. }))
            );
            assert_eq!(server.received_requests().await.unwrap().len(), 1);
        }
        let server = MockServer::start().await;
        responses(&server, vec![ResponseTemplate::new(503)]).await;
        let start = Instant::now();
        let (_root, store, events) =
            recovered_request(config(provider(wire, &server.uri())), true).await;
        assert!(start.elapsed() < Duration::from_secs(2));
        assert!(
            matches!(events.last(), Some(EventKind::TurnCompleted { turn }) if turn.status == TurnStatus::Interrupted)
        );
        assert_eq!(store.build_context().len(), 1);
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }
}

#[tokio::test]
async fn both_wires_recover_structured_gateway_errors_with_identical_context() {
    for wire in WIRES {
        let server = MockServer::start().await;
        responses(
            &server,
            vec![
                ResponseTemplate::new(400).set_body_json(json!({"error":{
                    "type":"upstream_error", "code":"upstream_400", "param":"",
                    "message":"400 · Request contains an invalid argument."
                }})),
                ResponseTemplate::new(200).set_body_raw(plain(wire), "text/event-stream"),
            ],
        )
        .await;
        let (_root, _store, events) =
            recovered_request(config(provider(wire, &server.uri())), false).await;
        assert!(events.iter().any(|event| matches!(
            event,
            EventKind::RequestRetry {
                attempt: 1,
                delay_ms: Some(2000),
                ..
            }
        )));
        assert!(
            matches!(events.last(), Some(EventKind::TurnCompleted { turn }) if turn.status == TurnStatus::Completed)
        );
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(
            requests[0].body_json::<serde_json::Value>().unwrap()["messages"],
            requests[1].body_json::<serde_json::Value>().unwrap()["messages"]
        );
    }
}

struct CountTool {
    spec: ToolSpec,
    runs: AtomicUsize,
}

#[async_trait]
impl Tool for CountTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }
    fn concurrency(&self, _: &serde_json::Value) -> Concurrency {
        Concurrency::Shared
    }
    async fn run(&self, _: ToolCall, _: ToolContext) -> Result<ToolOutput, ToolError> {
        self.runs.fetch_add(1, Ordering::SeqCst);
        Ok(ToolOutput::text("completed once"))
    }
}

fn recovery_streams(wire: Wire) -> (&'static str, String) {
    match wire {
        Wire::AnthropicMessages => (
            "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{}}\n\nevent: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"once\",\"name\":\"count\",\"input\":{}}}\n\nevent: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\nevent: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
            plain(wire)
                .split("event: message_delta")
                .next()
                .unwrap()
                .to_owned(),
        ),
        Wire::OpenaiCompletions => (
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"once\",\"function\":{\"name\":\"count\",\"arguments\":\"{}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\ndata: [DONE]\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"partial\"}}]}\n\n".into(),
        ),
        Wire::OpenaiResponses => (
            "data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"type\":\"function_call\",\"call_id\":\"once\",\"name\":\"count\",\"arguments\":\"{}\"}}\n\ndata: {\"type\":\"response.completed\",\"response\":{}}\n\n",
            "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"type\":\"message\"}}\n\ndata: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"delta\":\"partial\"}\n\n".into(),
        ),
        Wire::GoogleGemini => (
            "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"functionCall\":{\"name\":\"count\",\"args\":{}}}]},\"finishReason\":\"STOP\"}]}\n\n",
            "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"partial\"}]}}]}\n\n".into(),
        ),
    }
}

#[tokio::test]
async fn each_wire_recovers_stream_after_completed_tool_batch() {
    for wire in ENCODERS {
        let server = MockServer::start().await;
        let (tool_response, failed) = recovery_streams(wire);
        responses(
            &server,
            vec![tool_response.to_owned(), failed, plain(wire).into()]
                .into_iter()
                .map(|body| ResponseTemplate::new(200).set_body_raw(body, "text/event-stream"))
                .collect(),
        )
        .await;
        let tool = Arc::new(CountTool {
            spec: ToolSpec {
                name: "count".into(),
                description: "Count executions".into(),
                input_schema: json!({"type":"object"}),
            },
            runs: AtomicUsize::new(0),
        });
        let mut config = config(provider(wire, &server.uri()));
        config.registry.register_tool(tool.clone()).unwrap();
        let (_root, store, events) = recovered_request(config, false).await;
        assert!(
            matches!(events.last(), Some(EventKind::TurnCompleted { turn }) if turn.status == TurnStatus::Completed)
        );
        assert_eq!(tool.runs.load(Ordering::SeqCst), 1);
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 3);
        assert_eq!(requests[1].body, requests[2].body);
        assert!(String::from_utf8_lossy(&requests[2].body).contains("completed once"));
        assert!(store.entries().iter().any(|entry| matches!(&entry.kind, EntryKind::Custom { kind, .. } if kind == "request_omission")));
    }
}

#[tokio::test]
async fn fallback_model_attributes_assistant_and_all_usage_after_resume() {
    let server = MockServer::start().await;
    let body = plain(Wire::AnthropicMessages).replace(
        "\"id\":\"fixture_plain\"",
        "\"id\":\"fixture_plain\",\"model\":\"backup\"",
    );
    responses(
        &server,
        vec![ResponseTemplate::new(200).set_body_raw(body, "text/event-stream")],
    )
    .await;
    let (_root, store, events) = recovered_request(
        config(provider(Wire::AnthropicMessages, &server.uri())),
        false,
    )
    .await;
    assert!(
        matches!(events.last(), Some(EventKind::TurnCompleted { turn }) if turn.status == TurnStatus::Completed)
    );
    let mut usage_count = 0;
    for entry in store.entries() {
        match &entry.kind {
            EntryKind::Usage { model, .. } => {
                usage_count += 1;
                assert_eq!(model.as_ref().unwrap().model.0, "fixture/backup");
            }
            EntryKind::Message { message, model, .. } if message.role == Role::Assistant => {
                assert_eq!(model.as_ref().unwrap().model.0, "fixture/backup");
            }
            _ => {}
        }
    }
    assert_eq!(usage_count, 2);
}

#[tokio::test]
async fn both_wires_keep_partial_usage_on_cut_and_cancel_without_counting_finish_twice() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    for (wire, zero_start) in [
        (Wire::AnthropicMessages, false),
        (Wire::OpenaiCompletions, false),
        (Wire::AnthropicMessages, true),
    ] {
        for outcome in [
            TurnStatus::Completed,
            TurnStatus::Failed,
            TurnStatus::Interrupted,
        ] {
            let root = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
            let cancel = CancellationToken::new();
            let store =
                SessionStore::create(&root.path().join("home"), root.path(), &cancel).unwrap();
            let path = store.path().to_owned();
            let thread_id = ThreadId(store.header().id.clone());
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let fixture = if zero_start {
                include_str!(
                    "../../tiechui-providers/tests/fixtures/anthropic/zero_initial_usage.sse"
                )
            } else {
                plain(wire)
            };
            let body = match outcome {
                TurnStatus::Completed => fixture,
                _ => match wire {
                    Wire::AnthropicMessages => fixture.split("event: message_stop").next().unwrap(),
                    Wire::OpenaiCompletions => fixture.split("data: [DONE]").next().unwrap(),
                    Wire::OpenaiResponses | Wire::GoogleGemini => {
                        unreachable!("Responses and Gemini fixtures emit usage only at completion")
                    }
                },
            }
            .to_owned();
            let (release, wait) = oneshot::channel();
            let server = tokio::spawn(async move {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                while !request.windows(4).any(|b| b == b"\r\n\r\n") {
                    let mut bytes = [0; 4096];
                    let count = socket.read(&mut bytes).await.unwrap();
                    assert!(count > 0);
                    request.extend_from_slice(&bytes[..count]);
                }
                // A premature socket close is a transport failure, including on Completions
                // where a clean SSE EOF following finish_reason would complete the request.
                let length = body.len()
                    + if outcome == TurnStatus::Completed {
                        0
                    } else {
                        100
                    };
                socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n{body}").as_bytes()).await.unwrap();
                let _ = wait.await;
            });
            let adapter = provider(wire, &base);
            let mut handle = SessionActor::spawn(store, config(adapter.clone()), cancel.clone());
            handle
                .submissions
                .send(Box::new(Submission {
                    id: SubmissionId("input".into()),
                    thread_id: thread_id.clone(),
                    epoch: SessionEpoch(0),
                    op: Op::UserInput {
                        content: vec![InputContent::Text {
                            text: "hello".into(),
                        }],
                        delivery: InputDelivery::Steer,
                        client_id: None,
                    },
                }))
                .await
                .unwrap();
            let expected = tokens(Usage {
                input: 7,
                output: 2,
                cache_read: 11,
                cache_write: 5,
                ..Default::default()
            });
            let active_turn = loop {
                if let EventKind::TurnStarted { turn } = event(&mut handle).await {
                    break turn.id;
                }
            };
            // Accounting is durable before request completion, even though clients have
            // not yet received a usage event.
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let store =
                        SessionStore::open_read_only(&path, &CancellationToken::new()).unwrap();
                    if store.entries().iter().any(|entry| {
                        matches!(entry.kind,
                        EntryKind::Usage { usage, .. } if tokens(usage) == expected)
                    }) {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            if outcome != TurnStatus::Completed {
                while let Ok(event) = handle.events.try_recv() {
                    assert!(!matches!(
                        event.event,
                        EventKind::TokenUsageUpdated { .. } | EventKind::TurnCompleted { .. }
                    ));
                }
            }
            if outcome == TurnStatus::Interrupted {
                handle
                    .submissions
                    .send(Box::new(Submission {
                        id: SubmissionId("esc".into()),
                        thread_id,
                        epoch: SessionEpoch(0),
                        op: Op::Interrupt {
                            turn_id: active_turn,
                        },
                    }))
                    .await
                    .unwrap();
            }
            let mut release = Some(release);
            if outcome == TurnStatus::Failed {
                release.take().unwrap().send(()).unwrap();
            }
            let mut usage_events = 0;
            loop {
                match event(&mut handle).await {
                    EventKind::TokenUsageUpdated { last, total, .. } => {
                        usage_events += 1;
                        assert_eq!(last, expected);
                        assert_eq!(total, expected);
                    }
                    EventKind::TurnCompleted { turn } => {
                        assert_eq!(turn.status, outcome);
                        break;
                    }
                    _ => {}
                }
            }
            assert_eq!(usage_events, 1);
            if let Some(release) = release {
                release.send(()).unwrap();
            }
            server.await.unwrap();
            cancel.cancel();
            handle.task.await.unwrap().unwrap();
            let store = SessionStore::open(&path, &CancellationToken::new()).unwrap();
            let snapshots: Vec<_> = store
                .entries()
                .iter()
                .filter_map(|entry| match &entry.kind {
                    EntryKind::Usage {
                        usage, request_id, ..
                    } => Some((usage, request_id)),
                    _ => None,
                })
                .collect();
            assert_eq!(
                snapshots.len(),
                if matches!(wire, Wire::AnthropicMessages) && !zero_start {
                    2
                } else {
                    1
                }
            );
            assert!(
                snapshots
                    .iter()
                    .all(|(usage, _)| **usage != Usage::default())
            );
            assert!(snapshots[0].1.is_none());
            if snapshots.len() == 2 {
                assert!(snapshots[1].1.is_some());
            }
            let stop = CancellationToken::new();
            let mut resumed = SessionActor::spawn(store, config(adapter), stop.clone());
            loop {
                if let EventKind::SessionUpdated { context, total, .. } = event(&mut resumed).await
                {
                    assert_eq!(context, Some(expected));
                    assert_eq!(total, expected);
                    break;
                }
            }
            stop.cancel();
            resumed.task.await.unwrap().unwrap();
        }
    }
}

#[tokio::test]
async fn edit_and_write_details_survive_resume_but_never_enter_requests() {
    use tiechui_module_api::Module;
    let tool = |id: &str, name: &str, arguments| {
        reply(vec![Content::ToolCall(ToolCall {
            id: id.into(),
            name: name.into(),
            arguments,
            opaque: None,
        })])
    };
    let mut h = Harness::with_contributions(
        vec![
            tool(
                "write",
                "write",
                json!({"path":"sample.txt","content":"before\n"}),
            ),
            tool(
                "edit",
                "edit",
                json!({"path":"sample.txt","edits":[{"oldText":"before","newText":"after"}]}),
            ),
            answer("done"),
            answer("resumed"),
        ],
        Arc::new(BoundedRetry::default()),
        json!({"type":"object"}),
        |registry| {
            tiechui_module_editing::EditingModule
                .register(registry, &Default::default())
                .unwrap();
        },
    )
    .await;
    h.input("edit", InputDelivery::Steer).await;
    h.end(TurnStatus::Completed).await;
    let details: HashMap<_, _> = h
        .seen
        .iter()
        .filter_map(|event| match &event.event {
            EventKind::ItemCompleted {
                item:
                    Item::Known(KnownItem::ToolResult {
                        call_id, output, ..
                    }),
                ..
            } => Some((call_id.clone(), output["details"].clone())),
            _ => None,
        })
        .collect();
    assert_eq!(details.len(), 2);
    assert!(
        details[&ItemId("edit".into())]["diff"]
            .as_str()
            .unwrap()
            .contains("after")
    );
    h.send(Op::Reload).await;
    let initial = h
        .until(|event| matches!(event, EventKind::ThreadStarted { .. }))
        .await;
    h.epoch = initial.epoch;
    let EventKind::ThreadStarted { thread, .. } = initial.event else {
        unreachable!()
    };
    for item in thread.turns.iter().flat_map(|turn| &turn.items) {
        if let Item::Known(KnownItem::ToolResult {
            call_id, output, ..
        }) = item
        {
            assert_eq!(output["details"], details[call_id]);
        }
    }
    let store = h.snapshot().await;
    for entry in store.entries() {
        if let EntryKind::Message {
            message,
            details: stored_details,
            ..
        } = &entry.kind
            && let [Content::ToolResult(result)] = message.content.as_slice()
        {
            assert_eq!(
                serde_json::to_value(entry).unwrap()["details"],
                details[&ItemId(result.call_id.clone())]
            );
            assert_eq!(
                stored_details.as_ref(),
                details
                    .get(&ItemId(result.call_id.clone()))
                    .filter(|value| !value.is_null())
            );
        }
    }
    for wire in WIRES {
        let adapter = provider(wire, "http://127.0.0.1:1");
        let messages = prepare_store(&store, adapter.as_ref());
        let body = encode(wire, messages).await;
        assert!(!body.to_string().contains("\"details\""));
        assert!(!body.to_string().contains("\"diff\""));
    }
    // Old messages with no presentation metadata still produce a usable transcript.
    let (_temp, legacy) = load("esc-tool");
    assert!(legacy.entries().iter().all(|entry| !matches!(
        &entry.kind,
        EntryKind::Message {
            details: Some(_),
            ..
        }
    )));
    h.stop().await;
}

#[tokio::test]
async fn revised_usage_replaces_earlier_snapshot_in_live_and_restored_totals() {
    let first = Usage {
        input: 12,
        output: 0,
        cache_read: 18,
        cache_write: 7,
        cache_write_1h: 5,
        reasoning: 3,
        ..Default::default()
    };
    let final_usage = Usage {
        input: 12,
        output: 9,
        cache_read: 19,
        cache_write: 0,
        cache_write_1h: 0,
        reasoning: 4,
        ..Default::default()
    };
    let mut h = Harness::new(vec![usage_done_script([
        Usage::default(),
        first,
        Usage::default(),
        first,
        final_usage,
    ])])
    .await;
    h.input("task", InputDelivery::Steer).await;
    h.end(TurnStatus::Completed).await;
    let totals: Vec<_> = h
        .seen
        .iter()
        .filter_map(|event| match event.event {
            EventKind::TokenUsageUpdated { total, .. } => Some(total),
            _ => None,
        })
        .collect();
    assert_eq!(totals, [tokens(final_usage)]);
    let store = h.snapshot().await;
    let snapshots: Vec<_> = store
        .entries()
        .iter()
        .filter_map(|entry| match entry.kind {
            EntryKind::Usage { usage, .. } => Some(usage),
            _ => None,
        })
        .collect();
    assert_eq!(snapshots, [first, final_usage]);
    h.send(Op::Reload).await;
    let state = h
        .until(|event| matches!(event, EventKind::SessionUpdated { .. }))
        .await;
    let EventKind::SessionUpdated { total, context, .. } = state.event else {
        unreachable!()
    };
    assert_eq!(total, tokens(final_usage));
    assert_eq!(context, Some(tokens(final_usage)));
    h.stop().await;
}

fn usage_done_script(usages: impl IntoIterator<Item = Usage>) -> Script {
    let mut events: Vec<StreamEvent> = usages
        .into_iter()
        .map(|usage| StreamEvent::Usage { usage })
        .collect();
    events.push(StreamEvent::ContentComplete {
        index: 0,
        content: text_content("done".into()),
    });
    events.push(StreamEvent::Finish {
        reason: StopReason::EndTurn,
        usage: Usage::default(),
    });
    Script::events(events)
}

#[tokio::test]
async fn all_zero_usage_creates_no_accounting_or_usage_event() {
    let mut h = Harness::new(vec![usage_done_script([Usage::default()])]).await;
    h.input("task", InputDelivery::Steer).await;
    h.end(TurnStatus::Completed).await;
    assert!(
        !h.seen
            .iter()
            .any(|event| matches!(event.event, EventKind::TokenUsageUpdated { .. }))
    );
    assert!(
        !h.snapshot()
            .await
            .entries()
            .iter()
            .any(|entry| matches!(entry.kind, EntryKind::Usage { .. }))
    );
    h.send(Op::Reload).await;
    let state = h
        .until(|event| matches!(event, EventKind::SessionUpdated { .. }))
        .await;
    let EventKind::SessionUpdated { context, total, .. } = state.event else {
        unreachable!()
    };
    assert_eq!(context, None);
    assert_eq!(total, tokens(Usage::default()));
    h.stop().await;
}

#[tokio::test]
async fn stream_errors_and_unsuccessful_finishes_emit_last_usage_once() {
    let usage = Usage {
        input: 7,
        output: 2,
        cache_read: 11,
        cache_write: 5,
        ..Default::default()
    };
    for (last, status) in [
        (
            Some(Step::Error(provider_error(
                ErrorKind::InvalidRequest,
                "stream error",
            ))),
            TurnStatus::Failed,
        ),
        (None, TurnStatus::Failed),
        (
            Some(Step::Event(StreamEvent::Finish {
                reason: StopReason::Cancelled,
                usage: Usage::default(),
            })),
            TurnStatus::Interrupted,
        ),
        (
            Some(Step::Event(StreamEvent::Finish {
                reason: StopReason::Error,
                usage: Usage::default(),
            })),
            TurnStatus::Failed,
        ),
    ] {
        let mut steps = VecDeque::from([Step::Event(StreamEvent::Usage { usage })]);
        steps.extend(last);
        let mut h = Harness::with_retry(
            vec![Script { error: None, steps }],
            Arc::new(BoundedRetry {
                max_retries: 0,
                ..Default::default()
            }),
        )
        .await;
        h.input("task", InputDelivery::Steer).await;
        h.end(status).await;
        let events: Vec<_> = h
            .seen
            .iter()
            .filter_map(|event| match event.event {
                EventKind::TokenUsageUpdated { last, total, .. } => Some((last, total)),
                _ => None,
            })
            .collect();
        assert_eq!(events, [(tokens(usage), tokens(usage))]);
        h.stop().await;
    }
}

#[tokio::test]
async fn range_projection_without_state_preserves_http_request_bodies_on_both_wires() {
    use tiechui_module_api::{Module, ModuleConfig};
    for wire in WIRES {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(plain(wire), "text/event-stream"))
            .expect(4)
            .mount(&server)
            .await;
        let root = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        for inspect in [false, true] {
            let store =
                SessionStore::create(root.path(), root.path(), &CancellationToken::new()).unwrap();
            let thread_id = ThreadId(store.header().id.clone());
            let mut cfg = config(provider(wire, &server.uri()));
            cfg.registry
                .register_context_provider(Arc::new(StaticContext(vec![
                    "Unchanged instructions".into(),
                ])));
            tiechui_module_context::ContextModule
                .register(&mut cfg.registry, &ModuleConfig::default())
                .unwrap();
            tiechui_module_editing::EditingModule
                .register(&mut cfg.registry, &ModuleConfig::default())
                .unwrap();
            let module = tiechui_module_compaction::CompactionModule;
            if inspect {
                module
                    .register(&mut cfg.registry, &ModuleConfig::default())
                    .unwrap();
            } else {
                let mut declarations = Registry::default();
                module
                    .register(&mut declarations, &ModuleConfig::default())
                    .unwrap();
                for spec in declarations.tools().specs() {
                    cfg.registry
                        .register_tool(declarations.tools().get(&spec.name).unwrap())
                        .unwrap();
                }
            }
            let shutdown = CancellationToken::new();
            let mut handle = SessionActor::spawn(store, cfg, shutdown.clone());
            while !matches!(event(&mut handle).await, EventKind::CommandsUpdated { .. }) {}
            for prompt in ["first", "second"] {
                if inspect {
                    handle
                        .submissions
                        .send(Box::new(Submission {
                            id: SubmissionId("inspect".into()),
                            thread_id: thread_id.clone(),
                            epoch: SessionEpoch(0),
                            op: Op::RunCommand {
                                name: "context".into(),
                                arguments: "injections".into(),
                            },
                        }))
                        .await
                        .unwrap();
                    while !matches!(event(&mut handle).await, EventKind::CommandPanel { .. }) {}
                }
                handle
                    .submissions
                    .send(Box::new(Submission {
                        id: SubmissionId(prompt.into()),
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
                while !matches!(event(&mut handle).await, EventKind::TurnCompleted { .. }) {}
            }
            shutdown.cancel();
            handle.task.await.unwrap().unwrap();
        }
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 4);
        assert_eq!(requests[0].body, requests[2].body);
        assert_eq!(requests[1].body, requests[3].body);
    }
}

#[tokio::test]
async fn native_steer_folds_into_current_turn_on_reopen_while_legacy_stays_split() {
    let mut h = Harness::new(vec![reply(vec![call("wait")]), answer("steered reply")]).await;
    let release = h.gate_tool("wait");
    h.input("first question", InputDelivery::FollowUp).await;
    recv(&mut h.started).await;
    h.input("mid-turn steer", InputDelivery::Steer).await;
    release.send(()).unwrap();
    h.end(TurnStatus::Completed).await;

    let saved = h.snapshot().await;
    let user_entries: Vec<_> = saved
        .entries()
        .iter()
        .filter_map(|entry| match &entry.kind {
            EntryKind::Message {
                message, details, ..
            } if message.role == Role::User => Some(details.clone()),
            _ => None,
        })
        .collect();
    let live_ids: Vec<_> = h
        .seen
        .iter()
        .filter_map(|event| match &event.event {
            EventKind::ItemCompleted {
                item: Item::Known(KnownItem::UserMessage { message_id, .. }),
                ..
            } => message_id.clone(),
            _ => None,
        })
        .collect();
    assert_eq!(live_ids.len(), 2);
    assert_ne!(live_ids[0], live_ids[1]);
    assert_eq!(
        user_entries,
        [
            Some(json!({ "message_id": live_ids[0] })),
            Some(json!({ "message_id": live_ids[1], "runtime.steer": true })),
        ]
    );

    let (mut resumed, shutdown, _rx) = h.resume(vec![], origin("a"), SessionEpoch(1)).await;
    let initial = tokio::time::timeout(Duration::from_secs(5), resumed.events.recv())
        .await
        .unwrap()
        .unwrap();
    let EventKind::ThreadStarted { thread, .. } = initial.event else {
        panic!("expected ThreadStarted, got {:?}", initial.event);
    };
    assert_eq!(thread.turns.len(), 1, "{:?}", thread.turns);
    assert_eq!(thread.turns[0].status, TurnStatus::Completed);
    let user_texts: Vec<_> = thread.turns[0]
        .items
        .iter()
        .filter_map(|item| match item {
            Item::Known(KnownItem::UserMessage { content, .. }) => match content.as_slice() {
                [InputContent::Text { text }] => Some(text.as_str()),
                _ => None,
            },
            _ => None,
        })
        .collect();
    assert_eq!(user_texts, ["first question", "mid-turn steer"]);
    let restored_ids: Vec<_> = thread.turns[0]
        .items
        .iter()
        .filter_map(|item| match item {
            Item::Known(KnownItem::UserMessage { message_id, .. }) => message_id.clone(),
            _ => None,
        })
        .collect();
    assert_eq!(restored_ids, live_ids);
    shutdown.cancel();
    resumed.task.await.unwrap().unwrap();

    let root = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let cancel = CancellationToken::new();
    let mut legacy = SessionStore::create(&root.path().join("home"), root.path(), &cancel).unwrap();
    for text in ["legacy first", "legacy second"] {
        legacy
            .append(
                EntryKind::Message {
                    message: Message {
                        role: Role::User,
                        content: vec![text_content(text.into())],
                        opaque: None,
                    },
                    usage: None,
                    model: None,
                    stop_reason: None,
                    reasoning: None,
                    details: None,
                },
                &cancel,
            )
            .unwrap();
    }
    let legacy_path = legacy.path().to_owned();
    drop(legacy);
    let legacy_store = SessionStore::open(&legacy_path, &cancel).unwrap();
    let (requests_tx, _rx) = mpsc::unbounded_channel();
    let mut handle = SessionActor::spawn(
        legacy_store,
        SessionConfig {
            compaction: Default::default(),
            session: Default::default(),
            model: origin("a"),
            thinking: None,
            providers: BTreeMap::from([(
                "fake".into(),
                Arc::new(FakeProvider {
                    scripts: Mutex::new(VecDeque::new()),
                    requests: requests_tx,
                }) as Arc<dyn ModelProvider>,
            )]),
            registry: Registry::default(),
            retry: Arc::new(BoundedRetry::default()),
            interactions: None,
            epoch: SessionEpoch(0),
            short_cache: false,
        },
        cancel.clone(),
    );
    let EventKind::ThreadStarted { thread, .. } = event(&mut handle).await else {
        panic!("expected ThreadStarted");
    };
    assert_eq!(thread.turns.len(), 2, "{:?}", thread.turns);
    cancel.cancel();
    handle.task.await.unwrap().unwrap();
}

#[tokio::test]
async fn native_failed_turn_and_manual_retry_preserve_structure_and_error_on_reopen() {
    let mut h = Harness::with_retry(
        vec![
            reply(vec![call("work")]),
            Script {
                error: Some(provider_error(
                    ErrorKind::InvalidRequest,
                    "upstream rejected request",
                )),
                steps: VecDeque::new(),
            },
            answer("recovered answer"),
        ],
        Arc::new(BoundedRetry {
            max_retries: 0,
            ..Default::default()
        }),
    )
    .await;
    h.input("run tool then fail", InputDelivery::FollowUp).await;
    h.request().await;
    h.request().await;
    h.end(TurnStatus::Failed).await;
    let live_failed = h
        .seen
        .iter()
        .rev()
        .find_map(|event| match &event.event {
            EventKind::TurnCompleted { turn } => Some(turn.clone()),
            _ => None,
        })
        .unwrap();
    assert_eq!(live_failed.status, TurnStatus::Failed);
    assert!(
        live_failed
            .error
            .as_deref()
            .is_some_and(|e| e.contains("upstream rejected request")),
        "{:?}",
        live_failed.error
    );

    h.send(Op::Retry).await;
    h.request().await;
    h.end(TurnStatus::Completed).await;

    let (mut resumed, shutdown, _rx) = h.resume(vec![], origin("a"), SessionEpoch(1)).await;
    let initial = tokio::time::timeout(Duration::from_secs(5), resumed.events.recv())
        .await
        .unwrap()
        .unwrap();
    let EventKind::ThreadStarted { thread, .. } = initial.event else {
        panic!("expected ThreadStarted, got {:?}", initial.event);
    };
    assert_eq!(thread.turns.len(), 2, "{:?}", thread.turns);
    assert_eq!(thread.turns[0].status, TurnStatus::Failed);
    assert!(
        thread.turns[0]
            .error
            .as_deref()
            .is_some_and(|e| e.contains("upstream rejected request")),
        "{:?}",
        thread.turns[0].error
    );
    assert!(thread.turns[0].items.iter().any(|item| matches!(
        item,
        Item::Known(KnownItem::ToolResult { call_id, .. }) if call_id.0 == "work"
    )));
    assert_eq!(thread.turns[1].status, TurnStatus::Completed);
    assert_eq!(thread.turns[1].error, None);
    assert!(matches!(
        &thread.turns[1].items[..],
        [Item::Known(KnownItem::AssistantMessage { text, .. })] if text == "recovered answer"
    ));
    shutdown.cancel();
    resumed.task.await.unwrap().unwrap();
}

#[tokio::test]
async fn native_reopen_replays_per_turn_token_usage_in_chronological_order() {
    let u1_partial = Usage {
        input: 10,
        output: 0,
        ..Default::default()
    };
    let u1_final = Usage {
        input: 10,
        output: 5,
        cache_read: 2,
        ..Default::default()
    };
    let u2 = Usage {
        input: 20,
        output: 8,
        cache_read: 4,
        ..Default::default()
    };
    let u3 = Usage {
        input: 40,
        output: 12,
        cache_read: 6,
        ..Default::default()
    };
    let mut h = Harness::new(vec![
        Script::events(vec![
            StreamEvent::Usage { usage: u1_partial },
            StreamEvent::ContentComplete {
                index: 0,
                content: call("step"),
            },
            StreamEvent::Finish {
                reason: StopReason::ToolUse,
                usage: u1_final,
            },
        ]),
        Script::events(vec![
            StreamEvent::ContentComplete {
                index: 0,
                content: text_content("turn 1 done".into()),
            },
            StreamEvent::Finish {
                reason: StopReason::EndTurn,
                usage: u2,
            },
        ]),
        Script::events(vec![
            StreamEvent::ContentComplete {
                index: 0,
                content: text_content("turn 2 done".into()),
            },
            StreamEvent::Finish {
                reason: StopReason::EndTurn,
                usage: u3,
            },
        ]),
    ])
    .await;
    h.input("first", InputDelivery::FollowUp).await;
    h.end(TurnStatus::Completed).await;
    h.input("second", InputDelivery::FollowUp).await;
    h.end(TurnStatus::Completed).await;

    let (mut resumed, shutdown, _rx) = h.resume(vec![], origin("a"), SessionEpoch(1)).await;
    let mut startup = Vec::new();
    loop {
        let ev = tokio::time::timeout(Duration::from_secs(5), resumed.events.recv())
            .await
            .unwrap()
            .unwrap()
            .event;
        let done = matches!(ev, EventKind::RetryAvailable { .. });
        startup.push(ev);
        if done {
            break;
        }
    }
    let EventKind::ThreadStarted { thread, .. } = &startup[0] else {
        panic!("expected ThreadStarted first: {startup:?}");
    };
    assert_eq!(thread.turns.len(), 2);
    let session_idx = startup
        .iter()
        .position(|e| matches!(e, EventKind::SessionUpdated { .. }))
        .expect("missing SessionUpdated");
    let usage_events: Vec<_> = startup[..session_idx]
        .iter()
        .filter_map(|e| match e {
            EventKind::TokenUsageUpdated {
                turn_id,
                last,
                total,
                turn_total,
            } => Some((turn_id.clone(), *last, *total, *turn_total)),
            _ => None,
        })
        .collect();
    let expected_t1_total = TokenUsage {
        input: 30,
        output: 13,
        cache_read: 6,
        ..Default::default()
    };
    let expected_t2_total = TokenUsage {
        input: 70,
        output: 25,
        cache_read: 12,
        ..Default::default()
    };
    assert_eq!(
        usage_events,
        vec![
            (
                thread.turns[0].id.clone(),
                tokens(u2),
                expected_t1_total,
                Some(expected_t1_total),
            ),
            (
                thread.turns[1].id.clone(),
                tokens(u3),
                expected_t2_total,
                Some(tokens(u3)),
            ),
        ]
    );
    shutdown.cancel();
    resumed.task.await.unwrap().unwrap();
}

#[tokio::test]
async fn turn_total_stays_exact_across_mid_turn_session_updated_branch_and_failed_summary_usage() {
    let u_t1 = Usage {
        input: 100,
        output: 10,
        cache_read: 20,
        ..Default::default()
    };
    let u_t2a = Usage {
        input: 500,
        output: 50,
        cache_read: 80,
        ..Default::default()
    };
    let u_failed_cmp = Usage {
        input: 90,
        output: 9,
        ..Default::default()
    };
    let u_t2b_step1 = Usage {
        input: 40,
        output: 4,
        cache_read: 5,
        ..Default::default()
    };
    let u_t2b_step2 = Usage {
        input: 60,
        output: 6,
        cache_read: 15,
        ..Default::default()
    };
    let (step2_tx, step2_rx) = tokio::sync::oneshot::channel();
    let mut h = Harness::with_compaction(
        vec![
            Script::events(vec![
                StreamEvent::ContentComplete {
                    index: 0,
                    content: text_content("turn 1 answer ".repeat(20)),
                },
                StreamEvent::Finish {
                    reason: StopReason::EndTurn,
                    usage: u_t1,
                },
            ]),
            Script::events(vec![
                StreamEvent::ContentComplete {
                    index: 0,
                    content: text_content("abandoned branch turn ".repeat(20)),
                },
                StreamEvent::Finish {
                    reason: StopReason::EndTurn,
                    usage: u_t2a,
                },
            ]),
            Script::events(vec![StreamEvent::Finish {
                reason: StopReason::Length,
                usage: u_failed_cmp,
            }]),
            Script::events(vec![
                StreamEvent::ContentComplete {
                    index: 0,
                    content: call("step"),
                },
                StreamEvent::Finish {
                    reason: StopReason::ToolUse,
                    usage: u_t2b_step1,
                },
            ]),
            Script {
                error: None,
                steps: VecDeque::from([
                    Step::Wait(step2_rx),
                    Step::Event(StreamEvent::ContentComplete {
                        index: 0,
                        content: text_content("post-branch answer".into()),
                    }),
                    Step::Event(StreamEvent::Finish {
                        reason: StopReason::EndTurn,
                        usage: u_t2b_step2,
                    }),
                ]),
            },
        ],
        Arc::new(BoundedRetry::default()),
        json!({"type":"object","properties":{"value":{"type":"string"}},"required":["value"]}),
        |_| {},
        tiechui_module_api::CompactionConfig {
            enabled: false,
            keep_recent_tokens: 1,
            ..Default::default()
        },
    )
    .await;

    h.input(&"turn 1 ".repeat(20), InputDelivery::FollowUp)
        .await;
    h.end(TurnStatus::Completed).await;
    let first_leaf = h.snapshot().await.current_leaf().unwrap().to_owned();

    h.input(&"turn 2a ".repeat(20), InputDelivery::FollowUp)
        .await;
    h.end(TurnStatus::Completed).await;

    h.send(Op::Compact { instructions: None }).await;
    h.end(TurnStatus::Failed).await;

    h.send(Op::Branch {
        entry_id: first_leaf,
    })
    .await;
    h.epoch = SessionEpoch(1);
    h.until(|e| matches!(e, EventKind::ThreadStarted { .. }))
        .await;
    h.until(|e| matches!(e, EventKind::RetryAvailable { .. }))
        .await;

    let tool_gate = h.gate_tool("step");
    h.input("turn 2b", InputDelivery::FollowUp).await;
    assert_eq!(recv(&mut h.started).await, "step");
    h.send(Op::SetThinking {
        level: ThinkingLevel::Low,
    })
    .await;
    let _ = tool_gate.send(());
    h.until(|e| {
        matches!(
            e,
            EventKind::SessionUpdated {
                thinking: Some(ThinkingLevel::Low),
                ..
            }
        )
    })
    .await;

    let mid_snap = h.handle.state.resync().0.snapshot();
    let mid_turn_totals: Vec<_> = mid_snap
        .iter()
        .filter_map(|e| match &e.event {
            EventKind::TokenUsageUpdated { turn_total, .. } => *turn_total,
            _ => None,
        })
        .collect();
    assert_eq!(mid_turn_totals, vec![tokens(u_t1), tokens(u_t2b_step1)]);

    let _ = step2_tx.send(());
    h.end(TurnStatus::Completed).await;

    let expected_t2b = TokenUsage {
        input: 100,
        output: 10,
        cache_read: 20,
        ..Default::default()
    };
    let expected_session_total = TokenUsage {
        input: 790,
        output: 79,
        cache_read: 120,
        ..Default::default()
    };

    let post_snap = h.handle.state.resync().0.snapshot();
    let post_turn_totals: Vec<_> = post_snap
        .iter()
        .filter_map(|e| match &e.event {
            EventKind::TokenUsageUpdated { turn_total, .. } => *turn_total,
            _ => None,
        })
        .collect();
    assert_eq!(post_turn_totals, vec![tokens(u_t1), expected_t2b]);
    let snap_session_total = post_snap
        .iter()
        .find_map(|e| match &e.event {
            EventKind::SessionUpdated { total, .. } => Some(*total),
            _ => None,
        })
        .unwrap();
    assert_eq!(snap_session_total, expected_session_total);

    let (mut resumed, shutdown, _rx) = h.resume(vec![], origin("a"), SessionEpoch(2)).await;
    let mut reopened_turn_totals = Vec::new();
    let mut reopened_session_total = None;
    loop {
        let next = tokio::time::timeout(Duration::from_secs(5), resumed.events.recv())
            .await
            .unwrap()
            .unwrap()
            .event;
        match next {
            EventKind::TokenUsageUpdated {
                turn_total: Some(t),
                ..
            } => reopened_turn_totals.push(t),
            EventKind::SessionUpdated { total, .. } => reopened_session_total = Some(total),
            EventKind::RetryAvailable { .. } => break,
            _ => {}
        }
    }
    assert_eq!(reopened_turn_totals, vec![tokens(u_t1), expected_t2b]);
    assert_eq!(reopened_session_total, Some(expected_session_total));
    shutdown.cancel();
    resumed.task.await.unwrap().unwrap();
}
