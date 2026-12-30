use super::*;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{
    Mutex,
    atomic::{AtomicUsize, Ordering},
};
use tiechui_module_api::{
    CancellationToken, ToolInvoker, ToolSpecTransform,
    model::Content,
    protocol::{SessionEpoch, ThreadId, TurnId},
    serde_json,
    tools::ExecutionScope,
};

static TEMP_SEQ: AtomicUsize = AtomicUsize::new(0);

pub(crate) struct TestTempDir(PathBuf);

impl TestTempDir {
    pub(crate) fn new() -> Self {
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("tiechui-ptc-test-{}-{seq}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        }
        Self(dir)
    }
    pub(crate) fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TestTempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Fixture {
    spec: ToolSpec,
    active: Arc<AtomicUsize>,
    peak: Arc<AtomicUsize>,
    settled: Arc<AtomicUsize>,
}
#[async_trait]
impl Tool for Fixture {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }
    fn programmatic(&self) -> bool {
        self.spec.name != "ask"
    }
    fn concurrency(&self, _: &Value) -> Concurrency {
        Concurrency::Shared
    }
    async fn run(&self, call: ToolCall, ctx: ToolContext) -> Result<ToolOutput, ToolError> {
        let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
        self.peak.fetch_max(active, Ordering::SeqCst);
        let delay = call.arguments["delay"].as_u64().unwrap_or(0);
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_millis(delay)) => {},
            _ = ctx.cancel.cancelled() => {},
        }
        self.active.fetch_sub(1, Ordering::SeqCst);
        self.settled.fetch_add(1, Ordering::SeqCst);
        if ctx.cancel.is_cancelled() {
            return Err(ToolError("Operation aborted".into()));
        }
        if call.arguments["image"] == true {
            return Ok(ToolOutput {
                content: vec![Content::Image {
                    mime_type: "image/png".into(),
                    data: "aGk=".into(),
                }],
                structured_content: Some(json!({"secret":true})),
                ..Default::default()
            });
        }
        let text = call.arguments["text"]
            .as_str()
            .unwrap_or("ok")
            .repeat(call.arguments["repeat"].as_u64().unwrap_or(1) as usize);
        Ok(ToolOutput {
            is_error: call.arguments["fail"] == true,
            ..ToolOutput::text(text)
        })
    }
}

struct Invoker {
    registry: Registry,
    session_path: Arc<Mutex<Option<PathBuf>>>,
}
#[async_trait]
impl ToolInvoker for Invoker {
    fn get(&self, name: &str) -> Option<Arc<dyn Tool>> {
        self.registry.tools().get(name)
    }
    async fn invoke(&self, call: ToolCall, ctx: ToolContext) -> ToolOutput {
        match self.get(&call.name).unwrap().run(call, ctx).await {
            Ok(output) => output,
            Err(error) => ToolOutput {
                is_error: true,
                ..ToolOutput::text(error.to_string())
            },
        }
    }
    fn session_path(&self) -> Option<PathBuf> {
        self.session_path.lock().unwrap().clone()
    }
}
struct Harness {
    tool: RunCode,
    ctx: ToolContext,
    active: Arc<AtomicUsize>,
    peak: Arc<AtomicUsize>,
    settled: Arc<AtomicUsize>,
    updates: Arc<Mutex<Vec<ToolUpdate>>>,
    session_path: Arc<Mutex<Option<PathBuf>>>,
    temp: TestTempDir,
}
fn make_test_context(
    registry: Registry,
    updates: Arc<Mutex<Vec<ToolUpdate>>>,
    session_path: Arc<Mutex<Option<PathBuf>>>,
    epoch: SessionEpoch,
    thread_id: &str,
) -> ToolContext {
    ToolContext {
        invoker: Some(Arc::new(Invoker {
            registry,
            session_path,
        })),
        branch: Default::default(),
        parent_session: None,
        cwd: ".".into(),
        cancel: CancellationToken::new(),
        updates: Arc::new(move |update| updates.lock().unwrap().push(update)),
        append_entry: Arc::new(|_| Ok(())),
        epoch,
        scope: ExecutionScope {
            thread_id: ThreadId(thread_id.into()),
            turn_id: TurnId("turn".into()),
        },
        origin: Default::default(),
    }
}

impl Harness {
    fn with_tools(extra: Vec<Arc<dyn Tool>>, budget: Duration) -> Self {
        let temp = TestTempDir::new();
        let store_root = temp.path().join("state").join("ptc");
        let mut registry = Registry::default();
        PtcModule::default()
            .register(&mut registry, &ModuleConfig::default())
            .unwrap();
        for tool in extra {
            registry.register_tool(tool).unwrap();
        }
        let tool = RunCode {
            spec: registry.tools().get("run_code").unwrap().spec().clone(),
            budget,
            store_root: Some(store_root),
        };
        let updates = Arc::new(Mutex::new(vec![]));
        let session_path = Arc::new(Mutex::new(None));
        let ctx = make_test_context(
            registry,
            updates.clone(),
            session_path.clone(),
            SessionEpoch(3),
            "test",
        );
        Self {
            tool,
            active: Arc::new(AtomicUsize::new(0)),
            peak: Arc::new(AtomicUsize::new(0)),
            settled: Arc::new(AtomicUsize::new(0)),
            updates,
            session_path,
            temp,
            ctx,
        }
    }

    fn new() -> Self {
        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let settled = Arc::new(AtomicUsize::new(0));
        let tools = ["read", "ask"]
            .into_iter()
            .map(|name| -> Arc<dyn Tool> {
                Arc::new(Fixture {
                    spec: ToolSpec {
                        name: name.into(),
                        description: String::new(),
                        input_schema: json!({"type":"object"}),
                    },
                    active: active.clone(),
                    peak: peak.clone(),
                    settled: settled.clone(),
                })
            })
            .collect();
        let mut harness = Self::with_tools(tools, Duration::from_millis(100));
        harness.active = active;
        harness.peak = peak;
        harness.settled = settled;
        harness
    }
    fn home(&self) -> &Path {
        self.temp.path()
    }
    fn state_root(&self) -> PathBuf {
        self.temp.path().join("state").join("ptc")
    }
    fn set_session(&mut self, session_id: &str) {
        self.ctx.scope.thread_id = ThreadId(session_id.into());
    }
    fn set_session_path(&self, path: Option<PathBuf>) {
        *self.session_path.lock().unwrap() = path;
    }
    async fn args(&self, args: Value) -> ToolOutput {
        tokio::time::timeout(
            Duration::from_secs(5),
            self.tool.run(
                ToolCall {
                    id: "program".into(),
                    name: "run_code".into(),
                    arguments: args,
                    opaque: None,
                },
                self.ctx.clone(),
            ),
        )
        .await
        .expect("program must settle")
        .unwrap()
    }
    async fn run(&self, code: &str) -> ToolOutput {
        self.args(json!({"code":code})).await
    }
}
fn record(output: &ToolOutput) -> ProgramRun {
    serde_json::from_value(output.details.clone().unwrap()).unwrap()
}

#[test]
fn module_is_on_by_default_and_wrapper_is_neither_deferred_nor_programmatic() {
    let mut config = ModuleConfig::default();
    let module = PtcModule::default();
    let registry = Registry::from_modules(&[&module], &config).unwrap();
    assert!(registry.tools().get("run_code").is_some());
    config.modules.insert("ptc".into(), false);
    let registry = Registry::from_modules(&[&module], &config).unwrap();
    assert!(registry.tools().get("run_code").is_none());
    let h = Harness::new();
    assert!(!h.tool.programmatic());
    assert!(!h.tool.deferrable());
    assert_eq!(h.tool.concurrency(&json!({})), Concurrency::Delegated);
    assert_eq!(JS_BUDGET, Duration::from_secs(30));
}

#[tokio::test]
async fn returns_values_console_errors_and_image_placeholders() {
    let h = Harness::new();
    let result = h.run("const texts = await Promise.all([tools.read({text:'a'}), tools.read({text:'b'})]); return texts.join(',');").await;
    assert_eq!(output::text(&result), "a,b\n\ntool calls: 2 succeeded");
    let result = h.run("try { await tools.read({text:'missing',fail:true}); } catch (e) { console.log(e.tool); } return 'done';").await;
    assert!(!result.is_error);
    assert_eq!(
        output::text(&result),
        "done\n\nconsole:\nread\n\ntool calls: 0 succeeded, 1 failed\n✗ read {\"fail\":true,\"text\":\"missing\"}: missing"
    );
    let result = h.run("return await tools.read({image:true});").await;
    assert_eq!(
        output::text(&result),
        "[image: image/png, 2 bytes]\n\ntool calls: 1 succeeded"
    );
    for (code, expected) in [
        ("return {a:1};", "{\n  \"a\": 1\n}"),
        ("return;", "tool calls: 0 succeeded"),
    ] {
        let result = h.run(code).await;
        assert!(!result.is_error, "{result:?}");
        assert!(output::text(&result).starts_with(expected));
    }
}

#[tokio::test]
async fn exceptions_have_source_lines_and_circular_returns_fail() {
    let h = Harness::new();
    let result = h.run("const x = 1;\nthrow new Error('boom');").await;
    assert!(result.is_error);
    let text = output::text(&result);
    assert!(text.starts_with("Error: boom\n"), "{text}");
    assert!(text.contains("run_code.js:2"), "{text}");
    let result = h.run("const x = {}; x.x = x; return x;").await;
    assert!(result.is_error);
    let result = h.run("await tools.read({fail:true,text:'no'});").await;
    assert!(result.is_error);
    assert!(output::text(&result).contains("run_code.js:1"));
}

