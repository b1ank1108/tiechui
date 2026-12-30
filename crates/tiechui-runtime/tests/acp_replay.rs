#![allow(clippy::unwrap_used)]

use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use tempfile::TempDir;
use tiechui_module_rewind::store::{SnapshotRecord, Store as RewindStore};
use tiechui_protocol::{
    ApprovalDecision, ApprovalRequest, CommandInfo, CommandKind, DerivedReason, DerivedTurnMarker,
    Event, EventKind, InputContent, InputDelivery, Item, KnownItem, Op, PERMISSION_MODE_EVENT,
    RuntimeCapabilities, SessionEpoch, SteeringMode, SubagentState, SubagentStatus, Submission,
    SubmissionId, ThreadId, TokenUsage, TurnId, TurnStatus,
};
use tiechui_runtime::acp::{
    AcpBackend, AcpConfig, AcpDialect, AcpLaunchSpec, AcpSubagent, AcpTimeouts, CustomApproval,
    InitializeInfo, TextDisposition, ToolState, form_elicitation_as_questions,
    interaction_permission_as_questions,
};
use tiechui_runtime::{
    Backend, BuiltinMcpConfig, Launch, NativeOutcome, Open, Opened, ProjectTrust, SessionConfig,
    StartParams, Started, open_session,
};
use tiechui_session::SessionStore;
use tokio::sync::{broadcast, mpsc};
use tokio_util::sync::CancellationToken;

const FAKE_ACP_SERVER_JS: &str = include_str!("fixtures/fake-acp-server.mjs");

struct AcpRig {
    _root: TempDir,
    home: PathBuf,
    cwd: PathBuf,
    script_path: PathBuf,
    scenario_path: PathBuf,
    log_path: PathBuf,
}

impl AcpRig {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        let cwd = root.path().join("work");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&cwd).unwrap();
        let script_path = root.path().join("fake-acp.mjs");
        let scenario_path = root.path().join("scenario.json");
        let log_path = root.path().join("acp.log");
        std::fs::write(&script_path, FAKE_ACP_SERVER_JS).unwrap();
        Self {
            _root: root,
            home,
            cwd,
            script_path,
            scenario_path,
            log_path,
        }
    }

    fn init_git(&self) {
        let git = |args: &[&str]| {
            let status = Command::new("git")
                .args(args)
                .current_dir(&self.cwd)
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?} failed");
        };
        git(&["init", "-q"]);
        git(&["config", "user.email", "test@example.com"]);
        git(&["config", "user.name", "Test"]);
    }

    fn write_scenario(&self, scenario: &Value) {
        std::fs::write(&self.scenario_path, serde_json::to_vec(scenario).unwrap()).unwrap();
    }

    fn spec(&self) -> AcpLaunchSpec {
        let mut spec = AcpLaunchSpec::new("node", vec![self.script_path.display().to_string()]);
        spec.env_set.push((
            "FAKE_ACP_SCENARIO".into(),
            self.scenario_path.display().to_string(),
        ));
        spec.env_set
            .push(("FAKE_ACP_LOG".into(), self.log_path.display().to_string()));
        spec
    }

    fn config(&self) -> AcpConfig {
        let mut config = AcpConfig::generic(Launch::from_env(), self.spec());
        config.timeouts = AcpTimeouts {
            handshake: Duration::from_millis(800),
            session: Duration::from_secs(5),
            request: Duration::from_secs(5),
            wakeup_idle: Duration::from_millis(120),
        };
        config
    }

    async fn start_backend(&self, resume: Option<String>) -> (AcpBackend, Started) {
        let mut backend = AcpBackend::new(self.config());
        let (started, _) = backend
            .start(StartParams {
                cwd: self.cwd.clone(),
                home: self.cwd.clone(),
                visuals: None,
                model: None,
                mode: None,
                resume,
                resume_at: None,
                env: vec![],
                builtin_mcp: Some(BuiltinMcpConfig {
                    name: "tiechui".into(),
                    url: "http://127.0.0.1:49999/mcp".into(),
                    bearer_token: "test-token".into(),
                }),
                project_trust: ProjectTrust::Trusted,
            })
            .await
            .unwrap();
        (backend, started)
    }

    async fn fork(
        &self,
        last_turn_id: Option<&str>,
        at_tip: bool,
    ) -> Result<NativeOutcome<String>, String> {
        let (mut backend, _) = self.start_backend(None).await;
        let outcome = backend.fork_thread(last_turn_id, at_tip).await;
        backend.shutdown().await;
        outcome
    }

    fn log_entries(&self) -> Vec<Value> {
        std::fs::read_to_string(&self.log_path)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect()
    }

    fn inbound_methods(&self) -> Vec<(String, Value)> {
        self.log_entries()
            .into_iter()
            .filter(|entry| entry["kind"] == "inbound")
            .filter_map(|entry| {
                let msg = &entry["msg"];
                Some((msg["method"].as_str()?.to_owned(), msg.clone()))
            })
            .collect()
    }
}

struct LiveSession {
    opened: Opened,
    submissions: mpsc::Sender<Box<Submission>>,
    events: broadcast::Receiver<Event>,
    shutdown: CancellationToken,
    seq: u64,
}

impl LiveSession {
    async fn start(
        rig: &AcpRig,
        open: Open,
        capabilities: RuntimeCapabilities,
        config: AcpConfig,
        mode: Option<&str>,
    ) -> Result<Self, String> {
        let shutdown = CancellationToken::new();
        let mut session_config = SessionConfig::new(rig.home.clone(), open);
        session_config.mode = mode.map(str::to_owned);
        let opened = open_session(
            "acp",
            capabilities,
            Box::new(AcpBackend::new(config)),
            session_config,
            shutdown.clone(),
        )
        .await?;
        let submissions = opened.handle.submissions.clone();
        let events = opened.handle.events.resubscribe();
        Ok(Self {
            opened,
            submissions,
            events,
            shutdown,
            seq: 0,
        })
    }

    async fn submit(&mut self, op: Op) -> SubmissionId {
        self.seq += 1;
        let id = SubmissionId(format!("sub-{}", self.seq));
        self.submissions
            .send(Box::new(Submission {
                id: id.clone(),
                thread_id: ThreadId(self.opened.id.clone()),
                epoch: SessionEpoch(0),
                op,
            }))
            .await
            .unwrap();
        id
    }

    async fn send_input(&mut self, content: Vec<InputContent>) -> SubmissionId {
        self.submit(Op::UserInput {
            content,
            delivery: InputDelivery::FollowUp,
            client_id: None,
        })
        .await
    }

    async fn send_text(&mut self, text: &str) -> SubmissionId {
        self.send_input(vec![InputContent::Text { text: text.into() }])
            .await
    }

    async fn until(&mut self, pred: impl Fn(&EventKind) -> bool) -> Vec<EventKind> {
        let mut out = Vec::new();
        loop {
            let event = tokio::time::timeout(Duration::from_secs(5), self.events.recv())
                .await
                .expect("timed out waiting for session event")
                .unwrap();
            let hit = pred(&event.event);
            out.push(event.event);
            if hit {
                return out;
            }
        }
    }

    async fn close(self) {
        self.shutdown.cancel();
        let _ = self.opened.handle.task.await;
    }
}

fn acp_capabilities() -> RuntimeCapabilities {
    RuntimeCapabilities {
        steering: SteeringMode::Queue,
        commands: true,
        permissions: true,
        model: true,
        ..RuntimeCapabilities::minimal()
    }
}

