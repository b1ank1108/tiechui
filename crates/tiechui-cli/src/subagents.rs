use std::{collections::HashMap, path::PathBuf, sync::Arc};
use tiechui_core::{
    ChildProgress, deliver_child_event, drain_child_steers, next_child_steer, send_child_input,
};
use tiechui_module_api::{protocol::*, *};
use tiechui_module_permissions::PermissionsModule;
use tiechui_module_subagents::{ExternalChildRequest, ExternalRuntimes};
use tokio::sync::{broadcast, mpsc};

pub(crate) struct Children {
    pub home: PathBuf,
    pub trusted: bool,
    pub config: ModuleConfig,
    pub permissions: PermissionsModule,
    pub rewind: PathBuf,
    pub mcp: Option<tiechui_module_mcp::McpModule>,
    pub bot_session_file: Option<PathBuf>,
}
impl Children {
    fn base_registry(&self) -> Result<Registry, ToolError> {
        let ptc = tiechui_module_ptc::PtcModule::for_home(&self.home);
        let mut registry = Registry::from_modules(
            &[
                &tiechui_module_exec::ExecModule { background: false },
                &tiechui_module_tool_search::ToolSearchModule,
                &ptc,
            ],
            &self.config,
        )?;
        if self.config.modules.get("editing") != Some(&false) {
            tiechui_module_editing::EditingModule.register_child(&mut registry, &self.config)?;
        }
        Ok(registry)
    }

    fn finish_registry(
        &self,
        mut registry: Registry,
        parent: &ToolContext,
    ) -> Result<Registry, ToolError> {
        if self.config.modules.get("rewind") != Some(&false) {
            tiechui_module_rewind::RewindModule {
                directory: self.rewind.clone(),
            }
            .register_child(&mut registry, parent.clone());
        }
        if let Some(mcp) = &self.mcp {
            mcp.register(&mut registry, &self.config)?;
        }
        if let Some(session_file) = &self.bot_session_file {
            crate::bot::register_bash_env(&mut registry, session_file);
        }
        Ok(registry)
    }
}

impl ChildRegistry for Children {
    fn build(
        &self,
        parent: &ToolContext,
        identity: &str,
        agent_id: &str,
    ) -> Result<Registry, ToolError> {
        let mut registry = self.base_registry()?;
        if self.config.modules.get("permissions") != Some(&false) {
            self.permissions.register_child(
                &mut registry,
                &self.config,
                &self.home,
                self.trusted,
                identity,
                agent_id,
            )?;
        }
        self.finish_registry(registry, parent)
    }

    fn build_default(&self, parent: &ToolContext, agent_id: &str) -> Result<Registry, ToolError> {
        let mut registry = self.base_registry()?;
        registry.register_context_provider(Arc::new(StaticContext(vec![
            super::exec::BASE_SYSTEM_PROMPT.into(),
        ])));
        if self.config.modules.get("permissions") != Some(&false) {
            self.permissions
                .register_default_child(&mut registry, &self.config, agent_id)?;
        }
        self.finish_registry(registry, parent)
    }
}

#[async_trait]
impl tiechui_module_subagents::ProjectConfirmation for super::approvals::Prompts {
    async fn confirm(
        &self,
        paths: Vec<PathBuf>,
        cancel: CancellationToken,
    ) -> Result<bool, ToolError> {
        use protocol::*;
        let request = ApprovalRequest::Questions {
            questions: vec![Question {
                id: "project-agents".into(),
                header: "Project agents".into(),
                question: format!(
                    "Run these untrusted project agent definitions?\n{}",
                    paths
                        .iter()
                        .map(|p| p.display().to_string())
                        .collect::<Vec<_>>()
                        .join("\n")
                ),
                options: Some(vec![
                    QuestionOption {
                        label: "Run".into(),
                        description: "Use these definitions for this dispatch.".into(),
                    },
                    QuestionOption {
                        label: "Cancel".into(),
                        description: "Do not run project agents.".into(),
                    },
                ]),
                secret: false,
                fixed_options: true,
            }],
        };
        Ok(
            matches!(self.interactions.ask(request, cancel).await, Some(ApprovalDecision::Accept { content: Some(v) }) if v["answers"]["project-agents"]["answers"].as_array().is_some_and(|a| a.iter().any(|v| v == "Run"))),
        )
    }
}