#[tokio::test]
async fn unavailable_and_control_tools_are_rejected_and_counted() {
    let h = Harness::new();
    for name in ["ask", "run_code", "unknown", "call_tool", "tool_search"] {
        let result = h.run(&format!("await tools.{name}({{}});")).await;
        assert!(result.is_error, "{name}");
        assert_eq!(record(&result).calls[0].state, ProgramCallState::Failed);
        assert!(output::text(&result).contains(name));
        if matches!(name, "ask" | "run_code") {
            assert!(output::text(&result).contains("cannot be called from run_code"));
        }
    }
    assert_eq!(h.settled.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn concurrency_is_bounded_and_waiting_does_not_consume_js_budget() {
    let h = Harness::new();
    let result = h
        .run("return await Promise.all(Array.from({length:12}, () => tools.read({delay:150}))); ")
        .await;
    assert!(!result.is_error, "{result:?}");
    assert_eq!(h.peak.load(Ordering::SeqCst), 4);
    assert_eq!(h.active.load(Ordering::SeqCst), 0);
    assert_eq!(record(&result).calls.len(), 12);
    let updates = h.updates.lock().unwrap();
    assert!(!updates.is_empty());
    assert!(updates.iter().all(|update| update.call_id == "program"
        && update.epoch == SessionEpoch(3)
        && update.output.content.is_empty()));
}

#[tokio::test]
async fn completion_cancels_and_settles_unawaited_calls() {
    let h = Harness::new();
    let result = h.run("tools.read({delay:5000}); return 'done';").await;
    assert!(!result.is_error, "{result:?}");
    assert!(output::text(&result).contains("1 calls were still running and were cancelled"));
    assert_eq!(record(&result).calls[0].state, ProgramCallState::Cancelled);
    assert_eq!(h.active.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn interrupt_timeout_and_user_cancellation_settle_calls() {
    let h = Harness::new();
    let started = Instant::now();
    let result = h.run("while (true) {}").await;
    assert!(result.is_error);
    assert!(output::text(&result).contains("JavaScript execution time budget exceeded"));
    assert!(started.elapsed() < Duration::from_secs(2));
    let result = h
        .args(json!({"code":"await tools.read({delay:5000});", "timeout":1}))
        .await;
    assert!(result.is_error);
    assert!(output::text(&result).contains("Wall-clock timeout exceeded"));
    assert_eq!(record(&result).calls[0].state, ProgramCallState::Cancelled);
    let cancellation = async {
        while h.active.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        h.ctx.cancel.cancel();
    };
    let (result, ()) = tokio::join!(h.run("await tools.read({delay:5000});"), cancellation);
    assert!(result.is_error);
    assert_eq!(h.active.load(Ordering::SeqCst), 0);
    assert_eq!(record(&result).calls[0].state, ProgramCallState::Cancelled);
}

#[tokio::test]
async fn heap_stack_and_job_loops_are_bounded_and_runtime_recovers() {
    let h = Harness::new();
    for code in [
        "return new ArrayBuffer(70 * 1024 * 1024);",
        "try { new ArrayBuffer(70 * 1024 * 1024); } catch {} return 'caught';",
        "function f() { return f(); } f();",
        "while(true) { await Promise.resolve(); }",
    ] {
        let result = h.run(code).await;
        assert!(result.is_error, "{code}: {result:?}");
        assert!(!h.run("return 'alive';").await.is_error);
    }
}

#[tokio::test]
async fn queued_jobs_do_not_hold_back_replies_completion_or_other_jobs() {
    let mut h = Harness::new();
    h.tool.budget = Duration::from_secs(3);
    for code in [
        "let text; tools.read({text:'done'}).then(t => { text = t; }); while (!text) await null; return text;",
        "(async () => { while (true) await null; })(); await null; return 'done';",
        "queueMicrotask(() => { throw new Error('ignored'); }); await null; return 'done';",
    ] {
        let result = h.run(code).await;
        assert!(!result.is_error, "{code}: {result:?}");
        assert!(
            output::text(&result).starts_with("done\n"),
            "{code}: {result:?}"
        );
    }
}

#[tokio::test]
async fn call_result_console_and_final_output_limits() {
    let h = Harness::new();
    let result = h
        .run("for (let i=0;i<201;i++) { try { await tools.ask({}); } catch {} } return 'done';")
        .await;
    assert!(!result.is_error);
    assert_eq!(record(&result).calls.len(), 200);
    let text = output::text(&result);
    assert!(text.contains("200 failed"));
    assert_eq!(
        text.lines().filter(|line| line.starts_with('✗')).count(),
        10
    );
    assert!(text.contains("190 more failed calls"));
    let result = h.run("for(let i=0;i<201;i++) await tools.read({});").await;
    assert!(result.is_error);
    assert!(output::text(&result).contains("Tool call limit exceeded"));
    let result = h
        .run("return await tools.read({text:'x',repeat:1048577});")
        .await;
    assert!(result.is_error);
    assert!(output::text(&result).contains("has already executed"));
    assert!(output::text(&result).contains("1 MiB"));
    let result = h.run("console.log('中'.repeat(10000)); return 'ok';").await;
    let text = output::text(&result);
    assert!(text.contains("console output truncated at 16 KiB"));
    assert!(text.len() < 16 * 1024 + 200);
    let result = h.run("return 'x'.repeat(100000);").await;
    let text = output::text(&result);
    assert!(text.contains("Full output:"), "{text}");
    assert!(text.len() < 52 * 1024);
}

#[tokio::test]
async fn no_host_apis_await_tools_is_harmless_and_state_is_fresh() {
    let h = Harness::new();
    let result = h.run("await tools; return [typeof require, typeof std, typeof os, typeof setTimeout, typeof fetch, typeof process, typeof tools[Symbol.iterator]];").await;
    assert!(!result.is_error);
    assert_eq!(output::text(&result).matches("undefined").count(), 7);
    assert!(h.run("return import('std');").await.is_error);
    assert!(!h.run("globalThis.saved = 1;").await.is_error);
    assert!(output::text(&h.run("return typeof saved;").await).starts_with("undefined\n"));
}

#[tokio::test]
async fn details_roundtrip_and_unicode_argument_truncation() {
    let h = Harness::new();
    let result = h
        .run("return await tools.read({text:'中'.repeat(300),nested:{list:['文'.repeat(201)]}});")
        .await;
    let run = record(&result);
    assert_eq!(run.calls[0].id, "program.1");
    assert_eq!(
        run.calls[0].arguments["text"]
            .as_str()
            .unwrap()
            .chars()
            .count(),
        200
    );
    assert_eq!(
        run.calls[0].arguments["nested"]["list"][0]
            .as_str()
            .unwrap()
            .chars()
            .count(),
        200
    );
    assert_eq!(
        serde_json::from_str::<ProgramRun>(&serde_json::to_string(&run).unwrap()).unwrap(),
        run
    );
    for state in [
        ProgramCallState::Running,
        ProgramCallState::Completed,
        ProgramCallState::Failed,
        ProgramCallState::Cancelled,
    ] {
        let value = serde_json::to_value(state).unwrap();
        assert_eq!(
            serde_json::from_value::<ProgramCallState>(value).unwrap(),
            state
        );
    }
}

#[tokio::test]
async fn invalid_json_arguments_are_counted_and_later_calls_keep_contiguous_ids() {
    let h = Harness::new();
    let result = h.run("let nested = {}; for(let i=0;i<150;i++) nested = {nested}; try { await tools.read(nested); } catch {} const cycle = {}; cycle.self = cycle; try { await tools.read(cycle); } catch {} return await tools.read({text:'alive'});").await;
    assert!(!result.is_error, "{result:?}");
    let calls = record(&result).calls;
    assert_eq!(calls.len(), 3);
    assert_eq!(calls[0].state, ProgramCallState::Failed);
    assert_eq!(calls[1].state, ProgramCallState::Failed);
    assert_eq!(calls[2].id, "program.3");
    assert_eq!(calls[2].state, ProgramCallState::Completed);
    assert!(output::text(&result).contains("1 succeeded, 2 failed"));
}

#[tokio::test]
async fn input_limits_are_checked_in_utf8_bytes() {
    let h = Harness::new();
    for args in [
        json!({"code":"中".repeat(22000)}),
        json!({"code":1}),
        json!({"code":"return 1", "timeout":0}),
        json!({"code":"return 1", "timeout":3601}),
    ] {
        assert!(
            h.tool
                .run(
                    ToolCall {
                        id: "invalid".into(),
                        name: "run_code".into(),
                        arguments: args,
                        opaque: None
                    },
                    h.ctx.clone()
                )
                .await
                .is_err()
        );
    }
}

#[tokio::test]
async fn fatal_resource_limits_cancel_pending_tools_and_user_cancel_interrupts_busy_js() {
    let h = Harness::new();
    for code in [
        "tools.read({delay:5000}); while(true){}",
        "tools.read({delay:5000}); try { new ArrayBuffer(70 * 1024 * 1024); } catch {}",
    ] {
        let result = h.run(code).await;
        assert!(result.is_error);
        assert_eq!(record(&result).calls[0].state, ProgramCallState::Cancelled);
        assert_eq!(h.active.load(Ordering::SeqCst), 0);
    }
    let mut h = Harness::new();
    h.tool.budget = JS_BUDGET;
    let cancel = async {
        tokio::time::sleep(Duration::from_millis(30)).await;
        h.ctx.cancel.cancel();
    };
    let (result, ()) = tokio::join!(h.run("while(true){}"), cancel);
    assert!(result.is_error);
    assert!(output::text(&result).contains("Operation aborted"));
}

#[tokio::test]
async fn store_load_keys_delete_persist_across_runs_in_same_session() {
    let mut h = Harness::new();
    h.tool.budget = JS_BUDGET;
    let first = h
        .run(
            "const ret = store('summary', { count: 42, tags: ['a', 'b'], empty: null, flag: false }); \
             store('alpha', 'hello'); \
             return { retType: typeof ret };",
        )
        .await;
    assert!(!first.is_error, "{first:?}");
    assert!(output::text(&first).contains("\"retType\": \"undefined\""));

    let second = h
        .run(
            "return { \
               summary: load('summary'), \
               alpha: load('alpha'), \
               missingType: typeof load('missing'), \
               keys: storeKeys() \
             };",
        )
        .await;
    assert!(!second.is_error, "{second:?}");
    let text = output::text(&second);
    let body = text.split("\n\ntool calls:").next().unwrap();
    let parsed: Value = serde_json::from_str(body).unwrap();
    assert_eq!(
        parsed,
        json!({
            "summary": { "count": 42, "tags": ["a", "b"], "empty": null, "flag": false },
            "alpha": "hello",
            "missingType": "undefined",
            "keys": ["alpha", "summary"]
        })
    );

    let third = h
        .run(
            "return { \
               deletedFirst: storeDelete('alpha'), \
               deletedAgain: storeDelete('alpha'), \
               afterDeleteType: typeof load('alpha'), \
               keys: storeKeys() \
             };",
        )
        .await;
    assert!(!third.is_error, "{third:?}");
    let body = output::text(&third);
    let body = body.split("\n\ntool calls:").next().unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(body).unwrap(),
        json!({
            "deletedFirst": true,
            "deletedAgain": false,
            "afterDeleteType": "undefined",
            "keys": ["summary"]
        })
    );
    let store_file = h.state_root().join("test").join("store.jsonl");
    assert!(store_file.is_file());
    validate_store_file(&store_file).unwrap();
}

#[tokio::test]
async fn store_isolates_different_sessions() {
    let mut h = Harness::new();
    h.tool.budget = JS_BUDGET;
    h.set_session("session-a");
    assert!(!h.run("store('secret', 'from-a');").await.is_error);

    h.set_session("session-b");
    let b_read = h
        .run("return { valType: typeof load('secret'), keys: storeKeys() };")
        .await;
    assert!(!b_read.is_error, "{b_read:?}");
    assert!(output::text(&b_read).contains("\"valType\": \"undefined\""));
    assert!(!h.run("store('secret', 'from-b');").await.is_error);

    h.set_session("session-a");
    let a_read = h.run("return load('secret');").await;
    assert!(!a_read.is_error, "{a_read:?}");
    assert!(output::text(&a_read).starts_with("from-a\n"));
}

#[tokio::test]
async fn store_reads_and_absent_deletes_are_lazy_and_do_not_create_files() {
    let mut h = Harness::new();
    h.tool.budget = JS_BUDGET;
    let res = h
        .run(
            "return { \
               missingType: typeof load('absent'), \
               keys: storeKeys(), \
               deleted: storeDelete('absent') \
             };",
        )
        .await;
    assert!(!res.is_error, "{res:?}");
    assert!(!h.home().join("state").exists());
    assert!(!h.state_root().exists());

    assert!(h.run("store('', 1);").await.is_error);
    assert!(h.run("store('k', undefined);").await.is_error);
    assert!(!h.home().join("state").exists());
}

#[tokio::test]
async fn store_rejects_invalid_keys_and_non_json_values() {
    let mut h = Harness::new();
    h.tool.budget = JS_BUDGET;
    let bad_snippets = [
        "store('', 1);",
        "store('中'.repeat(86), 1);",
        "store('bad\\nkey', 1);",
        "store('bad\\0key', 1);",
        "store(123, 1);",
        "store(null, 1);",
        "load(123);",
        "storeDelete(123);",
        "store('k', undefined);",
        "store('k');",
        "store('k', () => 1);",
        "store('k', Symbol('x'));",
        "const c = {}; c.self = c; store('k', c);",
    ];
    for code in bad_snippets {
        let res = h.run(code).await;
        assert!(res.is_error, "expected error for: {code}; got {res:?}");
    }
}

#[tokio::test]
async fn store_enforces_single_key_and_session_capacity_quotas() {
    let mut h = Harness::new();
    h.tool.budget = JS_BUDGET;
    assert!(!h.run("store('keep', 'ok');").await.is_error);

    let too_big_value = h
        .run(&format!(
            "store('huge', 'x'.repeat({}));",
            store::MAX_VALUE_BYTES + 16
        ))
        .await;
    assert!(too_big_value.is_error, "{too_big_value:?}");
    assert!(output::text(&h.run("return load('keep');").await).starts_with("ok\n"));

    let chunk = 1_900_000;
    for i in 0..4 {
        let res = h.run(&format!("store('k{i}', 'a'.repeat({chunk}));")).await;
        assert!(!res.is_error, "key k{i} failed: {res:?}");
    }
    let fifth = h.run(&format!("store('k4', 'a'.repeat({chunk}));")).await;
    assert!(fifth.is_error, "expected 8 MiB quota failure: {fifth:?}");

    let check = h
        .run("return { keys: storeKeys(), k0Len: load('k0').length, k3Len: load('k3').length };")
        .await;
    assert!(!check.is_error, "{check:?}");
    let text = output::text(&check);
    let body = text.split("\n\ntool calls:").next().unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(body).unwrap(),
        json!({
            "keys": ["k0", "k1", "k2", "k3", "keep"],
            "k0Len": chunk,
            "k3Len": chunk
        })
    );
}

#[tokio::test]
async fn store_compacts_overwrites_and_deletes_within_session_limit() {
    let mut h = Harness::new();
    h.tool.budget = JS_BUDGET;
    let chunk = 1_500_000;
    for i in 0..6 {
        let ch = char::from(b'a' + i as u8);
        let res = h
            .run(&format!("store('big', '{ch}'.repeat({chunk}));"))
            .await;
        assert!(!res.is_error, "overwrite {i} failed: {res:?}");
    }
    let session_dir = h.state_root().join("test");
    let store_file = session_dir.join("store.jsonl");
    let meta = fs::metadata(&store_file).unwrap();
    assert!(meta.len() <= store::MAX_SESSION_BYTES as u64);
    assert!(
        meta.len() < 2_000_000,
        "expected compacted file, got {}",
        meta.len()
    );
    let entries: Vec<_> = fs::read_dir(&session_dir)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(entries, vec![OsString::from("store.jsonl")]);
    validate_store_file(&store_file).unwrap();

    let loaded = h.run("return load('big').slice(0, 3);").await;
    assert!(!loaded.is_error, "{loaded:?}");
    assert!(output::text(&loaded).starts_with("fff\n"));

    assert!(!h.run("storeDelete('big');").await.is_error);
    let after = h.run("return storeKeys();").await;
    assert!(!after.is_error, "{after:?}");
    assert!(output::text(&after).starts_with("[]\n"));
}

#[tokio::test]
async fn store_recovers_from_torn_trailing_write_and_repairs_on_next_write() {
    let mut h = Harness::new();
    h.tool.budget = JS_BUDGET;
    assert!(!h.run("store('k1', 1); store('k2', 2);").await.is_error);
    let store_file = h.state_root().join("test").join("store.jsonl");

    let mut bytes = fs::read(&store_file).unwrap();
    bytes.extend_from_slice(b"{\"op\":\"set\",\"key\":\"k3\",\"value\":\"\xe4\xb8");
    fs::write(&store_file, &bytes).unwrap();
    assert!(validate_store_file(&store_file).is_err());

    let read_res = h
        .run("return { k1: load('k1'), k2: load('k2'), k3Type: typeof load('k3'), keys: storeKeys() };")
        .await;
    assert!(!read_res.is_error, "{read_res:?}");
    let body = output::text(&read_res);
    let body = body.split("\n\ntool calls:").next().unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(body).unwrap(),
        json!({ "k1": 1, "k2": 2, "k3Type": "undefined", "keys": ["k1", "k2"] })
    );
    assert_eq!(fs::read(&store_file).unwrap(), bytes);

    assert!(!h.run("store('k3', 'fixed');").await.is_error);
    validate_store_file(&store_file).unwrap();
    let after = h.run("return [load('k1'), load('k2'), load('k3')];").await;
    assert!(!after.is_error, "{after:?}");
    let body = output::text(&after);
    let body = body.split("\n\ntool calls:").next().unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(body).unwrap(),
        json!([1, 2, "fixed"])
    );
}

#[tokio::test]
async fn store_rejects_path_traversal_session_ids() {
    let mut h = Harness::new();
    h.tool.budget = JS_BUDGET;
    let long_id = "a".repeat(129);
    let bad_ids = [
        "",
        ".",
        "..",
        "../escape",
        "a/b",
        "a\\b",
        ".hidden",
        "bad\0id",
        "bad\nid",
        long_id.as_str(),
    ];
    for id in bad_ids {
        h.set_session(id);
        assert!(
            h.run("store('k', 1);").await.is_error,
            "store accepted {id:?}"
        );
        assert!(h.run("load('k');").await.is_error, "load accepted {id:?}");
        assert!(
            remove_session_store(&h.state_root(), id).is_err(),
            "remove accepted {id:?}"
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn store_rejects_symlinks_at_every_traversed_level() {
    use std::os::unix::fs::symlink;
    let outside = TestTempDir::new();
    let outside_file = outside.path().join("outside.jsonl");
    fs::write(
        &outside_file,
        "{\"op\":\"set\",\"key\":\"x\",\"value\":1}\n",
    )
    .unwrap();

    let mut h1 = Harness::new();
    h1.tool.budget = JS_BUDGET;
    symlink(outside.path(), h1.home().join("state")).unwrap();
    assert!(h1.run("store('k', 1);").await.is_error);
    assert!(h1.run("load('k');").await.is_error);
    assert!(remove_session_store(&h1.state_root(), "test").is_err());

    let mut h2 = Harness::new();
    h2.tool.budget = JS_BUDGET;
    fs::create_dir_all(h2.home().join("state")).unwrap();
    symlink(outside.path(), h2.state_root()).unwrap();
    assert!(h2.run("store('k', 1);").await.is_error);
    assert!(h2.run("storeKeys();").await.is_error);
    assert!(remove_session_store(&h2.state_root(), "test").is_err());

    let mut h3 = Harness::new();
    h3.tool.budget = JS_BUDGET;
    fs::create_dir_all(h3.state_root()).unwrap();
    symlink(outside.path(), h3.state_root().join("test")).unwrap();
    assert!(h3.run("store('k', 1);").await.is_error);
    assert!(h3.run("load('x');").await.is_error);
    assert!(remove_session_store(&h3.state_root(), "test").is_err());

    let mut h4 = Harness::new();
    h4.tool.budget = JS_BUDGET;
    fs::create_dir_all(h4.state_root().join("test")).unwrap();
    symlink(
        &outside_file,
        h4.state_root().join("test").join("store.jsonl"),
    )
    .unwrap();
    assert!(h4.run("store('k', 1);").await.is_error);
    assert!(h4.run("load('x');").await.is_error);
    assert!(h4.run("storeDelete('x');").await.is_error);
    assert!(remove_session_store(&h4.state_root(), "test").is_err());
    assert!(outside_file.exists());
}

#[cfg(unix)]
fn assert_ptc_permissions(dirs: &[&Path], store_file: &Path) {
    use std::os::unix::fs::PermissionsExt;
    for dir in dirs {
        let mode = fs::symlink_metadata(dir).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode, 0o700, "dir {}", dir.display());
    }
    let file_mode = fs::symlink_metadata(store_file)
        .unwrap()
        .permissions()
        .mode()
        & 0o7777;
    assert_eq!(file_mode, 0o600);
}

#[cfg(unix)]
#[tokio::test]
async fn store_enforces_unix_0700_dirs_and_0600_file_permissions() {
    use std::os::unix::fs::PermissionsExt;
    let mut h = Harness::new();
    h.tool.budget = JS_BUDGET;
    assert!(!h.run("store('k', { a: 1 });").await.is_error);

    let state_dir = h.home().join("state");
    let ptc_dir = h.state_root();
    let session_dir = ptc_dir.join("test");
    let store_file = session_dir.join("store.jsonl");

    assert_ptc_permissions(&[&state_dir, &ptc_dir, &session_dir], &store_file);

    fs::set_permissions(&session_dir, fs::Permissions::from_mode(0o755)).unwrap();
    fs::set_permissions(&store_file, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(!h.run("store('k2', 2);").await.is_error);
    assert_ptc_permissions(&[&session_dir], &store_file);
}

#[tokio::test]
async fn remove_session_store_safely_cleans_session_and_ignores_absent() {
    let mut h = Harness::new();
    h.tool.budget = JS_BUDGET;
    remove_session_store_for_home(h.home(), "absent-session").unwrap();
    assert!(!h.home().join("state").exists());

    h.set_session("s1");
    assert!(!h.run("store('k', 1);").await.is_error);
    h.set_session("s2");
    assert!(!h.run("store('k', 2);").await.is_error);

    remove_session_store_for_home(h.home(), "s1").unwrap();
    assert!(!h.state_root().join("s1").exists());
    assert!(h.state_root().join("s2").join("store.jsonl").is_file());

    let s2 = h.run("return load('k');").await;
    assert!(!s2.is_error, "{s2:?}");
    assert!(output::text(&s2).starts_with("2\n"));
}

#[test]
fn default_state_root_resolution_handles_env_and_fallbacks() {
    let abs = store::resolve_state_root_from(
        Some(OsString::from("/custom/tiechui")),
        Some(PathBuf::from("/users/home")),
        || Ok(PathBuf::from("/work")),
    )
    .unwrap();
    assert_eq!(abs, PathBuf::from("/custom/tiechui/state/ptc"));

    let rel = store::resolve_state_root_from(
        Some(OsString::from("rel-profile")),
        Some(PathBuf::from("/users/home")),
        || Ok(PathBuf::from("/work")),
    )
    .unwrap();
    assert_eq!(rel, PathBuf::from("/work/rel-profile/state/ptc"));

    let empty_err = store::resolve_state_root_from(
        Some(OsString::from("")),
        Some(PathBuf::from("/users/home")),
        || Ok(PathBuf::from("/work")),
    )
    .unwrap_err();
    assert!(
        empty_err.0.contains("TIECHUI_HOME must not be empty"),
        "{empty_err}"
    );

    let fallback = store::resolve_state_root_from(None, Some(PathBuf::from("/users/home")), || {
        Ok(PathBuf::from("/work"))
    })
    .unwrap();
    assert_eq!(fallback, PathBuf::from("/users/home/.tiechui/state/ptc"));

    assert!(store::resolve_state_root_from(None, None, || Ok(PathBuf::from("/work"))).is_err());
}

#[tokio::test]
async fn store_file_lock_serializes_access_and_times_out_when_held() {
    let mut h = Harness::new();
    h.tool.budget = JS_BUDGET;
    assert!(!h.run("store('k', 1);").await.is_error);

    let lock_path = h.state_root().join(".lock");
    assert!(lock_path.is_file());

    let held = tiechui_module_api::private::open_lock(&lock_path).unwrap();
    held.try_lock().unwrap();
    let releaser = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(120));
        drop(held);
    });
    let started = Instant::now();
    let read_res = h.run("return load('k');").await;
    releaser.join().unwrap();
    assert!(!read_res.is_error, "{read_res:?}");
    assert!(output::text(&read_res).starts_with("1\n"));
    assert!(started.elapsed() >= Duration::from_millis(100));

    let held = tiechui_module_api::private::open_lock(&lock_path).unwrap();
    held.try_lock().unwrap();
    let direct = store::SessionStore::new(Some(h.state_root()), "test".into(), None);
    let err = direct
        .set("k", "2", &store::StoreWait::default())
        .unwrap_err();
    assert!(err.0.contains("locked"), "{err}");
    drop(held);
}

