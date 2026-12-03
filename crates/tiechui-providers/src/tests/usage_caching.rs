use super::*;
use tiechui_config::{CacheRetention, ModelPrices};
use tiechui_model::{StopReason, Usage};

fn adapter(config: &ProviderConfig) -> Box<dyn ModelProvider> {
    let client = crate::client_builder().no_proxy().build().unwrap();
    match config.wire {
        Wire::AnthropicMessages => {
            Box::new(Anthropic::new("fixture", config, "fixture-key", client).unwrap())
        }
        Wire::OpenaiCompletions => {
            Box::new(crate::openai::Openai::new("fixture", config, "fixture-key", client).unwrap())
        }
        Wire::OpenaiResponses => Box::new(
            crate::responses::Responses::new("fixture", config, "fixture-key", client).unwrap(),
        ),
        Wire::GoogleGemini => {
            Box::new(crate::gemini::Gemini::new("fixture", config, "fixture-key", client).unwrap())
        }
    }
}

const WIRES: [Wire; 4] = [
    Wire::AnthropicMessages,
    Wire::OpenaiCompletions,
    Wire::OpenaiResponses,
    Wire::GoogleGemini,
];

#[test]
fn cache_retention_requests_preserve_default_and_completions_payloads() {
    let mut config = config("http://fixture.invalid");
    let model = &mut config.models[0];
    let mut request = request();
    request
        .messages
        .insert(0, message(Role::System, vec![text("stable instructions")]));
    request.tools.push(tool("read"));
    let default = crate::anthropic::request::encode(&request, model).unwrap();
    let completions = crate::openai::request::encode(&request, model, &Default::default()).unwrap();
    for (retention, name) in [
        (CacheRetention::None, "none"),
        (CacheRetention::Long, "long"),
    ] {
        model.cache_retention = retention;
        let encoded = crate::anthropic::request::encode(&request, model).unwrap();
        insta::assert_json_snapshot!(format!("anthropic_cache_{name}"), encoded);
        let encoded = crate::openai::request::encode(&request, model, &Default::default()).unwrap();
        assert_eq!(encoded, completions);
        insta::assert_json_snapshot!(format!("completions_cache_{name}"), encoded);
    }
    model.cache_retention = CacheRetention::Short;
    assert_eq!(
        crate::anthropic::request::encode(&request, model).unwrap(),
        default
    );
    request.short_cache = true;
    assert_eq!(
        crate::anthropic::request::encode(&request, model).unwrap(),
        default
    );
    model.cache_retention = CacheRetention::Long;
    let encoded = crate::anthropic::request::encode(&request, model).unwrap();
    let long = json!({"type": "ephemeral", "ttl": "1h"});
    assert_eq!(encoded["tools"][0]["cache_control"], long);
    assert_eq!(encoded["system"][0]["cache_control"], long);
    assert_eq!(
        encoded["messages"][0]["content"][0]["cache_control"],
        json!({"type": "ephemeral"})
    );
    model.cache_retention = CacheRetention::None;
    assert!(
        !crate::anthropic::request::encode(&request, model)
            .unwrap()
            .to_string()
            .contains("cache_control")
    );
    model.cache_retention = CacheRetention::Short;
    request.short_cache = false;
    request.disable_cache = true;
    assert!(
        !crate::anthropic::request::encode(&request, model)
            .unwrap()
            .to_string()
            .contains("cache_control")
    );
    assert_eq!(
        crate::openai::request::encode(&request, model, &Default::default()).unwrap(),
        completions
    );
}

