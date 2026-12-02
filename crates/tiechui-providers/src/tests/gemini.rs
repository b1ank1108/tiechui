use std::collections::BTreeMap;
use std::time::Duration;

use tiechui_config::{
    ApiKey, CacheRetention, ModelPrices, ThinkingLevel as L, ThinkingLevelValue as V,
    UnsupportedLevel,
};
use tiechui_model::{OpaqueData, ToolResult, Usage};
use wiremock::matchers::query_param;

use super::*;
use crate::ErrorKind;
use crate::gemini::{AuthKind, Endpoint, Gemini};

fn gemini_config(base: Option<&str>) -> ProviderConfig {
    ProviderConfig {
        wire: Wire::GoogleGemini,
        base_url: base.map(str::to_owned),
        api_key: None,
        api_key_env: None,
        compat: Default::default(),
        models: vec![ModelConfig {
            prices: None,
            cache_retention: CacheRetention::Short,
            fallback_models: vec![],
            id: "gemini-2.5-pro".into(),
            context_window: 1_000_000,
            max_output: 65_536,
            reasoning: true,
            thinking: Thinking::Budget,
            thinking_levels: None,
            compat: None,
            images: true,
        }],
    }
}

fn gemini_provider(base: Option<&str>) -> Gemini {
    let client = crate::client_builder().no_proxy().build().unwrap();
    Gemini::new("google", &gemini_config(base), "fixture-key", client).unwrap()
}

fn gemini_request() -> ModelRequest {
    ModelRequest {
        disable_cache: false,
        short_cache: false,
        temporary_tail: 0,
        cache_key: None,
        input_tokens: None,
        model: ModelId("google/gemini-2.5-pro".into()),
        messages: vec![message(Role::User, vec![text("Hello")])],
        tools: vec![],
        forbid_tools: false,
        max_output: None,
        reasoning: None,
    }
}

fn image() -> Content {
    Content::Image {
        mime_type: "image/png".into(),
        data: "Zml4dHVyZQ==".into(),
    }
}

fn tool_result(call_id: &str, content: Vec<Content>, is_error: bool) -> Content {
    Content::ToolResult(ToolResult {
        call_id: call_id.into(),
        content,
        is_error,
    })
}