#[tokio::test]
async fn store_sweeps_stale_temp_files_on_write_and_refuses_temp_symlinks() {
    let mut h = Harness::new();
    h.tool.budget = JS_BUDGET;
    assert!(!h.run("store('k1', 1);").await.is_error);

    let session_dir = h.state_root().join("test");
    let stale_set = session_dir.join(".store.tmp.99999.0");
    fs::write(&stale_set, "partial").unwrap();
    assert!(!h.run("store('k2', 2);").await.is_error);
    assert!(!stale_set.exists());

    let stale_del = session_dir.join(".store.tmp.99999.1");
    fs::write(&stale_del, "partial").unwrap();
    assert!(!h.run("storeDelete('k2');").await.is_error);
    assert!(!stale_del.exists());

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let outside = TestTempDir::new();
        let target = outside.path().join("keep.txt");
        fs::write(&target, "untouched").unwrap();
        let temp_link = session_dir.join(".store.tmp.99999.2");
        symlink(&target, &temp_link).unwrap();
        assert!(h.run("store('k3', 3);").await.is_error);
        assert!(target.exists());
    }
}

#[cfg(unix)]
#[tokio::test]
async fn store_delete_tightens_loosened_session_dir_and_file_permissions() {
    use std::os::unix::fs::PermissionsExt;
    let mut h = Harness::new();
    h.tool.budget = JS_BUDGET;
    assert!(!h.run("store('k', 1);").await.is_error);

    let ptc_dir = h.state_root();
    let session_dir = ptc_dir.join("test");
    let store_file = session_dir.join("store.jsonl");
    fs::set_permissions(&ptc_dir, fs::Permissions::from_mode(0o755)).unwrap();
    fs::set_permissions(&session_dir, fs::Permissions::from_mode(0o755)).unwrap();
    fs::set_permissions(&store_file, fs::Permissions::from_mode(0o644)).unwrap();

    let res = h.run("return storeDelete('k');").await;
    assert!(!res.is_error, "{res:?}");
    assert!(output::text(&res).starts_with("true\n"));
    assert_ptc_permissions(&[&ptc_dir, &session_dir], &store_file);
}

#[tokio::test]
async fn ptc_module_for_home_routes_store_to_explicit_home() {
    let temp = TestTempDir::new();
    let mut registry = Registry::default();
    PtcModule::for_home(temp.path())
        .register(&mut registry, &ModuleConfig::default())
        .unwrap();
    let run_code = registry.tools().get("run_code").unwrap();
    let ctx = make_test_context(
        registry,
        Arc::new(Mutex::new(vec![])),
        Arc::new(Mutex::new(None)),
        SessionEpoch(1),
        "explicit-home",
    );
    let output = run_code
        .run(
            ToolCall {
                id: "call".into(),
                name: "run_code".into(),
                arguments: json!({"code": "store('k', 7); return load('k');"}),
                opaque: None,
            },
            ctx,
        )
        .await
        .unwrap();
    assert!(!output.is_error, "{output:?}");
    assert!(output::text(&output).starts_with("7\n"));
    assert!(
        temp.path()
            .join("state")
            .join("ptc")
            .join("explicit-home")
            .join("store.jsonl")
            .is_file()
    );
}

#[tokio::test]
async fn store_respects_cancellation_and_description_documents_store_apis() {
    let h = Harness::new();
    let desc = &h.tool.spec.description;
    assert!(desc.contains("store("));
    assert!(desc.contains("load("));
    assert!(desc.contains("storeKeys("));
    assert!(desc.contains("storeDelete("));
    assert!(!desc.contains("nothing persists between runs"));

    h.ctx.cancel.cancel();
    let res = h.run("store('k', 1);").await;
    assert!(res.is_error);
    assert!(output::text(&res).contains("Operation aborted"));
}

struct StaticTool {
    spec: ToolSpec,
    source: Option<String>,
    output: ToolOutput,
}

#[async_trait]
impl Tool for StaticTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }
    fn programmatic(&self) -> bool {
        true
    }
    fn source(&self) -> Option<String> {
        self.source.clone()
    }
    fn concurrency(&self, _: &Value) -> Concurrency {
        Concurrency::Shared
    }
    async fn run(&self, _: ToolCall, _: ToolContext) -> Result<ToolOutput, ToolError> {
        Ok(self.output.clone())
    }
}

fn harness_with_tools(extra: Vec<Arc<dyn Tool>>) -> Harness {
    Harness::with_tools(extra, JS_BUDGET)
}

fn static_tool(name: &str, source: Option<&str>, output: ToolOutput) -> Arc<dyn Tool> {
    Arc::new(StaticTool {
        spec: ToolSpec {
            name: name.into(),
            description: String::new(),
            input_schema: json!({"type": "object"}),
        },
        source: source.map(str::to_owned),
        output,
    })
}

#[tokio::test]
async fn mcp_structured_content_resolves_to_js_object_and_deduplicates_equivalent_text() {
    let pre_deduped = static_tool(
        "mcp__demo__list",
        Some("MCP server: demo"),
        ToolOutput {
            content: vec![Content::Text {
                text: "{\"items\":[1,2,3]}".into(),
                opaque: None,
            }],
            structured_content: Some(json!({
                "structuredContent": { "items": [1, 2, 3] }
            })),
            ..Default::default()
        },
    );
    let raw_with_fallback = static_tool(
        "mcp__demo__list_raw",
        Some("MCP server: demo"),
        ToolOutput {
            content: vec![Content::Text {
                text: "{\"items\":[1,2,3]}".into(),
                opaque: None,
            }],
            structured_content: Some(json!({
                "structuredContent": { "items": [1, 2, 3] },
                "content": [{ "type": "text", "text": "{\"items\":[1,2,3]}" }],
                "isError": false
            })),
            ..Default::default()
        },
    );
    let h = harness_with_tools(vec![pre_deduped, raw_with_fallback]);

    for tool_name in ["mcp__demo__list", "mcp__demo__list_raw"] {
        let len_res = h
            .run(&format!(
                "const r = await tools.{tool_name}(); return r.items.length;"
            ))
            .await;
        assert!(!len_res.is_error, "{tool_name}: {len_res:?}");
        assert_eq!(output::text(&len_res), "3\n\ntool calls: 1 succeeded");

        let direct_res = h.run(&format!("return await tools.{tool_name}();")).await;
        assert!(!direct_res.is_error, "{tool_name}: {direct_res:?}");
        assert_eq!(
            output::text(&direct_res),
            "{\n  \"items\": [\n    1,\n    2,\n    3\n  ]\n}\n\ntool calls: 1 succeeded"
        );
    }
}

#[tokio::test]
async fn mcp_structured_content_deduplicates_key_order_and_whitespace_variants() {
    let reordered = static_tool(
        "mcp__demo__reordered",
        Some("MCP server: demo"),
        ToolOutput {
            content: vec![Content::Text {
                text: "{\n  \"a\": { \"x\": 1.0, \"y\": true },\n  \"b\": 2\n}".into(),
                opaque: None,
            }],
            structured_content: Some(json!({
                "structuredContent": { "b": 2, "a": { "y": true, "x": 1 } },
                "content": [{
                    "type": "text",
                    "text": "{\n  \"a\": { \"x\": 1.0, \"y\": true },\n  \"b\": 2\n}"
                }],
                "isError": false
            })),
            ..Default::default()
        },
    );
    let h = harness_with_tools(vec![reordered]);
    let res = h
        .run("const r = await tools.mcp__demo__reordered(); return { isObj: typeof r === 'object', value: r };")
        .await;
    assert!(!res.is_error, "{res:?}");
    let text = output::text(&res);
    let body = text.split("\n\ntool calls:").next().unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(body).unwrap(),
        json!({ "isObj": true, "value": { "a": { "x": 1, "y": true }, "b": 2 } })
    );
}

#[tokio::test]
async fn mcp_structured_content_retains_non_equivalent_content_without_is_error_false() {
    let prose = static_tool(
        "mcp__demo__prose",
        Some("MCP server: demo"),
        ToolOutput {
            content: vec![Content::Text {
                text: "Summary: 3 items".into(),
                opaque: None,
            }],
            structured_content: Some(json!({
                "structuredContent": { "items": [1, 2, 3] },
                "content": [{ "type": "text", "text": "Summary: 3 items" }],
                "isError": false
            })),
            ..Default::default()
        },
    );
    let mismatch = static_tool(
        "mcp__demo__mismatch",
        Some("MCP server: demo"),
        ToolOutput {
            content: vec![Content::Text {
                text: "{\"items\":[1,2,4]}".into(),
                opaque: None,
            }],
            structured_content: Some(json!({
                "structuredContent": { "items": [1, 2, 3] },
                "content": [{ "type": "text", "text": "{\"items\":[1,2,4]}" }],
                "isError": false
            })),
            ..Default::default()
        },
    );
    let h = harness_with_tools(vec![prose, mismatch]);

    let prose_res = h
        .run("const r = await tools.mcp__demo__prose(); return { len: r.structuredContent.items.length, text: r.content[0].text, hasIsError: 'isError' in r };")
        .await;
    assert!(!prose_res.is_error, "{prose_res:?}");
    let body = output::text(&prose_res);
    let body = body.split("\n\ntool calls:").next().unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(body).unwrap(),
        json!({ "len": 3, "text": "Summary: 3 items", "hasIsError": false })
    );

    let mismatch_res = h.run("return await tools.mcp__demo__mismatch();").await;
    assert!(!mismatch_res.is_error, "{mismatch_res:?}");
    let body = output::text(&mismatch_res);
    let body = body.split("\n\ntool calls:").next().unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(body).unwrap(),
        json!({
            "structuredContent": { "items": [1, 2, 3] },
            "content": [{ "type": "text", "text": "{\"items\":[1,2,4]}" }]
        })
    );
}

#[tokio::test]
async fn mcp_plain_text_and_non_mcp_tools_stay_strings() {
    let mcp_plain = static_tool(
        "mcp__demo__plain",
        Some("MCP server: demo"),
        ToolOutput {
            content: vec![Content::Text {
                text: "{\"items\":[1,2,3]}".into(),
                opaque: None,
            }],
            structured_content: Some(json!({
                "content": [{ "type": "text", "text": "{\"items\":[1,2,3]}" }]
            })),
            ..Default::default()
        },
    );
    let non_mcp = static_tool(
        "builtin_structured",
        None,
        ToolOutput {
            content: vec![Content::Text {
                text: "plain text".into(),
                opaque: None,
            }],
            structured_content: Some(json!({
                "structuredContent": { "items": [1, 2, 3] }
            })),
            ..Default::default()
        },
    );
    let mcp_resources = static_tool(
        "read_mcp_resource",
        Some("MCP resources"),
        ToolOutput {
            content: vec![Content::Text {
                text: "resource body".into(),
                opaque: None,
            }],
            structured_content: Some(json!({
                "structuredContent": { "items": [1, 2, 3] }
            })),
            ..Default::default()
        },
    );
    let h = harness_with_tools(vec![mcp_plain, non_mcp, mcp_resources]);

    let res = h
        .run(
            "const a = await tools.mcp__demo__plain(); \
             const c = await tools.builtin_structured(); \
             const d = await tools.read_mcp_resource(); \
             return { \
               aType: typeof a, aVal: a, \
               cType: typeof c, cVal: c, \
               dType: typeof d, dVal: d \
             };",
        )
        .await;
    assert!(!res.is_error, "{res:?}");
    let body = output::text(&res);
    let body = body.split("\n\ntool calls:").next().unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(body).unwrap(),
        json!({
            "aType": "string", "aVal": "{\"items\":[1,2,3]}",
            "cType": "string", "cVal": "plain text",
            "dType": "string", "dVal": "resource body"
        })
    );
}

#[tokio::test]
async fn mcp_errors_and_oversized_structured_payloads_reject_properly() {
    let failing = static_tool(
        "mcp__demo__fail",
        Some("MCP server: demo"),
        ToolOutput {
            is_error: true,
            content: vec![Content::Text {
                text: "server denied request".into(),
                opaque: None,
            }],
            structured_content: Some(json!({
                "isError": true,
                "structuredContent": { "code": 403 }
            })),
            ..Default::default()
        },
    );
    let oversized = static_tool(
        "mcp__demo__huge",
        Some("MCP server: demo"),
        ToolOutput {
            content: vec![Content::Text {
                text: "Warning: truncated output".into(),
                opaque: None,
            }],
            structured_content: Some(json!({
                "structuredContent": { "blob": "x".repeat(MAX_RESULT + 1) }
            })),
            ..Default::default()
        },
    );
    let h = harness_with_tools(vec![failing, oversized]);

    let err_res = h
        .run("try { await tools.mcp__demo__fail(); return 'unexpected'; } catch (e) { return { msg: e.message, tool: e.tool }; }")
        .await;
    assert!(!err_res.is_error, "{err_res:?}");
    let body = output::text(&err_res);
    let body = body.split("\n\ntool calls:").next().unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(body).unwrap(),
        json!({ "msg": "server denied request", "tool": "mcp__demo__fail" })
    );

    let huge_res = h.run("return await tools.mcp__demo__huge();").await;
    assert!(huge_res.is_error, "{huge_res:?}");
    let text = output::text(&huge_res);
    assert!(text.contains("has already executed"), "{text}");
    assert!(text.contains("1 MiB"), "{text}");
    assert!(h.tool.spec.description.contains("structuredContent"));
}

struct SignatureTool {
    spec: ToolSpec,
    programmatic: bool,
    source: Option<String>,
}

