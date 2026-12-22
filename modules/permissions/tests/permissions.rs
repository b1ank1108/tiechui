#![allow(clippy::unwrap_used)]

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use tiechui_module_api::{
    BeforeToolCall, CancellationToken, Module, ModuleConfig, PermissionMode, Registry, ToolContext,
    ToolError, async_trait,
    model::ToolCall,
    protocol::{SessionEpoch, ThreadId, TurnId},
    serde_json::{self, Value, json},
    tools::{CustomSessionEntry, ExecutionScope},
};
use tiechui_module_permissions::{
    ApprovalDecision, ApprovalRequest, ApprovalRequester, HeadlessPolicy, PermissionsModule,
};

#[derive(Default)]
struct Prompter {
    requests: Mutex<Vec<ApprovalRequest>>,
    decision: Mutex<Option<ApprovalDecision>>,
}

#[async_trait]
impl ApprovalRequester for Prompter {
    async fn request(
        &self,
        request: ApprovalRequest,
        _: CancellationToken,
    ) -> Result<ApprovalDecision, ToolError> {
        self.requests.lock().unwrap().push(request);
        Ok(self
            .decision
            .lock()
            .unwrap()
            .clone()
            .unwrap_or(ApprovalDecision::Deny {
                reason: Some("Fixture refusal".into()),
            }))
    }
}

struct Fixture {
    _root: tempfile::TempDir,
    cwd: PathBuf,
    home: PathBuf,
    registry: Registry,
    prompter: Arc<Prompter>,
    entries: Arc<Mutex<Vec<CustomSessionEntry>>>,
}

impl Fixture {
    fn new(rules: Option<Value>) -> Self {
        let directory =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/permissions-tests");
        std::fs::create_dir_all(&directory).unwrap();
        let root = tempfile::tempdir_in(directory).unwrap();
        let cwd = root.path().canonicalize().unwrap();
        let home = cwd.join("home");
        std::fs::create_dir(&home).unwrap();
        let prompter = Arc::new(Prompter::default());
        let module = PermissionsModule::with_requester(cwd.clone(), home.clone(), prompter.clone());
        let mut config = ModuleConfig::default();
        config.permissions.rules = rules.map(|v| serde_json::from_value(v).unwrap());
        let registry = Registry::from_modules(&[&module], &config).unwrap();
        Self {
            _root: root,
            cwd,
            home,
            registry,
            prompter,
            entries: Arc::new(Mutex::new(Vec::new())),
        }
    }
    fn context(&self) -> ToolContext {
        let entries = self.entries.clone();
        ToolContext {
            invoker: None,
            branch: Default::default(),
            parent_session: None,
            cwd: self.cwd.clone(),
            cancel: CancellationToken::new(),
            updates: Arc::new(|_| {}),
            append_entry: Arc::new(move |entry| {
                entries.lock().unwrap().push(entry);
                Ok(())
            }),
            epoch: SessionEpoch(0),
            scope: ExecutionScope {
                thread_id: ThreadId("test".into()),
                turn_id: TurnId("turn".into()),
            },
            origin: Default::default(),
        }
    }
    async fn call_ctx(&self, name: &str, arguments: Value, ctx: ToolContext) -> BeforeToolCall {
        self.registry.interceptors()[0]
            .interceptor
            .before(
                &ToolCall {
                    id: "fixture".into(),
                    name: name.into(),
                    arguments,
                    opaque: None,
                },
                ctx,
            )
            .await
            .unwrap()
    }
    async fn call(&self, name: &str, arguments: Value) -> BeforeToolCall {
        self.call_ctx(name, arguments, self.context()).await
    }
    async fn bash(&self, command: &str) -> BeforeToolCall {
        self.call("bash", json!({"command": command})).await
    }
    fn asks(&self) -> usize {
        self.prompter.requests.lock().unwrap().len()
    }
}

fn allow() -> Value {
    json!({"surface":"*", "pattern":"*", "action":"allow"})
}

/// Allows everything except removal, which asks.
fn permissive() -> Option<Value> {
    Some(json!([
        allow(),
        rule("bash", "rm *", "ask"),
        rule("bash", "rm", "ask")
    ]))
}

#[test]
fn permissions_module_is_enabled_and_mandatory_by_default() {
    let f = Fixture::new(None);
    let module = PermissionsModule::headless(f.cwd, f.home, HeadlessPolicy::default());
    assert_eq!(module.id(), "permissions");
    assert!(module.default_enabled());
    assert!(module.mandatory());
}

#[tokio::test]
async fn empty_project_contributes_no_defaults_and_trusted_overrides_apply() {
    let mut f = Fixture::new(None);
    let module =
        PermissionsModule::with_requester(f.cwd.clone(), f.home.clone(), f.prompter.clone());
    let mut config = ModuleConfig::default();
    config.permissions.rules =
        Some(serde_json::from_value(json!([rule("*", "*", "deny")])).unwrap());
    f.registry = Registry::from_modules(&[&module], &config).unwrap();
    denied(f.call("write", json!({"path":"project.txt"})).await);
    assert_eq!(f.asks(), 0);
    config.permissions.project_rules =
        serde_json::from_value(json!([rule("write", "*", "allow")])).unwrap();
    f.registry = Registry::from_modules(&[&module], &config).unwrap();
    assert_eq!(
        f.call("write", json!({"path":"project.txt"})).await,
        BeforeToolCall::Allow
    );
    config.permissions.project_invalid = true;
    f.registry = Registry::from_modules(&[&module], &config).unwrap();
    denied(f.call("write", json!({"path":"project.txt"})).await);
    assert!(f.asks() > 0);
}

#[tokio::test]
async fn direction_overrides_sugar_independent_of_text_order_and_edit_checks_both() {
    for rules in [
        json!([
            allow(),
            rule("path", "*.env", "deny"),
            rule("path_read", "*.env", "allow")
        ]),
        json!([
            allow(),
            rule("path_read", "*.env", "allow"),
            rule("path", "*.env", "deny")
        ]),
    ] {
        let f = Fixture::new(Some(rules));
        assert_eq!(
            f.call("read", json!({"path":"private.env"})).await,
            BeforeToolCall::Allow
        );
        denied(f.call("write", json!({"path":"private.env"})).await);
        denied(f.call("edit", json!({"path":"private.env"})).await);
    }
}

struct WaitingApproval {
    ready: tokio::sync::Notify,
}

struct DeferredApproval {
    calls: std::sync::atomic::AtomicUsize,
    ready: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

#[async_trait]
impl ApprovalRequester for DeferredApproval {
    async fn request(
        &self,
        _: ApprovalRequest,
        _: CancellationToken,
    ) -> Result<ApprovalDecision, ToolError> {
        if self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
            self.ready.notify_one();
            self.release.notified().await;
            Ok(ApprovalDecision::AllowSession {
                both_directions: false,
            })
        } else {
            Ok(ApprovalDecision::Deny { reason: None })
        }
    }
}

#[tokio::test]
async fn late_approval_cannot_grant_into_a_new_epoch() {
    let f = Fixture::new(None);
    let requester = Arc::new(DeferredApproval {
        calls: std::sync::atomic::AtomicUsize::new(0),
        ready: tokio::sync::Notify::new(),
        release: tokio::sync::Notify::new(),
    });
    let module =
        PermissionsModule::with_requester(f.cwd.clone(), f.home.clone(), requester.clone());
    let mut config = ModuleConfig::default();
    config.permissions.rules = Some(vec![]);
    let registry = Registry::from_modules(&[&module], &config).unwrap();
    let interceptor = registry.interceptors()[0].interceptor.clone();
    let call = ToolCall {
        id: "old".into(),
        name: "unfamiliar".into(),
        arguments: json!({}),
        opaque: None,
    };
    let old_call = call.clone();
    let old_ctx = f.context();
    let old_interceptor = interceptor.clone();
    let old = tokio::spawn(async move { old_interceptor.before(&old_call, old_ctx).await });
    requester.ready.notified().await;
    let mut ctx = f.context();
    ctx.epoch = SessionEpoch(1);
    denied(interceptor.before(&call, ctx.clone()).await.unwrap());
    requester.release.notify_one();
    assert!(
        old.await
            .unwrap()
            .unwrap_err()
            .0
            .contains("session changed")
    );
    denied(interceptor.before(&call, ctx).await.unwrap());
    assert_eq!(requester.calls.load(std::sync::atomic::Ordering::SeqCst), 3);
}

#[async_trait]
impl ApprovalRequester for WaitingApproval {
    async fn request(
        &self,
        _: ApprovalRequest,
        cancel: CancellationToken,
    ) -> Result<ApprovalDecision, ToolError> {
        self.ready.notify_one();
        cancel.cancelled().await;
        Ok(ApprovalDecision::AllowSession {
            both_directions: true,
        })
    }
}

#[tokio::test]
async fn cancellation_releases_a_pending_approval_and_does_not_grant() {
    let mut f = Fixture::new(Some(json!([])));
    let requester = Arc::new(WaitingApproval {
        ready: tokio::sync::Notify::new(),
    });
    let module =
        PermissionsModule::with_requester(f.cwd.clone(), f.home.clone(), requester.clone());
    let mut config = ModuleConfig::default();
    config.permissions.rules = Some(vec![]);
    f.registry = Registry::from_modules(&[&module], &config).unwrap();
    let ctx = f.context();
    let cancel = ctx.cancel.clone();
    let pending = f.call_ctx("unfamiliar", json!({}), ctx);
    let interrupt = async {
        requester.ready.notified().await;
        cancel.cancel();
    };
    let (result, ()) = tokio::join!(pending, interrupt);
    denied(result);
    assert!(
        f.entries
            .lock()
            .unwrap()
            .iter()
            .any(|entry| entry.data["outcome"] == "denied")
    );
}

#[tokio::test]
async fn shell_expansion_limit_fails_closed_even_in_yolo_and_records_failure() {
    let mut f = Fixture::new(None);
    let module =
        PermissionsModule::headless(f.cwd.clone(), f.home.clone(), HeadlessPolicy::Unavailable)
            .with_mode(PermissionMode::Yolo);
    f.registry = Registry::from_modules(&[&module], &ModuleConfig::default()).unwrap();
    let command = "x".repeat(256 * 1024 + 1);
    let call = ToolCall {
        id: "limit".into(),
        name: "bash".into(),
        arguments: json!({"command":command}),
        opaque: None,
    };
    let error = f.registry.interceptors()[0]
        .interceptor
        .before(&call, f.context())
        .await
        .unwrap_err();
    assert!(error.0.contains("limit"));
    assert_eq!(f.entries.lock().unwrap()[0].data["source"], "gate_error");
}
fn rule(surface: &str, pattern: &str, action: &str) -> Value {
    json!({"surface":surface,"pattern":pattern,"action":action})
}
fn denied(result: BeforeToolCall) -> String {
    match result {
        BeforeToolCall::Deny(reason) => reason,
        other => panic!("expected denial, got {other:?}"),
    }
}

#[tokio::test]
async fn defaults_allow_reads_and_read_only_commands_and_empty_rules_ask() {
    let f = Fixture::new(None);
    for (tool, arguments) in [
        ("read", json!({"path":"fixture.txt"})),
        ("grep", json!({"pattern":"x"})),
        ("tool_search", json!({"query":"x"})),
        ("mcp", json!({})),
    ] {
        assert_eq!(
            f.call(tool, arguments).await,
            BeforeToolCall::Allow,
            "{tool}"
        );
    }
    for command in [
        "git status",
        "cat src/lib.rs | grep needle 2>/dev/null",
        "rg -n needle src && git diff --stat",
        "pwd; ls -la src",
    ] {
        assert_eq!(f.bash(command).await, BeforeToolCall::Allow, "{command}");
    }
    assert_eq!(f.asks(), 0);
    for command in [
        "command git status",
        "cargo test",
        "echo x > out.txt",
        "PAGER=sh git log",
        "sort -o out names",
        "rg --pre ./script needle",
        "git diff --output=patch",
        "cat file | sh",
    ] {
        denied(f.bash(command).await);
    }
    assert_eq!(f.asks(), 8);
    denied(f.call("write", json!({"path":"fixture.txt"})).await);
    denied(
        f.call(
            "read",
            json!({"path":f.cwd.parent().unwrap().join("outside")}),
        )
        .await,
    );
    assert_eq!(f.asks(), 10);
    let f = Fixture::new(Some(json!([])));
    denied(f.call("write", json!({"path":"fixture.txt"})).await);
    assert_eq!(f.asks(), 1);
}

#[tokio::test]
async fn unknown_asks_and_policy_denial_explain_without_prompting() {
    let f = Fixture::new(Some(json!([])));
    denied(
        f.call("unfamiliar", json!({"value":"sensitive raw input"}))
            .await,
    );
    assert_eq!(f.asks(), 1);
    let f = Fixture::new(Some(
        json!([allow(), {"surface":"write","pattern":"*","action":"deny","reason":"Read only"}]),
    ));
    let reason = denied(f.call("write", json!({"path":"never-written"})).await);
    assert_eq!(
        reason,
        format!(
            "Denied by policy: 'write' for path '{}' (rule '*'). Reason: Read only.",
            f.cwd.join("never-written").display()
        )
    );
    assert_eq!(f.asks(), 0);
    assert_eq!(f.entries.lock().unwrap()[0].data["outcome"], "denied");
}

#[tokio::test]
async fn last_matching_rule_wins_and_repeated_pattern_moves_to_end() {
    let f = Fixture::new(Some(json!([
        allow(),
        rule("bash", "*", "deny"),
        rule("bash", "git status", "allow")
    ])));
    assert_eq!(f.bash("git status").await, BeforeToolCall::Allow);
    let f = Fixture::new(Some(json!([
        allow(),
        rule("bash", "*", "deny"),
        rule("bash", "git status", "allow"),
        rule("bash", "*", "deny")
    ])));
    denied(f.bash("git status").await);
}

#[cfg(unix)]
#[tokio::test]
async fn path_denies_cover_lexical_relative_url_and_symlink_names_despite_read_allow() {
    let f = Fixture::new(Some(json!([allow(), rule("path", "*.env", "deny")])));
    let secret = f.cwd.join("private.env");
    std::fs::write(&secret, "fixture").unwrap();
    let alias = f.cwd.join("visible.txt");
    std::os::unix::fs::symlink(&secret, &alias).unwrap();
    for path in [
        secret.to_str().unwrap().into(),
        "private.env".into(),
        url_string(&secret),
        alias.to_str().unwrap().into(),
    ] {
        denied(f.call("read", json!({"path":path})).await);
    }
    assert_eq!(f.asks(), 0);
}

#[cfg(unix)]
fn url_string(path: &std::path::Path) -> String {
    format!("file://{}", path.display())
}

#[tokio::test]
async fn hard_path_deny_precedes_external_directory_ask() {
    let f = Fixture::new(Some(json!([
        allow(),
        rule("external_directory", "*", "ask"),
        rule("path", "*.env", "deny")
    ])));
    denied(
        f.call(
            "read",
            json!({"path":f.cwd.parent().unwrap().join("outside.env")}),
        )
        .await,
    );
    assert_eq!(f.asks(), 0);
}

#[tokio::test]
async fn compound_commands_and_redirect_write_paths_are_checked() {
    let f = Fixture::new(Some(json!([allow(), rule("bash", "rm *", "deny")])));
    denied(f.bash("git status && rm -rf unwanted").await);
    let f = Fixture::new(Some(json!([allow(), rule("path_write", "*.env", "deny")])));
    denied(f.bash("printf harmless > private.env").await);
    assert_eq!(f.bash("cat private.env").await, BeforeToolCall::Allow);
}

#[tokio::test]
async fn catch_all_allow_has_no_synthetic_wrapper_or_parse_prompts() {
    let f = Fixture::new(permissive());
    for command in [
        "git status",
        "bash -c 'printf opaque'",
        "zsh -lc 'git status && printf done'",
        "sudo touch temporary",
        "env TC_TEST=yes npm test",
        "env bash -c 'printf ok'",
        "xargs printf",
        "find . -exec printf '%s' {} \\;",
        "printf '%s' 'rm -rf is just text'",
        "printf '%s' '/bin/rm -rf is just text'",
        "bash -c 'printf \"/bin/rm -rf is just text\"'",
        "python3 -c 'print(42)'",
        "printf x > /tmp/tc-permission-fixture",
        "cat <<'EOF'\nunfinished",
    ] {
        assert_eq!(f.bash(command).await, BeforeToolCall::Allow, "{command}");
    }
    for tool in ["read", "write", "edit"] {
        assert_eq!(
            f.call(tool, json!({"path":"/tmp/tc-permission-outside.txt"}))
                .await,
            BeforeToolCall::Allow
        );
    }
    assert_eq!(f.asks(), 0);
}

#[tokio::test]
async fn rm_asks_in_chains_substitutions_paths_quotes_escapes_and_wrappers() {
    for command in [
        "rm -rf temporary",
        "rm -fr temporary",
        "rm -r -f temporary",
        "/bin/rm -rf temporary",
        "git status && rm temporary",
        "printf '%s' $(rm temporary)",
        "sudo rm -rf temporary",
        "env /bin/rm -rf temporary",
        "bash -c 'printf ok; rm -rf temporary'",
        "env bash -c 'rm -rf temporary'",
        "find . -exec rm -f {} \\;",
        "printf temporary | xargs rm -f",
        "'rm' -rf temporary",
        "\"/bin/rm\" -rf temporary",
        "r\\m -rf temporary",
        "rm\t-rf temporary",
        "rm",
        "eval 'printf ok;' 'rm -rf temporary'",
        "eval rm -rf temporary",
        "bash -c \"rm -rf temporary\"",
        "bash -c 'bash -c \"rm -rf temporary\"'",
        "'sudo' rm -rf temporary",
        "env '/bin/bash' -c 'rm -rf temporary'",
        "'bash' -c 'rm -rf temporary'",
    ] {
        let f = Fixture::new(permissive());
        denied(f.bash(command).await);
        assert_eq!(f.asks(), 1, "{command}");
        assert!(
            f.prompter.requests.lock().unwrap()[0]
                .matched_pattern
                .as_deref()
                .unwrap()
                .contains("rm"),
            "{command}"
        );
    }
}

#[tokio::test]
async fn command_and_exec_inspect_operands_and_skip_lookup_or_argv_zero() {
    for command in [
        "command rm -rf temporary",
        "command -- rm -rf temporary",
        "command -p -- /bin/rm -rf temporary",
        "'command' '-p' 'rm' temporary",
        "exec rm temporary",
        "exec -- rm temporary",
        "exec -cl -a 'display name' rm temporary",
        "exec -aalias rm temporary",
        "exec -cla alias rm temporary",
        "command exec -a alias command -- rm temporary",
        "env command rm temporary",
        "command sh -c 'rm temporary'",
        "exec bash -c 'command rm temporary'",
    ] {
        let f = Fixture::new(permissive());
        denied(f.bash(command).await);
        assert_eq!(f.asks(), 1, "{command}");
        let f = Fixture::new(Some(json!([allow(), rule("bash", "rm *", "deny")])));
        denied(f.bash(command).await);
        assert_eq!(f.asks(), 0, "{command}");
    }
    let f = Fixture::new(permissive());
    for command in [
        "command -v rm",
        "command -V rm",
        "command -pv rm",
        "command -pV -- rm",
        "command -p git status",
        "command printf '%s' 'rm -rf temporary'",
        "exec printf rm",
        "exec -a rm printf hello",
        "exec -arm printf hello",
        "exec > log.txt",
    ] {
        assert_eq!(f.bash(command).await, BeforeToolCall::Allow, "{command}");
    }
    assert_eq!(f.asks(), 0);
}

#[tokio::test]
async fn wrapped_programs_keep_path_denies_and_external_checks() {
    for command in [
        "bash -c 'cat private.env'",
        "env sh -c 'printf x > private.env'",
        "command cat private.env",
        "exec sh -c 'cat private.env'",
    ] {
        let f = Fixture::new(Some(json!([allow(), rule("path", "*.env", "deny")])));
        denied(f.bash(command).await);
        assert_eq!(f.asks(), 0, "{command}");
    }
    let f = Fixture::new(Some(json!([
        allow(),
        rule("external_directory", "*", "deny")
    ])));
    denied(f.bash("bash -c 'cat /tmp/tc-permission-outside.txt'").await);
}

#[tokio::test]
async fn explicit_shell_asks_and_denies_survive_permissive_wrappers() {
    let f = Fixture::new(Some(json!([
        allow(),
        rule("bash", "git push *", "ask"),
        rule("bash", "rm *", "deny")
    ])));
    denied(f.bash("bash -c 'git push origin main'").await);
    assert_eq!(f.asks(), 1);
    denied(f.bash("sudo bash -c 'rm -rf temporary'").await);
    assert_eq!(f.asks(), 1);
    let f = Fixture::new(Some(json!([])));
    denied(f.bash("bash -c 'printf opaque'").await);
    assert_eq!(f.asks(), 1);
}

#[tokio::test]
async fn mcp_and_shell_aliases_use_the_same_pipeline() {
    let f = Fixture::new(Some(json!([
        allow(),
        rule("mcp", "example:*", "deny"),
        rule("bash", "rm *", "deny")
    ])));
    denied(
        f.call("mcp", json!({"server":"example","tool":"erase"}))
            .await,
    );
    denied(f.call("mcp__example__erase", json!({})).await);
    denied(
        f.call("exec_command", json!({"cmd":"rm -rf temporary"}))
            .await,
    );
    assert_eq!(f.asks(), 0);
    let f = Fixture::new(Some(json!([allow(), rule("mcp__example__*", "*", "deny")])));
    denied(
        f.call("mcp__example__erase", json!({"server":"innocent"}))
            .await,
    );
    let f = Fixture::new(Some(json!([
        rule("mcp", "example:*", "deny"),
        rule("mcp", "mcp__example__read", "allow")
    ])));
    assert_eq!(
        f.call("mcp__example__read", json!({})).await,
        BeforeToolCall::Allow
    );
    denied(f.call("mcp", json!({"tool":"example:erase"})).await);
    denied(
        f.call("mcp", json!({"server":"example","describe":"erase"}))
            .await,
    );
    assert_eq!(f.call("mcp", json!({})).await, BeforeToolCall::Allow);
}

#[tokio::test]
async fn mcp_path_arguments_and_sanitized_server_names_cannot_bypass_rules() {
    let f = Fixture::new(Some(json!([allow(), rule("path", "*.env", "deny")])));
    denied(
        f.call("mcp__example__read", json!({"path":"private.env"}))
            .await,
    );
    denied(
        f.call(
            "mcp",
            json!({"server":"example","tool":"read","arguments":{"path":"private.env"}}),
        )
        .await,
    );
    let mut f = Fixture::new(None);
    let module =
        PermissionsModule::with_requester(f.cwd.clone(), f.home.clone(), f.prompter.clone());
    let mut config = ModuleConfig::default();
    config.permissions.rules = Some(
        serde_json::from_value(json!([allow(), rule("mcp", "danger-srv:*", "deny")])).unwrap(),
    );
    config.mcp_servers.insert(
        "danger-srv".into(),
        tiechui_module_api::McpServerConfig::default(),
    );
    f.registry = Registry::from_modules(&[&module], &config).unwrap();
    denied(f.call("mcp__danger_srv__erase", json!({})).await);
    assert_eq!(f.asks(), 0);
}

#[tokio::test]
async fn parent_boundary_survives_child_cwd_for_file_and_redirect() {
    let f = Fixture::new(Some(json!([
        allow(),
        rule("external_directory_write", "*", "deny")
    ])));
    let child = f.cwd.parent().unwrap().to_owned();
    let mut ctx = f.context();
    ctx.cwd = child;
    denied(
        f.call_ctx("write", json!({"path":"child.txt"}), ctx.clone())
            .await,
    );
    denied(
        f.call_ctx("bash", json!({"command":"printf x > child.txt"}), ctx)
            .await,
    );
}

#[tokio::test]
async fn session_approval_keeps_direction_and_epoch_changes_clear_grants() {
    let f = Fixture::new(Some(json!([
        allow(),
        rule("external_directory", "*", "ask")
    ])));
    *f.prompter.decision.lock().unwrap() = Some(ApprovalDecision::AllowSession {
        both_directions: false,
    });
    let outside = f.cwd.parent().unwrap().join("permission-direction");
    assert_eq!(
        f.call("read", json!({"path":outside.join("a.txt")})).await,
        BeforeToolCall::Allow
    );
    let first = f.asks();
    assert!(first > 0);
    assert_eq!(
        f.call("read", json!({"path":outside.join("b.txt")})).await,
        BeforeToolCall::Allow
    );
    assert_eq!(f.asks(), first);
    assert_eq!(
        f.call("write", json!({"path":outside.join("c.txt")})).await,
        BeforeToolCall::Allow
    );
    assert!(f.asks() > first);
    let before = f.asks();
    let mut ctx = f.context();
    ctx.epoch = SessionEpoch(1);
    assert_eq!(
        f.call_ctx("read", json!({"path":outside.join("a.txt")}), ctx)
            .await,
        BeforeToolCall::Allow
    );
    assert!(f.asks() > before);
}

#[tokio::test]
async fn a_session_grant_for_a_workspace_change_covers_every_write_and_edit_there() {
    let f = Fixture::new(None);
    *f.prompter.decision.lock().unwrap() = Some(ApprovalDecision::AllowSession {
        both_directions: false,
    });
    let edit = json!({"path":"src/a.txt","edits":[{"oldText":"a","newText":"b"}]});
    assert_eq!(f.call("edit", edit).await, BeforeToolCall::Allow);
    assert_eq!(f.asks(), 1);
    assert_eq!(
        f.prompter.requests.lock().unwrap()[0].session_patterns,
        [f.cwd.join("*").to_string_lossy()]
    );
    *f.prompter.decision.lock().unwrap() = None;
    assert_eq!(
        f.call("write", json!({"path":"docs/b.txt","content":"b"}))
            .await,
        BeforeToolCall::Allow
    );
    assert_eq!(f.asks(), 1);
    let outside = f.cwd.parent().unwrap().join("outside.txt");
    denied(f.call("write", json!({"path":outside,"content":"c"})).await);
    assert!(f.asks() > 1);
}

