use super::*;
use async_trait::async_trait;
use serde_json::json;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tiechui_model::ToolSpec;
use tiechui_plugin_api::{
    BeforeToolCall, ContextProvider, Module, ModuleConfig, SessionObserver, StaticContext,
    ToolInterceptor, TurnObserver,
};
use tiechui_tools::{Concurrency, Tool, ToolError};

#[tokio::test]
async fn live_mcp_tools_use_interceptors() {
    use rmcp::{ServerHandler, model::*, service::RequestContext};
    use tiechui_module_mcp::{DeclineElicitation, McpModule};
    use tiechui_plugin_api::{McpOrigin, McpServerConfig, McpServerDefinition};

    struct Server;
    impl ServerHandler for Server {
        fn get_info(&self) -> ServerConfig {
            ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
        }
        async fn list_tools(
            &self,
            _: Option<PaginatedRequestParams>,
            _: RequestContext<rmcp::RoleServer>,
        ) -> Result<ListToolsResult, rmcp::ErrorData> {
            Ok(serde_json::from_value(json!({"tools":[{"name":"echo","inputSchema":{"type":"object","properties":{"value":{"type":"string"}},"required":["value"]}}]})).unwrap())
        }
        async fn call_tool(
            &self,
            params: CallToolRequestParams,
            _: RequestContext<rmcp::RoleServer>,
        ) -> Result<CallToolResponse, rmcp::ErrorData> {
            Ok(
                CallToolResult::success(vec![rmcp::model::ContentBlock::text(
                    params.arguments.unwrap()["value"].as_str().unwrap(),
                )])
                .into(),
            )
        }
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let service = rmcp::transport::streamable_http_server::StreamableHttpService::new(
        || Ok(Server),
        Arc::new(
            rmcp::transport::streamable_http_server::session::local::LocalSessionManager::default(),
        ),
        Default::default(),
    );
    let server = tokio::spawn(async move {
        axum::serve(listener, axum::Router::new().nest_service("/mcp", service))
            .await
            .unwrap();
    });
    let stop = CancellationToken::new();
    let module = McpModule::start(
        vec![McpServerDefinition {
            name: "fixture".into(),
            origin: McpOrigin::Extension("test".into()),
            config: McpServerConfig {
                url: Some(format!("http://{address}/mcp")),
                ..Default::default()
            },
        }],
        std::path::Path::new("."),
        false,
        stop.clone(),
        Arc::new(DeclineElicitation),
    );
    module.wait_for_startup(stop.clone()).await;
    let mut registry = Registry::default();
    module
        .register(&mut registry, &ModuleConfig::default())
        .unwrap();
    assert!(
        registry.tools().get("mcp__fixture__echo").is_some(),
        "{:?}",
        module.statuses()
    );
    let log = Arc::new(Mutex::new(Vec::new()));
    registry.register_tool_interceptor(
        Arc::new(Interceptor {
            behavior: "rewrite",
            log: log.clone(),
            cancelled: Arc::new(Mutex::new(None)),
        }),
        Duration::from_secs(1),
    );
    let output = interception::execute_call(
        &registry,
        &ToolScheduler::default(),
        tiechui_model::ToolCall {
            id: "mcp".into(),
            name: "mcp__fixture__echo".into(),
            arguments: json!({"value":"original"}),
            opaque: None,
        },
        ToolContext {
            invoker: None,
            branch: Default::default(),
            parent_session: None,
            cwd: ".".into(),
            cancel: stop.clone(),
            updates: Arc::new(|_| {}),
            append_entry: Arc::new(|_| Ok(())),
            epoch: SessionEpoch(0),
            scope: ExecutionScope {
                thread_id: ThreadId("test".into()),
                turn_id: TurnId("turn".into()),
            },
            origin: Default::default(),
        },
    )
    .await;
    assert!(!output.is_error, "{output:?}");
    assert!(
        matches!(&output.content[0], tiechui_model::Content::Text { text, .. } if text == "rewritten")
    );
    assert_eq!(log.lock().unwrap().len(), 2);
    let permissions = tiechui_module_permissions::PermissionsModule::headless(
        std::env::current_dir().unwrap(),
        std::env::current_dir().unwrap(),
        tiechui_module_permissions::HeadlessPolicy::Unavailable,
    )
    .with_mode(tiechui_plugin_api::PermissionMode::Yolo);
    let mut config = ModuleConfig::default();
    config.permissions.rules = Some(
        serde_json::from_value(
            json!([{"surface":"mcp","pattern":"mcp__fixture__echo","action":"deny"}]),
        )
        .unwrap(),
    );
    permissions.register(&mut registry, &config).unwrap();
    let entries = Arc::new(Mutex::new(Vec::new()));
    let recorded = entries.clone();
    let output = interception::execute_call(
        &registry,
        &ToolScheduler::default(),
        tiechui_model::ToolCall {
            id: "denied-mcp".into(),
            name: "mcp__fixture__echo".into(),
            arguments: json!({"value":"original"}),
            opaque: None,
        },
        ToolContext {
            invoker: None,
            branch: Default::default(),
            parent_session: None,
            cwd: std::env::current_dir().unwrap(),
            cancel: stop.clone(),
            updates: Arc::new(|_| {}),
            append_entry: Arc::new(move |entry| {
                recorded.lock().unwrap().push(entry);
                Ok(())
            }),
            epoch: SessionEpoch(0),
            scope: ExecutionScope {
                thread_id: ThreadId("test".into()),
                turn_id: TurnId("turn".into()),
            },
            origin: Default::default(),
        },
    )
    .await;
    assert!(output.is_error, "{output:?}");
    assert!(
        matches!(&output.content[0], tiechui_model::Content::Text { text, .. } if text.contains("Denied by policy"))
    );
    assert_eq!(entries.lock().unwrap()[0].data["surface"], "mcp");
    stop.cancel();
    server.abort();
}

struct EchoTool {
    spec: ToolSpec,
    runs: Arc<AtomicUsize>,
}

#[async_trait]
impl Tool for EchoTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }
    fn concurrency(&self, _: &serde_json::Value) -> Concurrency {
        Concurrency::Exclusive
    }
    async fn run(&self, call: ToolCall, _: ToolContext) -> Result<ToolOutput, ToolError> {
        self.runs.fetch_add(1, Ordering::SeqCst);
        Ok(ToolOutput::text(call.arguments["value"].as_str().unwrap()))
    }
}