#[async_trait]
impl Tool for SignatureTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }
    fn programmatic(&self) -> bool {
        self.programmatic
    }
    fn source(&self) -> Option<String> {
        self.source.clone()
    }
    fn concurrency(&self, _: &Value) -> Concurrency {
        Concurrency::Shared
    }
    async fn run(&self, _: ToolCall, _: ToolContext) -> Result<ToolOutput, ToolError> {
        Ok(ToolOutput::text("ok"))
    }
}

fn sig_tool(
    name: &str,
    input_schema: Value,
    programmatic: bool,
    source: Option<&str>,
) -> Arc<dyn Tool> {
    Arc::new(SignatureTool {
        spec: ToolSpec {
            name: name.into(),
            description: format!("desc for {name}"),
            input_schema,
        },
        programmatic,
        source: source.map(str::to_owned),
    })
}

#[test]
fn signatures_snapshot_for_builtin_and_nested_mcp_schemas() {
    let read_schema = json!({
        "type": "object",
        "required": ["path"],
        "properties": {
            "path": {"type": "string"},
            "offset": {"type": "number"},
            "limit": {"type": "number"},
            "column": {"type": "integer", "minimum": 1},
            "maxChars": {"type": "integer", "minimum": 1, "maximum": 8192}
        }
    });
    assert_eq!(
        signatures::render_tool_signature("read", &read_schema, false).as_deref(),
        Some(
            "tools.read(args: { column?: number; limit?: number; maxChars?: number; offset?: number; path: string }): Promise<string>;"
        )
    );

    let bash_schema = json!({
        "type": "object",
        "required": ["command"],
        "properties": {
            "command": {"type": "string"},
            "timeout": {"type": "number"}
        }
    });
    assert_eq!(
        signatures::render_tool_signature("bash", &bash_schema, false).as_deref(),
        Some("tools.bash(args: { command: string; timeout?: number }): Promise<string>;")
    );

    let edit_schema = json!({
        "type": "object",
        "required": ["path", "edits"],
        "properties": {
            "path": {"type": "string"},
            "edits": {
                "type": "array",
                "items": {
                    "type": "object",
                    "required": ["oldText", "newText"],
                    "properties": {
                        "oldText": {"type": "string"},
                        "newText": {"type": "string"}
                    }
                }
            }
        }
    });
    assert_eq!(
        signatures::render_tool_signature("edit", &edit_schema, false).as_deref(),
        Some(
            "tools.edit(args: { edits: { newText: string; oldText: string }[]; path: string }): Promise<string>;"
        )
    );

    let grep_schema = json!({
        "type": "object",
        "required": ["pattern"],
        "properties": {
            "pattern": {"type": "string"},
            "outputMode": {
                "anyOf": [
                    {"type": "string", "const": "content"},
                    {"type": "string", "const": "files_with_matches"},
                    {"type": "string", "const": "count"}
                ]
            },
            "ignoreCase": {"type": "boolean"}
        }
    });
    assert_eq!(
        signatures::render_tool_signature("grep", &grep_schema, false).as_deref(),
        Some(
            "tools.grep(args: { ignoreCase?: boolean; outputMode?: \"content\" | \"files_with_matches\" | \"count\"; pattern: string }): Promise<string>;"
        )
    );

    let ls_schema = json!({
        "type": "object",
        "properties": {
            "path": {"type": "string"},
            "limit": {"type": "integer", "minimum": 1}
        }
    });
    assert_eq!(
        signatures::render_tool_signature("ls", &ls_schema, false).as_deref(),
        Some("tools.ls(args?: { limit?: number; path?: string }): Promise<string>;")
    );

    let nested_mcp_schema = json!({
        "$defs": {
            "Filter": {
                "type": "object",
                "required": ["field"],
                "properties": {
                    "field": {"type": "string"},
                    "op": {"enum": ["eq", "neq", "gt", "eq"]},
                    "value": {"type": ["string", "number", "boolean", "null"]}
                }
            },
            "a/b~c": {"const": 42}
        },
        "definitions": {
            "Tag": {"type": "string"}
        },
        "type": "object",
        "required": ["query"],
        "properties": {
            "query": {"type": "string"},
            "filter": {"$ref": "#/$defs/Filter"},
            "escaped": {"$ref": "#/$defs/a~1b~0c"},
            "tags": {"type": "array", "items": {"$ref": "#/definitions/Tag"}},
            "pair": {"type": "array", "prefixItems": [{"type": "string"}, {"type": "integer"}]},
            "legacyTuple": {"type": "array", "items": [{"type": "boolean"}, {"type": "null"}]},
            "mode": {"oneOf": [{"const": "fast"}, {"const": "full"}]},
            "merged": {
                "allOf": [
                    {"type": "object", "required": ["a"], "properties": {"a": {"type": "string"}}},
                    {"type": "object", "properties": {"b": {"type": "number"}}}
                ]
            },
            "extras": {
                "type": "object",
                "properties": {"fixed": {"type": "boolean"}},
                "additionalProperties": {"type": "string"}
            }
        }
    });
    assert_eq!(
        signatures::render_tool_signature("mcp__demo__query_records", &nested_mcp_schema, true)
            .as_deref(),
        Some(
            "tools.mcp__demo__query_records(args: { escaped?: 42; extras?: { fixed?: boolean; [key: string]: string }; filter?: { field: string; op?: \"eq\" | \"neq\" | \"gt\"; value?: string | number | boolean | null }; legacyTuple?: [boolean, null]; merged?: { a: string } & { b?: number }; mode?: \"fast\" | \"full\"; pair?: [string, number]; query: string; tags?: string[] }): Promise<unknown>;"
        )
    );
}

#[test]
fn signatures_are_deterministic_across_property_and_tool_orders() {
    let schema_a: Value = serde_json::from_str(
        r#"{"type":"object","required":["z","a"],"properties":{"z":{"type":"boolean"},"m":{"type":"number"},"a":{"type":"string"}}}"#,
    )
    .unwrap();
    let schema_b: Value = serde_json::from_str(
        r#"{"properties":{"a":{"type":"string"},"z":{"type":"boolean"},"m":{"type":"number"}},"required":["a","z"],"type":"object"}"#,
    )
    .unwrap();
    assert_eq!(
        signatures::render_type(&schema_a),
        signatures::render_type(&schema_b)
    );
    assert_eq!(
        signatures::render_type(&schema_a),
        "{ a: string; m?: number; z: boolean }"
    );

    let t_bash = sig_tool(
        "bash",
        json!({"type":"object","required":["command"],"properties":{"command":{"type":"string"}}}),
        true,
        None,
    );
    let t_read = sig_tool(
        "read",
        json!({"type":"object","required":["path"],"properties":{"path":{"type":"string"}}}),
        true,
        None,
    );
    let t_mcp = sig_tool(
        "mcp__demo__list",
        json!({"type":"object"}),
        true,
        Some("MCP server: demo"),
    );
    let t_run = sig_tool("run_code", json!({"type":"object"}), false, None);

    let callable_1 = vec![t_mcp.clone(), t_run.clone(), t_read.clone(), t_bash.clone()];
    let mut specs_1: Vec<_> = callable_1.iter().map(|t| t.spec().clone()).collect();
    signatures::SignaturesTransform.transform(&callable_1, &mut specs_1);

    let callable_2 = vec![t_bash, t_read, t_mcp, t_run];
    let mut specs_2: Vec<_> = callable_2.iter().map(|t| t.spec().clone()).collect();
    signatures::SignaturesTransform.transform(&callable_2, &mut specs_2);

    let desc_1 = &specs_1
        .iter()
        .find(|s| s.name == "run_code")
        .unwrap()
        .description;
    let desc_2 = &specs_2
        .iter()
        .find(|s| s.name == "run_code")
        .unwrap()
        .description;
    assert_eq!(desc_1, desc_2);
}

#[test]
fn signatures_handle_recursive_refs_deep_nesting_and_diamond_dags() {
    let self_cycle = json!({"$ref": "#"});
    assert_eq!(signatures::render_type(&self_cycle), "unknown");

    let linked_list = json!({
        "$defs": {
            "Node": {
                "type": "object",
                "required": ["value"],
                "properties": {
                    "value": {"type": "string"},
                    "next": {"$ref": "#/$defs/Node"}
                }
            }
        },
        "type": "object",
        "properties": {
            "head": {"$ref": "#/$defs/Node"}
        }
    });
    assert_eq!(
        signatures::render_type(&linked_list),
        "{ head?: { next?: unknown; value: string } }"
    );

    let mutual_cycle = json!({
        "$defs": {
            "A": {"type": "object", "properties": {"b": {"$ref": "#/$defs/B"}}},
            "B": {"type": "object", "properties": {"a": {"$ref": "#/$defs/A"}}}
        },
        "$ref": "#/$defs/A"
    });
    assert_eq!(
        signatures::render_type(&mutual_cycle),
        "{ b?: { a?: unknown } }"
    );

    let unresolved = json!({
        "type": "object",
        "properties": {
            "missing": {"$ref": "#/$defs/DoesNotExist"},
            "external": {"$ref": "https://example.com/schema.json"}
        }
    });
    assert_eq!(
        signatures::render_type(&unresolved),
        "{ external?: unknown; missing?: unknown }"
    );

    let dag_reuse = json!({
        "$defs": {
            "Item": {"type": "object", "required": ["id"], "properties": {"id": {"type": "integer"}}}
        },
        "type": "object",
        "properties": {
            "left": {"$ref": "#/$defs/Item"},
            "right": {"$ref": "#/$defs/Item"}
        }
    });
    assert_eq!(
        signatures::render_type(&dag_reuse),
        "{ left?: { id: number }; right?: { id: number } }"
    );

    let mut deep = json!({"type": "string"});
    for _ in 0..=(signatures::MAX_DEPTH + 4) {
        deep = json!({"type": "object", "properties": {"child": deep}});
    }
    let deep_rendered = signatures::render_type(&deep);
    assert!(deep_rendered.contains("unknown"), "{deep_rendered}");
    assert!(!deep_rendered.contains("string"), "{deep_rendered}");

    let mut defs = serde_json::Map::new();
    defs.insert("L0".into(), json!({"type": "string"}));
    for level in 1..=7 {
        let prev = format!("#/$defs/L{}", level - 1);
        let mut props = serde_json::Map::new();
        for branch in 0..8 {
            props.insert(format!("b{branch}"), json!({"$ref": prev}));
        }
        defs.insert(
            format!("L{level}"),
            json!({"type": "object", "properties": props}),
        );
    }
    let diamond = json!({"$defs": defs, "$ref": "#/$defs/L7"});
    let sig = signatures::render_tool_signature("mcp__demo__diamond", &diamond, true).unwrap();
    assert!(sig.len() <= signatures::MAX_TOOL_BYTES, "len={}", sig.len());
}

