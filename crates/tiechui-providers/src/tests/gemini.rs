use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use tiechui_config::{
    ApiKey, CacheRetention, ModelPrices, ThinkingLevel as L, ThinkingLevelValue as V,
    UnsupportedLevel,
};
use tiechui_model::{OpaqueData, StopReason, ToolResult, Usage};
use wiremock::matchers::query_param;

use super::*;
use crate::ErrorKind;
use crate::gemini::{AuthKind, Endpoint, Gemini};

pub(super) const PLAIN: &str = include_str!("../../tests/fixtures/gemini/plain_text.sse");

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
            "https://gateway.example/v1beta1",
            "https://gateway.example/v1beta1/models/gemini-2.5-pro:streamGenerateContent?alt=sse",
            "https://gateway.example/v1beta1/models?pageSize=1000",
            AuthKind::ApiKey,
        ),
        (
            "https://us-central1-aiplatform.googleapis.com/v1beta1",
            "https://us-central1-aiplatform.googleapis.com/v1beta1/models/gemini-2.5-pro:streamGenerateContent?alt=sse",
            "https://us-central1-aiplatform.googleapis.com/v1beta1/publishers/google/models?pageSize=1000",
            AuthKind::Bearer,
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
            "https://us-central1-aiplatform.googleapis.com/v1beta1/publishers/google/models?pageSize=1000",
            AuthKind::Bearer,
        ),
        (
            "https://aiplatform.googleapis.com/v1beta1/projects/demo/locations/global/publishers/google/",
            "https://aiplatform.googleapis.com/v1beta1/projects/demo/locations/global/publishers/google/models/gemini-2.5-pro:streamGenerateContent?alt=sse",
            "https://aiplatform.googleapis.com/v1beta1/publishers/google/models?pageSize=1000",
            AuthKind::Bearer,
        ),
        (
            "https://aiplatform.googleapis.com/v1/projects/demo/locations/global/publishers/google",
            "https://aiplatform.googleapis.com/v1/projects/demo/locations/global/publishers/google/models/gemini-2.5-pro:streamGenerateContent?alt=sse",
            "https://aiplatform.googleapis.com/v1beta1/publishers/google/models?pageSize=1000",
            AuthKind::Bearer,
        ),
        (
            "https://aiplatform.googleapis.com/v1/publishers/google",
            "https://aiplatform.googleapis.com/v1/publishers/google/models/gemini-2.5-pro:streamGenerateContent?alt=sse",
            "https://aiplatform.googleapis.com/v1beta1/publishers/google/models?pageSize=1000",
            AuthKind::ApiKey,
        ),
        (
            "https://aiplatform.googleapis.com/v1beta1/publishers/google",
            "https://aiplatform.googleapis.com/v1beta1/publishers/google/models/gemini-2.5-pro:streamGenerateContent?alt=sse",
            "https://aiplatform.googleapis.com/v1beta1/publishers/google/models?pageSize=1000",
            AuthKind::ApiKey,
        ),
        (
            "https://custom.aiplatform.googleapis.com/v1",
            "https://custom.aiplatform.googleapis.com/v1/models/gemini-2.5-pro:streamGenerateContent?alt=sse",
            "https://custom.aiplatform.googleapis.com/v1beta1/publishers/google/models?pageSize=1000",
            AuthKind::Bearer,
        ),
        (
            "https://proxy.example/vertex/v1/projects/p/locations/l/publishers/google",
            "https://proxy.example/vertex/v1/projects/p/locations/l/publishers/google/models/gemini-2.5-pro:streamGenerateContent?alt=sse",
            "https://proxy.example/vertex/v1beta1/publishers/google/models?pageSize=1000",
            AuthKind::Bearer,
        ),
        (
            "https://proxy.example/vertex/v1/publishers/google",
            "https://proxy.example/vertex/v1/publishers/google/models/gemini-2.5-pro:streamGenerateContent?alt=sse",
            "https://proxy.example/vertex/v1beta1/publishers/google/models?pageSize=1000",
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

    let exact_express = Endpoint::parse(Some(
        "https://aiplatform.googleapis.com/v1/publishers/google/models/gemini-2.5-pro:streamGenerateContent?alt=sse#",
    ))
    .unwrap();
    assert_eq!(exact_express.auth(), AuthKind::ApiKey);
    assert_eq!(
        exact_express.stream_url("gemini-2.5-pro").unwrap().as_str(),
        "https://aiplatform.googleapis.com/v1/publishers/google/models/gemini-2.5-pro:streamGenerateContent?alt=sse"
    );
    assert_eq!(
        exact_express.models_url().unwrap().as_str(),
        "https://aiplatform.googleapis.com/v1beta1/publishers/google/models?pageSize=1000"
    );

    let exact_vertex = Endpoint::parse(Some(
        "https://us-central1-aiplatform.googleapis.com/v1/projects/demo/locations/us-central1/publishers/google/models/gemini-2.5-pro:streamGenerateContent?alt=sse#",
    ))
    .unwrap();
    assert_eq!(exact_vertex.auth(), AuthKind::Bearer);
    assert_eq!(
        exact_vertex.models_url().unwrap().as_str(),
        "https://us-central1-aiplatform.googleapis.com/v1beta1/publishers/google/models?pageSize=1000"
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
        "https://gateway.example/v1beta/models/%2e%2e:streamGenerateContent#",
        "https://gateway.example/v1beta/models/gemini:evil:streamGenerateContent#",
        "https://gateway.example/v1beta/models/:streamGenerateContent#",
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
        "models/a/b",
        "tunedModels/a/b",
        "other/gemini-2.5-pro",
        "%2e%2e",
        "%2f",
        "..%2fadmin",
        "models/%2e%2e/secret",
        "models/%2e%2e",
        "gemini:evil",
        "models/gemini:evil",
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

    let express = gemini_provider(Some(
        "https://aiplatform.googleapis.com/v1/publishers/google",
    ));
    let req = express
        .build_stream_request("gemini-2.5-pro", &body)
        .unwrap()
        .build()
        .unwrap();
    let express_key = req.headers().get("x-goog-api-key").unwrap();
    assert_eq!(express_key, "fixture-key");
    assert!(express_key.is_sensitive());
    assert!(req.headers().get("authorization").is_none());

    let express_exact = gemini_provider(Some(
        "https://aiplatform.googleapis.com/v1/publishers/google/models/gemini-2.5-pro:streamGenerateContent?alt=sse#",
    ));
    let req = express_exact
        .build_stream_request("gemini-2.5-pro", &body)
        .unwrap()
        .build()
        .unwrap();
    assert_eq!(req.headers().get("x-goog-api-key").unwrap(), "fixture-key");
    assert!(req.headers().get("authorization").is_none());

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

#[test]
fn exact_hash_endpoint_enforces_bound_model_and_single_model_limit() {
    let bound_url =
        "https://gateway.example/v1beta/models/gemini-2.5-pro:streamGenerateContent?alt=sse#";
    let ep = Endpoint::parse(Some(bound_url)).unwrap();
    assert!(ep.is_exact());
    assert_eq!(ep.bound_model(), Some("gemini-2.5-pro"));
    assert!(ep.stream_url("gemini-2.5-pro").is_ok());
    assert!(ep.stream_url("models/gemini-2.5-pro").is_ok());
    assert_eq!(
        ep.stream_url("gemini-2.5-flash").unwrap_err().kind,
        ErrorKind::InvalidRequest
    );

    let mut wrong_model = gemini_config(Some(bound_url));
    wrong_model.models[0].id = "gemini-2.5-flash".into();
    let client = crate::client_builder().no_proxy().build().unwrap();
    assert_eq!(
        Gemini::new("google", &wrong_model, "fixture-key", client)
            .err()
            .unwrap()
            .kind,
        ErrorKind::InvalidRequest
    );

    let mut prefixed_same = gemini_config(Some(bound_url));
    prefixed_same.models[0].id = "models/gemini-2.5-pro".into();
    let client = crate::client_builder().no_proxy().build().unwrap();
    assert!(Gemini::new("google", &prefixed_same, "fixture-key", client).is_ok());

    let tuned_url =
        "https://gateway.example/v1beta/tunedModels/custom-1:streamGenerateContent?alt=sse#";
    let tuned_ep = Endpoint::parse(Some(tuned_url)).unwrap();
    assert!(tuned_ep.is_exact());
    assert_eq!(tuned_ep.bound_model(), Some("tunedModels/custom-1"));
    assert!(tuned_ep.stream_url("tunedModels/custom-1").is_ok());
    assert_eq!(
        tuned_ep.stream_url("custom-1").unwrap_err().kind,
        ErrorKind::InvalidRequest
    );

    let opaque_url = "https://gateway.example/custom/stream#";
    let opaque_ep = Endpoint::parse(Some(opaque_url)).unwrap();
    assert!(opaque_ep.is_exact());
    assert_eq!(opaque_ep.bound_model(), None);
    let one_model = gemini_config(Some(opaque_url));
    let client = crate::client_builder().no_proxy().build().unwrap();
    assert!(Gemini::new("google", &one_model, "fixture-key", client).is_ok());

    let mut two_models = gemini_config(Some(opaque_url));
    let mut second = two_models.models[0].clone();
    second.id = "gemini-2.5-flash".into();
    two_models.models.push(second);
    let client = crate::client_builder().no_proxy().build().unwrap();
    assert_eq!(
        Gemini::new("google", &two_models, "fixture-key", client)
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
        .and(path("/v1beta1/publishers/google/models"))
        .and(query_param("pageSize", "1000"))
        .and(header("authorization", "Bearer fixture-key"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "publisherModels": [
                {"name": "publishers/google/models/gemini-3-pro"},
                {"name": "publishers/google/models/gemini-2.5-pro"},
                {"name": "publishers/google/models/"}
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
        ["gemini-2.5-pro"]
    );
    assert_eq!(
        list("/denied/v1beta/models/gemini-2.5-pro:streamGenerateContent?alt=sse#")
            .await
            .unwrap_err()
            .kind,
        ErrorKind::Auth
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

fn query_page_token(req: &wiremock::Request) -> Option<String> {
    req.url
        .query_pairs()
        .find_map(|(k, v)| (k == "pageToken").then(|| v.into_owned()))
}

#[tokio::test]
async fn list_models_paginates_next_page_token_for_studio_and_vertex() {
    let server = MockServer::start().await;
    let studio_page = AtomicUsize::new(0);
    Mock::given(method("GET"))
        .and(path("/studio/v1beta/models"))
        .and(query_param("pageSize", "1000"))
        .and(header("x-goog-api-key", "fixture-key"))
        .respond_with(move |req: &wiremock::Request| {
            let page = studio_page.fetch_add(1, Ordering::SeqCst);
            match (page, query_page_token(req).as_deref()) {
                (0, None) => ResponseTemplate::new(200).set_body_json(json!({
                    "models": [{"name": "models/gemini-3-flash"}, {"name": "models/gemini-2.5-pro"}],
                    "nextPageToken": "tok+2/a=b&c"
                })),
                (1, Some("tok+2/a=b&c")) => ResponseTemplate::new(200).set_body_json(json!({
                    "models": [{"name": "models/gemini-2.5-flash"}, {"name": "models/gemini-2.5-pro"}],
                    "nextPageToken": "tok_3"
                })),
                (2, Some("tok_3")) => ResponseTemplate::new(200).set_body_json(json!({
                    "models": [{"name": "models/gemini-4-argon"}]
                })),
                other => panic!("unexpected studio page request: {other:?}"),
            }
        })
        .expect(3)
        .mount(&server)
        .await;

    let vertex_page = AtomicUsize::new(0);
    Mock::given(method("GET"))
        .and(path("/vertex/v1beta1/publishers/google/models"))
        .and(query_param("pageSize", "1000"))
        .and(header("authorization", "Bearer fixture-key"))
        .respond_with(move |req: &wiremock::Request| {
            let page = vertex_page.fetch_add(1, Ordering::SeqCst);
            match (page, query_page_token(req).as_deref()) {
                (0, None) => ResponseTemplate::new(200).set_body_json(json!({
                    "publisherModels": [{"name": "publishers/google/models/gemini-4-pro"}],
                    "nextPageToken": "v_page_2"
                })),
                (1, Some("v_page_2")) => ResponseTemplate::new(200).set_body_json(json!({
                    "publisherModels": [
                        {"name": "publishers/google/models/gemini-2.5-pro"},
                        {"name": "publishers/google/models/gemini-4-pro"}
                    ]
                })),
                other => panic!("unexpected vertex page request: {other:?}"),
            }
        })
        .expect(2)
        .mount(&server)
        .await;

    let mut studio_cfg = gemini_config(Some(&format!("{}/studio", server.uri())));
    studio_cfg.api_key = Some(ApiKey("fixture-key".into()));
    studio_cfg.models.clear();
    assert_eq!(
        crate::list_models(&studio_cfg, &Default::default(), &CancellationToken::new())
            .await
            .unwrap(),
        [
            "gemini-2.5-flash",
            "gemini-2.5-pro",
            "gemini-3-flash",
            "gemini-4-argon"
        ]
    );

    let mut vertex_cfg = gemini_config(Some(&format!(
        "{}/vertex/v1/projects/demo/locations/us-central1/publishers/google",
        server.uri()
    )));
    vertex_cfg.api_key = Some(ApiKey("fixture-key".into()));
    vertex_cfg.models.clear();
    assert_eq!(
        crate::list_models(&vertex_cfg, &Default::default(), &CancellationToken::new())
            .await
            .unwrap(),
        ["gemini-2.5-pro", "gemini-4-pro"]
    );

    let loop_server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1beta/models"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "models": [{"name": "models/gemini-2.5-flash"}],
            "nextPageToken": "repeat_forever"
        })))
        .expect(2)
        .mount(&loop_server)
        .await;
    let mut loop_cfg = gemini_config(Some(&loop_server.uri()));
    loop_cfg.api_key = Some(ApiKey("fixture-key".into()));
    loop_cfg.models.clear();
    assert_eq!(
        crate::list_models(&loop_cfg, &Default::default(), &CancellationToken::new())
            .await
            .unwrap(),
        ["gemini-2.5-flash"]
    );

    let cancel_server = MockServer::start().await;
    let cancel = CancellationToken::new();
    let cancel_in_mock = cancel.clone();
    Mock::given(method("GET"))
        .and(path("/v1beta/models"))
        .respond_with(move |_: &wiremock::Request| {
            cancel_in_mock.cancel();
            ResponseTemplate::new(200).set_body_json(json!({
                "models": [{"name": "models/gemini-2.5-flash"}],
                "nextPageToken": "page_2"
            }))
        })
        .expect(1)
        .mount(&cancel_server)
        .await;
    let mut cancel_cfg = gemini_config(Some(&cancel_server.uri()));
    cancel_cfg.api_key = Some(ApiKey("fixture-key".into()));
    cancel_cfg.models.clear();
    assert_eq!(
        crate::list_models(&cancel_cfg, &Default::default(), &cancel)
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
    model.id = "gemini-2.5-flash".into();
    let mut req = gemini_request();
    req.model = ModelId("google/gemini-2.5-flash".into());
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
    assert_eq!(
        body["generationConfig"],
        json!({
            "maxOutputTokens": 2048,
            "thinkingConfig": {"includeThoughts": false, "thinkingBudget": 0}
        })
    );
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

    for pro_id in [
        "gemini-2.5-pro",
        "models/gemini-2.5-pro",
        "gemini-2.5-pro-preview-05-06",
    ] {
        model.id = pro_id.into();
        let pro_off_body = crate::gemini::request::encode(&gemini_request(), model).unwrap();
        assert!(
            pro_off_body["generationConfig"]
                .get("thinkingConfig")
                .is_none(),
            "{pro_id} must omit thinkingConfig on unmapped off"
        );
    }

    model.id = "gemini-2.5-flash".into();
    let body = crate::gemini::request::encode(&gemini_request(), model).unwrap();
    assert_eq!(
        body["generationConfig"]["thinkingConfig"],
        json!({"includeThoughts": false, "thinkingBudget": 0})
    );

    model.thinking_levels = Some(BTreeMap::from([(L::Off, V::Unsupported(UnsupportedLevel))]));
    let always_on_body = crate::gemini::request::encode(&gemini_request(), model).unwrap();
    assert!(
        always_on_body["generationConfig"]
            .get("thinkingConfig")
            .is_none()
    );
    model.thinking_levels = None;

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
        (L::Off, V::Wire("minimal".into())),
        (L::Xhigh, V::Wire("xhigh".into())),
        (L::Max, V::Wire("  ".into())),
    ]));
    assert_eq!(
        crate::gemini::request::encode(&gemini_request(), model).unwrap()["generationConfig"]["thinkingConfig"],
        json!({"includeThoughts": false, "thinkingLevel": "MINIMAL"})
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
fn gemini_wire_defaults_cover_v4_v3_v25_and_leave_other_wires_unchanged() {
    use ReasoningLevel as R;

    let argon = crate::model_preset("gemini-4-argon").unwrap();
    let argon_gem = argon.to_model_config_for_wire("gemini-4-argon", Wire::GoogleGemini);
    assert_eq!(argon_gem.thinking, Thinking::Adaptive);
    assert_eq!(
        crate::offered(&argon_gem),
        [
            None,
            Some(R::Minimal),
            Some(R::Low),
            Some(R::Medium),
            Some(R::High),
        ]
    );
    for other_wire in [
        Wire::AnthropicMessages,
        Wire::OpenaiCompletions,
        Wire::OpenaiResponses,
    ] {
        assert_eq!(
            argon.to_model_config_for_wire("gemini-4-argon", other_wire),
            argon.to_model_config("gemini-4-argon"),
            "{other_wire:?} must stay unchanged"
        );
    }

    for g3_pro in [
        "gemini-3-pro",
        "gemini-3.1-pro",
        "gemini-3.5-pro",
        "models/gemini-3.1-pro-preview",
    ] {
        let preset = crate::model_preset(g3_pro).unwrap();
        let cfg = preset.to_model_config_for_wire(g3_pro, Wire::GoogleGemini);
        assert_eq!(cfg.thinking, Thinking::Adaptive, "{g3_pro}");
        assert_eq!(
            crate::offered(&cfg),
            [Some(R::Low), Some(R::Medium), Some(R::High)],
            "{g3_pro}"
        );
        assert_eq!(
            preset.to_model_config_for_wire(g3_pro, Wire::OpenaiCompletions),
            preset.to_model_config(g3_pro),
            "{g3_pro} on OpenAI must stay unchanged"
        );
    }

    let g3_flash = crate::model_preset("gemini-3-flash")
        .unwrap()
        .to_model_config_for_wire("gemini-3-flash", Wire::GoogleGemini);
    assert_eq!(g3_flash.thinking, Thinking::Adaptive);
    assert_eq!(
        crate::offered(&g3_flash),
        [
            None,
            Some(R::Minimal),
            Some(R::Low),
            Some(R::Medium),
            Some(R::High),
        ]
    );

    let g25_pro = crate::model_preset("gemini-2.5-pro")
        .unwrap()
        .to_model_config_for_wire("gemini-2.5-pro", Wire::GoogleGemini);
    assert_eq!(g25_pro.thinking, Thinking::Budget);
    assert_eq!(
        crate::offered(&g25_pro),
        [Some(R::Low), Some(R::Medium), Some(R::High)]
    );

    let g25_flash = crate::model_preset("gemini-2.5-flash")
        .unwrap()
        .to_model_config_for_wire("gemini-2.5-flash", Wire::GoogleGemini);
    assert_eq!(g25_flash.thinking, Thinking::Budget);
    assert!(crate::offered(&g25_flash).contains(&None));

    assert_eq!(
        crate::default_thinking_for_wire("gemini-4-custom", Wire::GoogleGemini),
        Thinking::Adaptive
    );
    assert_eq!(
        crate::default_thinking_for_wire("google/gemini-3-pro-exp", Wire::GoogleGemini),
        Thinking::Adaptive
    );
    assert_eq!(
        crate::default_thinking_for_wire("gemini-2.5-pro-custom", Wire::GoogleGemini),
        Thinking::Budget
    );
    assert_eq!(
        crate::default_thinking_for_wire("gemini-4-custom", Wire::OpenaiCompletions),
        Thinking::Budget
    );

    let mut manual_25_pro = gemini_config(None).models.remove(0);
    manual_25_pro.id = "gemini-2.5-pro-custom".into();
    manual_25_pro.thinking_levels = None;
    crate::apply_wire_defaults(&mut manual_25_pro, Wire::GoogleGemini);
    assert_eq!(manual_25_pro.thinking, Thinking::Budget);
    assert_eq!(
        crate::offered(&manual_25_pro),
        [Some(R::Low), Some(R::Medium), Some(R::High)]
    );

    let mut bound_cfg = gemini_config(Some(
        "https://gateway.example/v1beta/models/gemini-2.5-pro:streamGenerateContent?alt=sse#",
    ));
    assert_eq!(
        crate::bound_exact_model(&bound_cfg).as_deref(),
        Some("gemini-2.5-pro")
    );
    bound_cfg.wire = Wire::OpenaiCompletions;
    assert_eq!(crate::bound_exact_model(&bound_cfg), None);
    let opaque_cfg = gemini_config(Some("https://gateway.example/custom/stream#"));
    assert_eq!(crate::bound_exact_model(&opaque_cfg), None);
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

async fn collect_sse(fixture: &str, req: ModelRequest) -> Vec<Result<StreamEvent, ProviderError>> {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1beta/models/gemini-2.5-pro:streamGenerateContent"))
        .and(query_param("alt", "sse"))
        .and(header("x-goog-api-key", "fixture-key"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(fixture, "text/event-stream"))
        .expect(1)
        .mount(&server)
        .await;
    gemini_provider(Some(&server.uri()))
        .stream(req, CancellationToken::new())
        .await
        .unwrap()
        .collect()
        .await
}

fn sse_data(value: Value) -> String {
    format!("data: {value}\n\n")
}

#[tokio::test]
async fn plain_text_stream_and_usage_metadata() {
    let events = collect_sse(PLAIN, gemini_request()).await;
    let expected_usage = Usage {
        partial: false,
        input: 7,
        output: 2,
        cache_read: 11,
        ..Usage::default()
    };
    assert_eq!(
        events,
        vec![
            Ok(StreamEvent::TextDelta {
                index: 0,
                delta: "Hello".into(),
            }),
            Ok(StreamEvent::Usage {
                usage: expected_usage,
            }),
            Ok(StreamEvent::TextDelta {
                index: 0,
                delta: "!".into(),
            }),
            Ok(StreamEvent::ContentComplete {
                index: 0,
                content: text("Hello!"),
            }),
            Ok(StreamEvent::Finish {
                reason: StopReason::EndTurn,
                usage: expected_usage,
            }),
        ]
    );

    let with_thoughts = format!(
        "{}{}",
        sse_data(json!({
            "candidates": [{"content": {"role": "model", "parts": [{"text": "Hi"}]}}]
        })),
        sse_data(json!({
            "candidates": [{"content": {"role": "model", "parts": [{"text": " there"}]}, "finishReason": "STOP"}],
            "usageMetadata": {
                "promptTokenCount": 120,
                "candidatesTokenCount": 30,
                "thoughtsTokenCount": 20,
                "cachedContentTokenCount": 40,
                "totalTokenCount": 170
            }
        }))
    );
    let events = collect_sse(&with_thoughts, gemini_request()).await;
    let Ok(StreamEvent::Finish {
        reason: StopReason::EndTurn,
        usage,
    }) = events.last().unwrap()
    else {
        panic!("{events:?}");
    };
    assert_eq!(
        *usage,
        Usage {
            partial: false,
            input: 80,
            output: 50,
            cache_read: 40,
            reasoning: 20,
            ..Usage::default()
        }
    );
}

#[tokio::test]
async fn thinking_text_and_parallel_function_calls_preserve_thought_signatures() {
    let stream = format!(
        "{}{}{}{}{}",
        sse_data(json!({
            "candidates": [{"content": {"role": "model", "parts": [{"text": "Step 1. ", "thought": true}]}}]
        })),
        sse_data(json!({
            "candidates": [{"content": {"role": "model", "parts": [{"text": "Step 2.", "thought": true, "thoughtSignature": "sig_think"}]}}]
        })),
        sse_data(json!({
            "candidates": [{"content": {"role": "model", "parts": [{"text": "Calling tools."}]}}]
        })),
        sse_data(json!({
            "candidates": [{"content": {"role": "model", "parts": [{"text": "", "thoughtSignature": "sig_text_tail"}]}}]
        })),
        sse_data(json!({
            "candidates": [{
                "content": {
                    "role": "model",
                    "parts": [
                        {"functionCall": {"name": "read", "args": {"path": "a.txt"}}, "thoughtSignature": "sig_fc1"},
                        {"functionCall": {"name": "ping"}}
                    ]
                },
                "finishReason": "STOP"
            }],
            "usageMetadata": {"promptTokenCount": 10, "candidatesTokenCount": 5}
        }))
    );

    let events = collect_sse(&stream, gemini_request()).await;
    assert_eq!(
        events,
        vec![
            Ok(StreamEvent::ThinkingDelta {
                index: 0,
                delta: "Step 1. ".into(),
            }),
            Ok(StreamEvent::ThinkingDelta {
                index: 0,
                delta: "Step 2.".into(),
            }),
            Ok(StreamEvent::ContentComplete {
                index: 0,
                content: Content::Thinking {
                    text: "Step 1. Step 2.".into(),
                    redacted: false,
                    opaque: Some(OpaqueData("sig_think".into())),
                },
            }),
            Ok(StreamEvent::TextDelta {
                index: 1,
                delta: "Calling tools.".into(),
            }),
            Ok(StreamEvent::Usage {
                usage: Usage {
                    input: 10,
                    output: 5,
                    ..Usage::default()
                },
            }),
            Ok(StreamEvent::ContentComplete {
                index: 1,
                content: Content::Text {
                    text: "Calling tools.".into(),
                    opaque: Some(OpaqueData("sig_text_tail".into())),
                },
            }),
            Ok(StreamEvent::ToolCallStart {
                index: 2,
                id: "call_gemini_1".into(),
                name: "read".into(),
            }),
            Ok(StreamEvent::ToolCallArgumentsDelta {
                index: 2,
                delta: r#"{"path":"a.txt"}"#.into(),
            }),
            Ok(StreamEvent::ContentComplete {
                index: 2,
                content: Content::ToolCall(ToolCall {
                    id: "call_gemini_1".into(),
                    name: "read".into(),
                    arguments: json!({"path": "a.txt"}),
                    opaque: Some(OpaqueData("sig_fc1".into())),
                }),
            }),
            Ok(StreamEvent::ToolCallStart {
                index: 3,
                id: "call_gemini_2".into(),
                name: "ping".into(),
            }),
            Ok(StreamEvent::ToolCallArgumentsDelta {
                index: 3,
                delta: "{}".into(),
            }),
            Ok(StreamEvent::ContentComplete {
                index: 3,
                content: Content::ToolCall(ToolCall {
                    id: "call_gemini_2".into(),
                    name: "ping".into(),
                    arguments: json!({}),
                    opaque: None,
                }),
            }),
            Ok(StreamEvent::Finish {
                reason: StopReason::ToolUse,
                usage: Usage {
                    input: 10,
                    output: 5,
                    ..Usage::default()
                },
            }),
        ]
    );

    let trailing_empty_sig = format!(
        "{}{}",
        sse_data(json!({
            "candidates": [{"content": {"role": "model", "parts": [{"text": "Think only", "thought": true}]}}]
        })),
        sse_data(json!({
            "candidates": [{
                "content": {"role": "model", "parts": [{"text": "", "thoughtSignature": "sig_empty_text"}]},
                "finishReason": "STOP"
            }],
            "usageMetadata": {"promptTokenCount": 5, "candidatesTokenCount": 1}
        }))
    );
    let events = collect_sse(&trailing_empty_sig, gemini_request()).await;
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, Ok(StreamEvent::TextDelta { .. }))),
        "{events:?}"
    );
    assert!(events.contains(&Ok(StreamEvent::ContentComplete {
        index: 1,
        content: Content::Text {
            text: String::new(),
            opaque: Some(OpaqueData("sig_empty_text".into())),
        },
    })));

    let signed_text_is_not_thinking = sse_data(json!({
        "candidates": [{
            "content": {"role": "model", "parts": [{"text": "Plain answer.", "thoughtSignature": "sig_plain"}]},
            "finishReason": "STOP"
        }],
        "usageMetadata": {"promptTokenCount": 4, "candidatesTokenCount": 2}
    }));
    let events = collect_sse(&signed_text_is_not_thinking, gemini_request()).await;
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, Ok(StreamEvent::ThinkingDelta { .. }))),
        "{events:?}"
    );
    assert!(events.contains(&Ok(StreamEvent::ContentComplete {
        index: 0,
        content: Content::Text {
            text: "Plain answer.".into(),
            opaque: Some(OpaqueData("sig_plain".into())),
        },
    })));
}

