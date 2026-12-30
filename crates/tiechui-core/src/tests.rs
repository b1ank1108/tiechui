use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures::stream::BoxStream;
use serde_json::json;
use tempfile::TempDir;
use tiechui_model::{ModelCapabilities, ModelId, OpaqueData, ToolSpec};
use tiechui_module_api::StaticContext;
use tiechui_tools::{Concurrency, Tool, ToolError, ToolRegistry};
use tokio::sync::oneshot;

use super::*;

enum Step {
    Panic,
    Event(StreamEvent),
    Error(ProviderError),
    Wait(oneshot::Receiver<()>),
}

struct Script {
    error: Option<ProviderError>,
    steps: VecDeque<Step>,
}

impl Script {
    fn events(events: Vec<StreamEvent>) -> Self {
        Self {
            error: None,
            steps: events.into_iter().map(Step::Event).collect(),
        }
    }

    fn error(kind: ErrorKind) -> Self {
        Self {
            error: Some(provider_error(kind, "scripted failure")),
            steps: VecDeque::new(),
        }
    }
}

struct FakeProvider {
    scripts: Mutex<VecDeque<Script>>,
    requests: mpsc::UnboundedSender<ModelRequest>,
}

#[async_trait]
impl ModelProvider for FakeProvider {
    fn cost_nano_usd(&self, model: &ModelId, usage: Usage) -> Option<u64> {
        (model.0 == "fake/a").then_some((usage.input + usage.output) * 1000)
    }

    fn capabilities(&self, _: &ModelId) -> ModelCapabilities {
        ModelCapabilities {
            context_window: 10000,
            max_output: 1000,
            reasoning: true,
            images: true,
        }
    }

    fn thinking_levels(&self, model: &ModelId) -> Vec<Option<ReasoningLevel>> {
        if model.0 == "empty" {
            vec![]
        } else if model.0 == "plain" {
            vec![None]
        } else {
            std::iter::once(None)
                .chain(ReasoningLevel::ALL.map(Some))
                .collect()
        }
    }

    async fn stream(
        &self,
        request: ModelRequest,
        _: CancellationToken,
    ) -> Result<BoxStream<'static, Result<StreamEvent, ProviderError>>, ProviderError> {
        self.requests.send(request).unwrap();
        let script = self
            .scripts
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected model request");
        if let Some(error) = script.error {
            return Err(error);
        }
        Ok(Box::pin(futures::stream::unfold(
            script.steps,
            |mut steps| async {
                loop {
                    match steps.pop_front()? {
                        Step::Panic => panic!("isolated provider fixture"),
                        Step::Wait(wait) => {
                            let _ = wait.await;
                        }
                        Step::Event(event) => return Some((Ok(event), steps)),
                        Step::Error(error) => return Some((Err(error), steps)),
                    }
                }
            },
        )))
    }
}

struct TestTool {
    spec: ToolSpec,
    gates: Mutex<HashMap<String, oneshot::Receiver<()>>>,
    started: mpsc::UnboundedSender<String>,
    finished: mpsc::UnboundedSender<String>,
    runs: AtomicUsize,
    arguments: Mutex<Vec<serde_json::Value>>,
    late: Mutex<Option<oneshot::Receiver<()>>>,
    late_sent: mpsc::UnboundedSender<()>,
}

#[async_trait]
impl Tool for TestTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }
    fn concurrency(&self, _: &serde_json::Value) -> Concurrency {
        Concurrency::Shared
    }

    async fn run(&self, call: ToolCall, ctx: ToolContext) -> Result<ToolOutput, ToolError> {
        assert!(!ctx.scope.thread_id.0.is_empty());
        assert!(!ctx.scope.turn_id.0.is_empty());
        assert!(ctx.cwd.is_absolute());
        self.runs.fetch_add(1, Ordering::SeqCst);
        self.arguments.lock().unwrap().push(call.arguments.clone());
        self.started.send(call.id.clone()).unwrap();
        let late = self.late.lock().unwrap().take();
        if let Some(wait) = late {
            let updates = ctx.updates.clone();
            let call_id = call.id.clone();
            let epoch = ctx.epoch;
            let sent = self.late_sent.clone();
            tokio::spawn(async move {
                let _ = wait.await;
                updates(ToolUpdate {
                    call_id,
                    epoch,
                    output: ToolOutput::text("stale update"),
                });
                let _ = sent.send(());
            });
        }
        let gate = self.gates.lock().unwrap().remove(&call.id);
        if let Some(gate) = gate {
            tokio::select! {
                biased;
                _ = ctx.cancel.cancelled() => return Err(ToolError("Operation aborted".into())),
                _ = gate => {}
            }
        }
        (ctx.updates)(ToolUpdate {
            call_id: call.id.clone(),
            epoch: ctx.epoch,
            output: ToolOutput::text("current update"),
        });
        self.finished.send(call.id.clone()).unwrap();
        if call.id == "fail" {
            Err(ToolError("tool failure".into()))
        } else {
            Ok(ToolOutput::text(call.id))
        }
    }
}

struct HarnessOptions {
    root: TempDir,
    home: PathBuf,
    cwd: PathBuf,
    retry: Arc<dyn RetryPolicy>,
    schema: serde_json::Value,
    compaction: tiechui_module_api::CompactionConfig,
    session: tiechui_module_api::SessionBudgetConfig,
    default_context: bool,
    media_cache: Option<Arc<media_retry::RejectedMediaCache>>,
}

impl HarnessOptions {
    fn temp(retry: Arc<dyn RetryPolicy>) -> Self {
        let root = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let home = root.path().join("home");
        let cwd = root.path().to_path_buf();
        Self {
            root,
            home,
            cwd,
            retry,
            schema: json!({"type": "object"}),
            compaction: tiechui_module_api::CompactionConfig {
                enabled: false,
                ..Default::default()
            },
            session: Default::default(),
            default_context: false,
            media_cache: None,
        }
    }
}

struct Harness {
    _root: TempDir,
    handle: SessionHandle,
    requests: mpsc::UnboundedReceiver<ModelRequest>,
    tool: Arc<TestTool>,
    started: mpsc::UnboundedReceiver<String>,
    finished: mpsc::UnboundedReceiver<String>,
    late_sent: mpsc::UnboundedReceiver<()>,
    thread: ThreadId,
    epoch: SessionEpoch,
    path: PathBuf,
    seen: Vec<Event>,
    shutdown: CancellationToken,
    next: u64,
    interactions: Interactions,
}

impl Harness {
    async fn new(scripts: Vec<Script>) -> Self {
        Self::with_retry(
            scripts,
            Arc::new(BoundedRetry {
                max_retries: 2,
                initial_delay: Duration::ZERO,
                max_delay: Duration::ZERO,
            }),
        )
        .await
    }

    async fn with_retry(scripts: Vec<Script>, retry: Arc<dyn RetryPolicy>) -> Self {
        Self::with_schema(
            scripts,
            retry,
            json!({"type":"object","properties":{"value":{"type":"string"}},"required":["value"]}),
        )
        .await
    }

    async fn with_schema(
        scripts: Vec<Script>,
        retry: Arc<dyn RetryPolicy>,
        schema: serde_json::Value,
    ) -> Self {
        Self::with_contributions(scripts, retry, schema, |_| {}).await
    }

    async fn with_contributions(
        scripts: Vec<Script>,
        retry: Arc<dyn RetryPolicy>,
        schema: serde_json::Value,
        configure: impl FnOnce(&mut Registry),
    ) -> Self {
        Self::with_compaction(
            scripts,
            retry,
            schema,
            configure,
            tiechui_module_api::CompactionConfig {
                enabled: false,
                ..Default::default()
            },
        )
        .await
    }

    async fn with_interactions(
        scripts: Vec<Script>,
        retry: Arc<dyn RetryPolicy>,
        schema: serde_json::Value,
        configure: impl FnOnce(&mut Registry, &Interactions),
    ) -> Self {
        let root = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let home = root.path().join("home");
        let cwd = root.path().to_path_buf();
        Self::with_workspace_inner(
            root,
            home,
            cwd,
            scripts,
            retry,
            schema,
            configure,
            tiechui_module_api::CompactionConfig {
                enabled: false,
                ..Default::default()
            },
            Default::default(),
        )
        .await
    }

    async fn with_compaction(
        scripts: Vec<Script>,
        retry: Arc<dyn RetryPolicy>,
        schema: serde_json::Value,
        configure: impl FnOnce(&mut Registry),
        compaction: tiechui_module_api::CompactionConfig,
    ) -> Self {
        let root = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let home = root.path().join("home");
        let cwd = root.path().to_path_buf();
        Self::with_workspace_inner(
            root,
            home,
            cwd,
            scripts,
            retry,
            schema,
            move |registry, _| configure(registry),
            compaction,
            Default::default(),
        )
        .await
    }

    async fn with_session_budget(
        scripts: Vec<Script>,
        retry: Arc<dyn RetryPolicy>,
        configure: impl FnOnce(&mut Registry),
        session: tiechui_module_api::SessionBudgetConfig,
    ) -> Self {
        let root = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let home = root.path().join("home");
        let cwd = root.path().to_path_buf();
        Self::with_workspace_inner(
            root,
            home,
            cwd,
            scripts,
            retry,
            json!({"type":"object"}),
            move |registry, _| configure(registry),
            tiechui_module_api::CompactionConfig {
                enabled: false,
                ..Default::default()
            },
            session,
        )
        .await
    }

