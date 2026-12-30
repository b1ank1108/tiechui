pub(crate) mod request;
pub(crate) mod stream;

use std::collections::BTreeSet;
use std::future::Future;
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use futures::stream::BoxStream;
use reqwest::{Client, RequestBuilder, Response, StatusCode, Url, header::HeaderValue};
use serde_json::Value;
use tiechui_config::ProviderConfig;
use tiechui_model::{
    Content, Message, ModelCapabilities, ModelId, ModelRequest, OpaqueData, ReasoningLevel,
    StreamEvent, Usage,
};
use tokio_util::sync::CancellationToken;

use crate::error::{RetryHeaders, retry_headers};
use crate::transport::Transport;
use crate::{ErrorKind, ModelProvider, ProviderError};

pub(crate) const ROOT: &str = "https://generativelanguage.googleapis.com";
const MODELS_PAGE_SIZE: &str = "1000";
const MAX_MODEL_PAGES: usize = 50;
const MAX_ERROR_BYTES: usize = 64 * 1024;

fn invalid(message: &str) -> ProviderError {
    ProviderError::new(ErrorKind::InvalidRequest, message)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AuthKind {
    ApiKey,
    Bearer,
}

impl AuthKind {
    pub(crate) fn header_name(self) -> &'static str {
        match self {
            Self::ApiKey => "x-goog-api-key",
            Self::Bearer => "authorization",
        }
    }

    fn key_prefix(self) -> &'static str {
        match self {
            Self::ApiKey => "",
            Self::Bearer => "Bearer ",
        }
    }

    fn header_value(self, key: &str) -> Result<HeaderValue, ProviderError> {
        if key.is_empty() {
            return Err(ProviderError::new(ErrorKind::Auth, "empty API key"));
        }
        let mut value = HeaderValue::from_str(&format!("{}{key}", self.key_prefix()))
            .map_err(|_| ProviderError::new(ErrorKind::Auth, "invalid API key header"))?;
        value.set_sensitive(true);
        Ok(value)
    }
}

#[derive(Debug, Clone)]
pub(crate) struct Endpoint {
    base: Url,
    exact: bool,
    auth: AuthKind,
    bound_model: Option<String>,
}

impl Endpoint {
    pub(crate) fn parse(base_url: Option<&str>) -> Result<Self, ProviderError> {
        let configured = base_url.unwrap_or(ROOT);
        let (raw, exact) = match configured.strip_suffix('#') {
            Some(url) => (url, true),
            None => (configured, false),
        };
        let mut url = Url::parse(raw).map_err(|_| invalid("invalid provider base URL"))?;
        validate_base_url(&url, exact)?;
        let bound_model = if exact {
            parse_exact_stream_path(url.path())?.map(|(_, id)| id)
        } else {
            normalize_base_path(&mut url);
            None
        };
        let auth = select_auth(&url);
        Ok(Self {
            base: url,
            exact,
            auth,
            bound_model,
        })
    }

    pub(crate) fn auth(&self) -> AuthKind {
        self.auth
    }

    pub(crate) fn is_exact(&self) -> bool {
        self.exact
    }

    pub(crate) fn bound_model(&self) -> Option<&str> {
        self.bound_model.as_deref()
    }

    pub(crate) fn validate_configured_models(
        &self,
        models: &[tiechui_config::ModelConfig],
    ) -> Result<(), ProviderError> {
        if self.is_exact() && models.len() > 1 {
            return Err(invalid(
                "exact # gemini endpoint cannot be shared by multiple models",
            ));
        }
        for model in models {
            validate_model_id(&model.id)?;
            self.check_bound_model(&model.id)?;
        }
        Ok(())
    }

    fn check_bound_model(&self, model_id: &str) -> Result<(), ProviderError> {
        if let Some(bound) = self.bound_model()
            && canonical_model_id(model_id) != bound
        {
            return Err(invalid(
                "exact # gemini endpoint is bound to a different model",
            ));
        }
        Ok(())
    }