#[test]
fn prompt_cache_ttl_follows_the_declared_retention_on_messages_only() {
    let mut config = config("http://fixture.invalid");
    let model = ModelId("fixture/fixture-model".into());
    let unknown = ModelId("unknown".into());
    for (retention, normal, short, auto_prefix) in [
        (CacheRetention::None, None, None, None),
        (CacheRetention::Short, Some(300), Some(300), Some(300)),
        (CacheRetention::Long, Some(3600), Some(300), Some(300)),
    ] {
        config.models[0].cache_retention = retention;
        let anthropic = adapter(&config);
        config.wire = Wire::OpenaiCompletions;
        let completions = adapter(&config);
        config.wire = Wire::OpenaiResponses;
        let responses = adapter(&config);
        config.wire = Wire::GoogleGemini;
        let gemini = adapter(&config);
        config.wire = Wire::AnthropicMessages;
        let auto_ttl = auto_prefix.map(std::time::Duration::from_secs);
        for (short_cache, ttl) in [(false, normal), (true, short)] {
            let ttl = ttl.map(std::time::Duration::from_secs);
            assert_eq!(anthropic.prompt_cache_ttl(&model, short_cache), ttl);
            assert_eq!(anthropic.prompt_cache_ttl(&unknown, short_cache), None);
            assert_eq!(completions.prompt_cache_ttl(&model, short_cache), auto_ttl);
            assert_eq!(completions.prompt_cache_ttl(&unknown, short_cache), None);
            assert_eq!(responses.prompt_cache_ttl(&model, short_cache), auto_ttl);
            assert_eq!(responses.prompt_cache_ttl(&unknown, short_cache), None);
            assert_eq!(gemini.prompt_cache_ttl(&model, short_cache), auto_ttl);
            assert_eq!(gemini.prompt_cache_ttl(&unknown, short_cache), None);
        }
        assert!(anthropic.warm_cache_preserves_thinking(&model));
        assert!(!completions.warm_cache_preserves_thinking(&model));
        assert!(!responses.warm_cache_preserves_thinking(&model));
        assert!(!gemini.warm_cache_preserves_thinking(&model));
        let redacted = crate::RedactedProvider {
            inner: anthropic,
            network: Default::default(),
        };
        assert_eq!(
            redacted.prompt_cache_ttl(&model, false),
            normal.map(std::time::Duration::from_secs)
        );
        assert_eq!(
            redacted.prompt_cache_ttl(&model, true),
            short.map(std::time::Duration::from_secs)
        );
        assert!(redacted.warm_cache_preserves_thinking(&model));
    }
}

#[test]
fn effort_switch_replays_history_with_the_current_request_effort_on_both_wires() {
    let mut config = config("http://fixture.invalid");
    let model = &mut config.models[0];
    model.thinking = Thinking::Adaptive;
    let mut request = request();
    request.reasoning = Some(ReasoningLevel::Low);
    assert_eq!(
        crate::anthropic::request::encode(&request, model).unwrap()["output_config"]["effort"],
        "low"
    );
    assert_eq!(
        crate::openai::request::encode(&request, model, &Default::default()).unwrap()["reasoning_effort"],
        "low"
    );
    request
        .messages
        .push(message(Role::Assistant, vec![text("previous answer")]));
    request
        .messages
        .push(message(Role::User, vec![text("think harder")]));
    request.reasoning = Some(ReasoningLevel::High);
    let anthropic = crate::anthropic::request::encode(&request, model).unwrap();
    let completions = crate::openai::request::encode(&request, model, &Default::default()).unwrap();
    assert_eq!(anthropic["output_config"]["effort"], "high");
    assert_eq!(completions["reasoning_effort"], "high");
    insta::assert_json_snapshot!("anthropic_effort_switch", anthropic);
    insta::assert_json_snapshot!("completions_effort_switch", completions);
}

#[tokio::test]
async fn usage_details_tolerate_unknown_fields_and_preserve_partial_updates() {
    for wire in WIRES {
        let fixture = match wire {
            Wire::AnthropicMessages => PLAIN
                .replace("\"cache_creation_input_tokens\":5", "\"cache_creation_input_tokens\":5,\"cache_creation\":{\"ephemeral_1h_input_tokens\":3,\"future\":true},\"output_tokens_details\":{\"thinking_tokens\":1,\"future\":true}"),
            Wire::OpenaiCompletions => super::openai::PLAIN
                .replace("\"completion_tokens\":2", "\"completion_tokens\":2,\"completion_tokens_details\":{\"reasoning_tokens\":1,\"future\":true}"),
            Wire::OpenaiResponses => super::responses::PLAIN
                .replace("\"output_tokens\":2", "\"output_tokens\":2,\"output_tokens_details\":{\"reasoning_tokens\":1,\"future\":true}"),
            Wire::GoogleGemini => super::gemini::PLAIN
                .replace("\"candidatesTokenCount\":2", "\"candidatesTokenCount\":1,\"thoughtsTokenCount\":1,\"future\":true"),
        };
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(fixture, "text/event-stream"))
            .mount(&server)
            .await;
        let mut config = config(&server.uri());
        config.wire = wire;
        let provider = adapter(&config);
        let events = provider
            .stream(request(), CancellationToken::new())
            .await
            .unwrap()
            .collect::<Vec<_>>()
            .await;
        let Ok(StreamEvent::Finish {
            reason: StopReason::EndTurn,
            usage,
        }) = events.last().unwrap()
        else {
            panic!("{events:?}");
        };
        assert_eq!(usage.reasoning, 1);
        assert_eq!(usage.output, 2);
        assert_eq!(
            usage.cache_write_1h,
            if wire == Wire::AnthropicMessages {
                3
            } else {
                0
            }
        );
        assert_eq!(usage.cost_nano_usd, None);
    }
}