#[tokio::test]
async fn streaming_text_thinking_tools_plan_commands_and_usage_map_to_session_events() {
    let rig = AcpRig::new();
    rig.write_scenario(&json!({
        "commandsOnStart": [
            { "name": "plan", "description": "Create an execution plan", "input": { "hint": "[goal]" } },
            { "name": "review", "description": "Review changes" }
        ],
        "turns": [{
            "steps": [
                { "notify": { "params": { "update": {
                    "sessionUpdate": "usage_update",
                    "used": 1200,
                    "size": 1048576
                }}}},
                { "notify": { "params": { "update": {
                    "sessionUpdate": "agent_thought_chunk",
                    "content": { "type": "text", "text": "Inspecting " }
                }}}},
                { "notify": { "params": { "update": {
                    "sessionUpdate": "agent_thought_chunk",
                    "content": { "type": "text", "text": "files..." }
                }}}},
                { "notify": { "params": { "update": {
                    "sessionUpdate": "plan",
                    "entries": [
                        { "content": "Read greeting", "priority": "high", "status": "in_progress" },
                        { "content": "Update greeting", "priority": "medium", "status": "pending" }
                    ]
                }}}},
                { "notify": { "params": { "update": {
                    "sessionUpdate": "tool_call",
                    "toolCallId": "call-read",
                    "kind": "read",
                    "title": "Read src/hello.ts",
                    "status": "in_progress",
                    "locations": [{ "path": "src/hello.ts", "line": 10 }],
                    "rawInput": { "path": "src/hello.ts", "offset": 10, "limit": 5 }
                }}}},
                { "notify": { "params": { "update": {
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": "call-read",
                    "status": "completed",
                    "content": [{ "type": "content", "content": { "type": "text", "text": "export const hi = 1;" } }]
                }}}},
                { "notify": { "params": { "update": {
                    "sessionUpdate": "tool_call",
                    "toolCallId": "call-edit",
                    "kind": "edit",
                    "title": "Edit src/hello.ts",
                    "status": "completed",
                    "content": [{
                        "type": "diff",
                        "path": "src/hello.ts",
                        "oldText": "export const hi = 1;\n",
                        "newText": "export const hi = 2;\n"
                    }]
                }}}},
                { "notify": { "params": { "update": {
                    "sessionUpdate": "tool_call",
                    "toolCallId": "call-exec",
                    "kind": "execute",
                    "title": "npm test",
                    "status": "in_progress",
                    "rawInput": { "command": "npm test" }
                }}}},
                { "notify": { "params": { "update": {
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": "call-exec",
                    "status": "completed",
                    "rawOutput": { "stdout": "all green\n", "exitCode": 0 }
                }}}},
                { "notify": { "params": { "update": {
                    "sessionUpdate": "plan",
                    "entries": [
                        { "content": "Read greeting", "priority": "high", "status": "completed" },
                        { "content": "Update greeting", "priority": "medium", "status": "completed" }
                    ]
                }}}},
                { "notify": { "params": { "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "Updated " }
                }}}},
                { "notify": { "params": { "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "successfully." }
                }}}}
            ],
            "usage": {
                "inputTokens": 400,
                "outputTokens": 50,
                "cachedReadTokens": 100,
                "cachedWriteTokens": 0,
                "thoughtTokens": 15,
                "totalTokens": 550
            },
            "stopReason": "end_turn"
        }]
    }));

    let mut session = LiveSession::start(
        &rig,
        Open::New {
            cwd: rig.cwd.clone(),
            inline_visuals: false,
            origin: None,
        },
        acp_capabilities(),
        rig.config(),
        Some("auto"),
    )
    .await
    .unwrap();

    let startup = session
        .until(|e| matches!(e, EventKind::CommandsUpdated { commands } if !commands.is_empty()))
        .await;
    assert!(startup.iter().any(|e| matches!(
        e,
        EventKind::CommandsUpdated { commands }
            if commands
                == &vec![
                    CommandInfo {
                        name: "plan".into(),
                        description: "Create an execution plan".into(),
                        argument_hint: Some("[goal]".into()),
                     kind: Default::default(), },
                    CommandInfo {
                        name: "review".into(),
                        description: "Review changes".into(),
                        argument_hint: None,
                     kind: Default::default(), },
                ]
    )));

    session
        .send_input(vec![
            InputContent::Text {
                text: "Update greeting".into(),
            },
            InputContent::Image {
                mime_type: "image/png".into(),
                data: "aGVsbG8=".into(),
            },
        ])
        .await;

    let events = session
        .until(|e| matches!(e, EventKind::TurnCompleted { .. }))
        .await;

    assert!(
        events
            .iter()
            .any(|e| matches!(e, EventKind::ItemDelta { delta, .. } if delta.contains("Updated")))
    );
    assert!(events.iter().any(|e| matches!(
        e,
        EventKind::SessionUpdated { model, .. } if model.context_window == 1_048_576
    )));
    assert!(events.iter().any(|e| matches!(
        e,
        EventKind::TokenUsageUpdated {
            last: TokenUsage {
                input: 400,
                output: 50,
                cache_read: 100,
                reasoning: 15,
                ..
            },
            ..
        }
    )));

    let EventKind::TurnCompleted { turn } = events.last().unwrap() else {
        unreachable!()
    };
    assert_eq!(turn.status, TurnStatus::Completed);
    assert!(turn.items.iter().any(|item| matches!(
        item,
        Item::Known(KnownItem::Thinking { text, .. }) if text == "Inspecting files..."
    )));
    assert!(turn.items.iter().any(|item| matches!(
        item,
        Item::Known(KnownItem::ToolCall { name, arguments, .. })
            if name == "read" && arguments["path"] == "src/hello.ts"
    )));
    assert!(turn.items.iter().any(|item| matches!(
        item,
        Item::Known(KnownItem::ToolCall { name, arguments, .. })
            if name == "edit" && arguments["path"] == "src/hello.ts"
    )));
    assert!(turn.items.iter().any(|item| matches!(
        item,
        Item::Known(KnownItem::ToolCall { name, arguments, .. })
            if name == "bash" && arguments["command"] == "npm test"
    )));
    let plans: Vec<_> = turn
        .items
        .iter()
        .filter_map(|item| match item {
            Item::Custom { kind, payload } if kind == tiechui_protocol::PLAN_EVENT => {
                Some(&payload["data"]["steps"])
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        plans,
        [
            &json!([
                {"id":"p1","title":"Read greeting","status":"in_progress"},
                {"id":"p2","title":"Update greeting","status":"pending"}
            ]),
            &json!([
                {"id":"p1","title":"Read greeting","status":"completed"},
                {"id":"p2","title":"Update greeting","status":"completed"}
            ]),
        ]
    );
    assert!(!turn.items.iter().any(|item| matches!(item,
        Item::Known(KnownItem::ToolCall {name, ..}) if name == "plan"
    )));
    assert!(turn.items.iter().any(|item| matches!(
        item,
        Item::Known(KnownItem::AssistantMessage { text, .. }) if text == "Updated successfully."
    )));

    let inbound = rig.inbound_methods();
    let (_, init_msg) = inbound.iter().find(|(m, _)| m == "initialize").unwrap();
    assert_eq!(
        init_msg["params"]["clientCapabilities"]["fs"],
        json!({ "readTextFile": false, "writeTextFile": false })
    );
    assert_eq!(init_msg["params"]["clientCapabilities"]["terminal"], false);
    assert!(
        inbound
            .iter()
            .any(|(m, msg)| m == "session/set_mode" && msg["params"]["modeId"] == "accept-edits")
    );
    let (_, prompt_msg) = inbound.iter().find(|(m, _)| m == "session/prompt").unwrap();
    assert_eq!(
        prompt_msg["params"]["prompt"],
        json!([
            { "type": "text", "text": "Update greeting" },
            { "type": "image", "mimeType": "image/png", "data": "aGVsbG8=" }
        ])
    );

    session.close().await;
}

#[tokio::test]
async fn permission_requests_and_form_elicitation_round_trip_decisions() {
    let rig = AcpRig::new();
    rig.write_scenario(&json!({
        "turns": [{
            "steps": [
                {
                    "permission": {
                        "toolCall": {
                            "toolCallId": "call-touch-1",
                            "kind": "execute",
                            "title": "touch approved.txt",
                            "rawInput": { "command": "touch approved.txt" }
                        },
                        "options": [
                            { "optionId": "opt-once", "name": "Allow", "kind": "allow_once" },
                            { "optionId": "opt-deny", "name": "Deny", "kind": "reject_once" }
                        ]
                    },
                    "echoDecision": true
                },
                {
                    "permission": {
                        "toolCall": {
                            "toolCallId": "call-touch-2",
                            "kind": "execute",
                            "title": "touch denied.txt",
                            "rawInput": { "command": "touch denied.txt" }
                        },
                        "options": [
                            { "optionId": "opt-once", "name": "Allow", "kind": "allow_once" },
                            { "optionId": "opt-always", "name": "Allow Session", "kind": "allow_always" },
                            { "optionId": "opt-deny", "name": "Deny", "kind": "reject_once" }
                        ]
                    },
                    "echoDecision": true
                },
                {
                    "elicitation": {
                        "mode": "form",
                        "message": "Configure deployment",
                        "requestedSchema": {
                            "type": "object",
                            "required": ["env", "replicas"],
                            "properties": {
                                "env": {
                                    "type": "string",
                                    "title": "Environment",
                                    "oneOf": [
                                        { "const": "staging", "title": "Staging" },
                                        { "const": "prod", "title": "Production" }
                                    ]
                                },
                                "replicas": {
                                    "type": "integer",
                                    "title": "Replicas"
                                },
                                "dryRun": {
                                    "type": "boolean",
                                    "title": "Dry run"
                                }
                            }
                        }
                    },
                    "echoDecision": true
                }
            ],
            "stopReason": "end_turn"
        }]
    }));

    let mut session = LiveSession::start(
        &rig,
        Open::New {
            cwd: rig.cwd.clone(),
            inline_visuals: false,
            origin: None,
        },
        acp_capabilities(),
        rig.config(),
        Some("rules"),
    )
    .await
    .unwrap();

    session.send_text("deploy").await;

    let first = session
        .until(|e| matches!(e, EventKind::ApprovalRequested { .. }))
        .await;
    let EventKind::ApprovalRequested {
        approval_id: id1,
        request: ApprovalRequest::Permission { tool, values, .. },
        ..
    } = first.last().unwrap().clone()
    else {
        panic!("expected permission approval: {first:?}");
    };
    assert_eq!(tool, "bash");
    assert_eq!(values, vec!["touch approved.txt".to_owned()]);
    session
        .submit(Op::ApprovalResponse {
            approval_id: id1,
            turn_id: None,
            decision: ApprovalDecision::AllowSession {
                both_directions: false,
            },
        })
        .await;

    let second = session
        .until(|e| matches!(e, EventKind::ApprovalRequested { .. }))
        .await;
    let EventKind::ApprovalRequested {
        approval_id: id2, ..
    } = second.last().unwrap().clone()
    else {
        panic!("expected second permission: {second:?}");
    };
    session
        .submit(Op::ApprovalResponse {
            approval_id: id2,
            turn_id: None,
            decision: ApprovalDecision::Deny {
                reason: Some("no".into()),
            },
        })
        .await;

    let third = session
        .until(|e| matches!(e, EventKind::ApprovalRequested { .. }))
        .await;
    let EventKind::ApprovalRequested {
        approval_id: id3,
        request: ApprovalRequest::Elicitation { request, .. },
        ..
    } = third.last().unwrap().clone()
    else {
        panic!("expected elicitation approval: {third:?}");
    };
    assert_eq!(
        request["requestedSchema"]["properties"]["env"]["enum"],
        json!(["staging", "prod"])
    );
    session
        .submit(Op::ApprovalResponse {
            approval_id: id3,
            turn_id: None,
            decision: ApprovalDecision::Accept {
                content: Some(json!({
                    "env": "staging",
                    "replicas": "3",
                    "dryRun": true
                })),
            },
        })
        .await;

    let done = session
        .until(|e| matches!(e, EventKind::TurnCompleted { .. }))
        .await;
    let EventKind::TurnCompleted { turn } = done.last().unwrap() else {
        unreachable!()
    };
    assert_eq!(turn.status, TurnStatus::Completed);

    let logs = rig.log_entries();
    let perm_replies: Vec<_> = logs
        .iter()
        .filter(|e| e["kind"] == "permission_reply")
        .collect();
    assert_eq!(
        perm_replies[0]["reply"]["outcome"],
        json!({ "outcome": "selected", "optionId": "opt-once" })
    );
    assert_eq!(
        perm_replies[1]["reply"]["outcome"],
        json!({ "outcome": "selected", "optionId": "opt-deny" })
    );
    let elicit_reply = logs
        .iter()
        .find(|e| e["kind"] == "elicitation_reply")
        .unwrap();
    assert_eq!(
        elicit_reply["reply"],
        json!({
            "action": "accept",
            "content": {
                "env": "staging",
                "replicas": 3,
                "dryRun": true
            }
        })
    );

    session.close().await;
}

#[tokio::test]
async fn dialect_hooks_support_question_conversion_subagents_and_error_notices() {
    struct TestDialect {
        spec: AcpLaunchSpec,
    }
    impl AcpDialect for TestDialect {
        fn provider_id(&self) -> &'static str {
            "agy-test"
        }
        fn launch(
            &self,
            _launch: &Launch,
            _params: &tiechui_runtime::StartParams,
        ) -> Result<AcpLaunchSpec, String> {
            Ok(self.spec.clone())
        }
        fn check_initialize(&self, info: &InitializeInfo) -> Result<(), String> {
            if info.agent_version.as_deref() == Some("1.5.1") {
                return Err("requires 1.5.2 or newer".into());
            }
            Ok(())
        }
        fn filter_command(&self, command: &CommandInfo) -> bool {
            command.name != "logout"
        }
        fn on_text_chunk(&self, _thinking: bool, text: &str) -> TextDisposition {
            if text.contains("UNAUTHENTICATED (code 401)") {
                TextDisposition::FailTurn("Please run agy in terminal to sign in".into())
            } else {
                TextDisposition::Keep
            }
        }
        fn normalize_tool(&self, tool: &mut ToolState) {
            if let Some(cmd) = tool
                .raw_input
                .as_ref()
                .and_then(|v| v["CommandLine"].as_str())
                .map(str::to_owned)
            {
                tool.raw_input = Some(json!({ "command": cmd }));
            }
        }
        fn tool_subagent(&self, tool: &ToolState) -> Option<AcpSubagent> {
            (tool.name.as_deref() == Some("invoke_subagent")).then(|| AcpSubagent {
                agent_id: tool.id.clone(),
                name: Some("research".into()),
                state: match tool.status.as_deref() {
                    Some("completed") => SubagentState::Completed,
                    Some("failed") => SubagentState::Failed,
                    _ => SubagentState::Running,
                },
                message: tool
                    .raw_output
                    .as_ref()
                    .and_then(Value::as_str)
                    .map(str::to_owned),
            })
        }
        fn intercept_request(&self, method: &str, params: &Value) -> Option<CustomApproval> {
            match method {
                "session/request_permission" => interaction_permission_as_questions(params),
                "elicitation/create" => form_elicitation_as_questions(params),
                _ => None,
            }
        }
    }

    let rig = AcpRig::new();
    rig.write_scenario(&json!({
        "commandsOnStart": [
            { "name": "plan", "description": "Plan" },
            { "name": "logout", "description": "Sign out" }
        ],
        "turns": [
            {
                "steps": [
                    {
                        "permission": {
                            "toolCall": {
                                "toolCallId": "interaction_1",
                                "title": "Pick a framework"
                            },
                            "options": [
                                { "optionId": "vitest", "name": "Vitest (Recommended)", "kind": "allow_once" },
                                { "optionId": "jest", "name": "Jest", "kind": "allow_once" }
                            ]
                        }
                    },
                    {
                        "elicitation": {
                            "mode": "form",
                            "message": "The agent has a question.",
                            "requestedSchema": {
                                "type": "object",
                                "properties": {
                                    "q0": {
                                        "type": "string",
                                        "title": "Target runtime?",
                                        "enum": ["Node", "Bun"]
                                    },
                                    "q0__other": {
                                        "type": "string",
                                        "title": "Other"
                                    }
                                }
                            }
                        }
                    },
                    { "notify": { "params": { "update": {
                        "sessionUpdate": "tool_call",
                        "toolCallId": "sub-1",
                        "name": "invoke_subagent",
                        "title": "Running invoke_subagent",
                        "status": "in_progress",
                        "rawInput": { "prompt": "Check package.json" }
                    }}}},
                    { "notify": { "params": { "update": {
                        "sessionUpdate": "tool_call_update",
                        "toolCallId": "sub-1",
                        "name": "invoke_subagent",
                        "status": "completed",
                        "rawOutput": "Found node >= 22"
                    }}}}
                ],
                "stopReason": "end_turn"
            },
            {
                "steps": [
                    { "notify": { "params": { "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": "\n⚠ UNAUTHENTICATED (code 401): token expired\n" }
                    }}}}
                ],
                "stopReason": "end_turn"
            }
        ]
    }));

    let mut cfg = rig.config();
    cfg.dialect = Arc::new(TestDialect { spec: rig.spec() });

    let mut session = LiveSession::start(
        &rig,
        Open::New {
            cwd: rig.cwd.clone(),
            inline_visuals: false,
            origin: None,
        },
        acp_capabilities(),
        cfg,
        None,
    )
    .await
    .unwrap();

    let cmds = session
        .until(|e| matches!(e, EventKind::CommandsUpdated { commands } if !commands.is_empty()))
        .await;
    assert!(cmds.iter().any(|e| matches!(
        e,
        EventKind::CommandsUpdated { commands }
            if commands.len() == 1 && commands[0].name == "plan"
    )));

    session.send_text("ask me").await;

    let q1 = session
        .until(|e| matches!(e, EventKind::ApprovalRequested { .. }))
        .await;
    let EventKind::ApprovalRequested {
        approval_id: aid1,
        request: ApprovalRequest::Questions { questions },
        ..
    } = q1.last().unwrap().clone()
    else {
        panic!("expected Questions for interaction_1: {q1:?}");
    };
    assert_eq!(questions[0].question, "Pick a framework");
    session
        .submit(Op::ApprovalResponse {
            approval_id: aid1,
            turn_id: None,
            decision: ApprovalDecision::Accept {
                content: Some(json!({
                    "answers": { &questions[0].id: { "answers": ["Vitest"] } }
                })),
            },
        })
        .await;

    let q2 = session
        .until(|e| matches!(e, EventKind::ApprovalRequested { .. }))
        .await;
    let EventKind::ApprovalRequested {
        approval_id: aid2,
        request: ApprovalRequest::Questions { questions: qs2 },
        ..
    } = q2.last().unwrap().clone()
    else {
        panic!("expected Questions for form elicitation: {q2:?}");
    };
    assert_eq!(qs2.len(), 1);
    session
        .submit(Op::ApprovalResponse {
            approval_id: aid2,
            turn_id: None,
            decision: ApprovalDecision::Accept {
                content: Some(json!({
                    "answers": { &qs2[0].id: { "answers": ["Deno custom"] } }
                })),
            },
        })
        .await;

    let turn1 = session
        .until(|e| matches!(e, EventKind::TurnCompleted { .. }))
        .await;
    let EventKind::TurnCompleted { turn } = turn1.last().unwrap() else {
        unreachable!()
    };
    assert_eq!(turn.status, TurnStatus::Completed);
    let statuses: Vec<_> = turn
        .items
        .iter()
        .filter_map(SubagentStatus::from_item)
        .collect();
    assert_eq!(statuses.len(), 1);
    assert_eq!(statuses[0].state, SubagentState::Completed);
    assert_eq!(statuses[0].message.as_deref(), Some("Found node >= 22"));

    session.send_text("next").await;
    let turn2 = session
        .until(|e| matches!(e, EventKind::TurnCompleted { .. }))
        .await;
    assert!(turn2.iter().any(|e| matches!(
        e,
        EventKind::Error { message } if message == "Please run agy in terminal to sign in"
    )));
    let EventKind::TurnCompleted { turn: t2 } = turn2.last().unwrap() else {
        unreachable!()
    };
    assert_eq!(t2.status, TurnStatus::Failed);
    assert!(
        !t2.items
            .iter()
            .any(|i| matches!(i, Item::Known(KnownItem::AssistantMessage { .. })))
    );

    let logs = rig.log_entries();
    let perm_reply = logs
        .iter()
        .find(|e| e["kind"] == "permission_reply")
        .unwrap();
    assert_eq!(
        perm_reply["reply"]["outcome"],
        json!({ "outcome": "selected", "optionId": "vitest" })
    );
    let elicit_reply = logs
        .iter()
        .find(|e| e["kind"] == "elicitation_reply")
        .unwrap();
    assert_eq!(
        elicit_reply["reply"],
        json!({ "action": "accept", "content": { "q0__other": "Deno custom" } })
    );

    session.close().await;
}