    pub(crate) fn stream_url(&self, model_id: &str) -> Result<Url, ProviderError> {
        let (collection, segment) = parse_model_resource(model_id)?;
        self.check_bound_model(model_id)?;
        if self.exact {
            return Ok(self.base.clone());
        }
        let mut url = self.base.clone();
        let root = url.path().trim_end_matches('/').to_owned();
        url.set_path(&format!(
            "{root}/{collection}/{segment}:streamGenerateContent"
        ));
        verify_stream_path(url.path(), &root, collection)?;
        url.set_query(Some("alt=sse"));
        Ok(url)
    }

    pub(crate) fn models_url(&self) -> Result<Url, ProviderError> {
        let mut url = self.base.clone();
        if self.exact {
            derive_exact_models_path(&mut url)?;
        } else if is_vertex_endpoint(&url) {
            let path = vertex_models_path(url.path());
            url.set_path(&path);
        } else {
            let root = url.path().trim_end_matches('/').to_owned();
            url.set_path(&format!("{root}/models"));
        }
        url.set_query(Some(&format!("pageSize={MODELS_PAGE_SIZE}")));
        Ok(url)
    }
}

fn has_valid_authority(url: &Url) -> bool {
    matches!(url.scheme(), "http" | "https")
        && url.host_str().is_some()
        && url.username().is_empty()
        && url.password().is_none()
}

fn has_valid_query_and_fragment(url: &Url, exact: bool) -> bool {
    let query_ok = url.query().is_none() || (exact && url.query() == Some("alt=sse"));
    query_ok && url.fragment().is_none()
}

fn validate_base_url(url: &Url, exact: bool) -> Result<(), ProviderError> {
    if !has_valid_authority(url) || !has_valid_query_and_fragment(url, exact) {
        return Err(invalid(
            "base URL must be HTTP(S) without credentials or unexpected query/fragment",
        ));
    }
    Ok(())
}

fn normalize_base_path(url: &mut Url) {
    let trimmed = url.path().trim_end_matches('/').to_owned();
    if has_base_prefix(&trimmed) {
        url.set_path(&trimmed);
    } else {
        url.set_path(&format!("{trimmed}/v1beta"));
    }
}

fn has_base_prefix(path: &str) -> bool {
    has_publishers_google(path)
        || path.ends_with("/v1beta")
        || path.ends_with("/v1beta1")
        || path.ends_with("/v1")
        || path.ends_with("/v1alpha")
}

fn has_publishers_google(path: &str) -> bool {
    path.ends_with("/publishers/google") || path.contains("/publishers/google/")
}

fn is_vertex_host(host: &str) -> bool {
    host == "aiplatform.googleapis.com"
        || host.ends_with(".aiplatform.googleapis.com")
        || host.ends_with("-aiplatform.googleapis.com")
}

fn is_vertex_endpoint(url: &Url) -> bool {
    url.host_str().is_some_and(is_vertex_host) || has_publishers_google(url.path())
}

fn is_vertex_express(url: &Url) -> bool {
    url.host_str() == Some("aiplatform.googleapis.com")
        && has_publishers_google(url.path())
        && !url.path().contains("/projects/")
}

fn select_auth(url: &Url) -> AuthKind {
    if is_vertex_endpoint(url) && !is_vertex_express(url) {
        AuthKind::Bearer
    } else {
        AuthKind::ApiKey
    }
}

fn is_version_segment(segment: &str) -> bool {
    matches!(segment, "v1" | "v1beta1" | "v1beta" | "v1alpha")
}

fn publishers_google_index(segments: &[&str]) -> Option<usize> {
    segments
        .windows(2)
        .position(|pair| pair == ["publishers", "google"])
}

fn vertex_prefix_len(segments: &[&str]) -> usize {
    if let Some(pub_idx) = publishers_google_index(segments) {
        let anchor = segments[..pub_idx]
            .iter()
            .position(|seg| *seg == "projects")
            .unwrap_or(pub_idx);
        return if anchor > 0 && is_version_segment(segments[anchor - 1]) {
            anchor - 1
        } else {
            anchor
        };
    }
    if segments.last().is_some_and(|seg| is_version_segment(seg)) {
        segments.len() - 1
    } else {
        segments.len()
    }
}

