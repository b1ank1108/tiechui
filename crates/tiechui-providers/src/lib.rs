//! Provider adapters own request encoding, streaming decoding, and error classification.

mod anthropic;
mod error;
pub mod estimate;
mod gemini;
mod openai;
mod presets;
pub mod pricing;
mod responses;
mod thinking;
mod transport;

#[cfg(feature = "testing")]
pub mod testing;

use async_trait::async_trait;
use futures::{StreamExt, stream::BoxStream};
use tiechui_config::{NetworkConfig, ProviderConfig, Wire};
use tiechui_model::{
    ModelCapabilities, ModelId, ModelRequest, OpaqueData, ReasoningLevel, StreamEvent, Usage,
};
use tokio_util::sync::CancellationToken;

pub use error::{ErrorKind, ProviderError, TerminalRejection, is_terminal_rejection_message};
pub use presets::{ModelPreset, apply_wire_defaults, default_thinking_for_wire, model_preset};
pub use pricing::{
    BillableTokens, LongContextTier, ModelPricing, TokenRates, estimate_cost_usd, model_pricing,
    normalize_model_id, resolve_cost_usd, resolve_usage_cost_usd,
};
pub use thinking::offered;
use transport::client_builder;

#[async_trait]
pub trait ModelProvider: Send + Sync {
    /// Price a cumulative usage snapshot using the returned model's configured rates.
    fn cost_nano_usd(&self, _model: &ModelId, _usage: Usage) -> Option<u64> {
        None
    }
    /// Unknown model ids have zero limits and are rejected by `stream`.
    fn capabilities(&self, model: &ModelId) -> ModelCapabilities;

    /// Configured models, by qualified id, in configuration order.
    fn models(&self) -> Vec<ModelId> {
        Vec::new()
    }

    /// Levels the model accepts in ascending order, `None` being off.
    fn thinking_levels(&self, model: &ModelId) -> Vec<Option<ReasoningLevel>> {
        let mut levels = vec![None];
        if self.capabilities(model).reasoning {
            levels.extend(ReasoningLevel::ALL.map(Some));
        }
        levels
    }

    /// The form of another model's tool call id that this wire accepts.
    fn normalize_tool_call_id(&self, id: &str) -> String {
        id.to_owned()
    }

    /// Whether error tool results may contain images directly.
    fn error_tool_images(&self) -> bool {
        true
    }

    /// How long an unused prompt-cache entry for this model stays reusable, when the wire defines it.
    /// `short_cache` requests use the message-breakpoint TTL instead of a longer prefix TTL.
    fn prompt_cache_ttl(
        &self,
        _model: &ModelId,
        _short_cache: bool,
    ) -> Option<std::time::Duration> {
        None
    }

    /// Whether disabling reasoning on a warm-cache request invalidates cached message prefixes.
    fn warm_cache_preserves_thinking(&self, _model: &ModelId) -> bool {
        false
    }

    /// Replay marker placed on a foreign model's tool call when the target wire requires
    /// migrating unsigned current-turn calls.
    fn foreign_tool_call_opaque(&self, _model: &ModelId) -> Option<OpaqueData> {
        None
    }

    async fn stream(
        &self,
        request: ModelRequest,
        cancel: CancellationToken,
    ) -> Result<BoxStream<'static, Result<StreamEvent, ProviderError>>, ProviderError>;
}

/// Model ids are qualified as `<name>/<model id>` using this provider entry's name.
pub fn from_config(
    name: &str,
    config: &ProviderConfig,
    network: &NetworkConfig,
) -> Result<Box<dyn ModelProvider>, ProviderError> {
    let key = api_key(config)?;
    let client = client(network, client_builder()).map_err(|e| redact_error(network, e))?;
    let provider =
        build_provider(name, config, &key, client).map_err(|e| redact_error(network, e))?;
    if network
        .proxy
        .as_deref()
        .is_some_and(tiechui_config::proxy_has_credentials)
    {
        Ok(Box::new(RedactedProvider {
            inner: provider,
            network: network.clone(),
        }))
    } else {
        Ok(provider)
    }
}

fn build_provider(
    name: &str,
    config: &ProviderConfig,
    key: &str,
    client: reqwest::Client,
) -> Result<Box<dyn ModelProvider>, ProviderError> {
    match config.wire {
        Wire::AnthropicMessages => Ok(Box::new(anthropic::Anthropic::new(
            name, config, key, client,
        )?)),
        Wire::OpenaiCompletions => Ok(Box::new(openai::Openai::new(name, config, key, client)?)),
        Wire::OpenaiResponses => Ok(Box::new(responses::Responses::new(
            name, config, key, client,
        )?)),
        Wire::GoogleGemini => Ok(Box::new(gemini::Gemini::new(name, config, key, client)?)),
    }
}

struct RedactedProvider {
    inner: Box<dyn ModelProvider>,
    network: NetworkConfig,
}