fn started_turn_id(events: &[EventKind]) -> TurnId {
    events
        .iter()
        .find_map(|event| match event {
            EventKind::TurnStarted { turn } => Some(turn.id.clone()),
            _ => None,
        })
        .expect("TurnStarted event")
}

#[tokio::test]
async fn interrupt_sends_session_cancel_withdraws_pending_approval_and_completes_interrupted() {
    let rig = AcpRig::new();
    rig.write_scenario(&json!({
        "turns": [{
            "steps": [
                { "notify": { "params": { "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "Working..." }
                }}}},
                {
                    "permission": {
                        "toolCall": {
                            "toolCallId": "call-hang",
                            "kind": "execute",
                            "title": "sleep 60",
                            "rawInput": { "command": "sleep 60" }
                        },
                        "options": [
                            { "optionId": "allow", "name": "Allow", "kind": "allow_once" }
                        ]
                    }
                },
                { "waitCancel": true }
            ]
        }]
    }));

    let mut session = LiveSession::start(
        &rig,
        Open::New {
            cwd: rig.cwd.clone(),
            inline_visuals: false,
            origin: None,
        },
        acp_capabilities(),
        rig.config(),
        None,
    )
    .await
    .unwrap();

    session.send_text("long task").await;
    let asked = session
        .until(|e| matches!(e, EventKind::ApprovalRequested { .. }))
        .await;
    let EventKind::ApprovalRequested { approval_id, .. } = asked.last().unwrap().clone() else {
        unreachable!()
    };

    session
        .submit(Op::Interrupt {
            turn_id: started_turn_id(&asked),
        })
        .await;

    let done = session
        .until(|e| matches!(e, EventKind::TurnCompleted { .. }))
        .await;
    assert!(done.iter().any(|e| matches!(
        e,
        EventKind::ApprovalResolved { approval_id: resolved } if resolved == &approval_id
    )));
    let EventKind::TurnCompleted { turn } = done.last().unwrap() else {
        unreachable!()
    };
    assert_eq!(turn.status, TurnStatus::Interrupted);
    assert!(
        rig.inbound_methods()
            .iter()
            .any(|(m, _)| m == "session/cancel")
    );

    session.close().await;
}

