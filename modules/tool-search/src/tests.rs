#![allow(clippy::unwrap_used)]

use super::*;
use std::sync::Mutex;
use tiechui_plugin_api::{
    CancellationToken, ToolInvoker,
    protocol::{SessionEpoch, ThreadId, TurnId},
    tools::{ExecutionScope, ToolSource, ToolUpdate},
};

struct FixtureTool {
    spec: ToolSpec,
    source: String,
    deferred: bool,
}
#[async_trait]
impl Tool for FixtureTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }
    fn source(&self) -> Option<String> {
        Some(self.source.clone())
    }
    fn deferrable(&self) -> bool {
        self.deferred
    }
    fn concurrency(&self, _: &Value) -> Concurrency {
        Concurrency::Exclusive
    }
    async fn run(&self, _: ToolCall, _: ToolContext) -> Result<ToolOutput, ToolError> {
        unreachable!()
    }
}

fn fixture(name: &str, source: &str, description: &str) -> Arc<dyn Tool> {
    Arc::new(FixtureTool {
        spec: ToolSpec {
            name: name.into(),
            description: description.into(),
            input_schema: json!({"type":"object","properties":{"pullNumber":{"type":"integer","description":"Issue identifier"}}}),
        },
        source: source.into(),
        deferred: name != "read",
    })
}
fn registry() -> Registry {
    let mut registry =
        Registry::from_modules(&[&ToolSearchModule], &ModuleConfig::default()).unwrap();
    for tool in [
        fixture(
            "mcp__github__addComment",
            "MCP server: github",
            "Add a comment to a pull request. 合并请求评论",
        ),
        fixture(
            "mcp__linear__get_issue",
            "MCP server: linear",
            "Read issue details.",
        ),
        fixture("read", "Built-in", "Read a file."),
    ] {
        registry.register_tool(tool).unwrap();
    }
    registry
}
fn present(
    registry: &Registry,
    window: u64,
    estimate_tools: fn(&[ToolSpec]) -> u64,
) -> Vec<ToolSpec> {
    registry
        .presentation()
        .unwrap()
        .present(PresentationContext {
            tools: registry.tools().callable(),
            window,
            estimate_tools,
        })
}
fn context() -> ToolContext {
    ToolContext {
        invoker: None,
        branch: Default::default(),
        parent_session: None,
        cwd: ".".into(),
        cancel: CancellationToken::new(),
        updates: Arc::new(|_| {}),
        append_entry: Arc::new(|_| panic!("discovery must not persist entries")),
        epoch: SessionEpoch(7),
        scope: ExecutionScope {
            thread_id: ThreadId("test".into()),
            turn_id: TurnId("turn".into()),
        },
        origin: Default::default(),
    }
}
fn call(name: &str, arguments: Value) -> ToolCall {
    ToolCall {
        id: "parent".into(),
        name: name.into(),
        arguments,
        opaque: None,
    }
}
async fn search(registry: &Registry, arguments: Value) -> ToolOutput {
    registry
        .tools()
        .get("tool_search")
        .unwrap()
        .run(call("tool_search", arguments), context())
        .await
        .unwrap()
}
fn text(output: &ToolOutput) -> String {
    output
        .content
        .iter()
        .filter_map(|content| {
            if let Content::Text { text, .. } = content {
                Some(text.as_str())
            } else {
                None
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn threshold_preserves_direct_definitions_and_unknown_window_uses_twenty_thousand() {
    let mut registry = registry();
    let direct: Vec<_> = registry
        .tools()
        .specs()
        .into_iter()
        .filter(|tool| !matches!(tool.name.as_str(), "call_tool" | "tool_search"))
        .collect();
    assert_eq!(present(&registry, 1000, |_| 100), direct);
    assert_eq!(present(&registry, 0, |_| 20_000), direct);
    for tools in [
        present(&registry, 1000, |_| 101),
        present(&registry, 0, |_| 20_001),
    ] {
        assert_eq!(
            tools
                .iter()
                .map(|tool| tool.name.as_str())
                .collect::<Vec<_>>(),
            ["read", "tool_search", "call_tool"]
        );
    }
    assert!(registry.tools().get("mcp__github__addComment").is_some());
    registry.restrict_tools(vec!["mcp__github__addComment".into()]);
    assert_eq!(present(&registry, 1, |_| 1), registry.tools().specs());
}

#[test]
fn catalog_groups_and_sorts_names_and_falls_back_to_counts() {
    let mut registry = registry();
    registry
        .register_tool(fixture("mcp__github__aaa", "MCP server: github", "First"))
        .unwrap();
    let tools = present(&registry, 1, |_| 1);
    assert!(tools[1].description.ends_with("Available through call_tool (3 tools):\nMCP server: github — mcp__github__aaa, mcp__github__addComment\nMCP server: linear — mcp__linear__get_issue"));
    for index in 0..1000 {
        registry
            .register_tool(fixture(
                &format!("mcp__github__tool_{index:04}"),
                "MCP server: github",
                "Fixture",
            ))
            .unwrap();
    }
    let tools = present(&registry, 1, |_| 1);
    assert!(tools[1].description.ends_with("MCP server: github — 1002 tools\nMCP server: linear — 1 tools\nUse query to search these tools."));
    assert!(!tools[1].description.contains("tool_0000"));
}

#[tokio::test]
async fn exact_search_returns_full_definitions_and_separate_missing_and_direct_names() {
    let registry = registry();
    let tools = present(&registry, 1, |_| 1);
    let output = search(
        &registry,
        json!({"names":["mcp__github__addComment", "missing", "read"]}),
    )
    .await;
    assert_eq!(
        output.details,
        Some(
            json!({"found":["mcp__github__addComment"], "visible":["read"], "not_found":["missing"]})
        )
    );
    let spec = registry
        .tools()
        .get("mcp__github__addComment")
        .unwrap()
        .spec()
        .clone();
    assert_eq!(
        text(&output),
        format!(
            "1 tool found; call it with call_tool.\n\nmcp__github__addComment (MCP server: github)\n{}\n{}\n\nNot found: missing\n\nIn your tool list, call directly: read",
            spec.description, spec.input_schema
        )
    );
    assert_eq!(tools, present(&registry, 1, |_| 1));
    eprintln!(
        "tool_search description:\n{}\ncall_tool description:\n{}\nSearch sample:\n{}",
        tools[1].description,
        tools[2].description,
        text(&output)
    );
}

#[tokio::test]
async fn bm25_matches_english_cjk_camel_case_prefix_and_parameter_names_stably() {
    let mut registry = registry();
    registry
        .register_tool(fixture(
            "mcp__github__a_tie",
            "MCP server: github",
            "tie marker",
        ))
        .unwrap();
    registry
        .register_tool(fixture(
            "mcp__github__b_tie",
            "MCP server: github",
            "tie marker",
        ))
        .unwrap();
    present(&registry, 1, |_| 1);
    for query in [
        "comment",
        "合并请求 评论",
        "addComm",
        "mcp__github__addComment",
    ] {
        let output = search(&registry, json!({"query":query})).await;
        assert_eq!(
            output.details.as_ref().unwrap()["found"][0],
            "mcp__github__addComment",
            "{query}"
        );
    }
    for query in ["pullNumber", "identifier"] {
        let output = search(&registry, json!({"query":query})).await;
        assert!(
            output.details.unwrap()["found"]
                .as_array()
                .unwrap()
                .contains(&json!("mcp__github__addComment"))
        );
    }
    let output = search(&registry, json!({"query":"tie marker", "limit":2})).await;
    assert_eq!(
        output.details.unwrap()["found"],
        json!(["mcp__github__a_tie", "mcp__github__b_tie"])
    );
    let output = search(&registry, json!({"query":"no_such_word"})).await;
    assert!(text(&output).contains("No matching tools. Check the list"));
}

#[tokio::test]
async fn query_matching_visible_direct_tool_reports_call_directly_instead_of_no_matching_tools() {
    let mut registry = registry();
    registry
        .register_tool(Arc::new(FixtureTool {
            spec: ToolSpec {
                name: "bash".into(),
                description: "Execute shell commands.".into(),
                input_schema: json!({"type":"object","properties":{"command":{"type":"string"}}}),
            },
            source: "Built-in".into(),
            deferred: false,
        }))
        .unwrap();
    present(&registry, 1, |_| 1);
    let output = search(&registry, json!({"query":"bash"})).await;
    assert_eq!(
        output.details,
        Some(json!({"found":[], "visible":["bash"], "not_found":[]}))
    );
    let rendered = text(&output);
    assert!(!rendered.contains("No matching tools"));
    assert!(rendered.contains("In your tool list, call directly: bash"));

    let output = search(&registry, json!({"query":"read"})).await;
    assert_eq!(output.details.as_ref().unwrap()["visible"], json!(["read"]));
    assert!(text(&output).contains("In your tool list, call directly: read"));
}

#[tokio::test]
async fn state_is_local_to_registration_and_restrictions_apply_to_catalog() {
    let mut first = registry();
    let second = registry();
    present(&first, 1, |_| 1);
    present(&second, 1000, |_| 0);
    assert!(
        text(&search(&second, json!({"query":"comment"})).await)
            .starts_with("All tools are already")
    );
    assert!(text(&search(&first, json!({"query":"comment"})).await).starts_with("1 tool found"));
    first.restrict_tools(vec![
        "call_tool".into(),
        "tool_search".into(),
        "read".into(),
    ]);
    let tools = present(&first, 1, |specs| specs.len() as u64);
    assert_eq!(tools.len(), 1);
    assert!(first.tools().get("mcp__github__addComment").is_none());
    assert!(
        first
            .register_presentation(Arc::new(State::default()))
            .is_err()
    );
}

#[tokio::test]
async fn input_contract_and_generic_truncation() {
    let mut registry = registry();
    present(&registry, 1, |_| 1);
    let tool = registry.tools().get("tool_search").unwrap();
    for arguments in [
        json!({}),
        json!({"names":[]}),
        json!({"names":vec!["x";21]}),
        json!({"names":["x"],"query":"x"}),
        json!({"query":" "}),
        json!({"query":"中".repeat(513)}),
        json!({"query":"x","limit":0}),
        json!({"query":"x","limit":11}),
    ] {
        assert!(
            tool.run(call("tool_search", arguments), context())
                .await
                .is_err()
        );
    }
    registry
        .register_tool(fixture(
            "huge",
            "Fixture",
            &"complete description\n".repeat(4000),
        ))
        .unwrap();
    present(&registry, 1, |_| 1);
    let output = search(&registry, json!({"names":["huge"]})).await;
    let text = text(&output);
    assert!(text.contains("Full output:"));
    let path = text
        .rsplit_once("Full output: ")
        .unwrap()
        .1
        .trim_end_matches(']');
    let full = std::fs::read_to_string(path).unwrap();
    assert!(full.contains(&"complete description\n".repeat(4000)));
    std::fs::remove_file(path).unwrap();
}

struct Invoker {
    registry: Registry,
    calls: Mutex<Vec<ToolCall>>,
    output: ToolOutput,
}
#[async_trait]
impl ToolInvoker for Invoker {
    fn get(&self, name: &str) -> Option<Arc<dyn Tool>> {
        self.registry.tools().get(name)
    }
    async fn invoke(&self, call: ToolCall, ctx: ToolContext) -> ToolOutput {
        (ctx.updates)(ToolUpdate {
            call_id: call.id.clone(),
            epoch: ctx.epoch,
            output: self.output.clone(),
        });
        self.calls.lock().unwrap().push(call);
        if ctx.cancel.is_cancelled() {
            return failure("cancelled".into());
        }
        self.output.clone()
    }
}

#[tokio::test]
async fn delegated_call_preserves_fields_child_identity_updates_defaults_and_cancellation() {
    let output = ToolOutput {
        content: vec![Content::Text {
            text: "echo".into(),
            opaque: None,
        }],
        is_error: true,
        details: Some(json!({"fixture":true})),
        structured_content: Some(json!({"result":42})),
    };
    let invoker = Arc::new(Invoker {
        registry: registry(),
        calls: Mutex::new(vec![]),
        output: output.clone(),
    });
    let mut ctx = context();
    ctx.invoker = Some(invoker.clone());
    let updates = Arc::new(Mutex::new(vec![]));
    let recorded = updates.clone();
    ctx.updates = Arc::new(move |update| recorded.lock().unwrap().push(update));
    let tool = invoker.registry.tools().get("call_tool").unwrap();
    assert_eq!(tool.concurrency(&json!({})), Concurrency::Delegated);
    assert_eq!(
        tool.run(
            call("call_tool", json!({"name":"mcp__github__addComment"})),
            ctx.clone()
        )
        .await
        .unwrap(),
        output
    );
    assert_eq!(invoker.calls.lock().unwrap()[0].id, "parent.1");
    assert_eq!(invoker.calls.lock().unwrap()[0].arguments, json!({}));
    assert_eq!(updates.lock().unwrap()[0].call_id, "parent");
    assert_eq!(updates.lock().unwrap()[0].epoch, SessionEpoch(7));
    ctx.cancel.cancel();
    assert_eq!(
        text(
            &tool
                .run(
                    call("call_tool", json!({"name":"mcp__github__addComment"})),
                    ctx
                )
                .await
                .unwrap()
        ),
        "cancelled"
    );
    eprintln!("Call sample:\n{}", text(&output));
}

#[tokio::test]
async fn unknown_and_nondeferrable_targets_do_not_invoke() {
    let invoker = Arc::new(Invoker {
        registry: registry(),
        calls: Mutex::new(vec![]),
        output: ToolOutput::default(),
    });
    let mut ctx = context();
    ctx.invoker = Some(invoker.clone());
    for (name, message) in [
        (
            "missing",
            "Unknown tool missing; use tool_search to find tools.",
        ),
        ("read", "read is in your tool list; call it directly."),
        (
            "call_tool",
            "call_tool is in your tool list; call it directly.",
        ),
    ] {
        let output = CallTool(call_spec())
            .run(call("call_tool", json!({"name":name})), ctx.clone())
            .await
            .unwrap();
        assert!(output.is_error);
        assert_eq!(text(&output), message);
    }
    assert!(invoker.calls.lock().unwrap().is_empty());
}

struct DynamicSource(RwLock<Vec<Arc<dyn Tool>>>);

impl ToolSource for DynamicSource {
    fn tools(&self) -> Vec<Arc<dyn Tool>> {
        self.0.read().unwrap().clone()
    }
}

fn fixture_with_schema(
    name: &str,
    source: &str,
    description: &str,
    input_schema: Value,
    deferred: bool,
) -> Arc<dyn Tool> {
    Arc::new(FixtureTool {
        spec: ToolSpec {
            name: name.into(),
            description: description.into(),
            input_schema,
        },
        source: source.into(),
        deferred,
    })
}

fn default_tools() -> Vec<Arc<dyn Tool>> {
    vec![
        fixture(
            "mcp__github__addComment",
            "MCP server: github",
            "Add a comment to a pull request. 合并请求评论",
        ),
        fixture(
            "mcp__linear__get_issue",
            "MCP server: linear",
            "Read issue details.",
        ),
        fixture("read", "Built-in", "Read a file."),
    ]
}

fn dynamic_registry(tools: Vec<Arc<dyn Tool>>) -> (Registry, Arc<State>, Arc<DynamicSource>) {
    let mut registry = Registry::default();
    let state = Arc::new(State::default());
    ToolSearchModule::register_with_state(&mut registry, state.clone()).unwrap();
    let source = Arc::new(DynamicSource(RwLock::new(tools)));
    registry.register_tool_source(source.clone());
    (registry, state, source)
}

#[tokio::test]
async fn present_defers_index_build_and_reuses_cache_across_searches_and_identical_present() {
    let (registry, state, source) = dynamic_registry(default_tools());

    present(&registry, 1, |_| 1);
    assert_eq!(state.index_build_count(), 0);
    assert!(!state.has_cached_index());
    assert_eq!(state.snapshot_version(), 1);

    present(&registry, 1, |_| 1);
    assert_eq!(state.index_build_count(), 0);
    assert!(!state.has_cached_index());
    assert_eq!(state.snapshot_version(), 1);

    let exact = search(&registry, json!({"names": ["mcp__github__addComment"]})).await;
    assert_eq!(
        exact.details.as_ref().unwrap()["found"],
        json!(["mcp__github__addComment"])
    );
    assert_eq!(state.index_build_count(), 0);
    assert!(!state.has_cached_index());

    let first = search(&registry, json!({"query": "comment"})).await;
    assert_eq!(
        first.details.as_ref().unwrap()["found"][0],
        "mcp__github__addComment"
    );
    assert_eq!(state.index_build_count(), 1);
    assert!(state.has_cached_index());

    let second = search(&registry, json!({"query": "issue"})).await;
    assert_eq!(
        second.details.as_ref().unwrap()["found"][0],
        "mcp__linear__get_issue"
    );
    assert_eq!(state.index_build_count(), 1);

    present(&registry, 1, |_| 1);
    assert_eq!(state.snapshot_version(), 1);
    assert!(state.has_cached_index());
    assert_eq!(state.index_build_count(), 1);

    *source.0.write().unwrap() = default_tools();
    present(&registry, 1, |_| 1);
    assert_eq!(state.snapshot_version(), 1);
    assert!(state.has_cached_index());
    assert_eq!(state.index_build_count(), 1);

    let third = search(&registry, json!({"query": "合并请求 评论"})).await;
    assert_eq!(
        third.details.as_ref().unwrap()["found"][0],
        "mcp__github__addComment"
    );
    assert_eq!(state.index_build_count(), 1);
}

#[tokio::test]
async fn catalog_changes_invalidate_lazily_and_rebuild_on_next_search() {
    let (registry, state, source) = dynamic_registry(default_tools());

    present(&registry, 1, |_| 1);
    let initial = search(&registry, json!({"query": "comment"})).await;
    assert_eq!(
        initial.details.as_ref().unwrap()["found"][0],
        "mcp__github__addComment"
    );
    assert_eq!(state.index_build_count(), 1);
    assert_eq!(state.snapshot_version(), 1);

    source.0.write().unwrap().push(fixture(
        "mcp__slack__post_message",
        "MCP server: slack",
        "Send a message to a Slack channel.",
    ));
    present(&registry, 1, |_| 1);
    assert_eq!(state.index_build_count(), 1);
    assert!(!state.has_cached_index());
    assert_eq!(state.snapshot_version(), 2);

    let added = search(&registry, json!({"query": "slack channel"})).await;
    assert_eq!(
        added.details.as_ref().unwrap()["found"][0],
        "mcp__slack__post_message"
    );
    assert_eq!(state.index_build_count(), 2);
    assert!(state.has_cached_index());

    {
        let mut tools = source.0.write().unwrap();
        tools[1] = fixture(
            "mcp__linear__get_issue",
            "MCP server: linear",
            "Inspect billing invoice details.",
        );
    }
    present(&registry, 1, |_| 1);
    assert_eq!(state.index_build_count(), 2);
    assert!(!state.has_cached_index());
    assert_eq!(state.snapshot_version(), 3);

    let modified_desc = search(&registry, json!({"query": "billing invoice"})).await;
    assert_eq!(
        modified_desc.details.as_ref().unwrap()["found"][0],
        "mcp__linear__get_issue"
    );
    assert_eq!(state.index_build_count(), 3);

    {
        let mut tools = source.0.write().unwrap();
        tools[0] = fixture_with_schema(
            "mcp__github__addComment",
            "MCP server: github",
            "Add a comment to a pull request. 合并请求评论",
            json!({
                "type": "object",
                "properties": {
                    "reviewerHandle": {"type": "string", "description": "Assigned reviewer"}
                }
            }),
            true,
        );
    }
    present(&registry, 1, |_| 1);
    assert_eq!(state.index_build_count(), 3);
    assert!(!state.has_cached_index());
    assert_eq!(state.snapshot_version(), 4);

    let modified_params = search(&registry, json!({"query": "reviewerHandle"})).await;
    assert_eq!(
        modified_params.details.as_ref().unwrap()["found"][0],
        "mcp__github__addComment"
    );
    assert_eq!(state.index_build_count(), 4);

    {
        let mut tools = source.0.write().unwrap();
        tools[3] = fixture(
            "mcp__slack__send_note",
            "MCP server: slack",
            "Send a message to a Slack channel.",
        );
    }
    present(&registry, 1, |_| 1);
    assert_eq!(state.index_build_count(), 4);
    assert!(!state.has_cached_index());
    assert_eq!(state.snapshot_version(), 5);

    let renamed = search(&registry, json!({"query": "send_note"})).await;
    assert_eq!(
        renamed.details.as_ref().unwrap()["found"][0],
        "mcp__slack__send_note"
    );
    assert_eq!(state.index_build_count(), 5);

    source.0.write().unwrap().pop();
    present(&registry, 1, |_| 1);
    assert_eq!(state.index_build_count(), 5);
    assert!(!state.has_cached_index());
    assert_eq!(state.snapshot_version(), 6);

    let removed = search(&registry, json!({"query": "slack"})).await;
    assert_eq!(removed.details.as_ref().unwrap()["found"], json!([]));
    assert_eq!(state.index_build_count(), 6);

    {
        let mut tools = source.0.write().unwrap();
        tools[2] = fixture("read", "Built-in", "Inspect filesystem paths.");
    }
    present(&registry, 1, |_| 1);
    assert_eq!(state.index_build_count(), 6);
    assert!(!state.has_cached_index());
    assert_eq!(state.snapshot_version(), 7);

    let modified_direct = search(&registry, json!({"query": "filesystem"})).await;
    assert_eq!(
        modified_direct.details.as_ref().unwrap()["visible"],
        json!(["read"])
    );
    assert_eq!(state.index_build_count(), 7);
}

#[tokio::test]
async fn order_change_in_presentation_invalidates_cached_index() {
    let state = Arc::new(State::default());
    let tool_search_tool: Arc<dyn Tool> = Arc::new(SearchTool {
        spec: search_spec(),
        state: state.clone(),
    });
    let call_tool: Arc<dyn Tool> = Arc::new(CallTool(call_spec()));
    let a = fixture("mcp__a__alpha", "MCP", "Alpha operation");
    let b = fixture("mcp__b__beta", "MCP", "Beta operation");

    state.present(PresentationContext {
        tools: vec![
            a.clone(),
            b.clone(),
            tool_search_tool.clone(),
            call_tool.clone(),
        ],
        window: 1,
        estimate_tools: |_| 1,
    });
    let output = tool_search_tool
        .run(call("tool_search", json!({"query": "alpha"})), context())
        .await
        .unwrap();
    assert_eq!(
        output.details.as_ref().unwrap()["found"][0],
        "mcp__a__alpha"
    );
    assert_eq!(state.index_build_count(), 1);
    assert_eq!(state.snapshot_version(), 1);

    state.present(PresentationContext {
        tools: vec![b, a, tool_search_tool.clone(), call_tool],
        window: 1,
        estimate_tools: |_| 1,
    });
    assert_eq!(state.index_build_count(), 1);
    assert!(!state.has_cached_index());
    assert_eq!(state.snapshot_version(), 2);

    let output = tool_search_tool
        .run(call("tool_search", json!({"query": "beta"})), context())
        .await
        .unwrap();
    assert_eq!(output.details.as_ref().unwrap()["found"][0], "mcp__b__beta");
    assert_eq!(state.index_build_count(), 2);
}

#[tokio::test]
async fn disabled_presentation_and_cancelled_search_do_not_build_or_poison_cache() {
    let (registry, state, _source) = dynamic_registry(default_tools());

    present(&registry, 1000, |_| 100);
    let disabled = search(&registry, json!({"query": "comment"})).await;
    assert!(text(&disabled).starts_with("All tools are already"));
    assert_eq!(state.index_build_count(), 0);
    assert!(!state.has_cached_index());

    present(&registry, 1, |_| 1);
    let cancelled_ctx = context();
    cancelled_ctx.cancel.cancel();
    let err = registry
        .tools()
        .get("tool_search")
        .unwrap()
        .run(
            call("tool_search", json!({"query": "comment"})),
            cancelled_ctx,
        )
        .await;
    assert!(err.is_err());
    assert_eq!(state.index_build_count(), 0);
    assert!(!state.has_cached_index());

    let ok = search(&registry, json!({"query": "comment"})).await;
    assert_eq!(
        ok.details.as_ref().unwrap()["found"][0],
        "mcp__github__addComment"
    );
    assert_eq!(state.index_build_count(), 1);
    assert!(state.has_cached_index());

    present(&registry, 1000, |_| 100);
    present(&registry, 1, |_| 1);
    let reused = search(&registry, json!({"query": "issue"})).await;
    assert_eq!(
        reused.details.as_ref().unwrap()["found"][0],
        "mcp__linear__get_issue"
    );
    assert_eq!(state.index_build_count(), 1);
}

#[tokio::test]
async fn concurrent_first_searches_build_index_once() {
    let (registry, state, _source) = dynamic_registry(default_tools());
    present(&registry, 1, |_| 1);
    assert_eq!(state.index_build_count(), 0);

    let (r1, r2, r3) = tokio::join!(
        search(&registry, json!({"query": "comment"})),
        search(&registry, json!({"query": "issue"})),
        search(&registry, json!({"query": "addComm"})),
    );
    assert_eq!(
        r1.details.as_ref().unwrap()["found"][0],
        "mcp__github__addComment"
    );
    assert_eq!(
        r2.details.as_ref().unwrap()["found"][0],
        "mcp__linear__get_issue"
    );
    assert_eq!(
        r3.details.as_ref().unwrap()["found"][0],
        "mcp__github__addComment"
    );
    assert_eq!(state.index_build_count(), 1);
}

#[test]
fn inverted_index_matches_reference_bm25_semantics() {
    let specs = [
        ToolSpec {
            name: "z_add_address".into(),
            description: "entry".into(),
            input_schema: json!({"type": "object"}),
        },
        ToolSpec {
            name: "a_add_other".into(),
            description: "entry".into(),
            input_schema: json!({"type": "object"}),
        },
        ToolSpec {
            name: "add_admin".into(),
            description: "Store an entry for admins.".into(),
            input_schema: json!({
                "type": "object",
                "anyOf": [
                    {"properties": {"roleCode": {"type": "string", "description": "Permission tier"}}}
                ]
            }),
        },
        ToolSpec {
            name: "mcp__github__addComment".into(),
            description: "Add a comment to a pull request. 合并请求评论 查".into(),
            input_schema: json!({
                "type": "object",
                "properties": {"pullNumber": {"type": "integer", "description": "Issue identifier"}}
            }),
        },
        ToolSpec {
            name: "HTTPSRequest".into(),
            description: "Send outbound HTTPS call.".into(),
            input_schema: json!({"type": "object"}),
        },
        ToolSpec {
            name: "tie_a".into(),
            description: "common token".into(),
            input_schema: json!({"type": "object"}),
        },
        ToolSpec {
            name: "tie_b".into(),
            description: "common token".into(),
            input_schema: json!({"type": "object"}),
        },
    ];
    let refs: Vec<&ToolSpec> = specs.iter().collect();
    let cancel = CancellationToken::new();
    let index = search::Bm25Index::build(&refs, &cancel).unwrap();

    assert_eq!(
        index.search("add", 5, &cancel).unwrap()[..2],
        ["a_add_other", "z_add_address"]
    );
    assert_eq!(
        index
            .search("  MCP__GITHUB__ADDCOMMENT  ", 1, &cancel)
            .unwrap(),
        vec!["mcp__github__addComment"]
    );
    assert_eq!(
        index.search("https request", 1, &cancel).unwrap(),
        vec!["HTTPSRequest"]
    );
    assert_eq!(
        index.search("roleCode tier", 1, &cancel).unwrap(),
        vec!["add_admin"]
    );
    assert_eq!(
        index.search("查", 1, &cancel).unwrap(),
        vec!["mcp__github__addComment"]
    );
    assert_eq!(
        index.search("comment comment", 1, &cancel).unwrap(),
        vec!["mcp__github__addComment"]
    );
    assert_eq!(
        index.search("common token", 2, &cancel).unwrap(),
        vec!["tie_a", "tie_b"]
    );
    assert!(index.search("   ", 5, &cancel).unwrap().is_empty());
    assert!(index.search("common", 0, &cancel).unwrap().is_empty());
    let empty = search::Bm25Index::build(&[], &cancel).unwrap();
    assert!(empty.search("anything", 5, &cancel).unwrap().is_empty());

    let cancelled = CancellationToken::new();
    cancelled.cancel();
    assert!(search::Bm25Index::build(&refs, &cancelled).is_err());
    assert!(index.search("add", 5, &cancelled).is_err());
}

#[tokio::test]
async fn switching_spec_on_same_tool_arc_invalidates_cache_lazily_and_reindexes_from_snapshot() {
    struct SwitchingTool {
        specs: [ToolSpec; 2],
        active: AtomicUsize,
    }

    #[async_trait]
    impl Tool for SwitchingTool {
        fn spec(&self) -> &ToolSpec {
            &self.specs[self.active.load(Ordering::SeqCst)]
        }

        fn source(&self) -> Option<String> {
            Some("Plugin: switch".into())
        }

        fn deferrable(&self) -> bool {
            true
        }

        fn concurrency(&self, _: &Value) -> Concurrency {
            Concurrency::Exclusive
        }

        async fn run(&self, _: ToolCall, _: ToolContext) -> Result<ToolOutput, ToolError> {
            unreachable!()
        }
    }

    let switching = Arc::new(SwitchingTool {
        specs: [
            ToolSpec {
                name: "mcp__switch__action".into(),
                description: "Deploy alpha cluster".into(),
                input_schema: json!({"type":"object","properties":{"alphaRegion":{"type":"string"}}}),
            },
            ToolSpec {
                name: "mcp__switch__action".into(),
                description: "Inspect beta ledger".into(),
                input_schema: json!({"type":"object","properties":{"betaAccount":{"type":"string"}}}),
            },
        ],
        active: AtomicUsize::new(0),
    });

    let state = Arc::new(State::default());
    let mut registry = Registry::default();
    ToolSearchModule::register_with_state(&mut registry, Arc::clone(&state)).unwrap();
    registry
        .register_tool(fixture("read", "Built-in", "Read a file."))
        .unwrap();
    let tool_arc: Arc<dyn Tool> = switching.clone();
    registry.register_tool(tool_arc).unwrap();

    present(&registry, 1, |_| 1);
    let v1 = state.snapshot_version();
    assert_eq!(state.index_build_count(), 0);
    assert!(!state.has_cached_index());

    // Switch the underlying spec on the SAME Arc before the first query builds the index:
    // the snapshot captured by present() must remain immutable and still match alpha.
    switching.active.store(1, Ordering::SeqCst);
    let alpha_from_snapshot = search(&registry, json!({"query": "alphaRegion"})).await;
    assert_eq!(
        alpha_from_snapshot.details.as_ref().unwrap()["found"],
        json!(["mcp__switch__action"])
    );
    assert!(text(&alpha_from_snapshot).contains("Deploy alpha cluster"));
    assert_eq!(state.index_build_count(), 1);
    assert!(state.has_cached_index());

    // Presenting again with the same Arc now carrying spec 1 must invalidate the cache lazily.
    present(&registry, 1, |_| 1);
    assert!(state.snapshot_version() > v1);
    assert_eq!(state.index_build_count(), 1);
    assert!(!state.has_cached_index());

    let beta_query = search(&registry, json!({"query": "betaAccount"})).await;
    assert_eq!(
        beta_query.details.as_ref().unwrap()["found"],
        json!(["mcp__switch__action"])
    );
    assert!(text(&beta_query).contains("Inspect beta ledger"));
    assert_eq!(state.index_build_count(), 2);

    let stale_alpha = search(&registry, json!({"query": "alphaRegion"})).await;
    assert_eq!(stale_alpha.details.as_ref().unwrap()["found"], json!([]));
    assert_eq!(state.index_build_count(), 2);
}
