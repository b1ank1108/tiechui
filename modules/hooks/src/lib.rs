//! Command hooks using Codex's hooks.json and stdin/stdout contract.

mod config;
mod output;
mod runner;

pub use config::{Handler, Hook, OnFailure, approve, edit, trust};
pub use output::Outcome;

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::{StreamExt, stream::FuturesUnordered};
use serde::Serialize;
use tiechui_plugin_api::protocol::CommandInfo;
use tiechui_plugin_api::{
    ApprovalInterceptor, ApprovalVerdict, BeforeToolCall, CancellationToken, Command,
    LifecycleContext, LifecycleEvent, LifecycleInterceptor, LifecycleOutcome, Module, ModuleConfig,
    Registry, ToolContext, ToolError, ToolInterceptor, ToolOutput, async_trait,
    model::{Content, ToolCall},
    protocol::InputContent,
    serde_json::{self, Value, json},
    tools::CustomSessionEntry,
};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Event {
    SessionStart,
    UserPromptSubmit,
    PreToolUse,
    PostToolUse,
    PermissionRequest,
    PreCompact,
    Stop,
    SessionEnd,
}

impl Event {
    pub fn wire(self) -> &'static str {
        match self {
            Self::SessionStart => "SessionStart",
            Self::UserPromptSubmit => "UserPromptSubmit",
            Self::PreToolUse => "PreToolUse",
            Self::PostToolUse => "PostToolUse",
            Self::PermissionRequest => "PermissionRequest",
            Self::PreCompact => "PreCompact",
            Self::Stop => "Stop",
            Self::SessionEnd => "SessionEnd",
        }
    }
    pub fn from_wire(name: &str) -> Option<Self> {
        [
            Self::SessionStart,
            Self::UserPromptSubmit,
            Self::PreToolUse,
            Self::PostToolUse,
            Self::PermissionRequest,
            Self::PreCompact,
            Self::Stop,
            Self::SessionEnd,
        ]
        .into_iter()
        .find(|event| event.wire() == name)
    }
}

pub struct HooksModule {
    runtime: Arc<Runtime>,
    pub diagnostics: Vec<String>,
}

struct Runtime {
    hooks: Vec<Hook>,
    permission_mode: tiechui_plugin_api::SharedPermissionMode,
    context: Mutex<Option<LifecycleContext>>,
    tasks: Mutex<JoinSet<Outcome>>,
    limit: Arc<Semaphore>,
    shutdown: CancellationToken,
    pending: Mutex<BTreeMap<String, Outcome>>,
}

impl HooksModule {
    pub fn load(
        cwd: &Path,
        home: &Path,
        trusted: bool,
        permission_mode: tiechui_plugin_api::SharedPermissionMode,
        cancel: &CancellationToken,
    ) -> Result<Self, ToolError> {
        let cwd = cwd.canonicalize()?;
        let home = if home.is_absolute() {
            home.to_owned()
        } else {
            cwd.join(home)
        };
        let (hooks, diagnostics) = config::discover(&cwd, &home, trusted, cancel)?;
        Ok(Self {
            runtime: Arc::new(Runtime {
                hooks,
                permission_mode,
                context: Mutex::new(None),
                tasks: Mutex::new(JoinSet::new()),
                limit: Arc::new(Semaphore::new(8)),
                shutdown: CancellationToken::new(),
                pending: Mutex::new(BTreeMap::new()),
            }),
            diagnostics,
        })
    }
    pub fn hooks(&self) -> &[Hook] {
        &self.runtime.hooks
    }

    /// Dispatch has no dependency on the kernel.
    pub async fn dispatch(
        &self,
        event: Event,
        input: Value,
        matcher: Option<&str>,
        cwd: &Path,
        cancel: CancellationToken,
    ) -> Result<Outcome, ToolError> {
        self.runtime
            .dispatch(event, input, matcher, cwd, cancel)
            .await
    }
}