#[test]
fn endpoint_urls_handle_default_versions_vertex_gateways_and_exact_hash() {
    let default = Endpoint::parse(None).unwrap();
    assert_eq!(default.auth(), AuthKind::ApiKey);
    assert_eq!(
        default.stream_url("gemini-2.5-pro").unwrap().as_str(),
        "https://generativelanguage.googleapis.com/v1beta/models/gemini-2.5-pro:streamGenerateContent?alt=sse"
    );
    assert_eq!(
        default
            .stream_url("models/gemini-2.5-pro")
            .unwrap()
            .as_str(),
        "https://generativelanguage.googleapis.com/v1beta/models/gemini-2.5-pro:streamGenerateContent?alt=sse"
    );
    assert_eq!(
        default.stream_url("tunedModels/custom-1").unwrap().as_str(),
        "https://generativelanguage.googleapis.com/v1beta/tunedModels/custom-1:streamGenerateContent?alt=sse"
    );
    assert_eq!(
        default.models_url().unwrap().as_str(),
        "https://generativelanguage.googleapis.com/v1beta/models?pageSize=1000"
    );

    for (base, expected_stream, expected_models, expected_auth) in [
        (
            "https://generativelanguage.googleapis.com/v1beta",
            "https://generativelanguage.googleapis.com/v1beta/models/gemini-2.5-pro:streamGenerateContent?alt=sse",
            "https://generativelanguage.googleapis.com/v1beta/models?pageSize=1000",
            AuthKind::ApiKey,
        ),
        (
            "https://generativelanguage.googleapis.com/v1beta/",
            "https://generativelanguage.googleapis.com/v1beta/models/gemini-2.5-pro:streamGenerateContent?alt=sse",
            "https://generativelanguage.googleapis.com/v1beta/models?pageSize=1000",
            AuthKind::ApiKey,
        ),
        (
            "https://gateway.example/v1",
            "https://gateway.example/v1/models/gemini-2.5-pro:streamGenerateContent?alt=sse",
            "https://gateway.example/v1/models?pageSize=1000",
            AuthKind::ApiKey,
        ),
        (
            "https://gateway.example/proxy/v1alpha/",
            "https://gateway.example/proxy/v1alpha/models/gemini-2.5-pro:streamGenerateContent?alt=sse",
            "https://gateway.example/proxy/v1alpha/models?pageSize=1000",
            AuthKind::ApiKey,
        ),
        (
            "https://gateway.example/proxy/",
            "https://gateway.example/proxy/v1beta/models/gemini-2.5-pro:streamGenerateContent?alt=sse",
            "https://gateway.example/proxy/v1beta/models?pageSize=1000",
            AuthKind::ApiKey,
        ),
        (
            "https://us-central1-aiplatform.googleapis.com/v1/projects/demo/locations/us-central1/publishers/google",
            "https://us-central1-aiplatform.googleapis.com/v1/projects/demo/locations/us-central1/publishers/google/models/gemini-2.5-pro:streamGenerateContent?alt=sse",
            "https://us-central1-aiplatform.googleapis.com/v1/projects/demo/locations/us-central1/publishers/google/models?pageSize=1000",
            AuthKind::Bearer,
        ),
        (
            "https://aiplatform.googleapis.com/v1beta1/projects/demo/locations/global/publishers/google/",
            "https://aiplatform.googleapis.com/v1beta1/projects/demo/locations/global/publishers/google/models/gemini-2.5-pro:streamGenerateContent?alt=sse",
            "https://aiplatform.googleapis.com/v1beta1/projects/demo/locations/global/publishers/google/models?pageSize=1000",
            AuthKind::Bearer,
        ),
        (
            "https://custom.aiplatform.googleapis.com/v1",
            "https://custom.aiplatform.googleapis.com/v1/models/gemini-2.5-pro:streamGenerateContent?alt=sse",
            "https://custom.aiplatform.googleapis.com/v1/models?pageSize=1000",
            AuthKind::Bearer,
        ),
        (
            "https://proxy.example/vertex/v1/projects/p/locations/l/publishers/google",
            "https://proxy.example/vertex/v1/projects/p/locations/l/publishers/google/models/gemini-2.5-pro:streamGenerateContent?alt=sse",
            "https://proxy.example/vertex/v1/projects/p/locations/l/publishers/google/models?pageSize=1000",
            AuthKind::Bearer,
        ),
        (
            "https://aiplatform.googleapis.com.attacker.invalid/v1beta",
            "https://aiplatform.googleapis.com.attacker.invalid/v1beta/models/gemini-2.5-pro:streamGenerateContent?alt=sse",
            "https://aiplatform.googleapis.com.attacker.invalid/v1beta/models?pageSize=1000",
            AuthKind::ApiKey,
        ),
    ] {
        let ep = Endpoint::parse(Some(base)).unwrap();
        assert_eq!(ep.auth(), expected_auth, "{base}");
        assert_eq!(
            ep.stream_url("gemini-2.5-pro").unwrap().as_str(),
            expected_stream,
            "{base}"
        );
        assert_eq!(ep.models_url().unwrap().as_str(), expected_models, "{base}");
    }

    let exact_sse = Endpoint::parse(Some(
        "https://gateway.example/v1beta/models/gemini-2.5-pro:streamGenerateContent?alt=sse#",
    ))
    .unwrap();
    assert_eq!(
        exact_sse.stream_url("gemini-2.5-pro").unwrap().as_str(),
        "https://gateway.example/v1beta/models/gemini-2.5-pro:streamGenerateContent?alt=sse"
    );
    assert_eq!(
        exact_sse.models_url().unwrap().as_str(),
        "https://gateway.example/v1beta/models?pageSize=1000"
    );

    let exact_no_query = Endpoint::parse(Some(
        "https://gateway.example/v1beta/models/gemini-2.5-pro:streamGenerateContent#",
    ))
    .unwrap();
    assert_eq!(
        exact_no_query
            .stream_url("gemini-2.5-pro")
            .unwrap()
            .as_str(),
        "https://gateway.example/v1beta/models/gemini-2.5-pro:streamGenerateContent"
    );
    assert_eq!(
        exact_no_query.models_url().unwrap().as_str(),
        "https://gateway.example/v1beta/models?pageSize=1000"
    );

    let exact_models = Endpoint::parse(Some("https://gateway.example/v1beta/models#")).unwrap();
    assert_eq!(
        exact_models.models_url().unwrap().as_str(),
        "https://gateway.example/v1beta/models?pageSize=1000"
    );

    let exact_custom = Endpoint::parse(Some("https://gateway.example/custom/stream#")).unwrap();
    assert_eq!(
        exact_custom.stream_url("gemini-2.5-pro").unwrap().as_str(),
        "https://gateway.example/custom/stream"
    );
    assert_eq!(
        exact_custom.models_url().unwrap_err().kind,
        ErrorKind::InvalidRequest
    );
}