fn vertex_models_path(path: &str) -> String {
    let segments: Vec<&str> = path.split('/').filter(|seg| !seg.is_empty()).collect();
    let prefix = &segments[..vertex_prefix_len(&segments)];
    if prefix.is_empty() {
        "/v1beta1/publishers/google/models".to_owned()
    } else {
        format!("/{}/v1beta1/publishers/google/models", prefix.join("/"))
    }
}

fn parse_exact_stream_path(path: &str) -> Result<Option<(&str, String)>, ProviderError> {
    let Some(stem) = path.strip_suffix(":streamGenerateContent") else {
        return Ok(None);
    };
    let Some((before_seg, seg)) = stem.rsplit_once('/') else {
        return Ok(None);
    };
    let (prefix, candidate) = if let Some(prefix) = before_seg.strip_suffix("/models") {
        (prefix, seg.to_owned())
    } else if let Some(prefix) = before_seg.strip_suffix("/tunedModels") {
        (prefix, format!("tunedModels/{seg}"))
    } else {
        return Ok(None);
    };
    validate_model_id(&candidate)?;
    Ok(Some((prefix, candidate)))
}

fn derive_exact_models_path(url: &mut Url) -> Result<(), ProviderError> {
    let path = url.path().to_owned();
    if path.ends_with("/models") {
        return Ok(());
    }
    if let Some((prefix, _)) = parse_exact_stream_path(&path)? {
        let derived = if is_vertex_endpoint(url) {
            vertex_models_path(prefix)
        } else {
            format!("{prefix}/models")
        };
        url.set_path(&derived);
        return Ok(());
    }
    Err(invalid(
        "cannot derive the models endpoint from a custom # URL",
    ))
}

fn is_forbidden_model_char(ch: char) -> bool {
    ch.is_whitespace() || ch.is_control() || matches!(ch, '/' | '?' | '#' | '\\' | '%' | ':')
}

fn parse_model_resource(id: &str) -> Result<(&'static str, &str), ProviderError> {
    let (collection, segment) = if let Some(seg) = id.strip_prefix("models/") {
        ("models", seg)
    } else if let Some(seg) = id.strip_prefix("tunedModels/") {
        ("tunedModels", seg)
    } else {
        ("models", id)
    };
    if segment.is_empty()
        || segment == "."
        || segment.contains("..")
        || segment.chars().any(is_forbidden_model_char)
    {
        return Err(invalid("invalid gemini model id"));
    }
    Ok((collection, segment))
}

fn validate_model_id(id: &str) -> Result<(), ProviderError> {
    parse_model_resource(id).map(|_| ())
}

fn canonical_model_id(id: &str) -> &str {
    id.strip_prefix("models/").unwrap_or(id)
}

fn verify_stream_path(path: &str, root: &str, collection: &str) -> Result<(), ProviderError> {
    let expected_prefix = format!("{root}/{collection}/");
    let valid = path
        .strip_prefix(&expected_prefix)
        .and_then(|rest| rest.strip_suffix(":streamGenerateContent"))
        .is_some_and(|mid| !mid.is_empty() && !mid.contains('/'));
    if !valid {
        return Err(invalid("invalid gemini model id"));
    }
    Ok(())
}

async fn race_cancel<T>(
    cancel: &CancellationToken,
    fut: impl Future<Output = Result<T, reqwest::Error>>,
) -> Result<T, ProviderError> {
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(ProviderError::cancelled()),
        result = fut => result.map_err(ProviderError::transport),
    }
}

async fn fetch_json(
    outgoing: RequestBuilder,
    cancel: &CancellationToken,
) -> Result<(StatusCode, RetryHeaders, Value), ProviderError> {
    let response = race_cancel(cancel, outgoing.send()).await?;
    let status = response.status();
    let hints = retry_headers(response.headers(), SystemTime::now());
    let bytes = race_cancel(cancel, response.bytes()).await?;
    let body = if status.is_success() {
        serde_json::from_slice(&bytes).unwrap_or(Value::Null)
    } else {
        crate::transport::parse_error_body(&bytes)
    };
    Ok((status, hints, body))
}