pub(crate) struct ExternalChildren {
    pub home: PathBuf,
    pub runtimes: Arc<tiechui_runtime::Registry>,
    pub initial_available: Vec<String>,
    pub permission_mode: SharedPermissionMode,
    pub interactions: Option<tiechui_core::Interactions>,
}

pub(crate) async fn probe_available_runtimes(runtimes: &tiechui_runtime::Registry) -> Vec<String> {
    let launch = runtimes.launch();
    let probes = runtimes.drivers().iter().map(|driver| async move {
        let probe = driver.probe(launch).await;
        probe.available.then(|| driver.id().to_owned())
    });
    futures::future::join_all(probes)
        .await
        .into_iter()
        .flatten()
        .collect()
}

fn permission_mode_name(mode: PermissionMode) -> &'static str {
    match mode {
        PermissionMode::Rules => "rules",
        PermissionMode::Auto => "auto",
        PermissionMode::Yolo => "yolo",
    }
}

fn rewrite_child_approval(request: ApprovalRequest, agent_id: &str) -> ApprovalRequest {
    match request {
        ApprovalRequest::Permission {
            call_id,
            tool,
            arguments,
            surface,
            values,
            matched_pattern,
            origin,
            session_patterns,
            preview,
            reason,
            ..
        } => ApprovalRequest::Permission {
            actor: Some(agent_id.into()),
            call_id,
            tool,
            arguments,
            surface,
            values,
            matched_pattern,
            origin,
            session_patterns,
            preview,
            reason,
        },
        other => other,
    }
}

fn auto_decline_decision(request: &ApprovalRequest) -> ApprovalDecision {
    match request {
        ApprovalRequest::Permission { .. } => ApprovalDecision::Deny {
            reason: Some(
                "External subagent approval is unavailable in non-interactive mode".into(),
            ),
        },
        ApprovalRequest::Elicitation { .. } => ApprovalDecision::Decline,
        _ => ApprovalDecision::Cancel,
    }
}

const EXT_CHILD_INPUT_PREFIX: &str = "ext-child-input";

fn should_forward_external_event(
    event: &EventKind,
    progress: &ChildProgress,
    cancelled: bool,
) -> bool {
    match event {
        EventKind::TokenUsageUpdated { .. } => progress.started_turn,
        EventKind::Error { .. } => progress.started_turn && !cancelled,
        EventKind::ItemStarted { .. }
        | EventKind::ItemDelta { .. }
        | EventKind::ItemCompleted { .. }
        | EventKind::SessionUpdated { .. }
        | EventKind::TurnCompleted { .. } => true,
        _ => false,
    }
}

fn cancel_pending_approvals(pending: &mut HashMap<ApprovalId, CancellationToken>) {
    for (_, token) in pending.drain() {
        token.cancel();
    }
}

struct ChildApproval {
    turn_id: Option<TurnId>,
    approval_id: ApprovalId,
    request: ApprovalRequest,
}

