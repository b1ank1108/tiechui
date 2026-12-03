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

fn parse_json_output(output: &ToolOutput) -> Value {
    let raw = text(output);
    assert!(
        raw.len() <= 32 * 1024,
        "tool_search response exceeded 32 KiB: {} bytes",
        raw.len()
    );
    tiechui_plugin_api::serde_json::from_str(&raw)
        .unwrap_or_else(|error| panic!("invalid JSON output ({error}): {raw}"))
}

fn string_list(body: &Value, key: &str) -> Vec<String> {
    body.get(key)
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .map(|item| item.as_str().unwrap().to_owned())
                .collect()
        })
        .unwrap_or_default()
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
    let details = output.details.as_ref().unwrap();
    assert_eq!(details["found"], json!(["mcp__github__addComment"]));
    assert_eq!(details["visible"], json!(["read"]));
    assert_eq!(details["not_found"], json!(["missing"]));
    assert_eq!(details["total"], json!(1));
    assert_eq!(details["returned"], json!(1));

    let spec = registry
        .tools()
        .get("mcp__github__addComment")
        .unwrap()
        .spec()
        .clone();
    let body = parse_json_output(&output);
    assert_eq!(body["total"], json!(1));
    assert_eq!(body["returned"], json!(1));
    assert_eq!(
        body["hits"],
        json!([{
            "name": "mcp__github__addComment",
            "source": "MCP server: github",
            "description": spec.description,
            "input_schema": spec.input_schema,
        }])
    );
    assert_eq!(body["not_found"], json!(["missing"]));
    assert_eq!(body["visible"], json!(["read"]));
    assert!(body.get("next_offset").is_none());
    assert!(body.get("omitted").is_none());
    assert!(body.get("oversized").is_none());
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
    let details = output.details.as_ref().unwrap();
    assert_eq!(details["found"], json!([]));
    assert_eq!(details["visible"], json!(["bash"]));
    assert_eq!(details["not_found"], json!([]));
    let body = parse_json_output(&output);
    assert_eq!(body["hits"], json!([]));
    assert_eq!(body["visible"], json!(["bash"]));
    let notice = body["notice"].as_str().unwrap_or("");
    assert!(!notice.contains("No matching tools"));
    assert!(notice.contains("call them directly"));

    let output = search(&registry, json!({"query":"read"})).await;
    assert_eq!(output.details.as_ref().unwrap()["visible"], json!(["read"]));
    let body = parse_json_output(&output);
    assert_eq!(body["visible"], json!(["read"]));
    assert!(
        body["notice"]
            .as_str()
            .unwrap_or("")
            .contains("call them directly")
    );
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
    let first_body = parse_json_output(&search(&first, json!({"query":"comment"})).await);
    assert_eq!(first_body["returned"], json!(1));
    assert_eq!(
        first_body["hits"][0]["name"],
        json!("mcp__github__addComment")
    );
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
async fn input_contract_and_oversized_reporting_without_truncation() {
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
        json!({"query":"x","offset":-1}),
        json!({"query":"x","offset":1.5}),
        json!({"query":"x","offset":"0"}),
        json!({"query":"x","offset":null}),
    ] {
        assert!(
            tool.run(call("tool_search", arguments.clone()), context())
                .await
                .is_err(),
            "expected invalid arguments to fail: {arguments}"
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
    let raw = text(&output);
    assert!(!raw.contains("Full output:"));
    let body = parse_json_output(&output);
    assert_eq!(body["hits"], json!([]));
    assert_eq!(body["returned"], json!(0));
    assert_eq!(body["total"], json!(1));
    assert_eq!(body["oversized"], json!(["huge"]));
    assert_eq!(output.details.as_ref().unwrap()["found"], json!([]));
    assert_eq!(
        output.details.as_ref().unwrap()["oversized"],
        json!(["huge"])
    );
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
        let output = CallTool {
            spec: call_spec(),
            state: Arc::new(State::default()),
        }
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
    let call_tool: Arc<dyn Tool> = Arc::new(CallTool {
        spec: call_spec(),
        state: state.clone(),
    });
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

fn large_schema_fixture(name: &str, payload_bytes: usize) -> Arc<dyn Tool> {
    fixture_with_schema(
        name,
        "MCP server: demo",
        &format!("Large schema benchmark tool {name}."),
        json!({
            "type": "object",
            "properties": {
                "payload": {
                    "type": "string",
                    "description": "x".repeat(payload_bytes)
                }
            }
        }),
        true,
    )
}

#[test]
fn search_schema_exposes_offset_parameter() {
    let spec = search_spec();
    let offset = &spec.input_schema["properties"]["offset"];
    assert_eq!(offset["type"], json!("integer"));
    assert_eq!(offset["minimum"], json!(0));
    assert_eq!(offset["default"], json!(0));
}

#[tokio::test]
async fn byte_budget_enforces_strict_32kib_boundary_including_utf8_multibyte() {
    let mut registry = registry();
    let fits_desc = "a".repeat(30_000);
    let utf8_oversized_desc = "中".repeat(11_500);
    registry
        .register_tool(fixture(
            "mcp__demo__fits_30k",
            "MCP server: demo",
            &fits_desc,
        ))
        .unwrap();
    registry
        .register_tool(fixture(
            "mcp__demo__utf8_over_32k",
            "MCP server: demo",
            &utf8_oversized_desc,
        ))
        .unwrap();
    present(&registry, 1, |_| 1);

    let ok_output = search(&registry, json!({"names": ["mcp__demo__fits_30k"]})).await;
    let ok_body = parse_json_output(&ok_output);
    assert_eq!(ok_body["returned"], json!(1));
    assert_eq!(ok_body["hits"][0]["name"], json!("mcp__demo__fits_30k"));
    assert!(ok_body.get("oversized").is_none());

    let over_output = search(&registry, json!({"names": ["mcp__demo__utf8_over_32k"]})).await;
    let over_body = parse_json_output(&over_output);
    assert_eq!(over_body["returned"], json!(0));
    assert_eq!(over_body["total"], json!(1));
    assert_eq!(over_body["hits"], json!([]));
    assert_eq!(over_body["oversized"], json!(["mcp__demo__utf8_over_32k"]));
    assert_eq!(over_output.details.as_ref().unwrap()["found"], json!([]));
    assert_eq!(
        over_output.details.as_ref().unwrap()["oversized"],
        json!(["mcp__demo__utf8_over_32k"])
    );
}

#[tokio::test]
async fn multipage_offset_next_offset_omitted_covers_all_matches_without_gaps_or_duplicates() {
    let mut registry =
        Registry::from_modules(&[&ToolSearchModule], &ModuleConfig::default()).unwrap();
    registry
        .register_tool(fixture("read", "Built-in", "Read a file."))
        .unwrap();
    let expected: Vec<String> = (0..25)
        .map(|index| format!("mcp__demo__batch_{index:02}"))
        .collect();
    for name in &expected {
        registry
            .register_tool(large_schema_fixture(name, 6_000))
            .unwrap();
    }
    present(&registry, 1, |_| 1);

    let mut collected = Vec::new();
    let mut offset = 0usize;
    let mut pages = 0usize;
    loop {
        pages += 1;
        assert!(pages <= 25, "pagination looped excessively");
        let output = search(
            &registry,
            json!({"query": "benchmark", "limit": 10, "offset": offset}),
        )
        .await;
        let body = parse_json_output(&output);
        assert_eq!(body["total"], json!(25));
        let hits = body["hits"].as_array().unwrap();
        assert!(!hits.is_empty());
        assert_eq!(body["returned"], json!(hits.len()));
        assert!(
            hits.len() < 10,
            "32 KiB byte budget must split before limit=10"
        );

        let page_names: Vec<String> = hits
            .iter()
            .map(|hit| hit["name"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(output.details.as_ref().unwrap()["found"], json!(page_names));
        collected.extend(page_names);

        match body.get("next_offset").and_then(Value::as_u64) {
            Some(next) => {
                let next = next as usize;
                assert!(next > offset, "next_offset must strictly advance");
                assert_eq!(body["omitted"], json!(25 - next));
                offset = next;
            }
            None => {
                assert!(body.get("omitted").is_none());
                break;
            }
        }
    }

    assert!(pages >= 5);
    assert_eq!(collected, expected);
}

#[tokio::test]
async fn single_oversized_tool_reports_oversized_without_malformed_json_or_pagination_stall() {
    let mut registry =
        Registry::from_modules(&[&ToolSearchModule], &ModuleConfig::default()).unwrap();
    registry
        .register_tool(fixture("read", "Built-in", "Read a file."))
        .unwrap();
    let entries = [
        ("mcp__demo__item_00", 40_000usize),
        ("mcp__demo__item_01", 6_000),
        ("mcp__demo__item_02", 45_000),
        ("mcp__demo__item_03", 6_000),
        ("mcp__demo__item_04", 6_000),
    ];
    for (name, bytes) in entries {
        registry
            .register_tool(large_schema_fixture(name, bytes))
            .unwrap();
    }
    present(&registry, 1, |_| 1);

    let mut returned_hits = Vec::new();
    let mut reported_oversized = Vec::new();
    let mut offset = 0usize;
    let mut pages = 0usize;
    loop {
        pages += 1;
        assert!(pages <= 10, "pagination stalled on oversized tool");
        let output = search(
            &registry,
            json!({"query": "benchmark", "limit": 2, "offset": offset}),
        )
        .await;
        let body = parse_json_output(&output);
        assert_eq!(body["total"], json!(5));
        let hits: Vec<String> = body["hits"]
            .as_array()
            .unwrap()
            .iter()
            .map(|hit| hit["name"].as_str().unwrap().to_owned())
            .collect();
        let oversized = string_list(&body, "oversized");
        assert_eq!(output.details.as_ref().unwrap()["found"], json!(hits));
        for name in &oversized {
            assert!(!hits.contains(name));
        }
        returned_hits.extend(hits);
        reported_oversized.extend(oversized);

        match body.get("next_offset").and_then(Value::as_u64) {
            Some(next) => {
                assert!((next as usize) > offset);
                offset = next as usize;
            }
            None => break,
        }
    }

    assert_eq!(
        returned_hits,
        vec![
            "mcp__demo__item_01",
            "mcp__demo__item_03",
            "mcp__demo__item_04",
        ]
    );
    assert_eq!(
        reported_oversized,
        vec!["mcp__demo__item_00", "mcp__demo__item_02"]
    );
}

#[tokio::test]
async fn many_oversized_tools_paginate_strictly_within_32kib() {
    let mut registry =
        Registry::from_modules(&[&ToolSearchModule], &ModuleConfig::default()).unwrap();
    registry
        .register_tool(fixture("read", "Built-in", "Read a file."))
        .unwrap();
    let names: Vec<String> = (0..20)
        .map(|index| format!("mcp__demo__giant_{index:02}_{}", "n".repeat(2_000)))
        .collect();
    for name in &names {
        registry
            .register_tool(large_schema_fixture(name, 35_000))
            .unwrap();
    }
    present(&registry, 1, |_| 1);

    let mut seen_oversized = Vec::new();
    let mut offset = 0usize;
    let mut pages = 0usize;
    loop {
        pages += 1;
        assert!(pages <= 20, "oversized pagination stalled");
        let output = search(&registry, json!({"names": names, "offset": offset})).await;
        let body = parse_json_output(&output);
        assert_eq!(body["hits"], json!([]));
        assert_eq!(body["returned"], json!(0));
        assert_eq!(body["total"], json!(20));
        let page_oversized: Vec<String> = body["oversized"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item.as_str().unwrap().to_owned())
            .collect();
        assert!(!page_oversized.is_empty());
        seen_oversized.extend(page_oversized);

        match body.get("next_offset").and_then(Value::as_u64) {
            Some(next) => {
                assert!((next as usize) > offset);
                assert_eq!(body["omitted"], json!(20 - (next as usize)));
                offset = next as usize;
            }
            None => break,
        }
    }

    assert!(pages >= 2, "40 KiB of oversized names must paginate");
    assert_eq!(seen_oversized, names);
}

#[tokio::test]
async fn select_exact_multi_select_trims_deduplicates_preserves_order_handles_unknown_and_paginates()
 {
    let mut tools = default_tools();
    for index in 0..8 {
        tools.push(large_schema_fixture(
            &format!("mcp__demo__sel_{index}"),
            9_000,
        ));
    }
    tools.push(large_schema_fixture("mcp__demo__sel_giant", 40_000));
    let (registry, state, _source) = dynamic_registry(tools);
    present(&registry, 1, |_| 1);

    let basic = search(
        &registry,
        json!({
            "query": "  SELECT: mcp__linear__get_issue , \"mcp__github__addComment\" , mcp__linear__get_issue , unknown_one , read , unknown_one , "
        }),
    )
    .await;
    assert_eq!(
        state.index_build_count(),
        0,
        "select: must not build BM25 index"
    );
    let body = parse_json_output(&basic);
    let hit_names: Vec<&str> = body["hits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|hit| hit["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        hit_names,
        vec!["mcp__linear__get_issue", "mcp__github__addComment"]
    );
    assert_eq!(body["total"], json!(2));
    assert_eq!(body["returned"], json!(2));
    assert_eq!(body["not_found"], json!(["unknown_one"]));
    assert_eq!(body["visible"], json!(["read"]));
    assert_eq!(
        basic.details.as_ref().unwrap()["found"],
        json!(["mcp__linear__get_issue", "mcp__github__addComment"])
    );

    let empty_select = search(&registry, json!({"query": "select: ,  "})).await;
    let empty_body = parse_json_output(&empty_select);
    assert_eq!(empty_body["hits"], json!([]));
    assert_eq!(empty_body["total"], json!(0));
    assert_eq!(empty_body["returned"], json!(0));
    assert_eq!(state.index_build_count(), 0);

    let select_query = "select:mcp__demo__sel_0,mcp__demo__sel_1,mcp__demo__sel_2,mcp__demo__sel_giant,mcp__demo__sel_3,mcp__demo__sel_4,mcp__demo__sel_5,mcp__demo__sel_6,mcp__demo__sel_7";
    let mut hits = Vec::new();
    let mut oversized = Vec::new();
    let mut offset = 0usize;
    let mut pages = 0usize;
    loop {
        pages += 1;
        assert!(pages <= 10);
        let output = search(&registry, json!({"query": select_query, "offset": offset})).await;
        let body = parse_json_output(&output);
        assert_eq!(body["total"], json!(9));
        let page_hits: Vec<String> = body["hits"]
            .as_array()
            .unwrap()
            .iter()
            .map(|hit| hit["name"].as_str().unwrap().to_owned())
            .collect();
        let page_oversized = string_list(&body, "oversized");
        assert_eq!(output.details.as_ref().unwrap()["found"], json!(page_hits));
        hits.extend(page_hits);
        oversized.extend(page_oversized);
        match body.get("next_offset").and_then(Value::as_u64) {
            Some(next) => {
                assert!((next as usize) > offset);
                offset = next as usize;
            }
            None => break,
        }
    }

    assert!(pages >= 3);
    assert_eq!(
        hits,
        (0..8)
            .map(|index| format!("mcp__demo__sel_{index}"))
            .collect::<Vec<_>>()
    );
    assert_eq!(oversized, vec!["mcp__demo__sel_giant"]);
    assert_eq!(state.index_build_count(), 0);
}

#[tokio::test]
async fn offset_edge_cases_out_of_range_and_adversarial_metadata_stay_bounded() {
    let registry = registry();
    present(&registry, 1, |_| 1);

    for offset in [json!(1), json!(999), json!(u64::MAX)] {
        let output = search(&registry, json!({"query": "comment", "offset": offset})).await;
        let body = parse_json_output(&output);
        assert_eq!(body["hits"], json!([]));
        assert_eq!(body["returned"], json!(0));
        assert_eq!(body["total"], json!(1));
        assert!(body.get("next_offset").is_none());
        assert!(body.get("omitted").is_none());
    }

    let huge_unknowns: Vec<String> = (0..20)
        .map(|index| format!("missing_{index:02}_{}", "z".repeat(3_000)))
        .collect();
    let output = search(&registry, json!({"names": huge_unknowns})).await;
    let body = parse_json_output(&output);
    assert_eq!(body["hits"], json!([]));
    assert_eq!(body["total"], json!(0));
}

#[tokio::test]
async fn exact_32768_byte_boundary_fits_and_32769_is_oversized() {
    let probe = fixture("mcp__demo__exact", "MCP server: demo", "");
    let bare = PageEnvelope {
        total: 1,
        offset: 0,
        is_keyword: false,
        empty_select: false,
        ignored_select: 0,
        visible: vec![],
        not_found: vec![],
        metadata_truncated: false,
        omit_notice: true,
    };
    let empty_len = serialize_page(
        &bare,
        &[candidate_hit_value(&Candidate {
            spec: probe.spec().clone(),
            source: "MCP server: demo".into(),
        })],
        &[],
        1,
    )
    .unwrap()
    .len();
    let pad = MAX_RESULT_BYTES - empty_len;

    let mut reg = Registry::from_modules(&[&ToolSearchModule], &ModuleConfig::default()).unwrap();
    reg.register_tool(fixture("read", "Built-in", "Read a file."))
        .unwrap();
    reg.register_tool(fixture(
        "mcp__demo__exact",
        "MCP server: demo",
        &"a".repeat(pad),
    ))
    .unwrap();
    reg.register_tool(fixture(
        "mcp__demo__plus1",
        "MCP server: demo",
        &"a".repeat(pad + 1),
    ))
    .unwrap();
    present(&reg, 1, |_| 1);

    let exact = search(&reg, json!({"names": ["mcp__demo__exact"]})).await;
    assert_eq!(text(&exact).len(), MAX_RESULT_BYTES);
    let exact_body = parse_json_output(&exact);
    assert_eq!(exact_body["returned"], json!(1));
    assert_eq!(exact_body["hits"][0]["name"], json!("mcp__demo__exact"));
    assert!(exact_body.get("oversized").is_none());

    let plus1 = search(&reg, json!({"names": ["mcp__demo__plus1"]})).await;
    let plus1_body = parse_json_output(&plus1);
    assert_eq!(plus1_body["returned"], json!(0));
    assert_eq!(plus1_body["oversized"], json!(["mcp__demo__plus1"]));
}

#[tokio::test]
async fn select_handles_more_than_default_limit_cap_at_64_and_case_folding() {
    let mut reg = Registry::from_modules(&[&ToolSearchModule], &ModuleConfig::default()).unwrap();
    reg.register_tool(fixture("read", "Built-in", "Read a file."))
        .unwrap();
    let short_names: Vec<String> = (0..66).map(|index| format!("t{index:02}")).collect();
    for name in &short_names {
        reg.register_tool(fixture(name, "MCP server: demo", "Short tool."))
            .unwrap();
    }
    reg.register_tool(fixture("MixedCase", "MCP server: demo", "Unique case."))
        .unwrap();
    reg.register_tool(fixture("Collide", "MCP server: demo", "Upper collide."))
        .unwrap();
    reg.register_tool(fixture("collide", "MCP server: demo", "Lower collide."))
        .unwrap();
    present(&reg, 1, |_| 1);

    let eight = search(
        &reg,
        json!({"query": "select:t00,t01,t02,t03,t04,t05,t06,t07"}),
    )
    .await;
    let eight_body = parse_json_output(&eight);
    assert_eq!(eight_body["returned"], json!(8));
    assert_eq!(eight_body["total"], json!(8));

    let query_66 = format!("select:{}", short_names.join(","));
    assert!(query_66.chars().count() <= 512);
    let capped = search(&reg, json!({"query": query_66})).await;
    let capped_body = parse_json_output(&capped);
    assert_eq!(capped_body["total"], json!(64));
    assert!(
        capped_body["notice"]
            .as_str()
            .unwrap_or("")
            .contains("2 names beyond the first 64 were ignored")
    );

    let folded = search(&reg, json!({"query": "select:mixedcase,MixedCase,COLLIDE"})).await;
    let folded_body = parse_json_output(&folded);
    assert_eq!(folded_body["returned"], json!(1));
    assert_eq!(folded_body["hits"][0]["name"], json!("MixedCase"));
    assert_eq!(folded_body["not_found"], json!(["COLLIDE"]));
}

#[tokio::test]
async fn oversized_tool_with_huge_utf8_name_still_stays_within_budget_and_advances() {
    let mut reg = Registry::from_modules(&[&ToolSearchModule], &ModuleConfig::default()).unwrap();
    reg.register_tool(fixture("read", "Built-in", "Read a file."))
        .unwrap();
    let huge_name = format!("mcp__demo__{}", "名".repeat(12_000));
    reg.register_tool(large_schema_fixture(&huge_name, 40_000))
        .unwrap();
    reg.register_tool(fixture(
        "mcp__demo__after",
        "MCP server: demo",
        "Normal tool.",
    ))
    .unwrap();
    present(&reg, 1, |_| 1);

    let first = search(&reg, json!({"names": [huge_name, "mcp__demo__after"]})).await;
    let first_body = parse_json_output(&first);
    assert_eq!(first_body["total"], json!(2));
    assert_eq!(first_body["oversized"].as_array().unwrap().len(), 1);
    assert!(
        first_body["oversized"][0]
            .as_str()
            .unwrap()
            .ends_with("...")
    );
    if let Some(next) = first_body.get("next_offset").and_then(Value::as_u64) {
        assert_eq!(next, 1);
        let second = search(
            &reg,
            json!({"names": [format!("mcp__demo__{}", "名".repeat(12_000)), "mcp__demo__after"], "offset": next}),
        )
        .await;
        let second_body = parse_json_output(&second);
        assert_eq!(second_body["returned"], json!(1));
        assert_eq!(second_body["hits"][0]["name"], json!("mcp__demo__after"));
    } else {
        assert_eq!(first_body["returned"], json!(1));
        assert_eq!(first_body["hits"][0]["name"], json!("mcp__demo__after"));
    }
}

#[tokio::test]
async fn large_metadata_trims_instead_of_marking_normal_tool_oversized() {
    let mut reg = Registry::from_modules(&[&ToolSearchModule], &ModuleConfig::default()).unwrap();
    reg.register_tool(fixture("read", "Built-in", "Read a file."))
        .unwrap();
    reg.register_tool(large_schema_fixture("mcp__demo__normal_3k", 3_000))
        .unwrap();
    reg.register_tool(large_schema_fixture("mcp__demo__normal_12k", 12_000))
        .unwrap();
    present(&reg, 1, |_| 1);

    let mut names = vec!["mcp__demo__normal_3k".to_owned()];
    for i in 0..10 {
        names.push(format!("missing_{i:02}_{}", "m".repeat(3_050)));
    }
    let output = search(&reg, json!({"names": names})).await;
    let body = parse_json_output(&output);
    assert_eq!(body["returned"], json!(1));
    assert_eq!(body["hits"][0]["name"], json!("mcp__demo__normal_3k"));
    assert!(
        body.get("oversized").is_none(),
        "normal 3 KiB tool must not be classified as oversized: {body}"
    );
    assert!(
        body.get("not_found")
            .and_then(Value::as_array)
            .map_or(0, Vec::len)
            < 10
    );
    assert!(
        body["notice"]
            .as_str()
            .unwrap_or("")
            .contains("metadata entries were omitted")
    );

    let mut two_hit_names = vec![
        "mcp__demo__normal_3k".to_owned(),
        "mcp__demo__normal_12k".to_owned(),
    ];
    for i in 0..8 {
        two_hit_names.push(format!("missing_{i:02}_{}", "n".repeat(3_000)));
    }
    let page1 = search(&reg, json!({"names": two_hit_names.clone()})).await;
    let body1 = parse_json_output(&page1);
    assert_eq!(body1["returned"], json!(1));
    assert_eq!(body1["hits"][0]["name"], json!("mcp__demo__normal_3k"));
    assert!(body1.get("oversized").is_none());
    assert_eq!(body1["next_offset"], json!(1));

    let page2 = search(&reg, json!({"names": two_hit_names, "offset": 1})).await;
    let body2 = parse_json_output(&page2);
    assert_eq!(body2["returned"], json!(1));
    assert_eq!(body2["hits"][0]["name"], json!("mcp__demo__normal_12k"));
    assert!(body2.get("oversized").is_none());
}

#[tokio::test]
async fn exact_32768_byte_candidate_with_unknown_not_found_is_not_misclassified_oversized() {
    let mut probe_reg =
        Registry::from_modules(&[&ToolSearchModule], &ModuleConfig::default()).unwrap();
    probe_reg
        .register_tool(fixture("read", "Built-in", "Read a file."))
        .unwrap();
    probe_reg
        .register_tool(fixture("mcp__demo__exact", "MCP server: demo", ""))
        .unwrap();
    present(&probe_reg, 1, |_| 1);
    let empty_len = text(&search(&probe_reg, json!({"names": ["mcp__demo__exact"]})).await).len();
    let pad = MAX_RESULT_BYTES - empty_len;

    let mut reg = Registry::from_modules(&[&ToolSearchModule], &ModuleConfig::default()).unwrap();
    reg.register_tool(fixture("read", "Built-in", "Read a file."))
        .unwrap();
    reg.register_tool(fixture("mcp__demo__small", "MCP server: demo", "Small."))
        .unwrap();
    reg.register_tool(fixture(
        "mcp__demo__exact",
        "MCP server: demo",
        &"a".repeat(pad),
    ))
    .unwrap();
    present(&reg, 1, |_| 1);

    let output = search(
        &reg,
        json!({"names": ["mcp__demo__exact", "unknown_extra_tool"]}),
    )
    .await;
    assert_eq!(text(&output).len(), MAX_RESULT_BYTES);
    let body = parse_json_output(&output);
    assert_eq!(body["returned"], json!(1));
    assert_eq!(body["hits"][0]["name"], json!("mcp__demo__exact"));
    assert!(
        body.get("oversized").is_none(),
        "exact 32 KiB tool must not be classified as oversized when not_found is present: {body}"
    );

    let page1 = search(
        &reg,
        json!({"names": ["mcp__demo__small", "mcp__demo__exact", "unknown_extra_tool"]}),
    )
    .await;
    let body1 = parse_json_output(&page1);
    assert_eq!(body1["returned"], json!(1));
    assert_eq!(body1["hits"][0]["name"], json!("mcp__demo__small"));
    assert!(body1.get("oversized").is_none());
    assert_eq!(body1["next_offset"], json!(1));

    let page2 = search(
        &reg,
        json!({"names": ["mcp__demo__small", "mcp__demo__exact", "unknown_extra_tool"], "offset": 1}),
    )
    .await;
    let body2 = parse_json_output(&page2);
    assert_eq!(body2["returned"], json!(1));
    assert_eq!(body2["hits"][0]["name"], json!("mcp__demo__exact"));
    assert!(body2.get("oversized").is_none());
}

#[tokio::test]
async fn select_applies_64_item_cap_after_alias_resolution_and_deduplication() {
    let mut reg = Registry::from_modules(&[&ToolSearchModule], &ModuleConfig::default()).unwrap();
    reg.register_tool(fixture("read", "Built-in", "Read a file."))
        .unwrap();
    reg.register_tool(fixture("foobar", "MCP server: demo", "Six letter tool."))
        .unwrap();
    reg.register_tool(fixture(
        "other",
        "MCP server: demo",
        "Second distinct tool.",
    ))
    .unwrap();
    present(&reg, 1, |_| 1);

    let mut variants = Vec::with_capacity(65);
    let base = b"foobar";
    for mask in 0u8..64 {
        let mut s = String::with_capacity(6);
        for (bit, &byte) in base.iter().enumerate() {
            let ch = byte as char;
            if (mask >> bit) & 1 == 1 {
                s.push(ch.to_ascii_uppercase());
            } else {
                s.push(ch);
            }
        }
        variants.push(s);
    }
    variants.push("other".into());
    let query = format!("select:{}", variants.join(","));
    assert!(query.chars().count() <= 512);

    let output = search(&reg, json!({"query": query})).await;
    let body = parse_json_output(&output);
    assert_eq!(body["total"], json!(2));
    assert_eq!(body["returned"], json!(2));
    let hit_names: Vec<&str> = body["hits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|hit| hit["name"].as_str().unwrap())
        .collect();
    assert_eq!(hit_names, vec!["foobar", "other"]);
    assert!(
        !body["notice"]
            .as_str()
            .unwrap_or("")
            .contains("were ignored"),
        "deduped aliases must not consume the 64-item select cap: {body}"
    );
}

#[tokio::test]
async fn present_specs_is_read_only_and_reserve_gateways_exposes_search_below_threshold() {
    let (registry, state, _source) = dynamic_registry(default_tools());
    assert_eq!(state.snapshot_version(), 0);

    let ro = registry.presentation().unwrap().present_specs(
        PresentationContext {
            tools: registry.tools().callable(),
            window: 1,
            estimate_tools: |_| 1,
        },
        false,
    );
    assert!(ro.iter().any(|spec| spec.name == "tool_search"));
    assert_eq!(
        state.snapshot_version(),
        0,
        "present_specs must not mutate shared State.snapshot"
    );

    let reserved = registry.presentation().unwrap().present_specs(
        PresentationContext {
            tools: registry.tools().callable(),
            window: 200_000,
            estimate_tools: |_| 10,
        },
        true,
    );
    let names: Vec<&str> = reserved.iter().map(|spec| spec.name.as_str()).collect();
    assert!(names.contains(&"mcp__github__addComment"));
    assert!(names.contains(&"tool_search"));
    assert!(names.contains(&"call_tool"));
    assert_eq!(state.snapshot_version(), 0);
}

struct LiveTestInvoker(Arc<DynamicSource>);

#[async_trait]
impl ToolInvoker for LiveTestInvoker {
    fn get(&self, name: &str) -> Option<Arc<dyn Tool>> {
        self.0
            .tools()
            .into_iter()
            .find(|tool| tool.spec().name == name)
    }
    fn live_tools(&self) -> Option<Vec<Arc<dyn Tool>>> {
        Some(self.0.tools())
    }
    async fn invoke(&self, _: ToolCall, _: ToolContext) -> ToolOutput {
        unreachable!()
    }
}

#[tokio::test]
async fn tool_search_immediately_filters_tools_disconnected_after_snapshot_publish() {
    let (registry, state, source) = dynamic_registry(default_tools());
    present(&registry, 1, |_| 1);
    let invoker = Arc::new(LiveTestInvoker(source.clone()));
    let mut ctx = context();
    ctx.invoker = Some(invoker);

    let before = registry
        .tools()
        .get("tool_search")
        .unwrap()
        .run(
            call("tool_search", json!({"query": "comment"})),
            ctx.clone(),
        )
        .await
        .unwrap();
    assert_eq!(parse_json_output(&before)["returned"], json!(1));
    assert_eq!(state.index_build_count(), 1);

    source
        .0
        .write()
        .unwrap()
        .retain(|tool| tool.spec().name != "mcp__github__addComment");

    let exact_after = registry
        .tools()
        .get("tool_search")
        .unwrap()
        .run(
            call("tool_search", json!({"names": ["mcp__github__addComment"]})),
            ctx.clone(),
        )
        .await
        .unwrap();
    let exact_body = parse_json_output(&exact_after);
    assert_eq!(exact_body["returned"], json!(0));
    assert_eq!(exact_body["not_found"], json!(["mcp__github__addComment"]));

    let bm25_after = registry
        .tools()
        .get("tool_search")
        .unwrap()
        .run(call("tool_search", json!({"query": "comment"})), ctx)
        .await
        .unwrap();
    let bm25_body = parse_json_output(&bm25_after);
    assert_eq!(bm25_body["returned"], json!(0));
}

#[tokio::test]
async fn pagination_detects_catalog_change_and_avoids_skipping_shifted_second_item() {
    let tools = vec![
        fixture(
            "mcp__srv__alpha_search",
            "MCP server: srv",
            "Shared alpha search tool",
        ),
        fixture(
            "mcp__srv__beta_search",
            "MCP server: srv",
            "Shared beta search tool",
        ),
    ];
    let (registry, _state, source) = dynamic_registry(tools);
    present(&registry, 1, |_| 1);
    let mut ctx = context();
    ctx.invoker = Some(Arc::new(LiveTestInvoker(source.clone())));
    let search_tool = registry.tools().get("tool_search").unwrap();

    let page1 = search_tool
        .run(
            call("tool_search", json!({"query": "shared search", "limit": 1})),
            ctx.clone(),
        )
        .await
        .unwrap();
    let body1 = parse_json_output(&page1);
    assert_eq!(body1["total"], json!(2));
    assert_eq!(body1["returned"], json!(1));
    assert_eq!(body1["next_offset"], json!(1));
    let first_name = body1["hits"][0]["name"].as_str().unwrap().to_owned();
    let other_name = if first_name == "mcp__srv__alpha_search" {
        "mcp__srv__beta_search"
    } else {
        "mcp__srv__alpha_search"
    };

    source
        .0
        .write()
        .unwrap()
        .retain(|tool| tool.spec().name != first_name);

    let page2 = search_tool
        .run(
            call(
                "tool_search",
                json!({"query": "shared search", "limit": 1, "offset": 1}),
            ),
            ctx.clone(),
        )
        .await
        .unwrap();
    let body2 = parse_json_output(&page2);
    assert_eq!(body2["catalog_changed"], json!(true));
    assert_eq!(body2["returned"], json!(0));
    assert_eq!(body2["next_offset"], json!(0));
    assert!(
        body2["notice"]
            .as_str()
            .unwrap_or_default()
            .contains("offset 0"),
        "expected catalog_changed restart notice: {body2}"
    );

    let restarted = search_tool
        .run(
            call(
                "tool_search",
                json!({"query": "shared search", "limit": 1, "offset": 0}),
            ),
            ctx,
        )
        .await
        .unwrap();
    let body3 = parse_json_output(&restarted);
    assert_eq!(body3["returned"], json!(1));
    assert_eq!(body3["hits"][0]["name"], json!(other_name));
}

#[tokio::test]
async fn select_and_names_filter_disconnected_and_schema_changed_inline_tools() {
    let ping_v1 = fixture("mcp__srv__ping", "MCP server: srv", "Ping v1");
    let pong = fixture("mcp__srv__pong", "MCP server: srv", "Pong v1");
    let (registry, state, source) = dynamic_registry(vec![ping_v1.clone(), pong.clone()]);
    let visible = registry.presentation().unwrap().present_specs(
        PresentationContext {
            tools: registry.tools().callable(),
            window: 200_000,
            estimate_tools: |_| 10,
        },
        true,
    );
    assert!(visible.iter().any(|spec| spec.name == "mcp__srv__ping"));
    state.sync_snapshot(PresentationSync {
        enabled: true,
        tools: registry.tools().callable(),
        visible,
    });
    let mut ctx = context();
    ctx.invoker = Some(Arc::new(LiveTestInvoker(source.clone())));
    let search_tool = registry.tools().get("tool_search").unwrap();

    let ping_v2 = fixture(
        "mcp__srv__ping",
        "MCP server: srv",
        "Ping v2 breaking description",
    );
    *source.0.write().unwrap() = vec![ping_v2];

    let exact = search_tool
        .run(
            call(
                "tool_search",
                json!({"query": "select:mcp__srv__ping,mcp__srv__pong"}),
            ),
            ctx,
        )
        .await
        .unwrap();
    let body = parse_json_output(&exact);
    assert!(
        body.get("visible").is_none(),
        "disconnected or schema-changed inline tools must not be reported as directly callable: {body}"
    );
    assert_eq!(
        body["not_found"],
        json!(["mcp__srv__ping", "mcp__srv__pong"])
    );
}

#[tokio::test]
async fn non_last_item_fitting_exact_32k_required_envelope_without_optional_notice_is_not_oversized()
 {
    let probe = fixture("exact_non_last", "MCP server: demo", "");
    let bare_envelope = PageEnvelope {
        total: 2,
        offset: 0,
        is_keyword: false,
        empty_select: false,
        ignored_select: 0,
        visible: vec![],
        not_found: vec![],
        metadata_truncated: false,
        omit_notice: true,
    };
    let empty_len = serialize_page(
        &bare_envelope,
        &[candidate_hit_value(&Candidate {
            spec: probe.spec().clone(),
            source: "MCP server: demo".into(),
        })],
        &[],
        1,
    )
    .unwrap()
    .len();
    let pad = MAX_RESULT_BYTES - empty_len;
    let exact_tool = fixture("exact_non_last", "MCP server: demo", &"x".repeat(pad));
    let second_tool = fixture("second_item", "MCP server: demo", "Second item");

    let mut registry = Registry::default();
    ToolSearchModule
        .register(&mut registry, &ModuleConfig::default())
        .unwrap();
    registry.register_tool(exact_tool).unwrap();
    registry.register_tool(second_tool).unwrap();
    present(&registry, 1, |_| 1);

    let output = search(
        &registry,
        json!({"names": ["exact_non_last", "second_item"]}),
    )
    .await;
    let payload = text(&output);
    assert!(
        payload.len() <= MAX_RESULT_BYTES,
        "response exceeded 32 KiB: {}",
        payload.len()
    );
    let body = parse_json_output(&output);
    assert_eq!(body["returned"], json!(1));
    assert_eq!(body["hits"][0]["name"], json!("exact_non_last"));
    assert_eq!(body["next_offset"], json!(1));
    assert_eq!(body["omitted"], json!(1));
    assert!(
        body.get("oversized").is_none(),
        "non-last item fitting required envelope must not be marked oversized: {body}"
    );
}

#[tokio::test]
async fn select_query_after_more_than_256_commas_still_resolves_trailing_name() {
    let mut registry = Registry::default();
    ToolSearchModule
        .register(&mut registry, &ModuleConfig::default())
        .unwrap();
    registry
        .register_tool(fixture(
            "mcp__srv__tail_tool",
            "MCP server: srv",
            "Tail tool",
        ))
        .unwrap();
    present(&registry, 1, |_| 1);

    let query = format!("select:{}mcp__srv__tail_tool", ",".repeat(260));
    assert!(query.chars().count() <= 512);
    let output = search(&registry, json!({"query": query})).await;
    let body = parse_json_output(&output);
    assert_eq!(body["returned"], json!(1));
    assert_eq!(body["hits"][0]["name"], json!("mcp__srv__tail_tool"));
}