#[test]
fn signatures_quote_special_property_keys_and_tool_names() {
    let schema = json!({
        "type": "object",
        "required": ["x-api-key", ""],
        "properties": {
            "x-api-key": {"type": "string"},
            "with space": {"type": "number"},
            "123": {"type": "boolean"},
            "": {"type": "null"},
            "a\"b\\c": {"type": "string"},
            "$valid_1": {"type": "integer"}
        }
    });
    assert_eq!(
        signatures::render_type(&schema),
        r#"{ "": null; $valid_1?: number; "123"?: boolean; "a\"b\\c"?: string; "with space"?: number; "x-api-key": string }"#
    );
    assert_eq!(
        signatures::render_tool_signature("my-tool.v1", &json!({"type": "object"}), false)
            .as_deref(),
        Some(r#"tools["my-tool.v1"](args?: Record<string, unknown>): Promise<string>;"#)
    );
    assert_eq!(
        signatures::render_tool_signature("bad \"name\"\\1", &json!({"type": "object"}), true)
            .as_deref(),
        Some(r#"tools["bad \"name\"\\1"](args?: Record<string, unknown>): Promise<unknown>;"#)
    );
}

#[test]
fn signatures_handle_empty_boolean_and_precedence_schemas() {
    assert_eq!(signatures::render_type(&json!({})), "unknown");
    assert_eq!(
        signatures::render_tool_signature("any_input", &json!({}), false).as_deref(),
        Some("tools.any_input(args?: unknown): Promise<string>;")
    );
    assert_eq!(
        signatures::render_type(&json!({"type": "object"})),
        "Record<string, unknown>"
    );
    assert_eq!(
        signatures::render_type(
            &json!({"type": "object", "properties": {}, "additionalProperties": false})
        ),
        "{}"
    );
    assert_eq!(
        signatures::render_type(
            &json!({"type": "object", "additionalProperties": {"type": "number"}})
        ),
        "Record<string, number>"
    );
    assert_eq!(signatures::render_type(&json!(true)), "unknown");
    assert_eq!(signatures::render_type(&json!(false)), "never");
    assert_eq!(signatures::render_type(&json!({"enum": []})), "never");
    assert_eq!(
        signatures::render_type(&json!({"type": "array"})),
        "unknown[]"
    );
    assert_eq!(
        signatures::render_type(&json!({
            "type": "array",
            "items": {"anyOf": [{"type": "string"}, {"type": "number"}]}
        })),
        "(string | number)[]"
    );
    assert_eq!(
        signatures::render_type(&json!({
            "type": "array",
            "items": {
                "allOf": [
                    {"type": "object", "properties": {"a": {"type": "string"}}},
                    {"type": "object", "properties": {"b": {"type": "number"}}}
                ]
            }
        })),
        "({ a?: string } & { b?: number })[]"
    );
    assert_eq!(
        signatures::render_type(&json!({
            "type": "array",
            "items": {"type": "object", "properties": {"x": {"type": ["string", "null"]}}}
        })),
        "{ x?: string | null }[]"
    );
    assert_eq!(
        signatures::render_type(&json!({
            "type": "array",
            "items": {"const": "a | b"}
        })),
        "\"a | b\"[]"
    );
    assert_eq!(
        signatures::render_type(&json!({
            "allOf": [
                {"anyOf": [{"type": "string"}, {"type": "number"}]},
                {"const": "x"}
            ]
        })),
        "(string | number) & \"x\""
    );
}

#[test]
fn signatures_enforce_per_tool_and_total_catalog_byte_caps() {
    let mut big_props = serde_json::Map::new();
    for i in 0..80 {
        big_props.insert(
            format!("field_{i:03}_description_key"),
            json!({"type": "string"}),
        );
    }
    let big_schema = json!({"type": "object", "properties": big_props});
    let bounded = signatures::render_tool_signature("mcp__demo__wide", &big_schema, true).unwrap();
    assert_eq!(
        bounded,
        "tools.mcp__demo__wide(args?: Record<string, unknown>): Promise<unknown>;"
    );
    assert!(bounded.len() <= signatures::MAX_TOOL_BYTES);

    let unicode_name = "工具名".repeat(400);
    assert_eq!(
        signatures::render_tool_signature(&unicode_name, &json!({"type": "object"}), true),
        None
    );

    let mut rich_props = serde_json::Map::new();
    for i in 0..25 {
        rich_props.insert(format!("param_{i:02}"), json!({"type": "string"}));
    }
    let rich_schema = json!({"type": "object", "required": ["param_00"], "properties": rich_props});
    let mut moderate_callable: Vec<Arc<dyn Tool>> = (0..28)
        .map(|i| {
            sig_tool(
                &format!("mcp__demo__tool_{i:02}"),
                rich_schema.clone(),
                true,
                Some("MCP server: demo"),
            )
        })
        .collect();
    moderate_callable.push(sig_tool("run_code", json!({"type": "object"}), false, None));
    let mut moderate_specs: Vec<_> = moderate_callable.iter().map(|t| t.spec().clone()).collect();
    let base_len = moderate_specs
        .iter()
        .find(|s| s.name == "run_code")
        .unwrap()
        .description
        .len();
    signatures::SignaturesTransform.transform(&moderate_callable, &mut moderate_specs);
    let moderate_desc = &moderate_specs
        .iter()
        .find(|s| s.name == "run_code")
        .unwrap()
        .description;
    let moderate_added = &moderate_desc[base_len..];
    assert!(
        moderate_added.len() <= signatures::MAX_CATALOG_BYTES,
        "moderate added {} > {}",
        moderate_added.len(),
        signatures::MAX_CATALOG_BYTES
    );
    assert!(moderate_added.contains("tools.mcp__demo__tool_00(args: {"));
    assert!(moderate_added.contains("tools.mcp__demo__tool_27(args: Record<string, unknown>)"));

    let mut massive_callable: Vec<Arc<dyn Tool>> = (0..300)
        .map(|i| {
            sig_tool(
                &format!("mcp__demo__many_{i:03}"),
                json!({"type": "object", "properties": {"id": {"type": "string"}}}),
                true,
                Some("MCP server: demo"),
            )
        })
        .collect();
    massive_callable.push(sig_tool("run_code", json!({"type": "object"}), false, None));
    let mut massive_specs: Vec<_> = massive_callable.iter().map(|t| t.spec().clone()).collect();
    signatures::SignaturesTransform.transform(&massive_callable, &mut massive_specs);
    let massive_desc = &massive_specs
        .iter()
        .find(|s| s.name == "run_code")
        .unwrap()
        .description;
    let massive_added = &massive_desc[base_len..];
    assert!(
        massive_added.len() <= signatures::MAX_CATALOG_BYTES,
        "massive added {} > {}",
        massive_added.len(),
        signatures::MAX_CATALOG_BYTES
    );
    assert!(massive_added.contains("// ... +"), "{massive_added}");
    assert!(massive_added.contains("more tools"), "{massive_added}");
}

#[test]
fn signatures_transform_wires_ptc_module_respects_deferral_and_filters_control_tools() {
    let mut config = ModuleConfig::default();
    let module = PtcModule::default();
    let enabled = Registry::from_modules(&[&module], &config).unwrap();
    assert_eq!(enabled.tool_transforms().len(), 1);
    let raw_run_code = enabled.tools().get("run_code").unwrap();
    let raw_desc = &raw_run_code.spec().description;
    assert!(!raw_desc.contains("Available programmatic tools (ALL_TOOLS):"));

    config.modules.insert("ptc".into(), false);
    let disabled = Registry::from_modules(&[&module], &config).unwrap();
    assert!(disabled.tool_transforms().is_empty());

    let read = sig_tool(
        "read",
        json!({"type": "object", "required": ["path"], "properties": {"path": {"type": "string"}}}),
        true,
        None,
    );
    let mcp_visible = sig_tool(
        "mcp__demo__visible",
        json!({"type": "object", "properties": {"q": {"type": "string"}}}),
        true,
        Some("MCP server: demo"),
    );
    let mcp_resource = sig_tool(
        "read_mcp_resource",
        json!({"type": "object", "required": ["uri"], "properties": {"uri": {"type": "string"}}}),
        true,
        Some("MCP resources"),
    );
    let mcp_deferred_1 = sig_tool(
        "mcp__demo__deferred_1",
        json!({"type": "object", "properties": {"secret": {"type": "string"}}}),
        true,
        Some("MCP server: demo"),
    );
    let mcp_deferred_2 = sig_tool(
        "mcp__demo__deferred_2",
        json!({"type": "object", "properties": {"other": {"type": "number"}}}),
        true,
        Some("MCP server: demo"),
    );
    let ask = sig_tool("ask", json!({"type": "object"}), false, None);
    let tool_search = sig_tool("tool_search", json!({"type": "object"}), false, None);
    let call_tool = sig_tool("call_tool", json!({"type": "object"}), false, None);
    let run_code = enabled.tools().get("run_code").unwrap();

    let callable = vec![
        read.clone(),
        mcp_visible.clone(),
        mcp_resource.clone(),
        mcp_deferred_1,
        mcp_deferred_2,
        ask.clone(),
        tool_search.clone(),
        call_tool.clone(),
        run_code.clone(),
    ];
    let mut specs = vec![
        read.spec().clone(),
        mcp_visible.spec().clone(),
        mcp_resource.spec().clone(),
        ask.spec().clone(),
        tool_search.spec().clone(),
        call_tool.spec().clone(),
        run_code.spec().clone(),
    ];
    enabled.tool_transforms()[0].transform(&callable, &mut specs);
    let run_desc = &specs
        .iter()
        .find(|s| s.name == "run_code")
        .unwrap()
        .description;
    assert!(run_desc.contains("Available programmatic tools (ALL_TOOLS):"));
    assert!(run_desc.contains("tools.read(args: { path: string }): Promise<string>;"));
    assert!(
        run_desc.contains("tools.mcp__demo__visible(args?: { q?: string }): Promise<unknown>;")
    );
    assert!(run_desc.contains("tools.read_mcp_resource(args: { uri: string }): Promise<string>;"));
    assert!(!run_desc.contains("tools.ask"));
    assert!(!run_desc.contains("tools.run_code"));
    assert!(!run_desc.contains("tools.tool_search"));
    assert!(!run_desc.contains("tools.call_tool"));
    assert!(!run_desc.contains("mcp__demo__deferred_1"));
    assert!(!run_desc.contains("mcp__demo__deferred_2"));
    assert!(
        run_desc
            .contains("// 2 deferred tools from tool_search are also callable via tools.<name>."),
        "{run_desc}"
    );

    let mut without_run_code = vec![read.spec().clone(), ask.spec().clone()];
    let before = without_run_code.clone();
    enabled.tool_transforms()[0].transform(&callable, &mut without_run_code);
    assert_eq!(without_run_code, before);

    let mut no_programmatic_specs = vec![ask.spec().clone(), run_code.spec().clone()];
    let before_desc = run_code.spec().description.clone();
    enabled.tool_transforms()[0]
        .transform(&[ask.clone(), run_code.clone()], &mut no_programmatic_specs);
    assert_eq!(
        no_programmatic_specs
            .iter()
            .find(|s| s.name == "run_code")
            .unwrap()
            .description,
        before_desc
    );

    let one_deferred = sig_tool(
        "mcp__demo__only_deferred",
        json!({"type": "object"}),
        true,
        Some("MCP server: demo"),
    );
    let mut deferred_only_specs = vec![run_code.spec().clone()];
    enabled.tool_transforms()[0]
        .transform(&[one_deferred, run_code.clone()], &mut deferred_only_specs);
    let deferred_only_desc = &deferred_only_specs[0].description;
    assert!(deferred_only_desc.contains("Available programmatic tools (ALL_TOOLS):"));
    assert!(
        deferred_only_desc
            .contains("// 1 deferred tool from tool_search is also callable via tools.<name>."),
        "{deferred_only_desc}"
    );
}

#[tokio::test]
async fn store_rejects_unreplayable_deep_json_without_corrupting_existing_keys() {
    let mut h = Harness::new();
    h.tool.budget = JS_BUDGET;
    assert!(!h.run("store('alive', 1);").await.is_error);

    let deep_json = format!("{}0{}", "[".repeat(127), "]".repeat(127));
    assert!(serde_json::from_str::<Value>(&deep_json).is_ok());

    let direct = store::SessionStore::new(Some(h.state_root()), "test".into(), None);
    let err = direct
        .set("deep", &deep_json, &store::StoreWait::default())
        .unwrap_err();
    assert!(err.0.contains("recursion"), "{err}");

    let js_deep = h
        .run("let v = 0; for (let i = 0; i < 127; i++) v = [v]; store('deep', v);")
        .await;
    assert!(js_deep.is_error, "{js_deep:?}");

    let verify = h
        .run(
            "const alive = load('alive'); \
             const keysBefore = storeKeys(); \
             store('after', 2); \
             const deleted = storeDelete('alive'); \
             return { alive, keysBefore, after: load('after'), deleted, keysAfter: storeKeys() };",
        )
        .await;
    assert!(!verify.is_error, "{verify:?}");
    let body = output::text(&verify);
    let body = body.split("\n\ntool calls:").next().unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(body).unwrap(),
        json!({
            "alive": 1,
            "keysBefore": ["alive"],
            "after": 2,
            "deleted": true,
            "keysAfter": ["after"]
        })
    );
    validate_store_file(&h.state_root().join("test").join("store.jsonl")).unwrap();
}

#[tokio::test]
async fn store_binds_and_verifies_session_path_ownership() {
    let mut h = Harness::new();
    h.tool.budget = JS_BUDGET;
    h.set_session("shared-id");
    let orig = h.home().join("sessions").join("orig.jsonl");
    let copy = h.home().join("sessions").join("copy.jsonl");
    fs::create_dir_all(orig.parent().unwrap()).unwrap();
    fs::write(&orig, "{}\n").unwrap();
    fs::write(&copy, "{}\n").unwrap();

    h.set_session_path(Some(orig.clone()));
    assert!(!h.run("store('secret', 42);").await.is_error);
    let store_file = h.state_root().join("shared-id").join("store.jsonl");
    validate_store_file(&store_file).unwrap();

    h.set_session_path(Some(copy.clone()));
    for code in [
        "load('secret');",
        "store('hijack', 1);",
        "storeKeys();",
        "storeDelete('secret');",
    ] {
        let res = h.run(code).await;
        assert!(res.is_error, "copy session should fail for {code}: {res:?}");
        assert!(
            output::text(&res).contains("belongs to a different session file"),
            "{code}: {}",
            output::text(&res)
        );
    }

    h.set_session_path(Some(orig.clone()));
    let intact = h.run("return load('secret');").await;
    assert!(!intact.is_error, "{intact:?}");
    assert!(output::text(&intact).starts_with("42\n"));

    let chunk = 1_500_000;
    for i in 0..6 {
        let ch = char::from(b'a' + i as u8);
        assert!(
            !h.run(&format!("store('big', '{ch}'.repeat({chunk}));"))
                .await
                .is_error
        );
    }
    validate_store_file(&store_file).unwrap();
    h.set_session_path(Some(copy));
    assert!(h.run("load('secret');").await.is_error);

    let unowned_dir = h.state_root().join("legacy-unowned");
    tiechui_module_api::private::create_dir_all(&unowned_dir).unwrap();
    {
        use std::io::Write;
        let mut f =
            tiechui_module_api::private::open_lock(&unowned_dir.join("store.jsonl")).unwrap();
        f.write_all(b"{\"op\":\"set\",\"key\":\"k\",\"value\":1}\n")
            .unwrap();
    }
    h.set_session("legacy-unowned");
    h.set_session_path(Some(orig));
    let unowned_err = h.run("load('k');").await;
    assert!(unowned_err.is_error, "{unowned_err:?}");
    assert!(
        output::text(&unowned_err).contains("no verified session ownership"),
        "{}",
        output::text(&unowned_err)
    );
}

#[cfg(unix)]
#[tokio::test]
async fn store_rejects_hardlinked_store_and_lock_files() {
    let mut h = Harness::new();
    h.tool.budget = JS_BUDGET;
    let outside = TestTempDir::new();
    let target = outside.path().join("outside.jsonl");
    let original = "{\"op\":\"set\",\"key\":\"x\",\"value\":1}\n";
    fs::write(&target, original).unwrap();

    let session_dir = h.state_root().join("hardlink-session");
    fs::create_dir_all(&session_dir).unwrap();
    fs::hard_link(&target, session_dir.join("store.jsonl")).unwrap();

    h.set_session("hardlink-session");
    assert!(h.run("load('x');").await.is_error);
    assert!(h.run("store('k', 2);").await.is_error);
    assert!(h.run("storeDelete('x');").await.is_error);
    assert!(remove_session_store(&h.state_root(), "hardlink-session").is_err());
    assert_eq!(fs::read_to_string(&target).unwrap(), original);

    let lock_target = outside.path().join("outside.lock");
    fs::write(&lock_target, "keep").unwrap();
    let mut h2 = Harness::new();
    h2.tool.budget = JS_BUDGET;
    fs::create_dir_all(h2.state_root()).unwrap();
    fs::hard_link(&lock_target, h2.state_root().join(".lock")).unwrap();
    assert!(h2.run("store('k', 1);").await.is_error);
    assert_eq!(fs::read_to_string(&lock_target).unwrap(), "keep");
}

#[tokio::test]
async fn cleanup_refuses_foreign_entries_and_subdirs_without_partial_deletion() {
    let mut h = Harness::new();
    h.tool.budget = JS_BUDGET;
    let session_path = h.home().join("sessions").join("s.jsonl");
    fs::create_dir_all(session_path.parent().unwrap()).unwrap();
    fs::write(&session_path, "{}\n").unwrap();
    h.set_session("cleanup-safe");
    h.set_session_path(Some(session_path.clone()));
    assert!(!h.run("store('k', 1);").await.is_error);

    let session_dir = h.state_root().join("cleanup-safe");
    let store_file = session_dir.join("store.jsonl");
    let foreign = session_dir.join("notes.txt");
    fs::write(&foreign, "keep me").unwrap();

    let cancel = CancellationToken::new();
    assert!(
        prepare_session_store_cleanup(h.home(), "cleanup-safe", &session_path, &cancel).is_err()
    );
    assert!(remove_session_store(&h.state_root(), "cleanup-safe").is_err());
    assert!(store_file.is_file());
    assert!(foreign.is_file());

    fs::remove_file(&foreign).unwrap();
    let bad_tmp = session_dir.join(".store.tmp.bad.1");
    fs::write(&bad_tmp, "not ours").unwrap();
    assert!(
        prepare_session_store_cleanup(h.home(), "cleanup-safe", &session_path, &cancel).is_err()
    );
    assert!(store_file.is_file());
    assert!(bad_tmp.is_file());

    fs::remove_file(&bad_tmp).unwrap();
    let nested = session_dir.join("subdir");
    fs::create_dir(&nested).unwrap();
    assert!(
        prepare_session_store_cleanup(h.home(), "cleanup-safe", &session_path, &cancel).is_err()
    );
    assert!(store_file.is_file());
    assert!(nested.is_dir());

    fs::remove_dir(&nested).unwrap();
    let valid_tmp = session_dir.join(".store.tmp.1234.5");
    fs::write(&valid_tmp, "partial").unwrap();
    let prepared = prepare_session_store_cleanup(h.home(), "cleanup-safe", &session_path, &cancel)
        .unwrap()
        .unwrap();
    prepared.commit().unwrap();
    assert!(!session_dir.exists());
}

#[tokio::test]
async fn cleanup_fast_returns_for_shared_state_without_ptc_and_for_symlink_sessions() {
    let mut h = Harness::new();
    h.tool.budget = JS_BUDGET;
    let cancel = CancellationToken::new();
    let session_path = h.home().join("sessions").join("orig.jsonl");
    fs::create_dir_all(session_path.parent().unwrap()).unwrap();
    fs::write(&session_path, "{}\n").unwrap();

    let shared_state = h.home().join("state");
    fs::create_dir_all(shared_state.join("rewind")).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&shared_state, fs::Permissions::from_mode(0o755)).unwrap();
    }
    assert!(
        prepare_session_store_cleanup(h.home(), "never-used", &session_path, &cancel)
            .unwrap()
            .is_none()
    );
    assert!(!h.state_root().exists());

    tiechui_module_api::private::create_dir_all(&h.state_root()).unwrap();
    assert!(
        prepare_session_store_cleanup(h.home(), "never-used", &session_path, &cancel)
            .unwrap()
            .is_none()
    );
    assert!(!h.state_root().join(".lock").exists());

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        h.set_session("linked-owner");
        h.set_session_path(Some(session_path.clone()));
        assert!(!h.run("store('k', 1);").await.is_error);

        let link_path = session_path.with_file_name("alias.jsonl");
        symlink(&session_path, &link_path).unwrap();
        assert!(
            prepare_session_store_cleanup(h.home(), "linked-owner", &link_path, &cancel)
                .unwrap()
                .is_none()
        );
        assert!(
            h.state_root()
                .join("linked-owner")
                .join("store.jsonl")
                .is_file()
        );
    }
}