impl Module for HooksModule {
    fn id(&self) -> &'static str {
        "hooks"
    }
    fn register(&self, registry: &mut Registry, _: &ModuleConfig) -> Result<(), ToolError> {
        registry.register_tool_interceptor(self.runtime.clone(), Duration::MAX);
        registry.register_approval_interceptor(self.runtime.clone());
        registry.register_lifecycle_interceptor(self.runtime.clone());
        registry.register_compactor(self.runtime.clone());
        registry.register_command(Arc::new(ListCommand {
            runtime: self.runtime.clone(),
            diagnostics: self.diagnostics.clone(),
        }));
        Ok(())
    }
}

/// `/hooks`: each command hook with its event, matcher and trust, then load diagnostics.
struct ListCommand {
    runtime: Arc<Runtime>,
    diagnostics: Vec<String>,
}

#[async_trait]
impl Command for ListCommand {
    fn info(&self) -> CommandInfo {
        CommandInfo {
            name: "hooks".into(),
            description: "List command hooks".into(),
            argument_hint: None,
            kind: Default::default(),
        }
    }

    async fn run(&self, _: &str, _: CancellationToken) -> Result<String, ToolError> {
        let mut lines: Vec<String> = self
            .runtime
            .hooks
            .iter()
            .map(|hook| {
                let matcher = hook
                    .matcher
                    .as_deref()
                    .map(|m| format!(" {m}"))
                    .unwrap_or_default();
                let state = if hook.enabled {
                    hook.trust.as_str()
                } else {
                    "disabled"
                };
                format!(
                    "{}{matcher} · {state}\n  {}\n  {}",
                    hook.event.wire(),
                    hook.display_command(),
                    hook.path.display()
                )
            })
            .collect();
        if lines.is_empty() {
            lines.push("No hooks configured.".into());
        }
        lines.extend(self.diagnostics.iter().cloned());
        Ok(lines.join("\n"))
    }
}

fn canonical_tool_name(name: &str) -> &str {
    if matches!(name, "bash" | "exec_command") {
        "Bash"
    } else {
        name
    }
}

impl Runtime {
    fn matches_hook(
        hook: &Hook,
        event: Event,
        matcher: Option<&str>,
        canonical: Option<&str>,
    ) -> bool {
        hook.enabled
            && hook.event == event
            && (hook.matches(matcher)
                || canonical.is_some_and(|name| hook.matches(Some(name)))
                || matcher.is_some_and(|name| {
                    aliases(name).iter().any(|alias| hook.matches(Some(alias)))
                }))
    }

    fn has_matching_hook(
        &self,
        event: Event,
        matcher: Option<&str>,
        canonical: Option<&str>,
    ) -> bool {
        self.hooks
            .iter()
            .any(|hook| Self::matches_hook(hook, event, matcher, canonical))
    }

    fn drain_finished_tasks(&self, result: &mut Outcome) -> Result<(), ToolError> {
        let mut tasks = self
            .tasks
            .lock()
            .map_err(|_| ToolError("Hook task state unavailable".into()))?;
        while let Some(Ok(outcome)) = tasks.try_join_next() {
            merge(result, outcome);
        }
        Ok(())
    }