impl ExternalChildren {
    fn bridge_approval(
        &self,
        agent_id: &str,
        thread_id: ThreadId,
        approval: ChildApproval,
        submissions: mpsc::Sender<Box<Submission>>,
        pending: &mut HashMap<ApprovalId, CancellationToken>,
    ) {
        let ChildApproval {
            turn_id,
            approval_id,
            request,
        } = approval;
        let decline_immediately = self.interactions.is_none()
            || (matches!(request, ApprovalRequest::Elicitation { .. })
                && self.permission_mode.get() == PermissionMode::Yolo);
        if decline_immediately {
            let decision = auto_decline_decision(&request);
            tokio::spawn(async move {
                let _ = submissions
                    .send(Box::new(Submission {
                        id: SubmissionId(format!("ext-child-approval-{}", approval_id.0)),
                        thread_id,
                        epoch: SessionEpoch(0),
                        op: Op::ApprovalResponse {
                            approval_id,
                            turn_id,
                            decision,
                        },
                    }))
                    .await;
            });
            return;
        }
        let Some(interactions) = self.interactions.clone() else {
            return;
        };
        let rewritten = rewrite_child_approval(request, agent_id);
        let approval_cancel = CancellationToken::new();
        pending.insert(approval_id.clone(), approval_cancel.clone());
        tokio::spawn(async move {
            let decision = interactions
                .ask_for_turn(turn_id.clone(), rewritten, approval_cancel.clone())
                .await;
            if approval_cancel.is_cancelled() {
                return;
            }
            let decision = decision.unwrap_or(ApprovalDecision::Cancel);
            let _ = submissions
                .send(Box::new(Submission {
                    id: SubmissionId(format!("ext-child-approval-{}", approval_id.0)),
                    thread_id,
                    epoch: SessionEpoch(0),
                    op: Op::ApprovalResponse {
                        approval_id,
                        turn_id,
                        decision,
                    },
                }))
                .await;
        });
    }

    async fn prepare_config(
        &self,
        request: &mut ExternalChildRequest,
        cancel: &CancellationToken,
    ) -> Result<tiechui_runtime::SessionConfig, ToolError> {
        let store_path = request.store_path.take().ok_or_else(|| {
            ToolError("External subagent requires a persisted child session path".into())
        })?;
        let open = tiechui_runtime::Open::Subagent {
            path: store_path,
            cwd: request.cwd.clone(),
        };
        let mut config = tiechui_runtime::SessionConfig::new(self.home.clone(), open);
        config.project_trust = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(ToolError("Child cancelled".into())),
            res = crate::trust::resolve_project_trust(
                self.home.clone(),
                request.cwd.clone(),
                cancel.clone(),
            ) => res.map_err(ToolError)?,
        };
        let effective_mode = tiechui_runtime::clamp_child_permission_mode(
            Some(permission_mode_name(self.permission_mode.get())),
            None,
        );
        config.mode = Some(effective_mode);
        if !request.resumed {
            config.model = request.model.clone();
            config.runtime_options = request.runtime_options.clone();
        }
        Ok(config)
    }
}

#[async_trait]
impl ExternalRuntimes for ExternalChildren {
    fn initial_available(&self) -> Vec<String> {
        self.initial_available.clone()
    }

    async fn check_available(&self, runtime: &str) -> Result<(), ToolError> {
        let Some(driver) = self.runtimes.driver(runtime) else {
            let mut known = vec![DEFAULT_RUNTIME];
            known.extend(self.runtimes.driver_ids());
            return Err(ToolError(format!(
                "Unknown runtime '{runtime}'. Known runtimes: {}",
                known.join(", ")
            )));
        };
        let probe = driver.probe(self.runtimes.launch()).await;
        if !probe.available {
            let reason = probe.reason.unwrap_or_else(|| "probe failed".into());
            return Err(ToolError(format!(
                "Runtime '{runtime}' is unavailable: {reason}"
            )));
        }
        Ok(())
    }

    async fn run(
        &self,
        mut request: ExternalChildRequest,
        cancel: CancellationToken,
        events: Arc<dyn Fn(Event) + Send + Sync>,
    ) -> Result<(), ToolError> {
        if cancel.is_cancelled() {
            return Err(ToolError("Child cancelled".into()));
        }
        let driver = self
            .runtimes
            .driver(&request.runtime)
            .ok_or_else(|| ToolError(format!("Unknown runtime '{}'", request.runtime)))?;
        let capabilities = driver.capabilities();
        let backend = driver.backend(self.runtimes.launch()).map_err(ToolError)?;
        let config = self.prepare_config(&mut request, &cancel).await?;
        let session_shutdown = CancellationToken::new();
        let opened = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(ToolError("Child cancelled".into())),
            res = tiechui_runtime::open_session(
                &request.runtime,
                capabilities,
                backend,
                config,
                session_shutdown.clone(),
            ) => res.map_err(ToolError)?,
        };
        let thread_id = ThreadId(opened.id);
        let mut handle = opened.handle;
        let mut progress = ChildProgress::new(thread_id.clone());
        let mut pending_approvals: HashMap<ApprovalId, CancellationToken> = HashMap::new();
        let mut steer = request.steer.take();
        let prompt = if !request.resumed && !request.system.trim().is_empty() {
            format!("{}\n\n{}", request.system.trim(), request.task)
        } else {
            request.task
        };
        let mut initial_prompt = Some(prompt);
        let mut cancelled = false;