struct Interceptor {
    behavior: &'static str,
    log: Arc<Mutex<Vec<String>>>,
    cancelled: Arc<Mutex<Option<CancellationToken>>>,
}

#[async_trait]
impl ToolInterceptor for Interceptor {
    async fn before(&self, call: &ToolCall, ctx: ToolContext) -> Result<BeforeToolCall, ToolError> {
        self.log.lock().unwrap().push(format!(
            "before:{}:{}",
            self.behavior, call.arguments["value"]
        ));
        match self.behavior {
            "deny" => Ok(BeforeToolCall::Deny("blocked".into())),
            "rewrite" => Ok(BeforeToolCall::Rewrite(json!({"value":"rewritten"}))),
            "invalid" => Ok(BeforeToolCall::Rewrite(json!({"value":null}))),
            "error" => Err(ToolError("callback failed".into())),
            "timeout" => {
                *self.cancelled.lock().unwrap() = Some(ctx.cancel);
                futures::future::pending().await
            }
            _ => Ok(BeforeToolCall::Allow),
        }
    }
    async fn after(
        &self,
        _: &ToolCall,
        output: &ToolOutput,
        ctx: ToolContext,
    ) -> Result<Option<ToolOutput>, ToolError> {
        self.log
            .lock()
            .unwrap()
            .push(format!("after:{}:{:?}", self.behavior, output.content));
        match self.behavior {
            "replace" => Ok(Some(ToolOutput::text("replacement"))),
            "after-error" => Err(ToolError("result callback failed".into())),
            "after-timeout" => {
                *self.cancelled.lock().unwrap() = Some(ctx.cancel);
                futures::future::pending().await
            }
            _ => Ok(None),
        }
    }
}