    async fn dispatch(
        &self,
        event: Event,
        mut input: Value,
        matcher: Option<&str>,
        cwd: &Path,
        cancel: CancellationToken,
    ) -> Result<Outcome, ToolError> {
        check(&cancel)?;
        let canonical = input["tool_name"].as_str().map(str::to_owned);
        if !self.has_matching_hook(event, matcher, canonical.as_deref()) {
            let mut result = Outcome::default();
            self.drain_finished_tasks(&mut result)?;
            return Ok(result);
        }
        input["hook_event_name"] = json!(event.wire());
        let input = serde_json::to_string(&input).map_err(|e| ToolError(e.to_string()))?;
        let mut pending = FuturesUnordered::new();
        let mut result = Outcome::default();
        for (index, hook) in self
            .hooks
            .iter()
            .enumerate()
            .filter(|(_, hook)| Self::matches_hook(hook, event, matcher, canonical.as_deref()))
        {
            if hook.asynchronous {
                let hook = hook.clone();
                let input = input.clone();
                let cwd = cwd.to_owned();
                let cancel = self.shutdown.child_token();
                let limit = self.limit.clone();
                self.tasks
                    .lock()
                    .map_err(|_| ToolError("Hook task state unavailable".into()))?
                    .spawn(async move {
                        let permit = tokio::select! {
                            _ = cancel.cancelled() => return Outcome::default(),
                            permit = limit.acquire_owned() => permit,
                        };
                        let Ok(_permit) = permit else {
                            return Outcome::default();
                        };
                        let mut output = execute(&hook, &input, &cwd, cancel).await;
                        output.block = None;
                        output.stop = None;
                        output.updated_input = None;
                        output.approval = None;
                        output
                    });
            } else {
                let input = &input;
                let cancel = cancel.child_token();
                pending.push(async move { (index, execute(hook, input, cwd, cancel).await) });
            }
        }
        // Completion order resolves competing rewrites; any block or denial wins.
        let mut completed = Vec::new();
        let mut updated = None;
        while let Some((index, outcome)) = pending.next().await {
            if outcome.updated_input.is_some() {
                updated = outcome.updated_input.clone();
            }
            completed.push((index, outcome));
        }
        completed.sort_by_key(|(index, _)| *index);
        for (_, outcome) in completed {
            merge(&mut result, outcome);
        }
        result.updated_input = updated;
        check(&cancel)?;
        self.drain_finished_tasks(&mut result)?;
        if result.block.is_some() {
            result.updated_input = None;
        }
        Ok(result)
    }

    fn input(&self, ctx: &LifecycleContext) -> Value {
        json!({"session_id": ctx.session_id, "turn_id": ctx.turn_id, "transcript_path": ctx.transcript_path,
        "cwd": ctx.cwd, "model": ctx.model, "permission_mode": match self.permission_mode.get() {
            tiechui_plugin_api::PermissionMode::Rules => "default",
            tiechui_plugin_api::PermissionMode::Auto => "auto",
            tiechui_plugin_api::PermissionMode::Yolo => "bypassPermissions",
        }})
    }

    fn tool_input(&self, call: &ToolCall, ctx: &ToolContext) -> Result<Value, ToolError> {
        let context = self
            .context
            .lock()
            .map_err(|_| ToolError("Hook context unavailable".into()))?;
        let mut input = self.input(&context.clone().unwrap_or_else(|| LifecycleContext {
            session_id: ctx.scope.thread_id.0.clone(),
            turn_id: ctx.scope.turn_id.0.clone(),
            cwd: ctx.cwd.clone(),
            transcript_path: None,
            model: String::new(),
        }));
        input["session_id"] = json!(ctx.scope.thread_id.0);
        input["turn_id"] = json!(ctx.scope.turn_id.0);
        input["cwd"] = json!(ctx.cwd);
        input["tool_name"] = json!(canonical_tool_name(&call.name));
        input["tool_input"] = call.arguments.clone();
        Ok(input)
    }
    fn take_pending_for_turn(&self, turn_id: &str) -> Result<LifecycleOutcome, ToolError> {
        let pending = self
            .pending
            .lock()
            .map_err(|_| ToolError("Hook context unavailable".into()))?
            .remove(turn_id)
            .unwrap_or_default();
        Ok(LifecycleOutcome {
            context: pending.context,
            stop: pending.stop,
            block: None,
            diagnostics: pending.diagnostics,
            system_messages: pending.system_messages,
        })
    }

