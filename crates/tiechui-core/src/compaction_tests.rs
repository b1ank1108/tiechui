use super::*;
use tiechui_plugin_api::{
    CompactionConfig, CompactionContext, CompactionOutcome, CompactionResult, Compactor,
    RestoreContext, RestoredContext,
};
use tiechui_plugin_api::{Module, ModuleConfig};

async fn harness(
    scripts: Vec<Script>,
    enabled: bool,
    configure: impl FnOnce(&mut Registry),
) -> Harness {
    Harness::with_compaction(
        scripts,
        Arc::new(BoundedRetry {
            max_retries: 2,
            initial_delay: Duration::ZERO,
            max_delay: Duration::ZERO,
        }),
        json!({"type":"object"}),
        configure,
        CompactionConfig {
            enabled,
            reserve_tokens: 1000,
            keep_recent_tokens: 10,
            ..Default::default()
        },
    )
    .await
}

async fn conversation(h: &mut Harness) {
    for text in ["old history ".repeat(40), "recent input ".repeat(10)] {
        h.input(&text, InputDelivery::FollowUp).await;
        h.request().await;
        h.end(TurnStatus::Completed).await;
    }
}

async fn split_turn(turn_summary: &str) -> Harness {
    let mut h = Harness::with_compaction(
        vec![
            answer("first"),
            answer("second"),
            answer("HISTORY_SUMMARY"),
            answer(turn_summary),
        ],
        Arc::new(BoundedRetry::default()),
        json!({"type":"object"}),
        |_| {},
        CompactionConfig {
            enabled: false,
            keep_recent_tokens: 0,
            ..Default::default()
        },
    )
    .await;
    conversation(&mut h).await;
    h
}