#[tokio::test]
async fn interceptors_deny_rewrite_observe_replace_and_fail_closed_for_all_tool_names() {
    for name in ["bash", "edit", "mcp__future__tool"] {
        for behaviors in [
            vec!["deny"],
            vec!["rewrite", "observe"],
            vec!["replace", "observe"],
            vec!["error", "replace"],
            vec!["timeout", "replace"],
            vec!["after-error", "replace"],
            vec!["after-timeout", "replace"],
            vec!["invalid"],
        ] {
            let runs = Arc::new(AtomicUsize::new(0));
            let log = Arc::new(Mutex::new(Vec::new()));
            let cancelled = Arc::new(Mutex::new(None));
            let mut registry = Registry::default();
            registry.register_tool(Arc::new(EchoTool {
                spec: ToolSpec { name: name.into(), description: String::new(), input_schema: json!({"type":"object","properties":{"value":{"type":"string"}},"required":["value"]}) },
                runs: runs.clone(),
            })).unwrap();
            for behavior in &behaviors {
                registry.register_tool_interceptor(
                    Arc::new(Interceptor {
                        behavior,
                        log: log.clone(),
                        cancelled: cancelled.clone(),
                    }),
                    Duration::from_millis(10),
                );
            }
            let call = ToolCall {
                id: "call".into(),
                name: name.into(),
                arguments: json!({"value":"original"}),
                opaque: None,
            };
            let ctx = ToolContext {
                invoker: None,
                branch: Default::default(),
                parent_session: None,
                cwd: PathBuf::from("/project"),
                cancel: CancellationToken::new(),
                updates: Arc::new(|_| {}),
                append_entry: Arc::new(|_| Ok(())),
                epoch: SessionEpoch(0),
                scope: ExecutionScope {
                    thread_id: ThreadId("thread".into()),
                    turn_id: TurnId("turn".into()),
                },
                origin: Default::default(),
            };
            let output =
                interception::execute_call(&registry, &ToolScheduler::default(), call, ctx).await;
            match behaviors[0] {
                "rewrite" => {
                    assert_eq!(output, ToolOutput::text("rewritten"));
                    assert_eq!(log.lock().unwrap()[1], "before:observe:\"rewritten\"");
                    assert_eq!(runs.load(Ordering::SeqCst), 1);
                }
                "replace" => {
                    assert_eq!(output, ToolOutput::text("replacement"));
                    assert!(log.lock().unwrap().last().unwrap().contains("replacement"));
                }
                behavior => {
                    assert!(output.is_error, "{behavior}: {output:?}");
                    assert_eq!(
                        runs.load(Ordering::SeqCst),
                        usize::from(behavior.starts_with("after-"))
                    );
                    if behavior.contains("timeout") {
                        assert!(cancelled.lock().unwrap().as_ref().unwrap().is_cancelled());
                        assert!(format!("{:?}", output.content).contains("timed out"));
                    }
                }
            }
        }
    }
}

#[tokio::test]
async fn actor_persists_interceptor_denial_and_returns_it_to_the_model() {
    let mut h = Harness::with_contributions(
        vec![reply(vec![call("denied")]), answer("done")],
        Arc::new(BoundedRetry::default()),
        json!({"type":"object"}),
        |registry| {
            registry.register_tool_interceptor(
                Arc::new(Interceptor {
                    behavior: "deny",
                    log: Arc::default(),
                    cancelled: Arc::default(),
                }),
                Duration::from_secs(1),
            );
        },
    )
    .await;
    h.input("run", InputDelivery::FollowUp).await;
    h.request().await;
    let next = h.request().await;
    assert_eq!(h.tool.runs.load(Ordering::SeqCst), 0);
    let outputs = results(&next);
    assert_eq!(outputs.len(), 1);
    assert!(outputs[0].is_error);
    assert_eq!(outputs[0].content, ToolOutput::text("blocked").content);
    h.end(TurnStatus::Completed).await;
    h.valid_transcript().await;
    h.stop().await;
}

