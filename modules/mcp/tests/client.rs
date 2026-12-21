#![allow(clippy::unwrap_used)]
#![cfg(feature = "test-server")]

mod support;

use std::sync::atomic::{AtomicU16, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tiechui_module_api::model::{Content, ToolCall};
use tiechui_module_api::protocol::{SessionEpoch, ThreadId, TurnId};
use tiechui_module_api::serde_json::{Value, json};
use tiechui_module_api::tools::ExecutionScope;
use tiechui_module_api::{
    CancellationToken, McpOrigin, McpServerConfig, McpServerDefinition, Module, ModuleConfig,
    Registry, ToolContext, ToolError, async_trait,
};
use tiechui_module_mcp::{
    DeclineElicitation, ElicitationHandler, McpModule, ServerState, tool_name,
};

fn definition(name: &str, delay: u64) -> McpServerDefinition {
    McpServerDefinition {
        name: name.into(),
        config: McpServerConfig {
            command: Some(env!("CARGO_BIN_EXE_mcp-test-server").into()),
            args: vec![delay.to_string()],
            startup_timeout_sec: Some(5.0),
            ..Default::default()
        },
        origin: McpOrigin::Extension("fixture".into()),
    }
}

#[cfg(unix)]
#[tokio::test]
async fn session_drop_and_startup_timeout_kill_the_process_group() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/mcp-tests");
    std::fs::create_dir_all(&root).unwrap();
    let temp = tempfile::tempdir_in(root).unwrap();
    for startup_timeout in [false, true] {
        let path = temp.path().join(if startup_timeout {
            "timeout.pids"
        } else {
            "drop.pids"
        });
        let mut definition = definition("group", if startup_timeout { 3000 } else { 0 });
        definition
            .config
            .env
            .insert("MCP_PID_FILE".into(), path.display().to_string());
        definition
            .config
            .env
            .insert("HOME".into(), temp.path().display().to_string());
        definition
            .config
            .env
            .insert("TIECHUI_HOME".into(), temp.path().display().to_string());
        if startup_timeout {
            definition.config.startup_timeout_sec = Some(1.5);
        }
        let (module, registry, _) = start(vec![definition]);
        ready(&module).await;
        let pids: Vec<i32> = std::fs::read_to_string(&path)
            .unwrap()
            .split_whitespace()
            .map(|s| s.parse().unwrap())
            .collect();
        if startup_timeout {
            assert_eq!(module.statuses()[0].state, ServerState::Failed);
            assert!(
                module.statuses()[0]
                    .error
                    .as_ref()
                    .unwrap()
                    .contains("timed out")
            );
        }
        drop(module);
        drop(registry);
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let running = pids.iter().any(|pid| {
                    let missing = unsafe { libc::kill(*pid, 0) } == -1
                        && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH);
                    #[cfg(target_os = "linux")]
                    let zombie =
                        std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
                            stat.rsplit_once(") ")
                                .is_some_and(|(_, fields)| fields.starts_with("Z "))
                        });
                    #[cfg(not(target_os = "linux"))]
                    let zombie = false;
                    !missing && !zombie
                });
                if !running {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
    }
}

fn start(definitions: Vec<McpServerDefinition>) -> (McpModule, Registry, CancellationToken) {
    let cancel = CancellationToken::new();
    let module = McpModule::start(
        definitions,
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")),
        false,
        cancel.clone(),
        Arc::new(DeclineElicitation),
    );
    let mut registry = Registry::default();
    module
        .register(&mut registry, &ModuleConfig::default())
        .unwrap();
    (module, registry, cancel)
}

fn context(cancel: CancellationToken) -> ToolContext {
    ToolContext {
        invoker: None,
        branch: Default::default(),
        parent_session: None,
        cwd: env!("CARGO_MANIFEST_DIR").into(),
        cancel,
        updates: Arc::new(|_| {}),
        append_entry: Arc::new(|_| Ok(())),
        epoch: SessionEpoch(0),
        scope: ExecutionScope {
            thread_id: ThreadId("test".into()),
            turn_id: TurnId("turn".into()),
        },
        origin: Default::default(),
    }
}

async fn call(
    registry: &Registry,
    name: &str,
    arguments: Value,
    cancel: CancellationToken,
) -> Result<tiechui_module_api::ToolOutput, tiechui_module_api::ToolError> {
    registry
        .tools()
        .get(name)
        .unwrap()
        .run(
            ToolCall {
                id: "call".into(),
                name: name.into(),
                arguments,
                opaque: None,
            },
            context(cancel),
        )
        .await
}

async fn ready(module: &McpModule) {
    tokio::time::timeout(
        Duration::from_secs(5),
        module.wait_for_startup(CancellationToken::new()),
    )
    .await
    .unwrap();
}