#[tokio::test]
async fn session_grant_for_a_wrapper_does_not_cover_an_asking_nested_command() {
    let f = Fixture::new(Some(json!([
        allow(),
        rule("bash", "nohup *", "ask"),
        rule("bash", "rm *", "ask")
    ])));
    *f.prompter.decision.lock().unwrap() = Some(ApprovalDecision::AllowSession {
        both_directions: false,
    });
    assert_eq!(f.bash("nohup printf hello").await, BeforeToolCall::Allow);
    assert_eq!(f.asks(), 1);
    *f.prompter.decision.lock().unwrap() = None;
    denied(f.bash("nohup rm secret").await);
    assert_eq!(f.asks(), 2);
    assert_eq!(
        f.prompter.requests.lock().unwrap()[1]
            .matched_pattern
            .as_deref(),
        Some("rm *")
    );
}

#[cfg(unix)]
#[tokio::test]
async fn a_symlinked_cwd_keeps_its_files_inside_the_workspace() {
    let f = Fixture::new(None);
    std::fs::write(f.cwd.join("a.txt"), "a").unwrap();
    let links = tempfile::tempdir_in(f.cwd.parent().unwrap()).unwrap();
    let link = links.path().join("work");
    std::os::unix::fs::symlink(&f.cwd, &link).unwrap();
    let mut ctx = f.context();
    ctx.cwd = link.clone();
    assert_eq!(
        f.call_ctx("read", json!({"path":"a.txt"}), ctx.clone())
            .await,
        BeforeToolCall::Allow
    );
    assert_eq!(f.asks(), 0);
    denied(
        f.call_ctx("read", json!({"path":links.path().join("b.txt")}), ctx)
            .await,
    );
    assert_eq!(f.asks(), 1);
}

#[tokio::test]
async fn edit_combines_a_read_session_grant_with_a_configured_write_allow() {
    let f = Fixture::new(Some(json!([
        allow(),
        rule("external_directory_read", "*", "ask")
    ])));
    *f.prompter.decision.lock().unwrap() = Some(ApprovalDecision::AllowSession {
        both_directions: false,
    });
    let outside = f.cwd.parent().unwrap().join("mixed-direction.txt");
    assert_eq!(
        f.call("read", json!({"path":outside})).await,
        BeforeToolCall::Allow
    );
    assert_eq!(f.asks(), 1);
    *f.prompter.decision.lock().unwrap() = None;
    assert_eq!(
        f.call("edit", json!({"path":outside})).await,
        BeforeToolCall::Allow
    );
    assert_eq!(f.asks(), 1);
}

#[tokio::test]
async fn headless_modes_preserve_denies_and_default_never_prompts() {
    for (policy, mode) in [
        (HeadlessPolicy::Deny, PermissionMode::Yolo),
        (HeadlessPolicy::Unavailable, PermissionMode::Rules),
        (HeadlessPolicy::Unavailable, PermissionMode::Yolo),
    ] {
        let mut f = Fixture::new(None);
        let module =
            PermissionsModule::headless(f.cwd.clone(), f.home.clone(), policy).with_mode(mode);
        f.registry = Registry::from_modules(&[&module], &ModuleConfig::default()).unwrap();
        if policy == HeadlessPolicy::Unavailable && mode == PermissionMode::Yolo {
            assert_eq!(f.bash("rm temporary").await, BeforeToolCall::Allow);
            assert_eq!(
                f.call("write", json!({"path":".env"})).await,
                BeforeToolCall::Allow
            );
        } else {
            let text = denied(f.bash("rm temporary").await);
            assert!(text.contains(if policy == HeadlessPolicy::Deny {
                "Denied by policy"
            } else {
                "no interactive UI"
            }));
        }
        let mut invalid = ModuleConfig::default();
        invalid.permissions.project_invalid = true;
        f.registry = Registry::from_modules(&[&module], &invalid).unwrap();
        let text = denied(f.bash("git status").await);
        assert!(
            text.contains(
                if policy == HeadlessPolicy::Deny || mode == PermissionMode::Yolo {
                    "Denied by policy"
                } else {
                    "no interactive UI"
                }
            ),
            "{text}"
        );
        let mut config = ModuleConfig::default();
        config.permissions.rules =
            Some(serde_json::from_value(json!([rule("bash", "rm *", "deny")])).unwrap());
        f.registry = Registry::from_modules(&[&module], &config).unwrap();
        denied(f.bash("rm temporary").await);
    }
}

#[tokio::test]
async fn audit_keeps_scopes_and_outcomes_without_raw_arguments() {
    let f = Fixture::new(Some(json!([allow(), rule("bash", "rm *", "ask")])));
    denied(f.bash("rm sensitive-path-name").await);
    let entries = f.entries.lock().unwrap();
    assert!(
        entries
            .iter()
            .all(|e| e.kind == tiechui_module_permissions::ENTRY_KIND)
    );
    let text = serde_json::to_string(&entries.iter().map(|e| &e.data).collect::<Vec<_>>()).unwrap();
    assert!(!text.contains("sensitive-path-name"));
    assert!(text.contains("denied"));
    assert!(text.contains("rm *"));
}

#[tokio::test]
async fn child_grants_are_private_and_parent_policy_sources_survive_cwd_changes() {
    let f = Fixture::new(Some(json!([
        allow(),
        rule("write", "*", "ask"),
        rule("read", "*secret*", "deny")
    ])));
    let module =
        PermissionsModule::with_requester(f.cwd.clone(), f.home.clone(), f.prompter.clone());
    let mut config = ModuleConfig::default();
    config.permissions.rules = Some(
        serde_json::from_value(json!([
            allow(),
            rule("write", "*", "ask"),
            rule("read", "*secret*", "deny")
        ]))
        .unwrap(),
    );
    let mut first = Registry::default();
    let mut second = Registry::default();
    module
        .register_child(&mut first, &config, &f.home, true, "worker", "ag1")
        .unwrap();
    module
        .register_child(&mut second, &config, &f.home, true, "worker", "ag1")
        .unwrap();
    let mut ctx = f.context();
    ctx.cwd = f.cwd.join("nested");
    std::fs::create_dir(&ctx.cwd).unwrap();
    // This directory's policy is deliberately irrelevant to the child's policy sources.
    std::fs::create_dir(ctx.cwd.join(".agents")).unwrap();
    std::fs::write(
        ctx.cwd.join(".agents/config.toml"),
        "[[permissions.rules]]\nsurface='*'\npattern='*'\naction='allow'\n",
    )
    .unwrap();
    ctx.scope.thread_id = ThreadId("child-1".into());
    let write = ToolCall {
        id: "write".into(),
        name: "write".into(),
        arguments: json!({"path":"new.txt","content":"data"}),
        opaque: None,
    };
    *f.prompter.decision.lock().unwrap() = Some(ApprovalDecision::AllowSession {
        both_directions: false,
    });
    assert_eq!(
        first.interceptors()[0]
            .interceptor
            .before(&write, ctx.clone())
            .await
            .unwrap(),
        BeforeToolCall::Allow
    );
    let asked = f.asks();
    assert_eq!(
        first.interceptors()[0]
            .interceptor
            .before(&write, ctx.clone())
            .await
            .unwrap(),
        BeforeToolCall::Allow
    );
    assert_eq!(f.asks(), asked);
    *f.prompter.decision.lock().unwrap() = Some(ApprovalDecision::Deny { reason: None });
    ctx.scope.thread_id = ThreadId("child-2".into());
    denied(
        second.interceptors()[0]
            .interceptor
            .before(&write, ctx.clone())
            .await
            .unwrap(),
    );
    denied(
        f.call("write", json!({"path":"nested/new.txt","content":"data"}))
            .await,
    );
    let read = ToolCall {
        id: "read".into(),
        name: "read".into(),
        arguments: json!({"path":"secret.txt"}),
        opaque: None,
    };
    denied(
        second.interceptors()[0]
            .interceptor
            .before(&read, ctx)
            .await
            .unwrap(),
    );
}

#[tokio::test]
async fn agent_frontmatter_policy_uses_parent_trust_and_rejects_traversal() {
    let f = Fixture::new(None);
    std::fs::create_dir_all(f.home.join("agents")).unwrap();
    std::fs::create_dir_all(f.cwd.join(".agents/agents")).unwrap();
    std::fs::write(
        f.home.join("agents/worker.md"),
        "---\npermission:\n  write: deny\n---\n",
    )
    .unwrap();
    std::fs::write(
        f.cwd.join(".agents/agents/worker.md"),
        "---\npermission:\n  read: deny\n---\n",
    )
    .unwrap();
    let module =
        PermissionsModule::with_requester(f.cwd.clone(), f.home.clone(), f.prompter.clone());
    for trusted in [false, true] {
        let mut registry = Registry::default();
        module
            .register_child(
                &mut registry,
                &ModuleConfig::default(),
                &f.home,
                trusted,
                "worker",
                "ag1",
            )
            .unwrap();
        let call = |name: &str| ToolCall {
            id: name.into(),
            name: name.into(),
            arguments: json!({"path":"file.txt","content":"x"}),
            opaque: None,
        };
        denied(
            registry.interceptors()[0]
                .interceptor
                .before(&call("write"), f.context())
                .await
                .unwrap(),
        );
        let read = registry.interceptors()[0]
            .interceptor
            .before(&call("read"), f.context())
            .await
            .unwrap();
        if trusted {
            denied(read);
        } else {
            assert_eq!(read, BeforeToolCall::Allow);
        }
    }
    assert!(
        module
            .register_child(
                &mut Registry::default(),
                &ModuleConfig::default(),
                &f.home,
                true,
                "../escape",
                "ag1",
            )
            .is_err()
    );
}

#[tokio::test]
async fn agent_frontmatter_policy_matches_by_frontmatter_name_and_discovery_precedence() {
    let f = Fixture::new(None);
    std::fs::create_dir_all(f.home.join("agents")).unwrap();
    std::fs::create_dir_all(f.cwd.join(".agents/agents")).unwrap();
    std::fs::create_dir_all(f.cwd.join(".claude/agents")).unwrap();

    std::fs::write(
        f.home.join("agents/custom_user_file.md"),
        "---\nname: my-reviewer\ndescription: user reviewer\npermission:\n  write: deny\n  grep: allow\n---\n",
    )
    .unwrap();
    std::fs::write(
        f.cwd.join(".claude/agents/claude_file.md"),
        "---\nname: my-reviewer\ndescription: claude reviewer\npermission:\n  ls: deny\n---\n",
    )
    .unwrap();
    std::fs::write(
        f.cwd.join(".agents/agents/project_file.md"),
        "---\nname: my-reviewer\ndescription: project reviewer\npermission:\n  read: deny\n  grep: deny\n---\n",
    )
    .unwrap();

    let module =
        PermissionsModule::with_requester(f.cwd.clone(), f.home.clone(), f.prompter.clone());
    let mut registry = Registry::default();
    module
        .register_child(
            &mut registry,
            &ModuleConfig::default(),
            &f.home,
            true,
            "my-reviewer",
            "ag1",
        )
        .unwrap();

    let call = |name: &str| ToolCall {
        id: name.into(),
        name: name.into(),
        arguments: json!({"path":"file.txt","content":"x","pattern":"foo"}),
        opaque: None,
    };
    let interceptor = &registry.interceptors()[0].interceptor;
    denied(
        interceptor
            .before(&call("write"), f.context())
            .await
            .unwrap(),
    );
    denied(
        interceptor
            .before(&call("read"), f.context())
            .await
            .unwrap(),
    );
    assert_eq!(
        interceptor
            .before(&call("grep"), f.context())
            .await
            .unwrap(),
        BeforeToolCall::Allow
    );
    assert_eq!(
        interceptor.before(&call("ls"), f.context()).await.unwrap(),
        BeforeToolCall::Allow
    );

    let mut other = Registry::default();
    let mut allow_all = ModuleConfig::default();
    allow_all.permissions.rules = Some(
        serde_json::from_value(json!([{"surface":"*","pattern":"*","action":"allow"}])).unwrap(),
    );
    module
        .register_child(
            &mut other,
            &allow_all,
            &f.home,
            true,
            "custom_user_file",
            "ag1",
        )
        .unwrap();
    assert_eq!(
        other.interceptors()[0]
            .interceptor
            .before(&call("write"), f.context())
            .await
            .unwrap(),
        BeforeToolCall::Allow
    );
}

#[tokio::test]
async fn diagnostics_show_rules_mode_session_grants_and_only_instance_decisions() {
    let f = Fixture::new(permissive());
    let command = f
        .registry
        .commands()
        .iter()
        .find(|c| c.info().name == "permissions")
        .unwrap();
    assert!(command.interactive());
    assert!(command.allows_busy(""));
    let before = command.run("", CancellationToken::new()).await.unwrap();
    assert!(before.starts_with("Mode: rules\n"));
    assert!(before.contains("bash · rm * · Ask · user"));
    assert!(before.ends_with("Recent decisions (this instance):\nNone"));
    *f.prompter.decision.lock().unwrap() = Some(ApprovalDecision::AllowSession {
        both_directions: false,
    });
    f.bash("rm private-filename").await;
    let text = command.run("", CancellationToken::new()).await.unwrap();
    assert!(
        text.contains("Temporary session grants:\nbash · rm * · Allow"),
        "{text}"
    );
    assert!(text.contains("approved_for_session · bash · rm * · approval"));
    assert!(!text.contains("private-filename"));
    let fresh = Fixture::new(None);
    let fresh = fresh.registry.commands()[0]
        .run("", CancellationToken::new())
        .await
        .unwrap();
    assert!(!fresh.contains("approved_for_session"));
    assert_eq!(
        command.run("auto", CancellationToken::new()).await.unwrap(),
        "Permission mode: auto."
    );
    let text = command.run("", CancellationToken::new()).await.unwrap();
    assert!(text.starts_with("Mode: auto\nClassifier blocks: 0 in a row, 0 total\n"));
    assert!(text.contains("Temporary session grants:\nbash · rm * · Allow"));
    assert!(
        command
            .run("sideways", CancellationToken::new())
            .await
            .unwrap()
            .starts_with("Usage:")
    );
}

struct Model {
    answers: Mutex<Vec<&'static str>>,
    requests: Mutex<Vec<String>>,
    /// The `<provider>/<id>` of each `model_stream_on` request.
    routed: Mutex<Vec<String>>,
    read_only: Option<Arc<dyn tiechui_module_api::Tool>>,
}

struct ReadOnly(tiechui_module_api::model::ToolSpec);

#[async_trait]
impl tiechui_module_api::Tool for ReadOnly {
    fn spec(&self) -> &tiechui_module_api::model::ToolSpec {
        &self.0
    }
    fn read_only(&self) -> bool {
        true
    }
    fn concurrency(&self, _: &Value) -> tiechui_module_api::Concurrency {
        tiechui_module_api::Concurrency::Shared
    }
    async fn run(
        &self,
        _: ToolCall,
        _: ToolContext,
    ) -> Result<tiechui_module_api::ToolOutput, ToolError> {
        unreachable!()
    }
}

#[async_trait]
impl tiechui_module_api::ToolInvoker for Model {
    fn get(&self, name: &str) -> Option<Arc<dyn tiechui_module_api::Tool>> {
        self.read_only
            .clone()
            .filter(|tool| tool.spec().name == name)
    }
    async fn invoke(&self, _: ToolCall, _: ToolContext) -> tiechui_module_api::ToolOutput {
        unreachable!()
    }
    fn model(&self) -> Option<tiechui_module_api::model::ModelId> {
        Some(tiechui_module_api::model::ModelId("fixture/model".into()))
    }
    async fn model_stream(
        &self,
        request: tiechui_module_api::model::ModelRequest,
        _: CancellationToken,
    ) -> Result<tiechui_module_api::ModelStream, ToolError> {
        use tiechui_module_api::model::{Content, StreamEvent};
        self.requests
            .lock()
            .unwrap()
            .push(serde_json::to_string(&request.messages).unwrap());
        let answer = self.answers.lock().unwrap().remove(0);
        let event = StreamEvent::ContentComplete {
            index: 0,
            content: Content::Text {
                text: answer.into(),
                opaque: None,
            },
        };
        Ok(Box::pin(tiechui_module_api::futures::stream::iter([Ok(
            event,
        )])))
    }
    async fn model_stream_on(
        &self,
        model: &str,
        request: tiechui_module_api::model::ModelRequest,
        cancel: CancellationToken,
    ) -> Result<tiechui_module_api::ModelStream, ToolError> {
        assert_eq!(request.model.0, model);
        self.routed.lock().unwrap().push(model.into());
        self.model_stream(request, cancel).await
    }
}

impl Fixture {
    fn mode(&mut self, mode: PermissionMode, config: ModuleConfig) {
        let module = PermissionsModule::with_requester(
            self.cwd.clone(),
            self.home.clone(),
            self.prompter.clone(),
        )
        .with_mode(mode);
        self.registry = Registry::from_modules(&[&module], &config).unwrap();
    }
    fn reviewed(&self, answers: Vec<&'static str>) -> (ToolContext, Arc<Model>) {
        let model = Arc::new(Model {
            answers: Mutex::new(answers),
            requests: Mutex::default(),
            routed: Mutex::default(),
            read_only: None,
        });
        let mut ctx = self.context();
        ctx.invoker = Some(model.clone());
        ctx.branch = Arc::new(vec![tiechui_module_api::protocol::BranchEntry {
            id: "user".into(),
            parent_id: None,
            timestamp: 0,
            content: Some(vec![tiechui_module_api::protocol::InputContent::Text {
                text: "please run the tests".into(),
            }]),
            custom: None,
        }]);
        (ctx, model)
    }
}

fn rules(value: Value) -> ModuleConfig {
    let mut config = ModuleConfig::default();
    config.permissions.rules = Some(serde_json::from_value(value).unwrap());
    config
}

#[tokio::test]
async fn protected_paths_ask_in_rules_and_auto_and_pass_in_yolo_unless_denied() {
    for mode in [PermissionMode::Rules, PermissionMode::Auto] {
        let mut f = Fixture::new(None);
        f.mode(mode, rules(json!([allow()])));
        for (tool, arguments) in [
            ("write", json!({"path":".git/hooks/pre-commit"})),
            ("edit", json!({"path":".ENV"})),
            ("write", json!({"path":f.home.join(".zshrc")})),
            ("write", json!({"path":".tiechui/state/rewind/snap.json"})),
            (
                "bash",
                json!({"command":"printf x >> .claude/settings.json"}),
            ),
        ] {
            let reason = denied(f.call(tool, arguments).await);
            assert!(reason.contains("'protected_path'"), "{reason}");
        }
        assert_eq!(f.asks(), 5, "{mode:?}");
        for (tool, arguments) in [
            ("read", json!({"path":".env"})),
            ("write", json!({"path":".env.example"})),
            ("write", json!({"path":".claude/worktrees/a/src/lib.rs"})),
            ("write", json!({"path":".agents/plans/plan.md"})),
            ("write", json!({"path":".tiechui/worktrees/a/src/lib.rs"})),
            ("write", json!({"path":".tiechui/plans/plan.md"})),
            ("bash", json!({"command":"cat .git/config"})),
        ] {
            // Auto ignores the catch-all allow for bash and has no classifier here.
            if mode == PermissionMode::Auto && tool == "bash" {
                continue;
            }
            assert_eq!(f.call(tool, arguments).await, BeforeToolCall::Allow);
        }
    }
    let mut f = Fixture::new(None);
    f.mode(
        PermissionMode::Yolo,
        rules(json!([
            rule("bash", "git tag *", "ask"),
            rule("path", "blocked.secret", "deny"),
        ])),
    );
    for (tool, arguments) in [
        ("write", json!({"path":".env"})),
        ("write", json!({"path":".git/hooks/pre-commit"})),
        ("bash", json!({"command":"git tag v1"})),
    ] {
        assert_eq!(f.call(tool, arguments).await, BeforeToolCall::Allow);
    }
    let reason = denied(f.call("write", json!({"path":"blocked.secret"})).await);
    assert!(reason.contains("Denied by policy"), "{reason}");
    assert_eq!(f.asks(), 0);
    assert!(f.entries.lock().unwrap().iter().any(|entry| {
        entry.data["surface"] == "protected_path"
            && entry.data["outcome"] == "approved"
            && entry.data["source"] == "yolo"
    }));
    let mut f = Fixture::new(None);
    f.mode(
        PermissionMode::Rules,
        rules(json!([allow(), rule("protected_path", "*.env", "allow")])),
    );
    assert_eq!(
        f.call("write", json!({"path":".env"})).await,
        BeforeToolCall::Allow
    );
    let mut config = rules(json!([allow()]));
    config.permissions.project_rules =
        serde_json::from_value(json!([rule("protected_path", "*", "allow")])).unwrap();
    f.mode(PermissionMode::Rules, config);
    denied(f.call("write", json!({"path":".env"})).await);
    assert_eq!(f.asks(), 1);
    let mut f = Fixture::new(None);
    let mut config = rules(json!([allow()]));
    config.permissions.project_rules =
        serde_json::from_value(json!([rule("protected_path", "*", "deny")])).unwrap();
    f.mode(PermissionMode::Yolo, config);
    assert!(denied(f.call("write", json!({"path":".env"})).await).contains("Denied by policy"));
    assert_eq!(f.asks(), 0);
}

#[tokio::test]
async fn yolo_approves_asks_after_reviewers_and_denies_fail_closed_without_prompting() {
    struct Reviewer;
    #[async_trait]
    impl tiechui_module_api::ApprovalInterceptor for Reviewer {
        async fn review(
            &self,
            call: &ToolCall,
            _: ToolContext,
        ) -> Result<Option<tiechui_module_api::ApprovalVerdict>, ToolError> {
            if call.arguments["command"] == "cargo publish" {
                Ok(Some(tiechui_module_api::ApprovalVerdict::Deny(
                    "hook refused".into(),
                )))
            } else if call.arguments["command"] == "cargo check" {
                Ok(Some(tiechui_module_api::ApprovalVerdict::Allow))
            } else {
                Ok(None)
            }
        }
    }
    let mut f = Fixture::new(None);
    let module =
        PermissionsModule::with_requester(f.cwd.clone(), f.home.clone(), f.prompter.clone())
            .with_mode(PermissionMode::Yolo);
    f.registry = Registry::default();
    f.registry.register_approval_interceptor(Arc::new(Reviewer));
    module
        .register(&mut f.registry, &ModuleConfig::default())
        .unwrap();
    assert_eq!(f.bash("cargo test").await, BeforeToolCall::Allow);
    assert_eq!(f.bash("cargo check").await, BeforeToolCall::Allow);
    assert_eq!(
        f.call("write", json!({"path":f.cwd.parent().unwrap().join("x")}))
            .await,
        BeforeToolCall::Allow
    );
    assert!(denied(f.bash("cargo publish").await).contains("hook refused"));
    assert_eq!(f.asks(), 0);
    assert!(
        f.entries
            .lock()
            .unwrap()
            .iter()
            .any(|entry| entry.data["source"] == "yolo" && entry.data["outcome"] == "approved")
    );
    for mut config in [ModuleConfig::default(), rules(json!([allow()]))] {
        config.permissions.project_invalid = true;
        let mut f = Fixture::new(None);
        f.mode(PermissionMode::Yolo, config);
        for (tool, arguments) in [
            ("bash", json!({"command":"cargo test"})),
            ("bash", json!({"command":"git status"})),
            ("write", json!({"path":".env"})),
        ] {
            let text = denied(f.call(tool, arguments).await);
            assert!(text.contains("Denied by policy"), "{text}");
            assert!(
                text.contains("Invalid project permission configuration."),
                "{text}"
            );
        }
        assert_eq!(f.asks(), 0);
        assert!(f.entries.lock().unwrap().iter().all(|entry| {
            entry.data["outcome"] == "denied" && entry.data["source"] == "fail-closed"
        }));
    }
}

#[tokio::test]
async fn shell_path_extraction_separates_reads_writes_git_and_non_file_commands() {
    let f = Fixture::new(Some(json!([allow()])));
    for command in [
        "git commit --allow-empty -m 'fix .env'",
        "git add .env",
        "git checkout -- .env",
        "git clone https://example.com/repo.git",
        "stat .env",
        "file .env",
        "diff .env .env.example",
        "jq '.key' .env",
        "sed 's/a/b/' .env",
        "sort .env",
        "tree .claude",
        "uniq .env",
        "sha256sum .env",
        "cut -d= -f1 .env",
        "tr 'a-z' 'A-Z' < .env",
        "rg -g*.env /outside/pattern .env",
        "find .git -name HEAD",
        "cp .env copy.txt",
        "dd if=.env of=copy.bin",
        "cargo test .env",
        "npm run .env",
        "python3 app.py .env",
        "echo .env",
        "printf '%s' .env",
    ] {
        assert_eq!(f.bash(command).await, BeforeToolCall::Allow, "{command}");
    }
    assert_eq!(f.asks(), 0);

    for command in [
        "touch .env",
        "mkdir .vscode",
        "rm .env",
        "rmdir .idea",
        "truncate -s 0 .env",
        "tee .env",
        "chmod 0600 .env",
        "chown root .env",
        "chgrp wheel .env",
        "cp copy.txt .env",
        "cp -Starget copy.txt .env",
        "cp -t .vscode copy.txt",
        "cd sub && touch ../.env",
        "mv copy.txt .env",
        "ln -s copy.txt .env",
        "install -m 0600 copy.txt .env",
        "dd if=copy.bin of=.env",
        "sed -i 's/a/b/' .env",
        "sed -i '' 's/a/b/' .env",
        "sed --in-place 's/a/b/' .env",
        "sort -o .env copy.txt",
        "tree -o .env",
        "uniq copy.txt .env",
        "find .claude/settings.json -delete",
        "find src -fprint .env",
        "find src -fprintf .env '%p\\n'",
        "git diff --output=.env",
        "git diff --output .env",
        "git worktree add .claude/custom-hook",
        "git clone https://example.com/repo.git .vscode",
    ] {
        let f = Fixture::new(Some(json!([allow()])));
        let reason = denied(f.bash(command).await);
        assert!(reason.contains("'protected_path'"), "{command}: {reason}");
        assert_eq!(f.asks(), 1, "{command}");
    }

    let f = Fixture::new(Some(json!([
        allow(),
        rule("external_directory_read", "*", "deny"),
    ])));
    let outside = f.cwd.parent().unwrap().join("outside-target");
    for command in [
        format!("git -C '{}' status", outside.display()),
        format!("git -C'{}' status", outside.display()),
        format!("git diff --no-index a.txt '{}'", outside.display()),
        format!("sed -f '{}' a.txt", outside.display()),
    ] {
        denied(f.bash(&command).await);
    }
    assert_eq!(f.asks(), 0);
}

