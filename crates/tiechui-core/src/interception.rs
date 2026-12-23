use futures::FutureExt;
use std::collections::BTreeMap;
use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;

use futures::StreamExt;
use tiechui_model::{ModelId, ModelRequest, ToolCall};
use tiechui_module_api::{
    BeforeToolCall, CancellationToken, InterceptorStage, RegisteredInterceptor, Registry,
    async_trait,
};
use tiechui_providers::ModelProvider;
use tiechui_tools::{
    Concurrency, ModelStream, Tool, ToolContext, ToolError, ToolInvoker, ToolOutput, ToolScheduler,
};

use crate::tool_window::{ResolvedTool, StubResolver};
use crate::{error_output, validation};

pub(crate) struct Invoker {
    pub registry: Arc<Registry>,
    pub scheduler: Arc<ToolScheduler>,
    pub model: Option<(ModelId, Arc<dyn ModelProvider>)>,
    pub providers: BTreeMap<String, Arc<dyn ModelProvider>>,
    pub session_path: Option<PathBuf>,
}

pub(crate) struct SessionInvoker {
    pub inner: Invoker,
    pub stub_resolver: StubResolver,
}

struct PinnedInvoker {
    pinned_name: String,
    pinned_tool: Arc<dyn Tool>,
    inner: Arc<dyn ToolInvoker>,
}

#[async_trait]
impl ToolInvoker for PinnedInvoker {
    fn get(&self, name: &str) -> Option<Arc<dyn Tool>> {
        if name == self.pinned_name {
            Some(Arc::clone(&self.pinned_tool))
        } else {
            self.inner.get(name)
        }
    }
    fn live_tools(&self) -> Option<Vec<Arc<dyn Tool>>> {
        self.inner.live_tools()
    }
    async fn invoke(&self, call: ToolCall, ctx: ToolContext) -> ToolOutput {
        self.inner.invoke(call, ctx).await
    }
    fn session_path(&self) -> Option<PathBuf> {
        self.inner.session_path()
    }
    fn model(&self) -> Option<ModelId> {
        self.inner.model()
    }
    async fn model_stream(
        &self,
        request: ModelRequest,
        cancel: CancellationToken,
    ) -> Result<ModelStream, ToolError> {
        self.inner.model_stream(request, cancel).await
    }
    async fn model_stream_on(
        &self,
        model: &str,
        request: ModelRequest,
        cancel: CancellationToken,
    ) -> Result<ModelStream, ToolError> {
        self.inner.model_stream_on(model, request, cancel).await
    }
}

async fn stream_on(
    provider: &Arc<dyn ModelProvider>,
    request: ModelRequest,
    cancel: CancellationToken,
) -> Result<ModelStream, ToolError> {
    let stream = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(ToolError("Operation aborted".into())),
        result = provider.stream(request, cancel.clone()) => result.map_err(|error| ToolError(error.to_string()))?,
    };
    Ok(stream
        .map(|event| event.map_err(|error| ToolError(error.to_string())))
        .boxed())
}

#[async_trait]
impl ToolInvoker for Invoker {
    fn get(&self, name: &str) -> Option<Arc<dyn Tool>> {
        self.registry.tools().get(name)
    }
    fn live_tools(&self) -> Option<Vec<Arc<dyn Tool>>> {
        Some(self.registry.tools().callable())
    }
    async fn invoke(&self, call: ToolCall, ctx: ToolContext) -> ToolOutput {
        execute_call(&self.registry, &self.scheduler, call, ctx).await
    }
    fn session_path(&self) -> Option<PathBuf> {
        self.session_path.clone()
    }
    fn model(&self) -> Option<ModelId> {
        self.model.as_ref().map(|(model, _)| model.clone())
    }
    async fn model_stream(
        &self,
        request: ModelRequest,
        cancel: CancellationToken,
    ) -> Result<ModelStream, ToolError> {
        let (_, provider) = self
            .model
            .as_ref()
            .ok_or_else(|| ToolError("Model access is unavailable".into()))?;
        stream_on(provider, request, cancel).await
    }
    async fn model_stream_on(
        &self,
        model: &str,
        mut request: ModelRequest,
        cancel: CancellationToken,
    ) -> Result<ModelStream, ToolError> {
        let (provider, _) = model
            .split_once('/')
            .ok_or_else(|| ToolError(format!("Expected <provider>/<id>, got {model}")))?;
        let provider = self
            .providers
            .get(provider)
            .ok_or_else(|| ToolError(format!("Provider {provider} is not loaded")))?;
        // Providers key their models by the full `<provider>/<id>`.
        request.model = ModelId(model.into());
        stream_on(provider, request, cancel).await
    }
}