#[test]
fn cost_uses_only_configured_returned_model_prices_and_counts_reasoning_once() {
    for wire in WIRES {
        let mut config = config("http://fixture.invalid");
        config.wire = wire;
        let mut priced = config.models[0].clone();
        priced.id = "priced".into();
        priced.prices = Some(ModelPrices {
            input: 2.0,
            output: 10.0,
            cache_read: 0.2,
            cache_write: 2.5,
        });
        config.models.push(priced);
        let provider = adapter(&config);
        let usage = Usage {
            partial: false,
            input: 100,
            output: 20,
            cache_read: 50,
            cache_write: 10,
            cache_write_1h: 4,
            reasoning: 12,
            cost_nano_usd: None,
        };
        assert_eq!(
            provider.cost_nano_usd(&ModelId("fixture/priced".into()), usage),
            Some(441_000)
        );
        assert_eq!(
            provider.cost_nano_usd(&ModelId("fixture/fixture-model".into()), usage),
            None
        );
        assert_eq!(
            provider.cost_nano_usd(&ModelId("fixture/unknown".into()), usage),
            None
        );
    }
}

#[tokio::test]
async fn missing_required_usage_fields_are_partial_but_explicit_zero_is_complete() {
    for wire in WIRES {
        for partial in [false, true] {
            let fixture = match wire {
                Wire::AnthropicMessages => {
                    let usage = if partial {
                        r#"{"input_tokens":0}"#
                    } else {
                        r#"{"input_tokens":0,"output_tokens":0}"#
                    };
                    format!(
                        "event: message_start\ndata: {{\"type\":\"message_start\",\"message\":{{\"role\":\"assistant\",\"content\":[],\"usage\":{usage}}}}}\n\nevent: message_delta\ndata: {{\"type\":\"message_delta\",\"delta\":{{\"stop_reason\":\"end_turn\"}}}}\n\nevent: message_stop\ndata: {{\"type\":\"message_stop\"}}\n\n"
                    )
                }
                Wire::OpenaiCompletions => {
                    let usage = if partial {
                        r#"{"prompt_tokens":0}"#
                    } else {
                        r#"{"prompt_tokens":0,"completion_tokens":0}"#
                    };
                    format!(
                        "data: {{\"choices\":[{{\"delta\":{{\"content\":\"ok\"}},\"finish_reason\":\"stop\"}}],\"usage\":{usage}}}\n\ndata: [DONE]\n\n"
                    )
                }
                Wire::OpenaiResponses => {
                    let usage = if partial {
                        r#"{"input_tokens":0}"#
                    } else {
                        r#"{"input_tokens":0,"output_tokens":0}"#
                    };
                    format!(
                        "data: {{\"type\":\"response.completed\",\"response\":{{\"usage\":{usage}}}}}\n\n"
                    )
                }
                Wire::GoogleGemini => {
                    let usage = if partial {
                        r#"{"promptTokenCount":0}"#
                    } else {
                        r#"{"promptTokenCount":0,"candidatesTokenCount":0}"#
                    };
                    format!(
                        "data: {{\"candidates\":[{{\"content\":{{\"role\":\"model\",\"parts\":[{{\"text\":\"ok\"}}]}},\"finishReason\":\"STOP\"}}],\"usageMetadata\":{usage}}}\n\n"
                    )
                }
            };
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .respond_with(ResponseTemplate::new(200).set_body_raw(fixture, "text/event-stream"))
                .mount(&server)
                .await;
            let mut config = config(&server.uri());
            config.wire = wire;
            let events = adapter(&config)
                .stream(request(), CancellationToken::new())
                .await
                .unwrap()
                .collect::<Vec<_>>()
                .await;
            let Ok(StreamEvent::Finish { usage, .. }) = events.last().unwrap() else {
                panic!("{events:?}");
            };
            assert_eq!(usage.partial, partial);
        }
    }
}

