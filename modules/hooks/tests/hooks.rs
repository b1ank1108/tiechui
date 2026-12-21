#![allow(clippy::unwrap_used)]

#[path = "../../../tests/support/shell.rs"]
mod shell_support;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tiechui_module_api::{
    ApprovalVerdict, BeforeToolCall, BranchView, CancellationToken, CompactionContext,
    CompactionOutcome, CompactionPreparation, LifecycleContext, LifecycleEvent, Module,
    ModuleConfig, Registry, ToolContext,
    model::ToolCall,
    protocol::{CompactionReason, InputContent, SessionEpoch, ThreadId, TurnId},
    serde_json::{self, Value, json},
    tools::ExecutionScope,
};
use tiechui_module_hooks::{Event, Handler, HooksModule, OnFailure, approve, edit, trust};

struct Fixture {
    _root: tempfile::TempDir,
    cwd: PathBuf,
    home: PathBuf,
}

fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let cwd = root.path().canonicalize().unwrap();
        let home = cwd.join("TIECHUI_HOME");
        std::fs::create_dir(&home).unwrap();
        Self {
            _root: root,
            cwd,
            home,
        }
    }
    fn write(&self, path: &Path, event: Event, handlers: Value, matcher: Option<&str>) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            path,
            json!({"hooks": {event.wire(): [{"matcher": matcher, "hooks": handlers}]}}).to_string(),
        )
        .unwrap();
    }
    fn command(&self, capture: &str, stdout: &str, stderr: &str, code: i32) -> String {
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/command.sh");
        format!(
            "/bin/sh {} {} {} {} {code}",
            quote(&shell_support::path(&script)),
            quote(&shell_support::path(&self.cwd.join(capture))),
            quote(stdout),
            quote(stderr)
        )
    }
    fn hook(&self, event: Event, stdout: &str, stderr: &str, code: i32) -> HooksModule {
        self.write(
            &self.home.join("hooks.json"),
            event,
            json!([{"type":"command", "command":self.command("stdin.json", stdout, stderr, code)}]),
            None,
        );
        self.load(true)
    }
    fn load(&self, trusted: bool) -> HooksModule {
        HooksModule::load(
            &self.cwd,
            &self.home,
            trusted,
            Default::default(),
            &CancellationToken::new(),
        )
        .unwrap()
    }
    fn ctx(&self) -> ToolContext {
        ToolContext {
            invoker: None,
            branch: Default::default(),
            parent_session: None,
            cwd: self.cwd.clone(),
            cancel: CancellationToken::new(),
            updates: Arc::new(|_| {}),
            append_entry: Arc::new(|_| Ok(())),
            epoch: SessionEpoch(0),
            scope: ExecutionScope {
                thread_id: ThreadId("session".into()),
                turn_id: TurnId("turn".into()),
            },
            origin: Default::default(),
        }
    }
    fn lifecycle(&self) -> LifecycleContext {
        LifecycleContext {
            session_id: "session".into(),
            turn_id: "turn".into(),
            cwd: self.cwd.clone(),
            transcript_path: Some(self.cwd.join("session.jsonl")),
            model: "fixture".into(),
        }
    }
}

fn call() -> ToolCall {
    ToolCall {
        id: "call".into(),
        name: "bash".into(),
        arguments: json!({"command":"echo original"}),
        opaque: None,
    }
}

macro_rules! event_test {
    ($name:ident, $event:ident, $life:expr) => {
        #[tokio::test]
        async fn $name() {
            let f = Fixture::new();
            let hooks = f.hook(Event::$event, "", "", 0);
            let mut registry = Registry::default();
            hooks
                .register(&mut registry, &ModuleConfig::default())
                .unwrap();
            registry.lifecycle_interceptors()[0]
                .on_event(&$life, &f.lifecycle(), CancellationToken::new())
                .await
                .unwrap();
            let input: Value =
                serde_json::from_slice(&std::fs::read(f.cwd.join("stdin.json")).unwrap()).unwrap();
            assert_eq!(input["hook_event_name"], Event::$event.wire());
            assert_eq!(input["session_id"], "session");
            assert_eq!(input["cwd"], f.cwd.to_str().unwrap());
            assert_eq!(
                input["transcript_path"],
                f.cwd.join("session.jsonl").to_str().unwrap()
            );
            match Event::$event {
                Event::SessionStart => {
                    assert_eq!(input["source"], "startup");
                    assert!(input.get("turn_id").is_none());
                }
                Event::UserPromptSubmit => assert_eq!(input["prompt"], "hello"),
                Event::PreCompact => {
                    assert_eq!(input["trigger"], "manual");
                    assert!(input.get("permission_mode").is_none());
                }
                Event::Stop => {
                    assert_eq!(input["stop_hook_active"], false);
                    assert_eq!(input["last_assistant_message"], "done");
                }
                Event::SessionEnd => {
                    assert_eq!(input["reason"], "other");
                    assert!(input.get("model").is_none());
                }
                _ => unreachable!(),
            }
        }
    };
}

event_test!(
    session_start,
    SessionStart,
    LifecycleEvent::SessionStart { resumed: false }
);
event_test!(
    user_prompt_submit,
    UserPromptSubmit,
    LifecycleEvent::UserInput {
        content: vec![InputContent::Text {
            text: "hello".into()
        }]
    }
);
event_test!(
    pre_compact,
    PreCompact,
    LifecycleEvent::BeforeCompaction { automatic: false }
);
event_test!(
    stop,
    Stop,
    LifecycleEvent::BeforeStop {
        active: false,
        last_message: Some("done".into())
    }
);
event_test!(session_end, SessionEnd, LifecycleEvent::SessionEnd);

#[tokio::test]
async fn permission_mode_is_read_when_a_hook_runs() {
    let f = Fixture::new();
    f.hook(Event::UserPromptSubmit, "", "", 0);
    let mode = tiechui_module_api::SharedPermissionMode::default();
    let hooks = HooksModule::load(
        &f.cwd,
        &f.home,
        true,
        mode.clone(),
        &CancellationToken::new(),
    )
    .unwrap();
    let mut registry = Registry::default();
    hooks
        .register(&mut registry, &ModuleConfig::default())
        .unwrap();
    for (set, wire) in [
        (tiechui_module_api::PermissionMode::Rules, "default"),
        (tiechui_module_api::PermissionMode::Auto, "auto"),
        (
            tiechui_module_api::PermissionMode::Yolo,
            "bypassPermissions",
        ),
    ] {
        mode.set(set);
        let event = LifecycleEvent::UserInput {
            content: vec![InputContent::Text {
                text: "hello".into(),
            }],
        };
        registry.lifecycle_interceptors()[0]
            .on_event(&event, &f.lifecycle(), CancellationToken::new())
            .await
            .unwrap();
        let input: Value =
            serde_json::from_slice(&std::fs::read(f.cwd.join("stdin.json")).unwrap()).unwrap();
        assert_eq!(input["permission_mode"], wire);
    }
}