    fn drain_before_request(&self, turn_id: &str) -> Result<LifecycleOutcome, ToolError> {
        let mut pending = self
            .pending
            .lock()
            .map_err(|_| ToolError("Hook context unavailable".into()))?
            .remove(turn_id)
            .unwrap_or_default();
        let mut tasks = self
            .tasks
            .lock()
            .map_err(|_| ToolError("Hook task state unavailable".into()))?;
        while let Some(Ok(outcome)) = tasks.try_join_next() {
            merge(&mut pending, outcome);
        }
        Ok(LifecycleOutcome {
            context: pending.context,
            stop: pending.stop,
            block: None,
            diagnostics: pending.diagnostics,
            system_messages: pending.system_messages,
        })
    }

    fn update_pending_for_event(
        &self,
        event: &LifecycleEvent,
        turn_id: &str,
    ) -> Result<(), ToolError> {
        let mut pending = self
            .pending
            .lock()
            .map_err(|_| ToolError("Hook context unavailable".into()))?;
        match event {
            LifecycleEvent::SessionStart { .. } | LifecycleEvent::SessionEnd => pending.clear(),
            LifecycleEvent::BeforeStop { .. } => {
                pending.remove(turn_id);
            }
            LifecycleEvent::UserInput { .. } => {
                pending.retain(|id, _| {
                    id == turn_id || id.starts_with("side-") || id.starts_with("command-")
                });
            }
            LifecycleEvent::BeforeCompaction { .. }
            | LifecycleEvent::BeforeRequest
            | LifecycleEvent::BeforeSideRequest => {}
        }
        Ok(())
    }
}

async fn execute(hook: &Hook, input: &str, cwd: &Path, cancel: CancellationToken) -> Outcome {
    match runner::run(hook, input, cwd, cancel).await {
        Ok(output) => output::parse(hook.event, hook.on_failure, output),
        Err(error) => {
            let msg = format!("{}: {error}", hook.path.display());
            let mut outcome = Outcome {
                diagnostics: vec![msg.clone()],
                ..Outcome::default()
            };
            output::fail_closed(hook.event, hook.on_failure, &mut outcome, msg);
            outcome
        }
    }
}

fn merge(result: &mut Outcome, outcome: Outcome) {
    result.context.extend(outcome.context);
    result.diagnostics.extend(outcome.diagnostics);
    result.system_messages.extend(outcome.system_messages);
    if result.block.is_none() {
        result.block = outcome.block;
    }
    if result.stop.is_none() {
        result.stop = outcome.stop;
    }
    if outcome.updated_input.is_some() {
        result.updated_input = outcome.updated_input;
    }
    if !matches!(result.approval, Some(ApprovalVerdict::Deny(_))) && outcome.approval.is_some() {
        result.approval = outcome.approval;
    }
}

fn audit(ctx: &ToolContext, event: Event, outcome: &Outcome) -> Result<(), ToolError> {
    (ctx.append_entry)(CustomSessionEntry {
        kind: "hooks.result".into(),
        data: json!({"event": event, "diagnostics": outcome.diagnostics, "context": outcome.context, "block": outcome.block, "stop": outcome.stop}),
    })
}