#[test]
fn tool_names_match_fixtures() {
    let cases: Value =
        tiechui_module_api::serde_json::from_str(include_str!("fixtures/tool-names.json")).unwrap();
    for case in cases.as_array().unwrap() {
        assert_eq!(
            tool_name(
                case["server"].as_str().unwrap(),
                case["tool"].as_str().unwrap(),
                case["collision"].as_bool().unwrap()
            ),
            case["name"].as_str().unwrap()
        );
    }
}

#[tokio::test]
async fn stdio_listing_calls_errors_elicitation_resources_and_filtering() {
    let (module, registry, cancel) = start(vec![definition("test-server", 0)]);
    ready(&module).await;
    assert_eq!(
        module.statuses()[0].state,
        ServerState::Ready,
        "{:?}",
        module.statuses()
    );
    assert_eq!(module.statuses()[0].tools.len(), 9);
    let names: Vec<_> = registry
        .tools()
        .specs()
        .into_iter()
        .map(|s| s.name)
        .collect();
    assert!(names.contains(&tool_name("test-server", "a-b", true)));
    assert!(names.contains(&tool_name("test-server", "a_b", true)));
    let result = call(
        &registry,
        "mcp__test_server__echo",
        json!({"value":"hello"}),
        cancel.clone(),
    )
    .await
    .unwrap();
    assert!(matches!(&result.content[0], Content::Text { text, .. } if text == "hello"));
    let result = call(
        &registry,
        "mcp__test_server__error",
        json!({}),
        cancel.clone(),
    )
    .await
    .unwrap();
    assert!(result.is_error);
    assert_eq!(
        result.structured_content.unwrap()["structuredContent"]["reason"],
        "fixture"
    );
    let result = call(
        &registry,
        "mcp__test_server__elicit",
        json!({}),
        cancel.clone(),
    )
    .await
    .unwrap();
    assert!(matches!(&result.content[0], Content::Text { text, .. } if text == "Decline"));
    let result = call(&registry, "list_mcp_resources", json!({}), cancel.clone())
        .await
        .unwrap();
    let payload = result.structured_content.unwrap();
    assert_eq!(payload["resources"].as_array().unwrap().len(), 2);
    assert_eq!(payload["resources"][0]["server"], "test-server");
    assert!(payload["resources"][0].get("_meta").is_none());
    let result = call(
        &registry,
        "list_mcp_resources",
        json!({"server":"test-server"}),
        cancel.clone(),
    )
    .await
    .unwrap();
    assert_eq!(result.structured_content.unwrap()["nextCursor"], "second");
    let result = call(
        &registry,
        "list_mcp_resource_templates",
        json!({}),
        cancel.clone(),
    )
    .await
    .unwrap();
    assert_eq!(
        result.structured_content.unwrap()["resourceTemplates"][0]["name"],
        "Fixture"
    );
    let result = call(
        &registry,
        "read_mcp_resource",
        json!({"server":"test-server","uri":"fixture://first"}),
        cancel.clone(),
    )
    .await
    .unwrap();
    assert!(matches!(&result.content[0], Content::Text { text, .. } if text == "resource body"));
    let result = call(
        &registry,
        "mcp__test_server__long",
        json!({}),
        cancel.clone(),
    )
    .await
    .unwrap();
    let path = result.details.unwrap()["fullOutputPath"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "中".repeat(12_000));
    assert!(
        matches!(&result.content[0], Content::Text { text, .. } if text.contains("chars truncated"))
    );
    std::fs::remove_file(path).unwrap();
    cancel.cancel();

    let mut filtered = definition("filtered", 0);
    filtered.config.enabled_tools = Some(vec!["echo".into(), "error".into()]);
    filtered.config.disabled_tools = vec!["error".into()];
    let (module, _, cancel) = start(vec![filtered]);
    ready(&module).await;
    assert_eq!(module.statuses()[0].tools, vec!["mcp__filtered__echo"]);
    cancel.cancel();
}