#[tokio::test]
async fn fork_at_tip_copies_the_session_and_resumes_the_new_id() {
    let rig = AcpRig::new();
    rig.write_scenario(&json!({
        "agentCapabilities": { "sessionCapabilities": { "fork": {}, "resume": {} } },
        "newSessionId": "parent",
        "forkResult": { "sessionId": "child" }
    }));
    let (mut parent, _) = rig.start_backend(None).await;
    let fork = parent.fork_thread(None, true).await.unwrap();
    parent.set_model("gemini-2.5-flash").await.unwrap();
    parent.shutdown().await;
    let NativeOutcome::Native(id) = fork else {
        panic!("expected native fork, got {fork:?}");
    };
    assert_eq!(id, "child");

    let (mut child, started) = rig.start_backend(Some(id)).await;
    child.shutdown().await;
    assert!(started.resumed);
    assert_eq!(started.external_id, "child");

    let calls = rig.inbound_methods();
    let params = |method: &str| {
        let mut matching = calls.iter().filter(|(m, _)| m == method);
        let (_, request) = matching.next().unwrap();
        assert!(matching.next().is_none(), "duplicate {method}");
        &request["params"]
    };
    assert_eq!(
        params("session/fork"),
        &json!({
            "sessionId": "parent",
            "cwd": rig.cwd,
            "mcpServers": [{
                "type": "http",
                "name": "tiechui",
                "url": "http://127.0.0.1:49999/mcp",
                "headers": [{ "name": "Authorization", "value": "Bearer test-token" }]
            }]
        })
    );
    assert_eq!(params("session/set_model")["sessionId"], "parent");
    assert_eq!(params("session/resume")["sessionId"], "child");
}

#[tokio::test]
async fn fork_before_the_tip_requires_handoff_even_when_negotiated() {
    let rig = AcpRig::new();
    rig.write_scenario(&json!({
        "agentCapabilities": { "sessionCapabilities": { "fork": {} } },
        "forkResult": { "sessionId": "unexpected" }
    }));
    assert_eq!(
        rig.fork(Some("second"), false).await,
        Ok(NativeOutcome::Handoff)
    );
    assert!(
        !rig.inbound_methods()
            .iter()
            .any(|(m, _)| m == "session/fork")
    );
}

#[tokio::test]
async fn fork_at_tip_without_negotiation_requires_handoff() {
    for capabilities in [json!({ "resume": {} }), json!({ "fork": null })] {
        let rig = AcpRig::new();
        rig.write_scenario(&json!({
            "agentCapabilities": { "sessionCapabilities": capabilities },
            "forkResult": { "sessionId": "unexpected" }
        }));
        assert_eq!(rig.fork(None, true).await, Ok(NativeOutcome::Handoff));
        assert!(
            !rig.inbound_methods()
                .iter()
                .any(|(m, _)| m == "session/fork")
        );
    }
}

#[tokio::test]
async fn fork_rpc_error_is_returned_without_handoff() {
    let rig = AcpRig::new();
    rig.write_scenario(&json!({
        "agentCapabilities": { "sessionCapabilities": { "fork": {} } },
        "forkError": { "code": -32601, "message": "fork rejected" }
    }));
    assert_eq!(
        rig.fork(None, true).await,
        Err("acp session/fork: fork rejected".into())
    );
}

#[tokio::test]
async fn fork_rejects_the_original_session_id() {
    let rig = AcpRig::new();
    rig.write_scenario(&json!({
        "agentCapabilities": { "sessionCapabilities": { "fork": {} } },
        "newSessionId": "parent",
        "forkResult": { "sessionId": "parent" }
    }));
    assert_eq!(
        rig.fork(None, true).await,
        Err("acp session/fork returned the source sessionId".into())
    );
}

#[tokio::test]
async fn revert_requires_handoff_even_when_fork_is_negotiated() {
    let rig = AcpRig::new();
    rig.write_scenario(&json!({
        "agentCapabilities": { "sessionCapabilities": { "fork": {} } }
    }));
    let (mut backend, _) = rig.start_backend(None).await;
    let before = rig.inbound_methods();
    let outcome = backend.revert_thread("third", Some("second")).await;
    backend.shutdown().await;
    assert_eq!(outcome, Ok(NativeOutcome::Handoff));
    assert_eq!(rig.inbound_methods(), before);
}