#[async_trait]
impl ToolInterceptor for Runtime {
    async fn before(&self, call: &ToolCall, ctx: ToolContext) -> Result<BeforeToolCall, ToolError> {
        let canonical = canonical_tool_name(&call.name);
        if !self.has_matching_hook(Event::PreToolUse, Some(&call.name), Some(canonical)) {
            check(&ctx.cancel)?;
            return Ok(BeforeToolCall::Allow);
        }
        let mut input = self.tool_input(call, &ctx)?;
        input["tool_use_id"] = json!(call.id);
        let outcome = self
            .dispatch(
                Event::PreToolUse,
                input,
                Some(&call.name),
                &ctx.cwd,
                ctx.cancel.clone(),
            )
            .await?;
        audit(&ctx, Event::PreToolUse, &outcome)?;
        if !outcome.context.is_empty() {
            self.pending
                .lock()
                .map_err(|_| ToolError("Hook context unavailable".into()))?
                .entry(ctx.scope.turn_id.0.clone())
                .or_default()
                .context
                .extend(outcome.context);
        }
        Ok(if let Some(reason) = outcome.block {
            BeforeToolCall::Deny(reason)
        } else if let Some(input) = outcome.updated_input {
            BeforeToolCall::Rewrite(input)
        } else {
            BeforeToolCall::Allow
        })
    }
    async fn after(
        &self,
        call: &ToolCall,
        output: &ToolOutput,
        ctx: ToolContext,
    ) -> Result<Option<ToolOutput>, ToolError> {
        if output.is_error {
            return Ok(None);
        }
        let canonical = canonical_tool_name(&call.name);
        if !self.has_matching_hook(Event::PostToolUse, Some(&call.name), Some(canonical)) {
            check(&ctx.cancel)?;
            return Ok(None);
        }
        let mut input = self.tool_input(call, &ctx)?;
        input["tool_use_id"] = json!(call.id);
        input["tool_response"] =
            serde_json::to_value(output).map_err(|e| ToolError(e.to_string()))?;
        let outcome = self
            .dispatch(
                Event::PostToolUse,
                input,
                Some(&call.name),
                &ctx.cwd,
                ctx.cancel.clone(),
            )
            .await?;
        audit(&ctx, Event::PostToolUse, &outcome)?;
        if let Some(reason) = outcome.stop {
            self.pending
                .lock()
                .map_err(|_| ToolError("Hook context unavailable".into()))?
                .entry(ctx.scope.turn_id.0.clone())
                .or_default()
                .stop
                .get_or_insert(reason);
        }
        if outcome.context.is_empty() {
            return Ok(None);
        }
        let mut output = output.clone();
        output.content.extend(
            outcome
                .context
                .into_iter()
                .map(|text| Content::Text { text, opaque: None }),
        );
        Ok(Some(output))
    }
}

#[async_trait]
impl ApprovalInterceptor for Runtime {
    async fn review(
        &self,
        call: &ToolCall,
        ctx: ToolContext,
    ) -> Result<Option<ApprovalVerdict>, ToolError> {
        let canonical = canonical_tool_name(&call.name);
        if !self.has_matching_hook(Event::PermissionRequest, Some(&call.name), Some(canonical)) {
            check(&ctx.cancel)?;
            return Ok(None);
        }
        let input = self.tool_input(call, &ctx)?;
        let outcome = self
            .dispatch(
                Event::PermissionRequest,
                input,
                Some(&call.name),
                &ctx.cwd,
                ctx.cancel.clone(),
            )
            .await?;
        audit(&ctx, Event::PermissionRequest, &outcome)?;
        Ok(outcome.approval)
    }
}