#[tokio::test]
async fn startup_is_concurrent_failure_is_diagnostic_and_crash_removes_tools() {
    let mut failed = definition("failed", 0);
    failed.config.command = Some("/nonexistent/tiechui-mcp-fixture".into());
    let now = std::time::Instant::now();
    let (module, registry, cancel) = start(vec![
        definition("slow", 1500),
        definition("fast", 0),
        failed,
    ]);
    assert!(now.elapsed() < Duration::from_millis(100));
    tokio::time::timeout(Duration::from_secs(2), async {
        while registry.tools().get("mcp__fast__echo").is_none() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert!(registry.tools().get("mcp__slow__echo").is_none());
    ready(&module).await;
    let failed = module
        .statuses()
        .into_iter()
        .find(|s| s.name == "failed")
        .unwrap();
    assert_eq!(failed.state, ServerState::Failed);
    assert!(failed.error.is_some());
    assert!(
        call(&registry, "mcp__fast__crash", json!({}), cancel.clone())
            .await
            .is_err()
    );
    tokio::time::timeout(Duration::from_secs(1), async {
        while registry.tools().get("mcp__fast__echo").is_some() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        module
            .statuses()
            .into_iter()
            .find(|s| s.name == "fast")
            .unwrap()
            .state,
        ServerState::Failed
    );
    cancel.cancel();
}

#[tokio::test]
async fn project_sources_require_trust_and_disabled_never_start() {
    let mut project = definition("project", 0);
    project.origin = McpOrigin::Project("project.toml".into());
    let mut disabled = definition("disabled", 0);
    disabled.config.enabled = Some(false);
    let (module, registry, cancel) = start(vec![project.clone(), disabled]);
    ready(&module).await;
    assert!(registry.tools().specs().is_empty());
    assert!(
        module
            .statuses()
            .iter()
            .all(|s| s.state == ServerState::Disabled)
    );
    cancel.cancel();
    let cancel = CancellationToken::new();
    let module = McpModule::start(
        vec![project],
        std::path::Path::new("."),
        true,
        cancel.clone(),
        Arc::new(DeclineElicitation),
    );
    ready(&module).await;
    assert_eq!(module.statuses()[0].state, ServerState::Ready);
    cancel.cancel();
}

async fn spawn_http_mcp_server() -> (
    std::net::SocketAddr,
    support::TestServer,
    tokio::task::JoinHandle<()>,
) {
    use rmcp::transport::streamable_http_server::{
        StreamableHttpService, session::local::LocalSessionManager,
    };
    let handler = support::TestServer::default();
    let clone = handler.clone();
    let service = StreamableHttpService::new(
        move || Ok(clone.clone()),
        Arc::new(LocalSessionManager::default()),
        Default::default(),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let http = tokio::spawn(async move {
        axum::serve(listener, axum::Router::new().nest_service("/mcp", service))
            .await
            .unwrap();
    });
    (addr, handler, http)
}

#[tokio::test]
async fn streamable_http_calls_cancellation_and_timeout_notify_the_server() {
    let (addr, handler, http) = spawn_http_mcp_server().await;
    let cancelled = handler.cancelled.clone();
    let mut definition = definition("http", 0);
    definition.config.command = None;
    definition.config.url = Some(format!("http://{addr}/mcp"));
    definition.config.tool_timeout_sec = Some(0.15);
    let (module, registry, cancel) = start(vec![definition]);
    ready(&module).await;
    assert_eq!(
        module.statuses()[0].state,
        ServerState::Ready,
        "{:?}",
        module.statuses()
    );
    let result = call(
        &registry,
        "mcp__http__echo",
        json!({"value":"http"}),
        cancel.clone(),
    )
    .await
    .unwrap();
    assert!(matches!(&result.content[0], Content::Text { text, .. } if text == "http"));
    let call_cancel = CancellationToken::new();
    let cancelling = call_cancel.clone();
    let operation = call(&registry, "mcp__http__wait", json!({}), call_cancel);
    let timer = async {
        tokio::time::sleep(Duration::from_millis(50)).await;
        cancelling.cancel();
    };
    let (result, _) = tokio::join!(operation, timer);
    assert!(result.unwrap_err().0.contains("cancelled"));
    let result = call(&registry, "mcp__http__wait", json!({}), cancel.clone()).await;
    assert!(result.is_err());
    tokio::time::timeout(Duration::from_secs(1), async {
        while cancelled.load(Ordering::SeqCst) < 2 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    cancel.cancel();
    http.abort();
}

#[tokio::test]
async fn definitions_preserve_environment_cwd_and_trust() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/mcp-tests");
    std::fs::create_dir_all(&root).unwrap();
    let temp = tempfile::tempdir_in(root).unwrap();
    let mut source = definition("source", 0);
    source.config.cwd = Some(temp.path().canonicalize().unwrap());
    source.config.env_vars = vec!["CARGO".into()];
    source
        .config
        .env
        .insert("MCP_EXPLICIT".into(), "fixture".into());
    source
        .config
        .env
        .insert("HOME".into(), temp.path().display().to_string());
    source
        .config
        .env
        .insert("TIECHUI_HOME".into(), temp.path().display().to_string());
    let mut untrusted = definition("untrusted", 0);
    untrusted.config.command = Some("/nonexistent/project".into());
    untrusted.origin = McpOrigin::Project(temp.path().join("project.toml"));
    let cancel = CancellationToken::new();
    let module = McpModule::start(
        vec![source, untrusted],
        temp.path(),
        false,
        cancel.clone(),
        Arc::new(DeclineElicitation),
    );
    let mut registry = Registry::default();
    module
        .register(&mut registry, &ModuleConfig::default())
        .unwrap();
    ready(&module).await;
    let result = call(
        &registry,
        "mcp__source__environment",
        json!({}),
        cancel.clone(),
    )
    .await
    .unwrap();
    let Content::Text { text, .. } = &result.content[0] else {
        panic!("expected text");
    };
    let environment: Value = tiechui_module_api::serde_json::from_str(text).unwrap();
    assert_eq!(
        std::path::Path::new(environment["cwd"].as_str().unwrap())
            .canonicalize()
            .unwrap(),
        temp.path().canonicalize().unwrap()
    );
    assert_eq!(environment["explicit"], "fixture");
    assert_eq!(environment["forwarded"], json!(std::env::var("CARGO").ok()));
    assert_eq!(environment["unrequested"], Value::Null);
    assert_eq!(
        module
            .statuses()
            .into_iter()
            .find(|s| s.name == "untrusted")
            .unwrap()
            .state,
        ServerState::Disabled
    );
    cancel.cancel();
}

fn start_with_network(
    def: McpServerDefinition,
    cwd: &std::path::Path,
    network: tiechui_module_api::NetworkConfig,
) -> (McpModule, Registry, CancellationToken) {
    let cfg = ModuleConfig {
        network,
        ..Default::default()
    };
    let cancel = CancellationToken::new();
    let module = McpModule::start_with_profile(
        vec![def],
        cwd,
        false,
        cancel.clone(),
        Arc::new(DeclineElicitation),
        None,
        cfg.network.clone(),
    );
    let mut registry = Registry::default();
    module.register(&mut registry, &cfg).unwrap();
    (module, registry, cancel)
}

async fn assert_http_mcp_fails_closed(
    def: McpServerDefinition,
    proxy_url: String,
    secret: &str,
    calls: &std::sync::atomic::AtomicUsize,
) {
    let calls_before = calls.load(Ordering::SeqCst);
    let cwd = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let (failed_mod, _, failed_cancel) = start_with_network(
        def,
        cwd,
        tiechui_module_api::NetworkConfig {
            proxy: Some(proxy_url),
            no_proxy: None,
            ca_cert: None,
        },
    );
    ready(&failed_mod).await;
    let status = &failed_mod.statuses()[0];
    assert_eq!(status.state, ServerState::Failed);
    let err_msg = status.error.as_deref().unwrap_or_default();
    assert!(!err_msg.contains(secret), "{err_msg}");
    assert_eq!(calls.load(Ordering::SeqCst), calls_before);
    failed_cancel.cancel();
}

async fn assert_http_mcp_echo_via_proxy(def: McpServerDefinition, proxy_url: String) {
    let cwd = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let (module, registry, cancel) = start_with_network(
        def,
        cwd,
        tiechui_module_api::NetworkConfig {
            proxy: Some(proxy_url),
            no_proxy: None,
            ca_cert: None,
        },
    );
    ready(&module).await;
    assert_eq!(module.statuses()[0].state, ServerState::Ready);
    let out = call(
        &registry,
        "mcp__http__echo",
        json!({"value": "via-socks"}),
        cancel.clone(),
    )
    .await
    .unwrap();
    assert!(matches!(&out.content[0], Content::Text { text, .. } if text == "via-socks"));
    cancel.cancel();
}

#[tokio::test]
async fn streamable_http_mcp_routes_through_socks5_fails_closed_and_redacts_password() {
    use tiechui_config::test_support::Socks5TestProxy;

    tokio::time::timeout(Duration::from_secs(20), async {
        let (addr, handler, http) = spawn_http_mcp_server().await;
        let mut socks = Socks5TestProxy::start(Some(("mcpuser", "mcp-secret-pw")));
        let proxy_url = format!("socks5://mcpuser:mcp-secret-pw@{}", socks.addr());

        let mut def = definition("http", 0);
        def.config.command = None;
        def.config.url = Some(format!("http://{addr}/mcp"));

        assert_http_mcp_echo_via_proxy(def.clone(), proxy_url.clone()).await;
        assert!(socks.hits() >= 1);

        socks.shutdown();
        assert_http_mcp_fails_closed(
            def.clone(),
            proxy_url.clone(),
            "mcp-secret-pw",
            &handler.calls,
        )
        .await;

        let cwd = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let (bypass_mod, _, bypass_cancel) = start_with_network(
            def,
            cwd,
            tiechui_module_api::NetworkConfig {
                proxy: Some(proxy_url),
                no_proxy: Some("127.0.0.1".into()),
                ca_cert: None,
            },
        );
        ready(&bypass_mod).await;
        assert_eq!(bypass_mod.statuses()[0].state, ServerState::Ready);
        bypass_cancel.cancel();
        http.abort();
    })
    .await
    .expect("streamable HTTP MCP proxy test timed out");
}

async fn fetch_stdio_mcp_env(
    cwd: &std::path::Path,
    network: tiechui_module_api::NetworkConfig,
) -> Value {
    let mut def = definition("stdioenv", 0);
    def.config.env_vars = vec!["PATH".into()];
    let cwd_str = cwd.display().to_string();
    def.config.env.insert("HOME".into(), cwd_str.clone());
    def.config.env.insert("TIECHUI_HOME".into(), cwd_str);
    let (module, registry, cancel) = start_with_network(def, cwd, network);
    ready(&module).await;
    let out = call(
        &registry,
        "mcp__stdioenv__environment",
        json!({}),
        cancel.clone(),
    )
    .await
    .unwrap();
    cancel.cancel();
    let Content::Text { text, .. } = &out.content[0] else {
        panic!("expected text");
    };
    let parsed: Value = tiechui_module_api::serde_json::from_str(text).unwrap();
    parsed["vars"].clone()
}

#[tokio::test]
async fn stdio_mcp_injects_proxy_and_ca_env_and_preserves_unconfigured_env() {
    tokio::time::timeout(Duration::from_secs(20), async {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/mcp-tests");
        std::fs::create_dir_all(&root).unwrap();
        let temp = tempfile::tempdir_in(root).unwrap();
        let ca_path = temp.path().join("corp-ca.pem");
        std::fs::write(&ca_path, "dummy-pem\n").unwrap();

        let vars = fetch_stdio_mcp_env(
            temp.path(),
            tiechui_module_api::NetworkConfig {
                proxy: Some("http://127.0.0.1:7890".into()),
                no_proxy: None,
                ca_cert: Some(ca_path.clone()),
            },
        )
        .await;
        // Windows environment names are case-insensitive, so the lowercase copies merge into the uppercase ones.
        let proxy_keys: &[&str] = if cfg!(windows) {
            &["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY"]
        } else {
            &[
                "HTTP_PROXY",
                "HTTPS_PROXY",
                "ALL_PROXY",
                "http_proxy",
                "https_proxy",
                "all_proxy",
            ]
        };
        for key in proxy_keys {
            assert_eq!(vars[key], "http://127.0.0.1:7890", "{key}");
        }
        assert_eq!(vars["NO_PROXY"], "");
        if !cfg!(windows) {
            assert_eq!(vars["no_proxy"], "");
        }
        let ca_str = ca_path.display().to_string();
        for key in [
            "SSL_CERT_FILE",
            "NODE_EXTRA_CA_CERTS",
            "CURL_CA_BUNDLE",
            "REQUESTS_CA_BUNDLE",
            "GIT_SSL_CAINFO",
        ] {
            assert_eq!(vars[key], ca_str, "{key}");
        }

        let unconfigured =
            fetch_stdio_mcp_env(temp.path(), tiechui_module_api::NetworkConfig::default()).await;
        assert_eq!(unconfigured["NO_PROXY"], Value::Null);
        assert_eq!(unconfigured["HTTP_PROXY"], Value::Null);
        assert_eq!(unconfigured["SSL_CERT_FILE"], Value::Null);
    })
    .await
    .expect("stdio MCP env injection test timed out");
}

#[tokio::test]
async fn stdio_mcp_disk_cache_lazy_startup_and_drift_refresh() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/mcp-tests");
    std::fs::create_dir_all(&root).unwrap();
    let temp = tempfile::tempdir_in(root).unwrap();
    let home = temp.path().join("home");
    let pid_file = temp.path().join("server.pids");
    let mut def = definition("cached", 1100);
    def.config
        .env
        .insert("MCP_PID_FILE".into(), pid_file.display().to_string());
    let cwd = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));

    let cancel1 = CancellationToken::new();
    let mod1 = McpModule::start_with_profile(
        vec![def.clone()],
        cwd,
        false,
        cancel1.clone(),
        Arc::new(DeclineElicitation),
        Some(&home),
        tiechui_module_api::NetworkConfig::default(),
    );
    assert!(mod1.has_starting());
    ready(&mod1).await;
    assert_eq!(mod1.statuses()[0].state, ServerState::Ready);
    assert!(pid_file.exists(), "cold start should spawn server");
    let cache_file = home.join("cache/mcp-tools.json");
    assert!(cache_file.exists(), "cold start should create cache file");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&cache_file).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            std::fs::metadata(home.join("cache"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
    }
    drop(mod1);
    cancel1.cancel();
    std::fs::remove_file(&pid_file).unwrap();

    let start_at = std::time::Instant::now();
    let other_worktree = temp.path().join("other-worktree");
    std::fs::create_dir_all(&other_worktree).unwrap();
    let cancel2 = CancellationToken::new();
    let mod2 = McpModule::start_with_profile_async(
        vec![def.clone()],
        &other_worktree,
        false,
        cancel2.clone(),
        Arc::new(DeclineElicitation),
        Some(&home),
        tiechui_module_api::NetworkConfig::default(),
    )
    .await;
    assert!(!mod2.has_starting());
    ready(&mod2).await;
    assert!(
        start_at.elapsed() < Duration::from_millis(500),
        "cache hit should skip slow startup"
    );
    assert!(!pid_file.exists(), "cache hit must spawn 0 child processes");
    let mut reg2 = Registry::default();
    mod2.register(&mut reg2, &ModuleConfig::default()).unwrap();
    assert!(reg2.tools().get("mcp__cached__echo").is_some());

    let output = call(
        &reg2,
        "mcp__cached__echo",
        json!({"value": "lazy-ok"}),
        cancel2.clone(),
    )
    .await
    .unwrap();
    assert!(pid_file.exists(), "first tools/call must lazily spawn");
    assert!(matches!(&output.content[0], Content::Text { text, .. } if text == "lazy-ok"));
    drop(reg2);
    drop(mod2);
    cancel2.cancel();
    let _ = std::fs::remove_file(&pid_file);

    let mut cached_json: Value =
        tiechui_module_api::serde_json::from_slice(&std::fs::read(&cache_file).unwrap()).unwrap();
    let servers_map = cached_json["servers"].as_object_mut().unwrap();
    let entry = servers_map.values_mut().next().unwrap();
    entry["tools"] = json!([{
        "name": "removed_tool",
        "description": "stale cached tool",
        "inputSchema": {"type": "object", "properties": {}}
    }]);
    std::fs::write(
        &cache_file,
        tiechui_module_api::serde_json::to_vec(&cached_json).unwrap(),
    )
    .unwrap();

    let cancel3 = CancellationToken::new();
    let mod3 = McpModule::start_with_profile(
        vec![def],
        cwd,
        false,
        cancel3.clone(),
        Arc::new(DeclineElicitation),
        Some(&home),
        tiechui_module_api::NetworkConfig::default(),
    );
    let mut reg3 = Registry::default();
    mod3.register(&mut reg3, &ModuleConfig::default()).unwrap();
    assert!(reg3.tools().get("mcp__cached__removed_tool").is_some());
    let err = call(
        &reg3,
        "mcp__cached__removed_tool",
        json!({}),
        cancel3.clone(),
    )
    .await
    .unwrap_err();
    assert!(
        err.0.contains("no longer available") && err.0.contains("refreshed tool cache"),
        "{}",
        err.0
    );
    let refreshed: Value =
        tiechui_module_api::serde_json::from_slice(&std::fs::read(&cache_file).unwrap()).unwrap();
    let refreshed_text = refreshed.to_string();
    assert!(!refreshed_text.contains("removed_tool"));
    assert!(refreshed_text.contains("\"echo\""));
    drop(reg3);
    drop(mod3);
    cancel3.cancel();
}

#[tokio::test]
async fn elicitation_propagates_unique_in_flight_turn_id_and_omits_ambiguous_turns() {
    type RecordedElicitation = (String, Option<TurnId>);
    struct RecordingElicitation(Arc<Mutex<Vec<RecordedElicitation>>>);

    #[async_trait]
    impl ElicitationHandler for RecordingElicitation {
        async fn elicit(
            &self,
            server: &str,
            turn_id: Option<TurnId>,
            _: Value,
            _: CancellationToken,
        ) -> Result<Value, ToolError> {
            self.0.lock().unwrap().push((server.to_owned(), turn_id));
            Ok(json!({"action": "accept"}))
        }
    }

    let (addr, handler, http) = spawn_http_mcp_server().await;
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let mut def = definition("elicit-http", 0);
    def.config.command = None;
    def.config.url = Some(format!("http://{addr}/mcp"));
    def.config.tool_timeout_sec = Some(5.0);

    let cancel = CancellationToken::new();
    let module = McpModule::start(
        vec![def],
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")),
        false,
        cancel.clone(),
        Arc::new(RecordingElicitation(recorded.clone())),
    );
    let mut registry = Registry::default();
    module
        .register(&mut registry, &ModuleConfig::default())
        .unwrap();
    ready(&module).await;
    assert_eq!(module.statuses()[0].state, ServerState::Ready);

    let run_with_turn = |name: &str, turn: &str, call_cancel: CancellationToken| {
        let tool = registry.tools().get(name).unwrap();
        let mut ctx = context(call_cancel);
        ctx.scope.turn_id = TurnId(turn.into());
        let call = ToolCall {
            id: format!("call-{turn}"),
            name: name.into(),
            arguments: json!({}),
            opaque: None,
        };
        async move { tool.run(call, ctx).await }
    };

    let output = run_with_turn("mcp__elicit_http__elicit", "side-1", cancel.clone())
        .await
        .unwrap();
    assert!(matches!(&output.content[0], Content::Text { text, .. } if text == "Accept"));
    assert_eq!(
        *recorded.lock().unwrap(),
        vec![("elicit-http".into(), Some(TurnId("side-1".into())))]
    );

    let wait_cancel = CancellationToken::new();
    let calls_before = handler.calls.load(Ordering::SeqCst);
    let wait_task = tokio::spawn(run_with_turn(
        "mcp__elicit_http__wait",
        "main-1",
        wait_cancel.clone(),
    ));
    tokio::time::timeout(Duration::from_secs(2), async {
        while handler.calls.load(Ordering::SeqCst) == calls_before {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();

    let output = run_with_turn("mcp__elicit_http__elicit", "side-1", cancel.clone())
        .await
        .unwrap();
    assert!(matches!(&output.content[0], Content::Text { text, .. } if text == "Accept"));
    assert_eq!(
        *recorded.lock().unwrap(),
        vec![
            ("elicit-http".into(), Some(TurnId("side-1".into()))),
            ("elicit-http".into(), None),
        ]
    );

    wait_cancel.cancel();
    let _ = wait_task.await.unwrap();
    cancel.cancel();
    http.abort();
}

fn http_def(name: &str, addr: std::net::SocketAddr) -> McpServerDefinition {
    let mut def = definition(name, 0);
    def.config.command = None;
    def.config.url = Some(format!("http://{addr}/mcp"));
    def
}

async fn user_input(registry: &Registry) {
    let context = tiechui_module_api::LifecycleContext {
        session_id: "sess-1".into(),
        turn_id: "turn-2".into(),
        cwd: env!("CARGO_MANIFEST_DIR").into(),
        transcript_path: None,
        model: "test".into(),
    };
    let event = tiechui_module_api::LifecycleEvent::UserInput {
        content: vec![tiechui_module_api::protocol::InputContent::Text {
            text: "next turn".into(),
        }],
    };
    registry.lifecycle_interceptors()[0]
        .on_event(&event, &context, CancellationToken::new())
        .await
        .unwrap();
}

async fn spawn_gated_http(
    fail_status: Arc<AtomicU16>,
    hits: Arc<AtomicUsize>,
) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
    use axum::http::StatusCode;
    use axum::middleware::{self, Next};
    use axum::response::IntoResponse;
    use rmcp::transport::streamable_http_server::{
        StreamableHttpService, session::local::LocalSessionManager,
    };
    let handler = support::TestServer::default();
    let clone = handler.clone();
    let service = StreamableHttpService::new(
        move || Ok(clone.clone()),
        Arc::new(LocalSessionManager::default()),
        Default::default(),
    );
    let gate = move |req: axum::extract::Request, next: Next| {
        let fail_status = Arc::clone(&fail_status);
        let hits = Arc::clone(&hits);
        async move {
            hits.fetch_add(1, Ordering::SeqCst);
            let code = fail_status.load(Ordering::SeqCst);
            if code != 0 {
                return StatusCode::from_u16(code)
                    .unwrap_or(StatusCode::SERVICE_UNAVAILABLE)
                    .into_response();
            }
            next.run(req).await
        }
    };
    let router = axum::Router::new()
        .nest_service("/mcp", service)
        .layer(middleware::from_fn(gate));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    (addr, handle)
}

#[tokio::test]
async fn transient_http_startup_failure_retries_on_later_turn_with_backoff_and_leaves_peers_alone()
{
    let flaky_status = Arc::new(AtomicU16::new(503));
    let (flaky_addr, flaky_http) = spawn_gated_http(flaky_status.clone(), Arc::default()).await;

    let healthy_status = Arc::new(AtomicU16::new(0));
    let healthy_hits = Arc::new(AtomicUsize::new(0));
    let (healthy_addr, healthy_http) = spawn_gated_http(healthy_status, healthy_hits.clone()).await;

    let forbidden_status = Arc::new(AtomicU16::new(403));
    let forbidden_hits = Arc::new(AtomicUsize::new(0));
    let (forbidden_addr, forbidden_http) =
        spawn_gated_http(forbidden_status, forbidden_hits.clone()).await;

    let down_status = Arc::new(AtomicU16::new(503));
    let down_hits = Arc::new(AtomicUsize::new(0));
    let (down_addr, down_http) = spawn_gated_http(down_status, down_hits.clone()).await;

    let (module, registry, cancel) = start(vec![
        http_def("flaky", flaky_addr),
        http_def("healthy", healthy_addr),
        http_def("forbidden", forbidden_addr),
        http_def("stilldown", down_addr),
    ]);
    ready(&module).await;

    let state_of = |name: &str| {
        module
            .statuses()
            .into_iter()
            .find(|s| s.name == name)
            .unwrap()
            .state
    };
    assert_eq!(state_of("healthy"), ServerState::Ready);
    assert_eq!(state_of("flaky"), ServerState::Failed);
    assert_eq!(state_of("forbidden"), ServerState::Failed);
    assert_eq!(state_of("stilldown"), ServerState::Failed);
    assert!(registry.tools().get("mcp__flaky__echo").is_none());
    let healthy_hits_after_startup = healthy_hits.load(Ordering::SeqCst);
    let forbidden_hits_after_startup = forbidden_hits.load(Ordering::SeqCst);
    let down_hits_after_startup = down_hits.load(Ordering::SeqCst);

    flaky_status.store(0, Ordering::SeqCst);
    user_input(&registry).await;
    ready(&module).await;

    assert_eq!(state_of("flaky"), ServerState::Ready);
    assert_eq!(state_of("healthy"), ServerState::Ready);
    assert_eq!(state_of("forbidden"), ServerState::Failed);
    assert_eq!(state_of("stilldown"), ServerState::Failed);
    assert_eq!(
        healthy_hits.load(Ordering::SeqCst),
        healthy_hits_after_startup,
        "healthy server must not reinitialize"
    );
    assert_eq!(
        forbidden_hits.load(Ordering::SeqCst),
        forbidden_hits_after_startup,
        "non-transient 403 server must not be retried"
    );
    let down_hits_after_first_retry = down_hits.load(Ordering::SeqCst);
    assert!(
        down_hits_after_first_retry > down_hits_after_startup,
        "first retry after initial 503 should run immediately on next turn"
    );

    let out = call(
        &registry,
        "mcp__flaky__echo",
        json!({"value": "recovered"}),
        cancel.clone(),
    )
    .await
    .unwrap();
    assert!(matches!(&out.content[0], Content::Text { text, .. } if text == "recovered"));

    user_input(&registry).await;
    assert!(!module.has_starting());
    assert_eq!(
        down_hits.load(Ordering::SeqCst),
        down_hits_after_first_retry,
        "second immediate retry must be suppressed by backoff"
    );

    cancel.cancel();
    flaky_http.abort();
    healthy_http.abort();
    forbidden_http.abort();
    down_http.abort();
}

#[tokio::test]
async fn user_input_does_not_wait_for_or_duplicate_a_pending_http_retry() {
    use tokio::time::timeout;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut def = http_def("silent", listener.local_addr().unwrap());
    def.config.startup_timeout_sec = Some(2.0);
    let (module, registry, cancel) = start(vec![def]);
    let accept = || timeout(Duration::from_secs(1), listener.accept());
    let _initial = accept().await.unwrap().unwrap();
    ready(&module).await;
    assert_eq!(module.statuses()[0].state, ServerState::Failed);

    let submit = || timeout(Duration::from_millis(250), user_input(&registry));
    submit().await.expect("user input waited for the retry");
    let _pending = accept().await.unwrap().unwrap();
    submit()
        .await
        .expect("user input waited on the pending retry");
    assert!(module.has_starting());
    assert!(
        timeout(Duration::from_millis(100), listener.accept())
            .await
            .is_err()
    );
    cancel.cancel();
}

#[tokio::test(start_paused = true)]
async fn http_retries_stop_after_five_attempts_until_explicit_restart() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut def = http_def("silent", listener.local_addr().unwrap());
    def.config.startup_timeout_sec = Some(1.0);
    def.origin = McpOrigin::User(Default::default());
    let mut config = ModuleConfig::default();
    config
        .mcp_servers
        .insert(def.name.clone(), def.config.clone());
    let (module, registry, cancel) = start(vec![def]);
    ready(&module).await;
    for delay in [0, 1, 2, 4, 8] {
        if delay > 0 {
            user_input(&registry).await;
            assert!(!module.has_starting(), "retried before backoff elapsed");
            tokio::time::advance(Duration::from_secs(delay)).await;
        }
        user_input(&registry).await;
        assert!(module.has_starting(), "retry due after {delay}s");
        ready(&module).await;
    }
    let error = module.statuses()[0].error.clone().unwrap();
    for _ in 0..2 {
        tokio::time::advance(Duration::from_secs(60)).await;
        user_input(&registry).await;
        let status = &module.statuses()[0];
        assert_eq!(status.state, ServerState::Failed);
        assert_eq!(status.error.as_ref(), Some(&error));
    }

    let save = |name| {
        module.reconcile_config(
            &config,
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")),
            None,
            false,
            Arc::new(DeclineElicitation),
            Some(name),
        )
    };
    assert!(!save("other"));
    assert!(save("silent"));
    assert!(module.has_starting());
    ready(&module).await;
    user_input(&registry).await;
    assert!(module.has_starting(), "a fresh registration resets the cap");
    cancel.cancel();
}

#[tokio::test]
async fn later_background_http_retry_publishes_recovered_tools() {
    let status = Arc::new(AtomicU16::new(503));
    let (addr, http) = spawn_gated_http(status.clone(), Arc::default()).await;
    let (module, registry, cancel) = start(vec![http_def("later", addr)]);
    ready(&module).await;
    user_input(&registry).await;
    assert!(module.has_starting());
    ready(&module).await;
    assert_eq!(module.statuses()[0].state, ServerState::Failed);
    assert!(registry.tools().get("mcp__later__echo").is_none());

    status.store(0, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_secs(1)).await;
    user_input(&registry).await;
    assert!(module.has_starting());
    ready(&module).await;
    assert_eq!(module.statuses()[0].state, ServerState::Ready);
    let out = call(
        &registry,
        "mcp__later__echo",
        json!({"value": "back"}),
        cancel.clone(),
    )
    .await
    .unwrap();
    assert!(matches!(&out.content[0], Content::Text { text, .. } if text == "back"));
    cancel.cancel();
    http.abort();
}