#[async_trait]
impl ToolInvoker for SessionInvoker {
    fn get(&self, name: &str) -> Option<Arc<dyn Tool>> {
        self.stub_resolver.get_tool(name, self.inner.get(name))
    }
    fn live_tools(&self) -> Option<Vec<Arc<dyn Tool>>> {
        Some(
            self.stub_resolver
                .filter_live_tools(self.inner.registry.tools().callable()),
        )
    }
    async fn invoke(&self, call: ToolCall, ctx: ToolContext) -> ToolOutput {
        execute_call_with_stubs(
            &self.inner.registry,
            &self.inner.scheduler,
            Some(&self.stub_resolver),
            call,
            ctx,
        )
        .await
    }
    fn session_path(&self) -> Option<PathBuf> {
        self.inner.session_path()
    }
    fn model(&self) -> Option<ModelId> {
        self.inner.model()
    }
    async fn model_stream(
        &self,
        request: ModelRequest,
        cancel: CancellationToken,
    ) -> Result<ModelStream, ToolError> {
        self.inner.model_stream(request, cancel).await
    }
    async fn model_stream_on(
        &self,
        model: &str,
        request: ModelRequest,
        cancel: CancellationToken,
    ) -> Result<ModelStream, ToolError> {
        self.inner.model_stream_on(model, request, cancel).await
    }
}

enum BoundedOutcome<T> {
    Completed(T),
    Cancelled,
    TimedOut,
}

impl<T> BoundedOutcome<Result<T, ToolError>> {
    fn into_result(self) -> Result<T, ToolError> {
        match self {
            Self::Completed(result) => result,
            Self::Cancelled => Err(ToolError("Operation aborted".into())),
            Self::TimedOut => Err(ToolError("Tool interceptor timed out".into())),
        }
    }
}

async fn bounded<T>(
    registration: &RegisteredInterceptor,
    ctx: &ToolContext,
    callback: impl FnOnce(ToolContext) -> T,
) -> BoundedOutcome<<T as Future>::Output>
where
    T: Future,
{
    let mut callback_ctx = ctx.clone();
    callback_ctx.cancel = ctx.cancel.child_token();
    let cancel = callback_ctx.cancel.clone();
    let result = tokio::select! {
        biased;
        _ = ctx.cancel.cancelled() => BoundedOutcome::Cancelled,
        result = tokio::time::timeout(registration.timeout, callback(callback_ctx)) => match result {
            Ok(value) => BoundedOutcome::Completed(value),
            Err(_) => BoundedOutcome::TimedOut,
        },
    };
    cancel.cancel();
    result
}

/// The only dispatch path: local and future remote tools use the same registry.
pub(crate) async fn execute_call(
    registry: &Registry,
    scheduler: &ToolScheduler,
    call: ToolCall,
    ctx: ToolContext,
) -> ToolOutput {
    execute_call_with_stubs(registry, scheduler, None, call, ctx).await
}

pub(crate) async fn execute_call_with_stubs(
    registry: &Registry,
    scheduler: &ToolScheduler,
    stubs: Option<&StubResolver>,
    call: ToolCall,
    ctx: ToolContext,
) -> ToolOutput {
    execute_call_with_override(registry, scheduler, stubs, None, call, ctx).await
}

pub(crate) async fn execute_call_with_override(
    registry: &Registry,
    scheduler: &ToolScheduler,
    stubs: Option<&StubResolver>,
    tool_override: Option<Arc<dyn Tool>>,
    call: ToolCall,
    ctx: ToolContext,
) -> ToolOutput {
    // Settlement still runs after a tool panic, so leases cannot outlive the call.
    let mut output = match std::panic::AssertUnwindSafe(execute_inner(
        registry,
        scheduler,
        stubs,
        tool_override,
        call.clone(),
        ctx.clone(),
    ))
    .catch_unwind()
    .await
    {
        Ok(output) => output,
        Err(_) => {
            ctx.cancel.cancel();
            ToolOutput {
                details: Some(serde_json::json!({"panic":true})),
                ..error_output("Tool panicked; execution isolated.")
            }
        }
    };
    for registration in registry.interceptors() {
        let mut settlement = ctx.clone();
        settlement.cancel = tiechui_module_api::CancellationToken::new();
        if let Err(error) = bounded(registration, &settlement, |ctx| {
            registration.interceptor.settled(&call, ctx)
        })
        .await
        .into_result()
        {
            output = error_output(format!("Tool settlement failed: {error}"));
        }
    }
    output
}