struct ModelListPage {
    ids: Vec<String>,
    next_page_token: Option<String>,
}

fn strip_model_resource_prefix(name: &str) -> &str {
    name.strip_prefix("publishers/google/models/")
        .or_else(|| name.strip_prefix("models/"))
        .unwrap_or(name)
}

fn parse_model_list_page(body: &Value) -> Result<ModelListPage, ProviderError> {
    let entries = body
        .get("models")
        .and_then(Value::as_array)
        .or_else(|| body.get("publisherModels").and_then(Value::as_array))
        .ok_or_else(|| ProviderError::stream("the models response is not a list"))?;
    let ids = entries
        .iter()
        .filter_map(|entry| entry.get("name")?.as_str())
        .map(strip_model_resource_prefix)
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .collect();
    let next_page_token = body
        .get("nextPageToken")
        .and_then(Value::as_str)
        .filter(|token| !token.is_empty())
        .map(str::to_owned);
    Ok(ModelListPage {
        ids,
        next_page_token,
    })
}

fn page_url(base: &Url, page_token: Option<&str>) -> Url {
    let mut url = base.clone();
    {
        let mut query = url.query_pairs_mut();
        query.clear().append_pair("pageSize", MODELS_PAGE_SIZE);
        if let Some(token) = page_token {
            query.append_pair("pageToken", token);
        }
    }
    url
}

async fn fetch_model_page(
    auth: AuthKind,
    header_value: &HeaderValue,
    url: Url,
    client: &Client,
    cancel: &CancellationToken,
) -> Result<ModelListPage, ProviderError> {
    if cancel.is_cancelled() {
        return Err(ProviderError::cancelled());
    }
    let outgoing = client
        .get(url)
        .header(auth.header_name(), header_value.clone());
    let (status, hints, body) = fetch_json(outgoing, cancel).await?;
    if !status.is_success() {
        return Err(stream::classify_error(Some(status.as_u16()), &body, hints));
    }
    parse_model_list_page(&body)
}

fn is_json_response(response: &Response) -> bool {
    response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .is_some_and(|mime| mime.trim().eq_ignore_ascii_case("application/json"))
}

async fn read_bounded_json(
    response: &mut Response,
    cancel: &CancellationToken,
) -> Result<Value, ProviderError> {
    let mut bytes = Vec::new();
    while bytes.len() < MAX_ERROR_BYTES {
        let chunk = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(ProviderError::cancelled()),
            next = response.chunk() => next,
        };
        let Ok(Some(slice)) = chunk else {
            break;
        };
        let take = slice.len().min(MAX_ERROR_BYTES - bytes.len());
        bytes.extend_from_slice(&slice[..take]);
    }
    Ok(crate::transport::parse_error_body(&bytes))
}

async fn send_stream(
    outgoing: RequestBuilder,
    cancel: &CancellationToken,
) -> Result<(Response, RetryHeaders), ProviderError> {
    let mut response = race_cancel(cancel, outgoing.send()).await?;
    let hints = retry_headers(response.headers(), SystemTime::now());
    if !response.status().is_success() || is_json_response(&response) {
        let status = response.status().as_u16();
        let body = read_bounded_json(&mut response, cancel).await?;
        return Err(stream::classify_error(Some(status), &body, hints));
    }
    Ok((response, hints))
}

fn collect_call_ids(messages: &[Message]) -> BTreeSet<String> {
    messages
        .iter()
        .flat_map(|message| &message.content)
        .filter_map(|block| match block {
            Content::ToolCall(call) => Some(call.id.clone()),
            _ => None,
        })
        .collect()
}

