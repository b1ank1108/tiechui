use std::collections::BTreeMap;
use std::time::{Duration, SystemTime};

use eventsource_stream::Eventsource;
use futures::{StreamExt, stream::BoxStream};
use reqwest::{Client, RequestBuilder, Response, Url, header::HeaderValue};
use serde_json::Value;
use tiechui_config::{ModelConfig, ProviderConfig};
use tiechui_model::{
    Content, ModelCapabilities, ModelId, ModelRequest, ReasoningLevel, StreamEvent,
};
use tokio_util::sync::CancellationToken;

use crate::error::{RetryHeaders, classify, retry_headers};
use crate::{ErrorKind, ProviderError};

pub(crate) fn client_builder() -> reqwest::ClientBuilder {
    Client::builder()
        .retry(reqwest::retry::never())
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(30))
        .read_timeout(Duration::from_secs(300))
}

pub(crate) struct Transport {
    pub client: Client,
    pub endpoint: Url,
    pub key: HeaderValue,
    models: BTreeMap<String, ModelConfig>,
    order: Vec<String>,
}

fn invalid_request(message: &str) -> ProviderError {
    ProviderError::new(ErrorKind::InvalidRequest, message)
}

fn is_valid_endpoint(endpoint: &Url) -> bool {
    matches!(endpoint.scheme(), "http" | "https")
        && endpoint.host_str().is_some()
        && endpoint.username().is_empty()
        && endpoint.password().is_none()
        && endpoint.query().is_none()
        && endpoint.fragment().is_none()
}

fn parse_endpoint(
    base_url: Option<&str>,
    default_root: &str,
    suffix: &str,
) -> Result<Url, ProviderError> {
    let configured = base_url.unwrap_or(default_root);
    let (configured, exact) = match configured.strip_suffix('#') {
        Some(url) => (url, true),
        None => (configured, false),
    };
    let mut endpoint =
        Url::parse(configured).map_err(|_| invalid_request("invalid provider base URL"))?;
    if !is_valid_endpoint(&endpoint) {
        return Err(invalid_request(
            "base URL must be HTTP(S) without credentials or query, and may only end with a # fragment marker",
        ));
    }
    if !exact {
        let root = endpoint.path().trim_end_matches('/').to_owned();
        endpoint.set_path(&format!("{root}/v1{suffix}"));
    }
    Ok(endpoint)
}

fn build_auth_header(key: &str, key_prefix: &str) -> Result<HeaderValue, ProviderError> {
    if key.is_empty() {
        return Err(ProviderError::new(ErrorKind::Auth, "empty API key"));
    }
    let mut header = HeaderValue::from_str(&format!("{key_prefix}{key}"))
        .map_err(|_| ProviderError::new(ErrorKind::Auth, "invalid API key header"))?;
    header.set_sensitive(true);
    Ok(header)
}

fn index_models(
    name: &str,
    configs: &[ModelConfig],
) -> Result<(BTreeMap<String, ModelConfig>, Vec<String>), ProviderError> {
    let mut models = BTreeMap::new();
    let mut order = Vec::new();
    for model in configs {
        if model.prices.is_some_and(|prices| !prices.valid()) {
            return Err(invalid_request("prices must be finite and non-negative"));
        }
        order.push(format!("{name}/{}", model.id));
        if model.id.is_empty() || model.context_window == 0 || model.max_output == 0 {
            return Err(invalid_request(
                "model id and positive token limits are required",
            ));
        }
        if models
            .insert(format!("{name}/{}", model.id), model.clone())
            .is_some()
        {
            return Err(invalid_request("duplicate model id"));
        }
    }
    Ok((models, order))
}

impl Transport {
    pub fn cost_nano_usd(&self, model: &ModelId, usage: tiechui_model::Usage) -> Option<u64> {
        let prices = self.model(model).ok()?.prices?;
        let long = usage.cache_write_1h.min(usage.cache_write);
        let amount = prices.input * usage.input as f64
            + prices.output * usage.output as f64
            + prices.cache_read * usage.cache_read as f64
            + prices.cache_write * (usage.cache_write - long) as f64
            + prices.input * 2.0 * long as f64;
        Some((amount * 1000.0).round() as u64)
    }
    pub fn new(
        name: &str,
        config: &ProviderConfig,
        key: &str,
        client: Client,
        default_root: &str,
        suffix: &str,
        key_prefix: &str,
    ) -> Result<Self, ProviderError> {
        if name.is_empty() || name.contains('/') {
            return Err(invalid_request(
                "provider name must be non-empty and contain no slash",
            ));
        }
        let endpoint = parse_endpoint(config.base_url.as_deref(), default_root, suffix)?;
        let key = build_auth_header(key, key_prefix)?;
        let (models, order) = index_models(name, &config.models)?;
        Ok(Self {
            client,
            endpoint,
            key,
            models,
            order,
        })
    }