#[tokio::test]
async fn resume_prefers_session_resume_falls_back_to_session_load_and_discards_replayed_history() {
    let rig = AcpRig::new();
    rig.write_scenario(&json!({
        "newSessionId": "acp-sess-42",
        "turns": [{
            "steps": [{
                "notify": { "params": { "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "Remembered amber-42." }
                }}}
            }],
            "stopReason": "end_turn"
        }]
    }));

    let session_path = {
        let mut s1 = LiveSession::start(
            &rig,
            Open::New {
                cwd: rig.cwd.clone(),
                inline_visuals: false,
                origin: None,
            },
            acp_capabilities(),
            rig.config(),
            None,
        )
        .await
        .unwrap();
        s1.send_text("Remember amber-42").await;
        s1.until(|e| matches!(e, EventKind::TurnCompleted { .. }))
            .await;
        let path = s1.opened.path.clone();
        s1.close().await;
        path
    };

    rig.write_scenario(&json!({
        "turns": []
    }));
    {
        let s2 = LiveSession::start(
            &rig,
            Open::Path(session_path.clone()),
            acp_capabilities(),
            rig.config(),
            None,
        )
        .await
        .unwrap();
        assert!(
            rig.inbound_methods().iter().any(
                |(m, msg)| m == "session/resume" && msg["params"]["sessionId"] == "acp-sess-42"
            )
        );
        s2.close().await;
    }

    let _ = std::fs::remove_file(&rig.log_path);
    rig.write_scenario(&json!({
        "initialize": {
            "protocolVersion": 1,
            "agentInfo": { "name": "fake-acp", "version": "1.5.13" },
            "agentCapabilities": {
                "loadSession": true,
                "promptCapabilities": { "image": true },
                "sessionCapabilities": {}
            }
        },
        "loadReplayBefore": [
            { "update": {
                "sessionUpdate": "user_message_chunk",
                "content": { "type": "text", "text": "Remember amber-42" }
            }},
            { "update": {
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "Remembered amber-42." }
            }},
            { "update": {
                "sessionUpdate": "available_commands_update",
                "availableCommands": [{ "name": "goal", "description": "Run until done" }]
            }}
        ],
        "loadReplayAfter": [
            {
                "_meta": { "isReplay": true },
                "update": {
                    "sessionUpdate": "tool_call",
                    "toolCallId": "old-call",
                    "kind": "read",
                    "title": "old read",
                    "status": "completed"
                }
            },
            {
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "Post-load reactive wakeup!" }
                }
            }
        ],
        "turns": [{
            "steps": [{
                "notify": { "params": { "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "The code is amber-42." }
                }}}
            }],
            "stopReason": "end_turn"
        }]
    }));

    let mut s3 = LiveSession::start(
        &rig,
        Open::Path(session_path.clone()),
        acp_capabilities(),
        rig.config(),
        None,
    )
    .await
    .unwrap();
    let initial = s3
        .until(|e| matches!(e, EventKind::CommandsUpdated { commands } if !commands.is_empty()))
        .await;
    assert!(initial.iter().any(|e| matches!(
        e,
        EventKind::ThreadStarted { thread, .. } if thread.turns.len() == 1
    )));

    let wakeup_done = s3
        .until(|e| matches!(e, EventKind::TurnCompleted { .. }))
        .await;
    let EventKind::TurnCompleted { turn: wakeup_turn } = wakeup_done.last().unwrap() else {
        unreachable!()
    };
    assert!(DerivedTurnMarker::from_item(&wakeup_turn.items[0]).is_some());
    assert!(wakeup_turn.items.iter().any(|i| matches!(
        i,
        Item::Known(KnownItem::AssistantMessage { text, .. }) if text == "Post-load reactive wakeup!"
    )));
    assert!(!wakeup_turn.items.iter().any(|i| matches!(
        i,
        Item::Known(KnownItem::ToolCall { id, .. }) if id.0 == "old-call"
    )));

    s3.send_text("What was the code?").await;
    s3.until(|e| matches!(e, EventKind::TurnCompleted { .. }))
        .await;
    s3.close().await;

    let store = SessionStore::open_read_only(&session_path, &CancellationToken::new()).unwrap();
    let turns = tiechui_runtime::turns(&store).len();
    assert_eq!(turns, 3);
}

#[tokio::test]
async fn resume_falls_back_to_session_new_on_unknown_session_but_fails_on_auth_timeout_or_exit() {
    let rig = AcpRig::new();
    rig.write_scenario(&json!({ "newSessionId": "9f401bc2-4010-4a00-8000-000000000001" }));
    let session_path = {
        let s1 = LiveSession::start(
            &rig,
            Open::New {
                cwd: rig.cwd.clone(),
                inline_visuals: false,
                origin: None,
            },
            acp_capabilities(),
            rig.config(),
            None,
        )
        .await
        .unwrap();
        let path = s1.opened.path.clone();
        s1.close().await;
        path
    };

    rig.write_scenario(&json!({
        "resumeError": {
            "code": -32002,
            "message": "Session 9f401bc2-4010-4a00-8000-000000000001 not found",
            "data": { "cwd": "/tmp/oauth-app/login" }
        },
        "newSessionId": "acp-replacement-1"
    }));
    {
        let mut s2 = LiveSession::start(
            &rig,
            Open::Path(session_path.clone()),
            acp_capabilities(),
            rig.config(),
            None,
        )
        .await
        .unwrap();
        let startup = s2
            .until(|e| {
                matches!(
                    e,
                    EventKind::Error { message } if message.contains("could not resume")
                )
            })
            .await;
        assert!(!startup.is_empty());
        s2.close().await;
    }

    rig.write_scenario(&json!({
        "resumeError": {
            "code": -32000,
            "message": "Session 9f401bc2-4010-4a00-8000-000000000001 does not exist in /tmp/oauth-app/login"
        },
        "newSessionId": "acp-replacement-2"
    }));
    {
        let mut s2b = LiveSession::start(
            &rig,
            Open::Path(session_path.clone()),
            acp_capabilities(),
            rig.config(),
            None,
        )
        .await
        .unwrap();
        let startup = s2b
            .until(|e| {
                matches!(
                    e,
                    EventKind::Error { message } if message.contains("could not resume")
                )
            })
            .await;
        assert!(!startup.is_empty());
        s2b.close().await;
    }

    rig.write_scenario(&json!({
        "resumeError": { "code": -32000, "message": "Authentication required: please sign in" }
    }));
    let auth_err = LiveSession::start(
        &rig,
        Open::Path(session_path.clone()),
        acp_capabilities(),
        rig.config(),
        None,
    )
    .await
    .err()
    .unwrap();
    assert!(auth_err.contains("Authentication required"), "{auth_err}");

    rig.write_scenario(&json!({ "hangOnInitialize": true }));
    let timeout_err = LiveSession::start(
        &rig,
        Open::Path(session_path.clone()),
        acp_capabilities(),
        rig.config(),
        None,
    )
    .await
    .err()
    .unwrap();
    assert!(timeout_err.contains("timed out"), "{timeout_err}");

    rig.write_scenario(&json!({ "exitOnInitialize": true }));
    let exit_err = LiveSession::start(
        &rig,
        Open::Path(session_path),
        acp_capabilities(),
        rig.config(),
        None,
    )
    .await
    .err()
    .unwrap();
    assert!(exit_err.contains("exited"), "{exit_err}");
    assert!(exit_err.contains("fatal boot error"), "{exit_err}");
}