        loop {
            tokio::select! {
                biased;
                () = cancel.cancelled(), if !cancelled => {
                    cancelled = true;
                    cancel_pending_approvals(&mut pending_approvals);
                    session_shutdown.cancel();
                }
                text = next_child_steer(&mut steer), if !cancelled && initial_prompt.is_none() => {
                    send_child_input(
                        &handle.submissions,
                        &mut progress,
                        EXT_CHILD_INPUT_PREFIX,
                        text,
                        InputDelivery::Steer,
                        &session_shutdown,
                    )
                    .await;
                }
                recv = handle.events.recv() => {
                    match recv {
                        Ok(event) => {
                            match &event.event {
                                EventKind::ThreadStarted { .. } => {
                                    if let Some(prompt) = initial_prompt.take() {
                                        send_child_input(
                                            &handle.submissions,
                                            &mut progress,
                                            EXT_CHILD_INPUT_PREFIX,
                                            prompt,
                                            InputDelivery::FollowUp,
                                            &session_shutdown,
                                        )
                                        .await;
                                    }
                                    continue;
                                }
                                EventKind::ApprovalRequested {
                                    turn_id,
                                    approval_id,
                                    request: approval_req,
                                } => {
                                    if !cancelled {
                                        self.bridge_approval(
                                            &request.agent_id,
                                            thread_id.clone(),
                                            ChildApproval {
                                                turn_id: turn_id.clone(),
                                                approval_id: approval_id.clone(),
                                                request: approval_req.clone(),
                                            },
                                            handle.submissions.clone(),
                                            &mut pending_approvals,
                                        );
                                    }
                                    continue;
                                }
                                EventKind::ApprovalResolved { approval_id } => {
                                    if let Some(token) = pending_approvals.remove(approval_id) {
                                        token.cancel();
                                    }
                                    continue;
                                }
                                EventKind::TurnStarted { .. } => {
                                    progress.started_turn = true;
                                    progress.active_turn = true;
                                }
                                EventKind::ItemCompleted {
                                    item: Item::Known(KnownItem::UserMessage { .. }),
                                    ..
                                } => progress.seen_users += 1,
                                EventKind::TurnCompleted { turn } => {
                                    progress.active_turn = false;
                                    progress.terminal = true;
                                    progress.failed_or_interrupted |=
                                        turn.status != TurnStatus::Completed;
                                    if !cancelled {
                                        drain_child_steers(
                                            &mut steer,
                                            &handle.submissions,
                                            &mut progress,
                                            EXT_CHILD_INPUT_PREFIX,
                                            &session_shutdown,
                                        )
                                        .await;
                                        if progress.is_settled()
                                            && let Some(rx) = steer.as_mut()
                                        {
                                            rx.close();
                                            drain_child_steers(
                                                &mut steer,
                                                &handle.submissions,
                                                &mut progress,
                                                EXT_CHILD_INPUT_PREFIX,
                                                &session_shutdown,
                                            )
                                            .await;
                                        }
                                        if progress.is_settled() {
                                            session_shutdown.cancel();
                                        }
                                    }
                                }
                                _ => {}
                            }
                            if should_forward_external_event(&event.event, &progress, cancelled) {
                                deliver_child_event(
                                    &events,
                                    event,
                                    &session_shutdown,
                                    &mut progress.diagnostic,
                                );
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => {
                            progress.diagnostic = Some("Child event stream overflowed".into());
                            session_shutdown.cancel();
                        }
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
            }
        }

        cancel_pending_approvals(&mut pending_approvals);
        drop(handle.submissions);
        let task_result = handle.task.await;
        while let Ok(event) = handle.events.try_recv() {
            if let EventKind::TurnCompleted { turn } = &event.event {
                progress.active_turn = false;
                progress.terminal = true;
                progress.failed_or_interrupted |= turn.status != TurnStatus::Completed;
            }
            if should_forward_external_event(&event.event, &progress, cancelled) {
                deliver_child_event(&events, event, &session_shutdown, &mut progress.diagnostic);
            }
        }
        if cancelled {
            return Ok(());
        }
        match task_result {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                if progress.diagnostic.is_none() {
                    progress.diagnostic = Some(error);
                }
            }
            Err(error) => {
                progress.diagnostic = Some(format!("External child task panicked: {error}"));
            }
        }
        match progress.diagnostic.take() {
            Some(error) => Err(ToolError(error)),
            None if progress.terminal => Ok(()),
            None => Err(ToolError(
                "External child stopped before completing its turn".into(),
            )),
        }
    }
}

pub(crate) fn register(
    registry: &mut Registry,
    children: Children,
    home: PathBuf,
    trusted: bool,
    prompts: Option<Arc<dyn tiechui_module_subagents::ProjectConfirmation>>,
    external_runtimes: Option<Arc<dyn ExternalRuntimes>>,
) -> Result<Option<tiechui_module_subagents::SubagentsHandle>, ToolError> {
    if children.config.modules.get("subagents") == Some(&false) {
        return Ok(None);
    }
    tiechui_module_subagents::SubagentsModule {
        home,
        trusted,
        confirmation: prompts,
        children: Arc::new(children),
        external_runtimes,
    }
    .register_with_handle(registry)
    .map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tiechui_module_permissions::HeadlessPolicy;
    use tiechui_protocol::{SessionEpoch, ThreadId, TurnId};
    use tiechui_tools::ExecutionScope;

    fn fixture(sandbox: &tempfile::TempDir) -> (PathBuf, Children, ToolContext) {
        let cwd = sandbox.path().canonicalize().unwrap();
        let home = cwd.join("user-home");
        std::fs::create_dir_all(home.join("agents")).unwrap();
        let mut config = ModuleConfig::default();
        config.permissions.rules = Some(vec![PermissionRule {
            surface: "*".into(),
            pattern: "*".into(),
            action: PermissionAction::Allow,
            reason: None,
        }]);
        let children = Children {
            home: home.clone(),
            trusted: true,
            config,
            permissions: PermissionsModule::headless(
                cwd.clone(),
                home.clone(),
                HeadlessPolicy::Unavailable,
            ),
            rewind: cwd.join("rewind"),
            mcp: None,
            bot_session_file: None,
        };
        let parent = ToolContext {
            cwd,
            scope: ExecutionScope {
                thread_id: ThreadId("cli-parent".into()),
                turn_id: TurnId("cli-turn".into()),
            },
            epoch: SessionEpoch(1),
            branch: Arc::default(),
            cancel: CancellationToken::new(),
            updates: Arc::new(|_| {}),
            append_entry: Arc::new(|_| Ok(())),
            invoker: None,
            parent_session: None,
            origin: Default::default(),
        };
        (home, children, parent)
    }

    #[tokio::test]
    async fn build_default_mounts_tools_without_loading_default_agent_policy_file() {
        let sandbox = tempfile::tempdir().unwrap();
        let (home, children, parent) = fixture(&sandbox);
        std::fs::write(
            home.join("agents/default.md"),
            "---\nname: default\ndescription: disk\npermission:\n  read: deny\n---\n",
        )
        .unwrap();

        let unnamed = children.build_default(&parent, "ag1").unwrap();
        assert!(unnamed.tools().get("read").is_some());
        assert!(unnamed.tools().get("bash").is_some());
        assert!(unnamed.tools().get("subagent").is_none());
        assert_eq!(unnamed.context_providers().len(), 1);
        let fragments = unnamed.context_providers()[0]
            .fragments(
                &TurnInput {
                    cwd: parent.cwd.clone(),
                    content: vec![],
                },
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(fragments, vec![super::super::exec::BASE_SYSTEM_PROMPT]);

        let call = model::ToolCall {
            id: "read".into(),
            name: "read".into(),
            arguments: serde_json::json!({"path": "note.txt"}),
            opaque: None,
        };
        assert_eq!(
            unnamed.interceptors()[0]
                .interceptor
                .before(&call, parent.clone())
                .await
                .unwrap(),
            BeforeToolCall::Allow
        );

        let named = children.build(&parent, "default", "ag2").unwrap();
        assert!(named.context_providers().is_empty());
        assert!(matches!(
            named.interceptors()[0]
                .interceptor
                .before(&call, parent)
                .await
                .unwrap(),
            BeforeToolCall::Deny(_)
        ));
    }

    #[tokio::test]
    async fn dispatched_agent_enforces_permission_when_filename_differs_from_frontmatter_name() {
        let sandbox = tempfile::tempdir().unwrap();
        let (home, children, parent) = fixture(&sandbox);
        std::fs::write(
            home.join("agents/custom_file.md"),
            "---\nname: my-reviewer\ndescription: custom reviewer\npermission:\n  read: deny\n---\nReview prompt\n",
        )
        .unwrap();

        let discovered = tiechui_module_subagents::definitions::discover(
            &home,
            &parent.cwd,
            "user",
            &CancellationToken::new(),
        )
        .unwrap();
        let child = children
            .build(&parent, &discovered["my-reviewer"].name, "ag1")
            .unwrap();
        let call = model::ToolCall {
            id: "read".into(),
            name: "read".into(),
            arguments: serde_json::json!({"path": "note.txt"}),
            opaque: None,
        };
        assert!(matches!(
            child.interceptors()[0]
                .interceptor
                .before(&call, parent)
                .await
                .unwrap(),
            BeforeToolCall::Deny(_)
        ));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn native_external_subagent_project_settings_follow_trust() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let cwd = dir.path().join("work");
        let bin = dir.path().join("bin");
        let sessions = dir.path().join("subagents");
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(&sessions).unwrap();
        tiechui_config::private::create_dir_all(&home).unwrap();
        crate::trust::mock_claude::write_hook(&cwd, "echo native-subagent-hook");

        let (launch, launch_log) = crate::trust::mock_claude::install(&bin);
        let permission_mode = SharedPermissionMode::default();
        permission_mode.set(PermissionMode::Yolo);
        let runner = ExternalChildren {
            home: home.clone(),
            runtimes: Arc::new(tiechui_runtime::Registry::builtin(launch)),
            initial_available: vec!["claude".into()],
            permission_mode,
            interactions: None,
        };
        let make_request = |name: &str| ExternalChildRequest {
            agent_id: name.into(),
            runtime: "claude".into(),
            model: None,
            runtime_options: None,
            system: String::new(),
            task: "ping".into(),
            cwd: cwd.clone(),
            store_path: Some(sessions.join(format!("{name}.jsonl"))),
            resumed: false,
            steer: None,
        };

        runner
            .run(
                make_request("ag-untrusted"),
                CancellationToken::new(),
                Arc::new(|_| {}),
            )
            .await
            .unwrap();
        let launches = crate::trust::mock_claude::read_launches(&launch_log);
        assert_eq!(launches.len(), 1);
        crate::trust::mock_claude::assert_held(&launches[0], &cwd, "bypassPermissions");

        tiechui_config::TrustStore::new(&home)
            .set(&cwd, Some(true), &CancellationToken::new())
            .unwrap();
        runner
            .run(
                make_request("ag-trusted"),
                CancellationToken::new(),
                Arc::new(|_| {}),
            )
            .await
            .unwrap();
        let launches = crate::trust::mock_claude::read_launches(&launch_log);
        assert_eq!(launches.len(), 2);
        crate::trust::mock_claude::assert_unheld(&launches[1]);
    }
}