    async fn with_workspace(
        root: TempDir,
        home: PathBuf,
        cwd: PathBuf,
        scripts: Vec<Script>,
        configure: impl FnOnce(&mut Registry),
    ) -> Self {
        Self::with_workspace_inner(
            root,
            home,
            cwd,
            scripts,
            Arc::new(BoundedRetry::default()),
            json!({"type":"object"}),
            move |registry, _| configure(registry),
            tiechui_module_api::CompactionConfig {
                enabled: false,
                ..Default::default()
            },
            Default::default(),
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn with_workspace_inner(
        root: TempDir,
        home: PathBuf,
        cwd: PathBuf,
        scripts: Vec<Script>,
        retry: Arc<dyn RetryPolicy>,
        schema: serde_json::Value,
        configure: impl FnOnce(&mut Registry, &Interactions),
        compaction: tiechui_module_api::CompactionConfig,
        session: tiechui_module_api::SessionBudgetConfig,
    ) -> Self {
        Self::spawn_with_provider(
            HarnessOptions {
                root,
                home,
                cwd,
                retry,
                schema,
                compaction,
                session,
                default_context: true,
                media_cache: None,
            },
            |requests| {
                Arc::new(FakeProvider {
                    scripts: Mutex::new(scripts.into()),
                    requests,
                })
            },
            configure,
        )
        .await
    }

    async fn spawn_with_provider(
        options: HarnessOptions,
        make_provider: impl FnOnce(mpsc::UnboundedSender<ModelRequest>) -> Arc<dyn ModelProvider>,
        configure: impl FnOnce(&mut Registry, &Interactions),
    ) -> Self {
        let HarnessOptions {
            root,
            home,
            cwd,
            retry,
            schema,
            compaction,
            session,
            default_context,
            media_cache,
        } = options;
        let store = tokio::task::spawn_blocking(move || {
            SessionStore::create(&home, &cwd, &CancellationToken::new()).unwrap()
        })
        .await
        .unwrap();
        let path = store.path().to_owned();
        let thread = ThreadId(store.header().id.clone());
        let (requests_tx, requests) = mpsc::unbounded_channel();
        let provider = make_provider(requests_tx);
        let (started_tx, started) = mpsc::unbounded_channel();
        let (finished_tx, finished) = mpsc::unbounded_channel();
        let (late_tx, late_sent) = mpsc::unbounded_channel();
        let tool = Arc::new(TestTool {
            spec: ToolSpec {
                name: "probe".into(),
                description: "Offline test tool".into(),
                input_schema: schema,
            },
            gates: Mutex::new(HashMap::new()),
            started: started_tx,
            finished: finished_tx,
            runs: AtomicUsize::new(0),
            arguments: Mutex::new(vec![]),
            late: Mutex::new(None),
            late_sent: late_tx,
        });
        let mut registry = Registry::default();
        registry.register_tool(tool.clone()).unwrap();
        if default_context {
            registry.register_context_provider(Arc::new(StaticContext(vec![
                "base\n".into(),
                "tool guidance".into(),
            ])));
        }
        let (interactions, inbox) = Interactions::new();
        configure(&mut registry, &interactions);
        let config = SessionConfig {
            compaction,
            session,
            model: origin("a"),
            thinking: None,
            providers: BTreeMap::from([("fake".into(), provider)]),
            registry,
            retry,
            interactions: Some(inbox),
            epoch: SessionEpoch(0),
            short_cache: false,
        };
        let shutdown = CancellationToken::new();
        let handle = match media_cache {
            Some(cache) => {
                SessionActor::spawn_with_media_cache(store, config, cache, shutdown.clone())
            }
            None => SessionActor::spawn(store, config, shutdown.clone()),
        };
        let mut harness = Self {
            _root: root,
            handle,
            requests,
            tool,
            started,
            finished,
            late_sent,
            thread,
            epoch: SessionEpoch(0),
            path,
            seen: vec![],
            shutdown,
            next: 0,
            interactions,
        };
        harness
            .until(|event| matches!(event, EventKind::ThreadStarted { .. }))
            .await;
        harness
    }

    async fn send(&mut self, op: Op) {
        self.next += 1;
        self.handle
            .submissions
            .send(Box::new(Submission {
                id: SubmissionId(self.next.to_string()),
                thread_id: self.thread.clone(),
                epoch: self.epoch,
                op,
            }))
            .await
            .unwrap();
    }

    async fn input(&mut self, text: &str, delivery: InputDelivery) {
        self.send(Op::UserInput {
            content: vec![InputContent::Text { text: text.into() }],
            delivery,
            client_id: None,
        })
        .await;
    }

    async fn until(&mut self, predicate: impl Fn(&EventKind) -> bool) -> Event {
        loop {
            let event = tokio::time::timeout(Duration::from_secs(5), self.handle.events.recv())
                .await
                .expect("actor event timeout")
                .unwrap();
            self.seen.push(event.clone());
            if predicate(&event.event) {
                return event;
            }
        }
    }

    async fn started_turn(&mut self) -> TurnId {
        let event = self
            .until(|event| matches!(event, EventKind::TurnStarted { .. }))
            .await;
        let EventKind::TurnStarted { turn } = event.event else {
            unreachable!()
        };
        turn.id
    }

    async fn end(&mut self, status: TurnStatus) {
        let event = self
            .until(|event| matches!(event, EventKind::TurnCompleted { .. }))
            .await;
        let EventKind::TurnCompleted { turn } = event.event else {
            unreachable!()
        };
        assert_eq!(turn.status, status);
    }

    async fn request(&mut self) -> ModelRequest {
        recv(&mut self.requests).await
    }

    async fn finish_completed_requests<const N: usize>(&mut self) -> [ModelRequest; N] {
        let mut requests = Vec::with_capacity(N);
        for _ in 0..N {
            requests.push(self.request().await);
        }
        self.end(TurnStatus::Completed).await;
        assert!(self.requests.try_recv().is_err());
        requests.try_into().unwrap()
    }

    fn gate_tool(&self, id: &str) -> oneshot::Sender<()> {
        let (send, receive) = oneshot::channel();
        self.tool.gates.lock().unwrap().insert(id.into(), receive);
        send
    }

    async fn snapshot(&self) -> SessionStore {
        let path = self.path.clone();
        tokio::task::spawn_blocking(move || {
            SessionStore::open_read_only(&path, &CancellationToken::new()).unwrap()
        })
        .await
        .unwrap()
    }

    async fn valid_transcript(&self) {
        let store = self.snapshot().await;
        let mut pending = HashSet::new();
        for entry in store.entries() {
            if let EntryKind::Message { message, model, .. } = &entry.kind {
                if message.role == Role::Assistant {
                    assert!(model.is_some());
                }
                for content in &message.content {
                    match content {
                        Content::ToolCall(call) => assert!(
                            pending.insert(call.id.clone()),
                            "duplicate call {}",
                            call.id
                        ),
                        Content::ToolResult(result) => assert!(
                            pending.remove(&result.call_id),
                            "unpaired result {}",
                            result.call_id
                        ),
                        _ => {}
                    }
                }
            }
        }
        assert!(pending.is_empty(), "dangling calls: {pending:?}");
    }

    async fn stop(self) {
        self.shutdown.cancel();
        tokio::time::timeout(Duration::from_secs(5), self.handle.task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }

    /// Stops the actor and spawns a new one on the persisted session file.
    async fn resume(
        &mut self,
        scripts: Vec<Script>,
        model: ModelRef,
        epoch: SessionEpoch,
    ) -> (
        SessionHandle,
        CancellationToken,
        mpsc::UnboundedReceiver<ModelRequest>,
    ) {
        self.shutdown.cancel();
        tokio::time::timeout(Duration::from_secs(5), &mut self.handle.task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let path = self.path.clone();
        let store = tokio::task::spawn_blocking(move || {
            SessionStore::open(&path, &CancellationToken::new()).unwrap()
        })
        .await
        .unwrap();
        let (requests, received) = mpsc::unbounded_channel();
        let provider = Arc::new(FakeProvider {
            scripts: Mutex::new(scripts.into()),
            requests,
        });
        let config = SessionConfig {
            compaction: Default::default(),
            session: Default::default(),
            model,
            thinking: None,
            providers: BTreeMap::from([("fake".into(), provider as Arc<dyn ModelProvider>)]),
            registry: Registry::default(),
            retry: Arc::new(BoundedRetry::default()),
            interactions: None,
            epoch,
            short_cache: false,
        };
        let shutdown = CancellationToken::new();
        let handle = SessionActor::spawn(store, config, shutdown.clone());
        (handle, shutdown, received)
    }
}

async fn recv<T>(receiver: &mut mpsc::UnboundedReceiver<T>) -> T {
    tokio::time::timeout(Duration::from_secs(5), receiver.recv())
        .await
        .unwrap()
        .unwrap()
}
fn origin(model: &str) -> ModelRef {
    ModelRef {
        provider: "fake".into(),
        model: ModelId(model.into()),
    }
}
fn call(id: &str) -> Content {
    Content::ToolCall(ToolCall {
        id: id.into(),
        name: "probe".into(),
        arguments: json!({"value":id}),
        opaque: None,
    })
}
fn finish(reason: StopReason) -> StreamEvent {
    StreamEvent::Finish {
        reason,
        usage: Usage {
            input: 3,
            output: 2,
            cache_read: 1,
            cache_write: 4,
            ..Default::default()
        },
    }
}
fn reply(content: Vec<Content>) -> Script {
    let reason = if content
        .iter()
        .any(|content| matches!(content, Content::ToolCall(_)))
    {
        StopReason::ToolUse
    } else {
        StopReason::EndTurn
    };
    let mut events: Vec<_> = content
        .into_iter()
        .enumerate()
        .map(|(index, content)| StreamEvent::ContentComplete {
            index: index as u32,
            content,
        })
        .collect();
    events.push(finish(reason));
    Script::events(events)
}
fn answer(text: &str) -> Script {
    reply(vec![text_content(text.into())])
}
fn users(request: &ModelRequest) -> Vec<String> {
    request
        .messages
        .iter()
        .filter(|message| message.role == Role::User)
        .map(|message| match &message.content[0] {
            Content::Text { text, .. } => text.clone(),
            _ => "image".into(),
        })
        .collect()
}
fn results(request: &ModelRequest) -> Vec<ToolResult> {
    request
        .messages
        .iter()
        .flat_map(|message| &message.content)
        .filter_map(|content| {
            if let Content::ToolResult(result) = content {
                Some(result.clone())
            } else {
                None
            }
        })
        .collect()
}

#[tokio::test]
async fn multi_step_loop_persists_origin_and_publishes_cumulative_usage() {
    let mut h = Harness::new(vec![
        reply(vec![call("a")]),
        reply(vec![call("b")]),
        answer("done"),
    ])
    .await;
    h.input("task", InputDelivery::Steer).await;
    let first = h.request().await;
    let second = h.request().await;
    let third = h.request().await;
    h.end(TurnStatus::Completed).await;
    assert_eq!(results(&second)[0].call_id, "a");
    assert_eq!(
        results(&third)
            .iter()
            .map(|result| &result.call_id)
            .collect::<Vec<_>>(),
        ["a", "b"]
    );
    assert_eq!(h.tool.runs.load(Ordering::SeqCst), 2);
    assert_eq!(first.messages[0], second.messages[0]);
    assert_eq!(second.messages[0], third.messages[0]);
    for request in [&first, &second, &third] {
        assert_eq!(request.cache_key.as_ref(), Some(&h.thread.0));
    }
    let usage: Vec<_> = h
        .seen
        .iter()
        .filter_map(|event| {
            if let EventKind::TokenUsageUpdated { total, .. } = event.event {
                Some(total)
            } else {
                None
            }
        })
        .collect();
    assert_eq!(
        usage.last().unwrap(),
        &TokenUsage {
            input: 9,
            output: 6,
            cache_read: 3,
            cache_write: 12,
            ..Default::default()
        }
    );
    assert_event_items(&h.seen);
    h.valid_transcript().await;
    h.stop().await;
}

#[tokio::test]
async fn parallel_calls_complete_out_of_order_but_results_keep_model_order() {
    let mut h = Harness::new(vec![reply(vec![call("a"), call("b")]), answer("done")]).await;
    let a = h.gate_tool("a");
    let b = h.gate_tool("b");
    h.input("parallel", InputDelivery::Steer).await;
    let mut started = vec![recv(&mut h.started).await, recv(&mut h.started).await];
    started.sort();
    assert_eq!(started, ["a", "b"]);
    b.send(()).unwrap();
    assert_eq!(recv(&mut h.finished).await, "b");
    a.send(()).unwrap();
    assert_eq!(recv(&mut h.finished).await, "a");
    h.request().await;
    let request = h.request().await;
    h.end(TurnStatus::Completed).await;
    assert_eq!(
        results(&request)
            .iter()
            .map(|result| result.call_id.as_str())
            .collect::<Vec<_>>(),
        ["a", "b"]
    );
    h.valid_transcript().await;
    h.stop().await;
}

#[tokio::test]
async fn interrupt_stream_persists_partial_and_pairs_unfinished_calls() {
    let (_release, gate) = oneshot::channel();
    let script = Script {
        error: None,
        steps: vec![
            Step::Event(StreamEvent::TextDelta {
                index: 0,
                delta: "partial".into(),
            }),
            Step::Event(StreamEvent::ToolCallStart {
                index: 1,
                id: "unfinished".into(),
                name: "probe".into(),
            }),
            Step::Event(StreamEvent::ToolCallArgumentsDelta {
                index: 1,
                delta: "{\"value\":".into(),
            }),
            Step::Wait(gate),
        ]
        .into(),
    };
    let mut h = Harness::new(vec![script, answer("next")]).await;
    h.send(Op::SetThinking {
        level: ThinkingLevel::Low,
    })
    .await;
    h.input("task", InputDelivery::Steer).await;
    let turn = h.started_turn().await;
    h.until(|event| matches!(event, EventKind::ItemDelta { delta, .. } if delta == "{\"value\":"))
        .await;
    h.send(Op::Interrupt { turn_id: turn }).await;
    h.end(TurnStatus::Interrupted).await;
    h.valid_transcript().await;
    let store = h.snapshot().await;
    assert!(store.entries().iter().any(|entry| matches!(
        entry.kind,
        EntryKind::Message {
            stop_reason: Some(StopReason::Cancelled),
            reasoning: Some(ReasoningLevel::Low),
            ..
        }
    )));
    assert!(
        store
            .build_context()
            .iter()
            .flat_map(|message| &message.content)
            .any(|content| matches!(content, Content::Text { text, .. } if text == "partial"))
    );
    assert!(store.build_context().iter().flat_map(|message| &message.content).any(|content| matches!(content, Content::ToolResult(result) if result.content == vec![text_content("Operation aborted".into())])));
    h.input("next", InputDelivery::Steer).await;
    h.request().await;
    let request = h.request().await;
    h.end(TurnStatus::Completed).await;
    assert_eq!(users(&request), ["task", "next"]);
    assert!(
        request
            .messages
            .iter()
            .all(|message| message.role != Role::Assistant && message.role != Role::Tool)
    );
    assert_eq!(h.tool.runs.load(Ordering::SeqCst), 0);
    h.stop().await;
}

#[tokio::test]
async fn interrupt_tools_preserves_completed_results_and_closes_cancelled_calls() {
    let mut h = Harness::new(vec![
        reply(vec![call("fast"), call("slow")]),
        answer("next"),
    ])
    .await;
    let _slow = h.gate_tool("slow");
    h.input("task", InputDelivery::Steer).await;
    let turn = h.started_turn().await;
    assert_eq!(recv(&mut h.finished).await, "fast");
    recv(&mut h.started).await;
    recv(&mut h.started).await;
    h.send(Op::Interrupt { turn_id: turn }).await;
    h.end(TurnStatus::Interrupted).await;
    h.valid_transcript().await;
    h.input("next", InputDelivery::Steer).await;
    h.request().await;
    let request = h.request().await;
    h.end(TurnStatus::Completed).await;
    let results = results(&request);
    assert_eq!(results[0].content, [text_content("fast".into())]);
    assert!(!results[0].is_error);
    assert_eq!(
        results[1].content,
        [text_content("Operation aborted".into())]
    );
    assert!(results[1].is_error);
    h.stop().await;
}

#[tokio::test]
async fn steering_reaches_next_boundary_and_follow_ups_wait_fifo_with_images() {
    let mut h = Harness::new(vec![
        reply(vec![call("wait")]),
        answer("steered1"),
        answer("steered2"),
        answer("follow1"),
        answer("follow2"),
    ])
    .await;
    let release = h.gate_tool("wait");
    h.input("task", InputDelivery::Steer).await;
    recv(&mut h.started).await;
    h.input("s1", InputDelivery::Steer).await;
    h.input("s2", InputDelivery::Steer).await;
    h.send(Op::UserInput {
        content: vec![
            InputContent::Text { text: "f1".into() },
            InputContent::Image {
                mime_type: "image/png".into(),
                data: "AA==".into(),
            },
        ],
        delivery: InputDelivery::FollowUp,
        client_id: None,
    })
    .await;
    h.input("f2", InputDelivery::FollowUp).await;
    release.send(()).unwrap();
    let mut requests = vec![];
    for _ in 0..5 {
        requests.push(h.request().await);
    }
    h.end(TurnStatus::Completed).await;
    h.end(TurnStatus::Completed).await;
    h.end(TurnStatus::Completed).await;
    assert_eq!(users(&requests[1]), ["task", "s1"]);
    assert_eq!(users(&requests[2]), ["task", "s1", "s2"]);
    assert_eq!(users(&requests[3]), ["task", "s1", "s2", "f1"]);
    assert_eq!(users(&requests[4]), ["task", "s1", "s2", "f1", "f2"]);
    let image = requests[3].messages.last().unwrap().content.last().unwrap();
    assert_eq!(
        image,
        &Content::Image {
            mime_type: "image/png".into(),
            data: "AA==".into()
        }
    );
    let queued = h
        .seen
        .iter()
        .find_map(|event| match &event.event {
            EventKind::QueueUpdated { follow_up, .. } => {
                follow_up.iter().find(|q| q.content.len() == 2)
            }
            _ => None,
        })
        .unwrap()
        .clone();
    let (mut resumed, shutdown, _) = h.resume(vec![], origin("a"), SessionEpoch(1)).await;
    let startup = tokio::time::timeout(Duration::from_secs(5), resumed.events.recv())
        .await
        .unwrap()
        .unwrap();
    let EventKind::ThreadStarted { thread, .. } = startup.event else {
        unreachable!()
    };
    let inputs: Vec<_> = thread.turns[1]
        .items
        .iter()
        .filter_map(|item| match item {
            Item::Known(KnownItem::UserMessage {
                message_id,
                content,
                ..
            }) => Some((message_id.as_ref(), content)),
            _ => None,
        })
        .collect();
    assert_eq!(inputs, [(Some(&queued.message_id), &queued.content)]);
    shutdown.cancel();
    resumed.task.await.unwrap().unwrap();
}

#[tokio::test]
async fn explicit_steer_during_pause_claims_only_the_selected_message_until_resume() {
    let mut h = Harness::new(vec![
        reply(vec![call("wait")]),
        answer("B received"),
        answer("A received"),
    ])
    .await;
    let release = h.gate_tool("wait");
    h.input("start", InputDelivery::FollowUp).await;
    recv(&mut h.started).await;
    h.send(Op::SetQueuePaused { paused: true }).await;
    h.input("A", InputDelivery::FollowUp).await;
    h.input("B", InputDelivery::FollowUp).await;
    let queued = h
        .until(|event| {
            matches!(event,
        EventKind::QueueUpdated { follow_up, paused: true, .. } if follow_up.len() == 2)
        })
        .await;
    let EventKind::QueueUpdated { follow_up, .. } = queued.event else {
        unreachable!()
    };
    let b = &follow_up[1].message_id;
    let send = Op::SendQueuedNow {
        message_id: b.clone(),
    };
    h.send(send.clone()).await;
    for op in [
        send,
        Op::DeleteQueued {
            message_id: b.clone(),
        },
        Op::EditQueued {
            message_id: b.clone(),
            text: "wrong".into(),
        },
        Op::MoveQueued {
            operation_id: "late".into(),
            message_id: follow_up[0].message_id.clone(),
            anchor_id: b.clone(),
            position: QueuePosition::After,
        },
    ] {
        let receipt = h
            .handle
            .state
            .register_receipt(SubmissionId((h.next + 1).to_string()))
            .unwrap();
        h.send(op).await;
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(5), receipt.recv())
                .await
                .unwrap(),
            SubmissionReceipt::QueueRejected(QueueError::InFlight)
        );
    }
    release.send(()).unwrap();
    h.end(TurnStatus::Completed).await;
    let _ = h.request().await;
    assert_eq!(users(&h.request().await), ["start", "B"]);
    let (view, _) = h.handle.state.resync();
    assert!(view.snapshot().iter().any(|event| matches!(&event.event,
        EventKind::QueueUpdated { paused: true, follow_up: remaining, .. } if remaining == &follow_up[..1])));
    h.send(Op::SetQueuePaused { paused: false }).await;
    h.end(TurnStatus::Completed).await;
    assert_eq!(users(&h.request().await), ["start", "B", "A"]);
    h.stop().await;
}

#[tokio::test]
async fn interrupted_shortcut_leaves_the_unconsumed_head_paused() {
    let mut h = Harness::new(vec![reply(vec![call("wait")]), answer("unexpected")]).await;
    let _wait = h.gate_tool("wait");
    h.input("start", InputDelivery::FollowUp).await;
    let turn_id = h.started_turn().await;
    recv(&mut h.started).await;
    h.send(Op::SetQueuePaused { paused: true }).await;
    h.input("A", InputDelivery::FollowUp).await;
    let queued = h
        .until(|e| {
            matches!(e, EventKind::QueueUpdated { follow_up, paused: true, .. }
                if follow_up.len() == 1)
        })
        .await;
    let EventKind::QueueUpdated { ref follow_up, .. } = queued.event else {
        unreachable!()
    };
    h.send(Op::SteerQueuedHead {
        turn_id: turn_id.clone(),
        message_id: follow_up[0].message_id.clone(),
    })
    .await;
    h.until(|e| {
        matches!(e, EventKind::QueueUpdated { follow_up, .. }
            if matches!(follow_up.as_slice(), [input] if input.state == QueuedInputState::Sending))
    })
    .await;
    h.send(Op::Interrupt { turn_id }).await;
    h.end(TurnStatus::Interrupted).await;
    let (view, _) = h.handle.state.resync();
    assert!(
        view.snapshot().iter().any(|e| e.event == queued.event),
        "an unconsumed shortcut must not start a new turn"
    );
    h.stop().await;
}

#[tokio::test]
async fn model_change_before_the_steer_boundary_releases_the_selected_message_in_place() {
    let mut h = Harness::new(vec![reply(vec![call("wait")]), answer("done")]).await;
    let release = h.gate_tool("wait");
    h.input("task", InputDelivery::Steer).await;
    recv(&mut h.started).await;
    h.send(Op::SetQueuePaused { paused: true }).await;
    h.input("A", InputDelivery::FollowUp).await;
    h.input("B", InputDelivery::FollowUp).await;
    let event = h
        .until(|kind| {
            matches!(kind, EventKind::QueueUpdated {
        paused: true, follow_up, ..
    } if follow_up.len() == 2)
        })
        .await;
    let EventKind::QueueUpdated { ref follow_up, .. } = event.event else {
        unreachable!()
    };
    let selected = follow_up[1].message_id.clone();
    h.send(Op::SendQueuedNow {
        message_id: selected.clone(),
    })
    .await;
    h.until(|kind| {
        matches!(kind, EventKind::QueueUpdated { steering, follow_up, .. }
        if steering.iter().chain(follow_up).any(|entry|
            entry.message_id == selected && entry.state == QueuedInputState::Sending))
    })
    .await;
    h.send(Op::SetModel {
        provider: "fake".into(),
        model: "b".into(),
    })
    .await;
    h.until(|kind| matches!(kind, EventKind::SessionUpdated { model, .. } if model.id == "b"))
        .await;
    release.send(()).unwrap();
    h.end(TurnStatus::Completed).await;
    let (view, _) = h.handle.state.resync();
    let after = view
        .snapshot()
        .into_iter()
        .find(|e| matches!(e.event, EventKind::QueueUpdated { .. }))
        .unwrap();
    assert_eq!(after.event, event.event);
    h.send(Op::DeleteQueued {
        message_id: selected,
    })
    .await;
    h.until(|kind| {
        matches!(kind, EventKind::QueueUpdated { follow_up: remaining, .. }
        if remaining == &follow_up[..1])
    })
    .await;
    h.stop().await;
}

#[tokio::test]
async fn queue_updates_are_published_and_retract_removes_only_unconsumed_inputs() {
    let mut h = Harness::new(vec![
        reply(vec![call("wait")]),
        answer("done"),
        answer("follow"),
    ])
    .await;
    let release = h.gate_tool("wait");
    h.input("task", InputDelivery::Steer).await;
    recv(&mut h.started).await;
    h.input("f1", InputDelivery::FollowUp).await;
    h.input("f2", InputDelivery::FollowUp).await;
    let event = h
        .until(|event| matches!(event, EventKind::QueueUpdated { follow_up, .. } if follow_up.len() == 2))
        .await;
    let EventKind::QueueUpdated {
        steering,
        follow_up,
        ..
    } = event.event
    else {
        unreachable!()
    };
    assert!(steering.is_empty());
    assert_eq!(follow_up[0].submission_id, SubmissionId("2".into()));
    h.send(Op::Retract {
        message_ids: vec![follow_up[0].message_id.clone(), MessageId("missing".into())],
    })
    .await;
    let event = h
        .until(|event| matches!(event, EventKind::InputRetracted { .. }))
        .await;
    assert_eq!(
        event.event,
        EventKind::InputRetracted {
            inputs: vec![QueuedInput {
                submission_id: SubmissionId("2".into()),
                content: vec![InputContent::Text { text: "f1".into() }],
                client_id: None,
                ..follow_up[0].clone()
            }],
        }
    );
    release.send(()).unwrap();
    let mut requests = vec![];
    for _ in 0..3 {
        requests.push(h.request().await);
    }
    h.end(TurnStatus::Completed).await;
    h.end(TurnStatus::Completed).await;
    assert_eq!(users(&requests[2]), ["task", "f2"]);
    h.stop().await;
}

#[tokio::test]
async fn retry_then_success_honors_retry_after() {
    let mut script = Script::error(ErrorKind::RateLimit);
    script.error.as_mut().unwrap().retry_after = Some(Duration::from_millis(30));
    let mut h = Harness::with_retry(
        vec![script, answer("success")],
        Arc::new(BoundedRetry {
            max_retries: 2,
            initial_delay: Duration::ZERO,
            max_delay: Duration::from_millis(100),
        }),
    )
    .await;
    h.input("task", InputDelivery::Steer).await;
    let first = h.request().await;
    let start = Instant::now();
    let second = h.request().await;
    assert!(start.elapsed() >= Duration::from_millis(25));
    assert_eq!(first, second);
    h.end(TurnStatus::Completed).await;
    h.stop().await;
}

#[tokio::test]
async fn manual_retry_keeps_context_and_finished_tools_and_has_one_attempt() {
    let partial = Script {
        error: None,
        steps: vec![
            Step::Event(StreamEvent::ContentComplete {
                index: 0,
                content: call("unfinished"),
            }),
            Step::Error(provider_error(
                ErrorKind::InvalidRequest,
                "partial request failed",
            )),
        ]
        .into(),
    };
    let mut h = Harness::new(vec![
        reply(vec![call("finished")]),
        partial,
        Script::error(ErrorKind::Overloaded),
        answer("recovered"),
    ])
    .await;
    h.input("original task", InputDelivery::Steer).await;
    h.request().await;
    let failed = h.request().await;
    h.end(TurnStatus::Failed).await;
    h.send(Op::Retry).await;
    assert_eq!(h.request().await, failed);
    h.end(TurnStatus::Failed).await;
    assert!(h.requests.try_recv().is_err());
    h.send(Op::Retry).await;
    assert_eq!(h.request().await, failed);
    h.end(TurnStatus::Completed).await;
    assert_eq!(h.tool.runs.load(Ordering::SeqCst), 1);
    h.send(Op::Retry).await;
    h.until(|event| matches!(event, EventKind::Error { message } if message == "No failed request to retry.")).await;
    assert!(h.requests.try_recv().is_err());
    h.valid_transcript().await;
    h.stop().await;
}

#[tokio::test]
async fn new_input_cancels_retry_wait_and_invalidates_the_old_failure() {
    let mut h = Harness::with_retry(
        vec![Script::error(ErrorKind::Overloaded), answer("new response")],
        Arc::new(BoundedRetry {
            max_retries: 3,
            initial_delay: Duration::from_secs(60),
            max_delay: Duration::from_secs(60),
        }),
    )
    .await;
    h.input("old task", InputDelivery::Steer).await;
    h.request().await;
    h.until(|event| {
        matches!(
            event,
            EventKind::RequestRetry {
                delay_ms: Some(_),
                ..
            }
        )
    })
    .await;
    h.input("new task", InputDelivery::FollowUp).await;
    h.end(TurnStatus::Interrupted).await;
    let request = h.request().await;
    assert_eq!(
        request
            .messages
            .iter()
            .filter(|message| message.role == Role::User)
            .count(),
        2
    );
    h.end(TurnStatus::Completed).await;
    h.send(Op::Reload).await;
    let event = h
        .until(|event| matches!(event, EventKind::ThreadStarted { .. }))
        .await;
    h.epoch = event.epoch;
    h.send(Op::Retry).await;
    h.until(|event| matches!(event, EventKind::Error { message } if message == "No failed request to retry.")).await;
    assert!(h.requests.try_recv().is_err());
    h.stop().await;
}

#[tokio::test]
async fn retry_after_reload_preserves_input_context_and_refreshes_request_context() {
    struct Context(Arc<AtomicUsize>);
    #[async_trait]
    impl tiechui_module_api::LifecycleInterceptor for Context {
        async fn on_event(
            &self,
            event: &LifecycleEvent,
            _: &tiechui_module_api::LifecycleContext,
            _: CancellationToken,
        ) -> Result<tiechui_module_api::LifecycleOutcome, ToolError> {
            let context = match event {
                LifecycleEvent::UserInput { .. } => {
                    self.0.fetch_add(1, Ordering::SeqCst);
                    vec!["input context".into()]
                }
                LifecycleEvent::BeforeRequest => vec!["request context".into()],
                _ => vec![],
            };
            Ok(tiechui_module_api::LifecycleOutcome {
                context,
                ..Default::default()
            })
        }
    }
    let inputs = Arc::new(AtomicUsize::new(0));
    let mut h = Harness::with_contributions(
        vec![
            Script::error(ErrorKind::InvalidRequest),
            answer("recovered"),
        ],
        Arc::new(BoundedRetry::default()),
        json!({"type":"object"}),
        |registry| {
            registry.register_lifecycle_interceptor(Arc::new(Context(inputs.clone())));
        },
    )
    .await;
    h.input("task", InputDelivery::Steer).await;
    let original = h.request().await;
    h.end(TurnStatus::Failed).await;
    h.send(Op::Reload).await;
    let event = h
        .until(|event| matches!(event, EventKind::ThreadStarted { .. }))
        .await;
    h.epoch = event.epoch;
    h.send(Op::Retry).await;
    assert_eq!(h.request().await, original);
    h.end(TurnStatus::Completed).await;
    assert_eq!(inputs.load(Ordering::SeqCst), 1);
    h.stop().await;
}

#[tokio::test]
async fn retry_now_consumes_scheduled_budget_and_interrupt_wait_can_retry() {
    for interrupt in [false, true] {
        let mut h = Harness::with_retry(
            vec![
                Script::error(ErrorKind::Overloaded),
                Script::error(ErrorKind::Overloaded),
            ],
            Arc::new(BoundedRetry {
                max_retries: 1,
                initial_delay: Duration::from_secs(60),
                max_delay: Duration::from_secs(60),
            }),
        )
        .await;
        h.input("original", InputDelivery::Steer).await;
        let failed = h.request().await;
        let turn_id = h.started_turn().await;
        h.until(|event| {
            matches!(
                event,
                EventKind::RequestRetry {
                    delay_ms: Some(_),
                    ..
                }
            )
        })
        .await;
        if interrupt {
            h.send(Op::Interrupt { turn_id }).await;
            h.end(TurnStatus::Interrupted).await;
        }
        h.send(Op::Retry).await;
        assert_eq!(h.request().await, failed);
        h.end(TurnStatus::Failed).await;
        assert!(h.requests.try_recv().is_err());
        h.stop().await;
    }
}

#[tokio::test]
async fn ambiguous_requests_retry_once_inside_the_shared_budget() {
    for (kinds, maximum, waits) in [
        (vec![ErrorKind::AmbiguousRequest], 3, vec![2000]),
        (
            vec![ErrorKind::AmbiguousRequest, ErrorKind::AmbiguousRequest],
            3,
            vec![2000],
        ),
        (
            vec![
                ErrorKind::Overloaded,
                ErrorKind::AmbiguousRequest,
                ErrorKind::Overloaded,
            ],
            2,
            vec![1, 2000],
        ),
        (
            vec![ErrorKind::Overloaded, ErrorKind::AmbiguousRequest],
            1,
            vec![1],
        ),
        (vec![ErrorKind::AmbiguousRequest], 0, vec![]),
    ] {
        let success = kinds.len() == waits.len();
        let mut scripts: Vec<_> = kinds.iter().copied().map(Script::error).collect();
        if success {
            scripts.push(answer("recovered"));
        }
        let mut h = Harness::with_retry(
            scripts,
            Arc::new(BoundedRetry {
                max_retries: maximum,
                initial_delay: Duration::from_millis(1),
                max_delay: Duration::from_secs(60),
            }),
        )
        .await;
        h.input("original task", InputDelivery::Steer).await;
        let original = h.request().await;
        for (index, delay) in waits.iter().enumerate() {
            let event = h
                .until(|event| {
                    matches!(
                        event,
                        EventKind::RequestRetry {
                            delay_ms: Some(_),
                            ..
                        }
                    )
                })
                .await;
            assert!(
                matches!(event.event, EventKind::RequestRetry { attempt, delay_ms: Some(actual), .. } if attempt == index as u32 + 1 && if *delay == 2000 { actual == 2000 } else { actual <= *delay })
            );
            if *delay == 2000 {
                h.send(Op::Retry).await;
            }
            assert_eq!(h.request().await, original);
        }
        h.end(if success {
            TurnStatus::Completed
        } else {
            TurnStatus::Failed
        })
        .await;
        assert!(h.requests.try_recv().is_err());
        h.stop().await;
    }
}

#[tokio::test]
async fn settings_changes_during_retry_wait_apply_without_cancelling_it() {
    let mut h = Harness::with_retry(
        vec![Script::error(ErrorKind::Overloaded), answer("recovered")],
        Arc::new(BoundedRetry {
            max_retries: 1,
            initial_delay: Duration::from_secs(1),
            max_delay: Duration::from_secs(1),
        }),
    )
    .await;
    h.input("task", InputDelivery::Steer).await;
    let first = h.request().await;
    h.until(|event| {
        matches!(
            event,
            EventKind::RequestRetry {
                delay_ms: Some(_),
                ..
            }
        )
    })
    .await;
    h.send(Op::SetModel {
        provider: "fake".into(),
        model: "b".into(),
    })
    .await;
    h.send(Op::SetThinking {
        level: ThinkingLevel::High,
    })
    .await;
    let second = h.request().await;
    assert_eq!(second.model, ModelId("b".into()));
    assert_eq!(second.reasoning, Some(ReasoningLevel::High));
    assert_eq!(second.messages, first.messages);
    h.end(TurnStatus::Completed).await;
    assert!(!h.seen.iter().any(|event| matches!(&event.event, EventKind::TurnCompleted { turn } if turn.status == TurnStatus::Interrupted)));
    h.stop().await;
}

#[tokio::test]
async fn ask_and_approvals_serialize_and_block_retry_until_interrupt() {
    let (_release, wait) = oneshot::channel();
    let mut h = Harness::new(vec![Script {
        error: None,
        steps: vec![Step::Wait(wait)].into(),
    }])
    .await;
    h.input("task", InputDelivery::Steer).await;
    let turn_id = h.started_turn().await;
    h.request().await;
    let interactions = h.interactions.clone();
    let mut ask = Box::pin(interactions.ask(
        ApprovalRequest::Questions {
            questions: vec![Question {
                id: "choice".into(),
                header: "Choice".into(),
                question: "Which?".into(),
                options: None,
                secret: false,
                fixed_options: false,
            }],
        },
        CancellationToken::new(),
    ));
    let mut permission = Box::pin(interactions.ask(
        ApprovalRequest::Permission {
            actor: None,
            call_id: "c".into(),
            tool: "bash".into(),
            arguments: json!({}),
            surface: "bash".into(),
            values: vec![],
            matched_pattern: None,
            origin: "test".into(),
            session_patterns: vec![],
            preview: None,
            reason: None,
        },
        CancellationToken::new(),
    ));
    assert!(futures::poll!(&mut ask).is_pending());
    assert!(futures::poll!(&mut permission).is_pending());
    h.until(|event| {
        matches!(
            event,
            EventKind::ApprovalRequested {
                request: ApprovalRequest::Questions { .. },
                ..
            }
        )
    })
    .await;
    h.send(Op::Retry).await;
    h.until(|event| matches!(event, EventKind::Error { message } if message == "Finish the current interaction before retrying.")).await;
    assert_eq!(
        h.seen
            .iter()
            .filter(|event| matches!(event.event, EventKind::ApprovalRequested { .. }))
            .count(),
        1
    );
    h.send(Op::Interrupt { turn_id }).await;
    assert_eq!(ask.await, Some(ApprovalDecision::Cancel));
    assert_eq!(permission.await, Some(ApprovalDecision::Cancel));
    h.end(TurnStatus::Interrupted).await;
    assert_eq!(
        h.seen
            .iter()
            .filter(|event| matches!(event.event, EventKind::ApprovalResolved { .. }))
            .count(),
        1
    );
    h.stop().await;
}

#[tokio::test]
async fn retry_after_partial_stream_does_not_repeat_completed_tools_or_replay_partial_blocks() {
    let failed = Script {
        error: None,
        steps: vec![
            Step::Event(StreamEvent::ContentComplete {
                index: 0,
                content: Content::Thinking {
                    text: "partial thought".into(),
                    redacted: false,
                    opaque: Some(OpaqueData("signature".into())),
                },
            }),
            Step::Event(StreamEvent::ContentComplete {
                index: 1,
                content: call("incomplete"),
            }),
            Step::Error(provider_error(ErrorKind::TransientNetwork, "stream failed")),
        ]
        .into(),
    };
    let mut h = Harness::new(vec![
        reply(vec![call("completed")]),
        failed,
        answer("success"),
    ])
    .await;
    h.input("task", InputDelivery::Steer).await;
    h.request().await;
    let before = h.request().await;
    let retry = h.request().await;
    h.end(TurnStatus::Completed).await;
    assert_eq!(before, retry);
    assert_eq!(h.tool.runs.load(Ordering::SeqCst), 1);
    h.valid_transcript().await;
    assert!(h.snapshot().await.build_context().iter().flat_map(|message| &message.content).any(|content| matches!(content, Content::ToolResult(result) if result.content == vec![text_content("No result provided".into())])));
    h.stop().await;
}

#[tokio::test]
async fn retry_exhausted_fails_after_bounded_attempts() {
    let mut h = Harness::new(
        (0..3)
            .map(|_| Script::error(ErrorKind::Overloaded))
            .collect(),
    )
    .await;
    h.input("task", InputDelivery::Steer).await;
    for _ in 0..3 {
        h.request().await;
    }
    h.end(TurnStatus::Failed).await;
    assert!(h.seen.iter().any(|event| matches!(&event.event, EventKind::Error { message } if message.contains("scripted failure"))));
    h.stop().await;
}

#[tokio::test]
async fn non_retryable_errors_end_the_turn_even_with_permissive_policy() {
    struct Always;
    impl RetryPolicy for Always {
        fn delay(&self, _: &ProviderError, _: u32) -> Option<Duration> {
            Some(Duration::ZERO)
        }
    }
    for kind in [
        ErrorKind::ContextOverflow,
        ErrorKind::Auth,
        ErrorKind::InvalidRequest,
        ErrorKind::Cancelled,
    ] {
        let mut h = Harness::with_retry(vec![Script::error(kind)], Arc::new(Always)).await;
        h.input("task", InputDelivery::Steer).await;
        h.request().await;
        h.end(if kind == ErrorKind::Cancelled {
            TurnStatus::Interrupted
        } else {
            TurnStatus::Failed
        })
        .await;
        if kind == ErrorKind::Cancelled {
            h.valid_transcript().await;
        } else {
            assert!(
                h.seen
                    .iter()
                    .any(|event| matches!(event.event, EventKind::Error { .. }))
            );
        }
        assert!(h.requests.try_recv().is_err());
        h.stop().await;
    }
}

#[tokio::test]
async fn interrupt_cancels_retry_backoff() {
    let retry = BoundedRetry {
        max_retries: 2,
        initial_delay: Duration::from_secs(3600),
        max_delay: Duration::from_secs(3600),
    };
    let mut h = Harness::with_retry(
        vec![Script::error(ErrorKind::TransientNetwork)],
        Arc::new(retry),
    )
    .await;
    h.input("task", InputDelivery::Steer).await;
    let turn = h.started_turn().await;
    h.request().await;
    h.send(Op::Interrupt { turn_id: turn }).await;
    h.end(TurnStatus::Interrupted).await;
    h.valid_transcript().await;
    assert!(h.requests.try_recv().is_err());
    h.stop().await;
}

#[tokio::test]
async fn invalid_arguments_unknown_tools_and_execution_errors_are_tool_results() {
    let mut invalid = call("invalid");
    if let Content::ToolCall(call) = &mut invalid {
        call.arguments = json!({});
    }
    let unknown = Content::ToolCall(ToolCall {
        id: "unknown".into(),
        name: "missing".into(),
        arguments: json!({}),
        opaque: None,
    });
    let mut h = Harness::new(vec![
        reply(vec![invalid, unknown, call("fail")]),
        answer("done"),
    ])
    .await;
    h.input("task", InputDelivery::Steer).await;
    h.request().await;
    let request = h.request().await;
    h.end(TurnStatus::Completed).await;
    let results = results(&request);
    assert!(results.iter().all(|result| result.is_error));
    let errors: serde_json::Value =
        serde_json::from_str(include_str!("../tests/fixtures/tool-errors.json")).unwrap();
    assert_eq!(
        results[0].content,
        [text_content(
            errors["validation"][0]["text"].as_str().unwrap().into()
        )]
    );
    assert_eq!(
        results[1].content,
        [text_content(errors["missing"].as_str().unwrap().into())]
    );
    assert_eq!(
        results[2].content,
        [text_content(errors["failed"].as_str().unwrap().into())]
    );
    assert_eq!(h.tool.runs.load(Ordering::SeqCst), 1);
    h.valid_transcript().await;
    h.stop().await;
}

#[tokio::test]
async fn truncated_tool_calls_are_failed_without_execution() {
    let script = Script::events(vec![
        StreamEvent::ContentComplete {
            index: 0,
            content: call("truncated"),
        },
        finish(StopReason::Length),
    ]);
    let mut h = Harness::new(vec![script, answer("done")]).await;
    h.input("task", InputDelivery::Steer).await;
    h.request().await;
    let request = h.request().await;
    h.end(TurnStatus::Completed).await;
    let errors: serde_json::Value =
        serde_json::from_str(include_str!("../tests/fixtures/tool-errors.json")).unwrap();
    assert_eq!(
        results(&request)[0].content,
        [text_content(errors["truncated"].as_str().unwrap().into())]
    );
    assert!(results(&request)[0].is_error);
    assert_eq!(h.tool.runs.load(Ordering::SeqCst), 0);
    h.valid_transcript().await;
    h.stop().await;
}

#[test]
fn retry_policy_has_exponential_cap_and_retry_after_floor() {
    let retry = BoundedRetry {
        max_retries: 4,
        initial_delay: Duration::from_secs(2),
        max_delay: Duration::from_secs(5),
    };
    let mut error = provider_error(ErrorKind::Overloaded, "busy");
    assert!(
        (Duration::from_secs(1)..=Duration::from_secs(2))
            .contains(&retry.delay(&error, 0).unwrap())
    );
    assert!(
        (Duration::from_secs(2)..=Duration::from_secs(4))
            .contains(&retry.delay(&error, 1).unwrap())
    );
    assert!(
        (Duration::from_millis(2500)..=Duration::from_secs(5))
            .contains(&retry.delay(&error, 2).unwrap())
    );
    error.retry_after = Some(Duration::from_secs(5));
    assert_eq!(retry.delay(&error, 3), Some(Duration::from_secs(5)));
    assert_eq!(retry.delay(&error, 4), None);
    error.retry_after = Some(Duration::from_secs(80));
    assert_eq!(retry.delay(&error, 0), Some(Duration::from_secs(80)));
    error.retry_after = Some(Duration::from_secs(121));
    assert_eq!(retry.delay(&error, 0), None);
}

#[tokio::test]
async fn retry_after_above_maximum_surfaces_error_without_retrying() {
    let mut script = Script::error(ErrorKind::RateLimit);
    script.error.as_mut().unwrap().retry_after = Some(Duration::from_secs(121));
    let mut h = Harness::with_retry(
        vec![script],
        Arc::new(BoundedRetry {
            max_retries: 2,
            initial_delay: Duration::ZERO,
            max_delay: Duration::from_secs(1),
        }),
    )
    .await;
    h.input("task", InputDelivery::Steer).await;
    h.request().await;
    h.end(TurnStatus::Failed).await;
    assert!(h.requests.try_recv().is_err());
    assert!(h.seen.iter().any(|event| matches!(&event.event, EventKind::Error { message } if message.contains("scripted failure"))));
    h.stop().await;
}

#[tokio::test]
async fn tool_receives_converted_arguments_while_transcript_keeps_original_call() {
    let schema = json!({"type":"object", "properties":{
        "value":{"type":"integer"}, "enabled":{"type":"boolean"}, "optional":{"type":"string"}
    }, "required":["value","enabled"]});
    let original = json!({"value":"5", "enabled":"true", "optional":null});
    let call = Content::ToolCall(ToolCall {
        id: "converted".into(),
        name: "probe".into(),
        arguments: original.clone(),
        opaque: None,
    });
    let mut h = Harness::with_schema(
        vec![reply(vec![call]), answer("done")],
        Arc::new(BoundedRetry::default()),
        schema,
    )
    .await;
    h.input("task", InputDelivery::Steer).await;
    h.request().await;
    let request = h.request().await;
    h.end(TurnStatus::Completed).await;
    assert_eq!(
        *h.tool.arguments.lock().unwrap(),
        [json!({"value":5,"enabled":true})]
    );
    let persisted = request
        .messages
        .iter()
        .flat_map(|message| &message.content)
        .find_map(|content| {
            if let Content::ToolCall(call) = content {
                Some(&call.arguments)
            } else {
                None
            }
        })
        .unwrap();
    assert_eq!(persisted, &original);
    h.valid_transcript().await;
    h.stop().await;
}

#[test]
fn protocol_thinking_levels_map_to_model_levels() {
    for (protocol, model) in [
        (ThinkingLevel::Off, None),
        (ThinkingLevel::Minimal, Some(ReasoningLevel::Minimal)),
        (ThinkingLevel::Low, Some(ReasoningLevel::Low)),
        (ThinkingLevel::Medium, Some(ReasoningLevel::Medium)),
        (ThinkingLevel::High, Some(ReasoningLevel::High)),
        (ThinkingLevel::Xhigh, Some(ReasoningLevel::Xhigh)),
        (ThinkingLevel::Max, Some(ReasoningLevel::Max)),
    ] {
        assert_eq!(thinking_level(protocol), model);
    }
}

#[test]
fn system_prompt_retains_order_whitespace_and_empty_fragments() {
    assert_eq!(
        assemble_system_prompt(&[" a\n".into(), "".into(), "b ".into()]),
        " a\n\n\n\n\nb "
    );
    assert_eq!(assemble_system_prompt(&[]), "");
}

#[tokio::test]
async fn validation_errors_match_fixtures() {
    let h = Harness::new(vec![]).await;
    let errors: serde_json::Value =
        serde_json::from_str(include_str!("../tests/fixtures/tool-errors.json")).unwrap();
    let mut registry = ToolRegistry::default();
    registry.register(h.tool.clone()).unwrap();
    for fixture in errors["validation"].as_array().unwrap() {
        let call = ToolCall {
            id: "validation".into(),
            name: "probe".into(),
            arguments: fixture["arguments"].clone(),
            opaque: None,
        };
        assert_eq!(
            validation::validate(&registry, &call).unwrap_err(),
            fixture["text"].as_str().unwrap()
        );
    }
    h.stop().await;
}

#[tokio::test]
async fn provider_cancelled_partial_call_gets_aborted_result() {
    let script = Script {
        error: None,
        steps: vec![
            Step::Event(StreamEvent::ContentComplete {
                index: 3,
                content: call("cancelled"),
            }),
            Step::Error(provider_error(ErrorKind::Cancelled, "cancelled")),
        ]
        .into(),
    };
    let mut h = Harness::new(vec![script]).await;
    h.input("task", InputDelivery::Steer).await;
    h.end(TurnStatus::Interrupted).await;
    h.valid_transcript().await;
    let errors: serde_json::Value =
        serde_json::from_str(include_str!("../tests/fixtures/tool-errors.json")).unwrap();
    let store = h.snapshot().await;
    let output = store
        .build_context()
        .into_iter()
        .flat_map(|message| message.content)
        .find_map(|content| {
            if let Content::ToolResult(result) = content {
                Some(result)
            } else {
                None
            }
        })
        .unwrap();
    assert_eq!(
        output.content,
        [text_content(errors["aborted"].as_str().unwrap().into())]
    );
    assert_eq!(h.tool.runs.load(Ordering::SeqCst), 0);
    h.stop().await;
}

#[tokio::test]
async fn thinking_is_clamped_per_model_and_the_requested_level_returns() {
    let mut h = Harness::new(vec![]).await;
    h.send(Op::SetThinking {
        level: ThinkingLevel::High,
    })
    .await;
    for model in ["plain", "empty", "b"] {
        h.send(Op::SetModel {
            provider: "fake".into(),
            model: model.into(),
        })
        .await;
    }
    let mut levels = Vec::new();
    for _ in 0..5 {
        let event = h
            .until(|event| matches!(event, EventKind::SessionUpdated { .. }))
            .await;
        if let EventKind::SessionUpdated {
            model, thinking, ..
        } = event.event
        {
            levels.push((model.id, thinking.unwrap(), model.thinking_levels.len()));
        }
    }
    assert_eq!(
        levels[1..],
        [
            ("a".into(), ThinkingLevel::High, 7),
            ("plain".into(), ThinkingLevel::Off, 1),
            ("empty".into(), ThinkingLevel::High, 0),
            ("b".into(), ThinkingLevel::High, 7),
        ]
    );
    h.stop().await;
}

#[tokio::test]
async fn historical_effort_survives_level_switch_and_reload() {
    fn efforts(store: &SessionStore) -> Vec<Option<ReasoningLevel>> {
        store
            .entries()
            .iter()
            .filter_map(|entry| match &entry.kind {
                EntryKind::Message {
                    message, reasoning, ..
                } if message.role == Role::Assistant => {
                    assert!(
                        serde_json::to_value(message)
                            .unwrap()
                            .get("reasoning")
                            .is_none()
                    );
                    assert_eq!(
                        serde_json::to_value(entry).unwrap()["reasoning"],
                        serde_json::to_value(reasoning).unwrap()
                    );
                    Some(*reasoning)
                }
                _ => None,
            })
            .collect()
    }
    let mut h = Harness::new(vec![
        answer("low reply"),
        answer("high reply"),
        answer("resumed"),
    ])
    .await;
    h.send(Op::SetThinking {
        level: ThinkingLevel::Low,
    })
    .await;
    h.input("first", InputDelivery::Steer).await;
    assert_eq!(h.request().await.reasoning, Some(ReasoningLevel::Low));
    h.end(TurnStatus::Completed).await;
    assert_eq!(efforts(&h.snapshot().await), [Some(ReasoningLevel::Low)]);
    h.send(Op::SetThinking {
        level: ThinkingLevel::High,
    })
    .await;
    h.input("second", InputDelivery::Steer).await;
    let request = h.request().await;
    assert_eq!(request.reasoning, Some(ReasoningLevel::High));
    h.end(TurnStatus::Completed).await;
    let expected = [Some(ReasoningLevel::Low), Some(ReasoningLevel::High)];
    assert_eq!(efforts(&h.snapshot().await), expected);
    h.send(Op::Reload).await;
    let event = h
        .until(|event| matches!(event, EventKind::ThreadStarted { .. }))
        .await;
    h.epoch = event.epoch;
    assert_eq!(efforts(&h.snapshot().await), expected);
    h.input("third", InputDelivery::Steer).await;
    let request = h.request().await;
    assert_eq!(request.reasoning, Some(ReasoningLevel::High));
    assert_eq!(
        request
            .messages
            .iter()
            .filter(|message| message.role == Role::Assistant)
            .count(),
        2
    );
    h.end(TurnStatus::Completed).await;
    assert_eq!(
        efforts(&h.snapshot().await),
        [
            Some(ReasoningLevel::Low),
            Some(ReasoningLevel::High),
            Some(ReasoningLevel::High)
        ]
    );
    h.stop().await;
}

#[tokio::test]
async fn prompts_show_one_at_a_time_and_end_when_withdrawn_answered_or_reset() {
    let mut h = Harness::new(vec![]).await;
    let interactions = h.interactions.clone();
    let ask = |message: &str, cancel: &CancellationToken| {
        Box::pin(interactions.ask(
            ApprovalRequest::Elicitation {
                server: "docs".into(),
                request: json!({ "message": message }),
            },
            cancel.clone(),
        ))
    };
    let withdrawn = CancellationToken::new();
    let never = CancellationToken::new();
    let mut first = ask("first", &never);
    let mut second = ask("second", &withdrawn);
    let mut third = ask("third", &never);
    for pending in [&mut first, &mut second, &mut third] {
        assert!(futures::poll!(pending).is_pending());
    }
    let next_prompt = async |h: &mut Harness| {
        h.until(|event| {
            matches!(
                event,
                EventKind::ApprovalRequested { .. } | EventKind::ApprovalResolved { .. }
            )
        })
        .await
        .event
    };
    let EventKind::ApprovalRequested {
        approval_id: first_id,
        request: ApprovalRequest::Elicitation { request, .. },
        turn_id: None,
    } = next_prompt(&mut h).await
    else {
        panic!("expected first elicitation prompt");
    };
    assert_eq!(request["message"], "first");
    let prefix = first_id
        .0
        .strip_suffix("-1")
        .expect("approval id ends with -1")
        .to_owned();
    let second_id = ApprovalId(format!("{prefix}-2"));
    withdrawn.cancel();
    assert_eq!(second.await, None);
    for approval_id in [second_id, first_id.clone()] {
        h.send(Op::ApprovalResponse {
            approval_id,
            turn_id: None,
            decision: ApprovalDecision::Accept { content: None },
        })
        .await;
    }
    assert_eq!(
        first.await,
        Some(ApprovalDecision::Accept { content: None })
    );
    assert_eq!(
        next_prompt(&mut h).await,
        EventKind::ApprovalResolved {
            approval_id: first_id
        }
    );
    let EventKind::ApprovalRequested {
        approval_id: third_id,
        request: ApprovalRequest::Elicitation { request, .. },
        turn_id: None,
    } = next_prompt(&mut h).await
    else {
        panic!("expected third elicitation prompt");
    };
    assert_eq!(request["message"], "third");
    assert_eq!(third_id.0, format!("{prefix}-3"));
    h.send(Op::Reload).await;
    assert_eq!(third.await, Some(ApprovalDecision::Cancel));
    assert_eq!(
        next_prompt(&mut h).await,
        EventKind::ApprovalResolved {
            approval_id: third_id
        }
    );
    h.stop().await;
}

#[test]
fn clamping_prefers_the_nearest_higher_level() {
    use ReasoningLevel as R;
    let supported = [Some(R::Low), Some(R::High), Some(R::Max)];
    assert_eq!(crate::clamp(None, &supported), Some(R::Low));
    assert_eq!(crate::clamp(Some(R::Medium), &supported), Some(R::High));
    assert_eq!(crate::clamp(Some(R::Xhigh), &supported), Some(R::Max));
    assert_eq!(
        crate::clamp(Some(R::Max), &[None, Some(R::Low)]),
        Some(R::Low)
    );
    assert_eq!(crate::clamp(Some(R::High), &[None]), None);
}

#[tokio::test]
async fn model_and_thinking_changes_survive_reload_and_resume_without_changing_origin() {
    let (release, gate) = oneshot::channel();
    let held = Script {
        error: None,
        steps: vec![
            Step::Event(StreamEvent::TextDelta {
                index: 0,
                delta: "old model".into(),
            }),
            Step::Wait(gate),
            Step::Event(finish(StopReason::EndTurn)),
        ]
        .into(),
    };
    let mut h = Harness::new(vec![held, answer("new model"), answer("reloaded")]).await;
    h.input("task", InputDelivery::Steer).await;
    h.request().await;
    h.until(|event| matches!(event, EventKind::ItemDelta { .. }))
        .await;
    h.send(Op::SetModel {
        provider: "fake".into(),
        model: "b".into(),
    })
    .await;
    h.send(Op::SetThinking {
        level: ThinkingLevel::High,
    })
    .await;
    h.send(Op::SetModel {
        provider: "missing".into(),
        model: "invalid".into(),
    })
    .await;
    h.until(|event| matches!(event, EventKind::Error { .. }))
        .await;
    release.send(()).unwrap();
    h.end(TurnStatus::Completed).await;
    let store = h.snapshot().await;
    let origins: Vec<_> = store
        .entries()
        .iter()
        .filter_map(|entry| match &entry.kind {
            EntryKind::Message {
                message,
                model,
                reasoning,
                ..
            } if message.role == Role::Assistant => {
                assert_eq!(*reasoning, None);
                model.as_ref()
            }
            _ => None,
        })
        .collect();
    assert_eq!(origins, [&origin("a")]);
    h.input("next", InputDelivery::Steer).await;
    let request = h.request().await;
    h.end(TurnStatus::Completed).await;
    assert_eq!(request.model, ModelId("b".into()));
    assert_eq!(request.reasoning, Some(ReasoningLevel::High));
    h.send(Op::Reload).await;
    let event = h
        .until(|event| matches!(event, EventKind::ThreadStarted { .. }))
        .await;
    assert_eq!(event.epoch, SessionEpoch(1));
    h.epoch = event.epoch;
    h.input("reload", InputDelivery::Steer).await;
    let reloaded = h.request().await;
    h.end(TurnStatus::Completed).await;
    assert_eq!(reloaded.model, ModelId("b".into()));
    assert_eq!(reloaded.reasoning, Some(ReasoningLevel::High));
    // Reopen in a new actor with conflicting defaults; persisted settings must win.
    let (mut resumed, shutdown, mut rx) = h
        .resume(
            vec![answer("resumed")],
            origin("wrong-default"),
            SessionEpoch(4),
        )
        .await;
    let initial = resumed.events.recv().await.unwrap();
    let EventKind::ThreadStarted { thread, .. } = initial.event else {
        panic!("expected ThreadStarted");
    };
    assert_eq!(
        (initial.epoch, thread.epoch),
        (SessionEpoch(4), SessionEpoch(4))
    );
    let transcript: Vec<_> = thread
        .turns
        .iter()
        .map(|turn| {
            turn.items
                .iter()
                .map(|item| match item {
                    Item::Known(KnownItem::UserMessage { content, .. }) => match &content[0] {
                        InputContent::Text { text } => format!("user:{text}"),
                        InputContent::Image { .. } | InputContent::ImageRef { .. } => {
                            "user:image".into()
                        }
                    },
                    Item::Known(KnownItem::AssistantMessage { text, .. }) => {
                        format!("assistant:{text}")
                    }
                    other => format!("{other:?}"),
                })
                .collect::<Vec<_>>()
        })
        .collect();
    assert_eq!(
        transcript,
        [
            ["user:task", "assistant:old model"],
            ["user:next", "assistant:new model"],
            ["user:reload", "assistant:reloaded"],
        ]
    );
    let usage = TokenUsage {
        input: 3,
        output: 2,
        cache_read: 1,
        cache_write: 4,
        ..Default::default()
    };
    for (index, turn) in thread.turns.iter().enumerate() {
        let count = (index + 1) as u64;
        assert_eq!(
            resumed.events.recv().await.unwrap().event,
            EventKind::TokenUsageUpdated {
                turn_id: turn.id.clone(),
                last: usage,
                total: TokenUsage {
                    input: 3 * count,
                    output: 2 * count,
                    cache_read: count,
                    cache_write: 4 * count,
                    ..Default::default()
                },
                turn_total: Some(usage),
            }
        );
    }
    assert_eq!(
        resumed.events.recv().await.unwrap().event,
        EventKind::SessionUpdated {
            model: ModelInfo {
                provider: "fake".into(),
                id: "b".into(),
                context_window: 10000,
                reasoning: true,
                runtime_options: None,
                thinking_levels: vec![
                    ThinkingLevel::Off,
                    ThinkingLevel::Minimal,
                    ThinkingLevel::Low,
                    ThinkingLevel::Medium,
                    ThinkingLevel::High,
                    ThinkingLevel::Xhigh,
                    ThinkingLevel::Max,
                ],
            },
            thinking: Some(ThinkingLevel::High),
            runtime_options: None,
            context: Some(usage),
            total: TokenUsage {
                input: 9,
                output: 6,
                cache_read: 3,
                cache_write: 12,
                ..Default::default()
            },
        }
    );
    assert!(rx.try_recv().is_err(), "resume must not request the model");
    resumed
        .submissions
        .send(Box::new(Submission {
            id: SubmissionId("resume".into()),
            thread_id: h.thread.clone(),
            epoch: SessionEpoch(4),
            op: Op::UserInput {
                content: vec![InputContent::Text {
                    text: "resume".into(),
                }],
                delivery: InputDelivery::Steer,
                client_id: None,
            },
        }))
        .await
        .unwrap();
    let request = recv(&mut rx).await;
    assert_eq!(request.model, ModelId("b".into()));
    assert_eq!(request.reasoning, Some(ReasoningLevel::High));
    loop {
        if matches!(
            resumed.events.recv().await.unwrap().event,
            EventKind::TurnCompleted { .. }
        ) {
            break;
        }
    }
    shutdown.cancel();
    resumed.task.await.unwrap().unwrap();
}

#[tokio::test]
async fn branch_interrupts_old_work_and_restores_selected_settings_and_context() {
    let (_release, gate) = oneshot::channel();
    let held = Script {
        error: None,
        steps: vec![
            Step::Event(StreamEvent::TextDelta {
                index: 0,
                delta: "partial".into(),
            }),
            Step::Wait(gate),
        ]
        .into(),
    };
    let mut h = Harness::new(vec![held, answer("new branch")]).await;
    h.input("old branch", InputDelivery::Steer).await;
    h.until(|event| matches!(event, EventKind::ItemDelta { .. }))
        .await;
    h.send(Op::SetModel {
        provider: "fake".into(),
        model: "b".into(),
    })
    .await;
    h.send(Op::SetThinking {
        level: ThinkingLevel::Max,
    })
    .await;
    h.send(Op::Branch {
        entry_id: h.thread.0.clone(),
    })
    .await;
    h.end(TurnStatus::Interrupted).await;
    h.valid_transcript().await;
    let event = h
        .until(|event| matches!(event, EventKind::ThreadStarted { .. }))
        .await;
    assert_eq!(event.epoch, SessionEpoch(1));
    // An input carrying the previous epoch must be discarded.
    h.input("stale input", InputDelivery::Steer).await;
    h.epoch = event.epoch;
    h.input("new branch", InputDelivery::Steer).await;
    h.request().await;
    let request = h.request().await;
    h.end(TurnStatus::Completed).await;
    assert_eq!(users(&request), ["new branch"]);
    assert_eq!(request.model, ModelId("a".into()));
    assert_eq!(request.reasoning, None);
    h.stop().await;
}

#[tokio::test]
async fn asynchronous_tool_update_from_old_epoch_is_discarded_during_new_turn() {
    let mut h = Harness::new(vec![
        reply(vec![call("same-id")]),
        answer("old"),
        reply(vec![call("same-id")]),
        answer("new"),
    ])
    .await;
    let (release_late, late) = oneshot::channel();
    *h.tool.late.lock().unwrap() = Some(late);
    h.input("old", InputDelivery::Steer).await;
    h.end(TurnStatus::Completed).await;
    recv(&mut h.started).await;
    h.send(Op::Reload).await;
    let event = h
        .until(|event| matches!(event, EventKind::ThreadStarted { .. }))
        .await;
    h.epoch = event.epoch;
    let release_current = h.gate_tool("same-id");
    h.input("new", InputDelivery::Steer).await;
    recv(&mut h.started).await;
    release_late.send(()).unwrap();
    recv(&mut h.late_sent).await;
    release_current.send(()).unwrap();
    h.end(TurnStatus::Completed).await;
    assert!(!h.seen.iter().any(|event| matches!(&event.event, EventKind::ItemDelta { delta, .. } if delta.contains("stale update"))));
    assert!(h.seen.iter().any(|event| event.epoch == SessionEpoch(1) && matches!(&event.event, EventKind::ItemDelta { delta, .. } if delta.contains("current update"))));
    h.valid_transcript().await;
    h.stop().await;
}

#[tokio::test]
async fn streamed_item_ids_match_started_delta_and_completed_events() {
    let script = Script::events(vec![
        StreamEvent::TextDelta {
            index: 7,
            delta: "a".into(),
        },
        StreamEvent::TextDelta {
            index: 7,
            delta: "b".into(),
        },
        StreamEvent::ContentComplete {
            index: 7,
            content: text_content("ab".into()),
        },
        finish(StopReason::EndTurn),
    ]);
    let mut h = Harness::new(vec![script]).await;
    h.input("task", InputDelivery::Steer).await;
    h.end(TurnStatus::Completed).await;
    assert_event_items(&h.seen);
    h.stop().await;
}

fn assert_event_items(events: &[Event]) {
    let mut open = HashSet::new();
    for event in events {
        match &event.event {
            EventKind::ItemStarted {
                item: Item::Known(item),
                ..
            } => assert!(open.insert(item_id(item))),
            EventKind::ItemDelta { item_id, .. } => assert!(open.contains(item_id)),
            EventKind::ItemCompleted {
                item: Item::Known(item),
                ..
            } => assert!(open.remove(&item_id(item))),
            _ => {}
        }
    }
    assert!(open.is_empty());
}

#[path = "extension_tests.rs"]
mod extensions;

#[path = "hooks_tests.rs"]
mod hooks_tests;

struct Echo;

#[async_trait]
impl tiechui_module_api::Command for Echo {
    fn info(&self) -> CommandInfo {
        CommandInfo {
            name: "echo".into(),
            description: "Echo arguments".into(),
            argument_hint: None,
            kind: Default::default(),
        }
    }
    async fn run(&self, arguments: &str, _: CancellationToken) -> Result<String, ToolError> {
        Ok(format!("args: {arguments}"))
    }
}

struct Template;

#[async_trait]
impl tiechui_module_api::Command for Template {
    fn info(&self) -> CommandInfo {
        CommandInfo {
            name: "template".into(),
            description: "Send a prompt".into(),
            argument_hint: None,
            kind: Default::default(),
        }
    }
    fn allows_busy(&self, _: &str) -> bool {
        true
    }
    fn interactive(&self) -> bool {
        true
    }
    async fn run(&self, _: &str, _: CancellationToken) -> Result<String, ToolError> {
        unreachable!()
    }
    async fn session_run(
        &self,
        arguments: &str,
        session: tiechui_module_api::CommandSession,
        _: CancellationToken,
    ) -> Result<String, ToolError> {
        let text = format!("expanded {arguments}");
        let content = vec![InputContent::Text { text }];
        session
            .host
            .apply(tiechui_module_api::SessionEffect::Submit { content })
            .await?;
        Ok(String::new())
    }
}

#[tokio::test]
async fn submitted_command_input_runs_now_when_idle_and_follows_a_running_turn() {
    let mut h = Harness::with_contributions(
        vec![
            answer("one"),
            reply(vec![call("wait")]),
            answer("two"),
            answer("three"),
        ],
        Arc::new(BoundedRetry::default()),
        json!({"type":"object","properties":{"value":{"type":"string"}},"required":["value"]}),
        |registry| registry.register_command(Arc::new(Template)),
    )
    .await;
    let run = |arguments: &str| Op::RunCommand {
        name: "template".into(),
        arguments: arguments.into(),
    };
    h.send(run("a")).await;
    assert_eq!(users(&h.request().await), ["expanded a"]);
    h.end(TurnStatus::Completed).await;
    let release = h.gate_tool("wait");
    h.input("task", InputDelivery::Steer).await;
    recv(&mut h.started).await;
    h.send(run("b")).await;
    let event = h
        .until(|event| matches!(event, EventKind::QueueUpdated { follow_up, .. } if !follow_up.is_empty()))
        .await;
    let EventKind::QueueUpdated { follow_up, .. } = event.event else {
        unreachable!()
    };
    assert_eq!(follow_up[0].submission_id, SubmissionId("command-2".into()));
    release.send(()).unwrap();
    h.request().await;
    h.request().await;
    h.end(TurnStatus::Completed).await;
    let request = h.request().await;
    assert_eq!(users(&request), ["expanded a", "task", "expanded b"]);
    h.end(TurnStatus::Completed).await;
    h.stop().await;
}

struct Shell(ToolSpec);

#[async_trait]
impl Tool for Shell {
    fn spec(&self) -> &ToolSpec {
        &self.0
    }
    fn concurrency(&self, _: &serde_json::Value) -> Concurrency {
        Concurrency::Exclusive
    }
    async fn run(&self, call: ToolCall, _: ToolContext) -> Result<ToolOutput, ToolError> {
        Ok(ToolOutput::text(format!(
            "ran {}",
            call.arguments["command"].as_str().unwrap_or_default()
        )))
    }
}

async fn commanded(scripts: Vec<Script>) -> Harness {
    Harness::with_contributions(
        scripts,
        Arc::new(BoundedRetry::default()),
        json!({"type":"object","properties":{"value":{"type":"string"}},"required":["value"]}),
        |registry| {
            registry.register_command(Arc::new(Echo));
            registry
                .register_tool(Arc::new(Shell(ToolSpec {
                    name: "bash".into(),
                    description: "Offline shell".into(),
                    input_schema: json!({"type":"object"}),
                })))
                .unwrap();
        },
    )
    .await
}

#[tokio::test]
async fn module_commands_are_listed_and_answer_without_touching_the_model() {
    let mut harness = commanded(vec![]).await;
    let listed = harness
        .until(|event| matches!(event, EventKind::CommandsUpdated { .. }))
        .await;
    let EventKind::CommandsUpdated { commands } = listed.event else {
        unreachable!()
    };
    assert_eq!(commands[0].name, "echo");
    harness
        .send(Op::RunCommand {
            name: "echo".into(),
            arguments: "a b".into(),
        })
        .await;
    let output = harness
        .until(|event| matches!(event, EventKind::CommandOutput { .. }))
        .await;
    assert_eq!(
        output.event,
        EventKind::CommandOutput {
            name: "echo".into(),
            text: "args: a b".into(),
        }
    );
    harness
        .send(Op::RunCommand {
            name: "missing".into(),
            arguments: String::new(),
        })
        .await;
    let error = harness
        .until(|event| matches!(event, EventKind::Error { .. }))
        .await;
    assert_eq!(
        error.event,
        EventKind::Error {
            message: "unknown command /missing".into()
        }
    );
    assert!(harness.requests.try_recv().is_err());
    harness.stop().await;
}

#[tokio::test]
async fn user_shell_runs_as_a_tool_call_and_enters_the_context_between_turns() {
    let mut harness = commanded(vec![reply(vec![call("held")]), answer("done")]).await;
    harness
        .send(Op::RunShell {
            command: "ls -a".into(),
        })
        .await;
    harness.started_turn().await;
    harness.end(TurnStatus::Completed).await;
    let items: Vec<&KnownItem> = harness
        .seen
        .iter()
        .filter_map(|event| match &event.event {
            EventKind::ItemCompleted {
                item: Item::Known(item),
                ..
            } => Some(item),
            _ => None,
        })
        .collect();
    assert!(
        matches!(items[0], KnownItem::ToolCall { name, arguments, .. }
        if name == "bash" && arguments["command"] == "ls -a")
    );
    assert!(
        matches!(items[1], KnownItem::ToolResult { output, is_error: false, .. }
        if output["content"][0]["text"] == "ran ls -a")
    );
    // During a turn the command is refused rather than queued.
    let gate = harness.gate_tool("held");
    harness.input("next", InputDelivery::FollowUp).await;
    let request = harness.request().await;
    assert_eq!(
        users(&request),
        ["Ran `ls -a`\n```\nran ls -a\n```", "next"]
    );
    harness
        .send(Op::RunShell {
            command: "pwd".into(),
        })
        .await;
    let error = harness
        .until(|event| matches!(event, EventKind::Error { .. }))
        .await;
    assert_eq!(
        error.event,
        EventKind::Error {
            message: "shell commands run between turns".into()
        }
    );
    gate.send(()).unwrap();
    harness.end(TurnStatus::Completed).await;
    harness.valid_transcript().await;
    harness.stop().await;
}

#[tokio::test]
async fn interrupt_starts_single_queued_turn_and_demotes_remaining_steering_to_follow_up() {
    let mut h = Harness::new(vec![
        reply(vec![call("slow")]),
        reply(vec![call("s1_tool")]),
        answer("s1_done"),
        answer("s2_done"),
        answer("f1_done"),
    ])
    .await;
    let _slow = h.gate_tool("slow");
    let release_s1_tool = h.gate_tool("s1_tool");
    h.input("task", InputDelivery::Steer).await;
    let turn1 = h.started_turn().await;
    assert_eq!(recv(&mut h.started).await, "slow");

    h.input("s1", InputDelivery::Steer).await;
    h.input("s2", InputDelivery::Steer).await;
    h.input("s3", InputDelivery::Steer).await;
    h.input("f1", InputDelivery::FollowUp).await;
    h.until(|event| {
        matches!(
            event,
            EventKind::QueueUpdated {
                steering,
                follow_up,
                ..
            } if steering.len() == 3 && follow_up.len() == 1
        )
    })
    .await;

    h.send(Op::Interrupt { turn_id: turn1 }).await;
    h.end(TurnStatus::Interrupted).await;

    let _turn2 = h.started_turn().await;
    assert_eq!(recv(&mut h.started).await, "s1_tool");

    let queue_after_pop = h
        .seen
        .iter()
        .rev()
        .find_map(|event| match &event.event {
            EventKind::QueueUpdated {
                steering,
                follow_up,
                ..
            } => Some((steering.clone(), follow_up.clone())),
            _ => None,
        })
        .unwrap();
    assert!(queue_after_pop.0.is_empty());
    assert_eq!(
        queue_after_pop
            .1
            .iter()
            .map(|item| (item.submission_id.0.as_str(), &item.content[0]))
            .collect::<Vec<_>>(),
        [
            ("3", &InputContent::Text { text: "s2".into() }),
            ("4", &InputContent::Text { text: "s3".into() }),
            ("5", &InputContent::Text { text: "f1".into() }),
        ]
    );

    h.send(Op::Retract {
        message_ids: vec![queue_after_pop.1[1].message_id.clone()],
    })
    .await;
    let retracted = h
        .until(|event| matches!(event, EventKind::InputRetracted { .. }))
        .await;
    assert_eq!(
        retracted.event,
        EventKind::InputRetracted {
            inputs: vec![QueuedInput {
                submission_id: SubmissionId("4".into()),
                content: vec![InputContent::Text { text: "s3".into() }],
                client_id: None,
                ..queue_after_pop.1[1].clone()
            }],
        }
    );
    let updated = h
        .until(|event| {
            matches!(
                event,
                EventKind::QueueUpdated {
                    steering,
                    follow_up,
                    ..
                } if steering.is_empty() && follow_up.len() == 2
            )
        })
        .await;
    let EventKind::QueueUpdated { follow_up, .. } = updated.event else {
        unreachable!()
    };
    assert_eq!(
        follow_up
            .iter()
            .map(|item| item.submission_id.0.as_str())
            .collect::<Vec<_>>(),
        ["3", "5"]
    );

    release_s1_tool.send(()).unwrap();
    let _req_task = h.request().await;
    let req_s1_first = h.request().await;
    let req_s1_second = h.request().await;
    h.end(TurnStatus::Completed).await;
    assert_eq!(users(&req_s1_first), ["task", "s1"]);
    assert_eq!(users(&req_s1_second), ["task", "s1"]);

    let req_s2 = h.request().await;
    h.end(TurnStatus::Completed).await;
    assert_eq!(users(&req_s2), ["task", "s1", "s2"]);

    let req_f1 = h.request().await;
    h.end(TurnStatus::Completed).await;
    assert_eq!(users(&req_f1), ["task", "s1", "s2", "f1"]);

    h.valid_transcript().await;
    h.stop().await;
}

#[tokio::test]
async fn interrupt_retains_immediate_shell_command_while_turn_winds_down() {
    struct SlowCancelTool {
        spec: ToolSpec,
        started: mpsc::UnboundedSender<()>,
        cancelling: mpsc::UnboundedSender<()>,
        finish: Mutex<Option<oneshot::Receiver<()>>>,
    }

    #[async_trait]
    impl Tool for SlowCancelTool {
        fn spec(&self) -> &ToolSpec {
            &self.spec
        }
        fn concurrency(&self, _: &serde_json::Value) -> Concurrency {
            Concurrency::Shared
        }
        async fn run(&self, _: ToolCall, ctx: ToolContext) -> Result<ToolOutput, ToolError> {
            self.started.send(()).unwrap();
            ctx.cancel.cancelled().await;
            self.cancelling.send(()).unwrap();
            let finish = self.finish.lock().unwrap().take().unwrap();
            let _ = finish.await;
            Err(ToolError("Operation aborted".into()))
        }
    }

    let (started_tx, mut started_rx) = mpsc::unbounded_channel();
    let (cancelling_tx, mut cancelling_rx) = mpsc::unbounded_channel();
    let (finish_tx, finish_rx) = oneshot::channel();
    let slow_call = Content::ToolCall(ToolCall {
        id: "slow-1".into(),
        name: "slow_cancel".into(),
        arguments: json!({}),
        opaque: None,
    });
    let mut h = Harness::with_contributions(
        vec![reply(vec![slow_call]), answer("after shell")],
        Arc::new(BoundedRetry::default()),
        json!({"type":"object","properties":{"value":{"type":"string"}},"required":["value"]}),
        |registry| {
            registry
                .register_tool(Arc::new(SlowCancelTool {
                    spec: ToolSpec {
                        name: "slow_cancel".into(),
                        description: "Tool with gated cancellation".into(),
                        input_schema: json!({"type":"object"}),
                    },
                    started: started_tx,
                    cancelling: cancelling_tx,
                    finish: Mutex::new(Some(finish_rx)),
                }))
                .unwrap();
            registry
                .register_tool(Arc::new(Shell(ToolSpec {
                    name: "bash".into(),
                    description: "Offline shell".into(),
                    input_schema: json!({"type":"object"}),
                })))
                .unwrap();
        },
    )
    .await;

    h.input("task", InputDelivery::Steer).await;
    let turn1 = h.started_turn().await;
    recv(&mut started_rx).await;

    h.send(Op::Interrupt { turn_id: turn1 }).await;
    h.send(Op::RunShell {
        command: "echo immediate".into(),
    })
    .await;
    h.send(Op::SetThinking {
        level: ThinkingLevel::Low,
    })
    .await;

    recv(&mut cancelling_rx).await;
    h.until(|event| {
        matches!(
            event,
            EventKind::SessionUpdated {
                thinking: Some(ThinkingLevel::Low),
                ..
            }
        )
    })
    .await;
    assert!(
        !h.seen
            .iter()
            .any(|event| matches!(event.event, EventKind::TurnCompleted { .. }))
    );

    finish_tx.send(()).unwrap();
    h.end(TurnStatus::Interrupted).await;

    let shell_turn = h.started_turn().await;
    h.end(TurnStatus::Completed).await;
    assert!(
        !h.seen
            .iter()
            .any(|event| matches!(event.event, EventKind::Error { .. }))
    );
    let shell_items: Vec<&KnownItem> = h
        .seen
        .iter()
        .filter_map(|event| match &event.event {
            EventKind::ItemCompleted {
                turn_id,
                item: Item::Known(item),
            } if *turn_id == shell_turn => Some(item),
            _ => None,
        })
        .collect();
    assert!(matches!(
        shell_items[0],
        KnownItem::ToolCall { name, arguments, .. }
            if name == "bash" && arguments["command"] == "echo immediate"
    ));
    assert!(matches!(
        shell_items[1],
        KnownItem::ToolResult { output, is_error: false, .. }
            if output["content"][0]["text"] == "ran echo immediate"
    ));

    h.input("after", InputDelivery::Steer).await;
    let _req_task = h.request().await;
    let req_after = h.request().await;
    h.end(TurnStatus::Completed).await;
    assert_eq!(
        users(&req_after),
        [
            "task",
            "Ran `echo immediate`\n```\nran echo immediate\n```",
            "after"
        ]
    );

    h.valid_transcript().await;
    h.stop().await;
}

#[tokio::test]
async fn interrupt_with_non_empty_queue_still_refuses_shell_command() {
    let (_release, gate) = oneshot::channel();
    let held = Script {
        error: None,
        steps: vec![Step::Wait(gate)].into(),
    };
    let mut h = commanded(vec![held, answer("queued reply")]).await;
    h.input("task", InputDelivery::Steer).await;
    let turn1 = h.started_turn().await;
    h.request().await;
    h.input("queued", InputDelivery::Steer).await;
    h.until(|event| {
        matches!(
            event,
            EventKind::QueueUpdated { steering, .. } if steering.len() == 1
        )
    })
    .await;

    h.send(Op::Interrupt { turn_id: turn1 }).await;
    h.send(Op::RunShell {
        command: "pwd".into(),
    })
    .await;

    h.end(TurnStatus::Interrupted).await;
    let req_queued = h.request().await;
    h.end(TurnStatus::Completed).await;
    assert_eq!(users(&req_queued), ["task", "queued"]);
    assert!(h.seen.iter().any(|event| {
        matches!(
            &event.event,
            EventKind::Error { message } if message == "shell commands run between turns"
        )
    }));
    h.valid_transcript().await;
    h.stop().await;
}

#[path = "replay_resume_tests.rs"]
mod replay_resume;

#[path = "inspection_tests.rs"]
mod inspection_tests;

#[path = "rewind_tests.rs"]
mod rewind_tests;

#[path = "btw_tests.rs"]
mod btw_tests;

#[path = "subagent_tests.rs"]
mod subagent_tests;

#[path = "goal_tests.rs"]
mod goal_tests;

#[cfg(unix)]
#[path = "shell_tests.rs"]
mod shell_tests;

#[path = "compaction_tests.rs"]
mod compaction_tests;

#[path = "tool_search_tests.rs"]
mod tool_search_tests;

#[path = "queue_hold_tests.rs"]
mod queue_hold_tests;

#[path = "session_notice_tests.rs"]
mod session_notice_tests;

#[tokio::test]
async fn interceptors_stream_one_off_requests_on_the_turn_model() {
    struct Review;
    #[async_trait]
    impl tiechui_module_api::ToolInterceptor for Review {
        async fn before(
            &self,
            _: &ToolCall,
            ctx: ToolContext,
        ) -> Result<tiechui_module_api::BeforeToolCall, ToolError> {
            let invoker = ctx.invoker.clone().unwrap();
            let request = ModelRequest {
                disable_cache: true,
                short_cache: false,
                temporary_tail: 0,
                cache_key: None,
                model: invoker.model().unwrap(),
                messages: vec![],
                input_tokens: None,
                tools: vec![],
                forbid_tools: false,
                max_output: None,
                reasoning: None,
            };
            let mut stream = invoker.model_stream(request, ctx.cancel.clone()).await?;
            let mut text = String::new();
            while let Some(event) = stream.next().await {
                if let StreamEvent::ContentComplete {
                    content: Content::Text { text: part, .. },
                    ..
                } = event?
                {
                    text.push_str(&part);
                }
            }
            Ok(tiechui_module_api::BeforeToolCall::Deny(text))
        }
    }
    let mut h = Harness::with_contributions(
        vec![reply(vec![call("a")]), answer("reviewed"), answer("done")],
        Arc::new(BoundedRetry::default()),
        json!({"type":"object","properties":{"value":{"type":"string"}},"required":["value"]}),
        |registry| registry.register_tool_interceptor(Arc::new(Review), Duration::from_secs(5)),
    )
    .await;
    h.input("task", InputDelivery::Steer).await;
    h.request().await;
    let review = h.request().await;
    assert!(review.disable_cache && review.messages.is_empty());
    assert_eq!(
        results(&h.request().await)[0].content,
        vec![text_content("reviewed".into())]
    );
    h.end(TurnStatus::Completed).await;
    h.stop().await;
}

#[tokio::test]
async fn turn_model_tracks_live_switches_and_replays_from_assistant_history() {
    let mut h = Harness::with_contributions(
        vec![
            answer("first reply"),
            answer("second reply"),
            Script::error(ErrorKind::Auth),
        ],
        Arc::new(BoundedRetry::default()),
        json!({"type":"object"}),
        |registry| {
            #[cfg(unix)]
            tiechui_module_api::Module::register(
                &tiechui_module_exec::ExecModule { background: false },
                registry,
                &Default::default(),
            )
            .unwrap();
        },
    )
    .await;

    h.send(Op::SetModel {
        provider: "fake".into(),
        model: "fake/mock-model".into(),
    })
    .await;
    h.until(|event| {
        matches!(
            event,
            EventKind::SessionUpdated { model, .. } if model.id == "mock-model"
        )
    })
    .await;

    h.input("turn one", InputDelivery::FollowUp).await;
    let started_1 = h
        .until(|event| matches!(event, EventKind::TurnStarted { .. }))
        .await;
    let EventKind::TurnStarted { turn: s1 } = started_1.event else {
        unreachable!()
    };
    assert_eq!(s1.model.as_deref(), Some("mock-model"));
    h.request().await;
    let completed_1 = h
        .until(|event| matches!(event, EventKind::TurnCompleted { .. }))
        .await;
    let EventKind::TurnCompleted { turn: c1 } = completed_1.event else {
        unreachable!()
    };
    assert_eq!(c1.status, TurnStatus::Completed);
    assert_eq!(c1.model.as_deref(), Some("mock-model"));

    h.send(Op::SetModel {
        provider: "fake".into(),
        model: "fake/mock-model-2".into(),
    })
    .await;
    h.until(|event| {
        matches!(
            event,
            EventKind::SessionUpdated { model, .. } if model.id == "mock-model-2"
        )
    })
    .await;

    h.input("turn two", InputDelivery::FollowUp).await;
    let started_2 = h
        .until(|event| matches!(event, EventKind::TurnStarted { .. }))
        .await;
    let EventKind::TurnStarted { turn: s2 } = started_2.event else {
        unreachable!()
    };
    assert_eq!(s2.model.as_deref(), Some("mock-model-2"));
    h.request().await;
    let completed_2 = h
        .until(|event| matches!(event, EventKind::TurnCompleted { .. }))
        .await;
    let EventKind::TurnCompleted { turn: c2 } = completed_2.event else {
        unreachable!()
    };
    assert_eq!(c2.status, TurnStatus::Completed);
    assert_eq!(c2.model.as_deref(), Some("mock-model-2"));

    #[cfg(unix)]
    {
        h.send(Op::RunShell {
            command: "printf ok".into(),
        })
        .await;
        let started_shell = h
            .until(|event| matches!(event, EventKind::TurnStarted { .. }))
            .await;
        let EventKind::TurnStarted { turn: ss } = started_shell.event else {
            unreachable!()
        };
        assert_eq!(ss.model, None);
        let completed_shell = h
            .until(|event| matches!(event, EventKind::TurnCompleted { .. }))
            .await;
        let EventKind::TurnCompleted { turn: cs } = completed_shell.event else {
            unreachable!()
        };
        assert_eq!(cs.status, TurnStatus::Completed);
        assert_eq!(cs.model, None);
    }

    h.input("turn failed", InputDelivery::FollowUp).await;
    let started_fail = h
        .until(|event| matches!(event, EventKind::TurnStarted { .. }))
        .await;
    let EventKind::TurnStarted { turn: sf } = started_fail.event else {
        unreachable!()
    };
    assert_eq!(sf.model.as_deref(), Some("mock-model-2"));
    h.request().await;
    let completed_fail = h
        .until(|event| matches!(event, EventKind::TurnCompleted { .. }))
        .await;
    let EventKind::TurnCompleted { turn: cf } = completed_fail.event else {
        unreachable!()
    };
    assert_eq!(cf.status, TurnStatus::Failed);
    assert_eq!(cf.model.as_deref(), Some("mock-model-2"));

    let (mut resumed, shutdown, _rx) = h
        .resume(vec![], origin("fake/wrong-default"), SessionEpoch(2))
        .await;
    let initial = resumed.events.recv().await.unwrap();
    let EventKind::ThreadStarted { thread, .. } = initial.event else {
        panic!("expected ThreadStarted");
    };
    let models: Vec<Option<&str>> = thread.turns.iter().map(|t| t.model.as_deref()).collect();
    #[cfg(unix)]
    assert_eq!(
        models,
        vec![
            Some("mock-model"),
            Some("mock-model-2"),
            None,
            Some("mock-model-2"),
        ]
    );
    #[cfg(not(unix))]
    assert_eq!(
        models,
        vec![
            Some("mock-model"),
            Some("mock-model-2"),
            Some("mock-model-2")
        ]
    );
    shutdown.cancel();
    let _ = resumed.task.await;
}

#[tokio::test]
async fn legacy_native_session_replays_turn_models_from_assistant_messages() {
    let dir = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let home = dir.path().join("home");
    let cwd = dir.path().to_path_buf();
    let cancel = CancellationToken::new();
    let mut store = SessionStore::create(&home, &cwd, &cancel).unwrap();
    let user = |text: &str| EntryKind::Message {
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
    };
    let assistant = |text: &str, provider: &str, model: &str| EntryKind::Message {
        message: Message {
            role: Role::Assistant,
            content: vec![text_content(text.into())],
            opaque: None,
        },
        usage: None,
        model: Some(ModelRef {
            provider: provider.into(),
            model: ModelId(model.into()),
        }),
        stop_reason: Some(StopReason::EndTurn),
        reasoning: None,
        details: None,
    };
    let t1 = store.append(user("q1"), &cancel).unwrap().id.clone();
    store
        .append(assistant("a1", "local", "local/mock-model"), &cancel)
        .unwrap();
    store
        .append(
            EntryKind::Custom {
                kind: notification_history::TURN_END.into(),
                data: json!({ "turn": t1, "status": "completed" }),
            },
            &cancel,
        )
        .unwrap();
    let t2 = store.append(user("q2"), &cancel).unwrap().id.clone();
    store
        .append(assistant("a2", "local", "local/mock-model-2"), &cancel)
        .unwrap();
    store
        .append(
            EntryKind::Custom {
                kind: notification_history::TURN_END.into(),
                data: json!({ "turn": t2, "status": "completed" }),
            },
            &cancel,
        )
        .unwrap();

    let (requests, _rx) = mpsc::unbounded_channel();
    let provider = Arc::new(FakeProvider {
        scripts: Mutex::new(VecDeque::new()),
        requests,
    });
    let config = SessionConfig {
        compaction: Default::default(),
        session: Default::default(),
        model: origin("fake/other"),
        thinking: None,
        providers: BTreeMap::from([("fake".into(), provider as Arc<dyn ModelProvider>)]),
        registry: Registry::default(),
        retry: Arc::new(BoundedRetry::default()),
        interactions: None,
        epoch: SessionEpoch(0),
        short_cache: false,
    };
    let shutdown = CancellationToken::new();
    let mut handle = SessionActor::spawn(store, config, shutdown.clone());
    let initial = handle.events.recv().await.unwrap();
    let EventKind::ThreadStarted { thread, .. } = initial.event else {
        panic!("expected ThreadStarted");
    };
    let models: Vec<Option<&str>> = thread.turns.iter().map(|t| t.model.as_deref()).collect();
    assert_eq!(models, vec![Some("mock-model"), Some("mock-model-2")]);
    shutdown.cancel();
    let _ = handle.task.await;
}

#[tokio::test]
async fn rules_mode_preflights_blind_write_before_approval_without_existence_oracle() {
    use tiechui_module_api::{Module, ModuleConfig, PermissionMode};
    use tiechui_module_permissions::{
        ApprovalDecision, ApprovalRequest, ApprovalRequester, PermissionsModule,
    };

    struct CountingRequester {
        surfaces: Mutex<Vec<String>>,
        allow: Mutex<bool>,
    }

    #[async_trait]
    impl ApprovalRequester for CountingRequester {
        async fn request(
            &self,
            request: ApprovalRequest,
            _: CancellationToken,
        ) -> Result<ApprovalDecision, ToolError> {
            self.surfaces.lock().unwrap().push(request.surface);
            if *self.allow.lock().unwrap() {
                Ok(ApprovalDecision::AllowOnce)
            } else {
                Ok(ApprovalDecision::Deny { reason: None })
            }
        }
    }

    let root = tempfile::tempdir().unwrap();
    let cwd = root.path().join("work");
    let home = root.path().join("home");
    let tiechui_home = root.path().join("custom-home");
    std::fs::create_dir_all(&cwd).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&tiechui_home).unwrap();

    let existing = cwd.join("existing.txt");
    let denied = cwd.join("denied.txt");
    let env_file = cwd.join(".env");
    let home_config = tiechui_home.join("config.toml");
    let outside = root.path().join("outside.txt");
    std::fs::write(&existing, "original\n").unwrap();
    std::fs::write(&denied, "original\n").unwrap();
    std::fs::write(&env_file, "SECRET=1\n").unwrap();
    std::fs::write(&home_config, "x = 1\n").unwrap();
    std::fs::write(&outside, "outside\n").unwrap();

    let requester = Arc::new(CountingRequester {
        surfaces: Mutex::new(Vec::new()),
        allow: Mutex::new(false),
    });

    let mut registry = Registry::default();
    tiechui_module_editing::EditingModule
        .register(&mut registry, &ModuleConfig::default())
        .unwrap();
    let mut config = ModuleConfig::default();
    config.permissions.project_rules = serde_json::from_value(json!([
        {"surface":"path_write","pattern":"denied.txt","action":"deny"}
    ]))
    .unwrap();
    PermissionsModule::with_requester(cwd.clone(), home, requester.clone())
        .with_mode(PermissionMode::Rules)
        .with_tiechui_home(&tiechui_home)
        .register(&mut registry, &config)
        .unwrap();

    let registry = Arc::new(registry);
    let scheduler = Arc::new(ToolScheduler::default());
    let ctx = ToolContext {
        invoker: Some(Arc::new(interception::Invoker {
            registry: registry.clone(),
            scheduler: scheduler.clone(),
            model: None,
            providers: BTreeMap::new(),
            session_path: None,
        })),
        branch: Default::default(),
        parent_session: None,
        cwd: cwd.clone(),
        cancel: CancellationToken::new(),
        updates: Arc::new(|_| {}),
        append_entry: Arc::new(|_| Ok(())),
        epoch: SessionEpoch(0),
        scope: ExecutionScope {
            thread_id: ThreadId("preflight-test".into()),
            turn_id: TurnId("turn-1".into()),
        },
        origin: Default::default(),
    };

    let call = |id: &str, name: &str, arguments: serde_json::Value| ToolCall {
        id: id.into(),
        name: name.into(),
        arguments,
        opaque: None,
    };
    let output_text = |output: &ToolOutput| -> String {
        match output.content.first() {
            Some(Content::Text { text, .. }) => text.clone(),
            other => panic!("expected text content, got {other:?}"),
        }
    };

    let out = interception::execute_call(
        &registry,
        &scheduler,
        call(
            "blind",
            "write",
            json!({"path":"existing.txt","content":"clobber"}),
        ),
        ctx.clone(),
    )
    .await;
    assert!(out.is_error);
    assert!(
        output_text(&out).contains("File has not been read yet"),
        "{}",
        output_text(&out)
    );
    assert!(requester.surfaces.lock().unwrap().is_empty());
    assert_eq!(std::fs::read_to_string(&existing).unwrap(), "original\n");

    let out = interception::execute_call(
        &registry,
        &scheduler,
        call(
            "hard-deny",
            "write",
            json!({"path":"denied.txt","content":"clobber"}),
        ),
        ctx.clone(),
    )
    .await;
    assert!(out.is_error);
    assert!(
        output_text(&out).contains("Denied by policy"),
        "{}",
        output_text(&out)
    );
    assert!(requester.surfaces.lock().unwrap().is_empty());
    assert_eq!(std::fs::read_to_string(&denied).unwrap(), "original\n");

    for (id, path, expected_surface, file, expected_disk) in [
        ("env", ".env", "protected_path", &env_file, "SECRET=1\n"),
        (
            "home-cfg",
            home_config.to_str().unwrap(),
            "protected_path",
            &home_config,
            "x = 1\n",
        ),
        (
            "outside",
            "../outside.txt",
            "external_directory_write",
            &outside,
            "outside\n",
        ),
    ] {
        requester.surfaces.lock().unwrap().clear();
        let out = interception::execute_call(
            &registry,
            &scheduler,
            call(id, "write", json!({"path":path,"content":"clobber"})),
            ctx.clone(),
        )
        .await;
        assert!(out.is_error);
        let text = output_text(&out);
        assert!(
            !text.contains("File has not been read yet"),
            "{id} leaked existence: {text}"
        );
        assert_eq!(
            *requester.surfaces.lock().unwrap(),
            vec![expected_surface.to_string()],
            "{id}"
        );
        assert_eq!(std::fs::read_to_string(file).unwrap(), expected_disk);
    }

    requester.surfaces.lock().unwrap().clear();
    *requester.allow.lock().unwrap() = true;
    let out = interception::execute_call(
        &registry,
        &scheduler,
        call(
            "new",
            "write",
            json!({"path":"new.txt","content":"created"}),
        ),
        ctx.clone(),
    )
    .await;
    assert!(!out.is_error, "{}", output_text(&out));
    assert_eq!(
        *requester.surfaces.lock().unwrap(),
        vec!["write".to_string()]
    );
    assert_eq!(
        std::fs::read_to_string(cwd.join("new.txt")).unwrap(),
        "created"
    );

    requester.surfaces.lock().unwrap().clear();
    let out = interception::execute_call(
        &registry,
        &scheduler,
        call("read", "read", json!({"path":"existing.txt"})),
        ctx.clone(),
    )
    .await;
    assert!(!out.is_error, "{}", output_text(&out));
    assert!(requester.surfaces.lock().unwrap().is_empty());

    let out = interception::execute_call(
        &registry,
        &scheduler,
        call(
            "write-after-read",
            "write",
            json!({"path":"existing.txt","content":"updated\n"}),
        ),
        ctx,
    )
    .await;
    assert!(!out.is_error, "{}", output_text(&out));
    assert_eq!(
        *requester.surfaces.lock().unwrap(),
        vec!["write".to_string()]
    );
    assert_eq!(std::fs::read_to_string(&existing).unwrap(), "updated\n");
}

#[tokio::test]
async fn explicit_none_turn_prompt_survives_main_interrupt_and_rejects_main_turn_id() {
    let (_release, wait) = oneshot::channel();
    let mut h = Harness::new(vec![Script {
        error: None,
        steps: vec![Step::Wait(wait)].into(),
    }])
    .await;
    h.input("main-task", InputDelivery::FollowUp).await;
    let main_turn = h.started_turn().await;
    h.request().await;

    let interactions = h.interactions.clone();
    let mut elicit = Box::pin(interactions.ask_for_turn(
        None,
        ApprovalRequest::Elicitation {
            server: "srv".into(),
            request: json!({"message": "Ambiguous?"}),
        },
        CancellationToken::new(),
    ));
    assert!(futures::poll!(&mut elicit).is_pending());

    let asked = h
        .until(|ev| matches!(ev, EventKind::ApprovalRequested { .. }))
        .await;
    let EventKind::ApprovalRequested {
        turn_id,
        approval_id,
        ..
    } = asked.event
    else {
        unreachable!()
    };
    assert_eq!(turn_id, None);

    h.send(Op::Interrupt {
        turn_id: main_turn.clone(),
    })
    .await;
    h.end(TurnStatus::Interrupted).await;
    assert!(futures::poll!(&mut elicit).is_pending());
    assert!(!h.seen.iter().any(|ev| matches!(
        &ev.event,
        EventKind::ApprovalResolved { approval_id: resolved } if resolved == &approval_id
    )));

    h.send(Op::ApprovalResponse {
        approval_id: approval_id.clone(),
        turn_id: Some(main_turn.clone()),
        decision: ApprovalDecision::Accept { content: None },
    })
    .await;
    let err = h
        .until(|ev| matches!(ev, EventKind::Error { message } if message.contains(&approval_id.0)))
        .await;
    assert!(
        matches!(&err.event, EventKind::Error { message } if message.contains("none") && message.contains(&main_turn.0))
    );
    assert!(futures::poll!(&mut elicit).is_pending());

    let expected = ApprovalDecision::Accept {
        content: Some(json!({"ok": true})),
    };
    h.send(Op::ApprovalResponse {
        approval_id,
        turn_id: None,
        decision: expected.clone(),
    })
    .await;
    assert_eq!(elicit.await, Some(expected));
    h.stop().await;
}

#[test]
fn retry_policy_applies_non_degenerate_equal_jitter_within_bounds() {
    let retry = BoundedRetry {
        max_retries: 4,
        initial_delay: Duration::from_secs(2),
        max_delay: Duration::from_secs(5),
    };
    let error = provider_error(ErrorKind::Overloaded, "busy");
    for (attempt, min, max) in [
        (0, Duration::from_secs(1), Duration::from_secs(2)),
        (1, Duration::from_secs(2), Duration::from_secs(4)),
        (2, Duration::from_millis(2500), Duration::from_secs(5)),
    ] {
        let mut distinct = HashSet::new();
        for _ in 0..64 {
            let delay = retry.delay(&error, attempt).unwrap();
            assert!(
                (min..=max).contains(&delay),
                "attempt {attempt}: {delay:?} not in [{min:?}, {max:?}]"
            );
            distinct.insert(delay);
        }
        assert!(
            distinct.len() > 1,
            "attempt {attempt}: expected non-degenerate jitter samples, got {distinct:?}"
        );
    }
}

#[tokio::test]
async fn empty_end_turn_retries_up_to_two_times_and_converges() {
    let empty = Script::events(vec![finish(StopReason::EndTurn)]);
    let thinking_only = Script::events(vec![
        StreamEvent::ThinkingDelta {
            index: 0,
            delta: "silent thought".into(),
        },
        StreamEvent::TextDelta {
            index: 1,
            delta: "   \n ".into(),
        },
        finish(StopReason::EndTurn),
    ]);
    let mut h = Harness::with_retry(
        vec![empty, thinking_only, answer("converged")],
        Arc::new(BoundedRetry {
            max_retries: 3,
            initial_delay: Duration::ZERO,
            max_delay: Duration::ZERO,
        }),
    )
    .await;
    h.input("task", InputDelivery::Steer).await;
    let r1 = h.request().await;
    let r2 = h.request().await;
    let r3 = h.request().await;
    assert_eq!(r1.messages, r2.messages);
    assert_eq!(r2.messages, r3.messages);
    h.end(TurnStatus::Completed).await;
    assert!(h.requests.try_recv().is_err());
    assert_event_items(&h.seen);
    let retries = h
        .seen
        .iter()
        .filter(|event| {
            matches!(
                event.event,
                EventKind::RequestRetry {
                    delay_ms: Some(_),
                    ..
                }
            )
        })
        .count();
    assert_eq!(retries, 2);
    assert!(h.seen.iter().any(|event| matches!(
        &event.event,
        EventKind::ItemCompleted {
            item: Item::Known(KnownItem::AssistantMessage { text, .. }),
            ..
        } if text == "converged"
    )));
    h.stop().await;
}

#[tokio::test]
async fn empty_end_turn_caps_recovery_at_two_retries() {
    let empty = || Script::events(vec![finish(StopReason::EndTurn)]);
    let mut h = Harness::with_retry(
        vec![empty(), empty(), empty()],
        Arc::new(BoundedRetry {
            max_retries: 5,
            initial_delay: Duration::ZERO,
            max_delay: Duration::ZERO,
        }),
    )
    .await;
    h.input("task", InputDelivery::Steer).await;
    for _ in 0..3 {
        h.request().await;
    }
    h.end(TurnStatus::Failed).await;
    assert!(h.requests.try_recv().is_err());
    let disk = std::fs::read_to_string(&h.path).unwrap();
    assert!(
        !disk.contains(r#""role":"assistant","content":[]"#),
        "exhausted empty reply must not persist an empty assistant message: {disk}"
    );
    h.stop().await;
}

#[tokio::test]
async fn pure_thinking_max_tokens_retries_with_ephemeral_convergence_hint() {
    let thinking_length = |thought: &str| {
        Script::events(vec![
            StreamEvent::ThinkingDelta {
                index: 0,
                delta: thought.into(),
            },
            StreamEvent::Finish {
                reason: StopReason::Length,
                usage: Usage {
                    input: 10,
                    output: 64,
                    ..Default::default()
                },
            },
        ])
    };
    let mut h = Harness::with_compaction(
        vec![
            thinking_length("deep thought one"),
            thinking_length("deep thought two"),
            answer("final answer"),
        ],
        Arc::new(BoundedRetry {
            max_retries: 3,
            initial_delay: Duration::ZERO,
            max_delay: Duration::ZERO,
        }),
        json!({"type":"object"}),
        |_| {},
        tiechui_module_api::CompactionConfig {
            enabled: true,
            ..Default::default()
        },
    )
    .await;
    h.input("solve this", InputDelivery::Steer).await;
    let [r1, r2, r3] = h.finish_completed_requests().await;
    assert_event_items(&h.seen);

    let r1_json = serde_json::to_string(&r1.messages).unwrap();
    let r2_json = serde_json::to_string(&r2.messages).unwrap();
    let r3_json = serde_json::to_string(&r3.messages).unwrap();
    let hint_marker = "output token budget";
    assert_eq!(r1_json.matches(hint_marker).count(), 0);
    assert_eq!(r2_json.matches(hint_marker).count(), 1);
    assert_eq!(r3_json.matches(hint_marker).count(), 1);
    assert!(!r2_json.contains("deep thought one"));
    assert!(!r3_json.contains("deep thought two"));

    let persisted = std::fs::read_to_string(&h.path).unwrap();
    assert!(!persisted.contains(hint_marker));
    h.valid_transcript().await;
    h.stop().await;
}

#[tokio::test]
async fn abnormal_completion_retries_share_retry_budget_and_honor_zero_max() {
    let empty = || Script::events(vec![finish(StopReason::EndTurn)]);
    let mut zero = Harness::with_retry(
        vec![empty()],
        Arc::new(BoundedRetry {
            max_retries: 0,
            initial_delay: Duration::ZERO,
            max_delay: Duration::ZERO,
        }),
    )
    .await;
    zero.input("zero budget", InputDelivery::Steer).await;
    zero.request().await;
    zero.end(TurnStatus::Failed).await;
    assert!(zero.requests.try_recv().is_err());
    let zero_disk = std::fs::read_to_string(&zero.path).unwrap();
    assert!(!zero_disk.contains(r#""role":"assistant","content":[]"#));
    zero.stop().await;

    let mut shared = Harness::with_retry(
        vec![
            Script::error(ErrorKind::TransientNetwork),
            Script::error(ErrorKind::TransientNetwork),
            empty(),
            empty(),
        ],
        Arc::new(BoundedRetry {
            max_retries: 3,
            initial_delay: Duration::ZERO,
            max_delay: Duration::ZERO,
        }),
    )
    .await;
    shared.input("shared budget", InputDelivery::Steer).await;
    for _ in 0..4 {
        shared.request().await;
    }
    shared.end(TurnStatus::Failed).await;
    assert!(shared.requests.try_recv().is_err());
    let scheduled = shared
        .seen
        .iter()
        .filter(|event| {
            matches!(
                event.event,
                EventKind::RequestRetry {
                    delay_ms: Some(_),
                    ..
                }
            )
        })
        .count();
    assert_eq!(scheduled, 3);
    shared.stop().await;
}

struct LoopProbeStream {
    events: VecDeque<StreamEvent>,
    yielded: Arc<AtomicUsize>,
    cancel_tx: Option<oneshot::Sender<CancellationToken>>,
}

struct LoopProbeProvider {
    streams: Mutex<VecDeque<LoopProbeStream>>,
    requests: mpsc::UnboundedSender<ModelRequest>,
}

#[async_trait]
impl ModelProvider for LoopProbeProvider {
    fn capabilities(&self, _: &ModelId) -> ModelCapabilities {
        ModelCapabilities {
            context_window: 10000,
            max_output: 1000,
            reasoning: true,
            images: true,
        }
    }

    fn thinking_levels(&self, _: &ModelId) -> Vec<Option<ReasoningLevel>> {
        std::iter::once(None)
            .chain(ReasoningLevel::ALL.map(Some))
            .collect()
    }

    async fn stream(
        &self,
        request: ModelRequest,
        cancel: CancellationToken,
    ) -> Result<BoxStream<'static, Result<StreamEvent, ProviderError>>, ProviderError> {
        self.requests.send(request).unwrap();
        let mut plan = self
            .streams
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected model request");
        if let Some(tx) = plan.cancel_tx.take() {
            let _ = tx.send(cancel);
        }
        Ok(Box::pin(futures::stream::unfold(
            (plan.events, plan.yielded),
            |(mut events, yielded)| async move {
                let event = events.pop_front()?;
                yielded.fetch_add(1, Ordering::SeqCst);
                Some((Ok(event), (events, yielded)))
            },
        )))
    }
}

async fn harness_with_loop_streams(
    streams: Vec<LoopProbeStream>,
    retry: Arc<dyn RetryPolicy>,
) -> Harness {
    Harness::spawn_with_provider(
        HarnessOptions::temp(retry),
        |requests| {
            Arc::new(LoopProbeProvider {
                streams: Mutex::new(streams.into()),
                requests,
            })
        },
        |_, _| {},
    )
    .await
}

async fn assert_loop_failure(h: Harness, channel: &str) {
    assert!(h.seen.iter().any(|event| matches!(
        &event.event,
        EventKind::Error { message }
            if message.contains("Repetition loop detected") && message.contains(channel)
    )));
    assert_event_items(&h.seen);
    h.valid_transcript().await;
    h.stop().await;
}

fn counted_loop_stream(
    thinking: bool,
    chunks: usize,
    yielded: Arc<AtomicUsize>,
    cancel_tx: Option<oneshot::Sender<CancellationToken>>,
) -> LoopProbeStream {
    let mut events = VecDeque::with_capacity(chunks + 1);
    for _ in 0..chunks {
        let event = if thinking {
            StreamEvent::ThinkingDelta {
                index: 0,
                delta: "让我再检查一下。".into(),
            }
        } else {
            StreamEvent::TextDelta {
                index: 0,
                delta: "Repeat this sentence. ".into(),
            }
        };
        events.push_back(event);
    }
    events.push_back(finish(StopReason::EndTurn));
    LoopProbeStream {
        events,
        yielded,
        cancel_tx,
    }
}

fn normal_answer_stream(text: &str) -> LoopProbeStream {
    LoopProbeStream {
        events: VecDeque::from([
            StreamEvent::TextDelta {
                index: 0,
                delta: text.into(),
            },
            finish(StopReason::EndTurn),
        ]),
        yielded: Arc::new(AtomicUsize::new(0)),
        cancel_tx: None,
    }
}

#[tokio::test]
async fn pure_thinking_loop_silently_retries_once_and_aborts_stream_early() {
    let yielded = Arc::new(AtomicUsize::new(0));
    let (cancel_tx, cancel_rx) = oneshot::channel();
    let mut looping = counted_loop_stream(true, 1_000, Arc::clone(&yielded), Some(cancel_tx));
    looping.events.push_front(StreamEvent::Usage {
        usage: Usage {
            input: 42,
            output: 99,
            reasoning: 99,
            partial: true,
            ..Default::default()
        },
    });
    let mut h = harness_with_loop_streams(
        vec![
            looping,
            normal_answer_stream("recovered after thinking loop"),
        ],
        Arc::new(BoundedRetry {
            max_retries: 0,
            initial_delay: Duration::ZERO,
            max_delay: Duration::ZERO,
        }),
    )
    .await;
    h.input("solve carefully", InputDelivery::Steer).await;
    let r1 = h.request().await;
    let r2 = h.request().await;
    h.end(TurnStatus::Completed).await;
    assert!(h.requests.try_recv().is_err());

    let request_cancel = cancel_rx.await.unwrap();
    assert!(request_cancel.is_cancelled());
    assert_eq!(yielded.load(Ordering::SeqCst), loop_guard::LOOP_WINDOW + 1);
    assert_eq!(r1.messages, r2.messages);
    assert!(
        !serde_json::to_string(&r2.messages)
            .unwrap()
            .contains("让我再检查一下")
    );
    assert!(!h.seen.iter().any(|event| matches!(
        event.event,
        EventKind::Error { .. } | EventKind::RequestRetry { .. }
    )));
    // Silent retry must not leak Thinking ItemStarted/ItemDelta/ItemCompleted events.
    assert!(!h.seen.iter().any(|event| matches!(
        &event.event,
        EventKind::ItemStarted {
            item: Item::Known(KnownItem::Thinking { .. }),
            ..
        } | EventKind::ItemCompleted {
            item: Item::Known(KnownItem::Thinking { .. }),
            ..
        }
    )));
    assert!(!h.seen.iter().any(|event| matches!(
        &event.event,
        EventKind::ItemDelta { delta, .. } if delta.contains("让我再检查一下")
    )));
    // Disk .jsonl must not persist a partial StopReason::Error assistant message or omission,
    // while keeping independent usage accounting.
    let disk_jsonl = std::fs::read_to_string(&h.path).unwrap();
    assert!(!disk_jsonl.contains("让我再检查一下"), "{disk_jsonl}");
    assert!(!disk_jsonl.contains("request_omission"), "{disk_jsonl}");
    assert!(
        !disk_jsonl.contains(r#""stop_reason":"error""#),
        "{disk_jsonl}"
    );
    assert!(disk_jsonl.contains(r#""reasoning":99"#), "{disk_jsonl}");

    assert!(h.seen.iter().any(|event| matches!(
        &event.event,
        EventKind::ItemCompleted {
            item: Item::Known(KnownItem::AssistantMessage { text, .. }),
            ..
        } if text == "recovered after thinking loop"
    )));
    assert_event_items(&h.seen);
    h.valid_transcript().await;
    h.stop().await;
}

#[tokio::test]
async fn pure_thinking_loop_caps_silent_retry_at_one_and_fails_on_second_loop() {
    let first_yielded = Arc::new(AtomicUsize::new(0));
    let second_yielded = Arc::new(AtomicUsize::new(0));
    let mut h = harness_with_loop_streams(
        vec![
            counted_loop_stream(true, 600, Arc::clone(&first_yielded), None),
            counted_loop_stream(true, 600, Arc::clone(&second_yielded), None),
        ],
        Arc::new(BoundedRetry {
            max_retries: 3,
            initial_delay: Duration::ZERO,
            max_delay: Duration::ZERO,
        }),
    )
    .await;
    h.input("loop twice", InputDelivery::Steer).await;
    h.request().await;
    h.request().await;
    h.end(TurnStatus::Failed).await;
    assert!(h.requests.try_recv().is_err());
    assert_eq!(
        first_yielded.load(Ordering::SeqCst),
        loop_guard::LOOP_WINDOW
    );
    assert_eq!(
        second_yielded.load(Ordering::SeqCst),
        loop_guard::LOOP_WINDOW
    );
    assert_loop_failure(h, "reasoning").await;
}

#[tokio::test]
async fn text_loop_aborts_immediately_without_retrying() {
    let yielded = Arc::new(AtomicUsize::new(0));
    let (cancel_tx, cancel_rx) = oneshot::channel();
    let mut h = harness_with_loop_streams(
        vec![counted_loop_stream(
            false,
            1_000,
            Arc::clone(&yielded),
            Some(cancel_tx),
        )],
        Arc::new(BoundedRetry {
            max_retries: 3,
            initial_delay: Duration::ZERO,
            max_delay: Duration::ZERO,
        }),
    )
    .await;
    h.input("write text", InputDelivery::Steer).await;
    h.request().await;
    h.end(TurnStatus::Failed).await;
    assert!(h.requests.try_recv().is_err());

    let request_cancel = cancel_rx.await.unwrap();
    assert!(request_cancel.is_cancelled());
    assert_eq!(yielded.load(Ordering::SeqCst), loop_guard::LOOP_WINDOW);
    assert!(
        !h.seen
            .iter()
            .any(|event| matches!(event.event, EventKind::RequestRetry { .. }))
    );
    assert_loop_failure(h, "text").await;
}

#[tokio::test]
async fn thinking_loop_after_visible_text_fails_without_silent_retry() {
    let yielded = Arc::new(AtomicUsize::new(0));
    let mut events = VecDeque::new();
    events.push_back(StreamEvent::TextDelta {
        index: 0,
        delta: "Visible prefix before thinking loops.".into(),
    });
    for _ in 0..600 {
        events.push_back(StreamEvent::ThinkingDelta {
            index: 1,
            delta: "Wait. ".into(),
        });
    }
    events.push_back(finish(StopReason::EndTurn));
    let mut h = harness_with_loop_streams(
        vec![LoopProbeStream {
            events,
            yielded: Arc::clone(&yielded),
            cancel_tx: None,
        }],
        Arc::new(BoundedRetry {
            max_retries: 3,
            initial_delay: Duration::ZERO,
            max_delay: Duration::ZERO,
        }),
    )
    .await;
    h.input("mixed output", InputDelivery::Steer).await;
    h.request().await;
    h.end(TurnStatus::Failed).await;
    assert!(h.requests.try_recv().is_err());
    assert_eq!(yielded.load(Ordering::SeqCst), loop_guard::LOOP_WINDOW + 1);
    assert_loop_failure(h, "reasoning").await;
}

struct ImageReadTool {
    spec: ToolSpec,
    mime_type: String,
    data: String,
}

#[async_trait]
impl Tool for ImageReadTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    fn concurrency(&self, _: &serde_json::Value) -> Concurrency {
        Concurrency::Shared
    }

    async fn run(&self, _: ToolCall, _: ToolContext) -> Result<ToolOutput, ToolError> {
        Ok(ToolOutput {
            content: vec![
                text_content(format!("Read image file [{}]", self.mime_type)),
                Content::Image {
                    mime_type: self.mime_type.clone(),
                    data: self.data.clone(),
                },
            ],
            ..Default::default()
        })
    }
}

async fn harness_with_media_cache(
    scripts: Vec<Script>,
    media_cache: Arc<media_retry::RejectedMediaCache>,
    configure: impl FnOnce(&mut Registry),
) -> Harness {
    let mut options = HarnessOptions::temp(Arc::new(BoundedRetry {
        max_retries: 0,
        initial_delay: Duration::ZERO,
        max_delay: Duration::ZERO,
    }));
    options.media_cache = Some(media_cache);
    Harness::spawn_with_provider(
        options,
        |requests| {
            Arc::new(FakeProvider {
                scripts: Mutex::new(scripts.into()),
                requests,
            })
        },
        |registry, _| configure(registry),
    )
    .await
}

fn count_request_images(request: &ModelRequest) -> usize {
    request
        .messages
        .iter()
        .map(|msg| {
            msg.content
                .iter()
                .map(|part| match part {
                    Content::Image { .. } => 1,
                    Content::ToolResult(result) => result
                        .content
                        .iter()
                        .filter(|inner| matches!(inner, Content::Image { .. }))
                        .count(),
                    _ => 0,
                })
                .sum::<usize>()
        })
        .sum()
}

fn script_error(kind: ErrorKind, message: &str) -> Script {
    Script {
        error: Some(provider_error(kind, message)),
        steps: VecDeque::new(),
    }
}

fn script_text(text: &str) -> Script {
    Script::events(vec![
        StreamEvent::TextDelta {
            index: 0,
            delta: text.into(),
        },
        finish(StopReason::EndTurn),
    ])
}

#[tokio::test]
async fn media_fallback_recovers_single_bad_user_image_caches_for_round_two_and_keeps_disk_jsonl() {
    let cache = Arc::new(media_retry::RejectedMediaCache::new(32));
    let mut h = harness_with_media_cache(
        vec![
            script_error(
                ErrorKind::InvalidRequest,
                "Invalid image data: could not decode image",
            ),
            script_text("recovered turn 1"),
            script_text("turn 2 proactive ok"),
        ],
        Arc::clone(&cache),
        |_| {},
    )
    .await;

    h.send(Op::UserInput {
        content: vec![
            InputContent::Text {
                text: "inspect this image".into(),
            },
            InputContent::Image {
                mime_type: "image/png".into(),
                data: "BAD_IMG_USER_1".into(),
            },
        ],
        delivery: InputDelivery::Steer,
        client_id: None,
    })
    .await;

    let r1 = h.request().await;
    let r2 = h.request().await;
    h.end(TurnStatus::Completed).await;
    assert_eq!(count_request_images(&r1), 1);
    assert_eq!(count_request_images(&r2), 0);
    assert!(
        serde_json::to_string(&r2.messages)
            .unwrap()
            .contains("Image omitted")
    );
    assert!(h.requests.try_recv().is_err());

    h.input("follow up question", InputDelivery::Steer).await;
    let r3 = h.request().await;
    h.end(TurnStatus::Completed).await;
    assert!(h.requests.try_recv().is_err());
    assert_eq!(count_request_images(&r3), 0);
    assert!(
        serde_json::to_string(&r3.messages)
            .unwrap()
            .contains("previously rejected by provider")
    );

    let disk_jsonl = std::fs::read_to_string(&h.path).unwrap();
    assert!(disk_jsonl.contains("\"kind\":\"image\""));
    assert!(disk_jsonl.contains("BAD_IMG_USER_1"));
    assert!(!disk_jsonl.contains("Image omitted"));
    h.valid_transcript().await;
    h.stop().await;
}

#[tokio::test]
async fn media_fallback_strips_nested_tool_result_image_with_path_and_preserves_jsonl() {
    let cache = Arc::new(media_retry::RejectedMediaCache::new(32));
    let mut h = harness_with_media_cache(
        vec![
            Script::events(vec![
                StreamEvent::ToolCallStart {
                    index: 0,
                    id: "call-read-1".into(),
                    name: "read".into(),
                },
                StreamEvent::ToolCallArgumentsDelta {
                    index: 0,
                    delta: r#"{"path":"images/corrupt.png"}"#.into(),
                },
                finish(StopReason::ToolUse),
            ]),
            script_error(ErrorKind::InvalidRequest, "Could not process image"),
            script_text("tool image fallback succeeded"),
        ],
        cache,
        |registry| {
            registry
                .register_tool(Arc::new(ImageReadTool {
                    spec: ToolSpec {
                        name: "read".into(),
                        description: "Read test image".into(),
                        input_schema: json!({
                            "type": "object",
                            "properties": { "path": { "type": "string" } },
                            "required": ["path"]
                        }),
                    },
                    mime_type: "image/png".into(),
                    data: "BAD_TOOL_PNG".into(),
                }))
                .unwrap();
        },
    )
    .await;

    h.input("read the broken image", InputDelivery::Steer).await;
    let [r1, r2, r3] = h.finish_completed_requests().await;

    assert_eq!(count_request_images(&r1), 0);
    assert_eq!(count_request_images(&r2), 1);
    assert_eq!(count_request_images(&r3), 0);
    let r3_json = serde_json::to_string(&r3.messages).unwrap();
    assert!(r3_json.contains("images/corrupt.png"), "r3={r3_json}");
    assert!(r3_json.contains("Could not process image"), "r3={r3_json}");

    let disk_jsonl = std::fs::read_to_string(&h.path).unwrap();
    assert!(disk_jsonl.contains("\"kind\":\"image\""));
    assert!(disk_jsonl.contains("BAD_TOOL_PNG"));
    assert!(!disk_jsonl.contains("Image omitted"));
    h.valid_transcript().await;
    h.stop().await;
}

#[tokio::test]
async fn media_fallback_escalates_across_multiple_images_when_earlier_image_is_bad() {
    let cache = Arc::new(media_retry::RejectedMediaCache::new(32));
    let mut h = harness_with_media_cache(
        vec![
            script_error(
                ErrorKind::InvalidRequest,
                "Invalid image data: decode error",
            ),
            script_error(
                ErrorKind::InvalidRequest,
                "Invalid image data: decode error",
            ),
            script_text("recovered after 2 stages"),
        ],
        Arc::clone(&cache),
        |_| {},
    )
    .await;

    h.send(Op::UserInput {
        content: vec![
            InputContent::Text {
                text: "check both images".into(),
            },
            InputContent::Image {
                mime_type: "image/png".into(),
                data: "EARLIER_BAD".into(),
            },
            InputContent::Image {
                mime_type: "image/png".into(),
                data: "LATER_GOOD".into(),
            },
        ],
        delivery: InputDelivery::Steer,
        client_id: None,
    })
    .await;

    let [r1, r2, r3] = h.finish_completed_requests().await;

    assert_eq!(count_request_images(&r1), 2);
    assert_eq!(count_request_images(&r2), 1);
    assert!(
        serde_json::to_string(&r2.messages)
            .unwrap()
            .contains("EARLIER_BAD")
    );
    assert_eq!(count_request_images(&r3), 0);

    // LATER_GOOD was stripped in stage 0 without fixing the error; it must NOT
    // be poisoned in the shared cache, while EARLIER_BAD (sole failing image in r2) IS cached.
    let model = origin("a");
    assert_eq!(
        cache.verdict(
            &model,
            &media_retry::image_fingerprint("image/png", "LATER_GOOD")
        ),
        None
    );
    assert!(matches!(
        cache.verdict(
            &model,
            &media_retry::image_fingerprint("image/png", "EARLIER_BAD")
        ),
        Some(media_retry::MediaVerdict::Rejected { .. })
    ));

    h.valid_transcript().await;
    h.stop().await;

    // Fresh session sending only LATER_GOOD sends it intact without omission.
    let mut h2 =
        harness_with_media_cache(vec![script_text("good image accepted")], cache, |_| {}).await;
    h2.send(Op::UserInput {
        content: vec![
            InputContent::Text {
                text: "just the good image".into(),
            },
            InputContent::Image {
                mime_type: "image/png".into(),
                data: "LATER_GOOD".into(),
            },
        ],
        delivery: InputDelivery::Steer,
        client_id: None,
    })
    .await;
    let r_good = h2.request().await;
    h2.end(TurnStatus::Completed).await;
    assert_eq!(count_request_images(&r_good), 1);
    assert!(
        serde_json::to_string(&r_good.messages)
            .unwrap()
            .contains("LATER_GOOD")
    );
    h2.stop().await;
}

#[tokio::test]
async fn media_fallback_ignores_non_media_invalid_request_errors() {
    let cache = Arc::new(media_retry::RejectedMediaCache::new(32));
    let mut h = harness_with_media_cache(
        vec![script_error(
            ErrorKind::InvalidRequest,
            "invalid tool schema",
        )],
        Arc::clone(&cache),
        |_| {},
    )
    .await;

    h.send(Op::UserInput {
        content: vec![
            InputContent::Text {
                text: "look".into(),
            },
            InputContent::Image {
                mime_type: "image/png".into(),
                data: "VALID_IMG".into(),
            },
        ],
        delivery: InputDelivery::Steer,
        client_id: None,
    })
    .await;

    let r1 = h.request().await;
    h.end(TurnStatus::Failed).await;
    assert_eq!(count_request_images(&r1), 1);
    assert!(h.requests.try_recv().is_err());
    h.valid_transcript().await;
    h.stop().await;
}

#[tokio::test]
async fn media_fallback_handles_too_many_images_without_poisoning_valid_fingerprints() {
    let cache = Arc::new(media_retry::RejectedMediaCache::new(32));
    let mut h = harness_with_media_cache(
        vec![
            script_error(
                ErrorKind::InvalidRequest,
                "Too many images in request: 3 > 1",
            ),
            script_text("accepted with newest image"),
        ],
        Arc::clone(&cache),
        |_| {},
    )
    .await;

    h.send(Op::UserInput {
        content: vec![
            InputContent::Text {
                text: "compare three".into(),
            },
            InputContent::Image {
                mime_type: "image/png".into(),
                data: "VALID_1".into(),
            },
            InputContent::Image {
                mime_type: "image/png".into(),
                data: "VALID_2".into(),
            },
            InputContent::Image {
                mime_type: "image/png".into(),
                data: "VALID_3".into(),
            },
        ],
        delivery: InputDelivery::Steer,
        client_id: None,
    })
    .await;

    let r1 = h.request().await;
    let r2 = h.request().await;
    h.end(TurnStatus::Completed).await;
    assert!(h.requests.try_recv().is_err());

    assert_eq!(count_request_images(&r1), 3);
    assert_eq!(count_request_images(&r2), 1);
    let r2_json = serde_json::to_string(&r2.messages).unwrap();
    assert!(r2_json.contains("VALID_3"));
    assert!(r2_json.contains("Earlier image omitted"));

    let model = origin("a");
    assert_eq!(
        cache.verdict(
            &model,
            &media_retry::image_fingerprint("image/png", "VALID_1")
        ),
        None
    );
    assert_eq!(
        cache.verdict(
            &model,
            &media_retry::image_fingerprint("image/png", "VALID_2")
        ),
        None
    );
    assert_eq!(
        cache.verdict(
            &model,
            &media_retry::image_fingerprint("image/png", "VALID_3")
        ),
        Some(media_retry::MediaVerdict::Accepted)
    );
    assert_eq!(cache.count_limit(&model), Some(1));

    let disk_jsonl = std::fs::read_to_string(&h.path).unwrap();
    assert!(disk_jsonl.contains("VALID_1"));
    assert!(disk_jsonl.contains("VALID_2"));
    assert!(disk_jsonl.contains("VALID_3"));
    h.valid_transcript().await;
    h.stop().await;
}

#[tokio::test]
async fn terminal_rejection_code_with_invalid_image_message_sends_single_request() {
    let cache = Arc::new(media_retry::RejectedMediaCache::new(32));
    let terminal_err = ProviderError::new(ErrorKind::InvalidRequest, "Invalid image")
        .with_code("content_policy_violation")
        .with_terminal_rejection(tiechui_providers::TerminalRejection::ContentPolicy);
    let mut h = harness_with_media_cache(
        vec![Script {
            error: Some(terminal_err),
            steps: VecDeque::new(),
        }],
        Arc::clone(&cache),
        |_| {},
    )
    .await;

    h.send(Op::UserInput {
        content: vec![
            InputContent::Text {
                text: "inspect".into(),
            },
            InputContent::Image {
                mime_type: "image/png".into(),
                data: "POLICY_IMG".into(),
            },
        ],
        delivery: InputDelivery::Steer,
        client_id: None,
    })
    .await;

    let r1 = h.request().await;
    h.end(TurnStatus::Failed).await;
    assert_eq!(count_request_images(&r1), 1);
    assert!(
        h.requests.try_recv().is_err(),
        "structured terminal rejection must send strictly 1 request"
    );
    assert_eq!(
        cache.verdict(
            &origin("a"),
            &media_retry::image_fingerprint("image/png", "POLICY_IMG")
        ),
        None
    );
    h.stop().await;
}

#[tokio::test]
async fn hidden_reasoning_usage_triggers_convergence_retry_and_exhausted_thinking_fails() {
    let hidden_length = || {
        Script::events(vec![StreamEvent::Finish {
            reason: StopReason::Length,
            usage: Usage {
                input: 12,
                output: 1000,
                reasoning: 1000,
                ..Default::default()
            },
        }])
    };
    let mut recovered = Harness::with_retry(
        vec![hidden_length(), answer("converged after hidden reasoning")],
        Arc::new(BoundedRetry {
            max_retries: 2,
            initial_delay: Duration::ZERO,
            max_delay: Duration::ZERO,
        }),
    )
    .await;
    recovered.input("solve", InputDelivery::Steer).await;
    let r1 = recovered.request().await;
    let r2 = recovered.request().await;
    recovered.end(TurnStatus::Completed).await;
    assert!(recovered.requests.try_recv().is_err());
    assert!(
        !serde_json::to_string(&r1.messages)
            .unwrap()
            .contains("output token budget")
    );
    assert!(
        serde_json::to_string(&r2.messages)
            .unwrap()
            .contains("output token budget")
    );
    recovered.stop().await;

    // Exhausted pure-thinking Length must fail instead of completing as success.
    let mut exhausted = Harness::with_retry(
        vec![hidden_length()],
        Arc::new(BoundedRetry {
            max_retries: 0,
            initial_delay: Duration::ZERO,
            max_delay: Duration::ZERO,
        }),
    )
    .await;
    exhausted.input("solve", InputDelivery::Steer).await;
    exhausted.request().await;
    exhausted.end(TurnStatus::Failed).await;
    assert!(exhausted.requests.try_recv().is_err());
    exhausted.stop().await;
}

#[tokio::test]
async fn thinking_deltas_flush_in_order_once_visible_text_commits() {
    let mut h = Harness::with_retry(
        vec![Script::events(vec![
            StreamEvent::ThinkingDelta {
                index: 0,
                delta: "Step 1. ".into(),
            },
            StreamEvent::ThinkingDelta {
                index: 0,
                delta: "Step 2.".into(),
            },
            StreamEvent::TextDelta {
                index: 1,
                delta: "Final answer".into(),
            },
            finish(StopReason::EndTurn),
        ])],
        Arc::new(BoundedRetry {
            max_retries: 0,
            initial_delay: Duration::ZERO,
            max_delay: Duration::ZERO,
        }),
    )
    .await;
    h.input("think then answer", InputDelivery::Steer).await;
    h.request().await;
    h.end(TurnStatus::Completed).await;

    let started_thinking = h.seen.iter().position(|e| {
        matches!(
            e.event,
            EventKind::ItemStarted {
                item: Item::Known(KnownItem::Thinking { .. }),
                ..
            }
        )
    });
    let started_text = h.seen.iter().position(|e| {
        matches!(
            e.event,
            EventKind::ItemStarted {
                item: Item::Known(KnownItem::AssistantMessage { .. }),
                ..
            }
        )
    });
    assert!(
        started_thinking.is_some()
            && started_text.is_some()
            && started_thinking.unwrap() < started_text.unwrap(),
        "buffered thinking must flush before visible text item starts"
    );
    assert_event_items(&h.seen);
    h.valid_transcript().await;
    h.stop().await;
}

#[tokio::test]
async fn overflow_compaction_does_not_reset_abnormal_or_thinking_loop_recovery_budgets() {
    let empty = || Script::events(vec![finish(StopReason::EndTurn)]);
    let long_user_1 = format!("first context {}", "detail ".repeat(80));
    let long_user_2 = format!("second context {}", "detail ".repeat(80));

    // Two prior turns give overflow compaction a compressible prefix;
    // Turn 3 hits empty (retry 1), empty (retry 2), ContextOverflow -> compact summary -> empty (must NOT get retry 3).
    let mut h = Harness::with_compaction(
        vec![
            answer(&format!("first turn reply {}", "notes ".repeat(40))),
            answer(&format!("second turn reply {}", "notes ".repeat(40))),
            empty(),
            empty(),
            Script::error(ErrorKind::ContextOverflow),
            answer("## Goal\nCompacted summary for test"),
            empty(),
        ],
        Arc::new(BoundedRetry {
            max_retries: 5,
            initial_delay: Duration::ZERO,
            max_delay: Duration::ZERO,
        }),
        json!({"type":"object"}),
        |_| {},
        tiechui_module_api::CompactionConfig {
            enabled: true,
            keep_recent_tokens: 10,
            ..Default::default()
        },
    )
    .await;
    h.input(&long_user_1, InputDelivery::Steer).await;
    h.request().await;
    h.end(TurnStatus::Completed).await;
    h.input(&long_user_2, InputDelivery::Steer).await;
    h.request().await;
    h.end(TurnStatus::Completed).await;

    h.input("third turn", InputDelivery::Steer).await;
    // empty 1, empty 2, overflow, compaction summary, post-compaction empty (fails immediately: no 3rd abnormal retry).
    for _ in 0..5 {
        h.request().await;
    }
    h.end(TurnStatus::Failed).await;
    assert!(
        h.requests.try_recv().is_err(),
        "overflow compaction must not reopen abnormal retry budget"
    );
    h.stop().await;

    // Thinking loop silent retry (max 1) must not reopen after overflow compaction.
    let mut loop_turn = Harness::with_compaction(
        vec![
            answer(&format!("first turn reply {}", "notes ".repeat(40))),
            answer(&format!("second turn reply {}", "notes ".repeat(40))),
            Script::events(
                (0..loop_guard::LOOP_WINDOW + 10)
                    .map(|_| StreamEvent::ThinkingDelta {
                        index: 0,
                        delta: "让我再检查一下。".into(),
                    })
                    .chain(std::iter::once(finish(StopReason::EndTurn)))
                    .collect(),
            ),
            Script::error(ErrorKind::ContextOverflow),
            answer("## Goal\nCompacted summary after thinking loop"),
            Script::events(
                (0..loop_guard::LOOP_WINDOW + 10)
                    .map(|_| StreamEvent::ThinkingDelta {
                        index: 0,
                        delta: "让我再检查一下。".into(),
                    })
                    .chain(std::iter::once(finish(StopReason::EndTurn)))
                    .collect(),
            ),
        ],
        Arc::new(BoundedRetry {
            max_retries: 3,
            initial_delay: Duration::ZERO,
            max_delay: Duration::ZERO,
        }),
        json!({"type":"object"}),
        |_| {},
        tiechui_module_api::CompactionConfig {
            enabled: true,
            keep_recent_tokens: 10,
            ..Default::default()
        },
    )
    .await;
    loop_turn.input(&long_user_1, InputDelivery::Steer).await;
    loop_turn.request().await;
    loop_turn.end(TurnStatus::Completed).await;
    loop_turn.input(&long_user_2, InputDelivery::Steer).await;
    loop_turn.request().await;
    loop_turn.end(TurnStatus::Completed).await;

    loop_turn
        .input("loop then compact", InputDelivery::Steer)
        .await;
    // loop 1 (silent retry), overflow, compact summary, loop 2 (must fail, no 2nd silent retry).
    for _ in 0..4 {
        loop_turn.request().await;
    }
    loop_turn.end(TurnStatus::Failed).await;
    assert!(
        loop_turn.requests.try_recv().is_err(),
        "overflow compaction must not grant a second thinking-loop silent retry"
    );
    loop_turn.stop().await;
}

#[tokio::test]
async fn mid_flight_set_model_records_media_verdicts_under_originating_model() {
    let cache = Arc::new(media_retry::RejectedMediaCache::new(32));
    let (gate_tx, gate_rx) = oneshot::channel();
    let mut options = HarnessOptions::temp(Arc::new(BoundedRetry {
        max_retries: 0,
        initial_delay: Duration::ZERO,
        max_delay: Duration::ZERO,
    }));
    options.media_cache = Some(Arc::clone(&cache));
    let mut h = Harness::spawn_with_provider(
        options,
        |requests| {
            Arc::new(FakeProvider {
                scripts: Mutex::new(VecDeque::from([Script {
                    error: None,
                    steps: VecDeque::from([
                        Step::Wait(gate_rx),
                        Step::Event(StreamEvent::TextDelta {
                            index: 0,
                            delta: "accepted on model a".into(),
                        }),
                        Step::Event(finish(StopReason::EndTurn)),
                    ]),
                }])),
                requests,
            })
        },
        |_, _| {},
    )
    .await;

    h.send(Op::UserInput {
        content: vec![
            InputContent::Text {
                text: "look".into(),
            },
            InputContent::Image {
                mime_type: "image/png".into(),
                data: "MID_FLIGHT_IMG".into(),
            },
        ],
        delivery: InputDelivery::Steer,
        client_id: None,
    })
    .await;
    let r1 = h.request().await;
    assert_eq!(r1.model, ModelId("a".into()));

    // Switch active model to b while model a request is still in flight.
    h.send(Op::SetModel {
        provider: "fake".into(),
        model: "b".into(),
    })
    .await;
    h.until(|event| {
        matches!(
            event,
            EventKind::SessionUpdated { model, .. } if model.id == "b"
        )
    })
    .await;

    let _ = gate_tx.send(());
    h.end(TurnStatus::Completed).await;

    let fp = media_retry::image_fingerprint("image/png", "MID_FLIGHT_IMG");
    assert_eq!(
        cache.verdict(&origin("a"), &fp),
        Some(media_retry::MediaVerdict::Accepted)
    );
    assert_eq!(cache.verdict(&origin("b"), &fp), None);
    h.stop().await;
}

#[tokio::test]
async fn terminal_rejection_skips_auto_compaction_even_when_compaction_enabled_and_over_threshold()
{
    for terminal in [
        ProviderError::new(ErrorKind::InvalidRequest, "Invalid image")
            .with_code("content_policy_violation")
            .with_terminal_rejection(tiechui_providers::TerminalRejection::ContentPolicy),
        ProviderError::new(ErrorKind::InvalidRequest, "Project spend limit exceeded")
            .with_terminal_rejection(tiechui_providers::TerminalRejection::UsageLimit),
    ] {
        // FakeProvider context_window is 10_000; set reserve_tokens = 9_990 so
        // auto_compact(false) WILL trigger as soon as prior usage/history exceeds 10 tokens.
        let mut h = Harness::with_compaction(
            vec![
                answer("prior assistant reply"),
                Script {
                    error: Some(terminal.clone()),
                    steps: VecDeque::new(),
                },
                answer("## Goal\nUnexpected compaction summary"),
            ],
            Arc::new(BoundedRetry {
                max_retries: 2,
                initial_delay: Duration::ZERO,
                max_delay: Duration::ZERO,
            }),
            json!({"type":"object"}),
            |_| {},
            tiechui_module_api::CompactionConfig {
                enabled: true,
                reserve_tokens: 9_990,
                keep_recent_tokens: 1,
                ..Default::default()
            },
        )
        .await;

        let big_user = "prior context word ".repeat(80);
        h.input(&big_user, InputDelivery::Steer).await;
        h.request().await;
        h.end(TurnStatus::Completed).await;

        h.send(Op::UserInput {
            content: vec![
                InputContent::Text {
                    text: "analyze this".into(),
                },
                InputContent::Image {
                    mime_type: "image/png".into(),
                    data: "TERMINAL_WITH_COMPACT_IMG".into(),
                },
            ],
            delivery: InputDelivery::Steer,
            client_id: None,
        })
        .await;
        let _req = h.request().await;
        h.end(TurnStatus::Failed).await;
        assert!(
            h.requests.try_recv().is_err(),
            "terminal rejection ({terminal}) must not trigger retry, media fallback, or auto-compaction"
        );
        h.stop().await;
    }
}

#[tokio::test]
async fn turn_start_auto_compact_terminal_rejection_fails_without_sending_main_request() {
    for terminal in [
        ProviderError::new(ErrorKind::InvalidRequest, "Project spend limit exceeded")
            .with_terminal_rejection(tiechui_providers::TerminalRejection::UsageLimit),
        ProviderError::new(ErrorKind::InvalidRequest, "Policy blocked summary")
            .with_code("content_policy_violation")
            .with_terminal_rejection(tiechui_providers::TerminalRejection::ContentPolicy),
    ] {
        // FakeProvider context_window is 10_000; reserve_tokens = 9_990 forces turn-start
        // auto_compact(true) once prior history exceeds 10 tokens.
        let mut h = Harness::with_compaction(
            vec![
                answer("prior assistant reply"),
                Script {
                    error: Some(terminal.clone()),
                    steps: VecDeque::new(),
                },
                answer("unexpected main request after terminal summary rejection"),
            ],
            Arc::new(BoundedRetry {
                max_retries: 2,
                initial_delay: Duration::ZERO,
                max_delay: Duration::ZERO,
            }),
            json!({"type":"object"}),
            |_| {},
            tiechui_module_api::CompactionConfig {
                enabled: true,
                reserve_tokens: 9_990,
                keep_recent_tokens: 1,
                ..Default::default()
            },
        )
        .await;

        let big_user = "prior context word ".repeat(80);
        h.input(&big_user, InputDelivery::Steer).await;
        h.request().await;
        h.end(TurnStatus::Completed).await;

        h.input("follow-up after threshold", InputDelivery::Steer)
            .await;
        let _summary_req = h.request().await;
        h.end(TurnStatus::Failed).await;
        assert!(
            h.requests.try_recv().is_err(),
            "turn-start auto-compact terminal rejection ({terminal}) must not retry or send main request"
        );
        h.stop().await;
    }
}

#[tokio::test]
async fn empty_thinking_deltas_do_not_exhaust_buffer_and_buffer_cap_flushes_and_disables_silent_retry()
 {
    // Part 1: 5000 empty ThinkingDeltas across distinct indices followed by a repeating thinking
    // loop still silently retries without leaking thinking events or creating empty blocks.
    let mut empty_flood_events: Vec<StreamEvent> = (0..5_000u32)
        .map(|index| StreamEvent::ThinkingDelta {
            index,
            delta: String::new(),
        })
        .collect();
    for _ in 0..loop_guard::LOOP_WINDOW + 10 {
        empty_flood_events.push(StreamEvent::ThinkingDelta {
            index: 5_000,
            delta: "让我再确认一下。".into(),
        });
    }
    empty_flood_events.push(finish(StopReason::EndTurn));

    // Second response also opens with 5000 distinct-index empty ThinkingDeltas before the text
    // answer so we can verify no empty thinking blocks are persisted in response/history.
    let mut clean_with_empty_flood: Vec<StreamEvent> = (0..5_000u32)
        .map(|index| StreamEvent::ThinkingDelta {
            index,
            delta: String::new(),
        })
        .collect();
    clean_with_empty_flood.push(StreamEvent::TextDelta {
        index: 5_001,
        delta: "clean answer after empty-delta flood".into(),
    });
    clean_with_empty_flood.push(finish(StopReason::EndTurn));

    let mut h1 = Harness::with_retry(
        vec![
            Script::events(empty_flood_events),
            Script::events(clean_with_empty_flood),
        ],
        Arc::new(BoundedRetry {
            max_retries: 0,
            initial_delay: Duration::ZERO,
            max_delay: Duration::ZERO,
        }),
    )
    .await;
    h1.input("start", InputDelivery::Steer).await;
    let _r1 = h1.request().await;
    let _r2 = h1.request().await;
    let events = Mutex::new(Vec::new());
    h1.until(|ev| {
        events.lock().unwrap().push(ev.clone());
        matches!(
            ev,
            EventKind::TurnCompleted { turn } if turn.status == TurnStatus::Completed
        )
    })
    .await;
    let leaked_thinking = events.lock().unwrap().iter().any(|ev| {
        matches!(
            ev,
            EventKind::ItemStarted {
                item: Item::Known(KnownItem::Thinking { .. }),
                ..
            } | EventKind::ItemCompleted {
                item: Item::Known(KnownItem::Thinking { .. }),
                ..
            }
        )
    });
    assert!(
        !leaked_thinking,
        "empty thinking deltas across distinct indices must not leak or create thinking blocks"
    );
    let persisted = std::fs::read_to_string(&h1.path).unwrap();
    assert!(
        persisted.contains("clean answer after empty-delta flood"),
        "expected final answer persisted in session jsonl"
    );
    assert!(
        !persisted.contains("\"type\":\"thinking\""),
        "distinct-index empty ThinkingDeltas must not materialize empty thinking blocks in response"
    );
    h1.stop().await;

    // Part 2: Exceeding MAX_PRE_COMMIT_BUFFERED_BYTES with distinct non-looping thinking deltas
    // flushes immediately and disables silent retry if a thinking loop then occurs.
    let pad = "x".repeat(1000);
    let mut over_cap_events: Vec<StreamEvent> = (0..280)
        .map(|i| StreamEvent::ThinkingDelta {
            index: 0,
            delta: format!("Unique thinking step {i}: {pad}.\n"),
        })
        .collect();
    for _ in 0..loop_guard::LOOP_WINDOW + 10 {
        over_cap_events.push(StreamEvent::ThinkingDelta {
            index: 0,
            delta: "Stuck loop after cap.\n".into(),
        });
    }
    over_cap_events.push(finish(StopReason::EndTurn));

    let mut h2 = Harness::with_retry(
        vec![Script::events(over_cap_events), answer("should never run")],
        Arc::new(BoundedRetry {
            max_retries: 0,
            initial_delay: Duration::ZERO,
            max_delay: Duration::ZERO,
        }),
    )
    .await;
    h2.input("overflow buffer", InputDelivery::Steer).await;
    let _r1 = h2.request().await;
    let events2 = Mutex::new(Vec::new());
    h2.until(|ev| {
        events2.lock().unwrap().push(ev.clone());
        matches!(
            ev,
            EventKind::TurnCompleted { turn } if turn.status == TurnStatus::Failed
        )
    })
    .await;
    assert!(
        h2.requests.try_recv().is_err(),
        "once pre-commit thinking buffer hits cap and flushes, silent retry must be disabled"
    );
    let flushed_thinking = events2.lock().unwrap().iter().any(|ev| {
        matches!(
            ev,
            EventKind::ItemStarted {
                item: Item::Known(KnownItem::Thinking { .. }),
                ..
            }
        )
    });
    assert!(
        flushed_thinking,
        "exceeding pre-commit thinking buffer cap must flush thinking events"
    );
    h2.stop().await;
}

#[tokio::test]
async fn set_model_during_async_projection_keeps_replay_consistent_with_requested_model() {
    struct SelectiveVisionProvider {
        inner: FakeProvider,
    }

    #[async_trait]
    impl ModelProvider for SelectiveVisionProvider {
        fn capabilities(&self, model: &ModelId) -> ModelCapabilities {
            ModelCapabilities {
                context_window: 10_000,
                max_output: 1_000,
                reasoning: true,
                images: model.0 == "a",
            }
        }

        async fn stream(
            &self,
            request: ModelRequest,
            cancel: CancellationToken,
        ) -> Result<BoxStream<'static, Result<StreamEvent, ProviderError>>, ProviderError> {
            self.inner.stream(request, cancel).await
        }
    }

    struct PausingProjection {
        entered: Mutex<Option<oneshot::Sender<()>>>,
        release: Mutex<Option<oneshot::Receiver<()>>>,
    }

    #[async_trait]
    impl tiechui_module_api::RequestProjection for PausingProjection {
        async fn project(
            &self,
            _ctx: tiechui_module_api::ProjectionContext,
            _cancel: CancellationToken,
        ) -> Result<Option<tiechui_module_api::ProjectedRequest>, ToolError> {
            let entered = self.entered.lock().unwrap().take();
            let release = self.release.lock().unwrap().take();
            if let Some(tx) = entered {
                let _ = tx.send(());
            }
            if let Some(rx) = release {
                let _ = rx.await;
            }
            Ok(None)
        }
    }

    let (entered_tx, entered_rx) = oneshot::channel();
    let (release_tx, release_rx) = oneshot::channel();
    let projection = Arc::new(PausingProjection {
        entered: Mutex::new(Some(entered_tx)),
        release: Mutex::new(Some(release_rx)),
    });

    let options = HarnessOptions::temp(Arc::new(BoundedRetry {
        max_retries: 0,
        initial_delay: Duration::ZERO,
        max_delay: Duration::ZERO,
    }));
    let mut h = Harness::spawn_with_provider(
        options,
        |requests| {
            Arc::new(SelectiveVisionProvider {
                inner: FakeProvider {
                    scripts: Mutex::new(VecDeque::from([
                        answer("vision model a saw image"),
                        answer("non-vision model b reply"),
                    ])),
                    requests,
                },
            })
        },
        move |registry, _| {
            registry.register_projection(projection);
        },
    )
    .await;

    h.send(Op::UserInput {
        content: vec![
            InputContent::Text {
                text: "describe".into(),
            },
            InputContent::Image {
                mime_type: "image/png".into(),
                data: "SNAPSHOT_VISION_IMG".into(),
            },
        ],
        delivery: InputDelivery::Steer,
        client_id: None,
    })
    .await;

    entered_rx.await.unwrap();
    // Switch active model from vision model 'a' to non-vision model 'b' mid-projection.
    h.send(Op::SetModel {
        provider: "fake".into(),
        model: "b".into(),
    })
    .await;
    h.until(|event| {
        matches!(
            event,
            EventKind::SessionUpdated { model, .. } if model.id == "b"
        )
    })
    .await;
    let _ = release_tx.send(());

    let r1 = h.request().await;
    assert_eq!(r1.model, ModelId("a".into()));
    let has_image = r1.messages.iter().any(|m| {
        m.content
            .iter()
            .any(|c| matches!(c, Content::Image { data, .. } if data == "SNAPSHOT_VISION_IMG"))
    });
    assert!(
        has_image,
        "request sent to vision model a must keep image even though SetModel switched to non-vision b during projection"
    );
    h.end(TurnStatus::Completed).await;

    // Subsequent turn runs on non-vision model b and replaces image with text placeholder.
    h.input("next", InputDelivery::Steer).await;
    let r2 = h.request().await;
    assert_eq!(r2.model, ModelId("b".into()));
    let r2_has_image = r2
        .messages
        .iter()
        .any(|m| m.content.iter().any(|c| matches!(c, Content::Image { .. })));
    assert!(!r2_has_image);
    h.end(TurnStatus::Completed).await;
    h.stop().await;
}

#[tokio::test]
async fn actor_resolves_epoch_mismatch_receipt_when_branch_beats_stale_submission() {
    let mut h = Harness::new(vec![answer("first turn")]).await;
    h.input("turn one", InputDelivery::Steer).await;
    h.request().await;
    h.end(TurnStatus::Completed).await;

    let entry_id = h.thread.0.clone();

    // Send Op::Branch to advance epoch 0 -> 1, followed immediately by a stale epoch-0 submission.
    let branch_id = SubmissionId("branch-sub".into());
    let branch_receipt = h
        .handle
        .state
        .register_receipt(branch_id.clone())
        .expect("native SessionActor must track receipts");
    h.handle
        .submissions
        .send(Box::new(Submission {
            id: branch_id,
            thread_id: h.thread.clone(),
            epoch: SessionEpoch(0),
            op: Op::Branch { entry_id },
        }))
        .await
        .unwrap();

    let stale_id = SubmissionId("stale-after-branch".into());
    let stale_receipt = h
        .handle
        .state
        .register_receipt(stale_id.clone())
        .expect("native SessionActor must track receipts");
    h.handle
        .submissions
        .send(Box::new(Submission {
            id: stale_id,
            thread_id: h.thread.clone(),
            epoch: SessionEpoch(0),
            op: Op::UserInput {
                content: vec![InputContent::Text {
                    text: "stale input".into(),
                }],
                delivery: InputDelivery::FollowUp,
                client_id: None,
            },
        }))
        .await
        .unwrap();

    assert_eq!(branch_receipt.recv().await, SubmissionReceipt::Accepted);
    assert_eq!(stale_receipt.recv().await, SubmissionReceipt::EpochMismatch);
    assert!(
        h.requests.try_recv().is_err(),
        "stale epoch submission must not start a turn"
    );
    h.stop().await;
}

#[tokio::test]
async fn interactive_command_rejects_command_input_receipt_instead_of_accepting() {
    struct ModalHold {
        entered: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
        release: Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
    }

    #[async_trait::async_trait]
    impl tiechui_module_api::Command for ModalHold {
        fn info(&self) -> CommandInfo {
            CommandInfo {
                name: "modal_hold".into(),
                description: "Hold modal command loop open".into(),
                argument_hint: None,
                kind: Default::default(),
            }
        }
        fn interactive(&self) -> bool {
            true
        }
        async fn run(&self, _: &str, _: CancellationToken) -> Result<String, ToolError> {
            unreachable!()
        }
        async fn session_run(
            &self,
            _: &str,
            _: tiechui_module_api::CommandSession,
            _: CancellationToken,
        ) -> Result<String, ToolError> {
            let tx = self.entered.lock().unwrap().take();
            if let Some(tx) = tx {
                let _ = tx.send(());
            }
            let rx = self.release.lock().unwrap().take();
            if let Some(rx) = rx {
                let _ = rx.await;
            }
            Ok(String::new())
        }
    }

    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    let command = Arc::new(ModalHold {
        entered: Mutex::new(Some(entered_tx)),
        release: Mutex::new(Some(release_rx)),
    });
    let mut h = Harness::with_contributions(
        vec![],
        Arc::new(BoundedRetry::default()),
        json!({"type":"object"}),
        move |registry| registry.register_command(command),
    )
    .await;

    h.send(Op::RunCommand {
        name: "modal_hold".into(),
        arguments: String::new(),
    })
    .await;
    entered_rx.await.unwrap();

    // While the modal command is open, CommandInput (e.g. btw/ask) must resolve Rejected, not Accepted.
    let btw_id = SubmissionId("btw-during-modal".into());
    let btw_receipt = h
        .handle
        .state
        .register_receipt(btw_id.clone())
        .expect("native SessionActor must track receipts");
    h.handle
        .submissions
        .send(Box::new(Submission {
            id: btw_id,
            thread_id: h.thread.clone(),
            epoch: SessionEpoch(0),
            op: Op::CommandInput {
                name: "btw".into(),
                data: json!({"__btw_rpc": 1}),
            },
        }))
        .await
        .unwrap();
    match btw_receipt.recv().await {
        SubmissionReceipt::Rejected(message) => {
            assert!(message.contains("open command"), "{message}");
        }
        other => panic!("expected SubmissionReceipt::Rejected during modal command, got {other:?}"),
    }

    // InputState remains accepted while modal command is open.
    let state_id = SubmissionId("input-state-during-modal".into());
    let state_receipt = h
        .handle
        .state
        .register_receipt(state_id.clone())
        .expect("native SessionActor must track receipts");
    h.handle
        .submissions
        .send(Box::new(Submission {
            id: state_id,
            thread_id: h.thread.clone(),
            epoch: SessionEpoch(0),
            op: Op::InputState { blocked: true },
        }))
        .await
        .unwrap();
    assert_eq!(state_receipt.recv().await, SubmissionReceipt::Accepted);

    let _ = release_tx.send(());
    h.stop().await;
}

#[test]
fn submission_channel_uses_boxed_submissions() {
    assert_eq!(
        std::mem::size_of::<Box<Submission>>(),
        std::mem::size_of::<usize>()
    );
    assert!(std::mem::size_of::<Box<Submission>>() < std::mem::size_of::<Submission>());
    let _assert_sender_type: fn(&SessionHandle) -> &mpsc::Sender<Box<Submission>> =
        |handle| &handle.submissions;
}

async fn next_turn_completed(h: &mut Harness) -> Turn {
    let event = h
        .until(|event| matches!(event, EventKind::TurnCompleted { .. }))
        .await;
    let EventKind::TurnCompleted { turn } = event.event else {
        unreachable!()
    };
    turn
}

async fn resumed_turns(h: &mut Harness) -> Vec<Turn> {
    let (mut resumed, shutdown, _rx) = h.resume(vec![], origin("a"), SessionEpoch(1)).await;
    let turns = loop {
        let ev = tokio::time::timeout(Duration::from_secs(5), resumed.events.recv())
            .await
            .unwrap()
            .unwrap();
        if let EventKind::ThreadStarted { thread, .. } = ev.event {
            break thread.turns;
        }
    };
    shutdown.cancel();
    tokio::time::timeout(Duration::from_secs(5), resumed.task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    turns
}

fn assert_turn_failure(
    label: &str,
    actual: Option<&TurnFailure>,
    expected_kind: Option<TurnFailureKind>,
    expected_delay_ms: Option<u64>,
    before_ms: u64,
    after_ms: u64,
) {
    let Some(kind) = expected_kind else {
        assert_eq!(actual, None, "{label}");
        return;
    };
    let failure = actual.unwrap_or_else(|| panic!("{label}: expected TurnFailure"));
    assert_eq!(failure.kind, kind, "{label}");
    assert_eq!(failure.window_minutes, None, "{label}");
    assert_eq!(failure.login_command, None, "{label}");
    let Some(delay_ms) = expected_delay_ms else {
        assert_eq!(failure.resets_at, None, "{label}");
        return;
    };
    let resets_at = failure
        .resets_at
        .unwrap_or_else(|| panic!("{label}: expected resets_at"));
    assert!(
        resets_at >= before_ms.saturating_add(delay_ms)
            && resets_at <= after_ms.saturating_add(delay_ms),
        "{label}: resets_at {resets_at} outside [{}, {}]",
        before_ms + delay_ms,
        after_ms + delay_ms
    );
}

async fn run_runtime_failure_case(
    label: &str,
    error: ProviderError,
    expected_kind: Option<TurnFailureKind>,
    expected_delay_ms: Option<u64>,
) {
    let retry_policy = Arc::new(BoundedRetry {
        max_retries: 1,
        initial_delay: Duration::ZERO,
        max_delay: Duration::from_secs(60),
    });
    let script = |err: ProviderError| Script {
        error: Some(err),
        steps: VecDeque::new(),
    };
    let mut h = Harness::with_retry(vec![script(error.clone()), script(error)], retry_policy).await;

    let before_ms = tiechui_session::now_ms();
    h.input("hello", InputDelivery::FollowUp).await;
    let _req = h.request().await;
    let completed = next_turn_completed(&mut h).await;
    let after_ms = tiechui_session::now_ms();

    assert_eq!(completed.status, TurnStatus::Failed, "{label}");
    assert!(
        h.seen.iter().all(|ev| !matches!(
            &ev.event,
            EventKind::RequestRetry {
                failure: Some(_),
                ..
            }
        )),
        "{label}: native retry must omit failure"
    );
    assert_turn_failure(
        label,
        completed.failure.as_ref(),
        expected_kind,
        expected_delay_ms,
        before_ms,
        after_ms,
    );

    let replayed = resumed_turns(&mut h).await;
    assert_eq!(replayed.len(), 1, "{label}");
    assert_eq!(replayed[0].status, TurnStatus::Failed, "{label}");
    assert_eq!(replayed[0].failure, completed.failure, "{label}");
}

#[tokio::test]
async fn runtime_failure_maps_provider_errors_clears_non_failed_and_survives_reopen() {
    use tiechui_providers::TerminalRejection;

    let rate_limit_with_after = ProviderError {
        retry_after: Some(Duration::from_secs(121)),
        ..ProviderError::new(ErrorKind::RateLimit, "too many requests")
    };
    let cases = [
        (
            "billing",
            ProviderError::new(ErrorKind::InvalidRequest, "credit balance is too low")
                .with_terminal_rejection(TerminalRejection::Billing),
            Some(TurnFailureKind::Billing),
            None,
        ),
        (
            "usage_limit",
            ProviderError::new(ErrorKind::InvalidRequest, "monthly spend limit reached")
                .with_terminal_rejection(TerminalRejection::UsageLimit),
            Some(TurnFailureKind::UsageLimit),
            None,
        ),
        (
            "content_policy",
            ProviderError::new(ErrorKind::InvalidRequest, "blocked by safety")
                .with_terminal_rejection(TerminalRejection::ContentPolicy),
            None,
            None,
        ),
        (
            "rate_limit_with_retry_after",
            rate_limit_with_after,
            Some(TurnFailureKind::RateLimit),
            Some(121_000),
        ),
        (
            "rate_limit_without_retry_after",
            ProviderError::new(ErrorKind::RateLimit, "slow down"),
            Some(TurnFailureKind::RateLimit),
            None,
        ),
        (
            "auth",
            ProviderError::new(ErrorKind::Auth, "invalid api key"),
            None,
            None,
        ),
        (
            "overloaded",
            ProviderError::new(ErrorKind::Overloaded, "overloaded"),
            None,
            None,
        ),
        (
            "transient_network",
            ProviderError::new(ErrorKind::TransientNetwork, "connection reset"),
            None,
            None,
        ),
        (
            "context_overflow",
            ProviderError::new(ErrorKind::ContextOverflow, "prompt too long"),
            None,
            None,
        ),
        (
            "invalid_request",
            ProviderError::new(ErrorKind::InvalidRequest, "bad schema"),
            None,
            None,
        ),
        (
            "ambiguous_request",
            ProviderError::new(ErrorKind::AmbiguousRequest, "invalid argument"),
            None,
            None,
        ),
    ];

    for (label, error, expected_kind, expected_delay_ms) in cases {
        run_runtime_failure_case(label, error, expected_kind, expected_delay_ms).await;
    }

    let mut completed_h = Harness::new(vec![answer("ok")]).await;
    completed_h.input("hi", InputDelivery::FollowUp).await;
    completed_h.request().await;
    let done = next_turn_completed(&mut completed_h).await;
    assert_eq!(done.status, TurnStatus::Completed);
    assert_eq!(done.failure, None);
    let replayed = resumed_turns(&mut completed_h).await;
    assert_eq!(replayed[0].status, TurnStatus::Completed);
    assert_eq!(replayed[0].failure, None);

    let (gate_tx, gate_rx) = oneshot::channel();
    let mut interrupted_h = Harness::new(vec![Script {
        error: None,
        steps: VecDeque::from([Step::Wait(gate_rx)]),
    }])
    .await;
    interrupted_h.input("wait", InputDelivery::FollowUp).await;
    let turn_id = interrupted_h.started_turn().await;
    interrupted_h.request().await;
    interrupted_h.send(Op::Interrupt { turn_id }).await;
    let stopped = next_turn_completed(&mut interrupted_h).await;
    drop(gate_tx);
    assert_eq!(stopped.status, TurnStatus::Interrupted);
    assert_eq!(stopped.failure, None);
    let replayed = resumed_turns(&mut interrupted_h).await;
    assert_eq!(replayed[0].status, TurnStatus::Interrupted);
    assert_eq!(replayed[0].failure, None);
}

async fn compaction_failure_harness(scripts: Vec<Script>, reserve_tokens: u64) -> Harness {
    Harness::with_compaction(
        scripts,
        Arc::new(BoundedRetry {
            max_retries: 0,
            initial_delay: Duration::ZERO,
            max_delay: Duration::ZERO,
        }),
        json!({"type": "object"}),
        |_| {},
        tiechui_module_api::CompactionConfig {
            enabled: true,
            reserve_tokens,
            keep_recent_tokens: 1,
            ..Default::default()
        },
    )
    .await
}

#[tokio::test]
async fn runtime_failure_survives_overflow_and_compaction_terminal_paths() {
    use tiechui_providers::TerminalRejection;

    let billing = ProviderError::new(ErrorKind::InvalidRequest, "credit balance is too low")
        .with_terminal_rejection(TerminalRejection::Billing);
    let usage_limit = ProviderError::new(ErrorKind::InvalidRequest, "monthly budget exceeded")
        .with_terminal_rejection(TerminalRejection::UsageLimit);
    let failure_of = |kind| {
        Some(TurnFailure {
            kind,
            window_minutes: None,
            resets_at: None,
            login_command: None,
        })
    };
    let error_script = |err: ProviderError| Script {
        error: Some(err),
        steps: VecDeque::new(),
    };

    let mut overflow = compaction_failure_harness(
        vec![
            answer("prior reply"),
            Script::error(ErrorKind::ContextOverflow),
            error_script(billing),
        ],
        100,
    )
    .await;
    overflow.input("first", InputDelivery::FollowUp).await;
    overflow.request().await;
    overflow.end(TurnStatus::Completed).await;
    overflow.input("second", InputDelivery::FollowUp).await;
    overflow.request().await;
    overflow.request().await;
    let failed = next_turn_completed(&mut overflow).await;
    assert_eq!(failed.status, TurnStatus::Failed);
    assert_eq!(failed.failure, failure_of(TurnFailureKind::Billing));
    assert_eq!(
        resumed_turns(&mut overflow).await.last().unwrap().failure,
        failure_of(TurnFailureKind::Billing)
    );

    let mut begin_compact = compaction_failure_harness(
        vec![answer("prior reply"), error_script(usage_limit.clone())],
        9_990,
    )
    .await;
    let big_user = "context word ".repeat(80);
    begin_compact.input(&big_user, InputDelivery::Steer).await;
    begin_compact.request().await;
    begin_compact.end(TurnStatus::Completed).await;
    begin_compact.input("next", InputDelivery::Steer).await;
    begin_compact.request().await;
    let failed = next_turn_completed(&mut begin_compact).await;
    assert_eq!(failed.status, TurnStatus::Failed);
    assert_eq!(failed.failure, failure_of(TurnFailureKind::UsageLimit));
    assert_eq!(
        resumed_turns(&mut begin_compact)
            .await
            .last()
            .unwrap()
            .failure,
        failure_of(TurnFailureKind::UsageLimit)
    );

    let mut manual_compact = compaction_failure_harness(
        vec![
            answer("first reply"),
            answer("second reply"),
            error_script(usage_limit),
        ],
        100,
    )
    .await;
    for prompt in ["first", "second"] {
        manual_compact.input(prompt, InputDelivery::FollowUp).await;
        manual_compact.request().await;
        manual_compact.end(TurnStatus::Completed).await;
    }
    manual_compact
        .send(Op::Compact { instructions: None })
        .await;
    manual_compact.request().await;
    let failed = next_turn_completed(&mut manual_compact).await;
    assert_eq!(failed.status, TurnStatus::Failed);
    assert_eq!(failed.failure, failure_of(TurnFailureKind::UsageLimit));
    manual_compact.stop().await;
}

#[tokio::test]
async fn native_session_disk_full_emits_once_before_error() {
    for (kind, expect_disk_full) in [
        (std::io::ErrorKind::StorageFull, true),
        (std::io::ErrorKind::QuotaExceeded, true),
        (std::io::ErrorKind::PermissionDenied, false),
    ] {
        let mut h = Harness::new(vec![]).await;
        h.until(|e| matches!(e, EventKind::RetryAvailable { .. }))
            .await;
        let _guard = SessionStore::fail_writes_at(&h.path, kind);
        h.input("hello", InputDelivery::FollowUp).await;
        assert!(
            h.handle.task.await.unwrap().is_err(),
            "{kind:?}: session must close with error"
        );
        let events: Vec<EventKind> = std::iter::from_fn(|| h.handle.events.try_recv().ok())
            .map(|ev| ev.event)
            .collect();
        let disk_full: Vec<usize> = events
            .iter()
            .enumerate()
            .filter_map(|(i, ev)| match ev {
                EventKind::Extension { name, data }
                    if name == tiechui_protocol::DISK_FULL_EVENT =>
                {
                    assert_eq!(*data, serde_json::Value::Null, "{kind:?}");
                    Some(i)
                }
                _ => None,
            })
            .collect();
        let error_idx = events
            .iter()
            .position(|ev| matches!(ev, EventKind::Error { .. }))
            .expect("missing Error event");
        assert_eq!(
            disk_full.len(),
            usize::from(expect_disk_full),
            "{kind:?}: {events:?}"
        );
        assert!(
            disk_full.first().is_none_or(|&idx| idx < error_idx),
            "{kind:?}: disk_full must precede error"
        );
    }
}

#[tokio::test]
async fn should_retry_false_stops_turn_and_compaction_summary_retries_immediately() {
    struct PermissiveRetry;
    impl RetryPolicy for PermissiveRetry {
        fn delay(&self, _: &ProviderError, _: u32) -> Option<Duration> {
            Some(Duration::ZERO)
        }
    }

    let mut turn_denied =
        ProviderError::new(ErrorKind::Overloaded, "service unavailable").with_should_retry(false);
    turn_denied.retry_after = Some(Duration::from_millis(1));
    let mut h = Harness::with_retry(
        vec![Script {
            error: Some(turn_denied.clone()),
            steps: VecDeque::new(),
        }],
        Arc::new(PermissiveRetry),
    )
    .await;
    h.input("hello", InputDelivery::Steer).await;
    h.request().await;
    h.end(TurnStatus::Failed).await;
    assert!(h.requests.try_recv().is_err());
    assert!(
        !h.seen
            .iter()
            .any(|event| matches!(event.event, EventKind::RequestRetry { .. }))
    );
    h.stop().await;

    let mut compact_h = Harness::with_compaction(
        vec![
            answer("first turn reply"),
            answer("second turn reply"),
            Script {
                error: Some(turn_denied),
                steps: VecDeque::new(),
            },
        ],
        Arc::new(PermissiveRetry),
        json!({"type": "object"}),
        |_| {},
        tiechui_module_api::CompactionConfig {
            enabled: true,
            keep_recent_tokens: 1,
            ..Default::default()
        },
    )
    .await;
    for prompt in ["first", "second"] {
        compact_h.input(prompt, InputDelivery::FollowUp).await;
        compact_h.request().await;
        compact_h.end(TurnStatus::Completed).await;
    }
    compact_h.send(Op::Compact { instructions: None }).await;
    compact_h.request().await;
    compact_h
        .until(|event| matches!(event, EventKind::CompactionEnded { error: Some(_), .. }))
        .await;
    assert!(compact_h.requests.try_recv().is_err());
    assert!(
        !compact_h
            .seen
            .iter()
            .any(|event| matches!(event.event, EventKind::RequestRetry { .. }))
    );
    compact_h.stop().await;
}

#[tokio::test]
async fn server_retry_after_exceeding_max_delay_retries_within_server_cap_and_respects_turn_deadline()
 {
    let mut script = Script::error(ErrorKind::RateLimit);
    script.error.as_mut().unwrap().retry_after = Some(Duration::from_millis(40));
    let mut h = Harness::with_retry(
        vec![script, answer("recovered after server wait")],
        Arc::new(BoundedRetry {
            max_retries: 2,
            initial_delay: Duration::from_millis(1),
            max_delay: Duration::from_millis(5),
        }),
    )
    .await;
    h.input("hello", InputDelivery::Steer).await;
    h.request().await;
    h.request().await;
    h.end(TurnStatus::Completed).await;
    assert!(h.seen.iter().any(|event| matches!(
        event.event,
        EventKind::RequestRetry {
            attempt: 1,
            delay_ms: Some(40),
            ..
        }
    )));
    h.stop().await;

    let mut long_wait = Script::error(ErrorKind::RateLimit);
    long_wait.error.as_mut().unwrap().retry_after = Some(Duration::from_secs(90));
    let mut bounded = Harness::with_session_budget(
        vec![long_wait],
        Arc::new(BoundedRetry::default()),
        |_| {},
        tiechui_module_api::SessionBudgetConfig {
            max_turn_duration_sec: Some(1),
            ..Default::default()
        },
    )
    .await;
    let started = Instant::now();
    bounded.input("hello", InputDelivery::Steer).await;
    bounded.request().await;
    bounded.end(TurnStatus::Completed).await;
    assert!(started.elapsed() < Duration::from_secs(4));
    assert!(bounded.requests.try_recv().is_err());
    assert!(bounded.seen.iter().any(|event| matches!(
        &event.event,
        EventKind::ItemCompleted {
            item: Item::Known(KnownItem::AssistantMessage { text, .. }),
            ..
        } if text.contains("max_turn_duration_sec")
    )));
    bounded.stop().await;
}

fn thinking_eof_script(chunks: &[&str], usage: Option<Usage>) -> Script {
    let mut steps = VecDeque::new();
    if let Some(usage) = usage {
        steps.push_back(Step::Event(StreamEvent::Usage { usage }));
    }
    for chunk in chunks {
        steps.push_back(Step::Event(StreamEvent::ThinkingDelta {
            index: 0,
            delta: (*chunk).into(),
        }));
    }
    Script { error: None, steps }
}

fn thinking_error_script(thought: &str, error: ProviderError) -> Script {
    Script {
        error: None,
        steps: VecDeque::from([
            Step::Event(StreamEvent::ThinkingDelta {
                index: 0,
                delta: thought.into(),
            }),
            Step::Error(error),
        ]),
    }
}

#[tokio::test]
async fn pre_commit_thinking_transient_drop_silently_discards_and_retries() {
    let drop_eof = thinking_eof_script(
        &["dropped-eof-part-1 ", "dropped-eof-part-2"],
        Some(Usage {
            input: 20,
            output: 50,
            reasoning: 50,
            partial: true,
            ..Default::default()
        }),
    );
    let drop_err = thinking_error_script(
        "dropped-reset-thought",
        provider_error(ErrorKind::TransientNetwork, "connection reset"),
    );
    let clean = Script::events(vec![
        StreamEvent::ThinkingDelta {
            index: 0,
            delta: "clean reasoning".into(),
        },
        StreamEvent::TextDelta {
            index: 1,
            delta: "final recovered answer".into(),
        },
        finish(StopReason::EndTurn),
    ]);
    let mut h = Harness::with_retry(
        vec![drop_eof, drop_err, clean],
        Arc::new(BoundedRetry {
            max_retries: 3,
            initial_delay: Duration::ZERO,
            max_delay: Duration::ZERO,
        }),
    )
    .await;
    h.input("solve carefully", InputDelivery::Steer).await;
    let r1 = h.request().await;
    let r2 = h.request().await;
    let r3 = h.request().await;
    h.end(TurnStatus::Completed).await;
    assert!(h.requests.try_recv().is_err());
    assert_eq!(r1.messages, r2.messages);
    assert_eq!(r2.messages, r3.messages);

    let retry_attempts: Vec<u32> = h
        .seen
        .iter()
        .filter_map(|event| match event.event {
            EventKind::RequestRetry {
                attempt,
                delay_ms: Some(_),
                ..
            } => Some(attempt),
            _ => None,
        })
        .collect();
    assert_eq!(retry_attempts, [1, 2]);

    let events_json = serde_json::to_string(&h.seen).unwrap();
    assert!(!events_json.contains("dropped-eof-part"), "{events_json}");
    assert!(
        !events_json.contains("dropped-reset-thought"),
        "{events_json}"
    );
    assert!(events_json.contains("clean reasoning"));
    assert!(events_json.contains("final recovered answer"));

    let disk_jsonl = std::fs::read_to_string(&h.path).unwrap();
    assert!(!disk_jsonl.contains("dropped-eof-part"), "{disk_jsonl}");
    assert!(
        !disk_jsonl.contains("dropped-reset-thought"),
        "{disk_jsonl}"
    );
    assert!(!disk_jsonl.contains("request_omission"), "{disk_jsonl}");
    assert!(
        !disk_jsonl.contains(r#""stop_reason":"error""#),
        "{disk_jsonl}"
    );
    assert!(disk_jsonl.contains(r#""reasoning":50"#), "{disk_jsonl}");
    assert!(disk_jsonl.contains("final recovered answer"));
    assert_event_items(&h.seen);
    h.valid_transcript().await;
    h.stop().await;
}

#[tokio::test]
async fn pre_commit_thinking_drop_flushes_and_audits_when_retries_exhausted_or_non_retryable() {
    let mut exhausted = Harness::with_retry(
        vec![
            thinking_eof_script(&["attempt-one-dropped"], None),
            thinking_eof_script(&["attempt-two-exhausted"], None),
        ],
        Arc::new(BoundedRetry {
            max_retries: 1,
            initial_delay: Duration::ZERO,
            max_delay: Duration::ZERO,
        }),
    )
    .await;
    exhausted.input("drop twice", InputDelivery::Steer).await;
    exhausted.request().await;
    exhausted.request().await;
    exhausted.end(TurnStatus::Failed).await;
    assert!(exhausted.requests.try_recv().is_err());
    let events_json = serde_json::to_string(&exhausted.seen).unwrap();
    assert!(!events_json.contains("attempt-one-dropped"));
    assert!(events_json.contains("attempt-two-exhausted"));
    let disk_jsonl = std::fs::read_to_string(&exhausted.path).unwrap();
    assert!(!disk_jsonl.contains("attempt-one-dropped"));
    assert!(disk_jsonl.contains("attempt-two-exhausted"));
    assert!(disk_jsonl.contains("request_omission"));
    assert_event_items(&exhausted.seen);
    exhausted.valid_transcript().await;
    exhausted.stop().await;

    for err in [
        provider_error(ErrorKind::TransientNetwork, "stop").with_should_retry(false),
        provider_error(ErrorKind::InvalidRequest, "bad request"),
    ] {
        let mut h = Harness::with_retry(
            vec![thinking_error_script("non-retryable-thought", err)],
            Arc::new(BoundedRetry {
                max_retries: 3,
                initial_delay: Duration::ZERO,
                max_delay: Duration::ZERO,
            }),
        )
        .await;
        h.input("stop now", InputDelivery::Steer).await;
        h.request().await;
        h.end(TurnStatus::Failed).await;
        assert!(h.requests.try_recv().is_err());
        let disk = std::fs::read_to_string(&h.path).unwrap();
        assert!(disk.contains("non-retryable-thought"));
        assert!(disk.contains("request_omission"));
        assert_event_items(&h.seen);
        h.valid_transcript().await;
        h.stop().await;
    }
}

#[tokio::test]
async fn pre_commit_thinking_drop_flushes_after_visible_output_or_buffer_cap() {
    let committed_drop = Script {
        error: None,
        steps: VecDeque::from([
            Step::Event(StreamEvent::ThinkingDelta {
                index: 0,
                delta: "committed-thought".into(),
            }),
            Step::Event(StreamEvent::TextDelta {
                index: 1,
                delta: "visible prefix".into(),
            }),
            Step::Error(provider_error(ErrorKind::TransientNetwork, "dropped")),
        ]),
    };
    let mut visible = Harness::with_retry(
        vec![committed_drop, answer("after visible drop")],
        Arc::new(BoundedRetry {
            max_retries: 2,
            initial_delay: Duration::ZERO,
            max_delay: Duration::ZERO,
        }),
    )
    .await;
    visible
        .input("stream then drop", InputDelivery::Steer)
        .await;
    visible.request().await;
    visible.request().await;
    visible.end(TurnStatus::Completed).await;
    let visible_disk = std::fs::read_to_string(&visible.path).unwrap();
    assert!(visible_disk.contains("committed-thought"));
    assert!(visible_disk.contains("visible prefix"));
    assert!(visible_disk.contains("request_omission"));
    assert_event_items(&visible.seen);
    visible.valid_transcript().await;
    visible.stop().await;

    let pad = "x".repeat(1000);
    let mut over_cap_steps: VecDeque<Step> = (0..280)
        .map(|i| {
            Step::Event(StreamEvent::ThinkingDelta {
                index: 0,
                delta: format!("Over-cap thinking step {i}: {pad}.\n"),
            })
        })
        .collect();
    over_cap_steps.push_back(Step::Error(provider_error(
        ErrorKind::TransientNetwork,
        "dropped after cap",
    )));
    let mut over_cap = Harness::with_retry(
        vec![
            Script {
                error: None,
                steps: over_cap_steps,
            },
            answer("after over-cap drop"),
        ],
        Arc::new(BoundedRetry {
            max_retries: 2,
            initial_delay: Duration::ZERO,
            max_delay: Duration::ZERO,
        }),
    )
    .await;
    over_cap.input("think big", InputDelivery::Steer).await;
    over_cap.request().await;
    over_cap.request().await;
    over_cap.end(TurnStatus::Completed).await;
    let over_cap_disk = std::fs::read_to_string(&over_cap.path).unwrap();
    assert!(over_cap_disk.contains("Over-cap thinking step 0"));
    assert!(over_cap_disk.contains("request_omission"));
    assert_event_items(&over_cap.seen);
    over_cap.valid_transcript().await;
    over_cap.stop().await;
}

#[tokio::test]
async fn pre_commit_thinking_drop_still_silently_retries_after_thinking_loop_retry() {
    let looping = Script::events(
        (0..loop_guard::LOOP_WINDOW + 10)
            .map(|_| StreamEvent::ThinkingDelta {
                index: 0,
                delta: "让我再检查一下。".into(),
            })
            .chain(std::iter::once(finish(StopReason::EndTurn)))
            .collect(),
    );
    let dropped = thinking_eof_script(&["dropped-after-loop-retry"], None);
    let mut h = Harness::with_retry(
        vec![looping, dropped, answer("recovered after loop and drop")],
        Arc::new(BoundedRetry {
            max_retries: 2,
            initial_delay: Duration::ZERO,
            max_delay: Duration::ZERO,
        }),
    )
    .await;
    h.input("loop then drop", InputDelivery::Steer).await;
    h.request().await;
    h.request().await;
    h.request().await;
    h.end(TurnStatus::Completed).await;
    assert!(h.requests.try_recv().is_err());

    let events_json = serde_json::to_string(&h.seen).unwrap();
    assert!(!events_json.contains("让我再检查一下"));
    assert!(!events_json.contains("dropped-after-loop-retry"));
    let disk_jsonl = std::fs::read_to_string(&h.path).unwrap();
    assert!(!disk_jsonl.contains("让我再检查一下"));
    assert!(!disk_jsonl.contains("dropped-after-loop-retry"));
    assert!(!disk_jsonl.contains("request_omission"));
    assert_event_items(&h.seen);
    h.valid_transcript().await;
    h.stop().await;
}

struct CrossModelProvider {
    scripts: Mutex<VecDeque<Script>>,
    requests: mpsc::UnboundedSender<ModelRequest>,
    window_for_model: fn(&str) -> u64,
    preserves_thinking: fn(&str) -> bool,
}

#[async_trait]
impl ModelProvider for CrossModelProvider {
    fn capabilities(&self, model: &ModelId) -> ModelCapabilities {
        ModelCapabilities {
            context_window: (self.window_for_model)(&model.0),
            max_output: 1000,
            reasoning: true,
            images: true,
        }
    }

    fn warm_cache_preserves_thinking(&self, model: &ModelId) -> bool {
        (self.preserves_thinking)(&model.0)
    }

    async fn stream(
        &self,
        request: ModelRequest,
        _: CancellationToken,
    ) -> Result<BoxStream<'static, Result<StreamEvent, ProviderError>>, ProviderError> {
        self.requests.send(request).unwrap();
        let script = self
            .scripts
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected model request");
        if let Some(error) = script.error {
            return Err(error);
        }
        Ok(Box::pin(futures::stream::unfold(
            script.steps,
            |mut steps| async {
                match steps.pop_front()? {
                    Step::Event(event) => Some((Ok(event), steps)),
                    Step::Error(error) => Some((Err(error), steps)),
                    Step::Wait(wait) => {
                        let _ = wait.await;
                        None
                    }
                    Step::Panic => panic!("isolated provider fixture"),
                }
            },
        )))
    }
}

struct CrossModelBlobTool;

#[async_trait]
impl Tool for CrossModelBlobTool {
    fn spec(&self) -> &ToolSpec {
        static SPEC: std::sync::OnceLock<ToolSpec> = std::sync::OnceLock::new();
        SPEC.get_or_init(|| ToolSpec {
            name: "blob".into(),
            description: "Returns a deterministic sized tool output".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "tag": { "type": "string" },
                    "chars": { "type": "integer" },
                    "with_image": { "type": "boolean" }
                },
                "required": ["tag", "chars"]
            }),
        })
    }

    fn concurrency(&self, _: &serde_json::Value) -> Concurrency {
        Concurrency::Shared
    }

    async fn run(&self, call: ToolCall, _: ToolContext) -> Result<ToolOutput, ToolError> {
        let tag = call.arguments["tag"].as_str().unwrap_or("x");
        let chars = call.arguments["chars"].as_u64().unwrap_or(0) as usize;
        let with_image = call.arguments["with_image"].as_bool().unwrap_or(false);
        let body = format!("HEAD_{tag}_{}_TAIL_{tag}", "d".repeat(chars));
        let mut blocks = vec![text_content(body)];
        if with_image {
            blocks.push(Content::Image {
                mime_type: "image/png".into(),
                data: format!("CROSS_MODEL_TOOL_IMG_{tag}"),
            });
        }
        Ok(ToolOutput {
            content: blocks,
            ..ToolOutput::default()
        })
    }
}

fn blob_call_script(id: &str, tag: &str, chars: usize, with_image: bool) -> Script {
    Script::events(vec![
        StreamEvent::ContentComplete {
            index: 0,
            content: Content::ToolCall(ToolCall {
                id: id.into(),
                name: "blob".into(),
                arguments: json!({
                    "tag": tag,
                    "chars": chars,
                    "with_image": with_image,
                }),
                opaque: None,
            }),
        },
        finish(StopReason::ToolUse),
    ])
}

async fn switch_fake_model(h: &mut Harness, target: &str) {
    h.send(Op::SetModel {
        provider: "fake".into(),
        model: target.into(),
    })
    .await;
    h.until(|event| matches!(event, EventKind::SessionUpdated { model, .. } if model.id == target))
        .await;
}

fn request_tool_text(req: &ModelRequest, call_id: &str) -> String {
    req.messages
        .iter()
        .flat_map(|m| &m.content)
        .filter_map(|block| match block {
            Content::ToolResult(res) if res.call_id == call_id => Some(
                res.content
                    .iter()
                    .filter_map(|part| match part {
                        Content::Text { text, .. } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n"),
            ),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn request_has_image(req: &ModelRequest) -> bool {
    req.messages.iter().any(|m| {
        m.content.iter().any(|block| match block {
            Content::Image { .. } => true,
            Content::ToolResult(res) => res
                .content
                .iter()
                .any(|part| matches!(part, Content::Image { .. })),
            _ => false,
        })
    })
}

#[tokio::test]
async fn cross_model_switch_trims_outbound_request_without_mutating_disk_or_triggering_compaction()
{
    let mut scripts = Vec::new();
    scripts.push(blob_call_script("c1", "r1", 21_000, true));
    scripts.push(blob_call_script("c2", "r2", 21_000, false));
    for i in 3..=7 {
        scripts.push(blob_call_script(
            &format!("c{i}"),
            &format!("r{i}"),
            2_000,
            false,
        ));
    }
    scripts.push(answer("done on model a"));
    scripts.push(answer("done on model b"));

    let mut options = HarnessOptions::temp(Arc::new(BoundedRetry {
        max_retries: 0,
        initial_delay: Duration::ZERO,
        max_delay: Duration::ZERO,
    }));
    options.compaction = tiechui_module_api::CompactionConfig {
        enabled: true,
        reserve_tokens: 1_000,
        keep_recent_tokens: 1_000,
        ..Default::default()
    };
    let mut h = Harness::spawn_with_provider(
        options,
        |requests| {
            Arc::new(CrossModelProvider {
                scripts: Mutex::new(scripts.into()),
                requests,
                window_for_model: |id| if id == "b" { 25_000 } else { 200_000 },
                preserves_thinking: |_| false,
            })
        },
        |registry, _| {
            registry
                .register_tool(Arc::new(CrossModelBlobTool))
                .unwrap();
        },
    )
    .await;

    h.send(Op::UserInput {
        content: vec![
            InputContent::Text {
                text: "gather history on a".into(),
            },
            InputContent::Image {
                mime_type: "image/png".into(),
                data: "CROSS_MODEL_USER_IMG".into(),
            },
        ],
        delivery: InputDelivery::Steer,
        client_id: None,
    })
    .await;
    for _ in 0..8 {
        let req = h.request().await;
        assert_eq!(req.model, ModelId("a".into()));
    }
    h.end(TurnStatus::Completed).await;

    switch_fake_model(&mut h, "b").await;
    h.input("continue on b", InputDelivery::Steer).await;
    let req_b = h.request().await;
    h.end(TurnStatus::Completed).await;
    assert_eq!(req_b.model, ModelId("b".into()));

    assert!(
        !h.seen
            .iter()
            .any(|event| matches!(event.event, EventKind::CompactionStarted { .. }))
    );
    assert!(!request_has_image(&req_b));
    let r1_text = request_tool_text(&req_b, "c1");
    assert!(r1_text.contains("HEAD_r1_"));
    assert!(r1_text.contains("_TAIL_r1"));
    assert!(r1_text.contains("bytes omitted"));
    assert!(r1_text.contains(cross_model_trim::CROSS_MODEL_IMAGE_OMITTED_TEXT));

    for i in 3..=7 {
        let expected = format!("HEAD_r{i}_{}_TAIL_r{i}", "d".repeat(2_000));
        assert_eq!(request_tool_text(&req_b, &format!("c{i}")), expected);
    }

    let disk_jsonl = std::fs::read_to_string(&h.path).unwrap();
    assert!(disk_jsonl.contains("CROSS_MODEL_USER_IMG"));
    assert!(disk_jsonl.contains("CROSS_MODEL_TOOL_IMG_r1"));
    assert!(disk_jsonl.contains(&format!("HEAD_r1_{}_TAIL_r1", "d".repeat(21_000))));
    assert!(disk_jsonl.contains(&format!("HEAD_r2_{}_TAIL_r2", "d".repeat(21_000))));
    assert!(!disk_jsonl.contains("bytes omitted after model switch"));

    h.valid_transcript().await;
    h.stop().await;
}

#[tokio::test]
async fn cross_model_switch_skips_trim_for_signed_prefix_bound_model() {
    let signed_a_reply = Script::events(vec![
        StreamEvent::ContentComplete {
            index: 0,
            content: Content::Thinking {
                text: "signed thought".into(),
                redacted: false,
                opaque: Some(OpaqueData("sig-from-a".into())),
            },
        },
        StreamEvent::ContentComplete {
            index: 1,
            content: text_content("reply from signed a".into()),
        },
        finish(StopReason::EndTurn),
    ]);
    let mut scripts = vec![blob_call_script("c1", "r1", 21_000, true)];
    for i in 2..=6 {
        scripts.push(blob_call_script(
            &format!("c{i}"),
            &format!("r{i}"),
            100,
            false,
        ));
    }
    scripts.extend([
        answer("from c"),
        signed_a_reply,
        answer("from b"),
        answer("back on a"),
        answer("on signed wire"),
    ]);
    let mut options = HarnessOptions::temp(Arc::new(BoundedRetry {
        max_retries: 0,
        initial_delay: Duration::ZERO,
        max_delay: Duration::ZERO,
    }));
    options.compaction = tiechui_module_api::CompactionConfig {
        enabled: false,
        reserve_tokens: 0,
        ..Default::default()
    };
    let mut h = Harness::spawn_with_provider(
        options,
        |requests| {
            Arc::new(CrossModelProvider {
                scripts: Mutex::new(scripts.into()),
                requests,
                window_for_model: |_| 10_000,
                preserves_thinking: |id| id == "signed_wire",
            })
        },
        |registry, _| {
            registry
                .register_tool(Arc::new(CrossModelBlobTool))
                .unwrap();
        },
    )
    .await;

    switch_fake_model(&mut h, "c").await;
    h.send(Op::UserInput {
        content: vec![
            InputContent::Text {
                text: "start on c".into(),
            },
            InputContent::Image {
                mime_type: "image/png".into(),
                data: "SIGNED_PREFIX_USER_IMG".into(),
            },
        ],
        delivery: InputDelivery::Steer,
        client_id: None,
    })
    .await;
    for _ in 0..7 {
        h.request().await;
    }
    h.end(TurnStatus::Completed).await;

    switch_fake_model(&mut h, "a").await;
    h.input("think on a", InputDelivery::Steer).await;
    h.request().await;
    h.end(TurnStatus::Completed).await;

    switch_fake_model(&mut h, "b").await;
    h.input("step on b", InputDelivery::Steer).await;
    let req_b = h.request().await;
    h.end(TurnStatus::Completed).await;
    assert_eq!(req_b.model, ModelId("b".into()));
    assert!(!request_has_image(&req_b));
    assert!(request_tool_text(&req_b, "c1").contains("bytes omitted"));

    switch_fake_model(&mut h, "a").await;
    h.input("return to a", InputDelivery::Steer).await;
    let req_back_a = h.request().await;
    h.end(TurnStatus::Completed).await;
    assert_eq!(req_back_a.model, ModelId("a".into()));
    assert!(request_has_image(&req_back_a));
    assert_eq!(
        request_tool_text(&req_back_a, "c1"),
        format!("HEAD_r1_{}_TAIL_r1", "d".repeat(21_000))
    );

    switch_fake_model(&mut h, "signed_wire").await;
    h.input("switch to signed wire", InputDelivery::Steer).await;
    let req_signed_wire = h.request().await;
    h.end(TurnStatus::Completed).await;
    assert_eq!(req_signed_wire.model, ModelId("signed_wire".into()));
    assert!(request_has_image(&req_signed_wire));
    assert_eq!(
        request_tool_text(&req_signed_wire, "c1"),
        format!("HEAD_r1_{}_TAIL_r1", "d".repeat(21_000))
    );

    h.valid_transcript().await;
    h.stop().await;
}

struct SequenceTool {
    spec: ToolSpec,
    outputs: Mutex<VecDeque<Result<ToolOutput, ToolError>>>,
}

impl SequenceTool {
    fn new(name: &str, outputs: Vec<Result<ToolOutput, ToolError>>) -> Arc<Self> {
        Arc::new(Self {
            spec: ToolSpec {
                name: name.into(),
                description: format!("Deterministic test tool {name}"),
                input_schema: json!({"type": "object"}),
            },
            outputs: Mutex::new(outputs.into()),
        })
    }
}

#[async_trait]
impl Tool for SequenceTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    fn concurrency(&self, _: &serde_json::Value) -> Concurrency {
        Concurrency::Shared
    }

    async fn run(&self, _: ToolCall, _: ToolContext) -> Result<ToolOutput, ToolError> {
        self.outputs
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected tool call")
    }
}

fn tool_call_content(id: &str, name: &str, arguments: serde_json::Value) -> Content {
    Content::ToolCall(ToolCall {
        id: id.into(),
        name: name.into(),
        arguments,
        opaque: None,
    })
}

fn ephemeral_tail_text(request: &ModelRequest) -> String {
    let start = request
        .messages
        .len()
        .saturating_sub(request.temporary_tail);
    serde_json::to_string(&request.messages[start..]).unwrap()
}

#[tokio::test]
async fn runaway_guard_injects_one_shot_ephemeral_reminder_without_stopping_turn_or_polluting_transcript()
 {
    let tool = SequenceTool::new(
        "flaky",
        (0..4)
            .map(|_| Err(ToolError("connection refused".into())))
            .collect(),
    );
    let mut h = Harness::with_contributions(
        vec![
            reply(vec![tool_call_content(
                "c1",
                "flaky",
                json!({"target": "db"}),
            )]),
            reply(vec![tool_call_content(
                "c2",
                "flaky",
                json!({"target": "db"}),
            )]),
            reply(vec![tool_call_content(
                "c3",
                "flaky",
                json!({"target": "db"}),
            )]),
            reply(vec![tool_call_content(
                "c4",
                "flaky",
                json!({"target": "db"}),
            )]),
            answer("switched strategy"),
        ],
        Arc::new(BoundedRetry {
            max_retries: 0,
            initial_delay: Duration::ZERO,
            max_delay: Duration::ZERO,
        }),
        json!({"type": "object"}),
        move |registry| {
            registry.register_tool(tool).unwrap();
        },
    )
    .await;

    h.input("fix db", InputDelivery::Steer).await;
    let [r1, r2, r3, r4, r5] = h.finish_completed_requests().await;
    assert_event_items(&h.seen);

    assert_eq!(r1.temporary_tail, 0);
    assert_eq!(r2.temporary_tail, 0);
    assert_eq!(r3.temporary_tail, 0);
    assert_eq!(r4.temporary_tail, 1);
    let r4_tail = ephemeral_tail_text(&r4);
    assert!(r4_tail.contains("[runaway guard]"), "{r4_tail}");
    assert!(r4_tail.contains("`flaky`"), "{r4_tail}");

    assert_eq!(r4.messages[..r3.messages.len()], r3.messages[..]);
    assert_eq!(r5.temporary_tail, 0);
    assert!(
        !serde_json::to_string(&r5.messages)
            .unwrap()
            .contains("[runaway guard]")
    );

    let persisted = std::fs::read_to_string(&h.path).unwrap();
    assert!(!persisted.contains("[runaway guard]"));
    h.valid_transcript().await;
    h.stop().await;
}

#[tokio::test]
async fn runaway_guard_penetrates_run_code_swallowed_failures_and_exempts_search_no_match() {
    use tiechui_module_api::Module;

    let mut ptc_h = Harness::with_contributions(
        vec![
            reply(vec![tool_call_content(
                "p1",
                "run_code",
                json!({"code": "try { await tools.read({path:'missing.txt'}); } catch (e) { return 'caught 1'; }"}),
            )]),
            reply(vec![tool_call_content(
                "p2",
                "run_code",
                json!({"code": "try { await tools.read({path:'missing.txt'}); } catch (e) { return 'caught 2'; }"}),
            )]),
            reply(vec![tool_call_content(
                "p3",
                "run_code",
                json!({"code": "try { await tools.read({path:'missing.txt'}); } catch (e) { return 'caught 3'; }"}),
            )]),
            answer("done after hint"),
        ],
        Arc::new(BoundedRetry {
            max_retries: 0,
            initial_delay: Duration::ZERO,
            max_delay: Duration::ZERO,
        }),
        json!({"type": "object"}),
        |registry| {
            tiechui_module_editing::EditingModule
                .register_child(registry, &tiechui_module_api::ModuleConfig::default())
                .unwrap();
            tiechui_module_ptc::PtcModule::default()
                .register(registry, &tiechui_module_api::ModuleConfig::default())
                .unwrap();
        },
    )
    .await;

    ptc_h.input("inspect file", InputDelivery::Steer).await;
    let [r1, r2, r3, r4] = ptc_h.finish_completed_requests().await;
    assert_eq!(
        [r1.temporary_tail, r2.temporary_tail, r3.temporary_tail],
        [0, 0, 0]
    );
    assert_eq!(r4.temporary_tail, 1);
    let r4_tail = ephemeral_tail_text(&r4);
    assert!(r4_tail.contains("[runaway guard]"), "{r4_tail}");
    assert!(r4_tail.contains("`read`"), "{r4_tail}");
    assert!(
        !std::fs::read_to_string(&ptc_h.path)
            .unwrap()
            .contains("[runaway guard]")
    );
    ptc_h.stop().await;

    let root = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let home = root.path().join("home");
    let cwd = root.path().to_path_buf();
    std::fs::write(cwd.join("sample.txt"), "hello world\n").unwrap();
    let mut search_h = Harness::with_workspace(
        root,
        home,
        cwd,
        vec![
            reply(vec![tool_call_content(
                "g1",
                "grep",
                json!({"pattern": "absent_needle_xyz"}),
            )]),
            reply(vec![tool_call_content(
                "g2",
                "grep",
                json!({"pattern": "absent_needle_xyz"}),
            )]),
            reply(vec![tool_call_content(
                "g3",
                "grep",
                json!({"pattern": "absent_needle_xyz"}),
            )]),
            reply(vec![tool_call_content(
                "g4",
                "grep",
                json!({"pattern": "absent_needle_xyz"}),
            )]),
            reply(vec![tool_call_content(
                "b1",
                "bash",
                json!({"command": "grep absent_needle_xyz sample.txt"}),
            )]),
            reply(vec![tool_call_content(
                "b2",
                "bash",
                json!({"command": "grep absent_needle_xyz sample.txt"}),
            )]),
            reply(vec![tool_call_content(
                "b3",
                "bash",
                json!({"command": "grep absent_needle_xyz sample.txt"}),
            )]),
            reply(vec![tool_call_content(
                "b4",
                "bash",
                json!({"command": "grep absent_needle_xyz sample.txt"}),
            )]),
            answer("not found"),
        ],
        |registry| {
            tiechui_module_editing::EditingModule
                .register_child(registry, &tiechui_module_api::ModuleConfig::default())
                .unwrap();
            registry
                .register_tool(Arc::new(tiechui_tools::BashTool::default()))
                .unwrap();
        },
    )
    .await;

    search_h.input("search repo", InputDelivery::Steer).await;
    let reqs: [ModelRequest; 9] = search_h.finish_completed_requests().await;
    for req in reqs {
        assert_eq!(req.temporary_tail, 0);
        assert!(
            !serde_json::to_string(&req.messages)
                .unwrap()
                .contains("[runaway guard]")
        );
    }
    search_h.stop().await;
}

#[tokio::test]
async fn runaway_guard_detects_cross_turn_shell_output_polling_and_preserves_hint_across_retry() {
    let poll_out = |cursor: u64, output: &str| {
        Ok(ToolOutput {
            details: Some(json!({
                "shell": { "task_id": "sh1", "state": "running", "new_output": !output.is_empty() }
            })),
            structured_content: Some(json!({
                "task_id": "sh1",
                "state": "running",
                "cursor": cursor,
                "output": output,
            })),
            ..ToolOutput::text(format!(
                "{}\n\n[sh1 · running · cursor {cursor}]",
                if output.is_empty() {
                    "(no new output)"
                } else {
                    output
                }
            ))
        })
    };
    let tool = SequenceTool::new(
        "shell_output",
        vec![
            poll_out(0, ""),
            poll_out(0, ""),
            poll_out(0, ""),
            poll_out(24, "progress line\n"),
            poll_out(24, ""),
            poll_out(24, ""),
        ],
    );
    let mut h = Harness::with_contributions(
        vec![
            reply(vec![tool_call_content(
                "s1",
                "shell_output",
                json!({"task_id": "sh1", "cursor": 0}),
            )]),
            reply(vec![tool_call_content(
                "s2",
                "shell_output",
                json!({"task_id": "sh1", "cursor": 0}),
            )]),
            reply(vec![tool_call_content(
                "s3",
                "shell_output",
                json!({"task_id": "sh1", "cursor": 0}),
            )]),
            Script::error(ErrorKind::TransientNetwork),
            reply(vec![tool_call_content(
                "s4",
                "shell_output",
                json!({"task_id": "sh1", "cursor": 0}),
            )]),
            reply(vec![tool_call_content(
                "s5",
                "shell_output",
                json!({"task_id": "sh1", "cursor": 24}),
            )]),
            reply(vec![tool_call_content(
                "s6",
                "shell_output",
                json!({"task_id": "sh1", "cursor": 24}),
            )]),
            answer("waiting for notification"),
        ],
        Arc::new(BoundedRetry {
            max_retries: 2,
            initial_delay: Duration::ZERO,
            max_delay: Duration::ZERO,
        }),
        json!({"type": "object"}),
        move |registry| {
            registry.register_tool(tool).unwrap();
        },
    )
    .await;

    h.input("watch build", InputDelivery::Steer).await;
    let [r1, r2, r3, r4_fail, r4_retry, r5, r6, r7] = h.finish_completed_requests().await;
    assert_eq!(
        [r1.temporary_tail, r2.temporary_tail, r3.temporary_tail],
        [0, 0, 0]
    );
    assert_eq!(r4_fail.temporary_tail, 1);
    assert_eq!(r4_retry.temporary_tail, 1);
    let retry_tail = ephemeral_tail_text(&r4_retry);
    assert!(retry_tail.contains("[runaway guard]"), "{retry_tail}");
    assert!(retry_tail.contains("sh1"), "{retry_tail}");
    assert!(
        retry_tail.contains("completion notification"),
        "{retry_tail}"
    );
    assert_eq!(
        [r5.temporary_tail, r6.temporary_tail, r7.temporary_tail],
        [0, 0, 0]
    );
    h.stop().await;
}