#[test]
fn invalid_urls_and_model_ids_are_rejected() {
    for bad_url in [
        "not a url",
        "ftp://generativelanguage.googleapis.com",
        "https://user:pass@generativelanguage.googleapis.com",
        "https://user@generativelanguage.googleapis.com",
        "https://generativelanguage.googleapis.com/v1beta?key=secret",
        "https://gateway.example/a?foo=bar#",
        "https://gateway.example/a#b",
        "https://gateway.example/#a/b#",
        "https://gateway.example/a##",
    ] {
        let err = Endpoint::parse(Some(bad_url)).unwrap_err();
        assert_eq!(err.kind, ErrorKind::InvalidRequest, "{bad_url}");
    }

    for bad_id in [
        "",
        "..",
        ".",
        "../evil",
        "models/../evil",
        "models/",
        "tunedModels/",
        "/gemini-2.5-pro",
        "gemini-2.5-pro/",
        "models//gemini-2.5-pro",
        "gemini..pro",
        "gemini?alt=sse",
        "gemini#frag",
        "gemini pro",
        "gemini\tpro",
        "gemini\\pro",
    ] {
        let mut cfg = gemini_config(None);
        cfg.models[0].id = bad_id.into();
        let client = crate::client_builder().no_proxy().build().unwrap();
        let err = Gemini::new("google", &cfg, "fixture-key", client)
            .err()
            .unwrap_or_else(|| panic!("model id {bad_id:?} was accepted"));
        assert_eq!(err.kind, ErrorKind::InvalidRequest, "{bad_id:?}");
    }

    let client = crate::client_builder().no_proxy().build().unwrap();
    assert_eq!(
        Gemini::new("google", &gemini_config(None), "", client)
            .err()
            .unwrap()
            .kind,
        ErrorKind::Auth
    );
    let client = crate::client_builder().no_proxy().build().unwrap();
    assert_eq!(
        Gemini::new("bad/name", &gemini_config(None), "fixture-key", client)
            .err()
            .unwrap()
            .kind,
        ErrorKind::InvalidRequest
    );
}

#[tokio::test]
async fn stream_request_selects_auth_header_and_validates_before_stub() {
    let body = json!({"contents": [{"role": "user", "parts": [{"text": "Hello"}]}]});

    let studio = gemini_provider(None);
    let req = studio
        .build_stream_request("gemini-2.5-pro", &body)
        .unwrap()
        .build()
        .unwrap();
    assert_eq!(req.method(), reqwest::Method::POST);
    assert_eq!(
        req.url().as_str(),
        "https://generativelanguage.googleapis.com/v1beta/models/gemini-2.5-pro:streamGenerateContent?alt=sse"
    );
    let api_key_header = req.headers().get("x-goog-api-key").unwrap();
    assert_eq!(api_key_header, "fixture-key");
    assert!(api_key_header.is_sensitive());
    assert!(req.headers().get("authorization").is_none());
    assert_eq!(req.headers().get("accept").unwrap(), "text/event-stream");

    let vertex = gemini_provider(Some(
        "https://us-central1-aiplatform.googleapis.com/v1/projects/demo/locations/us-central1/publishers/google",
    ));
    let req = vertex
        .build_stream_request("gemini-2.5-pro", &body)
        .unwrap()
        .build()
        .unwrap();
    let bearer_header = req.headers().get("authorization").unwrap();
    assert_eq!(bearer_header, "Bearer fixture-key");
    assert!(bearer_header.is_sensitive());
    assert!(req.headers().get("x-goog-api-key").is_none());

    let cancel = CancellationToken::new();
    cancel.cancel();
    assert_eq!(
        studio
            .stream(gemini_request(), cancel)
            .await
            .err()
            .unwrap()
            .kind,
        ErrorKind::Cancelled
    );

    let mut bad = gemini_request();
    bad.model = ModelId("google/unknown".into());
    assert_eq!(
        studio
            .stream(bad, CancellationToken::new())
            .await
            .err()
            .unwrap()
            .kind,
        ErrorKind::InvalidRequest
    );
}