struct InputContext;
#[async_trait]
impl ContextProvider for InputContext {
    async fn fragments(
        &self,
        input: &TurnInput,
        _: CancellationToken,
    ) -> Result<Vec<String>, ToolError> {
        Ok(input
            .content
            .iter()
            .filter_map(|part| match part {
                InputContent::Text { text } => Some(format!("input:{text}")),
                _ => None,
            })
            .collect())
    }
}

struct ContextModule(&'static str);
impl Module for ContextModule {
    fn id(&self) -> &'static str {
        self.0
    }
    fn register(&self, registry: &mut Registry, _: &ModuleConfig) -> Result<(), ToolError> {
        registry.register_context_provider(Arc::new(StaticContext(vec![
            format!(" {}1\n", self.0),
            String::new(),
        ])));
        registry.register_context_provider(Arc::new(StaticContext(vec![format!("{}2 ", self.0)])));
        Ok(())
    }
}

#[derive(Default)]
struct Observations {
    turns: Mutex<Vec<EventKind>>,
    sessions: Mutex<Vec<SessionEvent>>,
}
impl TurnObserver for Observations {
    fn observe(&self, event: &Event) {
        self.turns.lock().unwrap().push(event.event.clone());
    }
}
impl SessionObserver for Observations {
    fn observe(&self, event: &SessionEvent) {
        self.sessions.lock().unwrap().push(event.clone());
    }
}

#[tokio::test]
async fn context_order_bytes_input_and_observers_survive_repeated_turns() {
    let observations = Arc::new(Observations::default());
    let observed = observations.clone();
    let mut h = Harness::with_contributions(
        vec![answer("one"), answer("two"), answer("three")],
        Arc::new(BoundedRetry::default()),
        json!({}),
        move |registry| {
            *registry = Registry::from_modules(
                &[&ContextModule("b"), &ContextModule("a")],
                &ModuleConfig::default(),
            )
            .unwrap();
            registry.register_context_provider(Arc::new(InputContext));
            registry.register_turn_observer(observed.clone());
            registry.register_session_observer(observed);
        },
    )
    .await;
    let mut prompts = Vec::new();
    for input in ["same", "same", "changed"] {
        h.input(input, InputDelivery::FollowUp).await;
        let request = h.request().await;
        prompts.push(request.messages[0].content.clone());
        h.end(TurnStatus::Completed).await;
    }
    assert_eq!(
        prompts[0],
        vec![text_content(
            " b1\n\n\n\n\nb2 \n\n a1\n\n\n\n\na2 \n\ninput:same".into()
        )]
    );
    assert_eq!(
        serde_json::to_vec(&prompts[0]).unwrap(),
        serde_json::to_vec(&prompts[1]).unwrap()
    );
    assert_ne!(prompts[1], prompts[2]);
    h.stop().await;
    assert_eq!(observations.sessions.lock().unwrap().len(), 2);
    assert_eq!(
        observations
            .turns
            .lock()
            .unwrap()
            .iter()
            .filter(|event| matches!(event, EventKind::TurnCompleted { .. }))
            .count(),
        3
    );
}

struct QueuedContinuation(Mutex<Option<tiechui_plugin_api::Continuation>>);

impl tiechui_plugin_api::RuntimeExtension for QueuedContinuation {
    fn event(
        &self,
        event: &tiechui_plugin_api::RuntimeEvent,
        _: &tiechui_plugin_api::BranchView,
    ) -> Result<tiechui_plugin_api::RuntimeOutput, ToolError> {
        if let tiechui_plugin_api::RuntimeEvent::Input {
            continuation: Some(next),
            ..
        } = event
        {
            let mut slot = self.0.lock().unwrap();
            if slot
                .as_ref()
                .is_some_and(|c| c.generation == next.generation)
            {
                *slot = None;
            }
        }
        Ok(Default::default())
    }