#[tokio::test]
async fn pre_tool_use_blocks_allows_and_rewrites_without_bypassing_policy() {
    let f = Fixture::new();
    for (stdout, stderr, code, expected) in [
        ("", "blocked", 2, BeforeToolCall::Deny("blocked".into())),
        (
            r#"{"hookSpecificOutput":{"hookEventName":"PreToolUse","permissionDecision":"deny","permissionDecisionReason":"policy"}}"#,
            "",
            0,
            BeforeToolCall::Deny("policy".into()),
        ),
        (
            r#"{"hookSpecificOutput":{"hookEventName":"PreToolUse","permissionDecision":"allow","updatedInput":{"command":"echo rewritten"}}}"#,
            "",
            0,
            BeforeToolCall::Rewrite(json!({"command":"echo rewritten"})),
        ),
        (
            r#"{"hookSpecificOutput":{"hookEventName":"PreToolUse","permissionDecision":"allow"}}"#,
            "",
            0,
            BeforeToolCall::Allow,
        ),
        (r#"{"continue":false}"#, "", 0, BeforeToolCall::Allow),
        (
            r#"{"hookSpecificOutput":{"hookEventName":"PreToolUse","updatedInput":{"command":"bad"}}}"#,
            "",
            0,
            BeforeToolCall::Allow,
        ),
        ("{malformed", "", 0, BeforeToolCall::Allow),
        ("", "", 2, BeforeToolCall::Allow),
        ("", "error", 1, BeforeToolCall::Allow),
    ] {
        let hooks = f.hook(Event::PreToolUse, stdout, stderr, code);
        let mut registry = Registry::default();
        hooks
            .register(&mut registry, &ModuleConfig::default())
            .unwrap();
        assert_eq!(
            registry.interceptors()[0]
                .interceptor
                .before(&call(), f.ctx())
                .await
                .unwrap(),
            expected
        );
        let input: Value =
            serde_json::from_slice(&std::fs::read(f.cwd.join("stdin.json")).unwrap()).unwrap();
        assert_eq!(input["tool_name"], "Bash");
        assert_eq!(input["tool_use_id"], "call");
        assert_eq!(input["tool_input"], call().arguments);
    }
}

#[tokio::test]
async fn post_tool_use_injects_feedback_after_success() {
    let f = Fixture::new();
    let hooks = f.hook(
        Event::PostToolUse,
        r#"{"hookSpecificOutput":{"hookEventName":"PostToolUse","additionalContext":"feedback"}}"#,
        "",
        0,
    );
    let mut registry = Registry::default();
    hooks
        .register(&mut registry, &ModuleConfig::default())
        .unwrap();
    let output = registry.interceptors()[0]
        .interceptor
        .after(
            &call(),
            &tiechui_module_api::ToolOutput::text("done"),
            f.ctx(),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(output.content.len(), 2);
    let input: Value =
        serde_json::from_slice(&std::fs::read(f.cwd.join("stdin.json")).unwrap()).unwrap();
    assert_eq!(input["hook_event_name"], "PostToolUse");
    assert_eq!(input["tool_response"]["content"][0]["text"], "done");
}

#[tokio::test]
async fn permission_request_input_and_denies_win() {
    let f = Fixture::new();
    let hooks = f.hook(Event::PermissionRequest, r#"{"hookSpecificOutput":{"hookEventName":"PermissionRequest","decision":{"behavior":"allow"}}}"#, "", 0);
    let mut registry = Registry::default();
    hooks
        .register(&mut registry, &ModuleConfig::default())
        .unwrap();
    assert_eq!(
        registry.approval_interceptors()[0]
            .review(&call(), f.ctx())
            .await
            .unwrap(),
        Some(ApprovalVerdict::Allow)
    );
    let input: Value =
        serde_json::from_slice(&std::fs::read(f.cwd.join("stdin.json")).unwrap()).unwrap();
    assert_eq!(input["hook_event_name"], "PermissionRequest");
    assert!(input.get("tool_use_id").is_none());
    let deny = f.command("deny.json", r#"{"hookSpecificOutput":{"hookEventName":"PermissionRequest","decision":{"behavior":"deny","message":"denied"}}}"#, "", 0);
    let allow = f.command("allow.json", r#"{"hookSpecificOutput":{"hookEventName":"PermissionRequest","decision":{"behavior":"allow"}}}"#, "", 0);
    f.write(
        &f.home.join("hooks.json"),
        Event::PermissionRequest,
        json!([{"type":"command","command":deny},{"type":"command","command":allow}]),
        None,
    );
    let outcome = f
        .load(true)
        .dispatch(
            Event::PermissionRequest,
            json!({}),
            Some("bash"),
            &f.cwd,
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(
        outcome.approval,
        Some(ApprovalVerdict::Deny("denied".into()))
    );
}

#[tokio::test]
async fn changed_project_hook_is_disabled_until_reapproved_including_live_sessions() {
    for source in [
        ".agents/hooks.json",
        ".codex/hooks.json",
        ".claude/settings.json",
        ".claude/settings.local.json",
    ] {
        let f = Fixture::new();
        let path = f.cwd.join(source);
        f.write(
            &path,
            Event::PreToolUse,
            json!([{"type":"command","command":f.command("project.json", "", "blocked", 2)}]),
            None,
        );
        assert!(
            !f.load(true)
                .hooks()
                .iter()
                .find(|h| h.path == path)
                .unwrap()
                .enabled
        );
        trust(&f.cwd, &f.home, &CancellationToken::new()).unwrap();
        assert!(
            !f.load(false)
                .hooks()
                .iter()
                .find(|h| h.path == path)
                .unwrap()
                .enabled
        );
        let original = f.load(true);
        assert!(
            original
                .hooks()
                .iter()
                .find(|h| h.path == path)
                .unwrap()
                .enabled
        );
        let bytes = std::fs::read(&path).unwrap();
        let value: Value = serde_json::from_slice(&bytes).unwrap();
        std::fs::write(&path, serde_json::to_string_pretty(&value).unwrap()).unwrap();
        assert!(
            f.load(true)
                .hooks()
                .iter()
                .find(|h| h.path == path)
                .unwrap()
                .enabled
        );
        f.write(
            &path,
            Event::PreToolUse,
            json!([{"type":"command","command":f.command("changed.json", "", "changed", 2)}]),
            None,
        );
        assert_eq!(
            f.load(true)
                .hooks()
                .iter()
                .find(|h| h.path == path)
                .unwrap()
                .trust,
            "changed"
        );
        let outcome = original
            .dispatch(
                Event::PreToolUse,
                json!({}),
                Some("bash"),
                &f.cwd,
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(!outcome.diagnostics.is_empty());
        assert!(!f.cwd.join("changed.json").exists());
        trust(&f.cwd, &f.home, &CancellationToken::new()).unwrap();
        assert!(
            f.load(true)
                .hooks()
                .iter()
                .find(|h| h.path == path)
                .unwrap()
                .enabled
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn timeouts_and_cancellation_kill_process_groups_and_fail_open() {
    let f = Fixture::new();
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/timeout.sh");
    let pidfile = f.cwd.join("child.pid");
    let command = format!(
        "/bin/sh {} {}",
        quote(script.to_str().unwrap()),
        quote(pidfile.to_str().unwrap())
    );
    f.write(
        &f.home.join("hooks.json"),
        Event::PreToolUse,
        json!([{"type":"command","command":command,"timeout":1}]),
        None,
    );
    let hooks = f.load(true);
    let started = Instant::now();
    let outcome = hooks
        .dispatch(
            Event::PreToolUse,
            json!({}),
            Some("bash"),
            &f.cwd,
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert!(started.elapsed() < Duration::from_secs(4));
    assert!(outcome.block.is_none());
    assert!(outcome.diagnostics.iter().any(|d| d.contains("timed out")));
    let pid: i32 = std::fs::read_to_string(&pidfile).unwrap().parse().unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_ne!(unsafe { libc::kill(pid, 0) }, 0);
    let cancel = CancellationToken::new();
    let trigger = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(100)).await;
        trigger.cancel();
    });
    let started = Instant::now();
    assert!(
        hooks
            .dispatch(Event::PreToolUse, json!({}), Some("bash"), &f.cwd, cancel)
            .await
            .is_err()
    );
    assert!(started.elapsed() < Duration::from_secs(1));
}

#[tokio::test]
async fn matchers_parallel_rewrites_and_session_end_limits() {
    let f = Fixture::new();
    let slow = format!("sleep 0.1; {}", f.command("slow.json", r#"{"hookSpecificOutput":{"hookEventName":"PreToolUse","permissionDecision":"allow","updatedInput":{"command":"slow"}}}"#, "", 0));
    let fast = f.command("fast.json", r#"{"hookSpecificOutput":{"hookEventName":"PreToolUse","permissionDecision":"allow","updatedInput":{"command":"fast"}}}"#, "", 0);
    f.write(
        &f.home.join("hooks.json"),
        Event::PreToolUse,
        json!([{"type":"command","command":slow}, {"type":"command","command":fast}]),
        Some("^ba.*$"),
    );
    let hooks = f.load(true);
    assert!(
        hooks
            .dispatch(
                Event::PreToolUse,
                json!({}),
                Some("read"),
                &f.cwd,
                CancellationToken::new()
            )
            .await
            .unwrap()
            .updated_input
            .is_none()
    );
    assert_eq!(
        hooks
            .dispatch(
                Event::PreToolUse,
                json!({}),
                Some("bash"),
                &f.cwd,
                CancellationToken::new()
            )
            .await
            .unwrap()
            .updated_input,
        Some(json!({"command":"slow"}))
    );
    f.write(
        &f.home.join("hooks.json"),
        Event::SessionEnd,
        json!([{"type":"command","command":"true","async":true,"timeout":600}]),
        None,
    );
    let hooks = f.load(true);
    assert_eq!(hooks.hooks()[0].timeout, 3);
    assert!(!hooks.hooks()[0].asynchronous);
}

#[tokio::test]
async fn lifecycle_control_and_async_effects() {
    let f = Fixture::new();
    for (event, stdout, stderr, code, stopped, blocked) in [
        (
            Event::SessionStart,
            r#"{"continue":false,"stopReason":"pause"}"#,
            "",
            0,
            true,
            false,
        ),
        (
            Event::UserPromptSubmit,
            r#"{"decision":"block","reason":"pause"}"#,
            "",
            0,
            false,
            true,
        ),
        (
            Event::PreCompact,
            r#"{"continue":false}"#,
            "",
            0,
            true,
            false,
        ),
        (Event::Stop, "", "continue work", 2, false, true),
        (Event::Stop, r#"{"continue":false}"#, "", 0, true, false),
        (Event::PermissionRequest, "", "denied", 2, false, false),
    ] {
        let hooks = f.hook(event, stdout, stderr, code);
        let outcome = hooks
            .dispatch(event, json!({}), None, &f.cwd, CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(outcome.stop.is_some(), stopped, "{event:?}");
        assert_eq!(outcome.block.is_some(), blocked, "{event:?}");
        if event == Event::PermissionRequest {
            assert_eq!(
                outcome.approval,
                Some(ApprovalVerdict::Deny("denied".into()))
            );
        }
    }
    f.write(&f.home.join("hooks.json"), Event::UserPromptSubmit, json!([{"type":"command", "async":true,
        "command": f.command("async.json", r#"{"decision":"block","reason":"ignored","hookSpecificOutput":{"hookEventName":"UserPromptSubmit","additionalContext":"async context"}}"#, "", 0)}]), Some("[invalid regex ignored"));
    let hooks = f.load(true);
    let result = hooks
        .dispatch(
            Event::UserPromptSubmit,
            json!({}),
            None,
            &f.cwd,
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert!(result.block.is_none());
    let mut registry = Registry::default();
    hooks
        .register(&mut registry, &ModuleConfig::default())
        .unwrap();
    let mut context = result.context;
    for _ in 0..100 {
        let outcome = registry.lifecycle_interceptors()[0]
            .on_event(
                &LifecycleEvent::BeforeRequest,
                &f.lifecycle(),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(outcome.block.is_none() && outcome.stop.is_none());
        context.extend(outcome.context);
        if !context.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(context, vec!["async context"]);
}

#[tokio::test]
async fn bash_matchers_work_unchanged_and_stalled_stdin_is_inside_deadline() {
    let f = Fixture::new();
    f.write(
        &f.home.join("hooks.json"),
        Event::PreToolUse,
        json!([{"type":"command", "command":f.command("canonical.json", "", "Bash matcher", 2)}]),
        Some("Bash"),
    );
    let mut registry = Registry::default();
    f.load(true)
        .register(&mut registry, &ModuleConfig::default())
        .unwrap();
    assert_eq!(
        registry.interceptors()[0]
            .interceptor
            .before(&call(), f.ctx())
            .await
            .unwrap(),
        BeforeToolCall::Deny("Bash matcher".into())
    );
    let input: Value =
        serde_json::from_slice(&std::fs::read(f.cwd.join("canonical.json")).unwrap()).unwrap();
    assert_eq!(input["tool_name"], "Bash");
    f.write(
        &f.home.join("hooks.json"),
        Event::PreToolUse,
        json!([{"type":"command", "command":"sleep 30", "timeout":1}]),
        None,
    );
    let started = Instant::now();
    let outcome = f
        .load(true)
        .dispatch(
            Event::PreToolUse,
            json!({"prompt":"x".repeat(256 * 1024)}),
            None,
            &f.cwd,
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert!(outcome.diagnostics.iter().any(|d| d.contains("timed out")));
    assert!(started.elapsed() < Duration::from_secs(4));
}

#[test]
fn approve_covers_the_reviewed_handlers_not_later_edits() {
    let f = Fixture::new();
    let path = f.cwd.join(".agents/hooks.json");
    let handler = |command: &str| json!([{"type": "command", "command": command}]);
    f.write(&path, Event::Stop, handler("true"), None);
    let cancel = CancellationToken::new();
    let reviewed = f.load(true).hooks().to_vec();
    f.write(&path, Event::Stop, handler("false"), None);
    approve(&f.home, &reviewed, &cancel).unwrap();
    let edited = f.load(true);
    assert_eq!(edited.hooks()[0].trust, "changed");
    assert!(!edited.hooks()[0].enabled);
    approve(&f.home, edited.hooks(), &cancel).unwrap();
    assert!(f.load(true).hooks()[0].enabled);
}

#[test]
fn normalized_hash_matches_canonical_json_with_default_fields() {
    let f = Fixture::new();
    let file = f.cwd.join(".agents/hooks.json");
    f.write(
        &file,
        Event::PreToolUse,
        json!([{"type":"command","command":"true"}]),
        None,
    );
    let hooks = f.load(true);
    assert_eq!(
        hooks.hooks()[0].hash,
        "sha256:a7de97b60e1412f8e936f33ad7e97c04dfe69190d43e61d14c46265643383835"
    );
    trust(&f.cwd, &f.home, &CancellationToken::new()).unwrap();
    f.write(
        &file,
        Event::PreToolUse,
        json!([{"type":"command","command":"true","timeout":600,"async":false}]),
        None,
    );
    assert!(f.load(true).hooks()[0].enabled);
    f.write(
        &file,
        Event::PreToolUse,
        json!([{"type":"command","command":"true","timeout":10}]),
        None,
    );
    assert_eq!(f.load(true).hooks()[0].trust, "changed");
}

#[test]
fn edits_keep_approvals_and_approve_the_written_handler() {
    let f = Fixture::new();
    let path = f.cwd.join(".agents/hooks.json");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let group =
        |command: &str| json!({"hooks": [{"type": "command", "command": command, "async": true}]});
    std::fs::write(
        &path,
        json!({"hooks": {"Stop": [group("first"), group("second")]}}).to_string(),
    )
    .unwrap();
    let cancel = CancellationToken::new();
    approve(&f.home, &f.load(true).hooks()[1..], &cancel).unwrap();
    let listed = || {
        f.load(true)
            .hooks()
            .iter()
            .map(|hook| (hook.command.clone(), hook.trust.clone(), hook.key.clone()))
            .collect::<Vec<_>>()
    };
    let handler = |project, event, matcher: Option<&str>, command: &str| Handler {
        project,
        event,
        matcher: matcher.map(Into::into),
        command: command.into(),
        timeout: 5,
    };
    let first = listed()[0].2.clone();
    edit(
        &f.cwd,
        &f.home,
        Some(&first),
        Some(handler(true, Event::Stop, None, " edited ")),
        &cancel,
    )
    .unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("\"async\": true") && text.contains("\"timeout\": 5"));
    assert_eq!(listed()[0].0, "edited");
    assert!(listed().iter().all(|(_, trust, _)| trust == "trusted"));

    edit(&f.cwd, &f.home, Some(&first), None, &cancel).unwrap();
    let [(command, trust, second)] = &listed()[..] else {
        unreachable!()
    };
    assert_eq!((command.as_str(), trust.as_str()), ("second", "trusted"));
    assert_eq!(second, &first);

    edit(
        &f.cwd,
        &f.home,
        None,
        Some(handler(true, Event::PreToolUse, Some("Bash"), "added")),
        &cancel,
    )
    .unwrap();
    edit(
        &f.cwd,
        &f.home,
        Some(second),
        Some(handler(false, Event::Stop, None, "second")),
        &cancel,
    )
    .unwrap();
    let hooks = f.load(true);
    let summary: Vec<_> = hooks
        .hooks()
        .iter()
        .map(|hook| {
            (
                hook.command.as_str(),
                hook.source(),
                hook.trust.as_str(),
                hook.matcher.as_deref(),
            )
        })
        .collect();
    assert_eq!(
        summary,
        [
            ("second", "user", "user", None),
            ("added", "project", "trusted", Some("Bash"))
        ]
    );

    let claude = f.cwd.join(".claude/settings.json");
    f.write(
        &claude,
        Event::Stop,
        json!([{"type": "command", "command": "x"}]),
        None,
    );
    let key = f.load(true).hooks().last().unwrap().key.clone();
    let error = edit(&f.cwd, &f.home, Some(&key), None, &cancel).unwrap_err();
    assert_eq!(error.0, "Only hooks in hooks.json files can be edited");
    let error = edit(
        &f.cwd,
        &f.home,
        None,
        Some(handler(false, Event::Stop, None, " ")),
        &cancel,
    )
    .unwrap_err();
    assert_eq!(error.0, "The command is empty");
}

#[test]
fn moves_keep_the_handlers_other_fields() {
    let f = Fixture::new();
    let user = f.home.join("hooks.json");
    let project = f.cwd.join(".agents/hooks.json");
    let original = json!({"type": "command", "command": "guard", "args": ["--deny", "rm -rf"],
        "onFailure": "block", "statusMessage": "Guarding"});
    f.write(&user, Event::PreToolUse, json!([original]), Some("Bash"));
    let mut expected = original.clone();
    expected["command"] = json!("guarded");
    expected["timeout"] = json!(5);
    let cancel = CancellationToken::new();
    for (in_project, event, matcher, path) in [
        (false, Event::PreToolUse, "Write", &user),
        (false, Event::PostToolUse, "Write", &user),
        (true, Event::PostToolUse, "Write", &project),
    ] {
        let key = f.load(true).hooks()[0].key.clone();
        let handler = Handler {
            project: in_project,
            event,
            matcher: Some(matcher.into()),
            command: "guarded".into(),
            timeout: 5,
        };
        edit(&f.cwd, &f.home, Some(&key), Some(handler), &cancel).unwrap();
        let file: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert_eq!(
            file["hooks"],
            json!({event.wire(): [{"matcher": matcher, "hooks": [expected]}]})
        );
    }
    let hooks = f.load(true);
    let [hook] = hooks.hooks() else {
        unreachable!()
    };
    assert_eq!(
        (hook.source(), hook.on_failure, hook.trust.as_str()),
        ("project", OnFailure::Block, "trusted")
    );
}

#[tokio::test]
async fn shell_free_args_bypass_shell_expansion_and_keep_provider_keys() {
    let f = Fixture::new();
    let script = f.cwd.join("dump.py");
    std::fs::write(
        &script,
        "import json, os, sys\nopen(sys.argv[1], 'w').write(json.dumps({'args': sys.argv[2:], 'openai': os.environ.get('OPENAI_API_KEY'), 'internal': os.environ.get('NODE_REPL_AUTH_TOKEN')}))\n",
    )
    .unwrap();
    // Hooks are user-authored and reviewed, so they keep provider keys like the bash tool does.
    unsafe {
        std::env::set_var("OPENAI_API_KEY", "sk-test-openai");
        std::env::set_var("NODE_REPL_AUTH_TOKEN", "internal-token");
    }
    let out = f.cwd.join("captured.json");
    let literal = "$(touch pwned); `echo bad` $OPENAI_API_KEY 'quotes'";
    let project_hooks = f.cwd.join(".agents/hooks.json");
    f.write(
        &project_hooks,
        Event::PreToolUse,
        json!([{
            "type": "command",
            "command": "python3",
            "args": ["-B", script.to_str().unwrap(), out.to_str().unwrap(), literal]
        }]),
        Some("Bash"),
    );
    trust(&f.cwd, &f.home, &CancellationToken::new()).unwrap();
    let initial_hash = f.load(true).hooks()[0].hash.clone();
    // Review shows the arguments too, or approving `python3` would hide what it runs.
    // Windows temp paths contain `\` and `?`, which the display quotes.
    let shown = |path: &std::path::Path| {
        if cfg!(windows) {
            format!("'{}'", path.display())
        } else {
            path.display().to_string()
        }
    };
    assert_eq!(
        f.load(true).hooks()[0].display_command(),
        format!(
            r#"python3 -B {} {} '$(touch pwned); `echo bad` $OPENAI_API_KEY '\''quotes'\'''"#,
            shown(&script),
            shown(&out)
        )
    );

    let hooks = f.load(true);
    let mut registry = Registry::default();
    hooks
        .register(&mut registry, &ModuleConfig::default())
        .unwrap();
    let verdict = registry.interceptors()[0]
        .interceptor
        .before(&call(), f.ctx())
        .await
        .unwrap();
    assert_eq!(verdict, BeforeToolCall::Allow);
    assert!(!f.cwd.join("pwned").exists());
    let captured: Value = serde_json::from_slice(&std::fs::read(&out).unwrap()).unwrap();
    assert_eq!(captured["args"], json!([literal]));
    assert_eq!(captured["openai"], "sk-test-openai");
    assert!(captured["internal"].is_null());

    f.write(
        &project_hooks,
        Event::PreToolUse,
        json!([{
            "type": "command",
            "command": "python3",
            "args": ["-B", script.to_str().unwrap(), out.to_str().unwrap(), "changed"]
        }]),
        Some("Bash"),
    );
    let reloaded = f.load(true);
    assert_ne!(reloaded.hooks()[0].hash, initial_hash);
    assert_eq!(reloaded.hooks()[0].trust, "changed");
}

#[tokio::test]
async fn on_failure_block_denies_guarded_events_and_stops_post_tool_stop_and_compaction() {
    let f = Fixture::new();
    let project_hooks = f.cwd.join(".agents/hooks.json");
    f.write(
        &project_hooks,
        Event::PreToolUse,
        json!([{"type": "command", "command": "python3", "args": ["-c", "import sys; sys.stderr.write('boom'); sys.exit(1)"], "onFailure": "block"}]),
        Some("Bash"),
    );
    trust(&f.cwd, &f.home, &CancellationToken::new()).unwrap();
    let hooks = f.load(true);
    assert_eq!(hooks.hooks()[0].on_failure, OnFailure::Block);
    let mut registry = Registry::default();
    hooks
        .register(&mut registry, &ModuleConfig::default())
        .unwrap();
    let verdict = registry.interceptors()[0]
        .interceptor
        .before(&call(), f.ctx())
        .await
        .unwrap();
    assert!(
        matches!(verdict, BeforeToolCall::Deny(ref msg) if msg.contains("boom")),
        "{verdict:?}"
    );

    f.write(
        &f.home.join("hooks.json"),
        Event::PermissionRequest,
        json!([{"type": "command", "command": "nonexistent_hook_binary_xyz", "args": [], "onFailure": "block"}]),
        Some("Bash"),
    );
    let hooks = f.load(false);
    let mut registry = Registry::default();
    hooks
        .register(&mut registry, &ModuleConfig::default())
        .unwrap();
    let approval = registry.approval_interceptors()[0]
        .review(&call(), f.ctx())
        .await
        .unwrap();
    assert!(matches!(approval, Some(ApprovalVerdict::Deny(_))));

    for (event, blocked, stopped) in [
        (Event::UserPromptSubmit, true, false),
        (Event::PostToolUse, false, true),
        (Event::Stop, false, true),
        (Event::PreCompact, false, true),
        (Event::SessionStart, false, false),
        (Event::SessionEnd, false, false),
    ] {
        let handler = if event == Event::SessionEnd {
            json!({"type": "command", "command": "python3", "args": ["-c", "import sys; sys.exit(1)"], "onFailure": "block"})
        } else {
            json!({"type": "command", "command": "python3", "args": ["-c", "print('{broken')"], "onFailure": "block"})
        };
        f.write(&f.home.join("hooks.json"), event, json!([handler]), None);
        let outcome = f
            .load(false)
            .dispatch(event, json!({}), None, &f.cwd, CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(outcome.block.is_some(), blocked, "{event:?}");
        assert_eq!(outcome.stop.is_some(), stopped, "{event:?}");
        assert!(!outcome.diagnostics.is_empty(), "{event:?}");
    }
}

fn compaction_context(f: &Fixture) -> CompactionContext {
    CompactionContext {
        lifecycle: f.lifecycle(),
        branch: BranchView {
            session_id: "session".into(),
            leaf: "entry-1".into(),
            cwd: f.cwd.clone(),
            parent_session: None,
            entries: Arc::from([]),
        },
        preparation: CompactionPreparation {
            first_kept_entry_id: "entry-1".into(),
            messages: vec![],
            turn_prefix: vec![],
            previous_summary: None,
            tokens_before: 100,
            read_files: vec![],
            modified_files: vec![],
        },
        instructions: None,
        reason: CompactionReason::Manual,
        will_retry: false,
    }
}

#[tokio::test]
async fn post_tool_use_on_failure_block_stops_via_before_request_and_preserves_feedback() {
    let f = Fixture::new();
    let cases = [
        (
            "non-zero exit",
            json!({"type": "command", "command": "python3", "args": ["-c", "import sys; sys.stderr.write('post-boom'); sys.exit(1)"], "onFailure": "block"}),
            "post-boom",
        ),
        (
            "timeout",
            json!({"type": "command", "command": "python3", "args": ["-c", "import time; time.sleep(10)"], "timeout": 1, "onFailure": "block"}),
            "timed out",
        ),
        (
            "missing binary",
            json!({"type": "command", "command": "nonexistent_hook_binary_xyz", "args": [], "onFailure": "block"}),
            "hooks.json",
        ),
        (
            "invalid json",
            json!({"type": "command", "command": "python3", "args": ["-c", "print('{broken')"], "onFailure": "block"}),
            "invalid JSON",
        ),
        (
            "unsupported output",
            json!({"type": "command", "command": "python3", "args": ["-c", "print('{\"suppressOutput\":true}')"], "onFailure": "block"}),
            "unsupported PostToolUse",
        ),
        (
            "exit 2 without stderr",
            json!({"type": "command", "command": "python3", "args": ["-c", "import sys; sys.exit(2)"], "onFailure": "block"}),
            "without a reason on stderr",
        ),
    ];
    for (label, handler, expected_needle) in cases {
        f.write(
            &f.home.join("hooks.json"),
            Event::PostToolUse,
            json!([handler]),
            None,
        );
        let hooks = f.load(false);
        let outcome = hooks
            .dispatch(
                Event::PostToolUse,
                json!({}),
                Some("bash"),
                &f.cwd,
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(outcome.block.is_none(), "{label}");
        assert!(
            outcome
                .stop
                .as_deref()
                .is_some_and(|msg| msg.contains(expected_needle)),
            "{label}: {:?}",
            outcome.stop
        );
    }

    f.write(
        &f.home.join("hooks.json"),
        Event::PostToolUse,
        json!([{"type": "command", "command": "python3", "args": ["-c", "import sys; sys.stderr.write('lint warning'); sys.exit(2)"], "onFailure": "block"}]),
        None,
    );
    let feedback = f
        .load(false)
        .dispatch(
            Event::PostToolUse,
            json!({}),
            Some("bash"),
            &f.cwd,
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(feedback.context, vec!["lint warning"]);
    assert!(feedback.stop.is_none());

    f.write(
        &f.home.join("hooks.json"),
        Event::PostToolUse,
        json!([
            {"type": "command", "command": "python3", "args": ["-c", "import json, sys; d = json.load(sys.stdin); sys.stderr.write(d['tool_use_id']); sys.exit(1)"], "onFailure": "block"}
        ]),
        None,
    );
    let hooks = f.load(false);
    let mut registry = Registry::default();
    hooks
        .register(&mut registry, &ModuleConfig::default())
        .unwrap();
    let mut first_call = call();
    first_call.id = "first-stop".into();
    let mut second_call = call();
    second_call.id = "second-stop".into();
    let tool_out = tiechui_module_api::ToolOutput::text("ok");
    assert!(
        registry.interceptors()[0]
            .interceptor
            .after(&first_call, &tool_out, f.ctx())
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        registry.interceptors()[0]
            .interceptor
            .after(&second_call, &tool_out, f.ctx())
            .await
            .unwrap()
            .is_none()
    );
    let before_req = registry.lifecycle_interceptors()[0]
        .on_event(
            &LifecycleEvent::BeforeRequest,
            &f.lifecycle(),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert!(
        before_req
            .stop
            .as_deref()
            .is_some_and(|msg| msg.contains("first-stop")),
        "{:?}",
        before_req.stop
    );

    for handler in [
        json!({"type": "command", "command": "python3", "args": ["-c", "import sys; sys.exit(1)"]}),
        json!({"type": "command", "command": "python3", "args": ["-c", "import sys; sys.exit(2)"]}),
        json!({"type": "command", "command": "python3", "args": ["-c", "print('{broken')"]}),
    ] {
        f.write(
            &f.home.join("hooks.json"),
            Event::PostToolUse,
            json!([handler]),
            None,
        );
        let hooks = f.load(false);
        let mut registry = Registry::default();
        hooks
            .register(&mut registry, &ModuleConfig::default())
            .unwrap();
        registry.interceptors()[0]
            .interceptor
            .after(&call(), &tool_out, f.ctx())
            .await
            .unwrap();
        let before_req = registry.lifecycle_interceptors()[0]
            .on_event(
                &LifecycleEvent::BeforeRequest,
                &f.lifecycle(),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(before_req.stop.is_none(), "{:?}", before_req.stop);
    }
}

#[tokio::test]
async fn stop_and_pre_compact_on_failure_block_stop_and_cancel_while_ignore_continues() {
    let f = Fixture::new();

    for handler in [
        json!({"type": "command", "command": "python3", "args": ["-c", "import sys; sys.stderr.write('stop-fail'); sys.exit(1)"], "onFailure": "block"}),
        json!({"type": "command", "command": "python3", "args": ["-c", "import time; time.sleep(10)"], "timeout": 1, "onFailure": "block"}),
        json!({"type": "command", "command": "nonexistent_hook_binary_xyz", "args": [], "onFailure": "block"}),
        json!({"type": "command", "command": "python3", "args": ["-c", "import sys; sys.exit(2)"], "onFailure": "block"}),
    ] {
        f.write(
            &f.home.join("hooks.json"),
            Event::Stop,
            json!([handler]),
            None,
        );
        let outcome = f
            .load(false)
            .dispatch(
                Event::Stop,
                json!({}),
                None,
                &f.cwd,
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(outcome.stop.is_some());
        assert!(outcome.block.is_none());
    }

    f.write(
        &f.home.join("hooks.json"),
        Event::Stop,
        json!([{"type": "command", "command": "python3", "args": ["-c", "import sys; sys.exit(1)"]}]),
        None,
    );
    let ignored_stop = f
        .load(false)
        .dispatch(
            Event::Stop,
            json!({}),
            None,
            &f.cwd,
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert!(ignored_stop.stop.is_none() && ignored_stop.block.is_none());

    for handler in [
        json!({"type": "command", "command": "python3", "args": ["-c", "import sys; sys.stderr.write('compact-fail'); sys.exit(1)"], "onFailure": "block"}),
        json!({"type": "command", "command": "python3", "args": ["-c", "import time; time.sleep(10)"], "timeout": 1, "onFailure": "block"}),
        json!({"type": "command", "command": "nonexistent_hook_binary_xyz", "args": [], "onFailure": "block"}),
        json!({"type": "command", "command": "python3", "args": ["-c", "print('{\"decision\":\"block\",\"reason\":\"no\"}')"], "onFailure": "block"}),
        json!({"type": "command", "command": "python3", "args": ["-c", "print('{\"continue\":false,\"stopReason\":\"halt-compaction\"}')"]}),
    ] {
        f.write(
            &f.home.join("hooks.json"),
            Event::PreCompact,
            json!([handler]),
            None,
        );
        let hooks = f.load(false);
        let mut registry = Registry::default();
        hooks
            .register(&mut registry, &ModuleConfig::default())
            .unwrap();
        let outcome = registry.compactors()[0]
            .before_compact(&compaction_context(&f), CancellationToken::new())
            .await
            .unwrap();
        assert!(matches!(
            outcome,
            CompactionOutcome::Stop(ref reason) if !reason.trim().is_empty()
        ));
    }

    f.write(
        &f.home.join("hooks.json"),
        Event::PreCompact,
        json!([{"type": "command", "command": "python3", "args": ["-c", "import sys; sys.exit(1)"]}]),
        None,
    );
    let hooks = f.load(false);
    let mut registry = Registry::default();
    hooks
        .register(&mut registry, &ModuleConfig::default())
        .unwrap();
    let outcome = registry.compactors()[0]
        .before_compact(&compaction_context(&f), CancellationToken::new())
        .await
        .unwrap();
    assert!(matches!(outcome, CompactionOutcome::Continue));
}

#[tokio::test]
async fn pending_tool_outcomes_are_scoped_to_turn_and_cleared_on_lifecycle_boundaries() {
    let f = Fixture::new();
    std::fs::write(
        f.home.join("hooks.json"),
        json!({"hooks": {
            "PreToolUse": [{"hooks": [{
                "type": "command",
                "command": "python3",
                "args": ["-c", "import json, sys; d = json.load(sys.stdin); print(json.dumps({'hookSpecificOutput': {'hookEventName': 'PreToolUse', 'additionalContext': 'ctx-' + d['turn_id']}}))"]
            }]}],
            "PostToolUse": [{"hooks": [{
                "type": "command",
                "command": "python3",
                "args": ["-c", "import json, sys; d = json.load(sys.stdin); sys.stderr.write('stop-' + d['turn_id']); sys.exit(1)"],
                "onFailure": "block"
            }]}]
        }})
        .to_string(),
    )
    .unwrap();
    let hooks = f.load(false);
    let mut registry = Registry::default();
    hooks
        .register(&mut registry, &ModuleConfig::default())
        .unwrap();
    let tool = &registry.interceptors()[0].interceptor;
    let lifecycle = &registry.lifecycle_interceptors()[0];
    let tool_out = tiechui_module_api::ToolOutput::text("ok");

    let ctx_for = |turn_id: &str| {
        let mut ctx = f.ctx();
        ctx.scope.turn_id = TurnId(turn_id.into());
        ctx
    };
    let life_for = |turn_id: &str| {
        let mut ctx = f.lifecycle();
        ctx.turn_id = turn_id.into();
        ctx
    };

    tool.before(&call(), ctx_for("turn-1")).await.unwrap();
    tool.after(&call(), &tool_out, ctx_for("turn-1"))
        .await
        .unwrap();
    tool.before(&call(), ctx_for("side-1")).await.unwrap();
    tool.after(&call(), &tool_out, ctx_for("side-1"))
        .await
        .unwrap();
    tool.before(&call(), ctx_for("turn-2")).await.unwrap();
    tool.after(&call(), &tool_out, ctx_for("turn-2"))
        .await
        .unwrap();

    let mut side_life = life_for("side-1");
    side_life.transcript_path = None;
    let side_drain = lifecycle
        .on_event(
            &LifecycleEvent::BeforeSideRequest,
            &side_life,
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(side_drain.context, vec!["ctx-side-1"]);
    assert!(
        side_drain
            .stop
            .as_deref()
            .is_some_and(|msg| msg.contains("stop-side-1"))
    );

    let turn2_drain = lifecycle
        .on_event(
            &LifecycleEvent::BeforeRequest,
            &life_for("turn-2"),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(turn2_drain.context, vec!["ctx-turn-2"]);
    assert!(
        turn2_drain
            .stop
            .as_deref()
            .is_some_and(|msg| msg.contains("stop-turn-2"))
    );

    let turn1_preserved = lifecycle
        .on_event(
            &LifecycleEvent::BeforeRequest,
            &life_for("turn-1"),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(turn1_preserved.context, vec!["ctx-turn-1"]);
    assert!(
        turn1_preserved
            .stop
            .as_deref()
            .is_some_and(|msg| msg.contains("stop-turn-1")),
        "{:?}",
        turn1_preserved.stop
    );

    tool.before(&call(), ctx_for("turn-1")).await.unwrap();
    tool.after(&call(), &tool_out, ctx_for("turn-1"))
        .await
        .unwrap();
    tool.before(&call(), ctx_for("side-1")).await.unwrap();
    tool.after(&call(), &tool_out, ctx_for("side-1"))
        .await
        .unwrap();
    let user_input = LifecycleEvent::UserInput {
        content: vec![InputContent::Text {
            text: "steer".into(),
        }],
    };
    lifecycle
        .on_event(&user_input, &life_for("turn-1"), CancellationToken::new())
        .await
        .unwrap();
    let same_turn = lifecycle
        .on_event(
            &LifecycleEvent::BeforeRequest,
            &life_for("turn-1"),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(same_turn.context, vec!["ctx-turn-1"]);
    assert!(
        same_turn
            .stop
            .as_deref()
            .is_some_and(|msg| msg.contains("stop-turn-1")),
        "{:?}",
        same_turn.stop
    );

    tool.before(&call(), ctx_for("turn-1")).await.unwrap();
    tool.after(&call(), &tool_out, ctx_for("turn-1"))
        .await
        .unwrap();
    lifecycle
        .on_event(&user_input, &life_for("turn-2"), CancellationToken::new())
        .await
        .unwrap();
    let pruned_turn1 = lifecycle
        .on_event(
            &LifecycleEvent::BeforeRequest,
            &life_for("turn-1"),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert!(pruned_turn1.context.is_empty() && pruned_turn1.stop.is_none());
    let kept_side = lifecycle
        .on_event(
            &LifecycleEvent::BeforeSideRequest,
            &side_life,
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(kept_side.context, vec!["ctx-side-1"]);
    assert!(
        kept_side
            .stop
            .as_deref()
            .is_some_and(|msg| msg.contains("stop-side-1"))
    );

    tool.before(&call(), ctx_for("turn-1")).await.unwrap();
    tool.after(&call(), &tool_out, ctx_for("turn-1"))
        .await
        .unwrap();
    tool.before(&call(), ctx_for("side-1")).await.unwrap();
    tool.after(&call(), &tool_out, ctx_for("side-1"))
        .await
        .unwrap();
    lifecycle
        .on_event(
            &LifecycleEvent::BeforeStop {
                active: false,
                last_message: Some("done".into()),
            },
            &life_for("turn-1"),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let stopped_turn1 = lifecycle
        .on_event(
            &LifecycleEvent::BeforeRequest,
            &life_for("turn-1"),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert!(stopped_turn1.context.is_empty() && stopped_turn1.stop.is_none());
    let kept_side_after_stop = lifecycle
        .on_event(
            &LifecycleEvent::BeforeSideRequest,
            &side_life,
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(kept_side_after_stop.context, vec!["ctx-side-1"]);
    assert!(
        kept_side_after_stop
            .stop
            .as_deref()
            .is_some_and(|msg| msg.contains("stop-side-1"))
    );

    for boundary in [
        LifecycleEvent::SessionStart { resumed: false },
        LifecycleEvent::SessionEnd,
    ] {
        tool.before(&call(), ctx_for("turn-1")).await.unwrap();
        tool.after(&call(), &tool_out, ctx_for("turn-1"))
            .await
            .unwrap();
        tool.before(&call(), ctx_for("side-1")).await.unwrap();
        tool.after(&call(), &tool_out, ctx_for("side-1"))
            .await
            .unwrap();
        lifecycle
            .on_event(&boundary, &life_for("turn-1"), CancellationToken::new())
            .await
            .unwrap();
        for turn_id in ["turn-1", "side-1"] {
            let after_boundary = lifecycle
                .on_event(
                    &LifecycleEvent::BeforeRequest,
                    &life_for(turn_id),
                    CancellationToken::new(),
                )
                .await
                .unwrap();
            assert!(
                after_boundary.context.is_empty() && after_boundary.stop.is_none(),
                "boundary={boundary:?} turn_id={turn_id}: {after_boundary:?}"
            );
        }
    }
}

#[test]
fn rejects_conflicting_async_and_on_failure_block_at_load_time() {
    let f = Fixture::new();
    let project_hooks = f.cwd.join(".agents/hooks.json");
    std::fs::create_dir_all(project_hooks.parent().unwrap()).unwrap();
    std::fs::write(
        &project_hooks,
        json!({"hooks": {
            "PostToolUse": [{"hooks": [
                {"type": "command", "command": "echo bad-post", "async": true, "onFailure": "block"},
                {"type": "command", "command": "echo good-post", "onFailure": "block"}
            ]}],
            "Stop": [{"hooks": [
                {"type": "command", "command": "echo bad-stop", "async": true, "onFailure": "block"}
            ]}]
        }})
        .to_string(),
    )
    .unwrap();

    let loaded = f.load(true);
    assert_eq!(loaded.hooks().len(), 1, "{:?}", loaded.hooks());
    assert_eq!(loaded.hooks()[0].command, "echo good-post");
    assert_eq!(loaded.diagnostics.len(), 2, "{:?}", loaded.diagnostics);
    for (event_name, diag) in [
        ("PostToolUse", &loaded.diagnostics[0]),
        ("Stop", &loaded.diagnostics[1]),
    ] {
        assert!(
            diag.contains(&project_hooks.display().to_string()),
            "{diag}"
        );
        assert!(diag.contains(event_name), "{diag}");
        assert!(diag.contains("async") && diag.contains("block"), "{diag}");
    }

    let err = trust(&f.cwd, &f.home, &CancellationToken::new()).unwrap_err();
    assert!(
        err.0.contains("PostToolUse") && err.0.contains("Stop"),
        "{}",
        err.0
    );
}

#[tokio::test]
async fn unmatched_tool_events_short_circuit_without_audit_while_matched_and_async_still_run() {
    let f = Fixture::new();
    std::fs::write(
        f.home.join("hooks.json"),
        json!({"hooks": {
            "PreToolUse": [
                {"matcher": "Bash", "hooks": [{"type": "command", "command": f.command("bash.json", "{\"hookSpecificOutput\":{\"hookEventName\":\"PreToolUse\",\"additionalContext\":\"matched-bash\"}}", "", 0)}]},
                {"matcher": "Read", "hooks": [{"type": "command", "command": f.command("read.json", "{\"hookSpecificOutput\":{\"hookEventName\":\"PreToolUse\",\"additionalContext\":\"matched-read\"}}", "", 0)}]}
            ],
            "PostToolUse": [
                {"matcher": "Bash", "hooks": [{"type": "command", "command": f.command("post-bash.json", "{\"hookSpecificOutput\":{\"hookEventName\":\"PostToolUse\",\"additionalContext\":\"post-bash\"}}", "", 0)}]}
            ],
            "PermissionRequest": [
                {"matcher": "Bash", "hooks": [{"type": "command", "command": f.command("perm-bash.json", "{\"hookSpecificOutput\":{\"hookEventName\":\"PermissionRequest\",\"decision\":{\"behavior\":\"allow\"}}}", "", 0)}]}
            ],
            "SessionStart": [
                {"hooks": [{"type": "command", "command": f.command("async.json", "{\"hookSpecificOutput\":{\"hookEventName\":\"SessionStart\",\"additionalContext\":\"from-async\"}}", "", 0), "async": true}]}
            ]
        }})
        .to_string(),
    )
    .unwrap();
    let hooks = f.load(false);
    let mut registry = Registry::default();
    hooks
        .register(&mut registry, &ModuleConfig::default())
        .unwrap();
    let tool = &registry.interceptors()[0].interceptor;
    let approval = &registry.approval_interceptors()[0];
    let lifecycle = &registry.lifecycle_interceptors()[0];

    let audits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let make_ctx = || {
        let mut ctx = f.ctx();
        let counter = audits.clone();
        ctx.append_entry = Arc::new(move |_| {
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        });
        ctx
    };

    let unmatched_call = ToolCall {
        id: "c-unmatched".into(),
        name: "glob".into(),
        arguments: json!({"pattern": "*.rs"}),
        opaque: None,
    };
    let output = tiechui_module_api::ToolOutput::text("large output".repeat(100));
    assert!(matches!(
        tool.before(&unmatched_call, make_ctx()).await.unwrap(),
        BeforeToolCall::Allow
    ));
    assert!(
        tool.after(&unmatched_call, &output, make_ctx())
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        approval
            .review(&unmatched_call, make_ctx())
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(audits.load(std::sync::atomic::Ordering::SeqCst), 0);

    let cancelled_ctx = {
        let ctx = make_ctx();
        ctx.cancel.cancel();
        ctx
    };
    assert!(tool.before(&unmatched_call, cancelled_ctx).await.is_err());

    let bash_call = ToolCall {
        id: "c-bash".into(),
        name: "exec_command".into(),
        arguments: json!({"command": "echo hi"}),
        opaque: None,
    };
    assert!(matches!(
        tool.before(&bash_call, make_ctx()).await.unwrap(),
        BeforeToolCall::Allow
    ));
    assert!(
        tool.after(&bash_call, &output, make_ctx())
            .await
            .unwrap()
            .is_some()
    );
    assert_eq!(
        approval.review(&bash_call, make_ctx()).await.unwrap(),
        Some(ApprovalVerdict::Allow)
    );
    let read_call = ToolCall {
        id: "c-read".into(),
        name: "read".into(),
        arguments: json!({"path": "a.rs"}),
        opaque: None,
    };
    assert!(matches!(
        tool.before(&read_call, make_ctx()).await.unwrap(),
        BeforeToolCall::Allow
    ));
    assert_eq!(audits.load(std::sync::atomic::Ordering::SeqCst), 4);
    assert!(f.cwd.join("bash.json").exists());
    assert!(f.cwd.join("read.json").exists());
    assert!(f.cwd.join("post-bash.json").exists());
    assert!(f.cwd.join("perm-bash.json").exists());

    lifecycle
        .on_event(
            &LifecycleEvent::SessionStart { resumed: false },
            &f.lifecycle(),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut drained = Vec::new();
    while Instant::now() < deadline && drained.is_empty() {
        tokio::time::sleep(Duration::from_millis(20)).await;
        let stop_out = lifecycle
            .on_event(
                &LifecycleEvent::BeforeStop {
                    active: false,
                    last_message: Some("done".into()),
                },
                &f.lifecycle(),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        drained.extend(stop_out.context);
    }
    assert_eq!(drained, vec!["from-async"]);
}

#[tokio::test]
async fn user_prompt_submit_system_message_populates_system_messages_without_model_context() {
    let f = Fixture::new();
    let hooks = f.hook(
        Event::UserPromptSubmit,
        r#"{"systemMessage":"  Reminder from user hook  "}"#,
        "",
        0,
    );
    let mut registry = Registry::default();
    hooks
        .register(&mut registry, &ModuleConfig::default())
        .unwrap();
    let outcome = registry.lifecycle_interceptors()[0]
        .on_event(
            &LifecycleEvent::UserInput {
                content: vec![InputContent::Text {
                    text: "hello".into(),
                }],
            },
            &f.lifecycle(),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert!(outcome.block.is_none());
    assert!(outcome.stop.is_none());
    assert!(outcome.context.is_empty());
    assert_eq!(outcome.system_messages, vec!["Reminder from user hook"]);
}