#[tokio::test]
async fn list_models_strips_prefix_sorts_dedups_and_selects_auth_header() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1beta/models"))
        .and(query_param("pageSize", "1000"))
        .and(header("x-goog-api-key", "fixture-key"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "models": [
                {"name": "models/gemini-2.5-pro", "displayName": "Gemini 2.5 Pro"},
                {"name": "models/gemini-2.5-flash"},
                {"name": "models/gemini-2.5-pro"},
                {"name": "tunedModels/custom-1"},
                {"displayName": "missing name"},
                {"name": "models/"}
            ]
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(
            "/v1/projects/demo/locations/us-central1/publishers/google/models",
        ))
        .and(query_param("pageSize", "1000"))
        .and(header("authorization", "Bearer fixture-key"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "models": [
                {"name": "models/gemini-3-pro"},
                {"name": "models/gemini-2.5-pro"}
            ]
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/denied/v1beta/models"))
        .respond_with(
            ResponseTemplate::new(401)
                .set_body_json(json!({"error": {"code": 401, "message": "API key not valid", "status": "UNAUTHENTICATED"}})),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/limited/v1beta/models"))
        .respond_with(
            ResponseTemplate::new(429)
                .insert_header("retry-after-ms", "1500")
                .set_body_json(json!({"error": {"code": 429, "message": "rate limited", "status": "RESOURCE_EXHAUSTED"}})),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/malformed/v1beta/models"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": []})))
        .mount(&server)
        .await;

    let list = |suffix: &str| {
        let mut cfg = gemini_config(Some(&format!("{}{suffix}", server.uri())));
        cfg.api_key = Some(ApiKey("fixture-key".into()));
        cfg.models.clear();
        async move { crate::list_models(&cfg, &Default::default(), &CancellationToken::new()).await }
    };

    assert_eq!(
        list("").await.unwrap(),
        ["gemini-2.5-flash", "gemini-2.5-pro", "tunedModels/custom-1"]
    );
    assert_eq!(
        list("/v1beta/models/gemini-2.5-pro:streamGenerateContent?alt=sse#")
            .await
            .unwrap(),
        ["gemini-2.5-flash", "gemini-2.5-pro", "tunedModels/custom-1"]
    );
    assert_eq!(
        list("/v1beta/models#").await.unwrap(),
        ["gemini-2.5-flash", "gemini-2.5-pro", "tunedModels/custom-1"]
    );
    assert_eq!(
        list("/v1/projects/demo/locations/us-central1/publishers/google")
            .await
            .unwrap(),
        ["gemini-2.5-pro", "gemini-3-pro"]
    );

    let un_derivable = list("/custom/endpoint#").await.unwrap_err();
    assert_eq!(un_derivable.kind, ErrorKind::InvalidRequest);

    let auth_err = list("/denied").await.unwrap_err();
    assert_eq!(auth_err.kind, ErrorKind::Auth);
    assert_eq!(auth_err.message, "API key not valid");

    let rate_err = list("/limited").await.unwrap_err();
    assert_eq!(rate_err.kind, ErrorKind::RateLimit);
    assert_eq!(rate_err.retry_after, Some(Duration::from_millis(1500)));

    let bad_list = list("/malformed").await.unwrap_err();
    assert_eq!(bad_list.kind, ErrorKind::TransientNetwork);
    assert_eq!(bad_list.message, "the models response is not a list");

    let cancel = CancellationToken::new();
    cancel.cancel();
    let mut cfg = gemini_config(Some(&server.uri()));
    cfg.api_key = Some(ApiKey("fixture-key".into()));
    assert_eq!(
        crate::list_models(&cfg, &Default::default(), &cancel)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::Cancelled
    );
}

#[test]
fn first_turn_encodes_system_images_tools_and_forbid_tools() {
    let mut cfg = gemini_config(None);
    let model = &mut cfg.models[0];
    let mut req = gemini_request();
    req.messages = vec![
        message(
            Role::System,
            vec![
                text("You are a coding assistant."),
                text("   "),
                text("Use tools carefully."),
            ],
        ),
        message(
            Role::User,
            vec![text("Describe this file."), text("  "), image()],
        ),
        message(Role::System, vec![text("Work in the project directory.")]),
    ];
    req.tools = vec![tool("read"), tool("write")];
    req.max_output = Some(2048);

    let body = crate::gemini::request::encode(&req, model).unwrap();
    assert_eq!(
        body["systemInstruction"],
        json!({
            "parts": [
                {"text": "You are a coding assistant."},
                {"text": "Use tools carefully."},
                {"text": "Work in the project directory."}
            ]
        })
    );
    assert_eq!(
        body["contents"],
        json!([{
            "role": "user",
            "parts": [
                {"text": "Describe this file."},
                {"inlineData": {"mimeType": "image/png", "data": "Zml4dHVyZQ=="}}
            ]
        }])
    );
    assert_eq!(body["generationConfig"], json!({"maxOutputTokens": 2048}));
    assert!(body.get("toolConfig").is_none());
    assert_eq!(
        body["tools"][0]["functionDeclarations"][0]["parametersJsonSchema"],
        req.tools[0].input_schema
    );
    insta::assert_json_snapshot!("gemini_first_turn", body);

    #[cfg(feature = "testing")]
    {
        let parsed = crate::testing::tool_definitions(Wire::GoogleGemini, &body).unwrap();
        assert_eq!(parsed, req.tools);
    }

    req.forbid_tools = true;
    let forbidden = crate::gemini::request::encode(&req, model).unwrap();
    assert_eq!(
        forbidden["toolConfig"],
        json!({"functionCallingConfig": {"mode": "NONE"}})
    );
    assert_eq!(
        forbidden["tools"][0]["functionDeclarations"]
            .as_array()
            .unwrap()
            .len(),
        2
    );

    req.tools.clear();
    let no_tools = crate::gemini::request::encode(&req, model).unwrap();
    assert!(no_tools.get("tools").is_none());
    assert!(no_tools.get("toolConfig").is_none());

    model.images = false;
    let err = crate::gemini::request::encode(&req, model).unwrap_err();
    assert_eq!(err.kind, ErrorKind::InvalidRequest);
    assert!(err.message.contains("images"), "{err}");
}