pub(crate) async fn list_models(
    endpoint: &Endpoint,
    base_url: Url,
    key: &str,
    client: Client,
    cancel: &CancellationToken,
) -> Result<Vec<String>, ProviderError> {
    let header_value = endpoint.auth().header_value(key)?;
    if let Some(bound) = endpoint.bound_model() {
        fetch_model_page(
            endpoint.auth(),
            &header_value,
            page_url(&base_url, None),
            &client,
            cancel,
        )
        .await?;
        return Ok(vec![bound.to_owned()]);
    }
    let mut ids = Vec::new();
    let mut seen_tokens = BTreeSet::new();
    let mut next_token: Option<String> = None;
    for _ in 0..MAX_MODEL_PAGES {
        let page = fetch_model_page(
            endpoint.auth(),
            &header_value,
            page_url(&base_url, next_token.as_deref()),
            &client,
            cancel,
        )
        .await?;
        ids.extend(page.ids);
        let Some(token) = page.next_page_token else {
            break;
        };
        if !seen_tokens.insert(token.clone()) {
            break;
        }
        next_token = Some(token);
    }
    ids.sort();
    ids.dedup();
    Ok(ids)
}

pub(crate) struct Gemini {
    transport: Transport,
    endpoint: Endpoint,
}

impl Gemini {
    pub(crate) fn new(
        name: &str,
        config: &ProviderConfig,
        key: &str,
        client: Client,
    ) -> Result<Self, ProviderError> {
        let endpoint = Endpoint::parse(config.base_url.as_deref())?;
        endpoint.validate_configured_models(&config.models)?;
        let mut transport_config = config.clone();
        transport_config.base_url = None;
        let transport = Transport::new(
            name,
            &transport_config,
            key,
            client,
            ROOT,
            "",
            endpoint.auth.key_prefix(),
        )?;
        Ok(Self {
            transport,
            endpoint,
        })
    }

    pub(crate) fn build_stream_request(
        &self,
        model_id: &str,
        body: &Value,
    ) -> Result<RequestBuilder, ProviderError> {
        let url = self.endpoint.stream_url(model_id)?;
        Ok(self
            .transport
            .client
            .post(url)
            .header(self.endpoint.auth.header_name(), self.transport.key.clone())
            .header("accept", "text/event-stream")
            .json(body))
    }
}

#[async_trait]
impl ModelProvider for Gemini {
    async fn stream(
        &self,
        request: ModelRequest,
        cancel: CancellationToken,
    ) -> Result<BoxStream<'static, Result<StreamEvent, ProviderError>>, ProviderError> {
        if cancel.is_cancelled() {
            return Err(ProviderError::cancelled());
        }
        let model = self.transport.model(&request.model)?;
        let body = request::encode(&request, model)?;
        let existing_call_ids = collect_call_ids(&request.messages);
        let outgoing = self.build_stream_request(&model.id, &body)?;
        let (response, hints) = send_stream(outgoing, &cancel).await?;
        Ok(crate::transport::stream(
            response,
            stream::State::new(existing_call_ids),
            hints,
            cancel,
        ))
    }

    fn models(&self) -> Vec<ModelId> {
        self.transport.models()
    }

    fn capabilities(&self, model: &ModelId) -> ModelCapabilities {
        self.transport.capabilities(model)
    }

    fn prompt_cache_ttl(&self, model: &ModelId, _short_cache: bool) -> Option<Duration> {
        self.transport.automatic_prompt_cache_ttl(model)
    }

    fn cost_nano_usd(&self, model: &ModelId, usage: Usage) -> Option<u64> {
        self.transport.cost_nano_usd(model, usage)
    }

    fn thinking_levels(&self, model: &ModelId) -> Vec<Option<ReasoningLevel>> {
        self.transport.thinking_levels(model)
    }

    fn foreign_tool_call_opaque(&self, model: &ModelId) -> Option<OpaqueData> {
        let config = self.transport.model(model).ok()?;
        request::requires_thought_signature_migration(config)
            .then(|| OpaqueData(request::FOREIGN_TOOL_CALL_MARKER.to_owned()))
    }
}