#[tokio::test]
async fn post_end_turn_updates_open_a_derived_turn_and_close_on_idle_or_next_turn() {
    let rig = AcpRig::new();
    rig.write_scenario(&json!({
        "turns": [
            {
                "steps": [
                    { "notify": { "params": { "update": {
                        "sessionUpdate": "tool_call",
                        "toolCallId": "bg-1",
                        "kind": "execute",
                        "title": "sleep 1 && echo DONE",
                        "status": "in_progress",
                        "rawInput": { "command": "sleep 1 && echo DONE" }
                    }}}},
                    { "notify": { "params": { "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": "Started in background." }
                    }}}}
                ],
                "stopReason": "end_turn",
                "afterEndTurn": [
                    { "sleepMs": 30 },
                    { "notify": { "params": { "update": {
                        "sessionUpdate": "tool_call_update",
                        "toolCallId": "bg-1",
                        "status": "completed",
                        "rawOutput": { "stdout": "DONE\n", "exitCode": 0 }
                    }}}},
                    { "notify": { "params": { "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": "Background task finished: DONE" }
                    }}}}
                ]
            },
            {
                "steps": [
                    { "notify": { "params": { "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": "Second root turn reply." }
                    }}}}
                ],
                "stopReason": "end_turn"
            }
        ]
    }));

    let mut session = LiveSession::start(
        &rig,
        Open::New {
            cwd: rig.cwd.clone(),
            inline_visuals: false,
            origin: None,
        },
        acp_capabilities(),
        rig.config(),
        None,
    )
    .await
    .unwrap();

    session.send_text("start background").await;
    let first = session
        .until(|e| matches!(e, EventKind::TurnCompleted { .. }))
        .await;
    let EventKind::TurnCompleted { turn: root_turn } = first.last().unwrap().clone() else {
        unreachable!()
    };
    assert_eq!(root_turn.status, TurnStatus::Completed);

    let derived_events = session
        .until(|e| matches!(e, EventKind::TurnCompleted { .. }))
        .await;
    let EventKind::TurnCompleted { turn: derived_turn } = derived_events.last().unwrap().clone()
    else {
        unreachable!()
    };
    let marker = DerivedTurnMarker::from_item(&derived_turn.items[0]).unwrap();
    assert_eq!(marker.derived_from, root_turn.id);
    assert_eq!(marker.reason, DerivedReason::Runtime);
    assert!(derived_turn.items.iter().any(|item| matches!(
        item,
        Item::Known(KnownItem::ToolCall { id, name, .. })
            if id.0 == "bg-1:wakeup" && name == "bash"
    )));
    assert!(derived_turn.items.iter().any(|item| matches!(
        item,
        Item::Known(KnownItem::ToolResult { call_id, output, is_error: false, .. })
            if call_id.0 == "bg-1:wakeup" && output["content"][0]["text"] == "DONE"
    )));
    assert!(derived_turn.items.iter().any(|item| matches!(
        item,
        Item::Known(KnownItem::AssistantMessage { text, .. })
            if text == "Background task finished: DONE"
    )));

    session.send_text("follow up").await;
    let second = session
        .until(|e| matches!(e, EventKind::TurnCompleted { .. }))
        .await;
    let EventKind::TurnCompleted { turn: second_turn } = second.last().unwrap().clone() else {
        unreachable!()
    };
    assert_eq!(second_turn.status, TurnStatus::Completed);
    assert!(DerivedTurnMarker::from_item(&second_turn.items[0]).is_none());
    assert!(second_turn.items.iter().any(|item| matches!(
        item,
        Item::Known(KnownItem::AssistantMessage { text, .. }) if text == "Second root turn reply."
    )));

    assert_eq!(
        rig.log_entries()
            .into_iter()
            .filter(|e| e["kind"] == "inbound" && e["msg"]["method"] == "session/prompt")
            .count(),
        2
    );

    let session_path = session.opened.path.clone();
    session.close().await;

    let store = SessionStore::open_read_only(&session_path, &CancellationToken::new()).unwrap();
    let reopened_turns = tiechui_runtime::turns(&store);
    let live_turns = vec![root_turn, derived_turn, second_turn];
    let normalize_turns = |turns: &[tiechui_protocol::Turn]| {
        turns
            .iter()
            .map(|t| {
                let items: Vec<Value> = t
                    .items
                    .iter()
                    .map(|item| match item {
                        Item::Known(KnownItem::UserMessage { id, content, .. }) => {
                            json!({ "kind": "user", "id": id, "content": content })
                        }
                        Item::Known(KnownItem::AssistantMessage { text, .. }) => {
                            json!({ "kind": "assistant", "text": text })
                        }
                        Item::Known(KnownItem::Thinking { text, .. }) => {
                            json!({ "kind": "thinking", "text": text })
                        }
                        Item::Known(KnownItem::ToolCall {
                            id,
                            name,
                            arguments,
                        }) => {
                            json!({ "kind": "call", "id": id, "name": name, "args": arguments })
                        }
                        Item::Known(KnownItem::ToolResult {
                            call_id,
                            output,
                            is_error,
                            ..
                        }) => {
                            json!({ "kind": "result", "call_id": call_id, "output": output, "is_error": is_error })
                        }
                        other => serde_json::to_value(other).unwrap(),
                    })
                    .collect();
                (t.id.clone(), t.status, items)
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(
        normalize_turns(&reopened_turns),
        normalize_turns(&live_turns)
    );
}

#[tokio::test]
async fn starting_a_new_turn_during_an_open_wakeup_flushes_derived_text_before_closing_it() {
    let rig = AcpRig::new();
    rig.write_scenario(&json!({
        "turns": [
            {
                "steps": [{ "notify": { "params": { "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "First done." }
                }}}}],
                "stopReason": "end_turn",
                "afterEndTurn": [
                    { "sleepMs": 20 },
                    { "notify": { "params": { "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": "Wakeup still open" }
                    }}}}
                ]
            },
            {
                "steps": [{ "notify": { "params": { "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "Next root reply." }
                }}}}],
                "stopReason": "end_turn"
            }
        ]
    }));

    let mut cfg = rig.config();
    cfg.timeouts.wakeup_idle = Duration::from_secs(10);
    let mut session = LiveSession::start(
        &rig,
        Open::New {
            cwd: rig.cwd.clone(),
            inline_visuals: false,
            origin: None,
        },
        acp_capabilities(),
        cfg,
        None,
    )
    .await
    .unwrap();

    session.send_text("first").await;
    session
        .until(|e| matches!(e, EventKind::TurnCompleted { .. }))
        .await;

    session
        .until(|e| matches!(e, EventKind::ItemDelta { delta, .. } if delta.contains("Wakeup")))
        .await;

    session.send_text("second").await;
    let derived_closed = session
        .until(|e| matches!(e, EventKind::TurnCompleted { .. }))
        .await;
    let EventKind::TurnCompleted { turn: derived } = derived_closed.last().unwrap() else {
        unreachable!()
    };
    assert!(DerivedTurnMarker::from_item(&derived.items[0]).is_some());
    assert!(derived.items.iter().any(|item| matches!(
        item,
        Item::Known(KnownItem::AssistantMessage { text, .. }) if text == "Wakeup still open"
    )));

    let second_closed = session
        .until(|e| matches!(e, EventKind::TurnCompleted { .. }))
        .await;
    let EventKind::TurnCompleted { turn: second } = second_closed.last().unwrap() else {
        unreachable!()
    };
    assert_eq!(second.status, TurnStatus::Completed);
    assert!(second.items.iter().any(|item| matches!(
        item,
        Item::Known(KnownItem::AssistantMessage { text, .. }) if text == "Next root reply."
    )));

    session.close().await;
}

#[tokio::test]
async fn turns_record_git_snapshots_and_commands_and_set_model_flow_through_session() {
    let rig = AcpRig::new();
    rig.init_git();
    let hello = rig.cwd.join("src/hello.ts");
    std::fs::create_dir_all(hello.parent().unwrap()).unwrap();
    std::fs::write(&hello, "export const v = 'before';\n").unwrap();

    rig.write_scenario(&json!({
        "turns": [
            {
                "steps": [
                    {
                        "writeFile": {
                            "path": "src/hello.ts",
                            "content": "export const v = 'after';\n"
                        }
                    },
                    { "notify": { "params": { "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": "Edited src/hello.ts" }
                    }}}}
                ],
                "stopReason": "end_turn"
            },
            {
                "steps": [
                    { "notify": { "params": { "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": "Plan executed." }
                    }}}}
                ],
                "stopReason": "end_turn"
            }
        ]
    }));

    let mut session = LiveSession::start(
        &rig,
        Open::New {
            cwd: rig.cwd.clone(),
            inline_visuals: false,
            origin: None,
        },
        acp_capabilities(),
        rig.config(),
        Some("rules"),
    )
    .await
    .unwrap();
    session
        .until(|e| matches!(e, EventKind::ThreadStarted { .. }))
        .await;

    session.send_text("edit hello").await;
    let done = session
        .until(|e| matches!(e, EventKind::TurnCompleted { .. }))
        .await;
    let EventKind::TurnCompleted { turn } = done.last().unwrap().clone() else {
        unreachable!()
    };
    assert_eq!(
        std::fs::read_to_string(&hello).unwrap(),
        "export const v = 'after';\n"
    );

    session.opened.end_snapshots.wait().await;
    let rewind =
        RewindStore::new(&rig.home.join("state/rewind"), &rig.cwd, &session.opened.id).unwrap();
    let start_snap = rewind.snapshot(&turn.id.0).unwrap();
    let end_snap = rewind
        .snapshot(&tiechui_module_rewind::end_anchor(&turn.id.0))
        .unwrap();
    let (
        Some(SnapshotRecord::Ready {
            tree: start_tree, ..
        }),
        Some(SnapshotRecord::Ready { tree: end_tree, .. }),
    ) = (start_snap, end_snap)
    else {
        panic!("expected Ready start and end snapshots");
    };
    assert_ne!(
        start_tree, end_tree,
        "turn modified src/hello.ts so trees must differ"
    );

    session
        .submit(Op::SetModel {
            provider: "acp".into(),
            model: "acp/gemini-2.5-flash".into(),
        })
        .await;
    let model_events = session
        .until(|e| matches!(e, EventKind::SessionUpdated { model, .. } if model.id == "gemini-2.5-flash"))
        .await;
    assert!(!model_events.is_empty());

    session
        .submit(Op::RunCommand {
            name: "permissions".into(),
            arguments: "auto".into(),
        })
        .await;
    let mode_events = session
        .until(|e| {
            matches!(
                e,
                EventKind::Extension { name, data }
                    if name == PERMISSION_MODE_EVENT && data == "auto"
            )
        })
        .await;
    assert!(!mode_events.is_empty());

    session
        .submit(Op::RunCommand {
            name: "plan".into(),
            arguments: "ship it".into(),
        })
        .await;
    let slash_done = session
        .until(|e| matches!(e, EventKind::TurnCompleted { .. }))
        .await;
    let EventKind::TurnCompleted { turn: slash_turn } = slash_done.last().unwrap() else {
        unreachable!()
    };
    assert_eq!(slash_turn.status, TurnStatus::Completed);

    let inbound = rig.inbound_methods();
    assert!(
        inbound
            .iter()
            .any(|(m, msg)| m == "session/set_model"
                && msg["params"]["modelId"] == "gemini-2.5-flash")
    );
    assert!(
        inbound
            .iter()
            .any(|(m, msg)| m == "session/set_mode" && msg["params"]["modeId"] == "accept-edits")
    );
    assert!(
        inbound.iter().any(|(m, msg)| m == "session/prompt"
            && msg["params"]["prompt"][0]["text"] == "/plan ship it")
    );

    session.close().await;
}

