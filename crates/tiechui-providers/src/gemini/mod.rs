pub(crate) mod request;
pub(crate) mod stream;

use std::collections::BTreeSet;
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use futures::stream::BoxStream;
use reqwest::{Client, RequestBuilder, Response, StatusCode, Url, header::HeaderValue};
use serde_json::Value;
use tiechui_config::ProviderConfig;
use tiechui_model::{
    Content, Message, ModelCapabilities, ModelId, ModelRequest, ReasoningLevel, StreamEvent, Usage,
};
use tokio_util::sync::CancellationToken;

use crate::error::retry_after;
use crate::transport::Transport;
use crate::{ErrorKind, ModelProvider, ProviderError};

pub(crate) const ROOT: &str = "https://generativelanguage.googleapis.com";
const MODELS_PAGE_SIZE: &str = "1000";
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
        if !exact {
            normalize_base_path(&mut url);
        }
        let auth = if is_vertex_endpoint(&url) {
            AuthKind::Bearer
        } else {
            AuthKind::ApiKey
        };
        Ok(Self {
            base: url,
            exact,
            auth,
        })
    }

    pub(crate) fn auth(&self) -> AuthKind {
        self.auth
    }

    pub(crate) fn stream_url(&self, model_id: &str) -> Result<Url, ProviderError> {
        validate_model_id(model_id)?;
        if self.exact {
            return Ok(self.base.clone());
        }
        let model_path = resource_model_path(model_id);
        let mut url = self.base.clone();
        let root = url.path().trim_end_matches('/').to_owned();
        url.set_path(&format!("{root}/{model_path}:streamGenerateContent"));
        url.set_query(Some("alt=sse"));
        Ok(url)
    }

    pub(crate) fn models_url(&self) -> Result<Url, ProviderError> {
        let mut url = self.base.clone();
        if self.exact {
            derive_exact_models_path(&mut url)?;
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

fn derive_exact_models_path(url: &mut Url) -> Result<(), ProviderError> {
    let path = url.path().to_owned();
    if path.ends_with("/models") {
        return Ok(());
    }
    if let Some(stem) = path.strip_suffix(":streamGenerateContent")
        && let Some((prefix, model_seg)) = stem.rsplit_once("/models/")
        && !model_seg.is_empty()
        && !model_seg.contains('/')
    {
        url.set_path(&format!("{prefix}/models"));
        return Ok(());
    }
    Err(invalid(
        "cannot derive the models endpoint from a custom # URL",
    ))
}

fn is_forbidden_model_char(ch: char) -> bool {
    ch.is_whitespace() || ch.is_control() || matches!(ch, '?' | '#' | '\\')
}

fn is_valid_segment(segment: &str) -> bool {
    !segment.is_empty() && segment != "."
}

fn validate_model_id(id: &str) -> Result<(), ProviderError> {
    let invalid_chars = id.contains("..") || id.chars().any(is_forbidden_model_char);
    if invalid_chars || !id.split('/').all(is_valid_segment) {
        return Err(invalid("invalid gemini model id"));
    }
    Ok(())
}

fn resource_model_path(model_id: &str) -> String {
    if model_id.starts_with("models/") || model_id.starts_with("tunedModels/") {
        model_id.to_owned()
    } else {
        format!("models/{model_id}")
    }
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
) -> Result<(StatusCode, Option<Duration>, Value), ProviderError> {
    let response = race_cancel(cancel, outgoing.send()).await?;
    let status = response.status();
    let delay = retry_after(response.headers(), SystemTime::now());
    let bytes = race_cancel(cancel, response.bytes()).await?;
    let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    Ok((status, delay, body))
}

fn parse_model_list(body: &Value) -> Result<Vec<String>, ProviderError> {
    let entries = body
        .get("models")
        .and_then(Value::as_array)
        .ok_or_else(|| ProviderError::stream("the models response is not a list"))?;
    let mut ids: Vec<String> = entries
        .iter()
        .filter_map(|entry| entry.get("name")?.as_str())
        .map(|name| name.strip_prefix("models/").unwrap_or(name))
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .collect();
    ids.sort();
    ids.dedup();
    Ok(ids)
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
    Ok(serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

async fn send_stream(
    outgoing: RequestBuilder,
    cancel: &CancellationToken,
) -> Result<(Response, Option<Duration>), ProviderError> {
    let mut response = race_cancel(cancel, outgoing.send()).await?;
    let delay = retry_after(response.headers(), SystemTime::now());
    if !response.status().is_success() || is_json_response(&response) {
        let status = response.status().as_u16();
        let body = read_bounded_json(&mut response, cancel).await?;
        return Err(stream::classify_error(Some(status), &body, delay));
    }
    Ok((response, delay))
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
    auth: AuthKind,
    url: Url,
    key: &str,
    client: Client,
    cancel: &CancellationToken,
) -> Result<Vec<String>, ProviderError> {
    let header_value = auth.header_value(key)?;
    let outgoing = client.get(url).header(auth.header_name(), header_value);
    let (status, delay, body) = fetch_json(outgoing, cancel).await?;
    if !status.is_success() {
        return Err(stream::classify_error(Some(status.as_u16()), &body, delay));
    }
    parse_model_list(&body)
}

pub(crate) struct Gemini {
    transport: Transport,
    endpoint: Endpoint,
    next_call_seq: Arc<AtomicU64>,
}

impl Gemini {
    pub(crate) fn new(
        name: &str,
        config: &ProviderConfig,
        key: &str,
        client: Client,
    ) -> Result<Self, ProviderError> {
        let endpoint = Endpoint::parse(config.base_url.as_deref())?;
        for model in &config.models {
            validate_model_id(&model.id)?;
        }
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
            next_call_seq: Arc::new(AtomicU64::new(0)),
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
        let (response, delay) = send_stream(outgoing, &cancel).await?;
        Ok(crate::transport::stream(
            response,
            stream::State::new(existing_call_ids, Arc::clone(&self.next_call_seq)),
            delay,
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
}