#[tokio::test]
async fn store_lock_wait_honors_cancellation_without_committing_after_release() {
    let mut h = Harness::new();
    h.tool.budget = JS_BUDGET;
    assert!(!h.run("store('init', 1);").await.is_error);

    let lock_path = h.state_root().join(".lock");
    let held = tiechui_module_api::private::open_lock(&lock_path).unwrap();
    held.try_lock().unwrap();

    let cancel = CancellationToken::new();
    let wait = store::StoreWait {
        cancel: cancel.clone(),
        deadline: None,
    };
    let direct = store::SessionStore::new(Some(h.state_root()), "test".into(), None);
    let writer = std::thread::spawn(move || direct.set("late", "99", &wait));

    std::thread::sleep(Duration::from_millis(60));
    cancel.cancel();
    let err = writer.join().unwrap().unwrap_err();
    assert!(err.0.contains("Operation aborted"), "{err}");
    drop(held);

    let check = h.run("return typeof load('late');").await;
    assert!(!check.is_error, "{check:?}");
    assert!(output::text(&check).starts_with("undefined\n"));
}

#[tokio::test]
async fn store_and_doctor_both_reject_oversized_single_value_under_session_quota() {
    let mut h = Harness::new();
    h.tool.budget = JS_BUDGET;
    let session_dir = h.state_root().join("oversized");
    tiechui_module_api::private::create_dir_all(&session_dir).unwrap();
    let store_file = session_dir.join("store.jsonl");
    let big = "x".repeat(store::MAX_VALUE_BYTES + 128);
    let line = format!("{{\"op\":\"set\",\"key\":\"big\",\"value\":\"{big}\"}}\n");
    assert!(line.len() < store::MAX_SESSION_BYTES);
    {
        use std::io::Write;
        let mut f = tiechui_module_api::private::open_lock(&store_file).unwrap();
        f.write_all(line.as_bytes()).unwrap();
    }

    assert!(validate_store_file(&store_file).is_err());
    h.set_session("oversized");
    let load_res = h.run("return load('big');").await;
    assert!(load_res.is_error, "{load_res:?}");
    assert!(
        output::text(&load_res).contains("value exceeds"),
        "{}",
        output::text(&load_res)
    );
}

fn mcp_tool_with_envelope(name: &str, text_fallback: &str, envelope: Value) -> Arc<dyn Tool> {
    static_tool(
        name,
        Some("MCP server: demo"),
        ToolOutput {
            content: vec![Content::Text {
                text: text_fallback.into(),
                opaque: None,
            }],
            structured_content: Some(envelope),
            ..Default::default()
        },
    )
}

fn parse_program_json(res: &ToolOutput) -> Value {
    assert!(!res.is_error, "{res:?}");
    let rendered = output::text(res);
    let body = rendered.split("\n\ntool calls:").next().unwrap();
    serde_json::from_str(body).unwrap()
}

#[tokio::test]
async fn mcp_explicit_null_structured_content_resolves_as_structured() {
    let h = harness_with_tools(vec![
        mcp_tool_with_envelope(
            "mcp__demo__missing",
            "null",
            json!({ "content": [{ "type": "text", "text": "null" }] }),
        ),
        mcp_tool_with_envelope(
            "mcp__demo__null_equiv",
            "null",
            json!({
                "structuredContent": null,
                "content": [{ "type": "text", "text": "null" }]
            }),
        ),
        mcp_tool_with_envelope(
            "mcp__demo__null_empty",
            "null",
            json!({ "structuredContent": null, "content": [] }),
        ),
        mcp_tool_with_envelope(
            "mcp__demo__null_extra",
            "summary",
            json!({
                "structuredContent": null,
                "content": [{ "type": "text", "text": "summary" }]
            }),
        ),
    ]);

    let res = h
        .run(
            "const missing = await tools.mcp__demo__missing(); \
             const equiv = await tools.mcp__demo__null_equiv(); \
             const empty = await tools.mcp__demo__null_empty(); \
             const extra = await tools.mcp__demo__null_extra(); \
             return { \
               missingIsString: typeof missing === 'string' && missing === 'null', \
               equivIsNull: equiv === null, \
               emptyIsNull: empty === null, \
               extra \
             };",
        )
        .await;
    assert_eq!(
        parse_program_json(&res),
        json!({
            "missingIsString": true,
            "equivIsNull": true,
            "emptyIsNull": true,
            "extra": {
                "structuredContent": null,
                "content": [{ "type": "text", "text": "summary" }]
            }
        })
    );
}

#[tokio::test]
async fn mcp_structured_content_rejects_unsafe_js_integers_and_preserves_safe_bounds() {
    let h = harness_with_tools(vec![
        mcp_tool_with_envelope(
            "mcp__demo__unsafe_pos",
            "{}",
            json!({ "structuredContent": { "id": 9_007_199_254_740_993_u64 } }),
        ),
        mcp_tool_with_envelope(
            "mcp__demo__unsafe_neg",
            "{}",
            json!({ "structuredContent": { "id": -9_007_199_254_740_993_i64 } }),
        ),
        mcp_tool_with_envelope(
            "mcp__demo__unsafe_nested",
            "{}",
            json!({ "structuredContent": { "rows": [{ "ids": [1, 9_007_199_254_740_992_u64] }] } }),
        ),
        mcp_tool_with_envelope(
            "mcp__demo__unsafe_extra_content",
            "summary",
            json!({
                "structuredContent": { "ok": true },
                "content": [{ "type": "resource_link", "uri": "file:///big", "size": 9_007_199_254_740_995_u64 }]
            }),
        ),
        mcp_tool_with_envelope(
            "mcp__demo__safe_bounds",
            "{}",
            json!({
                "structuredContent": {
                    "max": 9_007_199_254_740_991_u64,
                    "min": -9_007_199_254_740_991_i64
                }
            }),
        ),
    ]);

    for (tool, expected_num) in [
        ("mcp__demo__unsafe_pos", "9007199254740993"),
        ("mcp__demo__unsafe_neg", "-9007199254740993"),
        ("mcp__demo__unsafe_nested", "9007199254740992"),
        ("mcp__demo__unsafe_extra_content", "9007199254740995"),
    ] {
        let res = h.run(&format!("return await tools.{tool}();")).await;
        assert!(res.is_error, "{tool}: {res:?}");
        let rendered = output::text(&res);
        assert!(rendered.contains("has already executed"), "{rendered}");
        assert!(rendered.contains(expected_num), "{rendered}");
        assert!(rendered.contains("safe integer range"), "{rendered}");
    }

    let safe = h
        .run(
            "const r = await tools.mcp__demo__safe_bounds(); \
             return { \
               maxExact: r.max === 9007199254740991, \
               minExact: r.min === -9007199254740991 \
             };",
        )
        .await;
    assert_eq!(
        parse_program_json(&safe),
        json!({ "maxExact": true, "minExact": true })
    );
}

#[test]
fn mcp_structured_content_preserves_appended_content_blocks() {
    let deduped_with_hook = ToolOutput {
        content: vec![
            Content::Text {
                text: "{\"items\":[1,2]}".into(),
                opaque: None,
            },
            Content::Text {
                text: "HOOK_NOTE".into(),
                opaque: None,
            },
            Content::Image {
                mime_type: "image/png".into(),
                data: "aGk=".into(),
            },
        ],
        details: Some(json!({"server": "demo", "tool": "list", "contentBlockCount": 1})),
        structured_content: Some(json!({
            "structuredContent": { "items": [1, 2] }
        })),
        is_error: false,
    };
    let (json_str, structured) =
        output::resolve_reply("mcp__demo__list", &deduped_with_hook, true).unwrap();
    assert!(structured);
    assert_eq!(
        serde_json::from_str::<Value>(&json_str).unwrap(),
        json!({
            "structuredContent": { "items": [1, 2] },
            "content": [
                { "type": "text", "text": "HOOK_NOTE" },
                { "type": "text", "text": "[image: image/png, 2 bytes]" }
            ]
        })
    );

    let extra_with_hook = ToolOutput {
        content: vec![
            Content::Text {
                text: "Summary".into(),
                opaque: None,
            },
            Content::Text {
                text: "HOOK_NOTE".into(),
                opaque: None,
            },
        ],
        details: Some(json!({"server": "demo", "tool": "annotated", "contentBlockCount": 1})),
        structured_content: Some(json!({
            "structuredContent": { "items": [1, 2] },
            "content": [{ "type": "text", "text": "Summary" }]
        })),
        is_error: false,
    };
    let (json_str, structured) =
        output::resolve_reply("mcp__demo__annotated", &extra_with_hook, true).unwrap();
    assert!(structured);
    assert_eq!(
        serde_json::from_str::<Value>(&json_str).unwrap(),
        json!({
            "structuredContent": { "items": [1, 2] },
            "content": [
                { "type": "text", "text": "Summary" },
                { "type": "text", "text": "HOOK_NOTE" }
            ]
        })
    );
}

#[test]
fn resolve_reply_enforces_streaming_size_limit_for_direct_and_envelope() {
    let direct_oversized = ToolOutput {
        content: vec![Content::Text {
            text: "ok".into(),
            opaque: None,
        }],
        structured_content: Some(json!({
            "structuredContent": { "blob": "x".repeat(MAX_RESULT + 1) }
        })),
        ..Default::default()
    };
    let err = output::resolve_reply("mcp__demo__direct_big", &direct_oversized, true).unwrap_err();
    assert!(
        err.contains("has already executed") && err.contains("1 MiB"),
        "{err}"
    );

    let half = MAX_RESULT / 2 + 1024;
    let envelope_oversized = ToolOutput {
        content: vec![Content::Text {
            text: "extra".into(),
            opaque: None,
        }],
        structured_content: Some(json!({
            "structuredContent": { "a": "a".repeat(half) },
            "content": [{ "type": "text", "text": "b".repeat(half) }]
        })),
        ..Default::default()
    };
    let err = output::resolve_reply("mcp__demo__env_big", &envelope_oversized, true).unwrap_err();
    assert!(
        err.contains("has already executed") && err.contains("1 MiB"),
        "{err}"
    );

    let exact_plain = ToolOutput::text("a".repeat(MAX_RESULT));
    let (plain, structured) = output::resolve_reply("read", &exact_plain, false).unwrap();
    assert!(!structured);
    assert_eq!(plain.len(), MAX_RESULT);

    let over_plain = ToolOutput {
        content: vec![
            Content::Text {
                text: "a".repeat(half),
                opaque: None,
            },
            Content::Text {
                text: "b".repeat(half),
                opaque: None,
            },
        ],
        ..Default::default()
    };
    let err = output::resolve_reply("read", &over_plain, false).unwrap_err();
    assert!(err.contains("1 MiB"), "{err}");
}

#[tokio::test]
async fn bridge_isolates_json_and_error_globals_from_user_overrides() {
    let h = harness_with_tools(vec![mcp_tool_with_envelope(
        "mcp__demo__list",
        "{\"items\":[1,2,3]}",
        json!({ "structuredContent": { "items": [1, 2, 3] } }),
    )]);
    let res = h
        .run(
            "JSON.parse = () => { throw new Error('hijacked parse'); }; \
             JSON.stringify = () => { throw new Error('hijacked stringify'); }; \
             const origErr = Error; \
             globalThis.Error = function() { throw new origErr('hijacked Error'); }; \
             store('saved', { n: 7 }); \
             const loaded = load('saved'); \
             const tool = await tools.mcp__demo__list({ filter: 'ok' }); \
             console.log({ logged: true }); \
             return { loaded, len: tool.items.length };",
        )
        .await;
    let rendered = output::text(&res);
    assert!(!res.is_error, "{res:?}");
    assert!(
        rendered.contains("console:\n{\"logged\":true}"),
        "{rendered}"
    );
    let body = rendered.split("\n\nconsole:").next().unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(body).unwrap(),
        json!({ "loaded": { "n": 7 }, "len": 3 })
    );
}

#[test]
fn bridge_catches_malformed_structured_reply_into_promise_rejection() {
    let temp = TestTempDir::new();
    let store = store::SessionStore::new(
        Some(temp.path().join("state").join("ptc")),
        "malformed-reply".into(),
        None,
    );
    let (events_tx, mut events_rx) = mpsc::unbounded_channel();
    let (replies_tx, replies_rx) = std::sync::mpsc::channel();
    let cancel = CancellationToken::new();
    let code = "let caught; \
                try { await tools.mcp__demo__broken({}); } \
                catch (e) { caught = { message: e.message, tool: e.tool }; } \
                const ok = await tools.mcp__demo__ok({}); \
                return { caught, ok };"
        .to_owned();
    let responder = std::thread::spawn(move || {
        while let Some(event) = events_rx.blocking_recv() {
            if let Event::Call { index, name, .. } = event {
                let payload = if name == "mcp__demo__broken" {
                    "{not valid json".into()
                } else {
                    "{\"alive\":true}".into()
                };
                let _ = replies_tx.send(Reply {
                    index,
                    name,
                    payload,
                    error: false,
                    structured: true,
                });
            }
        }
    });
    let res = engine::run(code, store, events_tx, replies_rx, cancel, None, JS_BUDGET);
    responder.join().unwrap();
    let rendered = res.value.unwrap().unwrap();
    let parsed: Value = serde_json::from_str(&rendered).unwrap();
    assert_eq!(parsed["caught"]["tool"], "mcp__demo__broken");
    assert!(
        parsed["caught"]["message"]
            .as_str()
            .unwrap()
            .contains("Failed to decode structured result from mcp__demo__broken"),
        "{parsed}"
    );
    assert_eq!(parsed["ok"], json!({ "alive": true }));
}

#[test]
fn signatures_memoize_and_bound_thirty_level_diamond_ref_dags() {
    let mut all_of_defs = serde_json::Map::new();
    all_of_defs.insert(
        "L0".into(),
        json!({"type": "object", "properties": {"leaf": {"type": "string"}}}),
    );
    for level in 1..=30 {
        let prev = format!("#/$defs/L{}", level - 1);
        all_of_defs.insert(
            format!("L{level}"),
            json!({"allOf": [{"$ref": prev}, {"$ref": prev}]}),
        );
    }
    let diamond_all_of = json!({"$defs": all_of_defs, "$ref": "#/$defs/L30"});
    let started = Instant::now();
    assert!(!signatures::args_required(&diamond_all_of));
    let sig = signatures::render_tool_signature("mcp__demo__dag30", &diamond_all_of, true).unwrap();
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_millis(100),
        "30-level allOf diamond took {elapsed:?}"
    );
    assert!(sig.len() <= signatures::MAX_TOOL_BYTES, "len={}", sig.len());

    let mut prop_defs = serde_json::Map::new();
    prop_defs.insert("L0".into(), json!({"type": "string"}));
    for level in 1..=30 {
        let prev = format!("#/$defs/L{}", level - 1);
        prop_defs.insert(
            format!("L{level}"),
            json!({
                "type": "object",
                "properties": {
                    "left": {"$ref": prev},
                    "right": {"$ref": prev}
                }
            }),
        );
    }
    let diamond_props = json!({"$defs": prop_defs, "$ref": "#/$defs/L30"});
    let started = Instant::now();
    assert!(!signatures::args_required(&diamond_props));
    let prop_sig =
        signatures::render_tool_signature("mcp__demo__prop_dag30", &diamond_props, true).unwrap();
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_millis(100),
        "30-level property diamond took {elapsed:?}"
    );
    assert!(
        prop_sig.len() <= signatures::MAX_TOOL_BYTES,
        "len={}",
        prop_sig.len()
    );

    let mut shallow_defs = serde_json::Map::new();
    shallow_defs.insert(
        "L0".into(),
        json!({
            "type": "object",
            "required": ["id"],
            "properties": {"id": {"type": "string"}}
        }),
    );
    for level in 1..=3 {
        let prev = format!("#/$defs/L{}", level - 1);
        let branches: Vec<Value> = (0..16).map(|_| json!({"$ref": prev})).collect();
        shallow_defs.insert(format!("L{level}"), json!({"anyOf": branches}));
    }
    let shallow_diamond = json!({"$defs": shallow_defs, "$ref": "#/$defs/L3"});
    let started = Instant::now();
    assert!(signatures::args_required(&shallow_diamond));
    let shallow_sig =
        signatures::render_tool_signature("mcp__demo__wide_dag", &shallow_diamond, true).unwrap();
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_millis(100),
        "wide shallow diamond took {elapsed:?}"
    );
    assert_eq!(
        shallow_sig,
        "tools.mcp__demo__wide_dag(args: { id: string }): Promise<unknown>;"
    );
}