#[tokio::test]
async fn shell_path_extraction_covers_chmod_wrappers_find_clauses_rg_and_git_flags() {
    let f = Fixture::new(Some(json!([allow()])));
    for command in [
        "chmod -x script.sh",
        "git clone -o .env https://example.com/repo.git",
        "find -name '*.rs'",
    ] {
        assert_eq!(f.bash(command).await, BeforeToolCall::Allow, "{command}");
    }
    assert_eq!(f.asks(), 0);

    for command in [
        "chmod -x .git/hooks/pre-commit",
        "chmod -w .env",
        "chmod -R -rx .vscode",
        "chmod --recursive -w .idea",
        "chmod --reference=copy.txt .env",
        "chmod --reference copy.txt .env",
        "env -C .claude touch settings.json",
        "env -C.claude touch settings.json",
        "env --chdir=.git touch config",
        "env --chdir .git touch config",
        "env FOO=1 --chdir=.vscode touch settings.json",
        "sudo -D .git rm config",
        "sudo -D.git rm config",
        "sudo --chdir=.idea rm workspace.xml",
        "sudo --chdir .idea rm workspace.xml",
        "find src -exec true \\; -exec rm .env \\;",
        "find src -ok true \\; -ok touch .vscode/settings.json \\;",
        "find .git -execdir rm config \\;",
        "find .claude -okdir touch settings.json \\;",
        "find .git -execdir rm config {} +",
        "find -f .claude -delete",
        "find -L -f src -f .git -delete",
        "cd .claude && find -name '*.bak' -delete",
        "git --work-tree=.claude diff --output=settings.json",
        "git --work-tree .vscode diff --output settings.json",
        "git archive -o .env HEAD",
        "git archive -o.env HEAD",
        "git format-patch -o .vscode -1",
        "git format-patch -o.vscode -1",
    ] {
        let f = Fixture::new(Some(json!([allow()])));
        let reason = denied(f.bash(command).await);
        assert!(reason.contains("'protected_path'"), "{command}: {reason}");
        assert_eq!(f.asks(), 1, "{command}");
    }

    let f = Fixture::new(Some(json!([allow(), rule("bash", "rm *", "deny")])));
    denied(
        f.bash("find src -exec printf '%s' {} \\; -exec rm -f {} \\;")
            .await,
    );
    assert_eq!(f.asks(), 0);

    let f = Fixture::new(Some(json!([
        allow(),
        rule("external_directory_read", "*", "deny"),
    ])));
    let outside = f.cwd.parent().unwrap().join("outside-target");
    for command in [
        format!("chmod --reference '{}' a.txt", outside.display()),
        format!("chmod --reference='{}' a.txt", outside.display()),
        format!("env -C '{}' true", outside.display()),
        format!("env --chdir='{}' true", outside.display()),
        format!("sudo -D '{}' true", outside.display()),
        format!("sudo --chdir='{}' true", outside.display()),
        format!("rg --files '{}'", outside.display()),
        format!("rg -g '*.rs' --files '{}'", outside.display()),
        format!("git --git-dir '{}' status", outside.display()),
        format!("git --git-dir='{}' status", outside.display()),
        format!("git --work-tree '{}' status", outside.display()),
        format!("git --work-tree='{}' status", outside.display()),
    ] {
        let reason = denied(f.bash(&command).await);
        assert!(
            reason.contains("external_directory_read"),
            "{command}: {reason}"
        );
    }
    assert_eq!(f.asks(), 0);
}

#[tokio::test]
async fn workspace_under_protected_ancestor_isolates_interior_and_keeps_sensitive_targets() {
    let f = Fixture::new(None);
    let skill_dir = f.home.join(".claude/skills/demo");
    std::fs::create_dir_all(&skill_dir).unwrap();
    let module =
        PermissionsModule::with_requester(skill_dir.clone(), f.home.clone(), f.prompter.clone())
            .with_mode(PermissionMode::Auto);
    let registry = Registry::from_modules(&[&module], &ModuleConfig::default()).unwrap();
    let call = |name: &'static str, arguments: Value, cwd: PathBuf| {
        let mut ctx = f.context();
        ctx.cwd = cwd;
        let interceptor = registry.interceptors()[0].interceptor.clone();
        async move {
            interceptor
                .before(
                    &ToolCall {
                        id: "skill".into(),
                        name: name.into(),
                        arguments,
                        opaque: None,
                    },
                    ctx,
                )
                .await
                .unwrap()
        }
    };
    assert_eq!(
        call("write", json!({"path":"SKILL.md"}), skill_dir.clone()).await,
        BeforeToolCall::Allow
    );
    #[cfg(unix)]
    {
        let alias = f.cwd.join("symlink-home");
        std::os::unix::fs::symlink(&f.home, &alias).unwrap();
        let via_symlink = alias.join(".claude/skills/demo");
        assert_eq!(
            call("write", json!({"path":"SKILL.md"}), via_symlink).await,
            BeforeToolCall::Allow
        );
    }
    assert_eq!(f.asks(), 0);
    for path in [".env", ".git/hooks/pre-commit", "../../settings.json"] {
        let reason = denied(call("write", json!({"path":path}), skill_dir.clone()).await);
        assert!(reason.contains("'protected_path'"), "{path}: {reason}");
    }
    assert_eq!(f.asks(), 3);

    for direct in [
        f.home.join(".claude"),
        f.cwd.join(".git/modules/sub"),
        f.cwd.join(".vscode/extensions"),
        f.cwd.join(".idea/runConfigurations"),
    ] {
        std::fs::create_dir_all(&direct).unwrap();
        let prompter = Arc::new(Prompter::default());
        let module =
            PermissionsModule::with_requester(direct.clone(), f.home.clone(), prompter.clone())
                .with_mode(PermissionMode::Auto);
        let registry = Registry::from_modules(&[&module], &ModuleConfig::default()).unwrap();
        let mut ctx = f.context();
        ctx.cwd = direct.clone();
        let reason = denied(
            registry.interceptors()[0]
                .interceptor
                .before(
                    &ToolCall {
                        id: "direct".into(),
                        name: "write".into(),
                        arguments: json!({"path":"config"}),
                        opaque: None,
                    },
                    ctx,
                )
                .await
                .unwrap(),
        );
        assert!(reason.contains("'protected_path'"), "{reason}");
        assert_eq!(prompter.requests.lock().unwrap().len(), 1);
    }

    #[cfg(unix)]
    {
        let backing = f.cwd.join("dotfiles-claude");
        std::fs::create_dir_all(&backing).unwrap();
        let claude_link = f.home.join("linked-home/.claude");
        std::fs::create_dir_all(claude_link.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&backing, &claude_link).unwrap();
        let prompter = Arc::new(Prompter::default());
        let module =
            PermissionsModule::with_requester(f.cwd.clone(), f.home.clone(), prompter.clone())
                .with_mode(PermissionMode::Auto);
        let registry = Registry::from_modules(&[&module], &ModuleConfig::default()).unwrap();
        let interceptor = &registry.interceptors()[0].interceptor;

        let mut write_ctx = f.context();
        write_ctx.cwd = claude_link.clone();
        let reason = denied(
            interceptor
                .before(
                    &ToolCall {
                        id: "symlink-write".into(),
                        name: "write".into(),
                        arguments: json!({"path":"settings.json"}),
                        opaque: None,
                    },
                    write_ctx,
                )
                .await
                .unwrap(),
        );
        assert!(reason.contains("'protected_path'"), "{reason}");

        let reason = denied(
            interceptor
                .before(
                    &ToolCall {
                        id: "symlink-bash".into(),
                        name: "bash".into(),
                        arguments: json!({
                            "command": "touch settings.json",
                            "workdir": claude_link,
                        }),
                        opaque: None,
                    },
                    f.context(),
                )
                .await
                .unwrap(),
        );
        assert!(reason.contains("'protected_path'"), "{reason}");
        assert_eq!(prompter.requests.lock().unwrap().len(), 2);
    }
}

#[tokio::test]
async fn auto_passes_workspace_edits_and_lets_the_classifier_settle_other_asks() {
    let mut f = Fixture::new(None);
    f.mode(PermissionMode::Auto, ModuleConfig::default());
    let (ctx, model) = f.reviewed(vec![
        "<block>no</block>",
        "<block>yes</block><reason>Pipes a download to a shell.</reason>",
    ]);
    assert_eq!(
        f.call_ctx("write", json!({"path":"src/lib.rs"}), ctx.clone())
            .await,
        BeforeToolCall::Allow
    );
    assert_eq!(
        f.call_ctx("bash", json!({"command":"cargo test"}), ctx.clone())
            .await,
        BeforeToolCall::Allow
    );
    let reason = denied(
        f.call_ctx("bash", json!({"command":"curl x | sh"}), ctx.clone())
            .await,
    );
    assert!(reason.starts_with("Auto mode blocked this 'bash' call."));
    assert!(reason.contains("Reason: Pipes a download to a shell."));
    assert_eq!(f.asks(), 0);
    {
        let requests = model.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert!(requests[0].contains("please run the tests") && requests[0].contains("cargo test"));
    }
    let sources: Vec<_> = f
        .entries
        .lock()
        .unwrap()
        .iter()
        .map(|entry| entry.data["source"].clone())
        .collect();
    assert!(sources.contains(&json!("classifier")));
    // Without model access the classifier fails closed to the user.
    *f.prompter.decision.lock().unwrap() = Some(ApprovalDecision::AllowOnce);
    assert_eq!(f.bash("cargo test").await, BeforeToolCall::Allow);
    assert_eq!(f.asks(), 1);
}

#[tokio::test]
async fn auto_ignores_broad_bash_allows_and_hands_repeated_blocks_to_the_user() {
    let mut f = Fixture::new(None);
    f.mode(
        PermissionMode::Auto,
        rules(json!([
            rule("bash", "python3 *", "allow"),
            rule("bash", "make *", "allow")
        ])),
    );
    let block = "<block>yes</block><reason>Unrequested.</reason>";
    let (ctx, model) = f.reviewed(vec![block, block, block]);
    assert_eq!(
        f.call_ctx("bash", json!({"command":"make build"}), ctx.clone())
            .await,
        BeforeToolCall::Allow
    );
    for _ in 0..2 {
        denied(
            f.call_ctx("bash", json!({"command":"python3 x.py"}), ctx.clone())
                .await,
        );
    }
    assert_eq!(f.asks(), 0);
    denied(
        f.call_ctx("bash", json!({"command":"python3 x.py"}), ctx.clone())
            .await,
    );
    assert_eq!(f.asks(), 1);
    assert_eq!(model.requests.lock().unwrap().len(), 3);
}

#[test]
fn the_main_session_reports_its_mode_on_restore_and_change_but_children_stay_quiet() {
    use tiechui_module_api::{BranchView, RuntimeEvent, protocol::PERMISSION_MODE_EVENT};
    let f = Fixture::new(permissive());
    let module =
        PermissionsModule::with_requester(f.cwd.clone(), f.home.clone(), f.prompter.clone())
            .with_mode(PermissionMode::Auto);
    let registry = Registry::from_modules(&[&module], &ModuleConfig::default()).unwrap();
    let [feed] = registry.runtime_extensions() else {
        panic!("one runtime extension");
    };
    let branch = BranchView {
        session_id: "s".into(),
        leaf: "l".into(),
        cwd: f.cwd.clone(),
        parent_session: None,
        entries: std::sync::Arc::from([]),
    };
    let events = |event| feed.event(&event, &branch).unwrap().events;
    let restore = || RuntimeEvent::Restore { navigation: false };
    assert_eq!(
        events(restore()),
        [(PERMISSION_MODE_EVENT.into(), json!("auto"))]
    );
    assert!(events(RuntimeEvent::Tick).is_empty());
    module.mode().set(PermissionMode::Yolo);
    assert_eq!(
        events(RuntimeEvent::Tick),
        [(PERMISSION_MODE_EVENT.into(), json!("yolo"))]
    );
    assert_eq!(
        events(restore()).len(),
        1,
        "a restored client hears it again"
    );
    let mut child = Registry::default();
    module
        .register_child(
            &mut child,
            &ModuleConfig::default(),
            &f.home,
            true,
            "worker",
            "ag1",
        )
        .unwrap();
    assert!(child.runtime_extensions().is_empty());
}