fn prompt_text(content: &[InputContent]) -> String {
    content
        .iter()
        .filter_map(|part| match part {
            InputContent::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[async_trait]
impl LifecycleInterceptor for Runtime {
    async fn on_event(
        &self,
        event: &LifecycleEvent,
        ctx: &LifecycleContext,
        cancel: CancellationToken,
    ) -> Result<LifecycleOutcome, ToolError> {
        if matches!(event, LifecycleEvent::BeforeSideRequest) {
            return self.take_pending_for_turn(&ctx.turn_id);
        }
        *self
            .context
            .lock()
            .map_err(|_| ToolError("Hook context unavailable".into()))? = Some(ctx.clone());
        if matches!(event, LifecycleEvent::BeforeRequest) {
            return self.drain_before_request(&ctx.turn_id);
        }
        self.update_pending_for_event(event, &ctx.turn_id)?;
        let (hook_event, matcher) = match event {
            LifecycleEvent::BeforeRequest | LifecycleEvent::BeforeSideRequest => {
                unreachable!("handled above")
            }
            LifecycleEvent::SessionStart { resumed } => (
                Event::SessionStart,
                Some(if *resumed { "resume" } else { "startup" }),
            ),
            LifecycleEvent::UserInput { .. } => (Event::UserPromptSubmit, None),
            LifecycleEvent::BeforeCompaction { automatic } => (
                Event::PreCompact,
                Some(if *automatic { "auto" } else { "manual" }),
            ),
            LifecycleEvent::BeforeStop { .. } => (Event::Stop, None),
            LifecycleEvent::SessionEnd => (Event::SessionEnd, Some("other")),
        };
        let outcome = if self.has_matching_hook(hook_event, matcher, None) {
            let mut input = self.input(ctx);
            match event {
                LifecycleEvent::BeforeRequest | LifecycleEvent::BeforeSideRequest => {
                    unreachable!("handled above")
                }
                LifecycleEvent::SessionStart { .. } => {
                    input.as_object_mut().map(|map| map.remove("turn_id"));
                    input["source"] = json!(matcher.unwrap_or("startup"));
                }
                LifecycleEvent::UserInput { content } => {
                    input["prompt"] = json!(prompt_text(content));
                }
                LifecycleEvent::BeforeCompaction { .. } => {
                    input
                        .as_object_mut()
                        .map(|map| map.remove("permission_mode"));
                    input["trigger"] = json!(matcher.unwrap_or("manual"));
                }
                LifecycleEvent::BeforeStop {
                    active,
                    last_message,
                } => {
                    input["stop_hook_active"] = json!(active);
                    input["last_assistant_message"] = json!(last_message);
                }
                LifecycleEvent::SessionEnd => {
                    input = json!({"session_id": ctx.session_id, "transcript_path": ctx.transcript_path, "cwd": ctx.cwd, "reason": "other"});
                }
            }
            self.dispatch(hook_event, input, matcher, &ctx.cwd, cancel)
                .await?
        } else {
            check(&cancel)?;
            let mut outcome = Outcome::default();
            self.drain_finished_tasks(&mut outcome)?;
            outcome
        };
        if hook_event == Event::SessionEnd {
            self.shutdown.cancel();
            self.tasks
                .lock()
                .map_err(|_| ToolError("Hook task state unavailable".into()))?
                .abort_all();
        }
        Ok(LifecycleOutcome {
            context: outcome.context,
            stop: outcome.stop,
            block: outcome.block,
            diagnostics: outcome.diagnostics,
            system_messages: outcome.system_messages,
        })
    }

    fn pending_stop(&self, turn_id: &str, take: bool) -> Result<Option<String>, ToolError> {
        let mut pending = self
            .pending
            .lock()
            .map_err(|_| ToolError("Hook context unavailable".into()))?;
        if take {
            let stop = pending
                .get_mut(turn_id)
                .and_then(|outcome| outcome.stop.take());
            if stop.is_some() {
                pending.remove(turn_id);
            }
            Ok(stop)
        } else {
            Ok(pending
                .get(turn_id)
                .and_then(|outcome| outcome.stop.clone()))
        }
    }
}

#[async_trait]
impl tiechui_plugin_api::Compactor for Runtime {
    async fn before_compact(
        &self,
        context: &tiechui_plugin_api::CompactionContext,
        cancel: CancellationToken,
    ) -> Result<tiechui_plugin_api::CompactionOutcome, ToolError> {
        let outcome = self
            .on_event(
                &LifecycleEvent::BeforeCompaction {
                    automatic: context.reason
                        != tiechui_plugin_api::protocol::CompactionReason::Manual,
                },
                &context.lifecycle,
                cancel,
            )
            .await?;
        Ok(if let Some(reason) = outcome.stop.or(outcome.block) {
            tiechui_plugin_api::CompactionOutcome::Stop(reason)
        } else {
            tiechui_plugin_api::CompactionOutcome::Continue
        })
    }
}

fn aliases(name: &str) -> &'static [&'static str] {
    match name {
        "read" => &["Read"],
        "write" => &["Write"],
        "edit" => &["Edit"],
        "apply_patch" => &["Write", "Edit"],
        _ => &[],
    }
}

fn check(cancel: &CancellationToken) -> Result<(), ToolError> {
    if cancel.is_cancelled() {
        Err(ToolError("Operation aborted".into()))
    } else {
        Ok(())
    }
}