async fn run_after_interceptors(
    registry: &Registry,
    skip_policy: bool,
    call: &ToolCall,
    mut output: ToolOutput,
    ctx: &ToolContext,
) -> ToolOutput {
    for registration in registry.interceptors() {
        if skip_policy && registration.interceptor.stage() == InterceptorStage::Policy {
            continue;
        }
        match bounded(registration, ctx, |ctx| {
            registration.interceptor.after(call, &output, ctx)
        })
        .await
        {
            BoundedOutcome::Cancelled => return output,
            other => match other.into_result() {
                Ok(Some(replacement)) => output = replacement,
                Ok(None) => {}
                Err(error) => {
                    return error_output(format!("Tool interceptor failed: {error}"));
                }
            },
        }
    }
    output
}

async fn run_stub_before_interceptors(
    registry: &Registry,
    call: &ToolCall,
    ctx: &ToolContext,
) -> Option<ToolOutput> {
    for registration in registry.interceptors() {
        if registration.interceptor.stage() != InterceptorStage::BeforePolicy {
            continue;
        }
        match bounded(registration, ctx, |ctx| {
            registration.interceptor.before(call, ctx)
        })
        .await
        .into_result()
        {
            Ok(BeforeToolCall::Allow | BeforeToolCall::Rewrite(_)) => {}
            Ok(BeforeToolCall::Deny(message)) => return Some(error_output(message)),
            Err(error) => return Some(error_output(format!("Tool interceptor failed: {error}"))),
        }
    }
    None
}

async fn execute_unavailable_stub(
    registry: &Registry,
    stub: Arc<dyn Tool>,
    call: &ToolCall,
    ctx: &ToolContext,
) -> ToolOutput {
    if let Some(denied) = run_stub_before_interceptors(registry, call, ctx).await {
        return denied;
    }
    let output = match stub.run(call.clone(), ctx.clone()).await {
        Ok(output) => output,
        Err(error) => error_output(error.to_string()),
    };
    run_after_interceptors(registry, true, call, output, ctx).await
}

fn resolve_tool(
    registry: &Registry,
    stubs: Option<&StubResolver>,
    tool_override: Option<Arc<dyn Tool>>,
    name: &str,
) -> ResolvedTool {
    if let Some(tool) = tool_override {
        return ResolvedTool::Live(tool);
    }
    let live = registry.tools().get(name);
    match stubs {
        Some(resolver) => resolver.resolve(name, live),
        None => match live {
            Some(tool) => ResolvedTool::Live(tool),
            None => ResolvedTool::Missing,
        },
    }
}

async fn run_before_interceptors(
    registry: &Registry,
    delegated: bool,
    resolved_tool: Option<&Arc<dyn Tool>>,
    call: &mut ToolCall,
    ctx: &ToolContext,
) -> Option<ToolOutput> {
    for registration in registry.interceptors() {
        if delegated && registration.interceptor.stage() == InterceptorStage::Policy {
            continue;
        }
        match bounded(registration, ctx, |ctx| {
            registration.interceptor.before(call, ctx)
        })
        .await
        .into_result()
        {
            Ok(BeforeToolCall::Allow) => {}
            Ok(BeforeToolCall::Deny(message)) => return Some(error_output(message)),
            Ok(BeforeToolCall::Rewrite(arguments)) => {
                call.arguments = arguments;
                let validation = match resolved_tool {
                    Some(tool) => validation::validate_tool(tool.as_ref(), call),
                    None => Err(format!("Tool {} not found", call.name)),
                };
                match validation {
                    Ok(arguments) => call.arguments = arguments,
                    Err(error) => return Some(error_output(error)),
                }
            }
            Err(error) => {
                return Some(error_output(format!("Tool interceptor failed: {error}")));
            }
        }
    }
    None
}