#[tokio::test]
async fn call_id_synthesis_avoids_collisions_across_turns_and_duplicates() {
    let mut req = gemini_request();
    req.messages.extend([
        message(
            Role::Assistant,
            vec![
                call("call_gemini_1", "a.txt"),
                call("call_gemini_2", "b.txt"),
                call("explicit_id", "c.txt"),
            ],
        ),
        message(
            Role::Tool,
            vec![
                tool_result("call_gemini_1", vec![text("a")], false),
                tool_result("call_gemini_2", vec![text("b")], false),
                tool_result("explicit_id", vec![text("c")], false),
            ],
        ),
    ]);
    let stream = sse_data(json!({
        "candidates": [{
            "content": {
                "role": "model",
                "parts": [
                    {"functionCall": {"name": "read", "args": {"path": "d.txt"}}},
                    {"functionCall": {"id": "explicit_id", "name": "read", "args": {"path": "e.txt"}}},
                    {"functionCall": {"id": "fresh_id", "name": "read", "args": {"path": "f.txt"}}},
                    {"functionCall": {"id": "fresh_id", "name": "read", "args": {"path": "g.txt"}}}
                ]
            },
            "finishReason": "STOP"
        }],
        "usageMetadata": {"promptTokenCount": 20, "candidatesTokenCount": 8}
    }));

    let events = collect_sse(&stream, req).await;
    let ids: Vec<String> = events
        .iter()
        .filter_map(|event| match event {
            Ok(StreamEvent::ContentComplete {
                content: Content::ToolCall(call),
                ..
            }) => Some(call.id.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        ids,
        [
            "call_gemini_3",
            "call_gemini_4",
            "fresh_id",
            "call_gemini_5"
        ]
    );
    assert!(matches!(
        events.last(),
        Some(Ok(StreamEvent::Finish {
            reason: StopReason::ToolUse,
            ..
        }))
    ));
}

#[tokio::test]
async fn retry_after_omitted_partial_tool_call_does_not_reuse_call_id() {
    let server = MockServer::start().await;
    let truncated_sse = sse_data(json!({
        "candidates": [{
            "content": {
                "role": "model",
                "parts": [
                    {"functionCall": {"name": "read", "args": {"path": "a.txt"}}}
                ]
            }
        }]
    }));
    let retry_sse = sse_data(json!({
        "candidates": [{
            "content": {
                "role": "model",
                "parts": [
                    {"functionCall": {"name": "read", "args": {"path": "a.txt"}}}
                ]
            },
            "finishReason": "STOP"
        }],
        "usageMetadata": {"promptTokenCount": 12, "candidatesTokenCount": 4}
    }));
    let attempt = AtomicUsize::new(0);
    Mock::given(method("POST"))
        .and(path("/v1beta/models/gemini-2.5-pro:streamGenerateContent"))
        .and(query_param("alt", "sse"))
        .and(header("x-goog-api-key", "fixture-key"))
        .respond_with(move |_: &wiremock::Request| {
            let body = if attempt.fetch_add(1, Ordering::SeqCst) == 0 {
                truncated_sse.clone()
            } else {
                retry_sse.clone()
            };
            ResponseTemplate::new(200).set_body_raw(body, "text/event-stream")
        })
        .expect(2)
        .mount(&server)
        .await;

    let provider = gemini_provider(Some(&server.uri()));
    let mut req = gemini_request();
    req.tools = vec![tool("read")];
    let tool_call_ids = |events: &[Result<StreamEvent, ProviderError>]| -> Vec<String> {
        events
            .iter()
            .filter_map(|event| match event {
                Ok(StreamEvent::ContentComplete {
                    content: Content::ToolCall(call),
                    ..
                }) => Some(call.id.clone()),
                _ => None,
            })
            .collect()
    };

    let attempt1: Vec<_> = provider
        .stream(req.clone(), CancellationToken::new())
        .await
        .unwrap()
        .collect()
        .await;
    assert_eq!(tool_call_ids(&attempt1), ["call_gemini_1"]);
    assert_eq!(
        attempt1.last().unwrap().as_ref().unwrap_err().kind,
        ErrorKind::TransientNetwork
    );

    let attempt2: Vec<_> = provider
        .stream(req, CancellationToken::new())
        .await
        .unwrap()
        .collect()
        .await;
    assert_eq!(tool_call_ids(&attempt2), ["call_gemini_2"]);
    assert!(matches!(
        attempt2.last(),
        Some(Ok(StreamEvent::Finish {
            reason: StopReason::ToolUse,
            ..
        }))
    ));
}

#[tokio::test]
async fn finish_reasons_refusals_and_prompt_feedback_preserve_usage_order() {
    let max_tokens = sse_data(json!({
        "candidates": [{
            "content": {"role": "model", "parts": [{"functionCall": {"name": "read", "args": {"path": "a.txt"}}}]},
            "finishReason": "MAX_TOKENS"
        }],
        "usageMetadata": {"promptTokenCount": 12, "candidatesTokenCount": 4}
    }));
    let events = collect_sse(&max_tokens, gemini_request()).await;
    assert!(matches!(
        events.last(),
        Some(Ok(StreamEvent::Finish {
            reason: StopReason::Length,
            ..
        }))
    ));

    let unspecified_then_stop = format!(
        "{}{}",
        sse_data(json!({
            "candidates": [{"content": {"role": "model", "parts": [{"text": "ok"}]}, "finishReason": "FINISH_REASON_UNSPECIFIED"}]
        })),
        sse_data(json!({
            "candidates": [{"finishReason": "STOP"}],
            "usageMetadata": {"promptTokenCount": 4, "candidatesTokenCount": 1}
        }))
    );
    let events = collect_sse(&unspecified_then_stop, gemini_request()).await;
    assert!(matches!(
        events.last(),
        Some(Ok(StreamEvent::Finish {
            reason: StopReason::EndTurn,
            ..
        }))
    ));

    for reason in [
        "SAFETY",
        "RECITATION",
        "PROHIBITED_CONTENT",
        "MALFORMED_FUNCTION_CALL",
    ] {
        let refusal = sse_data(json!({
            "candidates": [{"finishReason": reason}],
            "usageMetadata": {"promptTokenCount": 9, "candidatesTokenCount": 2}
        }));
        let events = collect_sse(&refusal, gemini_request()).await;
        assert_eq!(events.len(), 2, "{reason}: {events:?}");
        assert_eq!(
            events[0],
            Ok(StreamEvent::Usage {
                usage: Usage {
                    input: 9,
                    output: 2,
                    ..Usage::default()
                }
            })
        );
        let err = events[1].as_ref().unwrap_err();
        assert_eq!(err.kind, ErrorKind::InvalidRequest, "{reason}");
        assert!(err.message.contains(reason), "{reason}: {err}");
    }

    let prompt_blocked = sse_data(json!({
        "candidates": [],
        "promptFeedback": {"blockReason": "SAFETY"},
        "usageMetadata": {"promptTokenCount": 15, "candidatesTokenCount": 0}
    }));
    let events = collect_sse(&prompt_blocked, gemini_request()).await;
    assert_eq!(events.len(), 2, "{events:?}");
    assert_eq!(
        events[0],
        Ok(StreamEvent::Usage {
            usage: Usage {
                input: 15,
                output: 0,
                ..Usage::default()
            }
        })
    );
    let err = events[1].as_ref().unwrap_err();
    assert_eq!(err.kind, ErrorKind::InvalidRequest);
    assert!(err.message.contains("prompt blocked: SAFETY"), "{err}");
}

#[tokio::test]
async fn empty_candidates_usage_chunks_and_stream_edge_errors() {
    let usage_chunks = format!(
        "{}{}{}{}",
        sse_data(json!({
            "candidates": [],
            "usageMetadata": {"promptTokenCount": 18}
        })),
        sse_data(json!({
            "candidates": [{"content": {"role": "model", "parts": [{"text": "Done"}]}, "finishReason": "STOP"}]
        })),
        sse_data(json!({
            "candidates": [],
            "usageMetadata": {"promptTokenCount": 18, "candidatesTokenCount": 6, "cachedContentTokenCount": 8}
        })),
        sse_data(json!({
            "candidates": [],
            "usageMetadata": {"trafficType": "ON_DEMAND"}
        }))
    );
    let events = collect_sse(&usage_chunks, gemini_request()).await;
    assert!(matches!(
        events.last(),
        Some(Ok(StreamEvent::Finish {
            reason: StopReason::EndTurn,
            usage: Usage {
                partial: false,
                input: 10,
                output: 6,
                cache_read: 8,
                ..
            }
        }))
    ));

    let truncated = sse_data(json!({
        "candidates": [{"content": {"role": "model", "parts": [{"text": "Cut"}]}}]
    }));
    let events = collect_sse(&truncated, gemini_request()).await;
    assert_eq!(
        events.last().unwrap().as_ref().unwrap_err().kind,
        ErrorKind::TransientNetwork
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, Ok(StreamEvent::Finish { .. })))
    );

    let after_finish = format!(
        "{}{}",
        sse_data(json!({
            "candidates": [{"content": {"role": "model", "parts": [{"text": "A"}]}, "finishReason": "STOP"}]
        })),
        sse_data(json!({
            "candidates": [{"content": {"role": "model", "parts": [{"text": "B"}]}}]
        }))
    );
    let events = collect_sse(&after_finish, gemini_request()).await;
    assert_eq!(
        events.last().unwrap().as_ref().unwrap_err().kind,
        ErrorKind::TransientNetwork
    );

    for bad_stream in [
        "data: not-json\n\n".to_owned(),
        sse_data(json!({
            "candidates": [{"content": {"role": "model", "parts": [{"functionCall": {"name": "", "args": {}}}]}, "finishReason": "STOP"}]
        })),
        sse_data(json!({
            "candidates": [{"content": {"role": "model", "parts": [{"functionCall": {"name": "read", "args": ["not-obj"]}}]}, "finishReason": "STOP"}]
        })),
    ] {
        let events = collect_sse(&bad_stream, gemini_request()).await;
        assert_eq!(
            events.last().unwrap().as_ref().unwrap_err().kind,
            ErrorKind::TransientNetwork,
            "{bad_stream}"
        );
    }
}