#[test]
fn parallel_tool_calls_omit_ids_and_merge_consecutive_tool_results() {
    let mut cfg = gemini_config(None);
    let model = &mut cfg.models[0];
    let mut req = gemini_request();
    req.tools = vec![tool("read"), tool("stat")];
    req.messages.extend([
        message(
            Role::Assistant,
            vec![
                text("Inspecting files."),
                call("call_a", "a.png"),
                Content::ToolCall(ToolCall {
                    id: "call_b".into(),
                    name: "stat".into(),
                    arguments: json!({"path": "missing.txt"}),
                    opaque: None,
                }),
                call("call_c", "empty.txt"),
            ],
        ),
        message(
            Role::Tool,
            vec![tool_result(
                "call_a",
                vec![text("Image loaded"), image()],
                false,
            )],
        ),
        message(
            Role::Tool,
            vec![
                tool_result("call_b", vec![text("not found")], true),
                tool_result("call_c", vec![], false),
            ],
        ),
        message(Role::User, vec![text("Summarize.")]),
    ]);

    let body = crate::gemini::request::encode(&req, model).unwrap();
    let contents = body["contents"].as_array().unwrap();
    assert_eq!(contents.len(), 4);
    assert_eq!(contents[1]["role"], "model");

    let model_parts = contents[1]["parts"].as_array().unwrap();
    assert_eq!(model_parts.len(), 4);
    for fc in &model_parts[1..] {
        assert!(fc["functionCall"].get("id").is_none(), "{fc}");
    }

    assert_eq!(contents[2]["role"], "user");
    let tool_parts = contents[2]["parts"].as_array().unwrap();
    assert_eq!(tool_parts.len(), 4);
    assert_eq!(
        tool_parts[0],
        json!({"functionResponse": {"name": "read", "response": {"output": "Image loaded"}}})
    );
    assert_eq!(
        tool_parts[1],
        json!({"functionResponse": {"name": "stat", "response": {"error": "not found"}}})
    );
    assert_eq!(
        tool_parts[2],
        json!({"functionResponse": {"name": "read", "response": {"output": "(no tool output)"}}})
    );
    assert_eq!(
        tool_parts[3],
        json!({"inlineData": {"mimeType": "image/png", "data": "Zml4dHVyZQ=="}})
    );
    for fr in &tool_parts[..3] {
        assert!(fr["functionResponse"].get("id").is_none(), "{fr}");
    }
    assert_eq!(
        contents[3],
        json!({"role": "user", "parts": [{"text": "Summarize."}]})
    );
    insta::assert_json_snapshot!("gemini_parallel_tools", body);

    let mut img_only_err = gemini_request();
    img_only_err.messages.extend([
        message(Role::Assistant, vec![call("call_err", "broken.png")]),
        message(
            Role::Tool,
            vec![tool_result("call_err", vec![image()], true)],
        ),
    ]);
    let body = crate::gemini::request::encode(&img_only_err, model).unwrap();
    assert_eq!(
        body["contents"][2],
        json!({
            "role": "user",
            "parts": [
                {"functionResponse": {"name": "read", "response": {"error": "(see attached image)"}}},
                {"inlineData": {"mimeType": "image/png", "data": "Zml4dHVyZQ=="}}
            ]
        })
    );

    model.images = false;
    let err = crate::gemini::request::encode(&img_only_err, model).unwrap_err();
    assert_eq!(err.kind, ErrorKind::InvalidRequest);
}