async fn dispatch_resolved_tool(
    scheduler: &ToolScheduler,
    resolved_tool: Option<&Arc<dyn Tool>>,
    call: &mut ToolCall,
    ctx: &ToolContext,
) -> ToolOutput {
    let Some(tool) = resolved_tool else {
        return error_output(format!("Tool {} not found", call.name));
    };
    let arguments = match validation::validate_tool(tool.as_ref(), call) {
        Ok(arguments) => arguments,
        Err(error) => return error_output(error),
    };
    call.arguments = arguments;
    if let Err(error) = tool.verify_dispatch() {
        return error_output(error.to_string());
    }
    match scheduler
        .run_resolved(Arc::clone(tool), call.clone(), ctx.clone())
        .await
    {
        Ok(output) => output,
        Err(error) => error_output(error.to_string()),
    }
}

async fn execute_inner(
    registry: &Registry,
    scheduler: &ToolScheduler,
    stubs: Option<&StubResolver>,
    tool_override: Option<Arc<dyn Tool>>,
    mut call: ToolCall,
    mut ctx: ToolContext,
) -> ToolOutput {
    let resolved_tool = match resolve_tool(registry, stubs, tool_override, &call.name) {
        ResolvedTool::Stub(stub) => {
            return execute_unavailable_stub(registry, stub, &call, &ctx).await;
        }
        ResolvedTool::Live(tool) => Some(tool),
        ResolvedTool::Missing => None,
    };
    if let (Some(tool), Some(inner)) = (&resolved_tool, ctx.invoker.take()) {
        ctx.invoker = Some(Arc::new(PinnedInvoker {
            pinned_name: call.name.clone(),
            pinned_tool: Arc::clone(tool),
            inner,
        }));
    }
    // Policies inspect coerced arguments whenever the original call is valid.
    if let Some(tool) = &resolved_tool
        && let Ok(arguments) = validation::validate_tool(tool.as_ref(), &call)
    {
        call.arguments = arguments;
    }
    let delegated = resolved_tool
        .as_ref()
        .is_some_and(|tool| tool.concurrency(&call.arguments) == Concurrency::Delegated);
    if let Some(denied) =
        run_before_interceptors(registry, delegated, resolved_tool.as_ref(), &mut call, &ctx).await
    {
        return denied;
    }
    let output = dispatch_resolved_tool(scheduler, resolved_tool.as_ref(), &mut call, &ctx).await;
    run_after_interceptors(registry, delegated, &call, output, &ctx).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use tiechui_config::{ModelConfig, ProviderConfig, Wire};
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

    #[tokio::test]
    async fn model_stream_on_reaches_another_loaded_provider() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                include_str!(
                    "../../tiechui-providers/tests/fixtures/openai-completions/plain_text.sse"
                ),
                "text/event-stream",
            ))
            .expect(1)
            .mount(&server)
            .await;
        let provider = tiechui_providers::testing::provider(
            "beta",
            &ProviderConfig {
                wire: Wire::OpenaiCompletions,
                base_url: Some(server.uri()),
                api_key: None,
                api_key_env: None,
                compat: Default::default(),
                models: vec![
                    serde_json::from_value::<ModelConfig>(
                        serde_json::json!({"id":"fast","context_window":200_000,"max_output":4096}),
                    )
                    .unwrap(),
                ],
            },
        )
        .unwrap();
        let invoker = Invoker {
            registry: Arc::new(Registry::default()),
            scheduler: Arc::new(ToolScheduler::default()),
            model: None,
            providers: BTreeMap::from([("beta".into(), Arc::from(provider))]),
            session_path: None,
        };
        let request = || ModelRequest {
            disable_cache: true,
            short_cache: false,
            temporary_tail: 0,
            cache_key: None,
            model: ModelId("alpha/heavy".into()),
            messages: vec![tiechui_model::Message {
                role: tiechui_model::Role::User,
                content: vec![tiechui_model::Content::Text {
                    text: "review".into(),
                    opaque: None,
                }],
                opaque: None,
            }],
            input_tokens: None,
            tools: vec![],
            forbid_tools: false,
            max_output: Some(16),
            reasoning: None,
        };
        let stream = invoker
            .model_stream_on("beta/fast", request(), CancellationToken::new())
            .await
            .unwrap();
        assert!(stream.collect::<Vec<_>>().await.iter().all(Result::is_ok));
        let received = server.received_requests().await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&received[0].body).unwrap();
        assert_eq!(body["model"], "fast");
        assert!(matches!(
            invoker
                .model_stream_on("gamma/fast", request(), CancellationToken::new())
                .await,
            Err(ToolError(message)) if message == "Provider gamma is not loaded"
        ));
    }
}