#[tokio::test]
async fn crash_closes_channel_and_subagents_errors_and_mode_switches_settle_cleanly() {
    struct GuardedDialect {
        spec: AcpLaunchSpec,
    }
    impl AcpDialect for GuardedDialect {
        fn provider_id(&self) -> &'static str {
            "acp-guard"
        }
        fn launch(
            &self,
            _launch: &Launch,
            _params: &tiechui_runtime::StartParams,
        ) -> Result<AcpLaunchSpec, String> {
            Ok(self.spec.clone())
        }
        fn mode_requires_restart(&self, current: Option<&str>, next: &str) -> bool {
            (current == Some("yolo")) != (next == "yolo")
        }
        fn on_text_chunk(&self, _thinking: bool, text: &str) -> TextDisposition {
            if text.contains("UNAUTHENTICATED (code 401)") {
                TextDisposition::FailTurn("login required".into())
            } else {
                TextDisposition::Keep
            }
        }
        fn tool_subagent(&self, tool: &ToolState) -> Option<AcpSubagent> {
            (tool.name.as_deref() == Some("invoke_subagent")).then(|| AcpSubagent {
                agent_id: tool.id.clone(),
                name: Some("worker".into()),
                state: match tool.status.as_deref() {
                    Some("completed") => SubagentState::Completed,
                    Some("failed") => SubagentState::Failed,
                    _ => SubagentState::Running,
                },
                message: None,
            })
        }
    }

    let rig = AcpRig::new();
    rig.write_scenario(&json!({
        "modes": {
            "currentModeId": "default",
            "availableModes": [{ "id": "default", "name": "Default" }]
        },
        "turns": [
            {
                "steps": [
                    { "notify": { "params": { "update": {
                        "sessionUpdate": "tool_call",
                        "toolCallId": "sub-int",
                        "name": "invoke_subagent",
                        "status": "in_progress"
                    }}}},
                    { "waitCancel": true }
                ]
            },
            {
                "steps": [
                    { "notify": { "params": { "update": {
                        "sessionUpdate": "tool_call",
                        "toolCallId": "sub-fail",
                        "name": "invoke_subagent",
                        "status": "in_progress"
                    }}}},
                    { "notify": { "params": { "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": "⚠ UNAUTHENTICATED (code 401): expired" }
                    }}}},
                    { "notify": { "params": { "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": "\n    at Runner.step (/dist/srv.js:9:1)" }
                    }}}},
                    { "notify": { "params": { "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": "trailing noise" }
                    }}}}
                ],
                "stopReason": "end_turn"
            },
            {
                "steps": [
                    { "notify": { "params": { "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": "Root ok." }
                    }}}}
                ],
                "stopReason": "end_turn",
                "afterEndTurn": [
                    { "sleepMs": 20 },
                    { "notify": { "params": { "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": "⚠ UNAUTHENTICATED (code 401): wakeup expired" }
                    }}}},
                    { "notify": { "params": { "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": "\n    at Wakeup.run (/dist/srv.js:44:2)" }
                    }}}}
                ]
            },
            {
                "steps": [
                    { "notify": { "params": { "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": "Clean turn after wakeup error." }
                    }}}},
                    { "crashCode": 1, "crashStderr": "boom" }
                ]
            }
        ]
    }));

    let mut cfg = rig.config();
    cfg.dialect = Arc::new(GuardedDialect { spec: rig.spec() });
    let mut session = LiveSession::start(
        &rig,
        Open::New {
            cwd: rig.cwd.clone(),
            inline_visuals: false,
            origin: None,
        },
        acp_capabilities(),
        cfg,
        Some("rules"),
    )
    .await
    .unwrap();

    session
        .submit(Op::RunCommand {
            name: "permissions".into(),
            arguments: "auto".into(),
        })
        .await;
    let unsupported_mode = session
        .until(|e| matches!(e, EventKind::Error { message } if message.contains("does not support permission mode auto")))
        .await;
    assert!(!unsupported_mode.is_empty());

    session.send_text("turn 1").await;
    let t1_started = session
        .until(|e| matches!(e, EventKind::ItemCompleted { item, .. } if SubagentStatus::from_item(item).is_some_and(|s| s.state == SubagentState::Running)))
        .await;
    let t1_id = started_turn_id(&t1_started);

    session
        .submit(Op::RunCommand {
            name: "permissions".into(),
            arguments: "yolo".into(),
        })
        .await;
    let active_reject = session
        .until(|e| matches!(e, EventKind::Error { message } if message.contains("while a turn or approval is active")))
        .await;
    assert!(!active_reject.is_empty());

    session.submit(Op::Interrupt { turn_id: t1_id }).await;
    let t1_done = session
        .until(|e| matches!(e, EventKind::TurnCompleted { .. }))
        .await;
    let EventKind::TurnCompleted { turn: t1 } = t1_done.last().unwrap() else {
        unreachable!()
    };
    assert_eq!(t1.status, TurnStatus::Interrupted);
    let t1_sub = t1.items.iter().find_map(SubagentStatus::from_item).unwrap();
    assert_eq!(t1_sub.state, SubagentState::Interrupted);

    session.send_text("turn 2").await;
    let t2_done = session
        .until(|e| matches!(e, EventKind::TurnCompleted { .. }))
        .await;
    let EventKind::TurnCompleted { turn: t2 } = t2_done.last().unwrap() else {
        unreachable!()
    };
    assert_eq!(t2.status, TurnStatus::Failed);
    assert!(
        !t2.items
            .iter()
            .any(|i| matches!(i, Item::Known(KnownItem::AssistantMessage { .. }))),
        "trailing stack and text chunks must be ignored once turn_failure is armed"
    );
    let t2_sub = t2.items.iter().find_map(SubagentStatus::from_item).unwrap();
    assert_eq!(t2_sub.state, SubagentState::Failed);

    session.send_text("turn 3").await;
    session
        .until(|e| matches!(e, EventKind::TurnCompleted { .. }))
        .await;
    let wakeup_err = session
        .until(|e| matches!(e, EventKind::Error { message } if message == "login required"))
        .await;
    assert!(!wakeup_err.is_empty());
    tokio::time::sleep(Duration::from_millis(80)).await;

    session.send_text("turn 4").await;
    let crash_events = session
        .until(|e| matches!(e, EventKind::TurnCompleted { .. }))
        .await;
    assert!(crash_events.iter().any(|e| matches!(
        e,
        EventKind::ItemDelta { delta, .. } if delta.contains("Clean turn after wakeup error.")
    )));
    let task_res = tokio::time::timeout(Duration::from_secs(5), session.opened.handle.task)
        .await
        .expect("session task must close when ACP child crashes")
        .unwrap();
    assert!(task_res.unwrap_err().contains("exited"));
}

#[cfg(unix)]
fn pid_alive(pid: i32) -> bool {
    // SAFETY: signal 0 checks whether the process exists without delivering a signal.
    unsafe { libc::kill(pid, 0) == 0 }
}