    pub fn model(&self, id: &ModelId) -> Result<&ModelConfig, ProviderError> {
        self.models
            .get(&id.0)
            .ok_or_else(|| ProviderError::new(ErrorKind::InvalidRequest, "unknown model id"))
    }

    pub fn models(&self) -> Vec<ModelId> {
        self.order.iter().cloned().map(ModelId).collect()
    }

    pub fn thinking_levels(&self, id: &ModelId) -> Vec<Option<ReasoningLevel>> {
        self.models
            .get(&id.0)
            .map_or_else(|| vec![None], crate::thinking::offered)
    }

    pub fn cache_retention(&self, id: &ModelId) -> Option<tiechui_config::CacheRetention> {
        self.models.get(&id.0).map(|model| model.cache_retention)
    }

    pub fn automatic_prompt_cache_ttl(&self, id: &ModelId) -> Option<Duration> {
        match self.cache_retention(id)? {
            tiechui_config::CacheRetention::None => None,
            tiechui_config::CacheRetention::Short | tiechui_config::CacheRetention::Long => {
                Some(Duration::from_secs(300))
            }
        }
    }

    pub fn sse_post(&self) -> RequestBuilder {
        self.client
            .post(self.endpoint.clone())
            .header("authorization", self.key.clone())
            .header("accept", "text/event-stream")
    }

    pub fn capabilities(&self, id: &ModelId) -> ModelCapabilities {
        match self.models.get(&id.0) {
            Some(model) => ModelCapabilities {
                context_window: model.context_window,
                max_output: model.max_output,
                reasoning: model.reasoning,
                images: model.images,
            },
            None => ModelCapabilities {
                context_window: 0,
                max_output: 0,
                reasoning: false,
                images: false,
            },
        }
    }
}

pub(crate) fn resolve_request_budget<'a>(
    request: &ModelRequest,
    model: &'a ModelConfig,
) -> Result<(u64, Option<&'a str>), ProviderError> {
    let max_output = request.max_output.unwrap_or(model.max_output);
    if max_output == 0 || max_output > model.max_output {
        return Err(ProviderError::new(
            ErrorKind::InvalidRequest,
            "max_output must be positive and within the configured model limit",
        ));
    }
    let max_output = crate::estimate::clamp(request, model.context_window, max_output);
    if request.reasoning.is_some() && !model.reasoning {
        return Err(ProviderError::new(
            ErrorKind::InvalidRequest,
            "reasoning requires a reasoning model",
        ));
    }
    let mapped = crate::thinking::mapped(model, request.reasoning)?;
    Ok((max_output, mapped))
}

pub(crate) fn system_message_text(content: &[Content]) -> Result<String, ProviderError> {
    let mut parts = Vec::new();
    for block in content {
        match block {
            Content::Text { text, opaque: None } => parts.push(text.as_str()),
            _ => {
                return Err(ProviderError::new(
                    ErrorKind::InvalidRequest,
                    "system messages must contain text only",
                ));
            }
        }
    }
    Ok(parts.join("\n"))
}

pub(crate) fn parse_tool_call_arguments(raw: &str) -> Result<Value, ProviderError> {
    let arguments: Value = if raw.is_empty() {
        serde_json::json!({})
    } else {
        serde_json::from_str(raw)
            .map_err(|_| ProviderError::stream("invalid completed tool-call JSON"))?
    };
    if !arguments.is_object() {
        return Err(ProviderError::stream(
            "tool-call arguments must be an object",
        ));
    }
    Ok(arguments)
}

pub(crate) fn parse_error_body(bytes: &[u8]) -> Value {
    if let Ok(value) = serde_json::from_slice(bytes) {
        return value;
    }
    let text = String::from_utf8_lossy(bytes);
    let trimmed = text.trim();
    if trimmed.is_empty() || (trimmed.starts_with('<') && trimmed.contains('>')) {
        return Value::Null;
    }
    Value::String(trimmed.chars().take(2048).collect())
}

async fn error_body(
    response: &mut Response,
    cancel: &CancellationToken,
) -> Result<Value, ProviderError> {
    let mut body = Vec::new();
    loop {
        let chunk = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(ProviderError::cancelled()),
            chunk = response.chunk() => chunk,
        };
        let Ok(Some(chunk)) = chunk else {
            break;
        };
        let remaining = 64 * 1024 - body.len();
        body.extend_from_slice(&chunk[..chunk.len().min(remaining)]);
        if body.len() == 64 * 1024 {
            break;
        }
    }
    Ok(parse_error_body(&body))
}