#[test]
fn thinking_config_covers_budget_adaptive_mappings_and_refit() {
    let mut cfg = gemini_config(None);
    let model = &mut cfg.models[0];
    model.max_output = 32_000;

    let body = crate::gemini::request::encode(&gemini_request(), model).unwrap();
    assert!(body["generationConfig"].get("thinkingConfig").is_none());

    for (level, expected_budget) in [
        (ReasoningLevel::Minimal, 1024),
        (ReasoningLevel::Low, 2048),
        (ReasoningLevel::Medium, 8192),
        (ReasoningLevel::High, 16384),
        (ReasoningLevel::Xhigh, 16384),
        (ReasoningLevel::Max, 16384),
    ] {
        let mut req = gemini_request();
        req.reasoning = Some(level);
        let body = crate::gemini::request::encode(&req, model).unwrap();
        assert_eq!(
            body["generationConfig"]["thinkingConfig"],
            json!({"includeThoughts": true, "thinkingBudget": expected_budget})
        );
    }

    let mut capped = gemini_request();
    capped.reasoning = Some(ReasoningLevel::Low);
    capped.max_output = Some(2048);
    let body = crate::gemini::request::encode(&capped, model).unwrap();
    assert_eq!(body["generationConfig"]["maxOutputTokens"], 4096);
    assert_eq!(
        body["generationConfig"]["thinkingConfig"],
        json!({"includeThoughts": true, "thinkingBudget": 2048})
    );

    model.context_window = 6000;
    model.max_output = 4096;
    let mut edge = gemini_request();
    edge.messages = vec![message(Role::User, vec![text("1234567")])];
    edge.reasoning = Some(ReasoningLevel::High);
    let body = crate::gemini::request::encode(&edge, model).unwrap();
    assert_eq!(body["generationConfig"]["maxOutputTokens"], 1902);
    assert_eq!(
        body["generationConfig"]["thinkingConfig"]["thinkingBudget"],
        878
    );

    model.context_window = 1_000_000;
    model.max_output = 65_536;
    model.thinking_levels = Some(BTreeMap::from([
        (L::Off, V::Wire("0".into())),
        (L::Low, V::Wire("4096".into())),
        (L::Medium, V::Unsupported(UnsupportedLevel)),
        (L::High, V::Wire("not-a-number".into())),
    ]));
    let off_body = crate::gemini::request::encode(&gemini_request(), model).unwrap();
    assert_eq!(
        off_body["generationConfig"]["thinkingConfig"],
        json!({"includeThoughts": false, "thinkingBudget": 0})
    );

    let mut custom_low = gemini_request();
    custom_low.reasoning = Some(ReasoningLevel::Low);
    assert_eq!(
        crate::gemini::request::encode(&custom_low, model).unwrap()["generationConfig"]["thinkingConfig"],
        json!({"includeThoughts": true, "thinkingBudget": 4096})
    );

    let mut unsupported = gemini_request();
    unsupported.reasoning = Some(ReasoningLevel::Medium);
    assert_eq!(
        crate::gemini::request::encode(&unsupported, model)
            .unwrap_err()
            .kind,
        ErrorKind::InvalidRequest
    );

    let mut bad_budget = gemini_request();
    bad_budget.reasoning = Some(ReasoningLevel::High);
    assert_eq!(
        crate::gemini::request::encode(&bad_budget, model)
            .unwrap_err()
            .kind,
        ErrorKind::InvalidRequest
    );

    model.thinking = Thinking::Adaptive;
    model.thinking_levels = None;
    assert!(
        crate::gemini::request::encode(&gemini_request(), model).unwrap()["generationConfig"]
            .get("thinkingConfig")
            .is_none()
    );
    for (level, expected_level) in [
        (ReasoningLevel::Minimal, "MINIMAL"),
        (ReasoningLevel::Low, "LOW"),
        (ReasoningLevel::Medium, "MEDIUM"),
        (ReasoningLevel::High, "HIGH"),
        (ReasoningLevel::Xhigh, "HIGH"),
        (ReasoningLevel::Max, "HIGH"),
    ] {
        let mut req = gemini_request();
        req.reasoning = Some(level);
        assert_eq!(
            crate::gemini::request::encode(&req, model).unwrap()["generationConfig"]["thinkingConfig"],
            json!({"includeThoughts": true, "thinkingLevel": expected_level})
        );
    }

    model.thinking_levels = Some(BTreeMap::from([
        (L::Off, V::Wire("low".into())),
        (L::Xhigh, V::Wire("xhigh".into())),
        (L::Max, V::Wire("  ".into())),
    ]));
    assert_eq!(
        crate::gemini::request::encode(&gemini_request(), model).unwrap()["generationConfig"]["thinkingConfig"],
        json!({"includeThoughts": false, "thinkingLevel": "LOW"})
    );
    let mut xhigh = gemini_request();
    xhigh.reasoning = Some(ReasoningLevel::Xhigh);
    assert_eq!(
        crate::gemini::request::encode(&xhigh, model).unwrap()["generationConfig"]["thinkingConfig"],
        json!({"includeThoughts": true, "thinkingLevel": "XHIGH"})
    );
    let mut blank_wire = gemini_request();
    blank_wire.reasoning = Some(ReasoningLevel::Max);
    assert_eq!(
        crate::gemini::request::encode(&blank_wire, model)
            .unwrap_err()
            .kind,
        ErrorKind::InvalidRequest
    );

    model.reasoning = false;
    let mut req = gemini_request();
    req.reasoning = Some(ReasoningLevel::Low);
    assert_eq!(
        crate::gemini::request::encode(&req, model)
            .unwrap_err()
            .kind,
        ErrorKind::InvalidRequest
    );
    assert!(
        crate::gemini::request::encode(&gemini_request(), model).unwrap()["generationConfig"]
            .get("thinkingConfig")
            .is_none()
    );
}