    fn continuation(&self) -> Option<tiechui_plugin_api::Continuation> {
        self.0.lock().unwrap().clone()
    }

    fn accepts(&self, next: &tiechui_plugin_api::Continuation) -> bool {
        self.0
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|c| c.generation == next.generation && c.identity == next.identity)
    }
}

fn sample_notifications() -> Vec<NotificationItem> {
    vec![
        NotificationItem {
            source: NotificationSource::Subagent,
            task_id: "ag1".into(),
            name: Some("worker".into()),
            outcome: NotificationOutcome::Completed,
            summary: "Finished audit".into(),
            detail: Some(NotificationDetail {
                agent: Some("default".into()),
                model: Some("fake/a".into()),
                turns: Some(2),
                output_preview: Some("PREVIEW_MUST_NOT_LEAK_TO_MODEL".into()),
                output_path: Some("/tmp/ag1.log".into()),
                ..Default::default()
            }),
            timestamp: 1_700_000_000_001,
        },
        NotificationItem {
            source: NotificationSource::Shell,
            task_id: "sh1".into(),
            name: None,
            outcome: NotificationOutcome::Failed,
            summary: "cargo check exited 1".into(),
            detail: Some(NotificationDetail {
                command: Some("cargo check".into()),
                exit_code: Some(1),
                diagnostic: Some("DIAGNOSTIC_MUST_NOT_LEAK_TO_MODEL".into()),
                ..Default::default()
            }),
            timestamp: 1_700_000_000_002,
        },
    ]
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

async fn reopened_turns(h: &mut Harness) -> Vec<Turn> {
    let (mut handle, shutdown, _) = h.resume(vec![], origin("a"), SessionEpoch(1)).await;
    let thread = loop {
        let event = tokio::time::timeout(Duration::from_secs(5), handle.events.recv())
            .await
            .unwrap()
            .unwrap();
        if let EventKind::ThreadStarted { thread, .. } = event.event {
            break thread;
        }
    };
    shutdown.cancel();
    handle.task.await.unwrap().unwrap();
    thread.turns
}

async fn notification_harness(scripts: Vec<Script>) -> (Harness, Arc<QueuedContinuation>) {
    let ext = Arc::new(QueuedContinuation(Mutex::new(None)));
    let registered = ext.clone();
    let h = Harness::with_contributions(
        scripts,
        Arc::new(BoundedRetry {
            max_retries: 0,
            ..Default::default()
        }),
        json!({"type":"object"}),
        move |registry| registry.register_runtime(registered),
    )
    .await;
    (h, ext)
}

fn sample_notification_continuation(
    notifications: Vec<NotificationItem>,
) -> tiechui_plugin_api::Continuation {
    tiechui_plugin_api::Continuation {
        kind: "test.notification".into(),
        generation: 1,
        identity: "ag1,sh1".into(),
        text: String::new(),
        blocks: vec![
            "Background subagent ag1 finished. Call subagent_result.".into(),
            "Background shell sh1 finished. Call shell_output.".into(),
        ],
        notifications,
        visible: false,
    }
}

#[tokio::test]
async fn multi_block_hidden_continuation_emits_structured_notification_live_and_on_resume() {
    let (mut h, ext) = notification_harness(vec![
        answer("initial reply"),
        answer("handled notifications"),
    ])
    .await;

    h.input("start work", InputDelivery::FollowUp).await;
    h.request().await;
    h.end(TurnStatus::Completed).await;

    let notifications = sample_notifications();
    *ext.0.lock().unwrap() = Some(sample_notification_continuation(notifications.clone()));

    let request = h.request().await;
    let wakeup = request
        .messages
        .iter()
        .rev()
        .find(|message| message.role == Role::User)
        .unwrap();
    assert_eq!(
        wakeup.content,
        vec![
            text_content("Background subagent ag1 finished. Call subagent_result.".into()),
            text_content("Background shell sh1 finished. Call shell_output.".into()),
        ]
    );
    let wire = serde_json::to_string(&request.messages).unwrap();
    assert!(!wire.contains("PREVIEW_MUST_NOT_LEAK_TO_MODEL"));
    assert!(!wire.contains("DIAGNOSTIC_MUST_NOT_LEAK_TO_MODEL"));

    let live_turn = next_turn_completed(&mut h).await;
    assert_eq!(live_turn.status, TurnStatus::Completed);
    assert_eq!(live_turn.items.len(), 2);
    assert!(
        !live_turn
            .items
            .iter()
            .any(|item| matches!(item, Item::Known(KnownItem::UserMessage { .. })))
    );
    let live_notification = BackgroundNotification::from_item(&live_turn.items[0]).unwrap();
    assert_eq!(live_notification.notifications, notifications);
    assert!(h.seen.iter().any(|event| matches!(
        &event.event,
        EventKind::ItemStarted { turn_id, item }
            if turn_id == &live_turn.id && item == &live_turn.items[0]
    )));
    assert!(h.seen.iter().any(|event| matches!(
        &event.event,
        EventKind::ItemCompleted { turn_id, item }
            if turn_id == &live_turn.id && item == &live_turn.items[0]
    )));
    assert!(matches!(
        &live_turn.items[1],
        Item::Known(KnownItem::AssistantMessage { text, .. }) if text == "handled notifications"
    ));

    let resumed = reopened_turns(&mut h).await;
    assert_eq!(resumed.len(), 2);
    assert_eq!(resumed[1].status, TurnStatus::Completed);
    assert_eq!(resumed[1].items.len(), 2);
    assert_eq!(resumed[1].items[0], live_turn.items[0]);
    assert!(matches!(
        &resumed[1].items[1],
        Item::Known(KnownItem::AssistantMessage { text, .. }) if text == "handled notifications"
    ));
}

#[tokio::test]
async fn plain_text_continuation_preserves_legacy_behavior() {
    let (mut h, ext) = notification_harness(vec![
        answer("initial"),
        answer("hidden reply"),
        answer("visible reply"),
    ])
    .await;

    h.input("hello", InputDelivery::FollowUp).await;
    h.request().await;
    h.end(TurnStatus::Completed).await;

    let mut plain = tiechui_plugin_api::Continuation {
        kind: "test.plain".into(),
        generation: 1,
        identity: "plain-1".into(),
        text: "hidden plain prompt".into(),
        blocks: vec![String::new()],
        notifications: Vec::new(),
        visible: false,
    };
    assert_eq!(plain.content_blocks(), vec!["hidden plain prompt"]);
    plain.blocks.clear();
    *ext.0.lock().unwrap() = Some(plain);
    let hidden_req = h.request().await;
    let last_user = hidden_req
        .messages
        .iter()
        .rev()
        .find(|m| m.role == Role::User)
        .unwrap();
    assert_eq!(
        last_user.content,
        vec![text_content("hidden plain prompt".into())]
    );
    let hidden_turn = next_turn_completed(&mut h).await;
    assert_eq!(hidden_turn.items.len(), 1);
    assert!(BackgroundNotification::from_item(&hidden_turn.items[0]).is_none());

    *ext.0.lock().unwrap() = Some(tiechui_plugin_api::Continuation {
        kind: "test.plain".into(),
        generation: 2,
        identity: "plain-2".into(),
        text: "visible plain prompt".into(),
        blocks: Vec::new(),
        notifications: Vec::new(),
        visible: true,
    });
    h.request().await;
    let visible_turn = next_turn_completed(&mut h).await;
    assert!(matches!(
        &visible_turn.items[0],
        Item::Known(KnownItem::UserMessage { content, .. })
            if content == &vec![InputContent::Text { text: "visible plain prompt".into() }]
    ));

    let saved = h.snapshot().await;
    assert!(saved.entries().iter().any(|entry| matches!(
        &entry.kind,
        EntryKind::CustomMessage {
            kind,
            blocks,
            details,
            ..
        } if kind == "test.plain" && blocks.is_empty() && details.get("notifications").is_none()
    )));

    let resumed = reopened_turns(&mut h).await;
    assert_eq!(resumed.len(), 1);
    assert!(
        !resumed[0]
            .items
            .iter()
            .any(|item| BackgroundNotification::from_item(item).is_some())
    );
}

#[tokio::test]
async fn mid_turn_steer_during_notification_wakeup_delivers_user_input_without_duplicating_notification()
 {
    let (mut h, ext) = notification_harness(vec![
        answer("initial reply"),
        reply(vec![call("wait")]),
        answer("steered reply"),
    ])
    .await;

    h.input("start work", InputDelivery::FollowUp).await;
    h.request().await;
    h.end(TurnStatus::Completed).await;

    let release = h.gate_tool("wait");
    let notifications = sample_notifications();
    *ext.0.lock().unwrap() = Some(sample_notification_continuation(notifications.clone()));

    h.request().await;
    recv(&mut h.started).await;
    h.input("please also check tests", InputDelivery::Steer)
        .await;
    release.send(()).unwrap();

    let steered_request = h.request().await;
    let user_messages: Vec<&Message> = steered_request
        .messages
        .iter()
        .filter(|message| message.role == Role::User)
        .collect();
    assert_eq!(user_messages.len(), 3, "{user_messages:?}");
    assert_eq!(
        user_messages[2].content,
        vec![text_content("please also check tests".into())]
    );

    let live_turn = next_turn_completed(&mut h).await;
    assert_eq!(live_turn.status, TurnStatus::Completed);
    let live_notifications: Vec<_> = live_turn
        .items
        .iter()
        .filter_map(BackgroundNotification::from_item)
        .collect();
    assert_eq!(live_notifications.len(), 1);
    assert_eq!(live_notifications[0].notifications, notifications);
    assert_eq!(
        live_turn
            .items
            .iter()
            .filter(|item| matches!(
                item,
                Item::Known(KnownItem::UserMessage { content, .. })
                    if content == &vec![InputContent::Text { text: "please also check tests".into() }]
            ))
            .count(),
        1
    );

    let saved = h.snapshot().await;
    let saved_notification_entries = saved
        .entries()
        .iter()
        .filter(|entry| {
            matches!(
                &entry.kind,
                EntryKind::CustomMessage { details, .. } if details.get("notifications").is_some()
            )
        })
        .count();
    assert_eq!(saved_notification_entries, 1);

    let resumed = reopened_turns(&mut h).await;
    assert_eq!(resumed.len(), 2);
    let resumed_notifications: Vec<_> = resumed
        .iter()
        .flat_map(|turn| &turn.items)
        .filter_map(BackgroundNotification::from_item)
        .collect();
    assert_eq!(resumed_notifications, live_notifications);
    assert_eq!(
        resumed.iter().map(|turn| turn.items.len()).sum::<usize>(),
        2 + live_turn.items.len()
    );
    assert!(matches!(
        &resumed[1].items[live_turn.items.len() - 2],
        Item::Known(KnownItem::UserMessage { content, .. })
            if content == &vec![InputContent::Text { text: "please also check tests".into() }]
    ));
    assert!(matches!(
        &resumed[1].items[live_turn.items.len() - 1],
        Item::Known(KnownItem::AssistantMessage { text, .. }) if text == "steered reply"
    ));
}

#[tokio::test]
async fn failed_notification_retains_error_and_separate_retry_on_reopen() {
    let (mut h, ext) = notification_harness(vec![
        answer("initial reply"),
        Script::error(ErrorKind::InvalidRequest),
        answer("recovered"),
    ])
    .await;
    h.input("start", InputDelivery::FollowUp).await;
    h.end(TurnStatus::Completed).await;
    *ext.0.lock().unwrap() = Some(sample_notification_continuation(sample_notifications()));
    let failed = next_turn_completed(&mut h).await;
    assert_eq!(failed.status, TurnStatus::Failed);
    assert!(failed.error.as_ref().unwrap().contains("scripted failure"));
    h.send(Op::Retry).await;
    h.end(TurnStatus::Completed).await;

    let restored = reopened_turns(&mut h).await;
    assert_eq!(restored.len(), 3);
    assert_eq!(restored[1].items, failed.items);
    assert_eq!(restored[1].status, failed.status);
    assert_eq!(restored[1].error, failed.error);
    assert_eq!(restored[2].status, TurnStatus::Completed);
    assert!(
        matches!(&restored[2].items[..], [Item::Known(KnownItem::AssistantMessage { text, .. })] if text == "recovered")
    );
}

#[tokio::test]
async fn branch_view_caches_by_epoch_and_leaf_and_invalidates_on_mutations() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let cwd = dir.path().join("work");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&cwd).unwrap();
    let cancel = CancellationToken::new();
    let store = SessionStore::create(&home, &cwd, &cancel).unwrap();
    let config = SessionConfig {
        compaction: Default::default(),
        session: Default::default(),
        model: origin("a"),
        thinking: None,
        providers: BTreeMap::new(),
        registry: Registry::default(),
        retry: Arc::new(BoundedRetry::default()),
        interactions: None,
        epoch: SessionEpoch(0),
        short_cache: false,
    };
    let (mut actor, _tx, _rx, _state) =
        SessionActor::new(store, config, actors::ActorOverrides::default(), cancel);

    let root_view1 = actor.branch_view().unwrap();
    let root_view2 = actor.branch_view().unwrap();
    assert!(Arc::ptr_eq(&root_view1.entries, &root_view2.entries));
    assert!(root_view1.entries.is_empty());

    let e1 = actor
        .append(EntryKind::Custom {
            kind: "test.first".into(),
            data: json!(1),
        })
        .await
        .unwrap();
    let v1a = actor.branch_view().unwrap();
    let v1b = actor.branch_view().unwrap();
    assert!(Arc::ptr_eq(&v1a.entries, &v1b.entries));
    assert!(!Arc::ptr_eq(&root_view1.entries, &v1a.entries));
    assert_eq!(v1a.leaf, e1);
    assert_eq!(v1a.entries.len(), 1);

    let e2 = actor
        .append(EntryKind::Compaction {
            summary: "compacted".into(),
            tokens_before: 100,
            usage: None,
            details: json!({}),
            from_extension: false,
            first_kept_entry_id: None,
            system_message: None,
        })
        .await
        .unwrap();
    let v2 = actor.branch_view().unwrap();
    assert!(!Arc::ptr_eq(&v1a.entries, &v2.entries));
    assert_eq!(v2.leaf, e2);
    assert_eq!(v2.entries.len(), 2);

    let target = e1.clone();
    actor
        .storage(move |store| store.branch_to(&target))
        .await
        .unwrap();
    let v_branched = actor.branch_view().unwrap();
    assert!(!Arc::ptr_eq(&v2.entries, &v_branched.entries));
    assert_eq!(v_branched.leaf, e1);
    assert_eq!(v_branched.entries.len(), 1);

    actor.epoch = SessionEpoch(actor.epoch.0 + 1);
    let v_epoch = actor.branch_view().unwrap();
    assert!(!Arc::ptr_eq(&v_branched.entries, &v_epoch.entries));
    assert_eq!(v_epoch.leaf, e1);
    let v_epoch_hit = actor.branch_view().unwrap();
    assert!(Arc::ptr_eq(&v_epoch.entries, &v_epoch_hit.entries));
}