#[tokio::test]
async fn http_and_in_stream_gemini_errors_classify_accurately() {
    let http_cases = [
        (
            401,
            json!({"error": {"code": 401, "message": "API key invalid", "status": "UNAUTHENTICATED"}}),
            ErrorKind::Auth,
        ),
        (
            403,
            json!({"error": {"code": 403, "message": "Access denied", "status": "PERMISSION_DENIED"}}),
            ErrorKind::Auth,
        ),
        (
            429,
            json!({"error": {"code": 429, "message": "Quota exceeded for quota metric 'generate_content_requests'", "status": "RESOURCE_EXHAUSTED"}}),
            ErrorKind::RateLimit,
        ),
        (
            429,
            json!([{"error": {"code": 429, "message": "Quota exceeded for quota metric 'requests'", "status": "RESOURCE_EXHAUSTED"}}]),
            ErrorKind::RateLimit,
        ),
        (
            429,
            json!({"error": {"code": 429, "message": "Billing account disabled", "status": "RESOURCE_EXHAUSTED"}}),
            ErrorKind::InvalidRequest,
        ),
        (
            429,
            json!({"error": {"code": 429, "message": "insufficient_quota on account", "status": "RESOURCE_EXHAUSTED"}}),
            ErrorKind::InvalidRequest,
        ),
        (
            413,
            json!({"error": {"code": 413, "message": "Payload too large"}}),
            ErrorKind::ContextOverflow,
        ),
        (
            400,
            json!({"error": {"code": 400, "message": "The input token count (1050000) exceeds the maximum number of tokens allowed (1048576).", "status": "INVALID_ARGUMENT"}}),
            ErrorKind::ContextOverflow,
        ),
        (
            400,
            json!({"error": {"code": 400, "message": "Prompt is too long for model", "status": "INVALID_ARGUMENT"}}),
            ErrorKind::ContextOverflow,
        ),
        (
            400,
            json!({"error": {"code": 400, "message": "Invalid JSON payload received", "status": "INVALID_ARGUMENT"}}),
            ErrorKind::InvalidRequest,
        ),
        (
            404,
            json!({"error": {"code": 404, "message": "Model not found", "status": "NOT_FOUND"}}),
            ErrorKind::InvalidRequest,
        ),
        (
            503,
            json!({"error": {"code": 503, "message": "The model is overloaded", "status": "UNAVAILABLE"}}),
            ErrorKind::Overloaded,
        ),
        (
            500,
            json!({"error": {"code": 500, "message": "Internal error encountered", "status": "INTERNAL"}}),
            ErrorKind::TransientNetwork,
        ),
        (
            504,
            json!({"error": {"code": 504, "message": "Deadline expired", "status": "DEADLINE_EXCEEDED"}}),
            ErrorKind::TransientNetwork,
        ),
        (
            409,
            json!({"error": {"code": 409, "message": "Aborted", "status": "ABORTED"}}),
            ErrorKind::TransientNetwork,
        ),
        (
            200,
            json!({"error": {"code": 503, "message": "json 200 overload", "status": "UNAVAILABLE"}}),
            ErrorKind::Overloaded,
        ),
    ];

    for (status, body, expected_kind) in http_cases {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(status)
                    .insert_header("retry-after", "3")
                    .set_body_json(body.clone()),
            )
            .expect(1)
            .mount(&server)
            .await;
        let err = gemini_provider(Some(&server.uri()))
            .stream(gemini_request(), CancellationToken::new())
            .await
            .err()
            .unwrap_or_else(|| panic!("status {status} body {body} should fail"));
        assert_eq!(err.kind, expected_kind, "status {status} body {body}");
        assert_eq!(err.retry_after, Some(Duration::from_secs(3)));
    }

    for (sse_err, expected_kind, expected_msg) in [
        (
            sse_data(
                json!({"error": {"code": 503, "status": "UNAVAILABLE", "message": "midstream busy"}}),
            ),
            ErrorKind::Overloaded,
            "midstream busy",
        ),
        (
            sse_data(
                json!([{"error": {"code": 429, "status": "RESOURCE_EXHAUSTED", "message": "midstream rpm"}}]),
            ),
            ErrorKind::RateLimit,
            "midstream rpm",
        ),
        (
            sse_data(json!({"error": {"status": "DEADLINE_EXCEEDED"}})),
            ErrorKind::TransientNetwork,
            "DEADLINE_EXCEEDED",
        ),
    ] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("retry-after-ms", "750")
                    .set_body_raw(sse_err, "text/event-stream"),
            )
            .expect(1)
            .mount(&server)
            .await;
        let events: Vec<_> = gemini_provider(Some(&server.uri()))
            .stream(gemini_request(), CancellationToken::new())
            .await
            .unwrap()
            .collect()
            .await;
        let err = events.last().unwrap().as_ref().unwrap_err();
        assert_eq!(err.kind, expected_kind);
        assert_eq!(err.message, expected_msg);
        assert_eq!(err.retry_after, Some(Duration::from_millis(750)));
    }

    let list_server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1beta/models"))
        .respond_with(ResponseTemplate::new(503).set_body_json(json!([
            {"error": {"code": 503, "status": "UNAVAILABLE", "message": "vertex array unavailable"}}
        ])))
        .expect(1)
        .mount(&list_server)
        .await;
    let mut cfg = gemini_config(Some(&list_server.uri()));
    cfg.api_key = Some(ApiKey("fixture-key".into()));
    cfg.models.clear();
    let list_err = crate::list_models(&cfg, &Default::default(), &CancellationToken::new())
        .await
        .unwrap_err();
    assert_eq!(list_err.kind, ErrorKind::Overloaded);
    assert_eq!(list_err.message, "vertex array unavailable");

    let string_code = crate::gemini::stream::classify_error(
        None,
        &json!({"error": {"code": "429", "message": "too many requests"}}),
        Some(Duration::from_secs(2)),
    );
    assert_eq!(string_code.kind, ErrorKind::RateLimit);
    assert_eq!(string_code.retry_after, Some(Duration::from_secs(2)));

    let redacted = crate::gemini::stream::classify_error(
        Some(500),
        &json!({"error": {"message": "via http://alice:supersecret@proxy.invalid:8080 failed"}}),
        None,
    );
    assert_eq!(redacted.kind, ErrorKind::TransientNetwork);
    assert!(
        !redacted.message.contains("supersecret"),
        "{}",
        redacted.message
    );

    let huge = "x".repeat(3000);
    let truncated = crate::gemini::stream::classify_error(
        Some(400),
        &json!({"error": {"message": huge}}),
        None,
    );
    assert_eq!(truncated.kind, ErrorKind::InvalidRequest);
    assert_eq!(truncated.message.chars().count(), 2048);

    let fallback = crate::gemini::stream::classify_error(None, &json!({}), None);
    assert_eq!(fallback.kind, ErrorKind::InvalidRequest);
    assert_eq!(fallback.message, "provider request failed");
}