#[test]
fn thought_signature_round_trips_on_thinking_text_and_parallel_tool_calls() {
    let model = &gemini_config(None).models[0];
    let mut req = gemini_request();
    req.tools = vec![tool("read")];
    req.messages.extend([
        message(
            Role::Assistant,
            vec![
                Content::Thinking {
                    text: "Plan first.".into(),
                    redacted: false,
                    opaque: Some(OpaqueData("sig_thought".into())),
                },
                Content::Thinking {
                    text: String::new(),
                    redacted: false,
                    opaque: Some(OpaqueData("sig_empty_thought".into())),
                },
                Content::Thinking {
                    text: "   ".into(),
                    redacted: false,
                    opaque: None,
                },
                Content::ToolCall(ToolCall {
                    id: "call_1".into(),
                    name: "read".into(),
                    arguments: json!({"path": "a.txt"}),
                    opaque: Some(OpaqueData("sig_call_1".into())),
                }),
                Content::ToolCall(ToolCall {
                    id: "call_2".into(),
                    name: "read".into(),
                    arguments: json!({"path": "b.txt"}),
                    opaque: None,
                }),
            ],
        ),
        message(
            Role::Tool,
            vec![
                tool_result("call_1", vec![text("alpha")], false),
                tool_result("call_2", vec![text("beta")], false),
            ],
        ),
        message(
            Role::Assistant,
            vec![
                Content::Text {
                    text: "Done.".into(),
                    opaque: Some(OpaqueData("sig_text".into())),
                },
                Content::Text {
                    text: String::new(),
                    opaque: Some(OpaqueData("sig_empty_text".into())),
                },
            ],
        ),
        message(Role::User, vec![text("Next")]),
    ]);

    let body = crate::gemini::request::encode(&req, model).unwrap();
    assert_eq!(
        body["contents"][1],
        json!({
            "role": "model",
            "parts": [
                {"thought": true, "text": "Plan first.", "thoughtSignature": "sig_thought"},
                {"thought": true, "text": "", "thoughtSignature": "sig_empty_thought"},
                {"functionCall": {"name": "read", "args": {"path": "a.txt"}}, "thoughtSignature": "sig_call_1"},
                {"functionCall": {"name": "read", "args": {"path": "b.txt"}}}
            ]
        })
    );
    assert_eq!(
        body["contents"][3],
        json!({
            "role": "model",
            "parts": [
                {"text": "Done.", "thoughtSignature": "sig_text"},
                {"text": "", "thoughtSignature": "sig_empty_text"}
            ]
        })
    );
    insta::assert_json_snapshot!("gemini_thought_signature_replay", body);

    for bad_assistant in [
        vec![Content::Thinking {
            text: "x".into(),
            redacted: true,
            opaque: Some(OpaqueData("redacted".into())),
        }],
        vec![Content::Thinking {
            text: "x".into(),
            redacted: false,
            opaque: Some(OpaqueData(String::new())),
        }],
        vec![Content::Text {
            text: "x".into(),
            opaque: Some(OpaqueData("   ".into())),
        }],
        vec![Content::ToolCall(ToolCall {
            id: "c1".into(),
            name: "read".into(),
            arguments: json!({"path": "a"}),
            opaque: Some(OpaqueData(String::new())),
        })],
    ] {
        let mut bad = gemini_request();
        bad.messages.push(message(Role::Assistant, bad_assistant));
        assert_eq!(
            crate::gemini::request::encode(&bad, model)
                .unwrap_err()
                .kind,
            ErrorKind::InvalidRequest
        );
    }
}