#[test]
fn forbid_tools_sets_tool_choice_none_and_keeps_tools_and_anchor_breakpoint() {
    let mut cfg = config("http://fixture.invalid");
    let model = &mut cfg.models[0];
    model.cache_retention = CacheRetention::Short;
    let mut req = request();
    req.messages = vec![
        message(Role::System, vec![text("stable system")]),
        message(Role::User, vec![text("turn 1")]),
        message(Role::Assistant, vec![text("answer 1")]),
        message(Role::User, vec![text("summarize now")]),
    ];
    req.temporary_tail = 1;
    req.tools = vec![tool("read")];
    req.forbid_tools = true;
    req.reasoning = None;

    let anth = crate::anthropic::request::encode(&req, model).unwrap();
    assert_eq!(anth["tool_choice"], json!({"type": "none"}));
    assert_eq!(anth["tools"][0]["name"], "read");
    assert_eq!(
        anth["tools"][0]["cache_control"],
        json!({"type": "ephemeral"})
    );
    assert_eq!(
        anth["messages"][0]["content"][0]["cache_control"],
        json!({"type": "ephemeral"})
    );
    assert!(
        anth["messages"][2]["content"][0]
            .get("cache_control")
            .is_none()
    );

    let oai = crate::openai::request::encode(&req, model, &Default::default()).unwrap();
    assert_eq!(oai["tool_choice"], json!("none"));
    assert_eq!(oai["tools"][0]["function"]["name"], "read");

    let resp = crate::responses::request::encode(&req, model, &Default::default()).unwrap();
    assert_eq!(resp["tool_choice"], json!("none"));
    assert_eq!(resp["tools"][0]["name"], "read");
}

#[test]
fn forbid_tools_with_prior_tool_history_encodes_none_across_all_providers() {
    let mut cfg = config("http://fixture.invalid");
    let model = &mut cfg.models[0];
    let mut req = request();
    req.messages = vec![
        message(Role::System, vec![text("stable system")]),
        message(Role::User, vec![text("inspect file")]),
        message(
            Role::Assistant,
            vec![Content::ToolCall(ToolCall {
                id: "call_1".into(),
                name: "read".into(),
                arguments: json!({"path": "a.txt"}),
                opaque: None,
            })],
        ),
        message(
            Role::Tool,
            vec![Content::ToolResult(tiechui_model::ToolResult {
                call_id: "call_1".into(),
                content: vec![text("ok")],
                is_error: false,
            })],
        ),
        message(Role::User, vec![text("summarize progress without tools")]),
    ];
    req.temporary_tail = 1;
    req.tools = vec![tool("read")];
    req.forbid_tools = true;
    req.reasoning = None;

    let anth = crate::anthropic::request::encode(&req, model).unwrap();
    assert_eq!(anth["tool_choice"], json!({"type": "none"}));
    assert_eq!(anth["tools"][0]["name"], "read");

    let oai = crate::openai::request::encode(&req, model, &Default::default()).unwrap();
    assert_eq!(oai["tool_choice"], json!("none"));
    assert_eq!(oai["tools"][0]["function"]["name"], "read");

    let resp = crate::responses::request::encode(&req, model, &Default::default()).unwrap();
    assert_eq!(resp["tool_choice"], json!("none"));
    assert_eq!(resp["tools"][0]["name"], "read");

    let gem = crate::gemini::request::encode(&req, model).unwrap();
    assert_eq!(
        gem["toolConfig"],
        json!({"functionCallingConfig": {"mode": "NONE"}})
    );
    assert_eq!(gem["tools"][0]["functionDeclarations"][0]["name"], "read");
}