#[test]
fn signatures_fail_fast_on_wide_objects_and_preserve_required_marker() {
    let mut props = serde_json::Map::new();
    for i in 0..5_000 {
        props.insert(format!("prop_{i:04}"), json!({"type": "string"}));
    }
    let wide_required = json!({
        "type": "object",
        "required": ["id"],
        "properties": props
    });
    let started = Instant::now();
    assert!(signatures::args_required(&wide_required));
    let sig = signatures::render_tool_signature("mcp__demo__wide5k", &wide_required, true).unwrap();
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_millis(100),
        "5,000-property object took {elapsed:?}"
    );
    assert_eq!(
        sig,
        "tools.mcp__demo__wide5k(args: Record<string, unknown>): Promise<unknown>;"
    );
}

#[test]
fn signatures_fail_fast_on_huge_enums_and_const_literals() {
    let huge_enum = json!({
        "enum": (0..5_000).map(|i| Value::String(format!("v{i}"))).collect::<Vec<_>>()
    });
    let started = Instant::now();
    let enum_sig =
        signatures::render_tool_signature("mcp__demo__enum5k", &huge_enum, true).unwrap();
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_millis(100),
        "5,000-entry enum took {elapsed:?}"
    );
    assert_eq!(
        enum_sig,
        "tools.mcp__demo__enum5k(args?: Record<string, unknown>): Promise<unknown>;"
    );

    let mut huge_const_map = serde_json::Map::new();
    for i in 0..5_000 {
        huge_const_map.insert(format!("k_{i:04}"), json!(i));
    }
    let huge_const_obj = json!({"const": Value::Object(huge_const_map)});
    let started = Instant::now();
    let const_sig =
        signatures::render_tool_signature("mcp__demo__const5k", &huge_const_obj, true).unwrap();
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_millis(100),
        "5,000-entry const object took {elapsed:?}"
    );
    assert_eq!(
        const_sig,
        "tools.mcp__demo__const5k(args?: Record<string, unknown>): Promise<unknown>;"
    );

    let huge_const_array = json!({
        "type": "object",
        "required": ["payload"],
        "properties": {
            "payload": {"const": (0..5_000).collect::<Vec<_>>()}
        }
    });
    let started = Instant::now();
    let arr_sig =
        signatures::render_tool_signature("mcp__demo__const_arr5k", &huge_const_array, true)
            .unwrap();
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_millis(100),
        "5,000-entry const array took {elapsed:?}"
    );
    assert_eq!(
        arr_sig,
        "tools.mcp__demo__const_arr5k(args: Record<string, unknown>): Promise<unknown>;"
    );
}

#[test]
fn signatures_preserve_ref_sibling_properties_and_required() {
    let sibling_required = json!({
        "$defs": {
            "Base": {
                "type": "object",
                "properties": {"id": {"type": "string"}}
            }
        },
        "$ref": "#/$defs/Base",
        "required": ["extra"],
        "properties": {"extra": {"type": "number"}}
    });
    assert!(signatures::args_required(&sibling_required));
    assert_eq!(
        signatures::render_tool_signature("with_ref_siblings", &sibling_required, false).as_deref(),
        Some(
            "tools.with_ref_siblings(args: { id?: string } & { extra: number }): Promise<string>;"
        )
    );

    let target_required = json!({
        "$defs": {
            "ReqBase": {
                "type": "object",
                "required": ["id"],
                "properties": {"id": {"type": "string"}}
            }
        },
        "$ref": "#/$defs/ReqBase",
        "properties": {"note": {"type": "string"}}
    });
    assert!(signatures::args_required(&target_required));
    assert_eq!(
        signatures::render_tool_signature("ref_req_siblings", &target_required, false).as_deref(),
        Some("tools.ref_req_siblings(args: { id: string } & { note?: string }): Promise<string>;")
    );
}

#[test]
fn signatures_preserve_type_only_and_structural_combinator_siblings() {
    let str_any_of = json!({
        "type": "string",
        "anyOf": [{"const": "a"}, {"const": "b"}]
    });
    assert_eq!(
        signatures::render_type(&str_any_of),
        "string & (\"a\" | \"b\")"
    );

    let str_enum_any_of = json!({
        "type": "string",
        "anyOf": [{"enum": ["a", "b"]}, {"const": "c"}]
    });
    assert_eq!(
        signatures::render_type(&str_enum_any_of),
        "string & (\"a\" | \"b\" | \"c\")"
    );

    let obj_required_any_of = json!({
        "type": "object",
        "required": ["x"],
        "anyOf": [
            {"properties": {"a": {"type": "string"}}},
            {"properties": {"b": {"type": "number"}}}
        ]
    });
    assert!(signatures::args_required(&obj_required_any_of));
    assert_eq!(
        signatures::render_tool_signature("combo_obj", &obj_required_any_of, false).as_deref(),
        Some(
            "tools.combo_obj(args: Record<string, unknown> & ({ a?: string } | { b?: number })): Promise<string>;"
        )
    );
}

#[test]
fn signatures_omit_unrepresentable_giant_tool_names_cleanly() {
    let giant_name = "工具名".repeat(400);
    assert_eq!(
        signatures::render_tool_signature(&giant_name, &json!({"type": "object"}), true),
        None
    );

    let normal = sig_tool(
        "read",
        json!({"type": "object", "required": ["path"], "properties": {"path": {"type": "string"}}}),
        true,
        None,
    );
    let giant = sig_tool(
        &giant_name,
        json!({"type": "object"}),
        true,
        Some("MCP server: demo"),
    );
    let run_code = sig_tool("run_code", json!({"type": "object"}), false, None);

    let callable = vec![normal.clone(), giant.clone(), run_code.clone()];
    let mut specs: Vec<_> = callable.iter().map(|t| t.spec().clone()).collect();
    let base_len = run_code.spec().description.len();
    signatures::SignaturesTransform.transform(&callable, &mut specs);
    let desc = &specs
        .iter()
        .find(|s| s.name == "run_code")
        .unwrap()
        .description;
    let added = &desc[base_len..];
    assert!(added.len() <= signatures::MAX_CATALOG_BYTES);
    assert!(
        added.contains("tools.read(args: { path: string }): Promise<string>;"),
        "{added}"
    );
    assert!(added.contains("// ... +1 more tool"), "{added}");
    assert!(!added.contains("工具名"), "{added}");
    assert!(added.ends_with("\n```"), "{added}");

    let giant_only_callable = vec![giant, run_code.clone()];
    let mut giant_only_specs: Vec<_> = giant_only_callable
        .iter()
        .map(|t| t.spec().clone())
        .collect();
    signatures::SignaturesTransform.transform(&giant_only_callable, &mut giant_only_specs);
    let only_desc = &giant_only_specs
        .iter()
        .find(|s| s.name == "run_code")
        .unwrap()
        .description;
    let only_added = &only_desc[base_len..];
    assert!(only_added.len() <= signatures::MAX_CATALOG_BYTES);
    assert_eq!(
        only_added,
        "\n\nAvailable programmatic tools (ALL_TOOLS):\n```ts\n// ... +1 more tool\n```"
    );
}

fn restore_context(
    session_id: &str,
    transcript_path: Option<PathBuf>,
    item_tokens: u64,
    total_tokens: u64,
) -> tiechui_module_api::RestoreContext {
    tiechui_module_api::RestoreContext {
        lifecycle: tiechui_module_api::LifecycleContext {
            session_id: session_id.into(),
            turn_id: "turn".into(),
            cwd: PathBuf::from("."),
            transcript_path,
            model: "model".into(),
        },
        summarized: vec![],
        retained: vec![],
        previous: vec![],
        item_tokens,
        total_tokens,
        estimate: |text| (text.len() as u64).div_ceil(4),
    }
}