#[test]
fn invalid_requests_are_rejected() {
    let model = &gemini_config(None).models[0];
    let mut cases = Vec::new();

    let mut zero_max = gemini_request();
    zero_max.max_output = Some(0);
    cases.push(zero_max);

    let mut over_max = gemini_request();
    over_max.max_output = Some(model.max_output + 1);
    cases.push(over_max);

    let mut empty_msgs = gemini_request();
    empty_msgs.messages.clear();
    cases.push(empty_msgs);

    let mut system_only = gemini_request();
    system_only.messages = vec![message(Role::System, vec![text("only system")])];
    cases.push(system_only);

    let mut opaque_msg = gemini_request();
    opaque_msg.messages[0].opaque = Some(OpaqueData("meta".into()));
    cases.push(opaque_msg);

    let mut system_image = gemini_request();
    system_image
        .messages
        .insert(0, message(Role::System, vec![image()]));
    cases.push(system_image);

    let mut user_opaque = gemini_request();
    user_opaque.messages[0].content = vec![Content::Text {
        text: "hi".into(),
        opaque: Some(OpaqueData("sig".into())),
    }];
    cases.push(user_opaque);

    let mut unresolved_end = gemini_request();
    unresolved_end
        .messages
        .push(message(Role::Assistant, vec![call("c1", "a")]));
    cases.push(unresolved_end);

    let mut unresolved_mid = gemini_request();
    unresolved_mid.messages.extend([
        message(Role::Assistant, vec![call("c1", "a"), call("c2", "b")]),
        message(Role::Tool, vec![tool_result("c1", vec![text("ok")], false)]),
        message(Role::User, vec![text("skipped c2")]),
    ]);
    cases.push(unresolved_mid);

    let mut orphan_tool = gemini_request();
    orphan_tool.messages.push(message(
        Role::Tool,
        vec![tool_result("missing", vec![text("ok")], false)],
    ));
    cases.push(orphan_tool);

    let mut dup_call_id = gemini_request();
    dup_call_id.messages.extend([
        message(Role::Assistant, vec![call("c1", "a")]),
        message(Role::Tool, vec![tool_result("c1", vec![text("ok")], false)]),
        message(Role::Assistant, vec![call("c1", "b")]),
        message(Role::Tool, vec![tool_result("c1", vec![text("ok")], false)]),
    ]);
    cases.push(dup_call_id);

    let mut non_object_args = gemini_request();
    non_object_args.messages.push(message(
        Role::Assistant,
        vec![Content::ToolCall(ToolCall {
            id: "c1".into(),
            name: "read".into(),
            arguments: json!(["not", "object"]),
            opaque: None,
        })],
    ));
    cases.push(non_object_args);

    let mut non_result_in_tool = gemini_request();
    non_result_in_tool
        .messages
        .push(message(Role::Tool, vec![text("wrong")]));
    cases.push(non_result_in_tool);

    let mut opaque_in_tool_result = gemini_request();
    opaque_in_tool_result.messages.extend([
        message(Role::Assistant, vec![call("c1", "a")]),
        message(
            Role::Tool,
            vec![tool_result(
                "c1",
                vec![Content::Text {
                    text: "ok".into(),
                    opaque: Some(OpaqueData("sig".into())),
                }],
                false,
            )],
        ),
    ]);
    cases.push(opaque_in_tool_result);

    let mut dup_tools = gemini_request();
    dup_tools.tools = vec![tool("read"), tool("read")];
    cases.push(dup_tools);

    let mut bad_tool_schema = gemini_request();
    bad_tool_schema.tools = vec![ToolSpec {
        name: "bad".into(),
        description: "desc".into(),
        input_schema: json!("not-object"),
    }];
    cases.push(bad_tool_schema);

    for (index, case) in cases.into_iter().enumerate() {
        let err = crate::gemini::request::encode(&case, model)
            .err()
            .unwrap_or_else(|| panic!("case {index} should have failed"));
        assert_eq!(err.kind, ErrorKind::InvalidRequest, "case {index}");
    }
}

#[test]
fn from_config_wires_google_gemini_metadata_and_cost() {
    let mut cfg = gemini_config(None);
    cfg.api_key = Some(ApiKey("fixture-key".into()));
    cfg.models[0].prices = Some(ModelPrices {
        input: 2.0,
        output: 10.0,
        cache_read: 0.2,
        cache_write: 2.5,
    });
    let provider = crate::from_config("google", &cfg, &Default::default()).unwrap();
    let id = ModelId("google/gemini-2.5-pro".into());
    assert_eq!(provider.models(), vec![id.clone()]);
    let caps = provider.capabilities(&id);
    assert_eq!(caps.context_window, 1_000_000);
    assert_eq!(caps.max_output, 65_536);
    assert!(caps.reasoning);
    assert!(caps.images);
    assert!(provider.error_tool_images());
    assert!(!provider.warm_cache_preserves_thinking(&id));
    assert_eq!(
        provider.prompt_cache_ttl(&id, false),
        Some(Duration::from_secs(300))
    );
    assert_eq!(
        provider.cost_nano_usd(
            &id,
            Usage {
                input: 100,
                output: 20,
                cache_read: 50,
                cache_write: 0,
                ..Default::default()
            }
        ),
        Some(410_000)
    );

    #[cfg(feature = "testing")]
    {
        let test_provider = crate::testing::provider("google", &cfg).unwrap();
        assert_eq!(test_provider.models(), vec![id]);
    }
}