#[tokio::test]
async fn two_turn_round_trip_replays_signatures_and_merged_function_responses_without_ids() {
    let server = MockServer::start().await;
    let turn1_sse = sse_data(json!({
        "candidates": [{
            "content": {
                "role": "model",
                "parts": [
                    {"text": "Need both files.", "thought": true, "thoughtSignature": "sig-t1-think"},
                    {"functionCall": {"name": "read", "args": {"path": "alpha.txt"}}, "thoughtSignature": "sig-t1-call"},
                    {"functionCall": {"name": "stat", "args": {"path": "beta.txt"}}}
                ]
            },
            "finishReason": "STOP"
        }],
        "usageMetadata": {"promptTokenCount": 50, "candidatesTokenCount": 12, "thoughtsTokenCount": 8}
    }));
    let turn2_sse = sse_data(json!({
        "candidates": [{
            "content": {
                "role": "model",
                "parts": [{"text": "Alpha and beta checked.", "thoughtSignature": "sig-t2-final"}]
            },
            "finishReason": "STOP"
        }],
        "usageMetadata": {"promptTokenCount": 90, "candidatesTokenCount": 10}
    }));
    let turn = AtomicUsize::new(0);
    Mock::given(method("POST"))
        .and(path("/v1beta/models/gemini-2.5-pro:streamGenerateContent"))
        .and(query_param("alt", "sse"))
        .and(header("x-goog-api-key", "fixture-key"))
        .respond_with(move |_: &wiremock::Request| {
            let body = if turn.fetch_add(1, Ordering::SeqCst) == 0 {
                turn1_sse.clone()
            } else {
                turn2_sse.clone()
            };
            ResponseTemplate::new(200).set_body_raw(body, "text/event-stream")
        })
        .expect(2)
        .mount(&server)
        .await;

    let provider = gemini_provider(Some(&server.uri()));
    let mut req = gemini_request();
    req.tools = vec![tool("read"), tool("stat")];

    let turn1_events: Vec<_> = provider
        .stream(req.clone(), CancellationToken::new())
        .await
        .unwrap()
        .collect()
        .await;
    assert!(matches!(
        turn1_events.last(),
        Some(Ok(StreamEvent::Finish {
            reason: StopReason::ToolUse,
            ..
        }))
    ));
    let assistant_content: Vec<Content> = turn1_events
        .into_iter()
        .filter_map(|event| match event.unwrap() {
            StreamEvent::ContentComplete { content, .. } => Some(content),
            _ => None,
        })
        .collect();
    assert_eq!(assistant_content.len(), 3);

    let call_ids: Vec<String> = assistant_content
        .iter()
        .filter_map(|block| match block {
            Content::ToolCall(call) => Some(call.id.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(call_ids, ["call_gemini_1", "call_gemini_2"]);

    req.messages
        .push(message(Role::Assistant, assistant_content));
    req.messages.push(message(
        Role::Tool,
        vec![tool_result(
            "call_gemini_1",
            vec![text("alpha contents")],
            false,
        )],
    ));
    req.messages.push(message(
        Role::Tool,
        vec![tool_result("call_gemini_2", vec![text("beta meta")], false)],
    ));

    let turn2_events: Vec<_> = provider
        .stream(req, CancellationToken::new())
        .await
        .unwrap()
        .collect()
        .await;
    assert!(turn2_events.contains(&Ok(StreamEvent::ContentComplete {
        index: 0,
        content: Content::Text {
            text: "Alpha and beta checked.".into(),
            opaque: Some(OpaqueData("sig-t2-final".into())),
        },
    })));
    assert!(matches!(
        turn2_events.last(),
        Some(Ok(StreamEvent::Finish {
            reason: StopReason::EndTurn,
            ..
        }))
    ));

    let received = server.received_requests().await.unwrap();
    assert_eq!(received.len(), 2);
    let turn2_body: Value = serde_json::from_slice(&received[1].body).unwrap();
    let contents = turn2_body["contents"].as_array().unwrap();
    assert_eq!(contents.len(), 3);
    assert_eq!(
        contents[1],
        json!({
            "role": "model",
            "parts": [
                {"thought": true, "text": "Need both files.", "thoughtSignature": "sig-t1-think"},
                {"functionCall": {"name": "read", "args": {"path": "alpha.txt"}}, "thoughtSignature": "sig-t1-call"},
                {"functionCall": {"name": "stat", "args": {"path": "beta.txt"}}}
            ]
        })
    );
    assert_eq!(
        contents[2],
        json!({
            "role": "user",
            "parts": [
                {"functionResponse": {"name": "read", "response": {"output": "alpha contents"}}},
                {"functionResponse": {"name": "stat", "response": {"output": "beta meta"}}}
            ]
        })
    );
}