#[async_trait]
impl ModelProvider for RedactedProvider {
    fn cost_nano_usd(&self, model: &ModelId, usage: Usage) -> Option<u64> {
        self.inner.cost_nano_usd(model, usage)
    }
    fn capabilities(&self, model: &ModelId) -> ModelCapabilities {
        self.inner.capabilities(model)
    }
    fn models(&self) -> Vec<ModelId> {
        self.inner.models()
    }
    fn thinking_levels(&self, model: &ModelId) -> Vec<Option<ReasoningLevel>> {
        self.inner.thinking_levels(model)
    }
    fn normalize_tool_call_id(&self, id: &str) -> String {
        self.inner.normalize_tool_call_id(id)
    }
    fn error_tool_images(&self) -> bool {
        self.inner.error_tool_images()
    }
    fn prompt_cache_ttl(&self, model: &ModelId, short_cache: bool) -> Option<std::time::Duration> {
        self.inner.prompt_cache_ttl(model, short_cache)
    }
    fn warm_cache_preserves_thinking(&self, model: &ModelId) -> bool {
        self.inner.warm_cache_preserves_thinking(model)
    }
    fn foreign_tool_call_opaque(&self, model: &ModelId) -> Option<OpaqueData> {
        self.inner.foreign_tool_call_opaque(model)
    }
    async fn stream(
        &self,
        request: ModelRequest,
        cancel: CancellationToken,
    ) -> Result<BoxStream<'static, Result<StreamEvent, ProviderError>>, ProviderError> {
        let network = self.network.clone();
        let stream = self
            .inner
            .stream(request, cancel)
            .await
            .map_err(|e| redact_error(&network, e))?;
        Ok(stream
            .map(move |item| item.map_err(|e| redact_error(&network, e)))
            .boxed())
    }
}

/// The model ids the provider's `/models` endpoint lists, sorted.
pub async fn list_models(
    config: &ProviderConfig,
    network: &NetworkConfig,
    cancel: &CancellationToken,
) -> Result<Vec<String>, ProviderError> {
    match config.wire {
        Wire::GoogleGemini => list_gemini_models(config, network, cancel).await,
        Wire::AnthropicMessages => list_standard_models(config, "/messages", network, cancel).await,
        Wire::OpenaiCompletions => {
            list_standard_models(config, "/chat/completions", network, cancel).await
        }
        Wire::OpenaiResponses => list_standard_models(config, "/responses", network, cancel).await,
    }
}

/// For a `google-gemini` exact `#` endpoint that names a model in its path, returns that canonical model id.
pub fn bound_exact_model(config: &ProviderConfig) -> Option<String> {
    if config.wire != Wire::GoogleGemini {
        return None;
    }
    gemini::Endpoint::parse(config.base_url.as_deref())
        .ok()
        .and_then(|endpoint| endpoint.bound_model().map(str::to_owned))
}

async fn list_gemini_models(
    config: &ProviderConfig,
    network: &NetworkConfig,
    cancel: &CancellationToken,
) -> Result<Vec<String>, ProviderError> {
    let endpoint = gemini::Endpoint::parse(config.base_url.as_deref())
        .map_err(|e| redact_error(network, e))?;
    let url = endpoint
        .models_url()
        .map_err(|e| redact_error(network, e))?;
    let key = api_key(config)?;
    let builder = client_builder().timeout(std::time::Duration::from_secs(30));
    let client = client(network, builder).map_err(|e| redact_error(network, e))?;
    gemini::list_models(&endpoint, url, &key, client, cancel)
        .await
        .map_err(|e| redact_error(network, e))
}

async fn list_standard_models(
    config: &ProviderConfig,
    wire_suffix: &str,
    network: &NetworkConfig,
    cancel: &CancellationToken,
) -> Result<Vec<String>, ProviderError> {
    let config = &models_config(config, wire_suffix)?;
    let key = api_key(config)?;
    let builder = client_builder().timeout(std::time::Duration::from_secs(30));
    let client = client(network, builder).map_err(|e| redact_error(network, e))?;
    let request = if config.wire == Wire::AnthropicMessages {
        let transport = transport::Transport::new(
            "models",
            config,
            &key,
            client,
            anthropic::ROOT,
            "/models",
            "",
        )
        .map_err(|e| redact_error(network, e))?;
        transport
            .client
            .get(transport.endpoint)
            .header("x-api-key", transport.key)
            .header("anthropic-version", anthropic::VERSION)
            .query(&[("limit", "1000")])
    } else {
        let transport = transport::Transport::new(
            "models",
            config,
            &key,
            client,
            openai::ROOT,
            "/models",
            "Bearer ",
        )
        .map_err(|e| redact_error(network, e))?;
        transport
            .client
            .get(transport.endpoint)
            .header("authorization", transport.key)
    };
    transport::list(request, cancel)
        .await
        .map_err(|e| redact_error(network, e))
}

fn models_config(
    config: &ProviderConfig,
    wire_suffix: &str,
) -> Result<ProviderConfig, ProviderError> {
    let mut config = config.clone();
    if let Some(exact) = config.base_url.as_deref().and_then(|u| u.strip_suffix('#')) {
        let root = exact.strip_suffix(wire_suffix).ok_or_else(|| {
            ProviderError::new(
                ErrorKind::InvalidRequest,
                format!(
                    "cannot derive the models endpoint from a custom # URL that does not end with {wire_suffix}"
                ),
            )
        })?;
        config.base_url = Some(format!("{root}/models#"));
    }
    Ok(config)
}

fn redact_error(network: &NetworkConfig, mut err: ProviderError) -> ProviderError {
    err.message = network.redact(err.message);
    err
}

fn client(
    network: &NetworkConfig,
    builder: reqwest::ClientBuilder,
) -> Result<reqwest::Client, ProviderError> {
    network
        .apply(builder)
        .map_err(|e| ProviderError::new(ErrorKind::InvalidRequest, e))?
        .build()
        .map_err(ProviderError::transport)
}

fn api_key(config: &ProviderConfig) -> Result<String, ProviderError> {
    config
        .api_key()
        .map_err(|error| ProviderError::new(ErrorKind::Auth, error.to_string()))?
        .ok_or_else(|| ProviderError::new(ErrorKind::Auth, "api_key or api_key_env is required"))
}

#[cfg(test)]
mod tests;