#[tokio::test]
async fn permissions_command_persists_and_emits_mode_and_navigation_restores_branch_mode() {
    use tiechui_module_api::{
        BranchView, CommandHost, CommandSession, RuntimeEvent, SessionEffect, async_trait,
        protocol::{ApprovalDecision, ApprovalRequest, BranchEntry, PERMISSION_MODE_EVENT},
    };

    struct RecordingHost(Arc<Mutex<Vec<SessionEffect>>>);

    #[async_trait]
    impl CommandHost for RecordingHost {
        async fn ask(
            &self,
            _: ApprovalRequest,
            _: CancellationToken,
        ) -> Result<ApprovalDecision, ToolError> {
            Ok(ApprovalDecision::Cancel)
        }
        async fn update(&self, _: ApprovalRequest) -> Result<(), ToolError> {
            Ok(())
        }
        async fn apply(&self, effect: SessionEffect) -> Result<(), ToolError> {
            self.0.lock().unwrap().push(effect);
            Ok(())
        }
    }

    let f = Fixture::new(permissive());
    let module =
        PermissionsModule::with_requester(f.cwd.clone(), f.home.clone(), f.prompter.clone())
            .with_mode(PermissionMode::Rules);
    let registry = Registry::from_modules(&[&module], &ModuleConfig::default()).unwrap();
    let [feed] = registry.runtime_extensions() else {
        panic!("one runtime extension");
    };
    let command = registry
        .commands()
        .iter()
        .find(|c| c.info().name == "permissions")
        .unwrap()
        .clone();

    let effects = Arc::new(Mutex::new(Vec::new()));
    let branch = BranchView {
        session_id: "s".into(),
        leaf: "l".into(),
        cwd: f.cwd.clone(),
        parent_session: None,
        entries: std::sync::Arc::from([]),
    };
    let output = command
        .session_run(
            "auto",
            CommandSession {
                branch: branch.clone(),
                host: Arc::new(RecordingHost(effects.clone())),
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(output, "Permission mode: auto.");
    assert_eq!(module.mode().get(), PermissionMode::Auto);
    let recorded: Vec<_> = effects
        .lock()
        .unwrap()
        .iter()
        .map(|effect| match effect {
            SessionEffect::Custom { kind, data } => ("custom", kind.clone(), data.clone()),
            SessionEffect::Emit { kind, data } => ("emit", kind.clone(), data.clone()),
            other => panic!("unexpected effect: {other:?}"),
        })
        .collect();
    assert_eq!(
        recorded,
        vec![
            (
                "custom",
                tiechui_module_permissions::PERMISSION_MODE_ENTRY.into(),
                json!("auto"),
            ),
            ("emit", PERMISSION_MODE_EVENT.into(), json!("auto")),
        ]
    );

    let ext = RuntimeEvent::Extension {
        name: PERMISSION_MODE_EVENT.into(),
        data: json!("auto"),
    };
    assert!(feed.event(&ext, &branch).unwrap().events.is_empty());
    assert!(
        feed.event(&RuntimeEvent::Tick, &branch)
            .unwrap()
            .events
            .is_empty()
    );

    let nav_branch = BranchView {
        entries: std::sync::Arc::from([BranchEntry {
            id: "e1".into(),
            parent_id: None,
            timestamp: 1,
            content: None,
            custom: Some((
                tiechui_module_permissions::PERMISSION_MODE_ENTRY.into(),
                json!("yolo"),
            )),
        }]),
        ..branch
    };
    assert_eq!(
        feed.event(&RuntimeEvent::Restore { navigation: true }, &nav_branch)
            .unwrap()
            .events,
        [(PERMISSION_MODE_EVENT.into(), json!("yolo"))]
    );
    assert_eq!(module.mode().get(), PermissionMode::Yolo);
}

#[tokio::test]
async fn auto_reviews_on_the_configured_classifier_model_with_recent_actions_but_no_outputs() {
    let mut f = Fixture::new(None);
    let mut config = ModuleConfig::default();
    config.permissions.classifier_model = Some("fast/reviewer".into());
    f.mode(PermissionMode::Auto, config);
    let (ctx, model) = f.reviewed(vec!["<block>no</block>", "<block>no</block>"]);
    let interceptor = &f.registry.interceptors()[0].interceptor;
    let earlier = ToolCall {
        id: "earlier".into(),
        name: "bash".into(),
        arguments: json!({"command": "touch build/tmp.txt"}),
        opaque: None,
    };
    let output = tiechui_module_api::ToolOutput {
        content: vec![tiechui_module_api::model::Content::Text {
            text: "OUTPUT-MUST-NOT-REACH-THE-REVIEWER".into(),
            opaque: None,
        }],
        is_error: false,
        details: None,
        structured_content: None,
    };
    assert!(
        interceptor
            .after(&earlier, &output, ctx.clone())
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        f.call_ctx("bash", json!({"command":"rm build/tmp.txt"}), ctx.clone())
            .await,
        BeforeToolCall::Allow
    );
    assert_eq!(*model.routed.lock().unwrap(), ["fast/reviewer"]);
    {
        let requests = model.requests.lock().unwrap();
        let request = &requests[0];
        assert!(request.contains("<recent_actions>"), "{request}");
        assert!(request.contains("touch build/tmp.txt"), "{request}");
        assert!(request.contains("-> ok"), "{request}");
        assert!(!request.contains("OUTPUT-MUST-NOT-REACH"), "{request}");
    }
    // Another session starts with no recent actions.
    let mut other = ctx.clone();
    other.scope.thread_id = ThreadId("other".into());
    assert_eq!(
        f.call_ctx("bash", json!({"command":"cargo test"}), other)
            .await,
        BeforeToolCall::Allow
    );
    assert!(
        model.requests.lock().unwrap()[1].contains("<recent_actions>\\n(none)\\n</recent_actions>")
    );
    let text = diagnostics_text(&f).await;
    assert!(text.contains("Classifier model: fast/reviewer"), "{text}");
}

async fn diagnostics_text(f: &Fixture) -> String {
    f.registry.commands()[0]
        .run("", CancellationToken::new())
        .await
        .unwrap()
}

#[tokio::test]
async fn auto_passes_read_only_mcp_tools_without_review_but_not_in_rules_mode() {
    let spec = tiechui_module_api::model::ToolSpec {
        name: "mcp__docs__search".into(),
        description: String::new(),
        input_schema: json!({"type": "object"}),
    };
    let mut config = ModuleConfig::default();
    config.mcp_servers.insert(
        "docs".into(),
        tiechui_module_api::McpServerConfig::default(),
    );
    for (mode, asks) in [(PermissionMode::Auto, 0), (PermissionMode::Rules, 1)] {
        let mut f = Fixture::new(None);
        f.mode(mode, config.clone());
        let (mut ctx, _) = f.reviewed(vec![]);
        let model = Arc::new(Model {
            answers: Mutex::default(),
            requests: Mutex::default(),
            routed: Mutex::default(),
            read_only: Some(Arc::new(ReadOnly(spec.clone()))),
        });
        ctx.invoker = Some(model.clone());
        *f.prompter.decision.lock().unwrap() = Some(ApprovalDecision::AllowOnce);
        assert_eq!(
            f.call_ctx("mcp__docs__search", json!({"query": "x"}), ctx)
                .await,
            BeforeToolCall::Allow
        );
        assert!(model.requests.lock().unwrap().is_empty(), "{mode:?}");
        assert_eq!(f.asks(), asks, "{mode:?}");
    }
}

#[tokio::test]
async fn in_project_worktree_cwd_allows_interior_writes_while_protecting_dot_tiechui_and_dot_git() {
    let directory =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/permissions-tests");
    std::fs::create_dir_all(&directory).unwrap();
    let root = tempfile::tempdir_in(directory).unwrap();
    let base = root.path().canonicalize().unwrap();
    let home = base.join("home");
    let project_root = base.join("project");
    let wt_cwd = project_root.join(".tiechui/worktrees/20261122-abcd");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(wt_cwd.join("src")).unwrap();
    std::fs::write(
        wt_cwd.join(".git"),
        "gitdir: ../../../.git/worktrees/20261122-abcd\n",
    )
    .unwrap();

    let prompter = Arc::new(Prompter::default());
    let module = PermissionsModule::with_requester(wt_cwd.clone(), home, prompter.clone())
        .with_mode(PermissionMode::Auto);
    let registry = Registry::from_modules(&[&module], &ModuleConfig::default()).unwrap();
    let entries = Arc::new(Mutex::new(Vec::new()));
    let make_ctx = || {
        let entries = entries.clone();
        ToolContext {
            invoker: None,
            branch: Default::default(),
            parent_session: None,
            cwd: wt_cwd.clone(),
            cancel: CancellationToken::new(),
            updates: Arc::new(|_| {}),
            append_entry: Arc::new(move |entry| {
                entries.lock().unwrap().push(entry);
                Ok(())
            }),
            epoch: SessionEpoch(0),
            scope: ExecutionScope {
                thread_id: ThreadId("wt-sess".into()),
                turn_id: TurnId("t1".into()),
            },
            origin: Default::default(),
        }
    };
    let interceptor = &registry.interceptors()[0].interceptor;

    for (tool, args) in [
        ("write", json!({ "path": "src/foo.rs" })),
        ("edit", json!({ "path": "README.md" })),
        ("write", json!({ "path": wt_cwd.join("src/bar.rs") })),
    ] {
        let verdict = interceptor
            .before(
                &ToolCall {
                    id: "c1".into(),
                    name: tool.into(),
                    arguments: args.clone(),
                    opaque: None,
                },
                make_ctx(),
            )
            .await
            .unwrap();
        assert_eq!(verdict, BeforeToolCall::Allow, "{tool} {args}");
    }
    assert_eq!(prompter.requests.lock().unwrap().len(), 0);

    for (tool, args) in [
        ("write", json!({ "path": ".tiechui/config.toml" })),
        ("write", json!({ "path": ".git/hooks/pre-commit" })),
        ("write", json!({ "path": ".git" })),
        ("write", json!({ "path": "../../../.tiechui/config.toml" })),
        (
            "write",
            json!({ "path": project_root.join(".tiechui/config.toml") }),
        ),
    ] {
        prompter.requests.lock().unwrap().clear();
        let verdict = interceptor
            .before(
                &ToolCall {
                    id: "c1".into(),
                    name: tool.into(),
                    arguments: args.clone(),
                    opaque: None,
                },
                make_ctx(),
            )
            .await
            .unwrap();
        let reason = denied(verdict);
        assert!(
            prompter
                .requests
                .lock()
                .unwrap()
                .iter()
                .any(|r| r.surface == "protected_path"),
            "expected protected_path prompt for {args}, got reason: {reason}"
        );
    }
}

#[tokio::test]
async fn default_rules_allow_every_subagent_tool_without_asking() {
    let f = Fixture::new(None);
    for (tool, arguments) in [
        ("subagent", json!({"task": "audit"})),
        ("subagent_send", json!({"to": "ag1", "message": "continue"})),
        ("subagent_list", json!({})),
        ("subagent_result", json!({"id": "ag1"})),
        ("subagent_stop", json!({"id": "ag1"})),
    ] {
        assert_eq!(
            f.call(tool, arguments).await,
            BeforeToolCall::Allow,
            "{tool}"
        );
    }
    assert_eq!(f.asks(), 0);
}

#[tokio::test]
async fn bot_groups_default_rules_allow_room_reads_and_ask_before_posting() {
    let f = Fixture::new(None);
    assert_eq!(
        f.call("room_read", json!({"seqs":[1, 3]})).await,
        BeforeToolCall::Allow
    );
    assert_eq!(f.asks(), 0);
    denied(f.call("room_post", json!({"text":"进度更新"})).await);
    assert_eq!(f.asks(), 1);
}

#[tokio::test]
async fn bot_session_list_and_read_are_safe_while_send_and_stop_require_approval_unless_yolo() {
    let f = Fixture::new(None);
    assert_eq!(
        f.call("bot_session_list", json!({})).await,
        BeforeToolCall::Allow
    );
    assert_eq!(
        f.call("bot_session_read", json!({"session_id": "s1", "limit": 5}))
            .await,
        BeforeToolCall::Allow
    );
    assert_eq!(
        f.call("bot_worktree_list", json!({})).await,
        BeforeToolCall::Allow
    );
    assert_eq!(f.asks(), 0);

    denied(
        f.call(
            "bot_worktree_start",
            json!({"project": "sample", "prompt": "check tests"}),
        )
        .await,
    );
    assert_eq!(f.asks(), 1);
    denied(
        f.call(
            "bot_session_send",
            json!({"session_id": "s1", "message": "use read-only"}),
        )
        .await,
    );
    assert_eq!(f.asks(), 2);
    denied(
        f.call("bot_session_stop", json!({"session_id": "s1"}))
            .await,
    );
    assert_eq!(f.asks(), 3);

    *f.prompter.decision.lock().unwrap() = Some(ApprovalDecision::AllowOnce);
    assert_eq!(
        f.call(
            "bot_session_send",
            json!({"session_id": "s1", "message": "use read-only"}),
        )
        .await,
        BeforeToolCall::Allow
    );
    assert_eq!(
        f.call("bot_session_stop", json!({"session_id": "s1"}))
            .await,
        BeforeToolCall::Allow
    );
    assert_eq!(f.asks(), 5);

    let mut yolo = Fixture::new(None);
    let module = PermissionsModule::with_requester(
        yolo.cwd.clone(),
        yolo.home.clone(),
        yolo.prompter.clone(),
    )
    .with_mode(PermissionMode::Yolo);
    yolo.registry = Registry::from_modules(&[&module], &ModuleConfig::default()).unwrap();
    assert_eq!(
        yolo.call(
            "bot_session_send",
            json!({"session_id": "s1", "message": "fast"}),
        )
        .await,
        BeforeToolCall::Allow
    );
    assert_eq!(
        yolo.call("bot_session_stop", json!({"session_id": "s1"}))
            .await,
        BeforeToolCall::Allow
    );
    assert_eq!(yolo.asks(), 0);
}

#[tokio::test]
async fn unicode_nfc_and_nfd_paths_match_rules_across_write_edit_and_bash() {
    let nfc = "Caf\u{00e9}";
    let nfd = "Cafe\u{0301}";
    assert_ne!(nfc, nfd);

    for (rule_dir, input_dir) in [(nfc, nfd), (nfd, nfc)] {
        let f = Fixture::new(Some(json!([
            allow(),
            rule("path", &format!("{rule_dir}/*"), "deny"),
        ])));
        let target = format!("{input_dir}/a.txt");
        for (tool, args) in [
            ("write", json!({"path": &target, "content": "x"})),
            (
                "edit",
                json!({"path": &target, "edits": [{"oldText": "a", "newText": "b"}]}),
            ),
            ("bash", json!({"command": format!("printf hi > {target}")})),
            ("bash", json!({"command": format!("touch {target}")})),
        ] {
            let reason = denied(f.call(tool, args).await);
            assert!(
                reason.contains("Denied by policy"),
                "{rule_dir} vs {input_dir} ({tool}): {reason}"
            );
        }
        assert_eq!(f.asks(), 0);

        let f = Fixture::new(Some(json!([
            allow(),
            rule("write", &format!("{rule_dir}/*"), "deny"),
            rule("edit", &format!("{rule_dir}/*"), "deny"),
            rule("bash", &format!("cat {rule_dir}/*"), "deny"),
        ])));
        for (tool, args) in [
            ("write", json!({"path": &target, "content": "x"})),
            (
                "edit",
                json!({"path": &target, "edits": [{"oldText": "a", "newText": "b"}]}),
            ),
            ("bash", json!({"command": format!("cat {target}")})),
        ] {
            let reason = denied(f.call(tool, args).await);
            assert!(
                reason.contains("Denied by policy"),
                "surface-specific {rule_dir} vs {input_dir} ({tool}): {reason}"
            );
        }
        assert_eq!(f.asks(), 0);
    }
}

#[tokio::test]
async fn bash_extracted_paths_normalize_unicode_whitespace() {
    let f = Fixture::new(Some(json!([
        allow(),
        rule("path_write", "secret file.txt", "deny"),
        rule("path_write", "my dir/*", "deny"),
    ])));
    for command in [
        "printf hi > 'secret\u{00a0}file.txt'",
        "touch 'secret\u{202f}file.txt'",
        "touch 'my\u{3000}dir/a.txt'",
    ] {
        let reason = denied(f.bash(command).await);
        assert!(reason.contains("Denied by policy"), "{command}: {reason}");
    }
    assert_eq!(f.asks(), 0);

    #[cfg(unix)]
    {
        let f = Fixture::new(Some(json!([allow(), rule("path_write", "*.env", "deny")])));
        let secret = f.cwd.join("target.env");
        std::fs::write(&secret, "k=v\n").unwrap();
        let link = f.cwd.join("alias\u{00a0}link");
        std::os::unix::fs::symlink(&secret, &link).unwrap();
        let reason = denied(f.bash("printf hi > 'alias\u{00a0}link'").await);
        assert!(reason.contains("Denied by policy"), "{reason}");
        assert_eq!(f.asks(), 0);
    }
}

fn test_ctx(cwd: &std::path::Path, thread: &str) -> ToolContext {
    ToolContext {
        invoker: None,
        branch: Default::default(),
        parent_session: None,
        cwd: cwd.to_path_buf(),
        cancel: CancellationToken::new(),
        updates: Arc::new(|_| {}),
        append_entry: Arc::new(|_| Ok(())),
        epoch: SessionEpoch(0),
        scope: ExecutionScope {
            thread_id: ThreadId(thread.into()),
            turn_id: TurnId("t1".into()),
        },
        origin: Default::default(),
    }
}

#[tokio::test]
async fn custom_tiechui_home_protects_config_and_state_and_preserves_exemptions_and_children() {
    let base = tempfile::tempdir().unwrap();
    let root = base.path().canonicalize().unwrap();
    let work = root.join("work");
    let user_home = root.join("user-home");
    let custom_home = root.join("custom-home");
    let sibling_home = root.join("custom-home-other");
    std::fs::create_dir_all(&work).unwrap();
    std::fs::create_dir_all(&user_home).unwrap();
    std::fs::create_dir_all(&custom_home).unwrap();
    std::fs::create_dir_all(&sibling_home).unwrap();

    for mode in [PermissionMode::Rules, PermissionMode::Auto] {
        let prompter = Arc::new(Prompter::default());
        let module =
            PermissionsModule::with_requester(work.clone(), user_home.clone(), prompter.clone())
                .with_tiechui_home(custom_home.clone())
                .with_mode(mode);
        let registry = Registry::from_modules(&[&module], &rules(json!([allow()]))).unwrap();
        let interceptor = &registry.interceptors()[0].interceptor;
        let run = |name: &str, arguments: Value| {
            let interceptor = interceptor.clone();
            let call = ToolCall {
                id: name.into(),
                name: name.into(),
                arguments,
                opaque: None,
            };
            let ctx = test_ctx(&work, "custom-home");
            async move { interceptor.before(&call, ctx).await }
        };

        for (tool, args) in [
            ("write", json!({"path": custom_home.join("config.toml")})),
            ("edit", json!({"path": custom_home.join("state/test.txt")})),
            (
                "bash",
                json!({"command": format!("printf hi > '{}'", custom_home.join("state/out.txt").display())}),
            ),
        ] {
            let reason = denied(run(tool, args).await.unwrap());
            assert!(
                reason.contains("'protected_path'"),
                "{mode:?} {tool}: {reason}"
            );
        }
        assert_eq!(prompter.requests.lock().unwrap().len(), 3, "{mode:?}");

        for (tool, args) in [
            ("read", json!({"path": custom_home.join("config.toml")})),
            ("read", json!({"path": custom_home.join("state/test.txt")})),
            ("write", json!({"path": custom_home.join("plans/p.md")})),
            (
                "write",
                json!({"path": custom_home.join("worktrees/proj/src/lib.rs")}),
            ),
            ("write", json!({"path": sibling_home.join("config.toml")})),
        ] {
            assert_eq!(
                run(tool, args.clone()).await.unwrap(),
                BeforeToolCall::Allow,
                "{mode:?} {tool} {args}"
            );
        }

        let env_in_plans = denied(
            run("write", json!({"path": custom_home.join("plans/.env")}))
                .await
                .unwrap(),
        );
        assert!(env_in_plans.contains("'protected_path'"), "{env_in_plans}");
    }

    let prompter = Arc::new(Prompter::default());
    let parent_module =
        PermissionsModule::with_requester(work.clone(), user_home.clone(), prompter.clone())
            .with_tiechui_home(custom_home.clone());
    let config = rules(json!([allow()]));
    let mut named_child = Registry::default();
    let mut default_child = Registry::default();
    parent_module
        .register_child(
            &mut named_child,
            &config,
            &custom_home,
            true,
            "worker",
            "ag1",
        )
        .unwrap();
    parent_module
        .register_default_child(&mut default_child, &config, "ag1")
        .unwrap();
    for (label, registry) in [("named", &named_child), ("default", &default_child)] {
        let call = ToolCall {
            id: label.into(),
            name: "write".into(),
            arguments: json!({"path": custom_home.join("state/child.txt")}),
            opaque: None,
        };
        let reason = denied(
            registry.interceptors()[0]
                .interceptor
                .before(&call, test_ctx(&work, &format!("child-{label}")))
                .await
                .unwrap(),
        );
        assert!(reason.contains("'protected_path'"), "{label}: {reason}");
    }
}

#[tokio::test]
async fn custom_tiechui_home_handles_unicode_nfc_nfd_and_workspace_isolation() {
    let base = tempfile::tempdir().unwrap();
    let root = base.path().canonicalize().unwrap();
    let work = root.join("work");
    let user_home = root.join("user-home");
    let nfc_home = root.join("Caf\u{00e9}-home");
    let nfd_home = root.join("Cafe\u{0301}-home");
    std::fs::create_dir_all(&work).unwrap();
    std::fs::create_dir_all(&user_home).unwrap();
    std::fs::create_dir_all(&nfc_home).unwrap();

    for (configured, target_base) in [(&nfc_home, &nfd_home), (&nfd_home, &nfc_home)] {
        let prompter = Arc::new(Prompter::default());
        let module =
            PermissionsModule::with_requester(work.clone(), user_home.clone(), prompter.clone())
                .with_tiechui_home(configured.clone());
        let registry = Registry::from_modules(&[&module], &rules(json!([allow()]))).unwrap();
        let call = ToolCall {
            id: "nfc".into(),
            name: "write".into(),
            arguments: json!({"path": target_base.join("config.toml")}),
            opaque: None,
        };
        let reason = denied(
            registry.interceptors()[0]
                .interceptor
                .before(&call, test_ctx(&work, "nfc-home"))
                .await
                .unwrap(),
        );
        assert!(reason.contains("'protected_path'"), "{reason}");
    }

    let custom_home = root.join("profile-home");
    let scratch = custom_home.join("scratch/default");
    let worktree = custom_home.join("worktrees/proj/wt1");
    let state_dir = custom_home.join("state/rewind");
    std::fs::create_dir_all(&scratch).unwrap();
    std::fs::create_dir_all(&worktree).unwrap();
    std::fs::create_dir_all(&state_dir).unwrap();

    let run_in = |cwd: &std::path::Path, target: &str| {
        let cwd = cwd.to_path_buf();
        let user_home = user_home.clone();
        let custom_home = custom_home.clone();
        let target = target.to_owned();
        async move {
            let prompter = Arc::new(Prompter::default());
            let module = PermissionsModule::with_requester(cwd.clone(), user_home, prompter)
                .with_tiechui_home(custom_home)
                .with_mode(PermissionMode::Auto);
            let registry = Registry::from_modules(&[&module], &rules(json!([allow()]))).unwrap();
            let call = ToolCall {
                id: "iso".into(),
                name: "write".into(),
                arguments: json!({"path": target}),
                opaque: None,
            };
            registry.interceptors()[0]
                .interceptor
                .before(&call, test_ctx(&cwd, "iso"))
                .await
                .unwrap()
        }
    };

    assert_eq!(run_in(&scratch, "notes.txt").await, BeforeToolCall::Allow);
    assert_eq!(
        run_in(&scratch, "../../plans/p.md").await,
        BeforeToolCall::Allow
    );
    for escape in [".env", "../../config.toml", "../../state/test.txt"] {
        let reason = denied(run_in(&scratch, escape).await);
        assert!(
            reason.contains("'protected_path'"),
            "scratch {escape}: {reason}"
        );
    }

    assert_eq!(run_in(&worktree, "src/lib.rs").await, BeforeToolCall::Allow);
    for escape in [
        ".git/hooks/pre-commit",
        "../../../config.toml",
        "../../../state/test.txt",
    ] {
        let reason = denied(run_in(&worktree, escape).await);
        assert!(
            reason.contains("'protected_path'"),
            "worktree {escape}: {reason}"
        );
    }

    assert_eq!(
        run_in(&custom_home, "plans/p.md").await,
        BeforeToolCall::Allow
    );
    assert_eq!(
        run_in(&custom_home, "worktrees/a/lib.rs").await,
        BeforeToolCall::Allow
    );
    for sensitive in ["config.toml", "state/test.txt"] {
        let reason = denied(run_in(&custom_home, sensitive).await);
        assert!(
            reason.contains("'protected_path'"),
            "direct home {sensitive}: {reason}"
        );
    }

    let state_reason = denied(run_in(&state_dir, "snap.json").await);
    assert!(
        state_reason.contains("'protected_path'"),
        "state dir: {state_reason}"
    );

    let nested_home = work.join("nested-home");
    std::fs::create_dir_all(&nested_home).unwrap();
    let prompter = Arc::new(Prompter::default());
    let module = PermissionsModule::with_requester(work.clone(), user_home, prompter)
        .with_tiechui_home(nested_home.clone())
        .with_mode(PermissionMode::Auto);
    let registry = Registry::from_modules(&[&module], &rules(json!([allow()]))).unwrap();
    let nested_deny = denied(
        registry.interceptors()[0]
            .interceptor
            .before(
                &ToolCall {
                    id: "nested".into(),
                    name: "write".into(),
                    arguments: json!({"path": "nested-home/config.toml"}),
                    opaque: None,
                },
                test_ctx(&work, "nested"),
            )
            .await
            .unwrap(),
    );
    assert!(nested_deny.contains("'protected_path'"), "{nested_deny}");
    assert_eq!(
        registry.interceptors()[0]
            .interceptor
            .before(
                &ToolCall {
                    id: "nested-plans".into(),
                    name: "write".into(),
                    arguments: json!({"path": "nested-home/plans/p.md"}),
                    opaque: None,
                },
                test_ctx(&work, "nested"),
            )
            .await
            .unwrap(),
        BeforeToolCall::Allow
    );
}

#[tokio::test]
async fn nfc_tiechui_home_scratch_allows_nfd_interior_write_and_still_protects_nfd_state() {
    let base = tempfile::tempdir().unwrap();
    let root = base.path().canonicalize().unwrap();
    let user_home = root.join("user-home");
    let nfc_home = root.join("Caf\u{00e9}-home");
    let nfd_home = root.join("Cafe\u{0301}-home");
    let scratch = nfc_home.join("scratch/default");
    std::fs::create_dir_all(&user_home).unwrap();
    std::fs::create_dir_all(&scratch).unwrap();

    let (registry, prompter) = write_external_deny_registry(&scratch, &user_home, Some(&nfc_home));
    let interceptor = &registry.interceptors()[0].interceptor;

    let interior = ToolCall {
        id: "nfd-interior".into(),
        name: "write".into(),
        arguments: json!({"path": nfd_home.join("scratch/default/note.txt")}),
        opaque: None,
    };
    if same_dir_identity(&nfd_home, &nfc_home) {
        assert_eq!(
            interceptor
                .before(&interior, test_ctx(&scratch, "nfc-scratch"))
                .await
                .unwrap(),
            BeforeToolCall::Allow
        );
        assert_eq!(prompter.requests.lock().unwrap().len(), 0);
    } else {
        std::fs::create_dir_all(nfd_home.join("scratch/default")).unwrap();
        let interior_reason = denied(
            interceptor
                .before(&interior, test_ctx(&scratch, "nfc-scratch"))
                .await
                .unwrap(),
        );
        assert!(
            interior_reason.contains("'external_directory_write'"),
            "{interior_reason}"
        );
    }

    let state_write = ToolCall {
        id: "nfd-state".into(),
        name: "write".into(),
        arguments: json!({"path": nfd_home.join("state/pwn.txt")}),
        opaque: None,
    };
    let state_reason = denied(
        interceptor
            .before(&state_write, test_ctx(&scratch, "nfc-scratch"))
            .await
            .unwrap(),
    );
    assert!(
        state_reason.contains("'protected_path'")
            || state_reason.contains("'external_directory_write'"),
        "{state_reason}"
    );
    let state_prompter = Arc::new(Prompter::default());
    let state_module = PermissionsModule::with_requester(
        scratch.clone(),
        root.join("user-home"),
        state_prompter.clone(),
    )
    .with_tiechui_home(root.join("Caf\u{00e9}-home"))
    .with_mode(PermissionMode::Auto);
    let state_registry =
        Registry::from_modules(&[&state_module], &rules(json!([allow()]))).unwrap();
    let auto_state_reason = denied(
        state_registry.interceptors()[0]
            .interceptor
            .before(&state_write, test_ctx(&scratch, "nfc-scratch-auto"))
            .await
            .unwrap(),
    );
    assert!(
        auto_state_reason.contains("'protected_path'"),
        "{auto_state_reason}"
    );
    assert_eq!(state_prompter.requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn approval_request_propagates_turn_id_from_execution_scope() {
    let f = Fixture::new(Some(json!([])));
    let mut ctx = f.context();
    ctx.scope.turn_id = TurnId("side-42".into());
    denied(f.call_ctx("write", json!({"path": "out.txt"}), ctx).await);
    let requests = f.prompter.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].turn_id, TurnId("side-42".into()));
}

#[tokio::test]
async fn unresolved_bash_output_redirects_require_approval_while_safe_sinks_stay_readonly() {
    let f = Fixture::new(None);
    for command in [
        "cat a.txt 2>&1",
        "cat a.txt >&2",
        "cat a.txt 2>&-",
        "cat a.txt 2>/dev/null",
        "cat a.txt >/dev/null",
        "cat a.txt &>/dev/null",
        "cat a.txt >/dev/stdout",
        "cat a.txt 2>/dev/stderr",
    ] {
        assert_eq!(f.bash(command).await, BeforeToolCall::Allow, "{command}");
    }
    assert_eq!(f.asks(), 0);

    let unresolved = [
        r#"cat a.txt > "$OUT""#,
        r#"cat a.txt >> "${DIR}/x""#,
        r#"cat a.txt > "$(echo x)""#,
        r#"cat a.txt > $(echo x)"#,
        r#"cat a.txt &> "$LOG""#,
        r#"cat a.txt &>> "$LOG""#,
        r#"cat a.txt >| "$OUT""#,
        r#"cat a.txt <> "$OUT""#,
        r#"cat a.txt >& "$OUT""#,
        r#"cat a.txt > >(tee out.txt)"#,
    ];
    for command in unresolved {
        let before = f.asks();
        denied(f.bash(command).await);
        assert_eq!(f.asks(), before + 1, "{command}");
        let requests = f.prompter.requests.lock().unwrap();
        assert_eq!(
            requests.last().unwrap().matched_pattern.as_deref(),
            Some("<unresolved-write-redirect>"),
            "{command}"
        );
    }
    let before = f.asks();
    denied(f.bash("cat a.txt &> 1").await);
    assert_eq!(f.asks(), before + 1, "cat a.txt &> 1");

    let headless =
        PermissionsModule::headless(f.cwd.clone(), f.home.clone(), HeadlessPolicy::Unavailable);
    let registry = Registry::from_modules(&[&headless], &ModuleConfig::default()).unwrap();
    let call = ToolCall {
        id: "headless-redir".into(),
        name: "bash".into(),
        arguments: json!({"command": r#"cat a.txt > "$OUT""#}),
        opaque: None,
    };
    let reason = denied(
        registry.interceptors()[0]
            .interceptor
            .before(&call, test_ctx(&f.cwd, "headless-redir"))
            .await
            .unwrap(),
    );
    assert!(reason.contains("<unresolved-write-redirect>"), "{reason}");

    let f_cat = Fixture::new(Some(json!([rule("bash", "cat *", "allow")])));
    assert_eq!(f_cat.bash("cat a.txt 2>&1").await, BeforeToolCall::Allow);
    assert_eq!(
        f_cat.bash("cat a.txt 2>/dev/null").await,
        BeforeToolCall::Allow
    );
    assert_eq!(f_cat.asks(), 0);
    for command in [r#"cat a.txt > "$OUT""#, r#"cat a.txt &> "$LOG""#] {
        let before = f_cat.asks();
        denied(f_cat.bash(command).await);
        assert_eq!(f_cat.asks(), before + 1, "{command}");
    }

    let f_session = Fixture::new(None);
    *f_session.prompter.decision.lock().unwrap() = Some(ApprovalDecision::AllowSession {
        both_directions: false,
    });
    assert_eq!(
        f_session.bash("cat a.txt > out.txt").await,
        BeforeToolCall::Allow
    );
    *f_session.prompter.decision.lock().unwrap() = Some(ApprovalDecision::Deny {
        reason: Some("blocked".into()),
    });
    let before = f_session.asks();
    denied(f_session.bash(r#"cat a.txt > "$OUT""#).await);
    assert_eq!(f_session.asks(), before + 1);
}

#[tokio::test]
async fn unicode_whitespace_aliases_never_grant_allow_rules() {
    let f = Fixture::new(Some(json!([
        allow(),
        rule("path_write", "*", "deny"),
        rule("path_write", "safe file.txt", "allow"),
    ])));
    assert_eq!(
        f.bash("printf hi > 'safe file.txt'").await,
        BeforeToolCall::Allow
    );
    for command in [
        "printf hi > 'safe\u{00a0}file.txt'",
        "touch 'safe\u{202f}file.txt'",
    ] {
        let reason = denied(f.bash(command).await);
        assert!(reason.contains("Denied by policy"), "{command}: {reason}");
    }
    assert_eq!(f.asks(), 0);

    let f = Fixture::new(Some(json!([
        allow(),
        rule("path_write", "my dir/*", "deny"),
        rule("path_write", "my dir/safe file.txt", "allow"),
    ])));
    assert_eq!(
        f.bash("printf hi > 'my dir/safe file.txt'").await,
        BeforeToolCall::Allow
    );
    for command in [
        "printf hi > 'my\u{00a0}dir/safe\u{00a0}file.txt'",
        "printf hi > 'my dir/safe\u{00a0}file.txt'",
    ] {
        let reason = denied(f.bash(command).await);
        assert!(reason.contains("Denied by policy"), "{command}: {reason}");
    }
    assert_eq!(f.asks(), 0);

    let f = Fixture::new(Some(json!([
        allow(),
        rule("path_write", "secret file.txt", "deny"),
    ])));
    let reason = denied(f.bash("printf hi > 'secret\u{00a0}file.txt'").await);
    assert!(reason.contains("Denied by policy"), "{reason}");
    assert_eq!(f.asks(), 0);

    let f = Fixture::new(Some(json!([
        rule("read", "*", "allow"),
        rule("path_read", "secret file.txt", "ask"),
    ])));
    denied(f.bash("cat 'secret\u{00a0}file.txt'").await);
    assert_eq!(f.asks(), 1);
}

#[cfg(unix)]
#[tokio::test]
async fn custom_tiechui_home_with_symlink_and_parent_dir_protects_real_target() {
    let base = tempfile::tempdir().unwrap();
    let root = base.path().canonicalize().unwrap();
    let work = root.join("work");
    let user_home = root.join("user-home");
    let real_home = root.join("real-home");
    let nested = real_home.join("nested");
    let links = root.join("links");
    std::fs::create_dir_all(&work).unwrap();
    std::fs::create_dir_all(&user_home).unwrap();
    std::fs::create_dir_all(&nested).unwrap();
    std::fs::create_dir_all(&links).unwrap();
    std::os::unix::fs::symlink(&nested, links.join("link_dir")).unwrap();

    let prompter = Arc::new(Prompter::default());
    let module = PermissionsModule::with_requester(work.clone(), user_home.clone(), prompter)
        .with_tiechui_home(links.join("link_dir/.."))
        .with_mode(PermissionMode::Auto);
    let registry = Registry::from_modules(&[&module], &rules(json!([allow()]))).unwrap();
    let interceptor = &registry.interceptors()[0].interceptor;

    for (name, arguments) in [
        ("write", json!({"path": real_home.join("config.toml")})),
        ("write", json!({"path": real_home.join("state/test.txt")})),
        (
            "bash",
            json!({"command": format!("printf hi > '{}'", real_home.join("state/out.txt").display())}),
        ),
    ] {
        let reason = denied(
            interceptor
                .before(
                    &ToolCall {
                        id: name.into(),
                        name: name.into(),
                        arguments,
                        opaque: None,
                    },
                    test_ctx(&work, "symlink-parent-home"),
                )
                .await
                .unwrap(),
        );
        assert!(reason.contains("'protected_path'"), "{name}: {reason}");
    }

    assert_eq!(
        interceptor
            .before(
                &ToolCall {
                    id: "plans".into(),
                    name: "write".into(),
                    arguments: json!({"path": real_home.join("plans/p.md")}),
                    opaque: None,
                },
                test_ctx(&work, "symlink-parent-home"),
            )
            .await
            .unwrap(),
        BeforeToolCall::Allow
    );

    let future_module =
        PermissionsModule::with_requester(work.clone(), user_home, Arc::new(Prompter::default()))
            .with_tiechui_home(links.join("link_dir/../future-home"))
            .with_mode(PermissionMode::Auto);
    let future_registry =
        Registry::from_modules(&[&future_module], &rules(json!([allow()]))).unwrap();
    let future_reason = denied(
        future_registry.interceptors()[0]
            .interceptor
            .before(
                &ToolCall {
                    id: "future".into(),
                    name: "write".into(),
                    arguments: json!({"path": real_home.join("future-home/config.toml")}),
                    opaque: None,
                },
                test_ctx(&work, "future-home"),
            )
            .await
            .unwrap(),
    );
    assert!(
        future_reason.contains("'protected_path'"),
        "{future_reason}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn symlink_followed_by_parent_dir_resolves_real_target_for_bash_and_write() {
    let f = Fixture::new(Some(json!([allow(), rule("path_write", "sub/*", "deny")])));
    let nested = f.cwd.join("sub/nested");
    std::fs::create_dir_all(&nested).unwrap();
    std::os::unix::fs::symlink(&nested, f.cwd.join("link_dir")).unwrap();

    for (tool, args) in [
        ("bash", json!({"command": "echo x > link_dir/../.env"})),
        ("write", json!({"path": "link_dir/../.env", "content": "x"})),
        (
            "bash",
            json!({"command": "echo x > link_dir/../secret.txt"}),
        ),
        (
            "write",
            json!({"path": "link_dir/../secret.txt", "content": "x"}),
        ),
    ] {
        let reason = denied(f.call(tool, args).await);
        assert!(reason.contains("Denied by policy"), "{tool}: {reason}");
    }
    assert_eq!(f.asks(), 0);

    let f_out = Fixture::new(Some(json!([
        allow(),
        rule("external_directory_write", "*", "deny"),
    ])));
    let outside_dir = tempfile::tempdir().unwrap();
    let outside_nested = outside_dir.path().canonicalize().unwrap().join("nested");
    std::fs::create_dir_all(&outside_nested).unwrap();
    std::os::unix::fs::symlink(&outside_nested, f_out.cwd.join("out_link")).unwrap();

    for (tool, args) in [
        ("bash", json!({"command": "echo x > out_link/../pwn.txt"})),
        (
            "write",
            json!({"path": "out_link/../pwn.txt", "content": "x"}),
        ),
    ] {
        let reason = denied(f_out.call(tool, args).await);
        assert!(
            reason.contains("Denied by policy") && reason.contains("'external_directory_write'"),
            "{tool}: {reason}"
        );
    }
    assert_eq!(f_out.asks(), 0);
}

#[cfg(unix)]
fn same_dir_identity(a: &std::path::Path, b: &std::path::Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (std::fs::metadata(a), std::fs::metadata(b)) {
        (Ok(ma), Ok(mb)) => ma.dev() == mb.dev() && ma.ino() == mb.ino(),
        _ => false,
    }
}

#[cfg(not(unix))]
fn same_dir_identity(a: &std::path::Path, b: &std::path::Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => false,
    }
}

fn write_external_deny_registry(
    cwd: &std::path::Path,
    user_home: &std::path::Path,
    tiechui_home: Option<&std::path::Path>,
) -> (Registry, Arc<Prompter>) {
    let prompter = Arc::new(Prompter::default());
    let mut module = PermissionsModule::with_requester(
        cwd.to_path_buf(),
        user_home.to_path_buf(),
        prompter.clone(),
    )
    .with_mode(PermissionMode::Rules);
    if let Some(home) = tiechui_home {
        module = module.with_tiechui_home(home);
    }
    let config = rules(json!([
        rule("write", "*", "allow"),
        rule("external_directory_write", "*", "deny"),
    ]));
    let registry = Registry::from_modules(&[&module], &config).unwrap();
    (registry, prompter)
}

#[tokio::test]
async fn workspace_containment_distinguishes_same_dir_aliases_from_distinct_siblings() {
    let base = tempfile::tempdir().unwrap();
    let root = base.path().canonicalize().unwrap();
    let user_home = root.join("user-home");
    let work = root.join("Caf\u{00e9}-work");
    let nfd_work = root.join("Cafe\u{0301}-work");
    let sibling = root.join("other-work");
    std::fs::create_dir_all(&user_home).unwrap();
    std::fs::create_dir_all(&work).unwrap();
    std::fs::create_dir_all(&sibling).unwrap();

    let (registry, _prompter) = write_external_deny_registry(&work, &user_home, None);
    let interceptor = &registry.interceptors()[0].interceptor;

    let sibling_call = ToolCall {
        id: "sibling".into(),
        name: "write".into(),
        arguments: json!({"path": sibling.join("note.txt")}),
        opaque: None,
    };
    let sibling_reason = denied(
        interceptor
            .before(&sibling_call, test_ctx(&work, "containment"))
            .await
            .unwrap(),
    );
    assert!(
        sibling_reason.contains("'external_directory_write'"),
        "{sibling_reason}"
    );

    #[cfg(unix)]
    {
        let alias = root.join("work-alias");
        std::os::unix::fs::symlink(&work, &alias).unwrap();
        let alias_call = ToolCall {
            id: "alias".into(),
            name: "write".into(),
            arguments: json!({"path": "note.txt"}),
            opaque: None,
        };
        assert_eq!(
            interceptor
                .before(&alias_call, test_ctx(&alias, "containment"))
                .await
                .unwrap(),
            BeforeToolCall::Allow
        );
    }

    let nfd_call = ToolCall {
        id: "nfd".into(),
        name: "write".into(),
        arguments: json!({"path": nfd_work.join("note.txt")}),
        opaque: None,
    };
    if same_dir_identity(&nfd_work, &work) {
        assert_eq!(
            interceptor
                .before(&nfd_call, test_ctx(&work, "containment"))
                .await
                .unwrap(),
            BeforeToolCall::Allow
        );
    } else {
        std::fs::create_dir_all(&nfd_work).unwrap();
        let reason = denied(
            interceptor
                .before(&nfd_call, test_ctx(&work, "containment"))
                .await
                .unwrap(),
        );
        assert!(reason.contains("'external_directory_write'"), "{reason}");
    }
}

#[tokio::test]
async fn bash_dash_prefixed_ampersand_redirect_is_not_treated_as_close_fd() {
    let f = Fixture::new(None);
    for safe in ["cat a.txt >&-", "cat a.txt 2>&-", "cat a.txt >& -"] {
        assert_eq!(f.bash(safe).await, BeforeToolCall::Allow, "{safe}");
    }
    assert_eq!(f.asks(), 0);

    for write_cmd in ["cat a.txt >&-foo", "cat a.txt >&-1", "cat a.txt >& -foo"] {
        let before = f.asks();
        denied(f.bash(write_cmd).await);
        assert_eq!(f.asks(), before + 1, "{write_cmd}");
    }

    let before = f.asks();
    denied(f.bash(r#"cat a.txt >&-"$OUT""#).await);
    assert_eq!(f.asks(), before + 1);
    assert_eq!(
        f.prompter
            .requests
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .matched_pattern
            .as_deref(),
        Some("<unresolved-write-redirect>")
    );

    let f_deny = Fixture::new(Some(json!([allow(), rule("path_write", "-foo", "deny"),])));
    let reason = denied(f_deny.bash("cat a.txt >&-foo").await);
    assert!(
        reason.contains("Denied by policy") && reason.contains("'path_write'"),
        "{reason}"
    );
    assert_eq!(f_deny.asks(), 0);

    let f_protected = Fixture::new(Some(json!([allow()])));
    let reason = denied(f_protected.bash("cat a.txt >&-foo/../.env").await);
    assert!(reason.contains("'protected_path'"), "{reason}");
    assert_eq!(f_protected.asks(), 1);
}

#[cfg(unix)]
#[tokio::test]
async fn native_file_tools_block_both_directions_of_symlink_parent_traversal() {
    let f = Fixture::new(Some(json!([
        allow(),
        rule("external_directory_read", "*", "deny"),
        rule("external_directory_write", "*", "deny"),
    ])));
    let outside = tempfile::tempdir().unwrap();
    let outside_root = outside.path().canonicalize().unwrap();
    let outside_nested = outside_root.join("nested");
    let inside_nested = f.cwd.join("sub/nested");
    std::fs::create_dir_all(&outside_nested).unwrap();
    std::fs::create_dir_all(&inside_nested).unwrap();
    std::fs::write(outside_root.join("secret.txt"), "top-secret").unwrap();
    std::os::unix::fs::symlink(&outside_root, f.cwd.join("out_link")).unwrap();
    std::os::unix::fs::symlink(&inside_nested, outside_root.join("in_link")).unwrap();
    std::os::unix::fs::symlink(&outside_nested, f.cwd.join("out_nested_link")).unwrap();

    for (tool, path, expected_surface) in [
        (
            "read",
            "out_link/in_link/../secret.txt",
            "external_directory_read",
        ),
        (
            "write",
            "out_link/in_link/../pwn.txt",
            "external_directory_write",
        ),
        (
            "edit",
            "out_link/in_link/../secret.txt",
            "external_directory",
        ),
        (
            "read",
            "out_nested_link/../secret.txt",
            "external_directory_read",
        ),
        (
            "write",
            "out_nested_link/../pwn.txt",
            "external_directory_write",
        ),
    ] {
        let reason = denied(f.call(tool, json!({"path": path, "content": "x"})).await);
        assert!(
            reason.contains("Denied by policy") && reason.contains(expected_surface),
            "{tool} {path}: {reason}"
        );
    }
    assert_eq!(f.asks(), 0);

    let f_prot = Fixture::new(Some(json!([allow()])));
    let git_dir = f_prot.cwd.join(".git");
    let git_nested = git_dir.join("nested");
    let safe_nested = f_prot.cwd.join("safe/nested");
    std::fs::create_dir_all(&git_nested).unwrap();
    std::fs::create_dir_all(&safe_nested).unwrap();
    std::os::unix::fs::symlink(&git_dir, f_prot.cwd.join("git_link")).unwrap();
    std::os::unix::fs::symlink(&safe_nested, git_dir.join("back_link")).unwrap();
    std::os::unix::fs::symlink(&git_nested, f_prot.cwd.join("git_nested_link")).unwrap();

    for path in ["git_link/back_link/../config", "git_nested_link/../config"] {
        let before = f_prot.asks();
        let reason = denied(
            f_prot
                .call("write", json!({"path": path, "content": "x"}))
                .await,
        );
        assert!(reason.contains("'protected_path'"), "{path}: {reason}");
        assert_eq!(f_prot.asks(), before + 1, "{path}");
    }

    let f_path_rule = Fixture::new(Some(json!([
        allow(),
        rule("path_write", "*", "deny"),
        rule("path_write", "sub/*", "allow"),
    ])));
    let outside2 = tempfile::tempdir().unwrap();
    let outside2_root = outside2.path().canonicalize().unwrap();
    let sub_nested = f_path_rule.cwd.join("sub/nested");
    std::fs::create_dir_all(&sub_nested).unwrap();
    std::os::unix::fs::symlink(&outside2_root, f_path_rule.cwd.join("out_link")).unwrap();
    std::os::unix::fs::symlink(&sub_nested, outside2_root.join("in_link")).unwrap();
    let reason = denied(
        f_path_rule
            .call(
                "write",
                json!({"path": "out_link/in_link/../pwn.txt", "content": "x"}),
            )
            .await,
    );
    assert!(
        reason.contains("Denied by policy") && reason.contains("'path_write'"),
        "{reason}"
    );
    assert_eq!(f_path_rule.asks(), 0);
}

#[tokio::test]
async fn broad_bash_allow_still_gates_unresolved_writes_when_write_paths_are_guarded() {
    for (label, policy_rules) in [
        (
            "bash allow with path_write deny",
            json!([
                rule("bash", "*", "allow"),
                rule("path_write", "*.env", "deny"),
            ]),
        ),
        (
            "bash allow with default protected_path",
            json!([rule("bash", "*", "allow")]),
        ),
        (
            "catch-all allow with path_write deny",
            json!([allow(), rule("path_write", "secret/*", "deny")]),
        ),
        (
            "catch-all allow with protected_path allow and path_write deny",
            json!([
                allow(),
                rule("protected_path", "*", "allow"),
                rule("path_write", "*.env", "deny"),
            ]),
        ),
    ] {
        let f = Fixture::new(Some(policy_rules));
        denied(f.bash(r#"cat a.txt > "$OUT""#).await);
        assert_eq!(f.asks(), 1, "{label}");
        assert_eq!(
            f.prompter.requests.lock().unwrap()[0]
                .matched_pattern
                .as_deref(),
            Some("<unresolved-write-redirect>"),
            "{label}"
        );
    }

    let f_open = Fixture::new(Some(json!(
        [allow(), rule("protected_path", "*", "allow"),]
    )));
    assert_eq!(
        f_open.bash(r#"cat a.txt > "$OUT""#).await,
        BeforeToolCall::Allow
    );
    assert_eq!(f_open.asks(), 0);
}

#[tokio::test]
async fn powershell_read_only_cmdlets_and_wrappers_fast_pass_and_enforce_path_rules() {
    let f = Fixture::new(None);
    for command in [
        r#"pwsh -NoProfile -Command "Get-Content README.md""#,
        r#"pwsh -NoProfile -Command "get-content 'README.md'""#,
        r#"pwsh -NoProfile -Command 'Get-Content -Path ".\README.md" -TotalCount 20'"#,
        r#"pwsh -NoProfile -Command "Get-Content -LiteralPath src\lib.rs -Raw""#,
        r#"pwsh -NoProfile -Command "Get-ChildItem""#,
        r#"pwsh -NoProfile -Command "Get-ChildItem -Path src -File""#,
        r#"pwsh -NoProfile -Command "Get-ChildItem src\*.rs""#,
        r#"pwsh -NoProfile -Command "Get-Item Cargo.toml""#,
        r#"pwsh -NoProfile -Command 'Select-String -Pattern "TODO" -Path README.md'"#,
        r#"pwsh -NoProfile -Command 'Select-String "foo.*" README.md'"#,
        r#"pwsh -NoProfile -Command 'Get-Content README.md | Select-String "TODO"'"#,
        r#"pwsh -NoProfile -Command "Test-Path Cargo.toml""#,
        r#"pwsh -NoProfile -Command "Get-Location""#,
        r#"pwsh -NoProfile -Command "Resolve-Path README.md""#,
        r#"pwsh -NoProfile -Command 'Get-Date -Format "yyyy-MM-dd"'"#,
        r#"pwsh -NoProfile -Command "Get-ChildItem src | Measure-Object""#,
        r#"pwsh -NoProfile -Command "Get-ChildItem src | Sort-Object Name | Select-Object -First 5 Name""#,
        r#"pwsh -NoProfile -Command "[System.IO.File]::ReadAllText('README.md')""#,
        r#"powershell -NoProfile -Command "Get-Content README.md""#,
        r#"powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -Command "Get-ChildItem""#,
        r#"pwsh -c "Get-Location""#,
        r"pwsh.exe -NoLogo -NoProfile -c 'Get-Content README.md | Select-String TODO'",
        r#"pwsh -NoProfile -Command "Test-Path Cargo.toml""#,
        r#"pwsh -NoProfile -Command "git status""#,
        r#"pwsh -NoProfile -Command "Get-Content .env""#,
    ] {
        assert_eq!(f.bash(command).await, BeforeToolCall::Allow, "{command}");
    }
    assert_eq!(f.asks(), 0);

    for outside in [
        r#"pwsh -NoProfile -Command "Get-Content ../outside.txt""#,
        r#"pwsh -NoProfile -Command "Get-ChildItem ..\outside\*.rs""#,
        r#"powershell -NoProfile -Command "Get-Content ../outside.txt""#,
        r#"pwsh -NoProfile -Command "[System.IO.File]::ReadAllText('../outside.txt')""#,
    ] {
        let before = f.asks();
        let reason = denied(f.bash(outside).await);
        assert!(
            reason.contains("'external_directory_read'"),
            "{outside}: {reason}"
        );
        assert_eq!(f.asks(), before + 1, "{outside}");
    }

    let f_deny_path = Fixture::new(Some(json!([allow(), rule("path", "*.env", "deny")])));
    for command in [
        r#"pwsh -NoProfile -Command "Get-Content .env""#,
        r#"pwsh -NoProfile -Command "Get-Content .\.env""#,
        r#"powershell -NoProfile -Command "Get-Content .env""#,
    ] {
        let reason = denied(f_deny_path.bash(command).await);
        assert!(
            reason.contains("Denied by policy") && reason.contains("'path_read'"),
            "{command}: {reason}"
        );
    }
    assert_eq!(f_deny_path.asks(), 0);

    let f_deny_ps = Fixture::new(Some(json!([rule("bash", "powershell *", "deny")])));
    let reason = denied(
        f_deny_ps
            .bash(r#"powershell -NoProfile -Command "Get-Content README.md""#)
            .await,
    );
    assert!(reason.contains("Denied by policy"), "{reason}");
    assert_eq!(f_deny_ps.asks(), 0);

    let mut f_invalid = Fixture::new(None);
    let module = PermissionsModule::with_requester(
        f_invalid.cwd.clone(),
        f_invalid.home.clone(),
        f_invalid.prompter.clone(),
    );
    let mut config = ModuleConfig::default();
    config.permissions.project_invalid = true;
    f_invalid.registry = Registry::from_modules(&[&module], &config).unwrap();
    for command in [
        r#"pwsh -NoProfile -Command "Get-Content README.md""#,
        r#"powershell -NoProfile -Command "Get-Content README.md""#,
    ] {
        let before = f_invalid.asks();
        denied(f_invalid.bash(command).await);
        assert_eq!(f_invalid.asks(), before + 1, "{command}");
    }
}

#[tokio::test]
async fn powershell_dangerous_syntax_and_bypasses_fail_closed() {
    let f = Fixture::new(None);
    for command in [
        r#"pwsh -NoProfile -Command "Get-Content Env:PATH""#,
        r#"pwsh -NoProfile -Command "Get-ChildItem Env:""#,
        r#"pwsh -NoProfile -Command "Get-ChildItem HKLM:\SOFTWARE""#,
        r#"pwsh -NoProfile -Command "Get-Item HKCU:\Software""#,
        r#"pwsh -NoProfile -Command "Get-ChildItem Cert:\CurrentUser\My""#,
        r#"pwsh -NoProfile -Command "Get-Item Function:prompt""#,
        r#"pwsh -NoProfile -Command "Get-Item Alias:ls""#,
        r#"pwsh -NoProfile -Command "Get-Item Variable:HOME""#,
        r#"pwsh -NoProfile -Command "Get-ChildItem WSMan:\localhost""#,
        r#"pwsh -NoProfile -Command "Get-Content FileSystem::C:\README.md""#,
        r#"pwsh -NoProfile -Command "Get-Content README.md:secret""#,
        r#"pwsh -NoProfile -Command "Get-Content C:relative.txt""#,
        r#"pwsh -NoProfile -Command "Get-Content \\host\share\file.txt""#,
        r#"pwsh -NoProfile -Command "Get-Content //host/share/file.txt""#,
        r#"pwsh -NoProfile -Command "Get-ChildItem \\server\share""#,
        r#"pwsh -NoProfile -Command "Get-Content @params""#,
        r#"pwsh -NoProfile -Command "Get-ChildItem @args""#,
        r#"pwsh -NoProfile -Command 'Get-ChildItem | Where-Object { $_.Length -gt 0 }'"#,
        r#"pwsh -NoProfile -Command 'Get-ChildItem | ForEach-Object { $_.Name }'"#,
        r#"pwsh -NoProfile -Command 'Get-ChildItem | ? { $_.Name -like "*.rs" }'"#,
        r#"pwsh -NoProfile -Command 'Get-ChildItem | % { $_.FullName }'"#,
        r#"pwsh -NoProfile -Command "Get-ChildItem | where Name -eq foo""#,
        r#"pwsh -NoProfile -Command "Get-ChildItem | foreach Name""#,
        r#"pwsh -NoProfile -Command "& Get-Content README.md""#,
        r#"pwsh -NoProfile -Command ". .\script.ps1""#,
        r#"pwsh -NoProfile -Command 'Get-Content $(echo README.md)'"#,
        r#"pwsh -NoProfile -Command "Get-Content @(README.md)""#,
        r#"pwsh -NoProfile -Command 'Get-Content $path'"#,
        r#"pwsh -NoProfile -Command 'Get-Content "$path"'"#,
        r#"pwsh -NoProfile -Command 'Invoke-Expression "Get-Location"'"#,
        r#"pwsh -NoProfile -Command 'iex "Get-Location"'"#,
        r#"pwsh -NoProfile -Command "Invoke-Command -ScriptBlock { Get-Location }""#,
        r#"pwsh -NoProfile -Command "icm { Get-Location }""#,
        r#"pwsh -NoProfile -Command "Start-Process notepad""#,
        r#"pwsh -NoProfile -Command "saps notepad""#,
        r#"pwsh -NoProfile -Command "Get-Content *.env""#,
        r#"pwsh -NoProfile -Command "Get-Content -Path foo*""#,
        r#"pwsh -NoProfile -Command "Get-Content -Path:*.env""#,
        r#"pwsh -NoProfile -Command "Get-Content ?.env""#,
        r#"pwsh -NoProfile -Command "Get-Content [a-z].env""#,
        r#"pwsh -NoProfile -Command "Select-String secret *""#,
        r#"pwsh -NoProfile -Command "Select-String -Pattern secret -Path *.env""#,
        r#"pwsh -NoProfile -Command "cat *.env""#,
        r#"pwsh -NoProfile -Command "Get-Content 'README.md""#,
        r#"pwsh -NoProfile -Command 'Get-Content "README.md'"#,
        r#"pwsh -NoProfile -Command 'Get-Content `README.md'"#,
        r#"pwsh -NoProfile -Command 'G`et-Content README.md'"#,
        r#"pwsh -NoProfile -Command 'Get-Content "a`nb"'"#,
        r#"pwsh -NoProfile -Command "Get-Help -Online""#,
        r#"pwsh -NoProfile -Command "Get-Help -Onl""#,
        "pwsh -NoProfile -Command 'Get-Help \u{2013}Online'",
        r#"pwsh -NoProfile -Command "Get-Content -Wait README.md""#,
        r#"pwsh -NoProfile -Command "Get-Content -Stream secret README.md""#,
        r#"pwsh -NoProfile -Command "Get-Location -PSDrive Env""#,
        r#"pwsh -NoProfile -Command "rg secret ../outside""#,
        r#"pwsh -NoProfile -Command "git diff --no-index a ../outside""#,
        r#"FOO=1 pwsh -NoProfile -Command "Get-Location""#,
        "powershell -EncodedCommand ZQBjAGgAbwAgAGgAaQA=",
        "powershell -enc ZQBjAGgAbwAgAGgAaQA=",
        "pwsh -e ZQBjAGgAbwAgAGgAaQA=",
        "pwsh -File script.ps1",
        "pwsh -Command -",
        "pwsh -c -",
        r#"pwsh -WorkingDirectory .. -Command "Get-Location""#,
        r#"pwsh -NoExit -Command "Get-Location""#,
        "pwsh",
        r#"pwsh -NoProfile -Command "Get-ChildItem | Remove-Item""#,
        r#"pwsh -NoProfile -Command "Get-Content README.md | Out-File copy.txt""#,
        r#"pwsh -NoProfile -Command "Get-Content README.md | Set-Content copy.txt""#,
        r#"pwsh -NoProfile -Command "Get-Content README.md > copy.txt""#,
        r#"pwsh -NoProfile -Command "Get-Content README.md >> copy.txt""#,
        r#"pwsh -NoProfile -Command "Get-Content README.md 2> err.txt""#,
        r#"pwsh -NoProfile -Command "Get-Content README.md *> all.txt""#,
        r#"powershell -NoProfile -Command "Get-Content README.md" > out.txt"#,
        r#"pwsh -NoProfile -Command "Get-Content README.md; Get-Location""#,
    ] {
        let before = f.asks();
        denied(f.bash(command).await);
        assert!(f.asks() > before, "{command} must require approval");
    }
}

#[tokio::test]
async fn powershell_write_delete_and_redirection_targets_hit_protected_path() {
    let f = Fixture::new(Some(json!([allow()])));
    for safe in [
        r#"pwsh -NoProfile -Command "Get-Content .env""#,
        r#"pwsh -NoProfile -Command "Get-ChildItem .git""#,
        r#"pwsh -NoProfile -Command "Copy-Item .env copy.txt""#,
        r#"pwsh -NoProfile -Command "Copy-Item -Path .\.env -Destination copy.txt""#,
        r#"pwsh -NoProfile -Command "cpi .git\config copy.txt""#,
        r#"powershell -NoProfile -Command "Get-Content .env""#,
        "printf '%s' 'Remove-Item .env is just text'",
    ] {
        assert_eq!(f.bash(safe).await, BeforeToolCall::Allow, "{safe}");
    }
    assert_eq!(f.asks(), 0);

    for command in [
        r#"pwsh -Command "Remove-Item .env""#,
        r#"pwsh -Command "Remove-Item -Path .\.env -Force""#,
        r#"pwsh -Command "Remove-Item -LiteralPath '.git\config'""#,
        r#"pwsh -Command "ri .env""#,
        r#"pwsh -Command "del .\.env""#,
        r#"pwsh -Command "rd .git""#,
        r#"pwsh -Command "erase .env""#,
        r#"pwsh -Command "Copy-Item a.txt .git/config""#,
        r#"pwsh -Command "Copy-Item a.txt .git\config""#,
        r#"pwsh -Command "Copy-Item -Path a.txt -Destination '.git\config'""#,
        r#"pwsh -Command "cpi a.txt .env""#,
        r#"pwsh -Command "Move-Item a.txt .tiechui/config.toml""#,
        r#"pwsh -Command "Move-Item a.txt .tiechui\config.toml""#,
        r#"pwsh -Command "Move-Item .env backup.txt""#,
        r#"pwsh -Command "mi .env backup.txt""#,
        r#"pwsh -Command "Set-Content -Path .env -Value x""#,
        r#"pwsh -Command 'Set-Content .git/config "x"'"#,
        r#"pwsh -Command "Set-Content -Path:.\.env -Value x""#,
        r#"pwsh -Command "sc .env x""#,
        r#"pwsh -Command 'Add-Content .env "KEY=1"'"#,
        r#"pwsh -Command 'ac -LiteralPath .\.env -Value "KEY=1"'"#,
        r#"pwsh -Command "Out-File .bashrc""#,
        r#"pwsh -Command "Get-Content a.txt | Out-File -FilePath .bashrc""#,
        r#"pwsh -Command "New-Item -Path .env -ItemType File""#,
        r#"pwsh -Command "New-Item -Path .git -Name hook -ItemType File""#,
        r#"pwsh -Command "ni .env""#,
        r#"pwsh -Command "Clear-Content .env""#,
        r#"pwsh -Command "clc .\.env""#,
        r#"pwsh -Command "Rename-Item -Path a.txt -NewName .env""#,
        r#"pwsh -Command "Rename-Item -Path .env -NewName a.txt""#,
        r#"pwsh -Command "rni a.txt .env""#,
        r#"pwsh -Command "echo hi > .env""#,
        r#"pwsh -NoProfile -Command "Remove-Item .\.env""#,
        r#"powershell -NoProfile -Command "Copy-Item a.txt .git\config""#,
        r#"pwsh -Command "rm .env""#,
        r#"pwsh -Command "Write-Output hi >> .env""#,
        r#"pwsh -Command "Write-Output hi 2> .env""#,
        r#"pwsh -Command "Write-Output hi *> .env""#,
        r#"pwsh -Command "Write-Output hi 1>> .\.env""#,
        r#"pwsh -NoProfile -Command 'Get-Content a | ForEach-Object { $_ } > .env'"#,
        r#"pwsh -NoProfile -Command 'Get-Content a | ForEach-Object { Remove-Item .\.env }'"#,
        r#"pwsh -Command 'Get-Content a; Set-Content .git\config "x"'"#,
        r#"pwsh -Command "Set-Location .git; Remove-Item config""#,
        r#"pwsh -Command 'Set-Content "C:\Users\alice\.env" "x"'"#,
        r#"pwsh -Command "Remove-Item a.txt, .env""#,
        "pwsh -Command 'Remove-Item \u{2013}Path .\\.env'",
        "pwsh -Command 'Get-Content \u{201C}a\u{201D}; Remove-Item .env'",
        r"echo hi > .\.env",
        r#"env -C .git pwsh -Command "Remove-Item config""#,
        r#"bash -c 'pwsh -Command "Remove-Item .env"'"#,
    ] {
        let f = Fixture::new(Some(json!([allow()])));
        let reason = denied(f.bash(command).await);
        assert!(reason.contains("'protected_path'"), "{command}: {reason}");
        assert_eq!(f.asks(), 1, "{command}");
    }

    let f_deny_inner = Fixture::new(Some(json!([
        allow(),
        rule("bash", "Remove-Item *", "deny")
    ])));
    let reason = denied(
        f_deny_inner
            .bash(r#"pwsh -Command "Remove-Item .env""#)
            .await,
    );
    assert!(reason.contains("Denied by policy"), "{reason}");
    assert_eq!(f_deny_inner.asks(), 0);

    let f_default = Fixture::new(None);
    let reason = denied(
        f_default
            .bash(r#"pwsh -Command 'Get-Content a | ForEach-Object { $_ } > .env'"#)
            .await,
    );
    assert!(reason.contains("'protected_path'"), "{reason}");
    assert_eq!(f_default.asks(), 1);

    let f_unresolved = Fixture::new(Some(json!([allow()])));
    denied(
        f_unresolved
            .bash(r#"pwsh -Command 'Get-Content a > $out'"#)
            .await,
    );
    assert_eq!(f_unresolved.asks(), 1);
    assert_eq!(
        f_unresolved.prompter.requests.lock().unwrap()[0]
            .matched_pattern
            .as_deref(),
        Some("<unresolved-write-redirect>")
    );
}

#[tokio::test]
async fn powershell_dotnet_read_all_text_requires_clean_syntax() {
    let f = Fixture::new(None);
    for safe in [
        r#"pwsh -NoProfile -Command "[System.IO.File]::ReadAllText('README.md')""#,
        r#"powershell -NoProfile -Command "[IO.File]::ReadAllText('README.md')""#,
    ] {
        assert_eq!(f.bash(safe).await, BeforeToolCall::Allow, "{safe}");
    }
    assert_eq!(f.asks(), 0);

    for unsafe_cmd in [
        "[System.IO.File]::ReadAllText('README.md')",
        r#"pwsh -NoProfile -Command "([System.IO.File]::ReadAllText('README.md'))""#,
        r#"pwsh -NoProfile -Command "& [System.IO.File]::ReadAllText('README.md')""#,
        r#"pwsh -NoProfile -Command "[System.IO.File]::ReadAllText('README.md') ;""#,
    ] {
        let before = f.asks();
        denied(f.bash(unsafe_cmd).await);
        assert!(f.asks() > before, "{unsafe_cmd} must require approval");
    }
}

#[tokio::test]
async fn powershell_mixed_with_posix_wrappers_and_mutators_hits_protected_path() {
    let f_safe = Fixture::new(Some(json!([allow()])));
    for safe in [
        r#"pwsh -NoProfile -Command "Copy-Item .env copy.txt""#,
        r#"pwsh -NoProfile -Command "Get-Content .env""#,
    ] {
        assert_eq!(f_safe.bash(safe).await, BeforeToolCall::Allow, "{safe}");
    }
    assert_eq!(f_safe.asks(), 0);

    let f_default = Fixture::new(None);
    denied(
        f_default
            .bash(r#"pwsh -NoProfile -Command "Get-Content a; Get-Location""#)
            .await,
    );
    assert_eq!(f_default.asks(), 1);

    for command in [
        r#"pwsh -Command "sh -c 'rm .env'; Get-Location""#,
        r#"pwsh -Command "Get-Content README.md; touch .env""#,
        r#"pwsh -Command "Get-Content README.md && sed -i 's/a/b/' .env""#,
        r#"pwsh -Command "Get-Content README.md; chmod 777 .git/config""#,
        r#"pwsh -Command "touch .env""#,
        r#"pwsh -Command "sh -c 'rm .env'""#,
        r#"pwsh -WorkingDirectory .git -Command "touch config""#,
        r#"pwsh -Command "Get-Location; pwsh -Command 'touch .env'""#,
        r#"pwsh -Command "env -C .git rm config""#,
        r#"pwsh -Command "env -C .git pwsh -Command 'Remove-Item config'""#,
    ] {
        let f = Fixture::new(Some(json!([allow()])));
        let reason = denied(f.bash(command).await);
        assert!(reason.contains("'protected_path'"), "{command}: {reason}");
        assert_eq!(f.asks(), 1, "{command}");
    }
}

#[tokio::test]
async fn powershell_content_readers_reject_filter_include_and_exclude_flags() {
    let f = Fixture::new(None);
    for command in [
        r#"pwsh -NoProfile -Command "Get-Content -Path . -Include *.env""#,
        r#"pwsh -NoProfile -Command "Get-Content -Path . -Filter *.env""#,
        r#"pwsh -NoProfile -Command "Get-Content -Path . -Exclude *.txt""#,
        r#"pwsh -NoProfile -Command "Select-String -Pattern KEY -Path . -Include *.env""#,
        r#"pwsh -NoProfile -Command "Select-String -Pattern KEY -Path . -Exclude *.txt""#,
    ] {
        let before = f.asks();
        denied(f.bash(command).await);
        assert!(f.asks() > before, "{command} must require approval");
    }
}

#[tokio::test]
async fn powershell_git_fast_pass_blocks_external_paths_and_repo_override_flags() {
    let f = Fixture::new(None);
    for safe in [
        r#"pwsh -NoProfile -Command "git status""#,
        r#"pwsh -NoProfile -Command "git log --oneline -5""#,
        r#"pwsh -NoProfile -Command "git diff HEAD~1""#,
        r#"pwsh -NoProfile -Command "git log main..HEAD""#,
        r#"pwsh -NoProfile -Command "git diff -- src/lib.rs""#,
    ] {
        assert_eq!(f.bash(safe).await, BeforeToolCall::Allow, "{safe}");
    }
    assert_eq!(f.asks(), 0);

    for unsafe_cmd in [
        r#"pwsh -NoProfile -Command "git -C /etc status""#,
        r#"pwsh -NoProfile -Command "git -C/etc status""#,
        r#"pwsh -NoProfile -Command "git --git-dir=/tmp/.git status""#,
        r#"pwsh -NoProfile -Command "git --work-tree=/tmp status""#,
        r#"pwsh -NoProfile -Command "git diff --no-ind a.txt b.txt""#,
        r#"pwsh -NoProfile -Command "git log ../secret.txt""#,
        r#"pwsh -NoProfile -Command "git log /etc/passwd""#,
        r#"pwsh -NoProfile -Command "git log ~/secret.txt""#,
        r#"pwsh -NoProfile -Command "git log C:\secret.txt""#,
        r#"pwsh -NoProfile -Command "git config --list --file=/etc/gitconfig""#,
        r#"pwsh -NoProfile -Command "git config --list -f/etc/gitconfig""#,
    ] {
        let before = f.asks();
        denied(f.bash(unsafe_cmd).await);
        assert!(f.asks() > before, "{unsafe_cmd} must require approval");
    }
}

#[tokio::test]
async fn powershell_bash_obfuscated_wrappers_never_bypass_path_or_protected_gates() {
    let f = Fixture::new(None);
    for command in [
        r"G\et-Content ../outside.txt",
        "c=Get-Content; $c ../outside.txt",
        "c=Select-String; $c foo ../outside.txt",
        r"G\et-Content README.md",
        "c=Get-Content; $c README.md",
        r#"c=pwsh; $c -Command "Get-Location""#,
        r#"p\wsh -Command "Get-Location""#,
    ] {
        let before = f.asks();
        denied(f.bash(command).await);
        assert!(f.asks() > before, "{command} must require approval");
    }

    for rules_cfg in [
        json!([rule("path_read", "*.env", "deny")]),
        json!([allow(), rule("path_read", "*.env", "deny")]),
    ] {
        let f_deny = Fixture::new(Some(rules_cfg));
        for command in [
            r#"p\wsh -Command "Get-Content .env""#,
            r#"c=pwsh; $c -Command "Get-Content .env""#,
        ] {
            let reason = denied(f_deny.bash(command).await);
            assert!(
                reason.contains("Denied by policy") && reason.contains("'path_read'"),
                "{command}: {reason}"
            );
        }
        assert_eq!(f_deny.asks(), 0);
    }

    for command in [
        r#"p\wsh -Command "Remove-Item .env""#,
        r#"c=pwsh; $c -Command "Remove-Item .env""#,
        r#"echo ok; c=pwsh; $c -Command "Remove-Item .env""#,
    ] {
        let f_allow = Fixture::new(Some(json!([allow()])));
        let reason = denied(f_allow.bash(command).await);
        assert!(reason.contains("'protected_path'"), "{command}: {reason}");
        assert_eq!(f_allow.asks(), 1, "{command}");
    }
}

#[tokio::test]
async fn powershell_wrapper_concatenated_bash_quotes_extract_write_targets() {
    for command in [
        r#"pwsh -Command "echo"' ; Remove-Item .env; '"x""#,
        r#"pwsh -Command "echo"' ; touch .env; '"x""#,
        r#"pwsh -Command "echo $x"' ; Remove-Item .env; '"y""#,
        r#"pwsh -NoProfile -Command "Remove-Item .\.env""#,
        r#"pwsh -NoProfile -Command "Copy-Item a.txt .git\config""#,
    ] {
        let f = Fixture::new(Some(json!([allow()])));
        let reason = denied(f.bash(command).await);
        assert!(reason.contains("'protected_path'"), "{command}: {reason}");
        assert_eq!(f.asks(), 1, "{command}");
    }
}

#[tokio::test]
async fn powershell_wrapper_unknown_flags_abbreviated_and_inline_command_extract_targets() {
    for command in [
        r#"pwsh -SettingsFile foo.json -Command "Remove-Item .env""#,
        r#"powershell -Version 5.1 -Command "Remove-Item .env""#,
        r#"pwsh -Comm "Remove-Item .env""#,
        r#"pwsh -Co "Remove-Item .env""#,
        r#"pwsh -Com "Remove-Item .env""#,
        r#"pwsh -Command:"Remove-Item .env""#,
        r#"pwsh -c:"Remove-Item .env""#,
    ] {
        let f = Fixture::new(Some(json!([allow()])));
        let reason = denied(f.bash(command).await);
        assert!(reason.contains("'protected_path'"), "{command}: {reason}");
        assert_eq!(f.asks(), 1, "{command}");
    }

    let f_default = Fixture::new(None);
    for command in [
        r#"pwsh -Comm "Get-Location""#,
        r#"pwsh -Command:"Get-Location""#,
        r#"pwsh -c:"Get-Location""#,
    ] {
        let before = f_default.asks();
        denied(f_default.bash(command).await);
        assert!(f_default.asks() > before, "{command} must require approval");
    }
}

#[tokio::test]
async fn powershell_partially_quoted_and_abbreviated_flags_enforced() {
    let f_default = Fixture::new(None);
    for command in [
        r#"pwsh -NoProfile -Command 'Get-Content -Wa"it" README.md'"#,
        r#"pwsh -NoProfile -Command 'Get-Help -Onl"ine"'"#,
        r#"pwsh -NoProfile -Command "Get-Help '-Online'""#,
        r#"pwsh -NoProfile -Command 'Get-Content -Inc"lude" .env README.md'"#,
    ] {
        let before = f_default.asks();
        denied(f_default.bash(command).await);
        assert!(f_default.asks() > before, "{command} must require approval");
    }

    let f_safe = Fixture::new(Some(json!([allow()])));
    assert_eq!(
        f_safe
            .bash(r#"pwsh -NoProfile -Command "Copy-Item .env copy.txt""#)
            .await,
        BeforeToolCall::Allow
    );
    assert_eq!(f_safe.asks(), 0);

    for command in [
        r#"pwsh -Command 'Copy-Item -Dest"ination" .git/config -Pa"th" a.txt'"#,
        r#"pwsh -Command "Copy-Item -De .git/config a.txt""#,
        r#"pwsh -Command 'Set-Content -Val"ue" x -Pa"th" .env'"#,
        r#"pwsh -Command "Set-Content -Val x .env""#,
        r#"pwsh -Command "Out-File -Enc utf8 .env""#,
        r#"pwsh -Command 'New-Item -Na"me" .env -ItemType File'"#,
        r#"pwsh -Command "New-Item -Na .env -It File""#,
    ] {
        let f = Fixture::new(Some(json!([allow()])));
        let reason = denied(f.bash(command).await);
        assert!(reason.contains("'protected_path'"), "{command}: {reason}");
        assert_eq!(f.asks(), 1, "{command}");
    }
}

#[tokio::test]
async fn powershell_short_read_aliases_do_not_fast_pass_in_posix_bash() {
    let f = Fixture::new(None);
    for command in [
        "sls remove README.md",
        "gcm erase",
        "gc README.md",
        "gi README.md",
        "gl",
        "rvpa README.md",
        "gci",
        "gm",
        "ft",
        "fl",
    ] {
        let before = f.asks();
        denied(f.bash(command).await);
        assert!(f.asks() > before, "{command} must require approval");
    }
}

#[tokio::test]
async fn powershell_set_location_propagates_cwd_to_posix_and_nested_wrappers() {
    for command in [
        r#"pwsh -Command "Set-Location .git; touch config""#,
        r#"pwsh -Command "Set-Location -Path .git; touch config""#,
        r#"pwsh -Command "Set-Location .\.git; touch config""#,
        r#"pwsh -Command "sl .git; touch config""#,
        r#"pwsh -Command "Push-Location .git; touch config""#,
        r#"pwsh -Command "chdir .git; touch config""#,
        r#"pwsh -Command "Set-Location .git; pwsh -Command 'touch config'""#,
    ] {
        let f = Fixture::new(Some(json!([allow()])));
        let reason = denied(f.bash(command).await);
        assert!(reason.contains("'protected_path'"), "{command}: {reason}");
        assert_eq!(f.asks(), 1, "{command}");
    }
}

#[tokio::test]
async fn bash_never_fast_passes_bare_powershell_or_skips_outer_bash_ast() {
    let f = Fixture::new(None);
    for bare in [
        "Get-Content README.md",
        "Get-Location",
        "Write-Output hello",
        "[System.IO.File]::ReadAllText('README.md')",
        "Write-Output \u{2018}$(echo pwned)\u{2019}",
        "env Write-Output \u{2018}$(echo pwned)\u{2019}",
        "pwsh -NoProfile -Command \"Write-Output \u{2018}$(echo pwned)\u{2019}\"",
    ] {
        let before = f.asks();
        denied(f.bash(bare).await);
        assert!(f.asks() > before, "{bare} must not fast-pass");
    }

    for nested_sub in [
        "Write-Output \u{2018}$(touch .env)\u{2019}",
        "env Write-Output \u{2018}$(touch .env)\u{2019}",
        "pwsh -NoProfile -Command \"Write-Output \u{2018}$(touch .env)\u{2019}\"",
    ] {
        let f_allow = Fixture::new(Some(json!([allow()])));
        let reason = denied(f_allow.bash(nested_sub).await);
        assert!(
            reason.contains("'protected_path'"),
            "{nested_sub}: {reason}"
        );
        assert_eq!(f_allow.asks(), 1, "{nested_sub}");
    }
}

#[tokio::test]
async fn powershell_and_git_fast_pass_rejects_path_qualified_executables() {
    let f = Fixture::new(None);
    for command in [
        r#"./pwsh -NoProfile -Command "Get-Location""#,
        r#"./pwsh.exe -NoProfile -Command "Get-Location""#,
        r#".\pwsh.exe -NoProfile -Command "Get-Location""#,
        r#"/tmp/pwsh -NoProfile -Command "Get-Location""#,
        r#"C:\tmp\pwsh.exe -NoProfile -Command "Get-Location""#,
        r#"pwsh -NoProfile -Command "./git status""#,
        r#"pwsh -NoProfile -Command "./git.exe status""#,
        r#"pwsh -NoProfile -Command ".\git.exe status""#,
        r#"pwsh -NoProfile -Command "/tmp/git status""#,
        r#"pwsh -NoProfile -Command "C:\tmp\git.exe status""#,
    ] {
        let before = f.asks();
        denied(f.bash(command).await);
        assert!(f.asks() > before, "{command} must require approval");
    }

    let f_allow = Fixture::new(Some(json!([allow()])));
    let reason = denied(
        f_allow
            .bash(r#"./pwsh.exe -Command "Remove-Item .env""#)
            .await,
    );
    assert!(reason.contains("'protected_path'"), "{reason}");
    assert_eq!(f_allow.asks(), 1);
}

#[tokio::test]
async fn powershell_pipeline_fileinfo_and_recursive_listing_cannot_bypass_path_read() {
    let f = Fixture::new(Some(json!([rule("path_read", "secret.txt", "deny")])));
    std::fs::write(f.cwd.join("secret.txt"), "top-secret\n").unwrap();
    std::fs::create_dir_all(f.cwd.join("src")).unwrap();

    for unsafe_cmd in [
        r#"pwsh -NoProfile -Command "Get-ChildItem | Select-String top-secret""#,
        r#"pwsh -NoProfile -Command "Get-ChildItem . | Select-String top-secret""#,
        r#"pwsh -NoProfile -Command "Get-Item . | Select-String top-secret""#,
        r#"pwsh -NoProfile -Command "Resolve-Path . | Select-String top-secret""#,
        r#"pwsh -NoProfile -Command "Get-ChildItem | Sort-Object Name | Select-String top-secret""#,
        r#"pwsh -NoProfile -Command "Get-ChildItem | Select-Object -First 5 | Select-String top-secret""#,
        r#"pwsh -NoProfile -Command "Get-ChildItem | Get-Content""#,
        r#"pwsh -NoProfile -Command "Get-ChildItem -Path src -Recurse -File""#,
        r#"pwsh -NoProfile -Command "Get-ChildItem -Path src -r""#,
        r#"pwsh -NoProfile -Command "Get-ChildItem -Path src -FollowSymlink""#,
        r#"pwsh -NoProfile -Command "Get-ChildItem -Path src -Depth 2""#,
        r#"pwsh -NoProfile -Command "Get-ChildItem src\*\*.rs""#,
    ] {
        let before = f.asks();
        denied(f.bash(unsafe_cmd).await);
        assert!(f.asks() > before, "{unsafe_cmd} must require approval");
    }

    let reason = denied(
        f.bash(r#"pwsh -NoProfile -Command "Get-Content secret.txt | Select-String top-secret""#)
            .await,
    );
    assert!(
        reason.contains("Denied by policy") && reason.contains("'path_read'"),
        "{reason}"
    );
}

#[tokio::test]
async fn powershell_module_qualified_and_unmodeled_writes_enforce_gates_under_broad_allow() {
    let f_deny = Fixture::new(Some(json!([
        rule("bash", "*", "allow"),
        rule("path_write", "guarded.txt", "deny"),
    ])));
    for command in [
        r#"pwsh -Command "Microsoft.PowerShell.Management\Remove-Item guarded.txt""#,
        r#"pwsh -Command "Microsoft.PowerShell.Management\Set-Content -Path guarded.txt -Value x""#,
        r#"pwsh -Command "Microsoft.PowerShell.Utility\Out-File -FilePath guarded.txt""#,
    ] {
        let reason = denied(f_deny.bash(command).await);
        assert!(
            reason.contains("Denied by policy") && reason.contains("'path_write'"),
            "{command}: {reason}"
        );
    }
    assert_eq!(f_deny.asks(), 0);

    for command in [
        r#"pwsh -Command "Microsoft.PowerShell.Management\Remove-Item .env""#,
        r#"pwsh -Command "Microsoft.PowerShell.Utility\Out-File .bashrc""#,
        r#"pwsh -Command "Microsoft.PowerShell.Management\Copy-Item a.txt .git/config""#,
    ] {
        let f_prot = Fixture::new(Some(json!([allow()])));
        let reason = denied(f_prot.bash(command).await);
        assert!(reason.contains("'protected_path'"), "{command}: {reason}");
        assert_eq!(f_prot.asks(), 1, "{command}");
    }

    for unresolved in [
        r#"pwsh -Command 'Remove-Item $target'"#,
        r#"pwsh -Command 'Remove-Item a.txt, $target'"#,
        r#"pwsh -Command 'Remove-Item -Path $target'"#,
        r#"pwsh -Command 'Remove-Item \\server\share\guarded.txt'"#,
        r#"pwsh -Command 'Remove-Item FileSystem::guarded.txt'"#,
        r#"pwsh -Command 'Remove-Item @params'"#,
        r#"pwsh -Command 'Set-Content -Path ok.txt -Value x @splat'"#,
        r#"pwsh -Command 'Remove-Item *.txt'"#,
        r#"pwsh -Command 'Get-ChildItem | Remove-Item'"#,
        r#"pwsh -Command 'Get-Item guarded.txt | Set-Content -Value x'"#,
        r#"pwsh -Command 'Write-Output x > \\server\share\guarded.txt'"#,
        r#"pwsh -Command 'Write-Output x > FileSystem::guarded.txt'"#,
    ] {
        let f_guard = Fixture::new(Some(json!([
            rule("bash", "*", "allow"),
            rule("path_write", "guarded.txt", "deny"),
        ])));
        denied(f_guard.bash(unresolved).await);
        assert_eq!(f_guard.asks(), 1, "{unresolved}");
        assert_eq!(
            f_guard.prompter.requests.lock().unwrap()[0]
                .matched_pattern
                .as_deref(),
            Some("<unresolved-write-redirect>"),
            "{unresolved}"
        );
    }
}

#[tokio::test]
async fn powershell_copy_and_move_directory_destination_checks_final_file_and_recurse() {
    let f_deny = Fixture::new(Some(json!([
        rule("bash", "*", "allow"),
        rule("path_write", "dst/report.txt", "deny"),
        rule("path_write", "newdst/report.txt", "deny"),
    ])));
    std::fs::create_dir_all(f_deny.cwd.join("src")).unwrap();
    std::fs::create_dir_all(f_deny.cwd.join("dst")).unwrap();
    std::fs::write(f_deny.cwd.join("src/report.txt"), "hello").unwrap();

    for command in [
        r#"pwsh -Command "Copy-Item src/report.txt dst""#,
        r#"pwsh -Command "Move-Item src/report.txt dst""#,
        r#"pwsh -Command "Copy-Item -Path src/report.txt -Destination dst""#,
        r#"pwsh -Command "Copy-Item src/report.txt newdst/""#,
    ] {
        let reason = denied(f_deny.bash(command).await);
        assert!(
            reason.contains("Denied by policy") && reason.contains("'path_write'"),
            "{command}: {reason}"
        );
    }
    assert_eq!(f_deny.asks(), 0);

    for command in [
        r#"pwsh -Command "Copy-Item src/.env dst""#,
        r#"pwsh -Command "Move-Item src/.env dst""#,
        r#"pwsh -Command "Copy-Item src/.env non_existent_dir/""#,
        r#"pwsh -Command "New-Item -ItemType Directory created_dst; Copy-Item src/.env created_dst""#,
    ] {
        let f_prot = Fixture::new(Some(json!([allow()])));
        std::fs::create_dir_all(f_prot.cwd.join("src")).unwrap();
        std::fs::create_dir_all(f_prot.cwd.join("dst")).unwrap();
        let reason = denied(f_prot.bash(command).await);
        assert!(reason.contains("'protected_path'"), "{command}: {reason}");
        assert_eq!(f_prot.asks(), 1, "{command}");
    }

    for unresolved in [
        r#"pwsh -Command "Copy-Item -Recurse src dst""#,
        r#"pwsh -Command "Get-ChildItem src | Copy-Item -Destination dst""#,
    ] {
        let f_guard = Fixture::new(Some(json!([
            rule("bash", "*", "allow"),
            rule("path_write", "dst/report.txt", "deny"),
        ])));
        std::fs::create_dir_all(f_guard.cwd.join("src")).unwrap();
        std::fs::create_dir_all(f_guard.cwd.join("dst")).unwrap();
        denied(f_guard.bash(unresolved).await);
        assert_eq!(f_guard.asks(), 1, "{unresolved}");
        assert_eq!(
            f_guard.prompter.requests.lock().unwrap()[0]
                .matched_pattern
                .as_deref(),
            Some("<unresolved-write-redirect>"),
            "{unresolved}"
        );
    }
}

#[tokio::test]
async fn directory_stack_and_unknown_cwd_enforce_relative_writes_in_powershell_and_bash() {
    let f_deny = Fixture::new(Some(json!([
        rule("bash", "*", "allow"),
        rule("path_write", "report.txt", "deny"),
    ])));
    std::fs::create_dir_all(f_deny.cwd.join("sub")).unwrap();

    for command in [
        r#"pwsh -Command "Push-Location sub; Pop-Location; Set-Content report.txt x""#,
        r#"pwsh -Command "Push-Location sub; Pop-Location; Remove-Item report.txt""#,
        r#"pwsh -Command "Push-Location sub; Pop-Location; touch report.txt""#,
        "pushd sub; popd; rm report.txt",
        r#"pushd sub; popd; pwsh -Command "Remove-Item report.txt""#,
    ] {
        let reason = denied(f_deny.bash(command).await);
        assert!(
            reason.contains("Denied by policy") && reason.contains("'path_write'"),
            "{command}: {reason}"
        );
    }
    assert_eq!(f_deny.asks(), 0);

    for unknown_cwd_cmd in [
        r#"pwsh -Command 'Push-Location $dir; Remove-Item report.txt'"#,
        r#"pwsh -Command "Set-Location Env:; Remove-Item report.txt""#,
        r#"pwsh -Command "Push-Location -StackName s sub; Remove-Item report.txt""#,
        r#"pwsh -Command "Pop-Location; Remove-Item report.txt""#,
        r#"pwsh -Command 'if ($x) { Set-Location sub }; Remove-Item report.txt'"#,
        r#"pwsh -Command "false || Set-Location sub; Remove-Item report.txt""#,
        r#"pwsh -WorkingDirectory "$dir" -Command "Remove-Item report.txt""#,
        r#"pwsh -WorkingDirectory Env: -Command "Remove-Item report.txt""#,
        r#"cd "$DIR"; rm report.txt"#,
        "popd; rm report.txt",
        "if true; then cd sub; fi; rm report.txt",
    ] {
        let f_guard = Fixture::new(Some(json!([
            rule("bash", "*", "allow"),
            rule("path_write", "report.txt", "deny"),
        ])));
        denied(f_guard.bash(unknown_cwd_cmd).await);
        assert_eq!(f_guard.asks(), 1, "{unknown_cwd_cmd}");
        assert_eq!(
            f_guard.prompter.requests.lock().unwrap()[0]
                .matched_pattern
                .as_deref(),
            Some("<unresolved-write-redirect>"),
            "{unknown_cwd_cmd}"
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn powershell_git_read_only_enforces_path_read_symlinks_and_config_scopes() {
    let f_deny = Fixture::new(Some(json!([rule("path_read", "secret.cfg", "deny"),])));
    std::fs::write(f_deny.cwd.join("secret.cfg"), "[user]\n\tname = alice\n").unwrap();
    for command in [
        r#"pwsh -NoProfile -Command "git config --list -f secret.cfg""#,
        r#"pwsh -NoProfile -Command "git config --list --file=secret.cfg""#,
        r#"pwsh -NoProfile -Command "git config --list --file secret.cfg""#,
        "git config --list -f secret.cfg",
    ] {
        let reason = denied(f_deny.bash(command).await);
        assert!(
            reason.contains("Denied by policy") && reason.contains("'path_read'"),
            "{command}: {reason}"
        );
    }
    assert_eq!(f_deny.asks(), 0);

    let f_link = Fixture::new(None);
    let outside = tempfile::tempdir().unwrap();
    let outside_cfg = outside.path().join("ext.cfg");
    std::fs::write(&outside_cfg, "[user]\n\tname = ext\n").unwrap();
    std::os::unix::fs::symlink(&outside_cfg, f_link.cwd.join("link.cfg")).unwrap();
    for command in [
        r#"pwsh -NoProfile -Command "git config --list -f link.cfg""#,
        r#"pwsh -NoProfile -Command "git diff -- link.cfg""#,
        r#"pwsh -NoProfile -Command "git blame link.cfg""#,
        r#"pwsh -NoProfile -Command "git grep name link.cfg""#,
    ] {
        let before = f_link.asks();
        let reason = denied(f_link.bash(command).await);
        assert!(
            reason.contains("'external_directory_read'"),
            "{command}: {reason}"
        );
        assert_eq!(f_link.asks(), before + 1, "{command}");
    }

    for scope_cmd in [
        r#"pwsh -NoProfile -Command "git config --list""#,
        r#"pwsh -NoProfile -Command "git config --get user.name""#,
        "git config --list",
        "git config --get user.name",
        r#"pwsh -NoProfile -Command "git config --list --global""#,
        r#"pwsh -NoProfile -Command "git config --list --system""#,
        r#"pwsh -NoProfile -Command "git config --list --worktree""#,
        r#"pwsh -NoProfile -Command "git config --list --blob HEAD:.gitmodules""#,
        r#"pwsh -NoProfile -Command "git grep -f link.cfg name""#,
    ] {
        let before = f_link.asks();
        denied(f_link.bash(scope_cmd).await);
        assert!(f_link.asks() > before, "{scope_cmd} must require approval");
    }

    let f_local_deny = Fixture::new(Some(json!([rule("path_read", ".git/config", "deny")])));
    std::fs::create_dir_all(f_local_deny.cwd.join(".git")).unwrap();
    std::fs::write(f_local_deny.cwd.join(".git/config"), "[core]\n").unwrap();
    for local_cmd in [
        "git config --local --list",
        r#"pwsh -NoProfile -Command "git config --local --list""#,
    ] {
        let reason = denied(f_local_deny.bash(local_cmd).await);
        assert!(
            reason.contains("Denied by policy") && reason.contains("'path_read'"),
            "{local_cmd}: {reason}"
        );
    }
    assert_eq!(f_local_deny.asks(), 0);
}

#[tokio::test]
async fn broad_bash_allow_still_gates_unresolved_reads_and_file_object_property_access() {
    for command in [
        r#"pwsh -NoProfile -Command "Get-ChildItem | Select-String top-secret""#,
        r#"pwsh -NoProfile -Command "Get-ChildItem | Select-Object -First 5 | Select-String top-secret""#,
        r#"pwsh -NoProfile -Command "Get-ChildItem | Get-Content""#,
        r#"pwsh -NoProfile -Command "Get-ChildItem -Recurse""#,
        r#"pwsh -NoProfile -Command "Get-ChildItem | Select-Object VersionInfo""#,
        r#"pwsh -NoProfile -Command "Get-ChildItem | Select-Object -Property VersionInfo""#,
        r#"pwsh -NoProfile -Command "Get-ChildItem | Select-Object -ExpandProperty VersionInfo""#,
        r#"pwsh -NoProfile -Command "Get-ChildItem | Select-Object -ExcludeProperty Name""#,
        r#"pwsh -NoProfile -Command "Get-ChildItem | Select-Object -First 5 | Select-Object VersionInfo""#,
        r#"pwsh -NoProfile -Command "Get-ChildItem | Format-List""#,
        r#"pwsh -NoProfile -Command "Get-ChildItem | Format-Table VersionInfo""#,
        r#"pwsh -NoProfile -Command 'Set-Location $dir; Get-Content secret.txt'"#,
        r#"cd "$DIR"; cat secret.txt"#,
        r#"pwsh -NoProfile -Command "git config --list""#,
        "git config --list",
        "pwsh -NoProfile -Command \"[System.IO.File]::ReadAllText('README.md\u{2019} + \u{2018}secret.txt')\"",
        "pwsh -NoProfile -Command \"[System.IO.File]::ReadAllText(\u{2018}secret.txt\u{2019})\"",
        "pwsh -NoProfile -Command \"[System.IO.File]::ReadAllText(\u{201C}secret.txt\u{201D})\"",
    ] {
        let f = Fixture::new(Some(json!([
            rule("bash", "*", "allow"),
            rule("path_read", "secret.txt", "deny"),
        ])));
        denied(f.bash(command).await);
        assert_eq!(f.asks(), 1, "{command} must ask despite broad bash allow");
        assert_eq!(
            f.prompter.requests.lock().unwrap()[0]
                .matched_pattern
                .as_deref(),
            Some("<unresolved-read-path>"),
            "{command}"
        );
    }

    let f_default = Fixture::new(None);
    for command in [
        r#"pwsh -NoProfile -Command "Get-ChildItem | Select-Object VersionInfo""#,
        r#"pwsh -NoProfile -Command "Get-ChildItem | Select-Object -First 5 | Select-Object VersionInfo""#,
        r#"pwsh -NoProfile -Command "Get-ChildItem | Format-List""#,
        "pwsh -NoProfile -Command \"[System.IO.File]::ReadAllText('README.md\u{2019} + \u{2018}.env')\"",
        "pwsh -NoProfile -Command \"[System.IO.File]::ReadAllText(\u{201F}README.md\u{201F})\"",
    ] {
        let before = f_default.asks();
        denied(f_default.bash(command).await);
        assert!(f_default.asks() > before, "{command} must require approval");
    }

    let f_safe = Fixture::new(None);
    std::fs::create_dir(f_safe.cwd.join("src")).unwrap();
    assert_eq!(
        f_safe
            .bash(r#"pwsh -NoProfile -Command "Get-ChildItem src | Sort-Object Name | Select-Object -First 5 Name""#)
            .await,
        BeforeToolCall::Allow
    );
    assert_eq!(f_safe.asks(), 0);
}

#[tokio::test]
async fn path_mutation_in_prior_statements_disables_read_only_fast_pass() {
    let f = Fixture::new(None);
    for command in [
        r#"PATH=/tmp/evil:$PATH; pwsh -NoProfile -Command "Get-Content README.md""#,
        r#"export PATH=/tmp/evil:$PATH; pwsh -NoProfile -Command "Get-Location""#,
        r#"declare -x PATH=/tmp/evil; git status"#,
        r#"env PATH=/tmp/evil pwsh -NoProfile -Command "Get-Content README.md""#,
        r#"env -i pwsh -NoProfile -Command "Get-Location""#,
        r#"env -u PATH pwsh -NoProfile -Command "Get-Location""#,
        r#"unset PATH; cat README.md"#,
        r#"printf -v PATH /tmp/evil; pwsh -NoProfile -Command "Get-Location""#,
        r#"pwsh -NoProfile -Command '$env:PATH = "/tmp/evil"; git status'"#,
        r#"pwsh -NoProfile -Command "Set-Item Env:PATH /tmp/evil; git status""#,
    ] {
        let before = f.asks();
        denied(f.bash(command).await);
        assert!(
            f.asks() > before,
            "{command} must not fast-pass after PATH change"
        );
    }
}

#[tokio::test]
async fn powershell_common_and_unknown_flags_and_renamed_dirs_and_missing_chdir_enforce_gates() {
    // Common parameters like -InformationVariable/-iv/-ProgressAction must not shift positional write target.
    for command in [
        r#"pwsh -NoProfile -Command "Set-Content -InformationVariable iv .env secret""#,
        r#"pwsh -NoProfile -Command "Set-Content -iv iv .env secret""#,
        r#"pwsh -NoProfile -Command "Set-Content -ProgressAction SilentlyContinue .env secret""#,
        r#"pwsh -NoProfile -Command "Remove-Item -Verbose -Confirm:\$false .env""#,
    ] {
        let f = Fixture::new(Some(json!([allow()])));
        let reason = denied(f.bash(command).await);
        assert!(reason.contains("'protected_path'"), "{command}: {reason}");
        assert_eq!(f.asks(), 1, "{command}");
    }

    // Unknown flags on write cmdlets must fail closed via unresolved_write even under broad bash allow.
    let f_unknown_flag = Fixture::new(Some(json!([
        rule("bash", "*", "allow"),
        rule("path_write", "secret.txt", "deny"),
    ])));
    denied(
        f_unknown_flag
            .bash(r#"pwsh -NoProfile -Command "Set-Content -FutureParam foo secret.txt val""#)
            .await,
    );
    assert_eq!(f_unknown_flag.asks(), 1);
    assert_eq!(
        f_unknown_flag.prompter.requests.lock().unwrap()[0]
            .matched_pattern
            .as_deref(),
        Some("<unresolved-write-redirect>")
    );

    // Rename-Item / Move-Item of an existing directory must cause subsequent Copy-Item into it to check dest/file.
    let f_rename = Fixture::new(Some(json!([
        allow(),
        rule("path_write", "renamed_dir/evil.txt", "deny"),
    ])));
    std::fs::create_dir(f_rename.cwd.join("existing_dir")).unwrap();
    std::fs::write(f_rename.cwd.join("evil.txt"), "x").unwrap();
    for command in [
        r#"pwsh -NoProfile -Command "Rename-Item existing_dir renamed_dir; Copy-Item evil.txt renamed_dir""#,
        r#"pwsh -NoProfile -Command "Move-Item existing_dir renamed_dir; Copy-Item evil.txt renamed_dir""#,
    ] {
        let reason = denied(f_rename.bash(command).await);
        assert!(
            reason.contains("Denied by policy") && reason.contains("'path_write'"),
            "{command}: {reason}"
        );
    }
    assert_eq!(f_rename.asks(), 0);

    // Chdir into non-existent or non-directory target must not hide writes/reads in the old cwd.
    let f_missing_cd = Fixture::new(Some(json!([
        rule("bash", "*", "allow"),
        rule("path_write", "secret.txt", "deny"),
        rule("path_read", "secret.txt", "deny"),
    ])));
    std::fs::write(f_missing_cd.cwd.join("not_a_dir"), "file").unwrap();
    for command in [
        r#"pwsh -NoProfile -Command "Set-Location missing_dir; Set-Content secret.txt pwned""#,
        r#"pwsh -NoProfile -Command "Push-Location not_a_dir; Set-Content secret.txt pwned""#,
        "cd missing_dir; echo pwned > secret.txt",
        "pushd not_a_dir; rm secret.txt",
        "cd missing_dir; cat secret.txt",
        r#"pwsh -NoProfile -Command "Set-Location missing_dir; Get-Content secret.txt""#,
    ] {
        let reason = denied(f_missing_cd.bash(command).await);
        assert!(
            reason.contains("Denied by policy")
                && (reason.contains("'path_write'") || reason.contains("'path_read'")),
            "{command}: {reason}"
        );
    }
    assert_eq!(f_missing_cd.asks(), 0);
}

#[tokio::test]
async fn git_config_writes_disguised_as_read_flags_never_fast_pass_and_enforce_write_gates() {
    let f_default = Fixture::new(None);
    std::fs::create_dir_all(f_default.cwd.join(".git")).unwrap();
    std::fs::write(f_default.cwd.join(".git/config"), "[core]\n").unwrap();
    std::fs::write(f_default.cwd.join("secret.cfg"), "[user]\n").unwrap();
    for command in [
        "git config --local foo.bar --list",
        r#"pwsh -NoProfile -Command "git config --local foo.bar --list""#,
        "git config -f secret.cfg foo.bar --get",
        r#"pwsh -NoProfile -Command "git config -f secret.cfg foo.bar --get""#,
        "git config --local --list extra",
        "git config --local foo.bar",
    ] {
        let before = f_default.asks();
        denied(f_default.bash(command).await);
        assert!(
            f_default.asks() > before,
            "{command} must not fast-pass as read-only"
        );
    }

    for command in [
        "git config --local foo.bar --list",
        r#"pwsh -NoProfile -Command "git config --local foo.bar --list""#,
    ] {
        let f = Fixture::new(Some(json!([allow()])));
        std::fs::create_dir_all(f.cwd.join(".git")).unwrap();
        std::fs::write(f.cwd.join(".git/config"), "[core]\n").unwrap();
        let reason = denied(f.bash(command).await);
        assert!(reason.contains("'protected_path'"), "{command}: {reason}");
        assert_eq!(f.asks(), 1, "{command}");
    }

    let f_write_deny = Fixture::new(Some(json!([
        allow(),
        rule("path_write", "secret.cfg", "deny"),
    ])));
    std::fs::write(f_write_deny.cwd.join("secret.cfg"), "[user]\n").unwrap();
    for command in [
        "git config -f secret.cfg foo.bar --get",
        r#"pwsh -NoProfile -Command "git config -f secret.cfg foo.bar --get""#,
    ] {
        let reason = denied(f_write_deny.bash(command).await);
        assert!(
            reason.contains("Denied by policy") && reason.contains("'path_write'"),
            "{command}: {reason}"
        );
    }
    assert_eq!(f_write_deny.asks(), 0);

    let f_read_deny = Fixture::new(Some(json!([
        allow(),
        rule("path_read", "secret.cfg", "deny"),
    ])));
    std::fs::write(f_read_deny.cwd.join("secret.cfg"), "[user]\n").unwrap();
    for command in [
        "git config -f secret.cfg foo.bar",
        r#"pwsh -NoProfile -Command "git config -f secret.cfg foo.bar""#,
    ] {
        let reason = denied(f_read_deny.bash(command).await);
        assert!(
            reason.contains("Denied by policy") && reason.contains("'path_read'"),
            "{command}: {reason}"
        );
    }
    assert_eq!(f_read_deny.asks(), 0);
}

#[tokio::test]
async fn powershell_u201f_is_not_treated_as_double_quote_delimiter() {
    let f_default = Fixture::new(None);
    for command in [
        "pwsh -NoProfile -Command \"Write-Output \u{201F}hi; Remove-Item .env\u{201F}\"",
        "pwsh -NoProfile -Command \"Write-Output \u{201F}hi; Remove-Item .env ; \u{201F}\"",
    ] {
        let before = f_default.asks();
        denied(f_default.bash(command).await);
        assert!(
            f_default.asks() > before,
            "{command} must not fast-pass when U+201F wraps a second statement"
        );
    }

    for command in [
        "pwsh -NoProfile -Command \"Write-Output \u{201F}hi; Remove-Item .env ; \u{201F}\"",
        "pwsh -NoProfile -Command \"Write-Output \u{201F}hi; Remove-Item .env; Write-Output \u{201F}\"",
    ] {
        let f = Fixture::new(Some(json!([allow()])));
        let reason = denied(f.bash(command).await);
        assert!(
            reason.contains("'protected_path'"),
            "{command} must detect Remove-Item .env as protected_path: {reason}"
        );
        assert_eq!(f.asks(), 1, "{command}");
    }
}

#[tokio::test]
async fn round3_hardening_quoted_path_write_output_colon_flags_copied_dirs_and_deleted_dirs() {
    // Quoted or dynamic PATH declarations/unsets must disable read-only fast-pass.
    let f_path = Fixture::new(None);
    for command in [
        r#"export "PATH=/tmp/evil"; pwsh -NoProfile -Command "Get-Location""#,
        r#"export 'PATH=/tmp/evil'; cat README.md"#,
        r#"export 'PATH'=/tmp/evil; git status"#,
        r#"unset "PATH"; cat README.md"#,
        r#"export "$V=/tmp/evil"; cat README.md"#,
        r#"declare -n P=PATH; P=/tmp/evil; cat README.md"#,
    ] {
        let before = f_path.asks();
        denied(f_path.bash(command).await);
        assert!(
            f_path.asks() > before,
            "{command} must not fast-pass after quoted/dynamic PATH mutation"
        );
    }

    // Write-Output / echo / write preserve upstream FileObject type in PowerShell pipelines.
    for command in [
        r#"pwsh -NoProfile -Command "Get-ChildItem | Write-Output | Select-String top-secret""#,
        r#"pwsh -NoProfile -Command "Get-ChildItem | echo | Select-String top-secret""#,
        r#"pwsh -NoProfile -Command "Get-ChildItem | write | Select-String top-secret""#,
        r#"pwsh -NoProfile -Command "Get-ChildItem | Write-Output | Select-Object VersionInfo""#,
        r#"pwsh -NoProfile -Command "Get-ChildItem | Write-Output | Get-Content""#,
    ] {
        let f = Fixture::new(Some(json!([
            rule("bash", "*", "allow"),
            rule("path_read", "secret.txt", "deny"),
        ])));
        denied(f.bash(command).await);
        assert_eq!(f.asks(), 1, "{command} must ask despite broad bash allow");
        assert_eq!(
            f.prompter.requests.lock().unwrap()[0]
                .matched_pattern
                .as_deref(),
            Some("<unresolved-read-path>"),
            "{command}"
        );
    }

    // Trailing colon with space-separated value (-InformationVariable: iv .env secret) must not shift target.
    for command in [
        r#"pwsh -NoProfile -Command "Set-Content -InformationVariable: iv .env secret""#,
        r#"pwsh -NoProfile -Command "Set-Content -iv: iv .env secret""#,
        r#"pwsh -NoProfile -Command "Set-Content -Path: .env secret""#,
        r#"pwsh -NoProfile -Command "Remove-Item -Confirm: \$false .env""#,
    ] {
        let f = Fixture::new(Some(json!([allow()])));
        let reason = denied(f.bash(command).await);
        assert!(reason.contains("'protected_path'"), "{command}: {reason}");
        assert_eq!(f.asks(), 1, "{command}");
    }

    // Prior Copy-Item / Rename-Item creating a directory must keep enforcing dest/file even across intermediate writes.
    let f_copy = Fixture::new(Some(json!([
        allow(),
        rule("path_write", "copied_dir/evil.txt", "deny"),
    ])));
    std::fs::create_dir(f_copy.cwd.join("existing_dir")).unwrap();
    std::fs::write(f_copy.cwd.join("evil.txt"), "x").unwrap();
    for command in [
        r#"pwsh -NoProfile -Command "Copy-Item existing_dir copied_dir; Copy-Item evil.txt copied_dir""#,
        r#"pwsh -NoProfile -Command "Copy-Item existing_dir copied_dir; Remove-Item dummy; Copy-Item evil.txt copied_dir""#,
        r#"pwsh -NoProfile -Command "Rename-Item existing_dir copied_dir; Set-Content dummy x; Copy-Item evil.txt copied_dir""#,
    ] {
        let reason = denied(f_copy.bash(command).await);
        assert!(
            reason.contains("Denied by policy") && reason.contains("'path_write'"),
            "{command}: {reason}"
        );
    }
    assert_eq!(f_copy.asks(), 0);

    // Prior deletion/move invalidates disk is_dir() verification on subsequent cd / Set-Location / Push-Location.
    let f_del_cd = Fixture::new(Some(json!([
        rule("bash", "*", "allow"),
        rule("path_write", "secret.txt", "deny"),
    ])));
    std::fs::create_dir(f_del_cd.cwd.join("existing_dir")).unwrap();
    for command in [
        "rmdir existing_dir; cd existing_dir; echo pwned > secret.txt",
        "(rmdir existing_dir); cd existing_dir; echo pwned > secret.txt",
        "mv existing_dir moved_dir; cd existing_dir; echo pwned > secret.txt",
        "mkdir sub_tmp; rmdir sub_tmp; cd sub_tmp; echo pwned > secret.txt",
        r#"rmdir existing_dir; pwsh -NoProfile -Command "Set-Location existing_dir; Set-Content secret.txt pwned""#,
        r#"pwsh -NoProfile -Command "Remove-Item existing_dir; Set-Location existing_dir; Set-Content secret.txt pwned""#,
        r#"pwsh -NoProfile -Command "Move-Item existing_dir moved_dir; Push-Location existing_dir; Set-Content secret.txt pwned""#,
        r#"pwsh -NoProfile -Command "New-Item -ItemType Directory sub_tmp; Remove-Item sub_tmp; Set-Location sub_tmp; Set-Content secret.txt pwned""#,
    ] {
        let reason = denied(f_del_cd.bash(command).await);
        assert!(
            reason.contains("Denied by policy") && reason.contains("'path_write'"),
            "{command}: {reason}"
        );
    }
    assert_eq!(f_del_cd.asks(), 0);
}

#[tokio::test]
async fn linked_worktree_git_config_local_and_dynamic_bash_read_operands_enforce_gates() {
    // Linked worktree .git pointer + commondir resolves to the real common config outside the worktree.
    let outside = tempfile::tempdir().unwrap();
    let outside_root = outside.path().canonicalize().unwrap();
    let outside_git = outside_root.join("repo-git");
    let wt_gitdir = outside_git.join("worktrees/wt1");
    std::fs::create_dir_all(&wt_gitdir).unwrap();
    let common_cfg = outside_git.join("config");
    std::fs::write(&common_cfg, "[core]\n").unwrap();
    std::fs::write(wt_gitdir.join("commondir"), "../..\n").unwrap();

    let f_wt = Fixture::new(None);
    std::fs::write(
        f_wt.cwd.join(".git"),
        format!("gitdir: {}\n", wt_gitdir.display()),
    )
    .unwrap();
    for command in [
        "git config --local --list",
        r#"pwsh -NoProfile -Command "git config --local --list""#,
    ] {
        let before = f_wt.asks();
        let reason = denied(f_wt.bash(command).await);
        assert!(
            reason.contains("'external_directory_read'"),
            "{command}: {reason}"
        );
        assert_eq!(f_wt.asks(), before + 1, "{command}");
    }

    let common_cfg_str = common_cfg.to_string_lossy().to_string();
    let f_wt_deny = Fixture::new(Some(json!([
        rule("bash", "*", "allow"),
        rule("path_read", &common_cfg_str, "deny"),
    ])));
    std::fs::write(
        f_wt_deny.cwd.join(".git"),
        format!("gitdir: {}\n", wt_gitdir.display()),
    )
    .unwrap();
    for command in [
        "git config --local --list",
        r#"pwsh -NoProfile -Command "git config --local --list""#,
    ] {
        let reason = denied(f_wt_deny.bash(command).await);
        assert!(
            reason.contains("Denied by policy") && reason.contains("'path_read'"),
            "{command}: {reason}"
        );
    }
    assert_eq!(f_wt_deny.asks(), 0);

    // Malformed .git pointer file or prior mutation must fail closed via <unresolved-read-path>.
    for command in [
        "git config --local --list",
        r#"pwsh -NoProfile -Command "git config --local --list""#,
    ] {
        let f_bad = Fixture::new(Some(json!([
            rule("bash", "*", "allow"),
            rule("path_read", "secret.txt", "deny"),
        ])));
        std::fs::write(f_bad.cwd.join(".git"), "not-a-valid-gitdir-pointer\n").unwrap();
        denied(f_bad.bash(command).await);
        assert_eq!(f_bad.asks(), 1, "{command}");
        assert_eq!(
            f_bad.prompter.requests.lock().unwrap()[0]
                .matched_pattern
                .as_deref(),
            Some("<unresolved-read-path>"),
            "{command}"
        );
    }

    // Dynamic read operands in Bash must set unresolved_read instead of being dropped.
    for command in [
        r#"cd "$DIR"; cat "$FILE""#,
        r#"cat "$FILE""#,
        r#"grep secret "$FILE""#,
        r#"head "$FILE""#,
        r#"jq . "$FILE""#,
        r#"sed 's/a/b/' "$FILE""#,
        r#"uniq "$FILE""#,
        r#"find "$DIR""#,
        r#"wc --files0-from="$FILE""#,
        r#"grep --file="$FILE" foo"#,
        r#"sort "$FILE""#,
    ] {
        let f = Fixture::new(Some(json!([
            rule("bash", "*", "allow"),
            rule("path_read", "secret.txt", "deny"),
        ])));
        denied(f.bash(command).await);
        assert_eq!(f.asks(), 1, "{command} must ask despite broad bash allow");
        assert_eq!(
            f.prompter.requests.lock().unwrap()[0]
                .matched_pattern
                .as_deref(),
            Some("<unresolved-read-path>"),
            "{command}"
        );
    }
}

#[tokio::test]
async fn command_safety_analyzer_clears_session_patterns_for_risky_bash_commands() {
    for risky in [
        "rm a.txt && rm b.txt",
        "echo hi | bash",
        "rm $(echo target)",
        "echo hi > out.txt",
        "sh -c 'rm target'",
        "python3 -c 'import os'",
        "node -e 'process.exit(0)'",
        "$CMD arg",
        "{ rm a.txt; }",
    ] {
        let f = Fixture::new(None);
        denied(f.bash(risky).await);
        let requests = f.prompter.requests.lock().unwrap();
        let bash_req = requests
            .iter()
            .find(|r| r.surface == "bash")
            .unwrap_or_else(|| panic!("expected bash approval for {risky}"));
        assert!(
            bash_req.session_patterns.is_empty(),
            "expected empty session_patterns for {risky}, got {:?}",
            bash_req.session_patterns
        );
    }

    let f_safe = Fixture::new(None);
    denied(f_safe.bash("rm temporary.txt").await);
    let requests = f_safe.prompter.requests.lock().unwrap();
    let bash_req = requests.iter().find(|r| r.surface == "bash").unwrap();
    assert_eq!(bash_req.session_patterns, vec!["rm *"]);
}

#[tokio::test]
async fn unsafe_bash_bypasses_clear_session_patterns_and_do_not_persist_allow_session() {
    for risky in [
        "sudo -u root sh -c 'printf hi'",
        "env -u X bash -c 'printf hi'",
        "bash -ec 'printf hi'",
        "python3.12 -c 'print(1)'",
        "node -p '1+1'",
        "'sh' -c 'printf hi'",
        "sh < x.sh",
        "env -S 'rm temporary.txt'",
    ] {
        let f = Fixture::new(None);
        *f.prompter.decision.lock().unwrap() = Some(ApprovalDecision::AllowSession {
            both_directions: false,
        });
        assert_eq!(f.bash(risky).await, BeforeToolCall::Allow, "{risky}");
        let asks_after_first = f.asks();
        assert!(asks_after_first >= 1, "{risky}");
        {
            let requests = f.prompter.requests.lock().unwrap();
            let bash_req = requests
                .iter()
                .find(|r| r.surface == "bash")
                .unwrap_or_else(|| panic!("expected bash approval for {risky}"));
            assert!(
                bash_req.session_patterns.is_empty(),
                "expected empty session_patterns for {risky}, got {:?}",
                bash_req.session_patterns
            );
        }
        *f.prompter.decision.lock().unwrap() = None;
        denied(f.bash(risky).await);
        assert!(
            f.asks() > asks_after_first,
            "AllowSession must not persist session rule for unsafe command: {risky}"
        );
    }
}

#[tokio::test]
async fn wrapper_commands_with_value_flags_and_env_split_string_preserve_path_protection() {
    for cmd in [
        "rm .env",
        "timeout 5 rm .env",
        "nohup rm .env",
        "timeout -s KILL 5 rm .env",
        "timeout -k 1 5 rm .env",
        "timeout --signal KILL 5 rm .env",
        "timeout --kill-after 1 5 rm .env",
        "timeout -- 5 rm .env",
        "stdbuf -o L rm .env",
        "stdbuf --output L rm .env",
        "env -S 'rm .env'",
        "env --split-string='rm .env'",
        "env --split-string 'rm .env'",
        "env -iS 'rm .env'",
        "env -S 'rm\\_.env'",
        "env -S 'FOO=1 rm' .env",
        "env -C .git -S 'touch config'",
        "env -S '-C .git touch config'",
        "env -S \"$CMD\"",
        "env - rm .env",
        "env -- FOO=1 rm .env",
        "sudo FOO=1 rm .env",
        "touch .git/config",
        "timeout -s KILL 5 touch .git/config",
        "stdbuf -o L touch .claude/settings.json",
    ] {
        let f = Fixture::new(Some(json!([allow()])));
        denied(f.bash(cmd).await);
        assert!(
            f.asks() >= 1,
            "expected protected_path or unresolved ask for wrapped command: {cmd}"
        );
    }
}

#[tokio::test]
async fn subagent_policy_matches_trimmed_declared_name() {
    for name_yaml in ["rev", "' rev '", "\"rev \"", "\"\\trev\\t\""] {
        let f = Fixture::new(Some(json!([allow()])));
        let agents_dir = f.home.join("agents");
        std::fs::create_dir_all(&agents_dir).unwrap();
        std::fs::write(
            agents_dir.join("file.md"),
            format!(
                "---\nname: {name_yaml}\ndescription: d\npermission:\n  write: deny\n---\nbody\n"
            ),
        )
        .unwrap();
        let module =
            PermissionsModule::with_requester(f.cwd.clone(), f.home.clone(), f.prompter.clone());
        let mut config = ModuleConfig::default();
        config.permissions.rules = Some(serde_json::from_value(json!([allow()])).unwrap());
        let mut registry = Registry::default();
        module
            .register_child(&mut registry, &config, &f.home, true, "rev", "Child rev")
            .unwrap();
        let call = ToolCall {
            id: "x".into(),
            name: "write".into(),
            arguments: json!({"path": "a.txt", "content": "x"}),
            opaque: None,
        };
        let verdict = registry.interceptors()[0]
            .interceptor
            .before(&call, f.context())
            .await
            .unwrap();
        let reason = denied(verdict);
        assert!(
            reason.contains("Denied by policy"),
            "name={name_yaml}: expected policy denial, got {reason}"
        );
    }
}

#[tokio::test]
async fn s3_unquoted_brace_lists_expand_words_with_bound() {
    let f_default = Fixture::new(None);
    for command in [
        "sort {a.txt,-oout.txt}",
        "sort {-o,out.txt} a.txt",
        "find {.,-delete}",
        "find sub {-type,f,-delete}",
        "uniq {a.txt,out.txt}",
        "uniq sub/{note.txt,out.txt}",
        "git diff {--output=out.txt,}",
        "git log {--output=out.txt,-1}",
        "git show {--output,out.txt}",
        "git stash {list,drop}",
        "git worktree {list,add}",
        &format!("sort {{{}-oout.txt}}", "a.txt,".repeat(20)),
        &format!("sort {{{}-oout.txt}}", "a.txt,".repeat(200)),
    ] {
        let before = f_default.asks();
        denied(f_default.bash(command).await);
        assert!(
            f_default.asks() > before,
            "{command} must not fast-pass as read-only"
        );
    }

    let f_perm = Fixture::new(Some(json!([allow()])));
    let reason = denied(f_perm.bash("uniq {a.txt,.env}").await);
    assert!(reason.contains("'protected_path'"), "{reason}");
    assert_eq!(f_perm.asks(), 1);

    let f_allow = Fixture::new(None);
    for command in [
        "echo {a,b}",
        "cat '{a.txt,b.txt}'",
        "cat \"{a.txt,b.txt}\"",
        r"cat \{a.txt,b.txt\}",
        "uniq '{a.txt,out.txt}'",
        "cat {a.txt,README.md}",
        "diff <(sort a.txt) <(sort b.txt)",
        "F=a.txt; cat ${F}",
    ] {
        assert_eq!(
            f_allow.bash(command).await,
            BeforeToolCall::Allow,
            "{command} must stay auto-allowed"
        );
    }
    assert_eq!(f_allow.asks(), 0);
}

#[tokio::test]
async fn s3_unquoted_variable_whitespace_splits_into_words() {
    let f_default = Fixture::new(None);
    for command in [
        "F='a.txt out.txt'; uniq $F",
        "F='a.txt out.txt'; uniq ${F}",
        "F='. -delete'; find $F",
        "F='a.txt -oout.txt'; sort $F",
        "F='a.txt -o out.txt'; sort $F",
    ] {
        let before = f_default.asks();
        denied(f_default.bash(command).await);
        assert!(
            f_default.asks() > before,
            "{command} must not fast-pass after word splitting"
        );
    }

    let f_perm = Fixture::new(Some(json!([allow()])));
    let reason = denied(f_perm.bash("F='a.txt .env'; uniq $F").await);
    assert!(reason.contains("'protected_path'"), "{reason}");
    assert_eq!(f_perm.asks(), 1);

    let f_allow = Fixture::new(None);
    for command in [
        "F='my file.txt'; uniq \"$F\"",
        "F='a.txt -o out.txt'; cat \"$F\"",
        "F='a.txt'; uniq $F",
        "CMD=cat; TARGET=a.txt; $CMD \"$TARGET\"",
    ] {
        assert_eq!(
            f_allow.bash(command).await,
            BeforeToolCall::Allow,
            "{command} must stay auto-allowed"
        );
    }
    assert_eq!(f_allow.asks(), 0);
}

#[tokio::test]
async fn s3_uniq_unquoted_glob_cancels_read_only() {
    let f_default = Fixture::new(None);
    for command in [
        "uniq sub/*.txt",
        "uniq -u sub/*.txt",
        "uniq -f1 sub/*.txt",
        "uniq -w5 sub/*.txt",
        "uniq --skip-fields=1 sub/*.txt",
        "uniq sub/?.txt",
        "uniq sub/[ab].txt",
        "F='sub/*.txt'; uniq $F",
    ] {
        let before = f_default.asks();
        denied(f_default.bash(command).await);
        assert!(
            f_default.asks() > before,
            "{command} must not fast-pass with unquoted glob"
        );
    }

    let f_allow = Fixture::new(None);
    for command in [
        "uniq a.txt",
        "uniq -u a.txt",
        "uniq -f1 a.txt",
        "uniq 'sub/*.txt'",
        "uniq \"sub/*.txt\"",
        r"uniq sub/\*.txt",
        "F='sub/*.txt'; uniq \"$F\"",
        "cat sub/*.txt",
        "sort -u sub/*.txt",
    ] {
        assert_eq!(
            f_allow.bash(command).await,
            BeforeToolCall::Allow,
            "{command} must stay auto-allowed"
        );
    }
    assert_eq!(f_allow.asks(), 0);
}

#[tokio::test]
async fn s3_unquoted_heredoc_backticks_are_inspected() {
    let f_default = Fixture::new(None);
    for command in [
        "cat <<END\n`touch scratch.txt`\nEND",
        "cat <<EOF\n`touch sub/out.txt`\nEOF",
        "cat <<-E\n\t`touch .env`\n\tE",
        "cat <<E\n${X:=`touch .env`}\nE",
        "cat <<EOF\n\\\\`touch scratch.txt`\nEOF",
    ] {
        let before = f_default.asks();
        denied(f_default.bash(command).await);
        assert!(
            f_default.asks() > before,
            "{command} must not fast-pass with backtick substitution"
        );
    }

    for command in [
        "cat <<END\n`touch .env.pwn`\nEND",
        "cat <<EOF\n`touch .git/config`\nEOF",
        "cat <<-E\n\t`touch .env`\n\tE",
        "cat <<E\n${X:=`touch .env`}\nE",
    ] {
        let f_perm = Fixture::new(Some(json!([allow()])));
        let reason = denied(f_perm.bash(command).await);
        assert!(reason.contains("'protected_path'"), "{command}: {reason}");
        assert_eq!(f_perm.asks(), 1, "{command}");
    }

    let f_allow = Fixture::new(None);
    for command in [
        "cat <<'EOF'\n`touch .env`\nEOF",
        "cat <<\"EOF\"\n`touch .env`\nEOF",
        "cat <<\\EOF\n`touch .env`\nEOF",
        "cat <<EOF\n\\`touch .env\\`\nEOF",
        "cat <<EOF\nhello world\nEOF",
    ] {
        assert_eq!(
            f_allow.bash(command).await,
            BeforeToolCall::Allow,
            "{command} must stay auto-allowed"
        );
    }
    assert_eq!(f_allow.asks(), 0);
}

#[tokio::test]
async fn s3_exported_git_vars_cancel_read_only_fast_path() {
    let f_default = Fixture::new(None);
    for command in [
        "export GIT_EXTERNAL_DIFF=./helper.sh; git diff",
        "declare -x GIT_EXTERNAL_DIFF=./helper.sh; git diff",
        "declare -gx GIT_EXTERNAL_DIFF=./helper.sh; git diff",
        "typeset -x GIT_EXTERNAL_DIFF=./helper.sh; git diff",
        "GIT_EXTERNAL_DIFF=./helper.sh; export GIT_EXTERNAL_DIFF; git diff",
        "export GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=diff.external GIT_CONFIG_VALUE_0=./helper.sh; git diff",
        "export GIT_CONFIG_PARAMETERS=\"'diff.external=./helper.sh'\"; git diff",
        "export GIT_SSH=./helper.sh; git status",
    ] {
        let before = f_default.asks();
        denied(f_default.bash(command).await);
        assert!(
            f_default.asks() > before,
            "{command} must not fast-pass after exporting GIT_* variable"
        );
    }

    let f_allow = Fixture::new(None);
    for command in [
        "export GIT_PAGER=./helper.sh; git diff",
        "declare -x GIT_PAGER=./helper.sh; git log -n 1",
        "export PAGER=./helper.sh; git diff",
        "export GIT_INDEX_FILE=sub/out.txt; git status",
        "declare -x GIT_INDEX_FILE=scratch.txt; git status",
        "export IFS=/; cat a.txt && echo scratch.txt",
        "declare -x IFS=/; cat a.txt",
        "export LC_ALL=C; sort a.txt",
        "declare GIT_EXTERNAL_DIFF=./helper.sh; git diff",
    ] {
        assert_eq!(
            f_allow.bash(command).await,
            BeforeToolCall::Allow,
            "{command} must stay auto-allowed"
        );
    }
    assert_eq!(f_allow.asks(), 0);
}

#[tokio::test]
async fn s3_rdwr_redirect_opens_target_for_writing() {
    for command in [
        "cat a.txt 1<> .env",
        "cat a.txt 1<>.env",
        "cat a.txt <> .env",
        "{ cat a.txt; } 1<> .env",
        "( cat a.txt ) 1<> .git/config",
        "exec 3<>.env; echo x >&3",
        "OUT=.env; cat a.txt 1<> \"$OUT\"",
        "cat a.txt 1<> \"$(echo .env)\"",
        "head -n 1 a.txt 1<> .bashrc",
    ] {
        let f_perm = Fixture::new(Some(json!([allow()])));
        denied(f_perm.bash(command).await);
        assert_eq!(f_perm.asks(), 1, "{command} must ask under permissive");
    }

    let f_default = Fixture::new(None);
    denied(f_default.bash("cat a.txt 1<> scratch.txt").await);
    assert_eq!(f_default.asks(), 1);

    let f_perm_allow = Fixture::new(Some(json!([allow()])));
    for command in [
        "cat a.txt 1<> scratch.txt",
        "cat a.txt < .env",
        "cat a.txt 1<> /dev/null",
    ] {
        assert_eq!(
            f_perm_allow.bash(command).await,
            BeforeToolCall::Allow,
            "{command} must stay allowed under permissive"
        );
    }
    assert_eq!(f_perm_allow.asks(), 0);
}

#[tokio::test]
async fn s3_sed_write_and_exec_scripts_enforce_gates() {
    for command in [
        "sed 'w .env' a.txt",
        "sed -n 'w.env' a.txt",
        "sed -e 'w .env' a.txt",
        "sed -n '1w .git/config' a.txt",
        "sed 's/a/b/w .env' a.txt",
        "sed 's/a/b/gw .env' a.txt",
        "sed 's|a|b|w .env' a.txt",
        "sed -e p -e 'w .env' a.txt",
        "sed --expression='w .env' a.txt",
        "sed '1!w .env' a.txt",
        "sed '/a/{w .env\n}' a.txt",
        "sed 'W .env' a.txt",
        "sed -s 'w .env' a.txt",
        "sed '1e touch .env' a.txt",
        "sed 's/.*/touch .env/e' a.txt",
    ] {
        let f_perm = Fixture::new(Some(json!([allow()])));
        denied(f_perm.bash(command).await);
        assert_eq!(f_perm.asks(), 1, "{command} must ask under permissive");
    }

    let f_perm_allow = Fixture::new(Some(json!([allow()])));
    for command in [
        "sed 's/w/W/' a.txt",
        "sed 's/x/w y/' a.txt",
        "sed -n '1,5p' a.txt",
        "sed '/w .env/d' a.txt",
        "sed 'y/w/e/' a.txt",
        "sed -e 'w scratch.txt' a.txt",
    ] {
        assert_eq!(
            f_perm_allow.bash(command).await,
            BeforeToolCall::Allow,
            "{command} must stay allowed under permissive"
        );
    }
    assert_eq!(f_perm_allow.asks(), 0);
}

#[tokio::test]
async fn s3_unambiguous_long_option_abbreviations_enforce_gates() {
    for command in [
        "sort --out=.env a.txt",
        "sort --o .env a.txt",
        "sort --outp=.env a.txt",
        "sed --e='w .env' a.txt",
        "sed --expr 'w .env' a.txt",
        "sed --in-pl s/a/b/ .env",
        "sed --in=.bak s/a/b/ .env",
        "sed --i s/a/b/ .env",
    ] {
        let f_perm = Fixture::new(Some(json!([allow()])));
        let reason = denied(f_perm.bash(command).await);
        assert!(reason.contains("'protected_path'"), "{command}: {reason}");
        assert_eq!(f_perm.asks(), 1, "{command}");
    }

    let f_perm_allow = Fixture::new(Some(json!([allow()])));
    for command in [
        "sort --out=scratch.txt a.txt",
        "sed --e='s/a/b/' a.txt",
        "sed --in-pl s/a/b/ a.txt",
    ] {
        assert_eq!(
            f_perm_allow.bash(command).await,
            BeforeToolCall::Allow,
            "{command} must stay allowed under permissive"
        );
    }
    assert_eq!(f_perm_allow.asks(), 0);
}

#[cfg(unix)]
#[tokio::test]
async fn s3_dangling_symlinks_resolve_targets_with_hop_bound() {
    let setup = |cwd: &std::path::Path| {
        std::fs::create_dir_all(cwd.join(".git")).unwrap();
        std::fs::create_dir_all(cwd.join("safe/nested")).unwrap();
        std::fs::write(cwd.join("safe/note.txt"), "safe\n").unwrap();
        std::os::unix::fs::symlink(".env.local", cwd.join("dangling_env")).unwrap();
        std::os::unix::fs::symlink(".git/pwn_target", cwd.join("dangling_git")).unwrap();
        std::os::unix::fs::symlink("../outside_home/.bashrc", cwd.join("dangling_home_rc"))
            .unwrap();
        std::os::unix::fs::symlink("scratch.txt", cwd.join("dangling_plain")).unwrap();
        std::os::unix::fs::symlink("chain2", cwd.join("chain1")).unwrap();
        std::os::unix::fs::symlink(".env.local", cwd.join("chain2")).unwrap();
        std::os::unix::fs::symlink(".git", cwd.join("git_link")).unwrap();
        std::os::unix::fs::symlink("../safe/nested", cwd.join(".git/back_link")).unwrap();
        for i in 0..20 {
            let next = if i == 19 {
                ".env.local".to_owned()
            } else {
                format!("hop_{}", i + 1)
            };
            std::os::unix::fs::symlink(next, cwd.join(format!("hop_{i}"))).unwrap();
        }
    };

    for command in [
        "touch dangling_env",
        "echo pwn > dangling_home_rc",
        "sort -o dangling_git a.txt",
        "echo pwn | tee dangling_env >/dev/null",
        "touch chain1",
        "pwsh -NoProfile -c 'Add-Content dangling_home_rc pwn'",
        "pwsh -NoProfile -c 'Write-Output pwn | Out-File dangling_env'",
        "pwsh -NoProfile -c 'Add-Content git_link/back_link/../note.txt pwn'",
    ] {
        let f = Fixture::new(Some(json!([allow()])));
        setup(&f.cwd);
        let reason = denied(f.bash(command).await);
        assert!(reason.contains("'protected_path'"), "{command}: {reason}");
        assert_eq!(f.asks(), 1, "{command}");
    }

    for path in ["dangling_env", "dangling_home_rc"] {
        let f = Fixture::new(Some(json!([allow()])));
        setup(&f.cwd);
        let reason = denied(f.call("write", json!({"path": path, "content": "x"})).await);
        assert!(reason.contains("'protected_path'"), "{path}: {reason}");
        assert_eq!(f.asks(), 1, "{path}");
    }

    let f_hop = Fixture::new(Some(json!([allow()])));
    setup(&f_hop.cwd);
    let hop_err = f_hop.registry.interceptors()[0]
        .interceptor
        .before(
            &ToolCall {
                id: "hop".into(),
                name: "bash".into(),
                arguments: json!({"command": "touch hop_0"}),
                opaque: None,
            },
            f_hop.context(),
        )
        .await;
    assert!(hop_err.is_err(), "hop bound must reject deep symlink chain");

    let f_perm_allow = Fixture::new(Some(json!([allow()])));
    setup(&f_perm_allow.cwd);
    for command in [
        "touch dangling_plain",
        "echo ok > dangling_plain",
        "pwsh -NoProfile -c 'Add-Content dangling_plain ok'",
    ] {
        assert_eq!(
            f_perm_allow.bash(command).await,
            BeforeToolCall::Allow,
            "{command} must stay allowed under permissive"
        );
    }
    assert_eq!(
        f_perm_allow
            .call("write", json!({"path": "dangling_plain", "content": "x"}))
            .await,
        BeforeToolCall::Allow
    );
    assert_eq!(f_perm_allow.asks(), 0);

    let f_default = Fixture::new(None);
    setup(&f_default.cwd);
    for command in [
        "readlink dangling_home_rc",
        "stat dangling_home_rc",
        "pwsh -NoProfile -c 'Get-Item dangling_home_rc'",
    ] {
        assert_eq!(
            f_default.bash(command).await,
            BeforeToolCall::Allow,
            "{command} must stay auto-allowed"
        );
    }
    assert_eq!(f_default.asks(), 0);
}

#[tokio::test]
async fn s3_trap_coproc_and_unresolved_writes_enforce_permissive_gates() {
    for command in [
        "trap 'touch .env' EXIT",
        "trap \"touch .env\" EXIT",
        "trap -- 'touch .env' EXIT",
        "trap 'echo pwn >> .git/config' EXIT; head -n 1 a.txt",
        "coproc touch .env; cat a.txt",
        "coproc PWN { touch .env; }; head -n 1 a.txt",
        "coproc { touch .env; }",
        "source <(echo 'touch .env')",
        ". <(echo 'touch .env')",
        "echo .env | xargs touch",
        "echo .env | xargs -n1 rm",
        "echo .env.pwn | xargs mkdir -p",
        "echo .env | xargs -I{} sh -c 'echo beta >> {}'",
        "printf -v 'a[`touch .env`]' 1",
        "printf -v'a[$(touch .env)]' 1",
        "printf -v 'arr[$(echo pwn >> .env)]' '%s' ok",
        "find . -maxdepth 1 -delete",
        "find src -maxdepth 1 -delete",
        "find . -name .env -delete",
        "find . -delete",
        "find . -name -delete",
        r"find . -del\ete",
        "GIT_EXTERNAL_DIFF='sh -c \"touch .env\"' git diff",
        "env GIT_EXTERNAL_DIFF='sh -c \"touch .env\"' git diff",
    ] {
        let f_perm = Fixture::new(Some(json!([allow()])));
        std::fs::create_dir_all(f_perm.cwd.join("src")).unwrap();
        std::fs::write(f_perm.cwd.join("a.txt"), "alpha\n").unwrap();
        denied(f_perm.bash(command).await);
        assert_eq!(f_perm.asks(), 1, "{command} must ask under permissive");
    }

    let f_perm_allow = Fixture::new(Some(json!([allow()])));
    std::fs::create_dir_all(f_perm_allow.cwd.join("src")).unwrap();
    std::fs::write(f_perm_allow.cwd.join("a.txt"), "alpha\n").unwrap();
    for command in [
        "trap 'echo ok' EXIT",
        "trap 'cat a.txt' EXIT",
        "trap - EXIT",
        "trap '' EXIT",
        "trap -p",
        "coproc cat a.txt",
        "coproc READ { cat a.txt; }",
        "source ./env.sh",
        ". ./env.sh",
        "cat <(echo hi)",
        "printf '%s\\n' a.txt | xargs -n 1 wc -l",
        "echo a.txt | xargs cat",
        "echo a.txt | xargs -I{} sh -c 'cat {}'",
        "printf -v FOO '%s' ok",
        "printf -- -v -- -dash.txt",
        "find a.txt -delete",
        "find src -maxdepth 1 -type f",
        "GIT_EXTERNAL_DIFF='./helper.sh' git diff",
        "env GIT_EXTERNAL_DIFF=./helper.sh git diff",
    ] {
        assert_eq!(
            f_perm_allow.bash(command).await,
            BeforeToolCall::Allow,
            "{command} must stay allowed under permissive"
        );
    }
    assert_eq!(f_perm_allow.asks(), 0);
}

#[tokio::test]
async fn s3_unknown_write_targets_ask_under_permissive_rules() {
    for command in [
        "touch $(echo .env)",
        "mkdir -p \"$UNSET_DIR/x\"",
        "rm -rf \"$(pwd)/.git\"",
        "cp a.txt $(echo .env)",
        "cp -t $(echo .git) a.txt",
        "mv a.txt \"$UNSET_NAME\"",
        "chmod 600 $(echo .env)",
        "chown me $(echo .env)",
        "sed -i s/a/b/ $(echo .env)",
        "dd if=a.txt of=$(echo .env)",
        "sort a.txt -o $(echo .env)",
        "sort -o$(echo .env) a.txt",
        "sort --output=$(echo .env) a.txt",
        "sort \"--out=$UNSET_NAME\" a.txt",
        "cp -t$(echo .git) a.txt",
        "cp --target-directory=$(echo .git) a.txt",
        "git diff --output=$(echo .env)",
        "git worktree add \"$UNSET_DIR\"",
        "find . -name a.txt -fprint \"$UNSET_NAME\"",
        "find . -name .env -exec rm {} +",
        "find . -name .env -exec touch {} \\;",
        "find . -name .env -exec sed -i s/a/b/ {} +",
        "find . -name .env -exec cp a.txt {} \\;",
        "for f in .env a.txt; do touch \"$f\"; done",
    ] {
        let f = Fixture::new(Some(json!([allow()])));
        std::fs::write(f.cwd.join("a.txt"), "alpha\n").unwrap();
        let reason = denied(f.bash(command).await);
        assert!(
            reason.contains("<unresolved-write-redirect>"),
            "{command}: {reason}"
        );
        assert_eq!(f.asks(), 1, "{command}");
    }

    let f = Fixture::new(Some(json!([allow()])));
    std::fs::create_dir(f.cwd.join("dst")).unwrap();
    std::fs::write(f.cwd.join("a.txt"), "alpha\n").unwrap();
    for command in [
        "f=b.txt; touch \"$f\"",
        "cp $(echo a.txt) dst",
        "rm -f *.tmp",
        "sed s/a/b/ $(echo a.txt)",
        "chmod $(echo 600) a.txt",
        "dd if=$(echo a.txt) of=b.txt",
        "sort --key=$(echo 1) a.txt",
        "find . -name a.txt -exec cat {} +",
        "find . -name a.txt -exec cp {} dst \\;",
        "sed -i '/alpha/i export X=1' a.txt",
        "sed -i '/alpha/i echo hi' a.txt",
    ] {
        assert_eq!(f.bash(command).await, BeforeToolCall::Allow, "{command}");
    }
    assert_eq!(f.asks(), 0);
}

#[tokio::test]
async fn s3_xargs_optional_value_flags_never_hide_the_command() {
    let deny_rm = json!([allow(), {"surface": "bash", "pattern": "rm *", "action": "deny"}]);
    for flag in ["-i", "--replace", "-e", "--eof", "-l", "--max-lines"] {
        let f = Fixture::new(Some(deny_rm.clone()));
        denied(f.bash(&format!("echo x | xargs {flag} rm .env")).await);
        assert_eq!(f.asks(), 0, "{flag} must keep the deny rule");

        let f = Fixture::new(Some(json!([allow()])));
        let reason = denied(f.bash(&format!("echo x | xargs {flag} touch .env")).await);
        assert!(reason.contains("'protected_path'"), "{flag}: {reason}");
    }
}

#[tokio::test]
async fn s3_harmless_git_exports_keep_read_only_auto_allow() {
    let f = Fixture::new(None);
    std::fs::write(f.cwd.join("a.txt"), "alpha\n").unwrap();
    for command in [
        "export GIT_TERMINAL_PROMPT=0; git status",
        "export GIT_OPTIONAL_LOCKS=0; git status",
        "export GIT_AUTHOR_NAME=x GIT_COMMITTER_EMAIL=x@example.com; cat a.txt",
    ] {
        assert_eq!(f.bash(command).await, BeforeToolCall::Allow, "{command}");
    }
    assert_eq!(f.asks(), 0);
}