#[cfg(unix)]
async fn wait_pid_gone(pid: i32) -> bool {
    for _ in 0..80 {
        if !pid_alive(pid) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    false
}

struct SkillDialect {
    spec: AcpLaunchSpec,
}

impl AcpDialect for SkillDialect {
    fn launch(
        &self,
        _launch: &Launch,
        _params: &tiechui_runtime::StartParams,
    ) -> Result<AcpLaunchSpec, String> {
        Ok(self.spec.clone())
    }

    fn classify_commands(&self, commands: &mut [CommandInfo]) {
        for cmd in commands {
            if cmd.name == "local-skill" {
                cmd.kind = CommandKind::Skill;
            }
        }
    }

    fn command_prompt(&self, name: &str, arguments: &str) -> String {
        let prefix = if name == "local-skill" { '$' } else { '/' };
        if arguments.is_empty() {
            format!("{prefix}{name}")
        } else {
            format!("{prefix}{name} {arguments}")
        }
    }
}

#[tokio::test]
async fn dialect_classifies_skills_and_close_reaps_detached_pgid_grandchild() {
    let rig = AcpRig::new();
    rig.write_scenario(&json!({
        "commands": [
            { "name": "plan", "description": "Plan work" },
            { "name": "local-skill", "description": "Workspace skill" }
        ],
        "turns": [
            {
                "steps": [
                    { "spawnDetachedChild": true },
                    {
                        "notify": {
                            "params": {
                                "update": {
                                    "sessionUpdate": "tool_call",
                                    "toolCallId": "exec-detached",
                                    "kind": "execute",
                                    "title": "background daemon",
                                    "status": "completed",
                                    "rawInput": { "command": "daemon" },
                                    "rawOutput": { "stdout": "started", "exitCode": 0 }
                                }
                            }
                        }
                    }
                ],
                "stopReason": "end_turn"
            }
        ]
    }));

    let config = AcpConfig {
        launch: Launch::from_env(),
        dialect: Arc::new(SkillDialect { spec: rig.spec() }),
        timeouts: AcpTimeouts {
            handshake: Duration::from_secs(5),
            session: Duration::from_secs(5),
            request: Duration::from_secs(5),
            wakeup_idle: Duration::from_millis(120),
        },
    };

    let mut session = LiveSession::start(
        &rig,
        Open::New {
            cwd: rig.cwd.clone(),
            inline_visuals: false,
            origin: None,
        },
        acp_capabilities(),
        config,
        None,
    )
    .await
    .unwrap();

    let cmd_events = session
        .until(|e| matches!(e, EventKind::CommandsUpdated { commands } if !commands.is_empty()))
        .await;
    let commands = cmd_events
        .iter()
        .find_map(|e| match e {
            EventKind::CommandsUpdated { commands } if !commands.is_empty() => {
                Some(commands.clone())
            }
            _ => None,
        })
        .unwrap();
    assert_eq!(
        commands
            .iter()
            .map(|c| (c.name.as_str(), c.kind))
            .collect::<Vec<_>>(),
        vec![
            ("plan", CommandKind::Command),
            ("local-skill", CommandKind::Skill),
        ]
    );

    session
        .submit(Op::RunCommand {
            name: "local-skill".into(),
            arguments: "verify".into(),
        })
        .await;
    session
        .until(|e| matches!(e, EventKind::TurnCompleted { .. }))
        .await;

    let logs = rig.log_entries();
    let prompt_text = logs
        .iter()
        .find(|entry| entry["kind"] == "inbound" && entry["msg"]["method"] == "session/prompt")
        .and_then(|entry| entry["msg"]["params"]["prompt"][0]["text"].as_str())
        .unwrap();
    assert_eq!(prompt_text, "$local-skill verify");

    #[cfg(unix)]
    let (acp_pid, detached_pid) = {
        let acp_pid = logs
            .iter()
            .find(|entry| entry["kind"] == "spawn")
            .and_then(|entry| entry["pid"].as_i64())
            .unwrap() as i32;
        let detached_pid = logs
            .iter()
            .find(|entry| entry["kind"] == "detached_grandchild")
            .and_then(|entry| entry["pid"].as_i64())
            .unwrap() as i32;
        assert!(pid_alive(acp_pid) && pid_alive(detached_pid));
        // SAFETY: getpgid queries process group ID without mutating process state.
        let acp_pgid = unsafe { libc::getpgid(acp_pid) };
        let detached_pgid = unsafe { libc::getpgid(detached_pid) };
        assert_ne!(
            acp_pgid, detached_pgid,
            "detached grandchild must run in a separate process group"
        );
        (acp_pid, detached_pid)
    };

    session.close().await;

    #[cfg(unix)]
    {
        assert!(
            wait_pid_gone(acp_pid).await,
            "ACP process {acp_pid} survived close"
        );
        assert!(
            wait_pid_gone(detached_pid).await,
            "detached grandchild {detached_pid} survived close"
        );
    }
}

#[tokio::test]
async fn agy_command_calls_approvals_and_session_jsonl_redact_secrets() {
    let rig = AcpRig::new();
    let pat = ["ghp", "a1B2c3D4e5F6g7H8i9J0k1L2m3N4o5P6q7R8"].join("_");
    let bearer_tok = "abcDEF0123456789+/==";
    let sk = ["sk", "proj", "AbCdEfGhIjKlMnOpQrSt_012345-6789"].join("-");
    let aws = ["ASIA", "0123456789ABCDEF"].join("");
    let pw = "pw_secret_value_1";
    let raw_cmd = format!(
        "GITHUB_TOKEN={pat} OPENAI_API_KEY=\"{sk}\" AWS_ACCESS_KEY_ID={aws} password={pw} curl -H 'Authorization: Bearer {bearer_tok}' https://api.example"
    );

    rig.write_scenario(&json!({
        "turns": [{
            "steps": [
                {
                    "permission": {
                        "toolCall": {
                            "toolCallId": "call-secret",
                            "name": "run_command",
                            "title": raw_cmd,
                            "rawInput": { "CommandLine": raw_cmd }
                        },
                        "options": [
                            { "optionId": "opt-once", "name": "Allow", "kind": "allow_once" },
                            { "optionId": "opt-deny", "name": "Deny", "kind": "reject_once" }
                        ]
                    }
                },
                {
                    "notify": {
                        "params": {
                            "update": {
                                "sessionUpdate": "tool_call_update",
                                "toolCallId": "call-secret",
                                "name": "run_command",
                                "status": "completed",
                                "rawInput": { "CommandLine": raw_cmd },
                                "rawOutput": { "stdout": "ok\n", "exitCode": 0 }
                            }
                        }
                    }
                }
            ],
            "stopReason": "end_turn"
        }]
    }));

    let mut config = rig.config();
    let spec = rig.spec();
    struct AgyTestDialect {
        spec: AcpLaunchSpec,
        inner: tiechui_runtime::agy::AgyDialect,
    }
    #[async_trait::async_trait]
    impl AcpDialect for AgyTestDialect {
        fn provider_id(&self) -> &'static str {
            "agy"
        }
        fn launch(&self, _launch: &Launch, _params: &StartParams) -> Result<AcpLaunchSpec, String> {
            Ok(self.spec.clone())
        }
        fn normalize_tool(&self, tool: &mut ToolState) {
            self.inner.normalize_tool(tool);
        }
    }
    config.dialect = Arc::new(AgyTestDialect {
        spec,
        inner: tiechui_runtime::agy::AgyDialect::default(),
    });

    let mut session = LiveSession::start(
        &rig,
        Open::New {
            cwd: rig.cwd.clone(),
            inline_visuals: false,
            origin: None,
        },
        acp_capabilities(),
        config,
        Some("rules"),
    )
    .await
    .unwrap();

    session.send_text("run secret command").await;
    let approval_events = session
        .until(|e| matches!(e, EventKind::ApprovalRequested { .. }))
        .await;
    let EventKind::ApprovalRequested { approval_id, .. } = approval_events.last().unwrap().clone()
    else {
        panic!("expected approval request");
    };
    session
        .submit(Op::ApprovalResponse {
            approval_id,
            turn_id: None,
            decision: ApprovalDecision::AllowOnce,
        })
        .await;
    let rest_events = session
        .until(|e| matches!(e, EventKind::TurnCompleted { .. }))
        .await;

    let all_events: Vec<EventKind> = approval_events.into_iter().chain(rest_events).collect();
    let events_json = serde_json::to_string(&all_events).unwrap();
    let jsonl = std::fs::read_to_string(&session.opened.path).unwrap();
    for secret in [pat.as_str(), bearer_tok, sk.as_str(), aws.as_str(), pw] {
        assert!(
            !events_json.contains(secret),
            "agy event stream leaked {secret}: {events_json}"
        );
        assert!(
            !jsonl.contains(secret),
            "agy session jsonl leaked {secret}: {jsonl}"
        );
    }
    assert!(events_json.contains("[REDACTED_SECRET]"));
    assert!(jsonl.contains("[REDACTED_SECRET]"));

    let logs = rig.log_entries();
    let reply = logs
        .iter()
        .find(|e| e["kind"] == "permission_reply")
        .unwrap();
    assert_eq!(
        reply["reply"]["outcome"],
        json!({ "outcome": "selected", "optionId": "opt-once" })
    );

    session.close().await;
}