pub(crate) async fn send(
    outgoing: RequestBuilder,
    cancel: &CancellationToken,
) -> Result<(Response, RetryHeaders), ProviderError> {
    let mut response = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(ProviderError::cancelled()),
        response = outgoing.send() => response.map_err(ProviderError::transport)?,
    };
    let hints = retry_headers(response.headers(), SystemTime::now());
    let json_body = response
        .headers()
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| {
            value
                .split(';')
                .next()
                .is_some_and(|mime| mime.trim() == "application/json")
        });
    if !response.status().is_success() || json_body {
        let status = response.status().as_u16();
        let body = error_body(&mut response, cancel).await?;
        return Err(classify(Some(status), &body, hints));
    }
    Ok((response, hints))
}

/// Reads a `/models` listing: `data[].id`, or a bare array of the same objects.
pub(crate) async fn list(
    outgoing: RequestBuilder,
    cancel: &CancellationToken,
) -> Result<Vec<String>, ProviderError> {
    let response = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(ProviderError::cancelled()),
        response = outgoing.send() => response.map_err(ProviderError::transport)?,
    };
    let status = response.status();
    let hints = retry_headers(response.headers(), SystemTime::now());
    let body = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(ProviderError::cancelled()),
        body = response.bytes() => body.map_err(ProviderError::transport)?,
    };
    let body: Value = if status.is_success() {
        serde_json::from_slice(&body).unwrap_or(Value::Null)
    } else {
        parse_error_body(&body)
    };
    if !status.is_success() {
        return Err(classify(Some(status.as_u16()), &body, hints));
    }
    let mut ids: Vec<String> = body
        .get("data")
        .unwrap_or(&body)
        .as_array()
        .ok_or_else(|| ProviderError::stream("the models response is not a list"))?
        .iter()
        .filter_map(|model| model.get("id")?.as_str().map(str::to_owned))
        .collect();
    ids.sort();
    ids.dedup();
    Ok(ids)
}

pub(crate) trait Decoder: Send + 'static {
    fn take_usage(&mut self) -> Option<tiechui_model::Usage>;
    fn accept(
        &mut self,
        name: &str,
        data: &str,
        hints: RetryHeaders,
    ) -> Result<Vec<StreamEvent>, ProviderError>;
    fn eof(&mut self) -> Result<Vec<StreamEvent>, ProviderError>;
    fn finished(&self) -> bool;
}

const FINAL_CHUNK_TIMEOUT: Duration = Duration::from_millis(100);
const FINAL_CHUNK_MAX_BYTES: usize = b"data: [DONE]\r\n\r\n".len();

fn is_chunked_response(response: &Response) -> bool {
    response
        .headers()
        .get_all(reqwest::header::TRANSFER_ENCODING)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .any(|token| token.trim().eq_ignore_ascii_case("chunked"))
}

async fn drain_chunked_tail<S, B, E>(mut body: S)
where
    S: futures::Stream<Item = Result<B, E>> + Unpin,
    B: AsRef<[u8]>,
{
    let _ = tokio::time::timeout(FINAL_CHUNK_TIMEOUT, async {
        let mut remaining = FINAL_CHUNK_MAX_BYTES;
        while let Some(Ok(chunk)) = body.next().await {
            let len = chunk.as_ref().len();
            if len == 0 || len > remaining {
                break;
            }
            remaining -= len;
        }
    })
    .await;
}

pub(crate) fn stream(
    response: Response,
    mut state: impl Decoder,
    hints: RetryHeaders,
    cancel: CancellationToken,
) -> BoxStream<'static, Result<StreamEvent, ProviderError>> {
    let chunked = is_chunked_response(&response);
    async_stream::stream! {
        let mut body = Box::pin(response.bytes_stream());
        let mut final_events = None;
        {
            let mut input = Box::pin((&mut body).eventsource());
            loop {
                let next = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => { yield Err(ProviderError::cancelled()); return; },
                    next = input.next() => next,
                };
                let eof = next.is_none();
                let events = match next {
                    Some(Ok(event)) => state.accept(&event.event, &event.data, hints),
                    Some(Err(_)) => Err(ProviderError::stream("failed to read SSE stream")),
                    None => state.eof(),
                };
                // Usage can accompany a refusal or malformed completed content. Preserve it
                // even when decoding the rest of that event fails.
                if let Some(usage) = state.take_usage() {
                    yield Ok(StreamEvent::Usage { usage });
                }
                let events = match events {
                    Ok(events) => events,
                    Err(error) => { yield Err(error); return; },
                };
                if !eof && state.finished() {
                    final_events = Some(events);
                    break;
                }
                for event in events {
                    if cancel.is_cancelled() { yield Err(ProviderError::cancelled()); return; }
                    yield Ok(event);
                }
                if eof {
                    break;
                }
            }
        }
        if let Some(events) = final_events {
            if chunked && !cancel.is_cancelled() {
                tokio::spawn(drain_chunked_tail(body));
            }
            for event in events {
                if cancel.is_cancelled() { yield Err(ProviderError::cancelled()); return; }
                yield Ok(event);
            }
        }
    }
    .boxed()
}