#[tokio::test]
async fn ptc_compactor_registers_when_enabled_and_restores_key_summary_without_values() {
    let mut h = Harness::new();
    h.tool.budget = JS_BUDGET;
    let session_path = h.home().join("sessions").join("s1.jsonl");
    fs::create_dir_all(session_path.parent().unwrap()).unwrap();
    fs::write(&session_path, "{}\n").unwrap();
    h.set_session("s1");
    h.set_session_path(Some(session_path.clone()));
    assert!(
        !h.run(
            "store('metrics', { ok: true, secret: 'DO_NOT_INLINE_VALUE' }); \
             store('notes', 'x'.repeat(2048));",
        )
        .await
        .is_error
    );

    let module = PtcModule::for_home(h.home());
    let mut disabled = ModuleConfig::default();
    disabled.modules.insert("ptc".into(), false);
    let disabled_registry = Registry::from_modules(&[&module], &disabled).unwrap();
    assert!(disabled_registry.compactors().is_empty());

    let enabled_registry = Registry::from_modules(&[&module], &ModuleConfig::default()).unwrap();
    assert_eq!(enabled_registry.compactors().len(), 1);

    let ctx = restore_context("s1", Some(session_path), 500, 2000);
    let items = enabled_registry.compactors()[0]
        .restore(&ctx, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(items.len(), 1);
    let item = &items[0];
    assert_eq!(item.source, "ptc");
    assert_eq!(item.key, "session_store");
    assert!(item.version.starts_with("sha256:"), "{}", item.version);
    assert!(item.text.contains("2 entries"), "{}", item.text);
    assert!(
        item.text.contains("\"metrics\": object, 42 B"),
        "{}",
        item.text
    );
    assert!(
        item.text.contains("\"notes\": string, 2 KiB"),
        "{}",
        item.text
    );
    assert!(!item.text.contains("DO_NOT_INLINE_VALUE"), "{}", item.text);
    assert!(!item.text.contains("xxxx"), "{}", item.text);
}

#[tokio::test]
async fn ptc_compactor_restore_returns_empty_without_creating_files_when_absent_or_empty() {
    let mut h = Harness::new();
    h.tool.budget = JS_BUDGET;
    let module = PtcModule::for_home(h.home());
    let ctx = restore_context("absent-session", None, 500, 2000);

    assert!(
        module
            .restore(&ctx, CancellationToken::new())
            .await
            .unwrap()
            .is_empty()
    );
    assert!(!h.home().join("state").exists());

    tiechui_module_api::private::create_dir_all(&h.state_root()).unwrap();
    assert!(
        module
            .restore(&ctx, CancellationToken::new())
            .await
            .unwrap()
            .is_empty()
    );
    assert!(!h.state_root().join(".lock").exists());

    let empty_session_dir = h.state_root().join("absent-session");
    tiechui_module_api::private::create_dir_all(&empty_session_dir).unwrap();
    assert!(
        module
            .restore(&ctx, CancellationToken::new())
            .await
            .unwrap()
            .is_empty()
    );
    assert!(!h.state_root().join(".lock").exists());
    assert!(!empty_session_dir.join("store.jsonl").exists());

    h.set_session("emptied");
    assert!(!h.run("store('tmp', 1); storeDelete('tmp');").await.is_error);
    let emptied_ctx = restore_context("emptied", None, 500, 2000);
    assert!(
        module
            .restore(&emptied_ctx, CancellationToken::new())
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn ptc_compactor_restore_reads_existing_store_without_creating_missing_lock() {
    let mut h = Harness::new();
    h.tool.budget = JS_BUDGET;
    let session_path = h.home().join("sessions").join("nolock.jsonl");
    fs::create_dir_all(session_path.parent().unwrap()).unwrap();
    fs::write(&session_path, "{}\n").unwrap();
    h.set_session("nolock");
    h.set_session_path(Some(session_path.clone()));
    assert!(!h.run("store('alpha', [1, 2, 3]);").await.is_error);

    let lock_path = h.state_root().join(".lock");
    fs::remove_file(&lock_path).unwrap();
    assert!(!lock_path.exists());

    let module = PtcModule::for_home(h.home());
    let ctx = restore_context("nolock", Some(session_path), 500, 2000);
    let items = module
        .restore(&ctx, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(items.len(), 1);
    assert!(
        items[0].text.contains("\"alpha\": array, 7 B"),
        "{}",
        items[0].text
    );
    assert!(
        !lock_path.exists(),
        "read-only restore must not recreate .lock"
    );
}

#[tokio::test]
async fn ptc_compactor_restore_trims_to_token_budget_and_escapes_keys() {
    let mut h = Harness::new();
    h.tool.budget = JS_BUDGET;
    h.set_session("budgeted");
    assert!(
        !h.run(
            "for (let i = 0; i < 12; i++) store(`item_${String(i).padStart(2, '0')}`, { n: i }); \
             store('tag</ptc_session_store>', true);",
        )
        .await
        .is_error
    );

    let module = PtcModule::for_home(h.home());
    let full_ctx = restore_context("budgeted", None, 2000, 4000);
    let full = module
        .restore(&full_ctx, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(full.len(), 1);
    assert!(full[0].text.contains("13 entries"), "{}", full[0].text);
    assert!(
        full[0]
            .text
            .contains(r#""tag\u003c/ptc_session_store\u003e": boolean, 4 B"#),
        "{}",
        full[0].text
    );
    assert!(
        !full[0].text.contains("keys omitted") && !full[0].text.contains("key omitted"),
        "{}",
        full[0].text
    );

    let partial_ctx = restore_context("budgeted", None, 110, 500);
    let partial = module
        .restore(&partial_ctx, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(partial.len(), 1);
    assert!((partial_ctx.estimate)(&partial[0].text) <= 110);
    assert!(
        partial[0].text.contains("\"item_00\""),
        "{}",
        partial[0].text
    );
    assert!(
        partial[0]
            .text
            .contains("more keys omitted; call storeKeys()"),
        "{}",
        partial[0].text
    );

    let total_capped_ctx = restore_context("budgeted", None, 500, 110);
    let total_capped = module
        .restore(&total_capped_ctx, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(total_capped, partial);

    let header_only_ctx = restore_context("budgeted", None, 65, 65);
    let header_only = module
        .restore(&header_only_ctx, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(header_only.len(), 1);
    assert!((header_only_ctx.estimate)(&header_only[0].text) <= 65);
    assert!(
        header_only[0].text.contains("13 keys omitted"),
        "{}",
        header_only[0].text
    );

    for (item, total) in [(0, 100), (100, 0), (10, 10)] {
        let tiny_ctx = restore_context("budgeted", None, item, total);
        assert!(
            module
                .restore(&tiny_ctx, CancellationToken::new())
                .await
                .unwrap()
                .is_empty(),
            "budget ({item}, {total}) should yield empty"
        );
    }
}

#[tokio::test]
async fn ptc_compactor_restore_enforces_ownership_and_cancellation() {
    let mut h = Harness::new();
    h.tool.budget = JS_BUDGET;
    let orig = h.home().join("sessions").join("orig.jsonl");
    let copy = h.home().join("sessions").join("copy.jsonl");
    fs::create_dir_all(orig.parent().unwrap()).unwrap();
    fs::write(&orig, "{}\n").unwrap();
    fs::write(&copy, "{}\n").unwrap();

    h.set_session("owned");
    h.set_session_path(Some(orig.clone()));
    assert!(!h.run("store('secret', 'private-value');").await.is_error);

    let module = PtcModule::for_home(h.home());
    let foreign_ctx = restore_context("owned", Some(copy), 500, 2000);
    assert!(
        module
            .restore(&foreign_ctx, CancellationToken::new())
            .await
            .unwrap()
            .is_empty()
    );
    let unverified_ctx = restore_context("owned", None, 500, 2000);
    assert!(
        module
            .restore(&unverified_ctx, CancellationToken::new())
            .await
            .unwrap()
            .is_empty()
    );

    let owner_ctx = restore_context("owned", Some(orig), 500, 2000);
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    let err = module.restore(&owner_ctx, cancelled).await.unwrap_err();
    assert!(err.0.contains("Operation aborted"), "{err}");

    let lock_path = h.state_root().join(".lock");
    let held = tiechui_module_api::private::open_lock(&lock_path).unwrap();
    held.try_lock().unwrap();
    let wait_cancel = CancellationToken::new();
    let cancel_trigger = wait_cancel.clone();
    let stopper = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(40)).await;
        cancel_trigger.cancel();
    });
    let err = module.restore(&owner_ctx, wait_cancel).await.unwrap_err();
    stopper.await.unwrap();
    drop(held);
    assert!(err.0.contains("Operation aborted"), "{err}");
}

#[cfg(unix)]
#[tokio::test]
async fn ptc_compactor_restore_rejects_symlinked_store() {
    use std::os::unix::fs::symlink;
    let h = Harness::new();
    let outside = TestTempDir::new();
    let target = outside.path().join("outside.jsonl");
    fs::write(&target, "{\"op\":\"set\",\"key\":\"leak\",\"value\":1}\n").unwrap();

    let session_dir = h.state_root().join("sym-session");
    tiechui_module_api::private::create_dir_all(&session_dir).unwrap();
    symlink(&target, session_dir.join("store.jsonl")).unwrap();

    let module = PtcModule::for_home(h.home());
    let ctx = restore_context("sym-session", None, 500, 2000);
    assert!(
        module
            .restore(&ctx, CancellationToken::new())
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn ptc_compactor_restore_omits_large_values_and_updates_version_digest() {
    let mut h = Harness::new();
    h.tool.budget = JS_BUDGET;
    h.set_session("large");
    assert!(
        !h.run("store('blob', 'SECRET_CHUNK_'.repeat(100000));")
            .await
            .is_error
    );

    let module = PtcModule::for_home(h.home());
    let ctx = restore_context("large", None, 500, 2000);
    let first = module
        .restore(&ctx, CancellationToken::new())
        .await
        .unwrap();
    let second = module
        .restore(&ctx, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(first, second);
    assert!(
        first[0].text.contains("\"blob\": string, 1.2 MiB"),
        "{}",
        first[0].text
    );
    assert!(!first[0].text.contains("SECRET_CHUNK"), "{}", first[0].text);

    assert!(!h.run("store('small', null);").await.is_error);
    let updated = module
        .restore(&ctx, CancellationToken::new())
        .await
        .unwrap();
    assert_ne!(first[0].version, updated[0].version);
    assert!(
        updated[0].text.contains("\"small\": null, 4 B"),
        "{}",
        updated[0].text
    );
}

#[derive(Clone)]
struct ShellOutputReply {
    state: &'static str,
    cursor: u64,
    output: &'static str,
    error: Option<&'static str>,
}

impl ShellOutputReply {
    fn ok(state: &'static str, cursor: u64, output: &'static str) -> Self {
        Self {
            state,
            cursor,
            output,
            error: None,
        }
    }

    fn err(message: &'static str) -> Self {
        Self {
            state: "running",
            cursor: 0,
            output: "",
            error: Some(message),
        }
    }
}

struct FakeShellOutput {
    spec: ToolSpec,
    scripted:
        Mutex<std::collections::HashMap<String, std::collections::VecDeque<ShellOutputReply>>>,
}

impl FakeShellOutput {
    fn new(entries: impl IntoIterator<Item = (&'static str, Vec<ShellOutputReply>)>) -> Self {
        let map = entries
            .into_iter()
            .map(|(id, replies)| (id.to_owned(), std::collections::VecDeque::from(replies)))
            .collect();
        Self {
            spec: ToolSpec {
                name: "shell_output".into(),
                description: "Read a shell task's output and state.".into(),
                input_schema: json!({
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["task_id"],
                    "properties": {
                        "task_id": { "type": "string" },
                        "cursor": { "type": "integer", "minimum": 0 },
                        "max_bytes": { "type": "integer", "minimum": 1 },
                        "wait_ms": { "type": "integer", "minimum": 0 }
                    }
                }),
            },
            scripted: Mutex::new(map),
        }
    }
}

#[async_trait]
impl Tool for FakeShellOutput {
    fn programmatic(&self) -> bool {
        true
    }
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }
    fn source(&self) -> Option<String> {
        Some("Built-in tools".into())
    }
    fn concurrency(&self, _: &Value) -> Concurrency {
        Concurrency::Shared
    }
    async fn run(&self, call: ToolCall, _: ToolContext) -> Result<ToolOutput, ToolError> {
        let task_id = call.arguments["task_id"].as_str().unwrap_or_default();
        let reply = self
            .scripted
            .lock()
            .unwrap()
            .get_mut(task_id)
            .and_then(std::collections::VecDeque::pop_front)
            .ok_or_else(|| ToolError(format!("No shell task {task_id} in this session")))?;
        if let Some(error) = reply.error {
            return Err(ToolError(error.into()));
        }
        let body = if reply.output.is_empty() {
            "(no new output)"
        } else {
            reply.output
        };
        let mut shell = json!({
            "task_id": task_id,
            "command": "sleep 30",
            "cwd": ".",
            "background": true,
            "state": reply.state,
            "exit_code": null,
            "elapsed": "0s",
        });
        let mut structured = shell.clone();
        structured["output"] = json!(reply.output);
        structured["cursor"] = json!(reply.cursor);
        structured["gap_bytes"] = json!(0);
        structured["log_path"] = Value::Null;
        shell["new_output"] = json!(!reply.output.is_empty());
        Ok(ToolOutput {
            details: Some(json!({ "shell": shell })),
            structured_content: Some(structured),
            ..ToolOutput::text(format!(
                "{body}\n\n[{task_id} · {} · cursor {}]",
                reply.state, reply.cursor
            ))
        })
    }
}

#[tokio::test]
async fn shell_output_no_progress_trips_on_third_consecutive_empty_read() {
    let tool = Arc::new(FakeShellOutput::new([(
        "sh1",
        vec![
            ShellOutputReply::ok("running", 0, ""),
            ShellOutputReply::ok("running", 0, ""),
            ShellOutputReply::ok("running", 0, ""),
            ShellOutputReply::ok("running", 0, ""),
            ShellOutputReply::ok("running", 0, ""),
        ],
    )]));
    let h = Harness::with_tools(vec![tool], JS_BUDGET);

    let first = h
        .run(
            "const out = []; \
             for (let i = 0; i < 3; i++) { \
               out.push(await tools.shell_output({ task_id: 'sh1', cursor: 0 })); \
             } \
             return out;",
        )
        .await;
    assert!(
        first.is_error,
        "3rd consecutive empty read must fail: {first:?}"
    );
    let text = output::text(&first);
    assert!(text.contains(TASK_POLLING_NO_PROGRESS_CODE), "{text}");
    assert!(text.contains("sh1"), "{text}");
    assert!(text.contains("completion notification"), "{text}");

    let run = record(&first);
    assert_eq!(run.calls.len(), 3);
    assert_eq!(run.calls[0].state, ProgramCallState::Completed);
    assert_eq!(run.calls[0].error, None);
    assert_eq!(run.calls[1].state, ProgramCallState::Completed);
    assert_eq!(run.calls[1].error, None);
    assert_eq!(run.calls[2].state, ProgramCallState::Failed);
    let call_err = run.calls[2].error.as_deref().unwrap_or("");
    assert!(
        call_err.contains(TASK_POLLING_NO_PROGRESS_CODE),
        "{call_err}"
    );
    assert!(call_err.contains("completion notification"), "{call_err}");

    let second = h
        .run(
            "const a = await tools.shell_output({ task_id: 'sh1', cursor: 0 }); \
             const b = await tools.shell_output({ task_id: 'sh1', cursor: 0 }); \
             return [a, b].length;",
        )
        .await;
    assert!(
        !second.is_error,
        "a new run_code invocation must start with a fresh counter: {second:?}"
    );
    assert_eq!(record(&second).calls.len(), 2);
    assert!(
        record(&second)
            .calls
            .iter()
            .all(|call| call.state == ProgramCallState::Completed)
    );
}

#[tokio::test]
async fn shell_output_progress_and_terminal_state_reset_no_progress_counter() {
    let tool = Arc::new(FakeShellOutput::new([(
        "sh1",
        vec![
            ShellOutputReply::ok("running", 0, ""),
            ShellOutputReply::ok("running", 0, ""),
            ShellOutputReply::ok("running", 5, "tick\n"),
            ShellOutputReply::ok("running", 5, ""),
            ShellOutputReply::ok("running", 5, ""),
            ShellOutputReply::ok("completed", 5, ""),
            ShellOutputReply::ok("completed", 5, ""),
            ShellOutputReply::ok("completed", 5, ""),
        ],
    )]));
    let h = Harness::with_tools(vec![tool], JS_BUDGET);

    let result = h
        .run(
            "const results = []; \
             for (let i = 0; i < 8; i++) { \
               results.push(await tools.shell_output({ task_id: 'sh1', cursor: i < 3 ? 0 : 5 })); \
             } \
             return results.length;",
        )
        .await;
    assert!(!result.is_error, "{result:?}");
    let run = record(&result);
    assert_eq!(run.calls.len(), 8);
    assert!(
        run.calls
            .iter()
            .all(|call| call.state == ProgramCallState::Completed)
    );
}

#[tokio::test]
async fn shell_output_polling_tracks_tasks_independently_when_interleaved() {
    let tool = Arc::new(FakeShellOutput::new([
        (
            "sh1",
            vec![
                ShellOutputReply::ok("running", 10, ""),
                ShellOutputReply::ok("running", 10, ""),
                ShellOutputReply::ok("running", 10, ""),
                ShellOutputReply::ok("running", 10, ""),
                ShellOutputReply::ok("running", 15, "late\n"),
            ],
        ),
        (
            "sh2",
            vec![
                ShellOutputReply::ok("running", 2, "ok"),
                ShellOutputReply::ok("running", 2, ""),
                ShellOutputReply::ok("running", 2, ""),
                ShellOutputReply::ok("running", 2, ""),
            ],
        ),
    ]));
    let h = Harness::with_tools(vec![tool], JS_BUDGET);

    let result = h
        .run(
            "const log = []; \
             const poll = async (task_id, cursor) => { \
               try { \
                 await tools.shell_output({ task_id, cursor }); \
                 log.push(task_id + ':ok'); \
               } catch (e) { \
                 log.push(task_id + ':err:' + e.tool + ':' + e.message.includes('TASK_POLLING_NO_PROGRESS')); \
               } \
             }; \
             await poll('sh1', 10); \
             await poll('sh2', 0); \
             await poll('sh1', 10); \
             await poll('sh2', 2); \
             await poll('sh1', 10); \
             await poll('sh2', 2); \
             await poll('sh1', 10); \
             await poll('sh2', 2); \
             await poll('sh1', 10); \
             return log;",
        )
        .await;
    assert!(!result.is_error, "{result:?}");
    let body = output::text(&result);
    let json_body = body.split("\n\ntool calls:").next().unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(json_body).unwrap(),
        json!([
            "sh1:ok",
            "sh2:ok",
            "sh1:ok",
            "sh2:ok",
            "sh1:err:shell_output:true",
            "sh2:ok",
            "sh1:err:shell_output:true",
            "sh2:err:shell_output:true",
            "sh1:ok",
        ])
    );

    let run = record(&result);
    assert_eq!(run.calls.len(), 9);
    let states: Vec<_> = run.calls.iter().map(|call| call.state).collect();
    assert_eq!(
        states,
        vec![
            ProgramCallState::Completed,
            ProgramCallState::Completed,
            ProgramCallState::Completed,
            ProgramCallState::Completed,
            ProgramCallState::Failed,
            ProgramCallState::Completed,
            ProgramCallState::Failed,
            ProgramCallState::Failed,
            ProgramCallState::Completed,
        ]
    );
    for idx in [4, 6, 7] {
        let err = run.calls[idx].error.as_deref().unwrap_or("");
        assert!(
            err.contains(TASK_POLLING_NO_PROGRESS_CODE),
            "call {idx}: {err}"
        );
    }
    assert!(run.calls[4].error.as_deref().unwrap().contains("cursor 10"));
    assert!(run.calls[7].error.as_deref().unwrap().contains("sh2"));
}

#[tokio::test]
async fn shell_output_replayed_tail_without_cursor_trips_on_third_unchanged_read() {
    let tool = Arc::new(FakeShellOutput::new([(
        "sh1",
        vec![
            ShellOutputReply::ok("running", 2, "hi"),
            ShellOutputReply::ok("running", 2, "hi"),
            ShellOutputReply::ok("running", 2, "hi"),
            ShellOutputReply::ok("running", 2, "hi"),
        ],
    )]));
    let h = Harness::with_tools(vec![tool], JS_BUDGET);

    let result = h
        .run(
            "for (let i = 0; i < 4; i++) { \
               await tools.shell_output({ task_id: 'sh1' }); \
             }",
        )
        .await;
    assert!(result.is_error, "{result:?}");
    let run = record(&result);
    assert_eq!(run.calls.len(), 4);
    assert_eq!(run.calls[0].state, ProgramCallState::Completed);
    assert_eq!(run.calls[1].state, ProgramCallState::Completed);
    assert_eq!(run.calls[2].state, ProgramCallState::Completed);
    assert_eq!(run.calls[3].state, ProgramCallState::Failed);
    assert!(
        run.calls[3]
            .error
            .as_deref()
            .unwrap_or("")
            .contains(TASK_POLLING_NO_PROGRESS_CODE)
    );
}

#[tokio::test]
async fn shell_output_errors_state_transitions_and_concurrent_polls_behave_cleanly() {
    let tool = Arc::new(FakeShellOutput::new([
        (
            "sh1",
            vec![
                ShellOutputReply::ok("starting", 0, ""),
                ShellOutputReply::ok("running", 0, ""),
                ShellOutputReply::err("Cursor 99 is beyond the 0 bytes of output"),
                ShellOutputReply::ok("running", 0, ""),
                ShellOutputReply::ok("running", 0, ""),
            ],
        ),
        (
            "sh2",
            vec![
                ShellOutputReply::ok("running", 0, ""),
                ShellOutputReply::ok("running", 0, ""),
                ShellOutputReply::ok("running", 0, ""),
            ],
        ),
    ]));
    let h = Harness::with_tools(vec![tool], JS_BUDGET);

    let seq = h
        .run(
            "const out = []; \
             const step = async (cursor) => { \
               try { \
                 await tools.shell_output({ task_id: 'sh1', cursor }); \
                 out.push('ok'); \
               } catch (e) { \
                 out.push(e.message); \
               } \
             }; \
             await step(0); \
             await step(0); \
             await step(99); \
             await step(0); \
             await step(0); \
             return out;",
        )
        .await;
    assert!(!seq.is_error, "{seq:?}");
    let run = record(&seq);
    assert_eq!(run.calls.len(), 5);
    assert_eq!(run.calls[0].state, ProgramCallState::Completed);
    assert_eq!(run.calls[1].state, ProgramCallState::Completed);
    assert_eq!(run.calls[2].state, ProgramCallState::Failed);
    let err2 = run.calls[2].error.as_deref().unwrap_or("");
    assert!(err2.contains("Cursor 99"), "{err2}");
    assert!(!err2.contains(TASK_POLLING_NO_PROGRESS_CODE), "{err2}");
    assert_eq!(run.calls[3].state, ProgramCallState::Completed);
    assert_eq!(run.calls[4].state, ProgramCallState::Failed);
    assert!(
        run.calls[4]
            .error
            .as_deref()
            .unwrap_or("")
            .contains(TASK_POLLING_NO_PROGRESS_CODE)
    );

    let concurrent = h
        .run(
            "await Promise.all([ \
               tools.shell_output({ task_id: 'sh2', cursor: 0 }), \
               tools.shell_output({ task_id: 'sh2', cursor: 0 }), \
               tools.shell_output({ task_id: 'sh2', cursor: 0 }), \
             ]);",
        )
        .await;
    assert!(concurrent.is_error, "{concurrent:?}");
    let concurrent_run = record(&concurrent);
    assert_eq!(concurrent_run.calls.len(), 3);
    assert_eq!(
        concurrent_run
            .calls
            .iter()
            .filter(|call| call.state == ProgramCallState::Completed)
            .count(),
        2
    );
    let failed: Vec<_> = concurrent_run
        .calls
        .iter()
        .filter(|call| call.state == ProgramCallState::Failed)
        .collect();
    assert_eq!(failed.len(), 1);
    assert!(
        failed[0]
            .error
            .as_deref()
            .unwrap_or("")
            .contains(TASK_POLLING_NO_PROGRESS_CODE)
    );
}