fn text(request: &ModelRequest) -> String {
    request
        .messages
        .iter()
        .flat_map(|message| &message.content)
        .filter_map(|part| match part {
            Content::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[tokio::test]
async fn manual_compaction_updates_summary_resumes_and_invalidates_usage_and_recovery() {
    let mut h = harness(
        vec![
            answer("first"),
            answer("second"),
            answer("SUMMARY_ONE"),
            answer("third"),
            answer("SUMMARY_TWO"),
            answer("after resume"),
        ],
        false,
        |_| {},
    )
    .await;
    conversation(&mut h).await;
    h.send(Op::Compact {
        instructions: Some("preserve decisions exactly".into()),
    })
    .await;
    let request = h.request().await;
    assert!(request.tools.is_empty());
    assert!(request.disable_cache);
    assert_eq!(request.model, ModelId("a".into()));
    assert!(text(&request).contains("Additional focus: preserve decisions exactly"));
    assert!(text(&request).contains("old history"));
    assert!(!text(&request).contains("recent input"));
    h.end(TurnStatus::Completed).await;
    let store = h.snapshot().await;
    let compacted = store.build_context();
    assert!(format!("{compacted:?}").contains("SUMMARY_ONE"));
    assert!(!format!("{compacted:?}").contains("old history"));
    let anchor_ctx = estimate::AnchorContext {
        store: &store,
        excluded: &HashSet::new(),
        model: &origin("a"),
        prefix: inspection::prefix(&compacted, &[]),
        projected: false,
        durable_messages: &compacted,
        ephemeral_tail: &[],
        usage_prefixes: &VecDeque::new(),
        projections: &[],
    };
    assert_eq!(
        estimate::input(&anchor_ctx, &compacted, &[]).unwrap(),
        tiechui_providers::estimate::messages(&compacted)
    );
    assert!(
        h.seen
            .iter()
            .any(|event| matches!(event.event, EventKind::SessionUpdated { context: None, .. }))
    );
    h.input(&"third input ".repeat(10), InputDelivery::FollowUp)
        .await;
    let next = h.request().await;
    assert!(text(&next).contains("SUMMARY_ONE"));
    assert!(!text(&next).contains("old history"));
    h.end(TurnStatus::Completed).await;
    h.send(Op::Compact { instructions: None }).await;
    let update = h.request().await;
    assert!(text(&update).contains("<previous-summary>\nSUMMARY_ONE\n</previous-summary>"));
    assert!(text(&update).contains("PRESERVE all existing information"));
    h.end(TurnStatus::Completed).await;
    h.send(Op::Reload).await;
    let event = h
        .until(|event| matches!(event, EventKind::ThreadStarted { .. }))
        .await;
    h.epoch = event.epoch;
    let EventKind::ThreadStarted { thread, .. } = event.event else {
        unreachable!()
    };
    assert!(thread.turns.iter().flat_map(|turn| &turn.items).any(|item| matches!(item, Item::Known(KnownItem::Compaction { summary, .. }) if summary == "SUMMARY_TWO")));
    h.input("after resume", InputDelivery::FollowUp).await;
    let request = h.request().await;
    assert!(text(&request).contains("SUMMARY_TWO"));
    assert!(!text(&request).contains("SUMMARY_ONE"));
    h.end(TurnStatus::Completed).await;
    h.stop().await;
}

#[tokio::test]
async fn overflow_compacts_and_retries_only_once_and_preserves_pending_input() {
    let mut h = harness(
        vec![
            answer("first"),
            answer("second"),
            Script::error(ErrorKind::ContextOverflow),
            answer("OVERFLOW_SUMMARY"),
            Script::error(ErrorKind::ContextOverflow),
        ],
        true,
        |_| {},
    )
    .await;
    conversation(&mut h).await;
    h.input(&"pending request ".repeat(10), InputDelivery::FollowUp)
        .await;
    h.request().await;
    let summary = h.request().await;
    assert!(summary.tools.is_empty());
    let retry = h.request().await;
    assert!(text(&retry).contains("OVERFLOW_SUMMARY"));
    assert!(text(&retry).contains("pending request"));
    assert!(!text(&retry).contains("old history"));
    h.end(TurnStatus::Failed).await;
    assert_eq!(
        h.snapshot()
            .await
            .entries()
            .iter()
            .filter(|entry| matches!(entry.kind, EntryKind::Compaction { .. }))
            .count(),
        1
    );
    assert!(h.requests.try_recv().is_err());
    h.stop().await;
}

#[tokio::test]
async fn automatic_threshold_uses_usage_and_drains_queued_input_after_summary() {
    let (release, gate) = oneshot::channel();
    let high = Script::events(vec![
        StreamEvent::ContentComplete {
            index: 0,
            content: text_content("second".into()),
        },
        StreamEvent::Finish {
            reason: StopReason::EndTurn,
            usage: Usage {
                input: 9500,
                ..Default::default()
            },
        },
    ]);
    let summary = Script {
        error: None,
        steps: VecDeque::from([
            Step::Wait(gate),
            Step::Event(StreamEvent::ContentComplete {
                index: 0,
                content: text_content("AUTO_SUMMARY".into()),
            }),
            Step::Event(finish(StopReason::EndTurn)),
        ]),
    };
    let mut h = harness(
        vec![answer("first"), high, summary, answer("queued answer")],
        true,
        |_| {},
    )
    .await;
    h.input(&"old history ".repeat(40), InputDelivery::FollowUp)
        .await;
    h.request().await;
    h.end(TurnStatus::Completed).await;
    h.input(&"recent input ".repeat(10), InputDelivery::FollowUp)
        .await;
    h.request().await;
    h.request().await;
    h.until(|event| {
        matches!(
            event,
            EventKind::CompactionStarted {
                reason: CompactionReason::Threshold
            }
        )
    })
    .await;
    h.input("queued while compacting", InputDelivery::FollowUp)
        .await;
    release.send(()).unwrap();
    h.end(TurnStatus::Completed).await;
    let queued = h.request().await;
    assert!(text(&queued).contains("AUTO_SUMMARY"));
    assert!(text(&queued).contains("queued while compacting"));
    assert!(!text(&queued).contains("old history"));
    h.end(TurnStatus::Completed).await;
    h.stop().await;
}

/// Entries appended after the first `from`, which must all record failed summary usage.
async fn failed_usage(h: &Harness, from: usize) -> Vec<Usage> {
    h.snapshot().await.entries()[from..]
        .iter()
        .map(|entry| match &entry.kind {
            EntryKind::Custom { kind, data } if kind == compaction::FAILED_SUMMARY_USAGE => {
                serde_json::from_value(data.clone()).unwrap()
            }
            other => panic!("unexpected entry {other:?}"),
        })
        .collect()
}

fn failing_summary(failure: &str, gate: oneshot::Receiver<()>) -> Script {
    match failure {
        "cancel" => Script {
            error: None,
            steps: VecDeque::from([Step::Wait(gate)]),
        },
        "length" => Script::events(vec![
            StreamEvent::TextDelta {
                index: 0,
                delta: "partial".into(),
            },
            finish(StopReason::Length),
        ]),
        "tool" => reply(vec![call("unexpected")]),
        "empty" => answer(""),
        "blank" => answer(" \n\t "),
        "thinking" => reply(vec![Content::Thinking {
            text: "only thoughts".into(),
            redacted: false,
            opaque: None,
        }]),
        _ => Script::error(ErrorKind::Auth),
    }
}

#[tokio::test]
async fn cancelled_incomplete_tool_or_empty_summaries_leave_context_unchanged() {
    for failure in [
        "cancel", "length", "tool", "error", "empty", "blank", "thinking",
    ] {
        let (_release, gate) = oneshot::channel();
        let mut h = harness(
            vec![
                answer("first"),
                answer("second"),
                failing_summary(failure, gate),
            ],
            false,
            |_| {},
        )
        .await;
        conversation(&mut h).await;
        let before = std::fs::read(&h.path).unwrap();
        let entries = h.snapshot().await.entries().len();
        h.send(Op::Compact { instructions: None }).await;
        let turn = h.started_turn().await;
        h.request().await;
        if failure == "cancel" {
            h.send(Op::Interrupt { turn_id: turn }).await;
        }
        h.end(if failure == "cancel" {
            TurnStatus::Interrupted
        } else {
            TurnStatus::Failed
        })
        .await;
        assert!(std::fs::read(&h.path).unwrap().starts_with(&before));
        let metered = !matches!(failure, "cancel" | "error");
        assert_eq!(
            failed_usage(&h, entries).await.len(),
            usize::from(metered),
            "{failure}"
        );
        assert_eq!(h.tool.runs.load(Ordering::SeqCst), 0);
        assert!(h.seen.iter().any(|event| matches!(
            &event.event,
            EventKind::CompactionEnded { aborted: true, .. }
                | EventKind::CompactionEnded { error: Some(_), .. }
        )));
        h.stop().await;
    }
}

/// Cancels when `None`, otherwise supplies the summary.
struct Contributor(Option<&'static str>);
#[async_trait]
impl Compactor for Contributor {
    async fn before_compact(
        &self,
        ctx: &CompactionContext,
        _: CancellationToken,
    ) -> Result<CompactionOutcome, ToolError> {
        assert_eq!(ctx.reason, CompactionReason::Manual);
        Ok(match self.0 {
            None => CompactionOutcome::Cancel,
            Some(summary) => CompactionOutcome::Summary(CompactionResult {
                summary: summary.into(),
                first_kept_entry_id: ctx.preparation.first_kept_entry_id.clone(),
                tokens_before: ctx.preparation.tokens_before,
                usage: None,
                details: json!({"module": true}),
            }),
        })
    }
}

#[tokio::test]
async fn contributors_cancel_supply_or_fail_empty_without_model_calls() {
    for supplied in [None, Some("  "), Some("MODULE_SUMMARY")] {
        let mut h = harness(vec![answer("first"), answer("second")], false, |registry| {
            registry.register_compactor(Arc::new(Contributor(supplied)))
        })
        .await;
        conversation(&mut h).await;
        let before = std::fs::read(&h.path).unwrap();
        h.send(Op::Compact { instructions: None }).await;
        let fails = supplied.is_none_or(|summary| summary.trim().is_empty());
        h.end(if fails {
            TurnStatus::Failed
        } else {
            TurnStatus::Completed
        })
        .await;
        if fails {
            assert_eq!(std::fs::read(&h.path).unwrap(), before);
        } else {
            assert!(h.snapshot().await.entries().iter().any(|entry| matches!(&entry.kind, EntryKind::Compaction { summary, from_extension: true, .. } if summary == "MODULE_SUMMARY")));
        }
        assert!(h.requests.try_recv().is_err());
        h.stop().await;
    }
}

#[tokio::test]
async fn summary_retries_transient_failure_without_persisting_partial_attempt() {
    let mut h = harness(
        vec![
            answer("first"),
            answer("second"),
            Script::error(ErrorKind::TransientNetwork),
            answer("RETRIED_SUMMARY"),
        ],
        false,
        |_| {},
    )
    .await;
    conversation(&mut h).await;
    let before = h.snapshot().await.entries().len();
    h.send(Op::Compact { instructions: None }).await;
    let initial = h.request().await;
    assert_eq!(h.request().await, initial);
    h.end(TurnStatus::Completed).await;
    assert_eq!(h.snapshot().await.entries().len(), before + 1);
    h.stop().await;
}

#[tokio::test]
async fn split_turn_generates_separate_checkpoints_with_the_same_custom_focus() {
    let mut h = split_turn("TURN_SUMMARY").await;
    h.send(Op::Compact {
        instructions: Some("keep decisions".into()),
    })
    .await;
    let history = h.request().await;
    let prefix = h.request().await;
    assert!(text(&history).contains("old history"));
    assert!(!text(&history).contains("recent input"));
    assert!(text(&prefix).contains("# Instructions\nThe messages above are earlier context"));
    assert!(text(&prefix).contains("recent input"));
    for request in [history, prefix] {
        assert!(text(&request).contains("Additional focus: keep decisions"));
    }
    h.end(TurnStatus::Completed).await;
    let store = h.snapshot().await;
    assert!(store.entries().iter().any(|entry| matches!(&entry.kind, EntryKind::Compaction { summary, .. } if summary == "HISTORY_SUMMARY\n\n---\n\n**Turn Context (split turn):**\n\nTURN_SUMMARY")));
    h.stop().await;
}

#[tokio::test]
async fn empty_split_turn_summary_fails_without_a_checkpoint() {
    let mut h = split_turn("").await;
    h.send(Op::Compact { instructions: None }).await;
    h.request().await;
    h.request().await;
    h.end(TurnStatus::Failed).await;
    let store = h.snapshot().await;
    assert!(
        !store
            .entries()
            .iter()
            .any(|entry| matches!(entry.kind, EntryKind::Compaction { .. }))
    );
    h.stop().await;
}

#[tokio::test]
async fn failed_summary_usage_counts_toward_the_total_and_survives_resume() {
    let mut h = harness(
        vec![
            answer("first"),
            answer("second"),
            Script::events(vec![finish(StopReason::Length)]),
        ],
        false,
        |_| {},
    )
    .await;
    conversation(&mut h).await;
    h.send(Op::Compact { instructions: None }).await;
    h.request().await;
    h.end(TurnStatus::Failed).await;
    let total = |events: &[Event]| {
        events.iter().rev().find_map(|event| match &event.event {
            EventKind::SessionUpdated { total, .. } => Some((total.input, total.output)),
            _ => None,
        })
    };
    assert_eq!(total(&h.seen), Some((9, 6)));
    let (mut resumed, shutdown, _requests) =
        h.resume(Vec::new(), origin("a"), SessionEpoch(1)).await;
    let mut events = vec![];
    while total(&events).is_none() {
        events.push(
            tokio::time::timeout(Duration::from_secs(5), resumed.events.recv())
                .await
                .unwrap()
                .unwrap(),
        );
    }
    assert_eq!(total(&events), Some((9, 6)));
    shutdown.cancel();
}

#[tokio::test]
async fn goal_continuation_waits_for_compaction() {
    let (release, gate) = oneshot::channel();
    let summary = Script {
        error: None,
        steps: VecDeque::from([
            Step::Wait(gate),
            Step::Event(StreamEvent::ContentComplete {
                index: 0,
                content: text_content("GOAL_CHECKPOINT".into()),
            }),
            Step::Event(finish(StopReason::EndTurn)),
        ]),
    };
    let mut h = harness(
        vec![
            answer("first"),
            answer("second"),
            summary,
            answer("goal continued"),
        ],
        false,
        |registry| {
            tiechui_module_goal::GoalModule
                .register(registry, &ModuleConfig::default())
                .unwrap()
        },
    )
    .await;
    conversation(&mut h).await;
    h.send(Op::InputState { blocked: true }).await;
    h.send(Op::RunCommand {
        name: "goal".into(),
        arguments: "finish the implementation".into(),
    })
    .await;
    h.until(|event| matches!(event, EventKind::CommandOutput { name, .. } if name == "goal"))
        .await;
    h.send(Op::Compact { instructions: None }).await;
    h.request().await;
    h.send(Op::InputState { blocked: false }).await;
    assert!(
        tokio::time::timeout(Duration::from_millis(100), h.requests.recv())
            .await
            .is_err()
    );
    release.send(()).unwrap();
    h.end(TurnStatus::Completed).await;
    let next = h.request().await;
    assert!(text(&next).contains("GOAL_CHECKPOINT"));
    assert!(text(&next).contains("<active_goal"));
    h.end(TurnStatus::Completed).await;
    h.stop().await;
}

#[tokio::test]
async fn precompact_hook_is_dispatched_by_the_contribution() {
    let root = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let home = root.path().join("home");
    std::fs::create_dir(&home).unwrap();
    let capture = root.path().join("precompact.json");
    let command = format!("cat > '{}'", capture.display());
    std::fs::write(
        home.join("hooks.json"),
        json!({"hooks":{"PreCompact":[{"hooks":[{"type":"command","command":command}]}]}})
            .to_string(),
    )
    .unwrap();
    let hooks = tiechui_module_hooks::HooksModule::load(
        root.path(),
        &home,
        false,
        Default::default(),
        &CancellationToken::new(),
    )
    .unwrap();
    let mut h = harness(
        vec![answer("first"), answer("second"), answer("HOOK_CHECKPOINT")],
        false,
        |registry| hooks.register(registry, &ModuleConfig::default()).unwrap(),
    )
    .await;
    conversation(&mut h).await;
    h.send(Op::Compact { instructions: None }).await;
    h.request().await;
    h.end(TurnStatus::Completed).await;
    let input: serde_json::Value =
        serde_json::from_slice(&std::fs::read(capture).unwrap()).unwrap();
    assert_eq!(input["hook_event_name"], "PreCompact");
    assert_eq!(input["trigger"], "manual");
    assert_eq!(input["session_id"], h.thread.0);
    assert!(input.get("permission_mode").is_none());
    h.stop().await;
}

#[tokio::test]
async fn cache_inspection_invalidates_old_usage_and_navigation_restores_across_compaction() {
    let mut h = harness(
        vec![
            answer("first"),
            answer("second"),
            answer("CHECKPOINT"),
            answer("after"),
        ],
        false,
        |registry| {
            tiechui_module_context::ContextModule
                .register(registry, &ModuleConfig::default())
                .unwrap()
        },
    )
    .await;
    conversation(&mut h).await;
    let before = h.snapshot().await;
    let leaf = before.current_leaf().unwrap().to_owned();
    h.send(Op::Compact { instructions: None }).await;
    h.request().await;
    h.end(TurnStatus::Completed).await;
    h.send(Op::RunCommand {
        name: "context".into(),
        arguments: "cache".into(),
    })
    .await;
    let event = h
        .until(|event| matches!(event, EventKind::CommandPanel { .. }))
        .await;
    let EventKind::CommandPanel { panel, .. } = event.event else {
        unreachable!()
    };
    assert!(panel.provider_usage.is_none());
    h.send(Op::Branch { entry_id: leaf }).await;
    let event = h
        .until(|event| matches!(event, EventKind::ThreadStarted { .. }))
        .await;
    h.epoch = event.epoch;
    assert_eq!(h.snapshot().await.build_context(), before.build_context());
    h.input("after navigation", InputDelivery::FollowUp).await;
    let next = h.request().await;
    assert!(text(&next).contains("old history"));
    assert!(!text(&next).contains("CHECKPOINT"));
    h.end(TurnStatus::Completed).await;
    h.stop().await;
}

#[tokio::test]
async fn range_module_keeps_native_capacity_fallback_available() {
    let module = tiechui_module_compaction::CompactionModule;
    let mut h = harness(
        vec![
            answer("first"),
            answer("second"),
            answer("NATIVE_FALLBACK"),
            answer("after"),
        ],
        false,
        |registry| {
            module.register(registry, &ModuleConfig::default()).unwrap();
            tiechui_module_editing::EditingModule
                .register(registry, &ModuleConfig::default())
                .unwrap();
        },
    )
    .await;
    conversation(&mut h).await;
    h.send(Op::Compact { instructions: None }).await;
    let request = h.request().await;
    assert!(request.tools.is_empty());
    assert!(request.disable_cache);
    h.end(TurnStatus::Completed).await;
    h.input("continue", InputDelivery::FollowUp).await;
    let request = h.request().await;
    assert!(text(&request).contains("NATIVE_FALLBACK"));
    assert!(
        request
            .tools
            .iter()
            .any(|tool| tool.name == "compact_history")
    );
    h.end(TurnStatus::Completed).await;
    h.stop().await;
}

struct Projector(Mutex<Vec<bool>>);

#[async_trait::async_trait]
impl tiechui_plugin_api::RequestProjection for Projector {
    fn fold(&self, _: &str, _: &serde_json::Value) -> Option<tiechui_plugin_api::ContextFold> {
        None
    }

    async fn project(
        &self,
        context: tiechui_plugin_api::ProjectionContext,
        _: CancellationToken,
    ) -> Result<Option<tiechui_plugin_api::ProjectedRequest>, tiechui_plugin_api::ToolError> {
        self.0.lock().unwrap().push(context.cache_cold);
        let mut messages: Vec<_> = context
            .messages
            .into_iter()
            .enumerate()
            .map(|(index, message)| tiechui_plugin_api::ProjectedMessage {
                source: Some(index),
                message,
            })
            .collect();
        messages.push(tiechui_plugin_api::ProjectedMessage {
            source: None,
            message: Message {
                role: Role::User,
                content: vec![Content::Text {
                    text: "PROJECTED".into(),
                    opaque: None,
                }],
                opaque: None,
            },
        });
        Ok(Some(tiechui_plugin_api::ProjectedRequest {
            messages,
            tail: vec![Message {
                role: Role::User,
                content: vec![text_content("TAIL".into())],
                opaque: None,
            }],
            entries: vec![("test.projection".into(), json!({"point": true}))],
        }))
    }
}

#[tokio::test]
async fn projection_entries_are_persisted_before_the_view_is_sent() {
    let projector = Arc::new(Projector(Mutex::new(vec![])));
    let registered = projector.clone();
    let mut h = harness(vec![answer("one"), answer("two")], false, move |registry| {
        registry.register_projection(registered)
    })
    .await;
    for input in ["first", "second"] {
        h.input(input, InputDelivery::FollowUp).await;
        let request = h.request().await;
        assert!(text(&request).ends_with("PROJECTED\nTAIL"));
        assert_eq!(request.temporary_tail, 1);
        h.end(TurnStatus::Completed).await;
        let store = h.snapshot().await;
        let kinds: Vec<_> = store
            .entries()
            .iter()
            .rev()
            .filter_map(|entry| match &entry.kind {
                EntryKind::Message { message, .. } => Some(format!("{:?}", message.role)),
                EntryKind::Custom { kind, .. } => Some(kind.clone()),
                _ => None,
            })
            .take(4)
            .collect();
        assert_eq!(
            kinds,
            ["runtime.turn_end", "Assistant", "test.projection", "User"]
        );
    }
    // The fake provider reports cache usage but declares no retention, so the cache is never cold.
    assert_eq!(*projector.0.lock().unwrap(), [false, false]);
    h.stop().await;
}

struct CacheColdProbe(Mutex<Vec<bool>>);

#[async_trait::async_trait]
impl tiechui_plugin_api::RequestProjection for CacheColdProbe {
    fn fold(&self, _: &str, _: &serde_json::Value) -> Option<tiechui_plugin_api::ContextFold> {
        None
    }

    async fn project(
        &self,
        context: tiechui_plugin_api::ProjectionContext,
        cancel: CancellationToken,
    ) -> Result<Option<tiechui_plugin_api::ProjectedRequest>, tiechui_plugin_api::ToolError> {
        self.0.lock().unwrap().push(context.cache_cold);
        cancel.cancel();
        Ok(None)
    }
}

#[tokio::test]
async fn short_cache_session_on_long_anthropic_model_cools_after_five_minutes() {
    let cfg: tiechui_config::ProviderConfig = serde_json::from_value(json!({
        "wire": "anthropic-messages",
        "base_url": "http://fixture.invalid",
        "models": [{
            "id": "sonnet",
            "context_window": 200_000,
            "max_output": 4096,
            "cache_retention": "long"
        }]
    }))
    .unwrap();
    let provider: Arc<dyn ModelProvider> = tiechui_providers::testing::provider("anth", &cfg)
        .unwrap()
        .into();
    let model = ModelRef {
        provider: "anth".into(),
        model: ModelId("anth/sonnet".into()),
    };

    for (short_cache, elapsed_secs, expected) in [
        (true, 299, false),
        (true, 301, true),
        (false, 301, false),
        (false, 3601, true),
    ] {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        let cwd = root.path().join("cwd");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&cwd).unwrap();
        let mut store = SessionStore::create(&home, &cwd, &CancellationToken::new()).unwrap();
        store
            .append(
                EntryKind::Message {
                    reasoning: None,
                    message: Message {
                        role: Role::User,
                        content: vec![text_content("hello".into())],
                        opaque: None,
                    },
                    model: None,
                    stop_reason: None,
                    usage: None,
                    details: None,
                },
                &CancellationToken::new(),
            )
            .unwrap();
        let probe = Arc::new(CacheColdProbe(Mutex::new(vec![])));
        let mut registry = Registry::default();
        registry.register_projection(probe.clone());
        let config = SessionConfig {
            compaction: CompactionConfig::default(),
            session: Default::default(),
            model: model.clone(),
            thinking: None,
            providers: BTreeMap::from([("anth".into(), provider.clone())]),
            registry,
            retry: Arc::new(BoundedRetry::default()),
            interactions: None,
            epoch: SessionEpoch(0),
            short_cache,
        };
        let (mut actor, _submissions, _events, _state) = SessionActor::new(
            store,
            config,
            actors::ActorOverrides::default(),
            CancellationToken::new(),
        );
        let touched = Instant::now();
        actor.touch_cache(model.clone(), touched);
        let _ = actor
            .request(touched + Duration::from_secs(elapsed_secs))
            .await
            .unwrap();
        assert_eq!(
            *probe.0.lock().unwrap(),
            [expected],
            "short_cache={short_cache} elapsed_secs={elapsed_secs}"
        );
    }
}

/// An opening request, three tool rounds and an answer, then a short recent turn.
fn tool_round_scripts() -> Vec<Script> {
    let mut scripts: Vec<_> = ["CALL_A", "CALL_B", "CALL_C"]
        .map(|id| {
            reply(vec![
                text_content(format!("{id}_NOTES ").repeat(50)),
                call(id),
            ])
        })
        .into();
    scripts.extend([answer("DONE_ONE"), answer("second")]);
    scripts
}

async fn tool_rounds(h: &mut Harness) {
    h.input(&"FIRST_REQUEST ".repeat(20), InputDelivery::FollowUp)
        .await;
    for _ in 0..4 {
        h.request().await;
    }
    h.end(TurnStatus::Completed).await;
    h.input(&"recent input ".repeat(10), InputDelivery::FollowUp)
        .await;
    h.request().await;
    h.end(TurnStatus::Completed).await;
}

/// Every tool call in a summary input appears together with its result.
fn paired(text: &str) -> bool {
    ["CALL_A", "CALL_B", "CALL_C"].iter().all(|id| {
        text.contains(&format!("probe(value=\"{id}\")"))
            == text.contains(&format!("[Tool result]: {id}"))
    })
}

fn progress(seen: &[Event]) -> Vec<(CompactionPhase, u32, u32)> {
    seen.iter()
        .filter_map(|event| match event.event {
            EventKind::CompactionProgress {
                phase,
                retries,
                shrinks,
                ..
            } => Some((phase, retries, shrinks)),
            _ => None,
        })
        .collect()
}

fn usage_answer(text: &str, input: u64) -> Script {
    Script::events(vec![
        StreamEvent::ContentComplete {
            index: 0,
            content: text_content(text.into()),
        },
        StreamEvent::Finish {
            reason: StopReason::EndTurn,
            usage: Usage {
                input,
                ..Default::default()
            },
        },
    ])
}

fn paused(seen: &[Event]) -> Vec<String> {
    seen.iter()
        .filter_map(|event| match &event.event {
            EventKind::CompactionEnded {
                paused: Some(paused),
                ..
            } => Some(paused.clone()),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn degraded_summary_omits_whole_rounds_runs_precompact_once_and_keeps_raw_history() {
    let root = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let home = root.path().join("home");
    std::fs::create_dir(&home).unwrap();
    let capture = root.path().join("precompact.jsonl");
    let command = format!("cat >> '{}'", capture.display());
    std::fs::write(
        home.join("hooks.json"),
        json!({"hooks":{"PreCompact":[{"hooks":[{"type":"command","command":command}]}]}})
            .to_string(),
    )
    .unwrap();
    let hooks = tiechui_module_hooks::HooksModule::load(
        root.path(),
        &home,
        false,
        Default::default(),
        &CancellationToken::new(),
    )
    .unwrap();
    let mut scripts = tool_round_scripts();
    scripts.extend([
        Script::error(ErrorKind::TransientNetwork),
        Script::error(ErrorKind::ContextOverflow),
        answer("SHRUNK_SUMMARY"),
        answer("after"),
    ]);
    let mut h = harness(scripts, false, |registry| {
        hooks.register(registry, &ModuleConfig::default()).unwrap()
    })
    .await;
    tool_rounds(&mut h).await;
    let before = std::fs::read(&h.path).unwrap();
    h.send(Op::Compact { instructions: None }).await;
    let full = h.request().await;
    assert_eq!(h.request().await, full);
    let shrunk = text(&h.request().await);
    h.end(TurnStatus::Completed).await;
    let full = text(&full);
    assert!(full.contains("CALL_A_NOTES") && paired(&full));
    assert!(!shrunk.contains("CALL_A_NOTES") && !shrunk.contains("CALL_B_NOTES"));
    for kept in ["FIRST_REQUEST", "CALL_C_NOTES", "DONE_ONE"] {
        assert!(shrunk.contains(kept), "{kept}");
    }
    assert!(shrunk.contains("[4 earlier messages omitted to fit this request"));
    assert!(paired(&shrunk));
    assert_eq!(
        progress(&h.seen),
        [
            (CompactionPhase::Prepare, 0, 0),
            (CompactionPhase::Summarize, 0, 0),
            (CompactionPhase::Summarize, 1, 0),
            (CompactionPhase::Summarize, 2, 1),
            (CompactionPhase::Restore, 2, 1),
            (CompactionPhase::Commit, 2, 1),
        ]
    );
    assert!(h.seen.iter().any(|event| matches!(
        &event.event,
        EventKind::ItemCompleted {
            item: Item::Known(KnownItem::Compaction { degraded: true, .. }),
            ..
        }
    )));
    assert_eq!(
        std::fs::read_to_string(&capture)
            .unwrap()
            .matches("PreCompact")
            .count(),
        1
    );
    let after = std::fs::read(&h.path).unwrap();
    assert!(after.starts_with(&before));
    let store = h.snapshot().await;
    let first = store
        .entries()
        .iter()
        .find(|entry| format!("{:?}", entry.kind).contains("CALL_A_NOTES"))
        .unwrap();
    let Some(EntryKind::Compaction {
        summary, details, ..
    }) = store.entries().last().map(|entry| &entry.kind)
    else {
        panic!("missing checkpoint");
    };
    assert!(summary.starts_with("Note: 4 earlier messages did not fit the summary request"));
    assert!(summary.contains("they remain in the session history"));
    assert_eq!(details["degraded"], true);
    assert_eq!(details["omitted"][0]["from"], first.id.as_str());
    assert_eq!(details["omitted"][0]["messages"], 4);
    h.input("continue", InputDelivery::FollowUp).await;
    assert!(text(&h.request().await).contains("did not fit the summary request"));
    h.end(TurnStatus::Completed).await;
    h.stop().await;
}

#[tokio::test]
async fn shrink_retries_share_the_request_budget_stop_at_two_and_cancel_cleanly() {
    for case in ["cap", "shared", "cancel"] {
        let (_release, gate) = oneshot::channel();
        let overflow = || Script::error(ErrorKind::ContextOverflow);
        let mut scripts = tool_round_scripts();
        scripts.extend(match case {
            "cap" => vec![overflow(), overflow(), overflow()],
            "shared" => vec![
                Script::error(ErrorKind::TransientNetwork),
                overflow(),
                overflow(),
            ],
            _ => vec![
                overflow(),
                Script {
                    error: None,
                    steps: VecDeque::from([Step::Wait(gate)]),
                },
            ],
        });
        let mut h = harness(scripts, false, |_| {}).await;
        tool_rounds(&mut h).await;
        let before = std::fs::read(&h.path).unwrap();
        h.send(Op::Compact { instructions: None }).await;
        let turn = h.started_turn().await;
        let mut requests = vec![h.request().await, h.request().await];
        if case == "cancel" {
            h.send(Op::Interrupt { turn_id: turn }).await;
        } else {
            requests.push(h.request().await);
        }
        h.end(if case == "cancel" {
            TurnStatus::Interrupted
        } else {
            TurnStatus::Failed
        })
        .await;
        assert_eq!(std::fs::read(&h.path).unwrap(), before, "{case}");
        assert!(h.requests.try_recv().is_err(), "{case}");
        let texts: Vec<_> = requests.iter().map(text).collect();
        assert!(texts.iter().all(|text| paired(text)), "{case}");
        let sizes: Vec<_> = requests
            .iter()
            .map(|request| tiechui_providers::estimate::messages(&request.messages))
            .collect();
        match case {
            "cap" => {
                assert!(sizes[0] > sizes[1] && sizes[1] > sizes[2]);
                assert!(!texts[2].contains("CALL_C_NOTES") && texts[2].contains("DONE_ONE"));
                assert_eq!(
                    progress(&h.seen).last(),
                    Some(&(CompactionPhase::Summarize, 2, 2))
                );
            }
            "shared" => {
                assert_eq!(requests[0], requests[1]);
                assert!(sizes[1] > sizes[2]);
                assert_eq!(
                    progress(&h.seen).last(),
                    Some(&(CompactionPhase::Summarize, 2, 1))
                );
            }
            _ => assert!(sizes[0] > sizes[1]),
        }
        assert!(h.seen.iter().any(|event| match &event.event {
            EventKind::CompactionEnded { aborted, error, .. } => {
                if case == "cancel" {
                    *aborted
                } else {
                    error
                        .as_deref()
                        .is_some_and(|error| error.contains("ContextOverflow"))
                }
            }
            _ => false,
        }));
        h.stop().await;
    }
}

#[tokio::test]
async fn three_automatic_failures_pause_until_the_user_compacts() {
    let auth = || Script::error(ErrorKind::Auth);
    let mut h = harness(
        vec![
            answer("first"),
            answer("second"),
            usage_answer("near the threshold", 8990),
            auth(),
            auth(),
            auth(),
            auth(),
            auth(),
            answer("MANUAL_RESET"),
        ],
        true,
        |_| {},
    )
    .await;
    conversation(&mut h).await;
    h.input("third", InputDelivery::FollowUp).await;
    h.request().await;
    h.end(TurnStatus::Completed).await;
    h.input(&"pressure ".repeat(50), InputDelivery::FollowUp)
        .await;
    assert!(h.request().await.tools.is_empty());
    assert!(!h.request().await.tools.is_empty());
    assert!(h.request().await.tools.is_empty());
    h.end(TurnStatus::Failed).await;
    assert!(paused(&h.seen).is_empty());
    h.send(Op::Retry).await;
    assert!(h.request().await.tools.is_empty());
    assert!(!h.request().await.tools.is_empty());
    h.end(TurnStatus::Failed).await;
    assert!(h.requests.try_recv().is_err());
    assert_eq!(
        paused(&h.seen),
        [
            "Automatic compaction paused after 3 consecutive failures on the same history; it resumes after new input or a model response, or run /compact."
        ]
    );
    let started = |seen: &[Event]| {
        seen.iter()
            .filter(|event| matches!(event.event, EventKind::CompactionStarted { .. }))
            .count()
    };
    assert_eq!(started(&h.seen), 3);
    h.send(Op::Compact { instructions: None }).await;
    assert!(h.request().await.tools.is_empty());
    h.end(TurnStatus::Completed).await;
    assert_eq!(started(&h.seen), 4);
    h.stop().await;
}

#[tokio::test]
async fn checkpoint_without_progress_pauses_until_new_input() {
    let mut h = harness(
        vec![
            answer("first"),
            answer("second"),
            answer("STALLED_SUMMARY"),
            Script::error(ErrorKind::Auth),
            answer("after"),
        ],
        true,
        |_| {},
    )
    .await;
    conversation(&mut h).await;
    h.input(&"huge ".repeat(6400), InputDelivery::FollowUp)
        .await;
    assert!(h.request().await.tools.is_empty());
    assert!(!h.request().await.tools.is_empty());
    h.end(TurnStatus::Failed).await;
    assert!(h.requests.try_recv().is_err());
    let notices = paused(&h.seen);
    assert_eq!(notices.len(), 1);
    assert!(notices[0].contains("after the checkpoint, above the 9000 token threshold"));
    let ended = |seen: &[Event]| {
        seen.iter()
            .filter(|event| matches!(event.event, EventKind::CompactionEnded { .. }))
            .count()
    };
    assert_eq!(ended(&h.seen), 1);
    h.input(&"next input ".repeat(10), InputDelivery::FollowUp)
        .await;
    assert!(!h.request().await.tools.is_empty());
    h.end(TurnStatus::Completed).await;
    assert_eq!(ended(&h.seen), 2);
    assert!(h.seen.iter().any(|event| matches!(
        &event.event,
        EventKind::CompactionEnded { error: Some(error), .. }
            if error.contains("no earlier round can be omitted")
    )));
    h.stop().await;
}

/// A 10000-token window whose system prompt and probe schema each add `half` tokens.
async fn prefixed(scripts: Vec<Script>, half: usize) -> Harness {
    Harness::with_compaction(
        scripts,
        Arc::new(BoundedRetry {
            max_retries: 2,
            initial_delay: Duration::ZERO,
            max_delay: Duration::ZERO,
        }),
        json!({"type":"object", "description": "schema ".repeat(half / 2)}),
        |registry| {
            registry.register_context_provider(Arc::new(tiechui_plugin_api::StaticContext(vec![
                "policy ".repeat(half / 2),
            ])))
        },
        CompactionConfig {
            enabled: true,
            reserve_tokens: 1000,
            keep_recent_tokens: 10,
            ..Default::default()
        },
    )
    .await
}

/// A provider that reports no usage leaves every estimate unanchored.
fn unmetered(content: Content) -> Script {
    let reason = if matches!(content, Content::ToolCall(_)) {
        StopReason::ToolUse
    } else {
        StopReason::EndTurn
    };
    Script::events(vec![
        StreamEvent::ContentComplete { index: 0, content },
        StreamEvent::Finish {
            reason,
            usage: Usage::default(),
        },
    ])
}

fn compactions(seen: &[Event]) -> usize {
    seen.iter()
        .filter(|event| {
            matches!(
                event.event,
                EventKind::CompactionStarted {
                    reason: CompactionReason::Threshold
                }
            )
        })
        .count()
}

#[tokio::test]
async fn threshold_without_usage_counts_the_system_prompt_and_tools() {
    // History alone (~2500 tokens) stays far below the 9000 threshold; the 7000-token prefix
    // tips it over before the second request, and the checkpoint brings it back under.
    let mut h = prefixed(
        ["first", "SUMMARY", "second"]
            .map(|text| unmetered(text_content(text.into())))
            .into(),
        3500,
    )
    .await;
    h.input(&"old history ".repeat(400), InputDelivery::FollowUp)
        .await;
    assert!(text(&h.request().await).contains("old history"));
    h.end(TurnStatus::Completed).await;
    assert_eq!(compactions(&h.seen), 0);
    h.input(&"recent input ".repeat(300), InputDelivery::FollowUp)
        .await;
    assert!(h.request().await.tools.is_empty());
    let after = h.request().await;
    h.end(TurnStatus::Completed).await;
    assert_eq!(compactions(&h.seen), 1);
    assert!(paused(&h.seen).is_empty());
    assert!(text(&after).contains("SUMMARY") && !text(&after).contains("old history"));
    h.stop().await;
}

#[tokio::test]
async fn prefix_above_threshold_leaves_compaction_to_overflow_recovery() {
    // The prefix alone (~19200 tokens) exceeds the threshold: no checkpoint could get below
    // it, so tool rounds run without summary requests until the user compacts.
    let mut h = prefixed(
        vec![
            unmetered(text_content("first".into())),
            unmetered(call("CALL_A")),
            unmetered(text_content("second".into())),
            unmetered(text_content("SUMMARY".into())),
            unmetered(text_content("TURN_SUMMARY".into())),
        ],
        9600,
    )
    .await;
    for input in ["old history ".repeat(40), "recent input ".repeat(10)] {
        h.input(&input, InputDelivery::FollowUp).await;
        h.end(TurnStatus::Completed).await;
    }
    let mut requests = vec![];
    while let Ok(request) = h.requests.try_recv() {
        requests.push(request);
    }
    assert_eq!(requests.len(), 3);
    assert!(requests.iter().all(|request| !request.tools.is_empty()));
    assert_eq!(compactions(&h.seen), 0);
    h.send(Op::Compact { instructions: None }).await;
    let ended = h
        .until(|event| matches!(event, EventKind::CompactionEnded { .. }))
        .await;
    assert!(matches!(
        ended.event,
        EventKind::CompactionEnded {
            reason: CompactionReason::Manual,
            error: None,
            ..
        }
    ));
    while let Ok(request) = h.requests.try_recv() {
        assert!(request.tools.is_empty());
    }
    h.stop().await;
}

type RestoreCall = (String, String, Vec<RestoredContext>, u64, u64);

#[derive(Default)]
struct Restorer(Mutex<Vec<RestoreCall>>);

#[async_trait]
impl Compactor for Restorer {
    async fn restore(
        &self,
        ctx: &RestoreContext,
        _: CancellationToken,
    ) -> Result<Vec<RestoredContext>, ToolError> {
        let mut calls = self.0.lock().unwrap();
        calls.push((
            format!("{:?}", ctx.summarized),
            format!("{:?}", ctx.retained),
            ctx.previous.clone(),
            ctx.item_tokens,
            ctx.total_tokens,
        ));
        let item = |key: &str, text: String| RestoredContext {
            source: "test".into(),
            key: key.into(),
            version: "1".into(),
            text,
        };
        Ok(if calls.len() == 1 {
            vec![
                item("alpha", "RESTORED_ALPHA".into()),
                item("alpha", "DUPLICATE_ALPHA".into()),
                item("big", "OVERSIZED ".repeat(400)),
                item("beta", "RESTORED_BETA".into()),
            ]
        } else {
            vec![]
        })
    }
}

#[tokio::test]
async fn restored_context_is_budgeted_deduplicated_persisted_and_replayed_once() {
    let restorer = Arc::new(Restorer::default());
    let contribution = restorer.clone();
    let mut h = harness(
        vec![
            answer("first"),
            answer("second"),
            answer("CHECKPOINT_ONE"),
            answer("after reload"),
            answer("CHECKPOINT_TWO"),
            answer("final"),
        ],
        false,
        |registry| registry.register_compactor(contribution),
    )
    .await;
    conversation(&mut h).await;
    h.send(Op::Compact { instructions: None }).await;
    h.request().await;
    h.end(TurnStatus::Completed).await;
    h.send(Op::Reload).await;
    let event = h
        .until(|event| matches!(event, EventKind::ThreadStarted { .. }))
        .await;
    h.epoch = event.epoch;
    h.input("after reload", InputDelivery::FollowUp).await;
    let resumed = text(&h.request().await);
    h.end(TurnStatus::Completed).await;
    assert!(resumed.contains(
        "Context restored after the summary, as of the checkpoint:\n\nRESTORED_ALPHA\n\nRESTORED_BETA"
    ));
    assert!(!resumed.contains("DUPLICATE_ALPHA") && !resumed.contains("OVERSIZED"));
    h.send(Op::Compact { instructions: None }).await;
    assert!(!text(&h.request().await).contains("RESTORED_ALPHA"));
    h.end(TurnStatus::Completed).await;
    h.input("final", InputDelivery::FollowUp).await;
    assert!(!text(&h.request().await).contains("RESTORED_ALPHA"));
    h.end(TurnStatus::Completed).await;
    h.stop().await;
    let calls = restorer.0.lock().unwrap();
    let (summarized, retained, previous, item, total) = &calls[0];
    assert!(summarized.contains("old history") && !summarized.contains("recent input"));
    assert!(retained.contains("recent input"));
    assert!(previous.is_empty());
    assert_eq!((*item, *total), (250, 1000));
    assert_eq!(
        calls[1]
            .2
            .iter()
            .map(|item| item.key.as_str())
            .collect::<Vec<_>>(),
        ["alpha", "beta"]
    );
}

fn script_stream(
    scripts: &Mutex<VecDeque<Script>>,
    requests: &mpsc::UnboundedSender<ModelRequest>,
    request: ModelRequest,
) -> Result<BoxStream<'static, Result<StreamEvent, ProviderError>>, ProviderError> {
    requests.send(request).unwrap();
    let script = scripts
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

struct MultiModelProvider {
    scripts: Mutex<VecDeque<Script>>,
    requests: mpsc::UnboundedSender<ModelRequest>,
}

#[async_trait]
impl ModelProvider for MultiModelProvider {
    fn capabilities(&self, model: &ModelId) -> ModelCapabilities {
        if model.0.ends_with("plain") {
            ModelCapabilities {
                context_window: 10_000,
                max_output: 1000,
                reasoning: false,
                images: false,
            }
        } else {
            ModelCapabilities {
                context_window: 10_000,
                max_output: 1000,
                reasoning: true,
                images: true,
            }
        }
    }

    fn thinking_levels(&self, model: &ModelId) -> Vec<Option<ReasoningLevel>> {
        if model.0.ends_with("plain") {
            vec![None]
        } else {
            vec![None, Some(ReasoningLevel::Medium)]
        }
    }

    async fn stream(
        &self,
        request: ModelRequest,
        _: CancellationToken,
    ) -> Result<BoxStream<'static, Result<StreamEvent, ProviderError>>, ProviderError> {
        script_stream(&self.scripts, &self.requests, request)
    }
}

fn multi_model_actor(
    scripts: Vec<Script>,
    model_id: &str,
    thinking: Option<ReasoningLevel>,
    registry: Registry,
) -> (
    tempfile::TempDir,
    SessionActor,
    mpsc::Sender<Box<Submission>>,
    mpsc::UnboundedReceiver<ModelRequest>,
) {
    let root = tempfile::tempdir().unwrap();
    let store = SessionStore::create(
        &root.path().join("h"),
        root.path(),
        &CancellationToken::new(),
    )
    .unwrap();
    let (tx, rx) = mpsc::unbounded_channel();
    let provider = Arc::new(MultiModelProvider {
        scripts: Mutex::new(scripts.into()),
        requests: tx,
    });
    let config = SessionConfig {
        compaction: CompactionConfig {
            enabled: true,
            reserve_tokens: 1000,
            keep_recent_tokens: 10,
            ..Default::default()
        },
        session: Default::default(),
        model: ModelRef {
            provider: "m".into(),
            model: ModelId(model_id.into()),
        },
        thinking,
        providers: BTreeMap::from([("m".into(), provider as Arc<dyn ModelProvider>)]),
        registry,
        retry: Arc::new(BoundedRetry::default()),
        interactions: None,
        epoch: SessionEpoch(0),
        short_cache: false,
    };
    let (actor, submissions, _events, _state) = SessionActor::new(
        store,
        config,
        actors::ActorOverrides::default(),
        CancellationToken::new(),
    );
    (root, actor, submissions, rx)
}

async fn append_user_parts(actor: &mut SessionActor, content: Vec<Content>) {
    actor
        .append(EntryKind::Message {
            message: Message {
                role: Role::User,
                content,
                opaque: None,
            },
            model: None,
            usage: None,
            stop_reason: None,
            reasoning: None,
            details: None,
        })
        .await
        .unwrap();
}

async fn assert_auto_matches_actual(
    actor: &mut SessionActor,
    rx: &mut mpsc::UnboundedReceiver<ModelRequest>,
) {
    let auto_est = actor.context_tokens(true).await.unwrap();
    let _ = actor.request(Instant::now()).await.unwrap();
    let req = rx.recv().await.unwrap();
    let actual = tiechui_providers::estimate::input(&req.messages, &req.tools);
    assert_eq!(auto_est, actual);
    assert_eq!(req.input_tokens.unwrap(), actual);
}

struct DynamicToolSource(Mutex<Vec<Arc<dyn Tool>>>);
impl tiechui_tools::ToolSource for DynamicToolSource {
    fn tools(&self) -> Vec<Arc<dyn Tool>> {
        self.0.lock().unwrap().clone()
    }
}

struct DummyTool(ToolSpec);
#[async_trait]
impl Tool for DummyTool {
    fn spec(&self) -> &ToolSpec {
        &self.0
    }
    fn concurrency(&self, _: &serde_json::Value) -> Concurrency {
        Concurrency::Shared
    }
    async fn run(&self, _: ToolCall, _: ToolContext) -> Result<ToolOutput, ToolError> {
        Ok(ToolOutput::text("ok"))
    }
}

struct FoldingProjector {
    active: Arc<std::sync::atomic::AtomicBool>,
    tail: Mutex<Vec<Message>>,
}

#[async_trait]
impl tiechui_plugin_api::RequestProjection for FoldingProjector {
    fn fold(
        &self,
        kind: &str,
        data: &serde_json::Value,
    ) -> Option<tiechui_plugin_api::ContextFold> {
        (kind == "range.fold").then(|| tiechui_plugin_api::ContextFold {
            before: data["before"].as_u64().unwrap_or(0),
            after: data["after"].as_u64().unwrap_or(0),
            prefix: 0,
            forced: false,
        })
    }

    async fn project(
        &self,
        context: tiechui_plugin_api::ProjectionContext,
        _: CancellationToken,
    ) -> Result<Option<tiechui_plugin_api::ProjectedRequest>, ToolError> {
        if !self.active.load(Ordering::SeqCst) {
            return Ok(None);
        }
        let mut messages = vec![tiechui_plugin_api::ProjectedMessage {
            source: None,
            message: Message {
                role: Role::User,
                content: vec![text_content(
                    "Folded range summary of earlier turns.".into(),
                )],
                opaque: None,
            },
        }];
        if let Some((idx, last)) = context.messages.iter().enumerate().next_back() {
            messages.push(tiechui_plugin_api::ProjectedMessage {
                source: Some(idx),
                message: last.clone(),
            });
        }
        Ok(Some(tiechui_plugin_api::ProjectedRequest {
            messages,
            tail: self.tail.lock().unwrap().clone(),
            entries: vec![],
        }))
    }
}

struct EphemeralTailExt(Mutex<Vec<Message>>);
impl tiechui_plugin_api::RuntimeExtension for EphemeralTailExt {
    fn event(
        &self,
        _: &tiechui_plugin_api::RuntimeEvent,
        _: &tiechui_plugin_api::BranchView,
    ) -> Result<tiechui_plugin_api::RuntimeOutput, ToolError> {
        Ok(Default::default())
    }
    fn messages(&self) -> Vec<Message> {
        self.0.lock().unwrap().clone()
    }
}

#[tokio::test]
async fn estimation_unifies_auto_compact_and_request_across_model_tool_and_fold_changes() {
    {
        let (_root, mut actor, _sub, mut rx) = multi_model_actor(
            vec![
                Script::events(vec![
                    StreamEvent::ContentComplete {
                        index: 0,
                        content: Content::Thinking {
                            text: "deep reasoning ".repeat(600),
                            redacted: false,
                            opaque: Some(OpaqueData("sig".into())),
                        },
                    },
                    StreamEvent::ContentComplete {
                        index: 1,
                        content: text_content("answer from model a".into()),
                    },
                    StreamEvent::Finish {
                        reason: StopReason::EndTurn,
                        usage: Usage {
                            input: 8500,
                            output: 600,
                            ..Default::default()
                        },
                    },
                ]),
                answer("answer from plain"),
            ],
            "m/vision",
            Some(ReasoningLevel::Medium),
            Registry::default(),
        );
        append_user_parts(
            &mut actor,
            vec![
                Content::Image {
                    mime_type: "image/png".into(),
                    data: "AA==".into(),
                },
                text_content("inspect image".into()),
            ],
        )
        .await;
        let _ = run_main_step(&mut actor, &mut rx).await;

        let next_model = ModelRef {
            provider: "m".into(),
            model: ModelId("m/plain".into()),
        };
        actor
            .append(EntryKind::ModelChange {
                model: next_model.clone(),
            })
            .await
            .unwrap();
        actor.model = next_model;
        actor.thinking = None;
        append_user_turn(&mut actor, "short follow-up").await;
        assert_auto_matches_actual(&mut actor, &mut rx).await;
    }

    {
        let dyn_tools = Arc::new(DynamicToolSource(Mutex::new(vec![])));
        let mut registry = Registry::default();
        registry.register_tool_source(dyn_tools.clone());
        let (_root, mut actor, _sub, mut rx) = multi_model_actor(
            vec![usage_answer("turn1", 500), answer("turn2")],
            "m/plain",
            None,
            registry,
        );
        append_user_turn(&mut actor, "hello").await;
        let _ = run_main_step(&mut actor, &mut rx).await;

        let large_tools: Vec<Arc<dyn Tool>> = (0..35)
            .map(|i| {
                Arc::new(DummyTool(ToolSpec {
                    name: format!("mcp__big__tool_{i:02}"),
                    description:
                        "Detailed tool documentation explaining parameters and constraints. "
                            .repeat(8),
                    input_schema: json!({"type":"object","properties":{"payload":{"type":"string","description":"Large parameter description text for schema estimation. ".repeat(4)}}}),
                })) as Arc<dyn Tool>
            })
            .collect();
        *dyn_tools.0.lock().unwrap() = large_tools;
        append_user_turn(&mut actor, "now use tools").await;
        assert_auto_matches_actual(&mut actor, &mut rx).await;
    }

    for anchored_turn in [true, false] {
        let fold_active = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let projector = Arc::new(FoldingProjector {
            active: fold_active.clone(),
            tail: Mutex::new(vec![Message {
                role: Role::User,
                content: vec![text_content("Context maintenance hint tail. ".repeat(30))],
                opaque: None,
            }]),
        });
        let mut registry = Registry::default();
        registry.register_projection(projector);
        let first = if anchored_turn {
            usage_answer("big response", 7200)
        } else {
            unmetered(text_content("big response".into()))
        };
        let (_root, mut actor, _sub, mut rx) =
            multi_model_actor(vec![first, answer("after fold")], "m/plain", None, registry);
        append_user_turn(&mut actor, &"large log output ".repeat(1400)).await;
        let _ = run_main_step(&mut actor, &mut rx).await;

        fold_active.store(true, Ordering::SeqCst);
        actor
            .append(EntryKind::Custom {
                kind: "range.fold".into(),
                data: json!({"before": 7200, "after": 400}),
            })
            .await
            .unwrap();
        append_user_turn(&mut actor, "next step").await;
        assert_auto_matches_actual(&mut actor, &mut rx).await;
    }

    {
        let ext = Arc::new(EphemeralTailExt(Mutex::new(vec![])));
        let mut registry = Registry::default();
        registry.register_runtime(ext.clone());
        let (_root, mut actor, _sub, mut rx) = multi_model_actor(
            vec![usage_answer("turn1", 800), answer("turn2")],
            "m/plain",
            None,
            registry,
        );
        append_user_turn(&mut actor, "hello").await;
        let _ = run_main_step(&mut actor, &mut rx).await;

        let tail_msg = Message {
            role: Role::User,
            content: vec![text_content("<active_goal> ".repeat(300))],
            opaque: None,
        };
        let tail_toks = tiechui_providers::estimate::messages([&tail_msg]);
        *ext.0.lock().unwrap() = vec![tail_msg];
        append_user_turn(&mut actor, "go").await;

        let auto_est = actor.context_tokens(true).await.unwrap();
        let _ = actor.request(Instant::now()).await.unwrap();
        let req = rx.recv().await.unwrap();
        let expected_anchored =
            800 + tiechui_providers::estimate::messages([&Message {
                role: Role::User,
                content: vec![text_content("go".into())],
                opaque: None,
            }]) + tail_toks;
        assert_eq!(auto_est, expected_anchored);
        assert_eq!(req.input_tokens.unwrap(), expected_anchored);
    }
}

struct CountingProjector(Arc<AtomicUsize>);
#[async_trait]
impl tiechui_plugin_api::RequestProjection for CountingProjector {
    async fn project(
        &self,
        _: tiechui_plugin_api::ProjectionContext,
        _: CancellationToken,
    ) -> Result<Option<tiechui_plugin_api::ProjectedRequest>, ToolError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(None)
    }
}

#[tokio::test]
async fn auto_compact_reuses_projection_with_request_and_skips_stale_model_anchor() {
    let calls = Arc::new(AtomicUsize::new(0));
    let registered = calls.clone();
    let mut h = harness(
        vec![usage_answer("high on model a", 8950), answer("on plain")],
        true,
        move |registry| registry.register_projection(Arc::new(CountingProjector(registered))),
    )
    .await;
    h.input("first", InputDelivery::FollowUp).await;
    h.request().await;
    h.end(TurnStatus::Completed).await;
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(compactions(&h.seen), 0);

    h.send(Op::SetModel {
        provider: "fake".into(),
        model: "plain".into(),
    })
    .await;
    h.until(|e| matches!(e, EventKind::SessionUpdated { .. }))
        .await;
    h.input(&"short follow-up ".repeat(30), InputDelivery::FollowUp)
        .await;
    let req = h.request().await;
    h.end(TurnStatus::Completed).await;
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert_eq!(compactions(&h.seen), 0);
    assert_eq!(
        req.input_tokens,
        Some(tiechui_providers::estimate::input(
            &req.messages,
            &req.tools
        ))
    );
    h.stop().await;
}

struct WarmCacheProvider {
    scripts: Mutex<VecDeque<Script>>,
    requests: mpsc::UnboundedSender<ModelRequest>,
    ttl: Duration,
    window: u64,
}

#[async_trait]
impl ModelProvider for WarmCacheProvider {
    fn prompt_cache_ttl(&self, _: &ModelId, _: bool) -> Option<Duration> {
        Some(self.ttl)
    }

    fn capabilities(&self, _: &ModelId) -> ModelCapabilities {
        ModelCapabilities {
            context_window: self.window,
            max_output: 1000,
            reasoning: true,
            images: true,
        }
    }

    async fn stream(
        &self,
        request: ModelRequest,
        _: CancellationToken,
    ) -> Result<BoxStream<'static, Result<StreamEvent, ProviderError>>, ProviderError> {
        script_stream(&self.scripts, &self.requests, request)
    }
}

fn cached_answer(text: &str, input: u64, cache_write: u64) -> Script {
    Script::events(vec![
        StreamEvent::ContentComplete {
            index: 0,
            content: text_content(text.into()),
        },
        StreamEvent::Finish {
            reason: StopReason::EndTurn,
            usage: Usage {
                input,
                output: 12,
                cache_read: 0,
                cache_write,
                ..Default::default()
            },
        },
    ])
}

async fn warm_actor(
    scripts: Vec<Script>,
    compaction: CompactionConfig,
    thinking: Option<ReasoningLevel>,
    ttl: Duration,
    window: u64,
    configure: impl FnOnce(&mut Registry),
) -> (
    tempfile::TempDir,
    SessionActor,
    mpsc::Sender<Box<Submission>>,
    mpsc::UnboundedReceiver<ModelRequest>,
) {
    let root = tempfile::tempdir().unwrap();
    let store = SessionStore::create(
        &root.path().join("home"),
        root.path(),
        &CancellationToken::new(),
    )
    .unwrap();
    let (tx, rx) = mpsc::unbounded_channel();
    let provider = Arc::new(WarmCacheProvider {
        scripts: Mutex::new(scripts.into()),
        requests: tx,
        ttl,
        window,
    });
    let mut registry = Registry::default();
    registry
        .register_context_provider(Arc::new(StaticContext(vec!["stable system prompt".into()])));
    let (s_tx, _) = mpsc::unbounded_channel();
    let (f_tx, _) = mpsc::unbounded_channel();
    let (l_tx, _) = mpsc::unbounded_channel();
    registry
        .register_tool(Arc::new(TestTool {
            spec: ToolSpec {
                name: "probe".into(),
                description: "test probe tool".into(),
                input_schema: json!({"type":"object"}),
            },
            gates: Mutex::new(HashMap::new()),
            started: s_tx,
            finished: f_tx,
            runs: AtomicUsize::new(0),
            arguments: Mutex::new(vec![]),
            late: Mutex::new(None),
            late_sent: l_tx,
        }))
        .unwrap();
    configure(&mut registry);
    let config = SessionConfig {
        compaction,
        session: Default::default(),
        model: ModelRef {
            provider: "warm".into(),
            model: ModelId("warm/claude".into()),
        },
        thinking,
        providers: BTreeMap::from([("warm".into(), provider as Arc<dyn ModelProvider>)]),
        registry,
        retry: Arc::new(BoundedRetry {
            max_retries: 0,
            ..Default::default()
        }),
        interactions: None,
        epoch: SessionEpoch(0),
        short_cache: false,
    };
    let (mut actor, submissions, _events, _state) = SessionActor::new(
        store,
        config,
        actors::ActorOverrides::default(),
        CancellationToken::new(),
    );
    actor.system = "stable system prompt".into();
    (root, actor, submissions, rx)
}

async fn append_user_turn(actor: &mut SessionActor, text: &str) {
    actor
        .append(EntryKind::Message {
            message: Message {
                role: Role::User,
                content: vec![text_content(text.into())],
                opaque: None,
            },
            model: None,
            usage: None,
            stop_reason: None,
            reasoning: None,
            details: None,
        })
        .await
        .unwrap();
}

async fn run_main_step(
    actor: &mut SessionActor,
    rx: &mut mpsc::UnboundedReceiver<ModelRequest>,
) -> ModelRequest {
    let (msg, outcome, origin, usage, reasoning) = actor.request(Instant::now()).await.unwrap();
    let req = rx.recv().await.unwrap();
    if usage.cache_read > 0 || usage.cache_write > 0 {
        actor.touch_cache(origin.clone(), Instant::now());
    }
    actor
        .persist_assistant(msg, origin, outcome.unwrap(), usage, reasoning)
        .await
        .unwrap();
    req
}

#[tokio::test]
async fn warm_summary_reuses_prefix_forbids_tools_disables_thinking_and_falls_back_on_overflow() {
    let compaction = CompactionConfig {
        enabled: true,
        reserve_tokens: 1000,
        keep_recent_tokens: 10,
        ..Default::default()
    };
    let (_root, mut actor, _sub, mut rx) = warm_actor(
        vec![
            cached_answer("first answer", 40, 200),
            cached_answer("second answer", 40, 220),
            answer("## Goal\nWarm summary"),
            Script::error(ErrorKind::ContextOverflow),
            answer("## Goal\nFallback serialized summary"),
        ],
        compaction,
        Some(ReasoningLevel::High),
        Duration::from_secs(300),
        10_000,
        |_| {},
    )
    .await;

    append_user_turn(&mut actor, &"first task detail ".repeat(20)).await;
    let _ = run_main_step(&mut actor, &mut rx).await;
    append_user_turn(&mut actor, &"second task detail ".repeat(20)).await;
    let main_req = run_main_step(&mut actor, &mut rx).await;

    assert!(
        actor
            .compact(CompactionReason::Manual, Some("keep paths".into()), false)
            .await
            .unwrap()
            .is_compacted()
    );
    let warm_req = rx.recv().await.unwrap();
    assert!(!warm_req.disable_cache);
    assert!(warm_req.forbid_tools);
    assert_eq!(warm_req.reasoning, None);
    assert_eq!(warm_req.temporary_tail, 1);
    assert_eq!(warm_req.tools, main_req.tools);
    assert_eq!(warm_req.cache_key, main_req.cache_key);
    assert_eq!(warm_req.messages[0], main_req.messages[0]);
    assert_eq!(
        warm_req.messages[..main_req.messages.len()],
        main_req.messages[..]
    );

    append_user_turn(&mut actor, &"third task detail ".repeat(20)).await;
    actor.touch_cache(actor.model.clone(), Instant::now());
    assert!(
        actor
            .compact(CompactionReason::Manual, None, false)
            .await
            .unwrap()
            .is_compacted()
    );
    let overflow_warm = rx.recv().await.unwrap();
    assert!(overflow_warm.forbid_tools && !overflow_warm.disable_cache);
    let fallback = rx.recv().await.unwrap();
    assert!(fallback.disable_cache);
    assert!(!fallback.forbid_tools);
    assert!(fallback.tools.is_empty());
}

struct PrefixRewriteProjector;
#[async_trait]
impl tiechui_plugin_api::RequestProjection for PrefixRewriteProjector {
    async fn project(
        &self,
        ctx: tiechui_plugin_api::ProjectionContext,
        _: CancellationToken,
    ) -> Result<Option<tiechui_plugin_api::ProjectedRequest>, ToolError> {
        let messages = ctx
            .messages
            .into_iter()
            .enumerate()
            .map(|(idx, mut message)| {
                if idx == 0 {
                    message.content = vec![text_content("[range-folded prefix]".into())];
                }
                tiechui_plugin_api::ProjectedMessage {
                    message,
                    source: Some(idx),
                }
            })
            .collect();
        Ok(Some(tiechui_plugin_api::ProjectedRequest {
            messages,
            tail: vec![],
            entries: vec![],
        }))
    }
}

#[tokio::test]
async fn warm_summary_falls_back_when_projection_rewrites_prefix() {
    let compaction = CompactionConfig {
        enabled: true,
        reserve_tokens: 1000,
        keep_recent_tokens: 10,
        ..Default::default()
    };
    let (_root, mut actor, _sub, mut rx) = warm_actor(
        vec![
            cached_answer("first answer", 40, 200),
            cached_answer("second answer", 40, 220),
            answer("## Goal\nLegacy after projection"),
        ],
        compaction,
        Some(ReasoningLevel::Medium),
        Duration::from_secs(300),
        10_000,
        |r| r.register_projection(Arc::new(PrefixRewriteProjector)),
    )
    .await;

    append_user_turn(&mut actor, &"first task detail ".repeat(20)).await;
    let _ = run_main_step(&mut actor, &mut rx).await;
    append_user_turn(&mut actor, &"second task detail ".repeat(20)).await;
    let _ = run_main_step(&mut actor, &mut rx).await;

    assert!(
        actor
            .compact(CompactionReason::Manual, None, false)
            .await
            .unwrap()
            .is_compacted()
    );
    let summary_req = rx.recv().await.unwrap();
    assert!(summary_req.disable_cache);
    assert!(summary_req.tools.is_empty());
    assert!(!summary_req.forbid_tools);
}

#[tokio::test]
async fn cold_threshold_ratio_defaults_off_and_triggers_early_when_idle_or_reopened_cold() {
    let default_cfg = CompactionConfig {
        enabled: true,
        reserve_tokens: 1000,
        keep_recent_tokens: 1,
        cold_threshold_ratio: None,
        ..Default::default()
    };
    let (_r1, mut actor_off, _s1, mut rx_off) = warm_actor(
        vec![cached_answer("a1", 5500, 500)],
        default_cfg,
        None,
        Duration::from_secs(300),
        10_000,
        |_| {},
    )
    .await;
    append_user_turn(&mut actor_off, &"history ".repeat(40)).await;
    let _ = run_main_step(&mut actor_off, &mut rx_off).await;
    actor_off.touch_cache(
        actor_off.model.clone(),
        Instant::now() - Duration::from_secs(600),
    );
    append_user_turn(&mut actor_off, "next").await;
    actor_off.auto_compact(false).await.unwrap();
    assert!(rx_off.try_recv().is_err());

    let cold_cfg = CompactionConfig {
        enabled: true,
        reserve_tokens: 1000,
        keep_recent_tokens: 1,
        cold_threshold_ratio: Some(0.5),
        ..Default::default()
    };
    let (_r2, mut actor_on, _s2, mut rx_on) = warm_actor(
        vec![
            cached_answer("a1", 5500, 500),
            answer("## Goal\nEarly cold checkpoint"),
        ],
        cold_cfg.clone(),
        None,
        Duration::from_secs(300),
        10_000,
        |_| {},
    )
    .await;
    append_user_turn(&mut actor_on, &"history ".repeat(40)).await;
    let _ = run_main_step(&mut actor_on, &mut rx_on).await;
    append_user_turn(&mut actor_on, "warm next").await;
    actor_on.auto_compact(false).await.unwrap();
    assert!(rx_on.try_recv().is_err());

    actor_on.touch_cache(
        actor_on.model.clone(),
        Instant::now() - Duration::from_secs(600),
    );
    actor_on.auto_compact(false).await.unwrap();
    let cold_req = rx_on.try_recv().expect("expected cold compaction request");
    assert!(cold_req.disable_cache);

    let root = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let home = root.path().join("home");
    let cwd = root.path().join("work");
    std::fs::create_dir_all(&cwd).unwrap();
    let mut store = SessionStore::create(&home, &cwd, &CancellationToken::new()).unwrap();
    let path = store.path().to_owned();
    store
        .append(
            EntryKind::Message {
                message: Message {
                    role: Role::User,
                    content: vec![text_content("reopen history ".repeat(40))],
                    opaque: None,
                },
                model: None,
                usage: None,
                stop_reason: None,
                reasoning: None,
                details: None,
            },
            &CancellationToken::new(),
        )
        .unwrap();
    store
        .append(
            EntryKind::Message {
                message: Message {
                    role: Role::Assistant,
                    content: vec![text_content("old cached reply".into())],
                    opaque: None,
                },
                model: Some(ModelRef {
                    provider: "warm".into(),
                    model: ModelId("warm/claude".into()),
                }),
                usage: Some(Usage {
                    input: 5500,
                    output: 20,
                    cache_read: 0,
                    cache_write: 500,
                    ..Default::default()
                }),
                stop_reason: Some(StopReason::EndTurn),
                reasoning: None,
                details: None,
            },
            &CancellationToken::new(),
        )
        .unwrap();
    drop(store);
    let old_ts = tiechui_session::now_ms().saturating_sub(600_000);
    let rewritten: String = std::fs::read_to_string(&path)
        .unwrap()
        .lines()
        .enumerate()
        .map(|(i, line)| {
            if i == 0 {
                line.to_owned()
            } else {
                let mut v: serde_json::Value = serde_json::from_str(line).unwrap();
                v["timestamp"] = json!(old_ts);
                v.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    std::fs::write(&path, rewritten).unwrap();

    let reopened = SessionStore::open(&path, &CancellationToken::new()).unwrap();
    let (tx, mut rx_reopen) = mpsc::unbounded_channel();
    let provider = Arc::new(WarmCacheProvider {
        scripts: Mutex::new(vec![answer("## Goal\nReopened cold checkpoint")].into()),
        requests: tx,
        ttl: Duration::from_secs(300),
        window: 10_000,
    });
    let (mut actor_reopen, _sub_r, _ev_r, _st_r) = SessionActor::new(
        reopened,
        SessionConfig {
            compaction: cold_cfg,
            session: Default::default(),
            model: ModelRef {
                provider: "warm".into(),
                model: ModelId("warm/claude".into()),
            },
            thinking: None,
            providers: BTreeMap::from([("warm".into(), provider as Arc<dyn ModelProvider>)]),
            registry: Registry::default(),
            retry: Arc::new(BoundedRetry {
                max_retries: 0,
                ..Default::default()
            }),
            interactions: None,
            epoch: SessionEpoch(0),
            short_cache: false,
        },
        actors::ActorOverrides::default(),
        CancellationToken::new(),
    );
    assert!(actor_reopen.is_cache_cold(Instant::now()));
    append_user_turn(&mut actor_reopen, "resumed prompt").await;
    actor_reopen.auto_compact(false).await.unwrap();
    let reopen_req = rx_reopen
        .try_recv()
        .expect("expected reopened cold compaction request");
    assert!(reopen_req.disable_cache);
}

struct FoldBarrierProjector;
#[async_trait]
impl tiechui_plugin_api::RequestProjection for FoldBarrierProjector {
    fn fold(
        &self,
        kind: &str,
        _data: &serde_json::Value,
    ) -> Option<tiechui_plugin_api::ContextFold> {
        (kind == "context.fold_barrier").then_some(tiechui_plugin_api::ContextFold {
            before: 1000,
            after: 100,
            prefix: 1,
            forced: false,
        })
    }

    async fn project(
        &self,
        _ctx: tiechui_plugin_api::ProjectionContext,
        _: CancellationToken,
    ) -> Result<Option<tiechui_plugin_api::ProjectedRequest>, ToolError> {
        Ok(None)
    }
}

struct ThinkingPreservingWarmProvider {
    scripts: Mutex<VecDeque<Script>>,
    requests: mpsc::UnboundedSender<ModelRequest>,
}

#[async_trait]
impl ModelProvider for ThinkingPreservingWarmProvider {
    fn capabilities(&self, _: &ModelId) -> tiechui_model::ModelCapabilities {
        tiechui_model::ModelCapabilities {
            context_window: 10_000,
            max_output: 2_000,
            reasoning: true,
            images: false,
        }
    }

    fn thinking_levels(&self, _: &ModelId) -> Vec<Option<ReasoningLevel>> {
        vec![None, Some(ReasoningLevel::Low), Some(ReasoningLevel::High)]
    }

    fn prompt_cache_ttl(&self, _: &ModelId, _: bool) -> Option<Duration> {
        Some(Duration::from_secs(300))
    }

    fn warm_cache_preserves_thinking(&self, _: &ModelId) -> bool {
        true
    }

    async fn stream(
        &self,
        request: ModelRequest,
        _: CancellationToken,
    ) -> Result<BoxStream<'static, Result<StreamEvent, ProviderError>>, ProviderError> {
        script_stream(&self.scripts, &self.requests, request)
    }
}

#[tokio::test]
async fn warm_summary_handles_uncached_projection_fold_barriers_ambiguous_errors_and_thinking() {
    let compaction = CompactionConfig {
        enabled: true,
        reserve_tokens: 1000,
        keep_recent_tokens: 10,
        ..Default::default()
    };

    let (_r1, mut uncached_proj, _s1, mut rx1) = warm_actor(
        vec![
            cached_answer("first answer", 40, 200),
            cached_answer("second answer", 40, 220),
            answer("## Goal\nSerialized fallback on projection cache miss"),
        ],
        compaction.clone(),
        Some(ReasoningLevel::High),
        Duration::from_secs(300),
        10_000,
        |r| r.register_projection(Arc::new(FoldBarrierProjector)),
    )
    .await;
    append_user_turn(&mut uncached_proj, &"first detail ".repeat(20)).await;
    let _ = run_main_step(&mut uncached_proj, &mut rx1).await;
    append_user_turn(&mut uncached_proj, &"second detail ".repeat(20)).await;
    let _ = run_main_step(&mut uncached_proj, &mut rx1).await;
    uncached_proj.cached_projection = None;
    assert!(
        uncached_proj
            .compact(CompactionReason::Manual, None, false)
            .await
            .unwrap()
            .is_compacted()
    );
    let fallback_miss = rx1.recv().await.unwrap();
    assert!(fallback_miss.disable_cache && fallback_miss.tools.is_empty());

    let (_r2, mut barrier_actor, _s2, mut rx2) = warm_actor(
        vec![
            cached_answer("first answer", 40, 200),
            cached_answer("second answer", 40, 220),
            answer("## Goal\nSerialized fallback on fold barrier"),
        ],
        compaction.clone(),
        None,
        Duration::from_secs(300),
        10_000,
        |r| r.register_projection(Arc::new(FoldBarrierProjector)),
    )
    .await;
    append_user_turn(&mut barrier_actor, &"first detail ".repeat(20)).await;
    let _ = run_main_step(&mut barrier_actor, &mut rx2).await;
    barrier_actor
        .append(EntryKind::Custom {
            kind: "context.fold_barrier".into(),
            data: json!({}),
        })
        .await
        .unwrap();
    append_user_turn(&mut barrier_actor, &"second detail ".repeat(20)).await;
    let _ = run_main_step(&mut barrier_actor, &mut rx2).await;
    assert!(
        barrier_actor
            .compact(CompactionReason::Manual, None, false)
            .await
            .unwrap()
            .is_compacted()
    );
    let fallback_barrier = rx2.recv().await.unwrap();
    assert!(fallback_barrier.disable_cache && fallback_barrier.tools.is_empty());

    let root = tempfile::tempdir().unwrap();
    let store = SessionStore::create(
        &root.path().join("home"),
        root.path(),
        &CancellationToken::new(),
    )
    .unwrap();
    let (tx, mut rx3) = mpsc::unbounded_channel();
    let provider: Arc<dyn ModelProvider> = Arc::new(ThinkingPreservingWarmProvider {
        scripts: Mutex::new(
            vec![
                cached_answer("first answer", 40, 200),
                cached_answer("second answer", 40, 220),
                Script::error(ErrorKind::AmbiguousRequest),
                answer("## Goal\nSerialized after ambiguous 400"),
            ]
            .into(),
        ),
        requests: tx,
    });
    let (mut anth_actor, _s3, _e3, _st3) = SessionActor::new(
        store,
        SessionConfig {
            compaction,
            session: Default::default(),
            model: ModelRef {
                provider: "anth".into(),
                model: ModelId("anth/claude".into()),
            },
            thinking: Some(ReasoningLevel::High),
            providers: BTreeMap::from([("anth".into(), provider)]),
            registry: Registry::default(),
            retry: Arc::new(BoundedRetry {
                max_retries: 2,
                ..Default::default()
            }),
            interactions: None,
            epoch: SessionEpoch(0),
            short_cache: false,
        },
        actors::ActorOverrides::default(),
        CancellationToken::new(),
    );
    append_user_turn(&mut anth_actor, &"first detail ".repeat(20)).await;
    let _ = run_main_step(&mut anth_actor, &mut rx3).await;
    append_user_turn(&mut anth_actor, &"second detail ".repeat(20)).await;
    let _ = run_main_step(&mut anth_actor, &mut rx3).await;
    assert!(
        anth_actor
            .compact(CompactionReason::Manual, None, false)
            .await
            .unwrap()
            .is_compacted()
    );
    let warm_anth_req = rx3.recv().await.unwrap();
    assert!(warm_anth_req.forbid_tools && !warm_anth_req.disable_cache);
    assert_eq!(warm_anth_req.reasoning, Some(ReasoningLevel::Low));
    let ambiguous_fallback = rx3.recv().await.unwrap();
    assert!(ambiguous_fallback.disable_cache && !ambiguous_fallback.forbid_tools);
}

#[tokio::test]
async fn reopened_usage_anchor_validates_prefix_and_cross_model_switch_tracks_cold_and_stale() {
    let (_root, mut actor, _sub, mut rx) = warm_actor(
        vec![
            cached_answer("a1", 5000, 400),
            cached_answer("b1", 4000, 300),
        ],
        CompactionConfig::default(),
        None,
        Duration::from_secs(300),
        20_000,
        |_| {},
    )
    .await;
    let model_a = actor.model.clone();
    let model_b = ModelRef {
        provider: "warm".into(),
        model: ModelId("warm/other".into()),
    };
    append_user_turn(&mut actor, "short question").await;
    let _ = run_main_step(&mut actor, &mut rx).await;
    let path = actor.store.as_ref().unwrap().path().to_owned();

    let same_tokens = actor.context_tokens(false).await.unwrap();
    assert!(same_tokens >= 5400);

    actor.usage_prefixes.clear();
    let reopened_same_tokens = actor.context_tokens(false).await.unwrap();
    assert_eq!(reopened_same_tokens, same_tokens);

    actor.system = "changed system prompt after reopen with extra MCP instructions".into();
    let reopened_changed_tokens = actor.context_tokens(false).await.unwrap();
    assert!(
        reopened_changed_tokens < 1000,
        "stale usage anchor must be rejected when prefix changes: {reopened_changed_tokens}"
    );
    actor.system = "stable system prompt".into();

    let now = Instant::now();
    assert!(actor.is_cache_warm(now));
    assert!(!actor.is_cache_cold(now));

    actor.model = model_b.clone();
    assert!(
        actor.is_cache_cold(now),
        "switching A -> B must report cold for model B with A's history"
    );
    assert!(!actor.is_cache_warm(now));

    append_user_turn(&mut actor, "question for B").await;
    let _ = run_main_step(&mut actor, &mut rx).await;
    assert!(actor.is_cache_warm(Instant::now()));

    actor.model = model_a;
    assert!(
        !actor.is_cache_warm(Instant::now()),
        "switching A -> B -> A after B responded must not report stale A as warm"
    );
    assert!(actor.is_cache_cold(Instant::now()));
    let _ = path;
}

#[tokio::test]
async fn warm_summary_applies_cached_media_verdicts_and_stops_on_terminal_rejection() {
    let compaction = CompactionConfig {
        enabled: true,
        reserve_tokens: 1000,
        keep_recent_tokens: 10,
        ..Default::default()
    };

    // 1. Warm summary applies cached bad-image verdict on its outbound copy while leaving parent store intact.
    let (_root, mut actor, _sub, mut rx) = warm_actor(
        vec![
            cached_answer("first answer", 40, 200),
            cached_answer("second answer", 40, 220),
            answer("## Goal\nWarm summary without bad image"),
        ],
        compaction.clone(),
        None,
        Duration::from_secs(300),
        20_000,
        |_| {},
    )
    .await;
    actor.media_cache = Arc::new(media_retry::RejectedMediaCache::new(16));
    let model = actor.model.clone();
    actor.media_cache.record_rejected(
        &model,
        media_retry::image_fingerprint("image/png", "KNOWN_BAD_WARM_IMG"),
        "invalid or unreadable image data".into(),
    );

    append_user_parts(
        &mut actor,
        vec![
            text_content("inspect image ".repeat(20)),
            Content::Image {
                mime_type: "image/png".into(),
                data: "KNOWN_BAD_WARM_IMG".into(),
            },
        ],
    )
    .await;
    let _ = run_main_step(&mut actor, &mut rx).await;
    append_user_turn(&mut actor, &"second detail ".repeat(20)).await;
    let _ = run_main_step(&mut actor, &mut rx).await;

    assert!(
        actor
            .compact(CompactionReason::Manual, None, false)
            .await
            .unwrap()
            .is_compacted()
    );
    let warm_req = rx.recv().await.unwrap();
    assert!(!warm_req.disable_cache, "expected warm summary request");
    let warm_json = serde_json::to_string(&warm_req.messages).unwrap();
    assert!(
        !warm_json.contains("KNOWN_BAD_WARM_IMG"),
        "warm summary must omit cached-rejected image: {warm_json}"
    );
    assert!(warm_json.contains("previously rejected by provider"));
    let disk = std::fs::read_to_string(actor.store.as_ref().unwrap().path()).unwrap();
    assert!(
        disk.contains("KNOWN_BAD_WARM_IMG"),
        "parent store must preserve original image"
    );

    // 2. Warm summary hitting a terminal rejection ends compaction immediately without cold fallback.
    let terminal_err =
        ProviderError::new(ErrorKind::InvalidRequest, "Project spend limit exceeded")
            .with_terminal_rejection(tiechui_providers::TerminalRejection::SpendLimit);
    let (_root2, mut actor2, _sub2, mut rx2) = warm_actor(
        vec![
            cached_answer("first answer", 40, 200),
            cached_answer("second answer", 40, 220),
            Script {
                error: Some(terminal_err),
                steps: VecDeque::new(),
            },
        ],
        compaction,
        None,
        Duration::from_secs(300),
        20_000,
        |_| {},
    )
    .await;
    append_user_turn(&mut actor2, &"first detail ".repeat(20)).await;
    let _ = run_main_step(&mut actor2, &mut rx2).await;
    append_user_turn(&mut actor2, &"second detail ".repeat(20)).await;
    let _ = run_main_step(&mut actor2, &mut rx2).await;

    let outcome = actor2
        .compact(CompactionReason::Manual, None, false)
        .await
        .unwrap();
    assert!(
        !outcome.is_compacted(),
        "terminal rejection must fail compaction instead of falling back to cold summary"
    );
    let warm_failed_req = rx2.recv().await.unwrap();
    assert!(!warm_failed_req.disable_cache);
    assert!(
        rx2.try_recv().is_err(),
        "terminal rejection in warm summary must not issue a cold-summary request"
    );
}

fn gated_answer(text: &str, gate: oneshot::Receiver<()>) -> Script {
    let mut script = answer(text);
    script.steps.push_front(Step::Wait(gate));
    script
}

#[tokio::test]
async fn manual_compaction_cannot_accept_a_queued_message_as_a_steer() {
    let (release, gate) = oneshot::channel();
    let mut h = harness(
        vec![
            answer("first"),
            answer("second"),
            gated_answer("summary", gate),
        ],
        false,
        |_| {},
    )
    .await;
    conversation(&mut h).await;
    h.send(Op::Compact { instructions: None }).await;
    h.request().await;
    h.send(Op::SetQueuePaused { paused: true }).await;
    h.input("A", InputDelivery::FollowUp).await;
    let event = h
        .until(|e| matches!(e, EventKind::QueueUpdated { follow_up, .. } if follow_up.len() == 1))
        .await;
    let EventKind::QueueUpdated { ref follow_up, .. } = event.event else {
        unreachable!()
    };
    let receipt = h
        .handle
        .state
        .register_receipt(SubmissionId((h.next + 1).to_string()))
        .unwrap();
    h.send(Op::SendQueuedNow {
        message_id: follow_up[0].message_id.clone(),
    })
    .await;
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), receipt.recv())
            .await
            .unwrap(),
        SubmissionReceipt::QueueRejected(QueueError::CannotSteer)
    );
    release.send(()).unwrap();
    h.end(TurnStatus::Completed).await;
    let (view, _) = h.handle.state.resync();
    assert!(view.snapshot().iter().any(|e| e.event == event.event));
    h.stop().await;
}

#[tokio::test]
async fn steer_during_turn_start_auto_compaction_reaches_first_request() {
    let (release, gate) = oneshot::channel();
    let mut h = Harness::with_compaction(
        vec![
            answer("first"),
            gated_answer("TURN_START_SUMMARY", gate),
            answer("done-with-steer"),
        ],
        Arc::new(BoundedRetry::default()),
        json!({"type":"object"}),
        |_| {},
        CompactionConfig {
            enabled: true,
            reserve_tokens: 9700,
            keep_recent_tokens: 10,
            ..Default::default()
        },
    )
    .await;
    h.input(&"old ".repeat(150), InputDelivery::FollowUp).await;
    h.request().await;
    h.end(TurnStatus::Completed).await;

    h.input(&"recent ".repeat(150), InputDelivery::FollowUp)
        .await;
    h.until(|e| matches!(e, EventKind::CompactionStarted { .. }))
        .await;
    let _compact_req = h.request().await;
    h.input("turn-start steer", InputDelivery::Steer).await;
    h.until(|e| matches!(e, EventKind::QueueUpdated { steering, .. } if steering.len() == 1))
        .await;
    release.send(()).unwrap();

    let next_req = h.request().await;
    assert!(
        users(&next_req).contains(&"turn-start steer".to_string()),
        "steer queued during turn-start compaction must arrive in the first post-compaction request: {:?}",
        users(&next_req)
    );
    h.end(TurnStatus::Completed).await;
    h.stop().await;
}

#[tokio::test]
async fn steer_during_overflow_compaction_reaches_retry_request() {
    let (release, gate) = oneshot::channel();
    let mut h = Harness::with_compaction(
        vec![
            answer("first"),
            answer("second"),
            Script::error(ErrorKind::ContextOverflow),
            gated_answer("OVERFLOW_SUMMARY", gate),
            answer("done-after-overflow"),
        ],
        Arc::new(BoundedRetry::default()),
        json!({"type":"object"}),
        |_| {},
        CompactionConfig {
            enabled: true,
            reserve_tokens: 100,
            keep_recent_tokens: 10,
            ..Default::default()
        },
    )
    .await;
    conversation(&mut h).await;

    h.input("trigger overflow", InputDelivery::FollowUp).await;
    h.request().await;
    let compact_req = h.request().await;
    assert!(compact_req.tools.is_empty());
    h.until(|e| {
        matches!(
            e,
            EventKind::CompactionStarted {
                reason: CompactionReason::Overflow
            }
        )
    })
    .await;
    h.input("overflow steer", InputDelivery::Steer).await;
    h.until(|e| matches!(e, EventKind::QueueUpdated { steering, .. } if steering.len() == 1))
        .await;
    release.send(()).unwrap();

    let retry_req = h.request().await;
    assert!(
        users(&retry_req).contains(&"overflow steer".to_string()),
        "steer queued during overflow compaction must arrive in the retry request: {:?}",
        users(&retry_req)
    );
    h.end(TurnStatus::Completed).await;
    h.stop().await;
}

#[tokio::test]
async fn steer_during_post_tools_auto_compaction_reaches_next_request() {
    struct BigOutputTool;
    #[async_trait]
    impl Tool for BigOutputTool {
        fn spec(&self) -> &ToolSpec {
            static SPEC: std::sync::OnceLock<ToolSpec> = std::sync::OnceLock::new();
            SPEC.get_or_init(|| ToolSpec {
                name: "big_tool".into(),
                description: "returns a large payload".into(),
                input_schema: json!({"type":"object"}),
            })
        }
        fn concurrency(&self, _: &serde_json::Value) -> tiechui_plugin_api::Concurrency {
            tiechui_plugin_api::Concurrency::Exclusive
        }
        async fn run(
            &self,
            _: tiechui_model::ToolCall,
            _: tiechui_plugin_api::ToolContext,
        ) -> Result<tiechui_plugin_api::ToolOutput, tiechui_plugin_api::ToolError> {
            Ok(tiechui_plugin_api::ToolOutput::text("payload ".repeat(250)))
        }
    }

    let big_call = Content::ToolCall(tiechui_model::ToolCall {
        id: "big-1".into(),
        name: "big_tool".into(),
        arguments: json!({}),
        opaque: None,
    });
    let (release, gate) = oneshot::channel();
    let mut h = Harness::with_compaction(
        vec![
            answer("first"),
            reply(vec![big_call]),
            gated_answer("POST_TOOLS_SUMMARY", gate),
            answer("TURN_PREFIX_SUMMARY"),
            answer("done-after-post-tools"),
        ],
        Arc::new(BoundedRetry::default()),
        json!({"type":"object"}),
        |registry| {
            registry.register_tool(Arc::new(BigOutputTool)).unwrap();
        },
        CompactionConfig {
            enabled: true,
            reserve_tokens: 9700,
            keep_recent_tokens: 10,
            ..Default::default()
        },
    )
    .await;
    h.input(&"old ".repeat(100), InputDelivery::FollowUp).await;
    h.request().await;
    h.end(TurnStatus::Completed).await;

    h.input("run big tool", InputDelivery::FollowUp).await;
    h.request().await;
    h.until(|e| matches!(e, EventKind::CompactionStarted { .. }))
        .await;
    let _compact_req = h.request().await;
    h.input("post-tools steer", InputDelivery::Steer).await;
    h.until(|e| matches!(e, EventKind::QueueUpdated { steering, .. } if steering.len() == 1))
        .await;
    release.send(()).unwrap();
    let _turn_prefix_req = h.request().await;

    let next_req = h.request().await;
    assert!(
        users(&next_req).contains(&"post-tools steer".to_string()),
        "steer queued during post-tools compaction must arrive in the next request: {:?}",
        users(&next_req)
    );
    h.end(TurnStatus::Completed).await;
    h.stop().await;
}
