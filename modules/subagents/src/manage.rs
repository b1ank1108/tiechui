use std::{collections::BTreeMap, sync::Arc, time::Duration};
use tiechui_plugin_api::{
    model::{ToolCall, ToolSpec},
    protocol::*,
    serde_json::{Value, json},
    *,
};

use crate::{
    Service,
    dispatch::wait_done,
    output,
    params::{ResultLookup, dispatch_spec, list_spec, result_spec, send_spec, stop_spec},
    result_id,
    state::{DispatchMode, Target, add_token_usage},
};

const USAGE: &str = "Usage: /subagents [background|stop <id>]";

enum ManageKind {
    Dispatch,
    Send,
    Result,
    List,
    Stop,
}

pub(crate) struct ManageTool {
    service: Arc<Service>,
    kind: ManageKind,
    spec: ToolSpec,
}

impl ManageTool {
    pub fn dispatch(service: Arc<Service>, available_runtimes: &[String]) -> Self {
        Self {
            service,
            kind: ManageKind::Dispatch,
            spec: dispatch_spec(available_runtimes),
        }
    }

    pub fn send(service: Arc<Service>) -> Self {
        Self {
            service,
            kind: ManageKind::Send,
            spec: send_spec(),
        }
    }

    pub fn result(service: Arc<Service>) -> Self {
        Self {
            service,
            kind: ManageKind::Result,
            spec: result_spec(),
        }
    }

    pub fn list(service: Arc<Service>) -> Self {
        Self {
            service,
            kind: ManageKind::List,
            spec: list_spec(),
        }
    }

    pub fn stop(service: Arc<Service>) -> Self {
        Self {
            service,
            kind: ManageKind::Stop,
            spec: stop_spec(),
        }
    }

    fn run_result(&self, call: &ToolCall, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let query = serde_json::from_value(call.arguments.clone())
            .map_err(|err| ToolError(format!("Expected one id or result_id: {err}")))?;
        let state = self.service.lock_state()?;
        if state.session != ctx.scope.thread_id.0 {
            return Err(ToolError("Subagents belong to another session".into()));
        }
        match query {
            ResultLookup::Id(id) => resolve_result_output(&state, &id),
            ResultLookup::ResultId(id) => exact_result(&state, &id)
                .ok_or_else(|| ToolError(format!("Unknown subagent result_id: {id}"))),
        }
    }

    fn run_list(&self, call: &ToolCall, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        if call
            .arguments
            .as_object()
            .is_some_and(|obj| !obj.is_empty())
        {
            return Err(ToolError("subagent_list accepts no arguments".into()));
        }
        let state = self.service.lock_state()?;
        if state.session != ctx.scope.thread_id.0 {
            return Err(ToolError("Subagents belong to another session".into()));
        }
        let unique = collect_unique_tasks(&state);
        let mut lines = Vec::with_capacity(unique.len());
        let mut items = Vec::with_capacity(unique.len());
        for (dispatch_id, task) in &unique {
            lines.push(format_list_line(task));
            items.push(list_item_json(dispatch_id, task));
        }
        let text = if lines.is_empty() {
            "No subagents in this session.".into()
        } else {
            lines.join("\n")
        };
        Ok(ToolOutput {
            structured_content: Some(json!({ "agents": items })),
            ..ToolOutput::text(text)
        })
    }

    async fn run_stop(&self, call: &ToolCall, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let id = call.arguments["id"].as_str().unwrap_or_default().trim();
        if id.is_empty() {
            return Err(ToolError("`id` is required".into()));
        }
        let (target, waiters) = {
            let mut state = self.service.lock_state()?;
            if state.session != ctx.scope.thread_id.0 {
                return Err(ToolError("Subagents belong to another session".into()));
            }
            state.stop_target(id)?
        };
        self.service.changed();
        wait_done(waiters, Duration::from_secs(5)).await;
        self.service.flush_entries(ctx)?;
        let state = self.service.lock_state()?;
        Ok(stop_report(&state, id, &target))
    }
}

#[async_trait]
impl Tool for ManageTool {
    fn source(&self) -> Option<String> {
        Some("Built-in tools".into())
    }
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }
    fn concurrency(&self, _: &Value) -> Concurrency {
        Concurrency::Shared
    }
    async fn run(&self, call: ToolCall, ctx: ToolContext) -> Result<ToolOutput, ToolError> {
        match self.kind {
            ManageKind::Dispatch => self.service.dispatch(call, ctx).await,
            ManageKind::Send => self.service.send(call, ctx).await,
            ManageKind::Result => self.run_result(&call, &ctx),
            ManageKind::List => self.run_list(&call, &ctx),
            ManageKind::Stop => self.run_stop(&call, &ctx).await,
        }
    }
}

fn merge_list_task(prev: &AgentTask, latest: &AgentTask) -> AgentTask {
    let mut merged = latest.clone();
    merged.turns = prev.turns.saturating_add(latest.turns);
    if merged.model.is_empty() {
        merged.model = prev.model.clone();
    }
    if merged.runtime.is_none() {
        merged.runtime = prev.runtime.clone();
    }
    merged
}

fn collect_unique_tasks(state: &crate::state::State) -> Vec<(String, AgentTask)> {
    let mut index_by_id: BTreeMap<String, usize> = BTreeMap::new();
    let mut items: Vec<(String, AgentTask)> = Vec::new();
    for record in state.ordered_records() {
        for task in &record.tasks {
            if !task.id.is_empty()
                && let Some(&idx) = index_by_id.get(&task.id)
            {
                let merged = merge_list_task(&items[idx].1, task);
                items[idx] = (record.id.clone(), merged);
            } else {
                if !task.id.is_empty() {
                    index_by_id.insert(task.id.clone(), items.len());
                }
                items.push((record.id.clone(), task.clone()));
            }
        }
    }
    items
}

fn one_line_summary(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(120)
        .collect()
}

fn format_list_line(task: &AgentTask) -> String {
    let mode = match (task.background, task.fork) {
        (true, true) => "background/fork",
        (true, false) => "background",
        (false, true) => "foreground/fork",
        (false, false) => "foreground",
    };
    let alias = task
        .name
        .as_deref()
        .map_or_else(String::new, |name| format!(" ({name})"));
    let model = if task.model.is_empty() {
        "-".to_owned()
    } else {
        task.model.clone()
    };
    format!(
        "{}{}  {}  {}  {:?}  {}  {}t  {}",
        task.id,
        alias,
        task.agent,
        mode,
        task.state,
        model,
        task.turns,
        one_line_summary(&task.task)
    )
}

fn list_item_json(dispatch_id: &str, task: &AgentTask) -> Value {
    let mut obj = serde_json::Map::from_iter([
        ("id".into(), json!(task.id)),
        ("agent_id".into(), json!(task.id)),
        ("dispatch_id".into(), json!(dispatch_id)),
        ("name".into(), json!(task.name)),
        ("agent".into(), json!(task.agent)),
        ("background".into(), json!(task.background)),
        ("fork".into(), json!(task.fork)),
        ("state".into(), json!(task.state)),
        ("model".into(), json!(task.model)),
        ("turns".into(), json!(task.turns)),
        ("summary".into(), json!(one_line_summary(&task.task))),
        ("output_path".into(), json!(task.output_path)),
    ]);
    if let Some(runtime) = &task.runtime {
        obj.insert("runtime".into(), json!(runtime));
    }
    Value::Object(obj)
}

fn exact_result(state: &crate::state::State, id: &str) -> Option<ToolOutput> {
    let (dispatch_id, index) = result_id::decode(id)?;
    let record = state.records.get(&dispatch_id)?;
    match index {
        Some(index) => Some(format_task_result(&dispatch_id, record.tasks.get(index)?)),
        None => Some(format_dispatch_result(record)),
    }
}

fn resolve_result_output(state: &crate::state::State, id: &str) -> Result<ToolOutput, ToolError> {
    let target = state
        .resolve_target(id)
        .map_err(|_| unknown_result_error(state, id))?;
    match target {
        Target::Task {
            dispatch_id, index, ..
        } => {
            let task = aggregate_task(state, &dispatch_id, index)
                .ok_or_else(|| unknown_result_error(state, id))?;
            Ok(format_task_result(&dispatch_id, &task))
        }
        Target::Dispatch(dispatch_id) => format_dispatch_target(state, &dispatch_id, id),
    }
}

fn format_dispatch_target(
    state: &crate::state::State,
    dispatch_id: &str,
    requested: &str,
) -> Result<ToolOutput, ToolError> {
    let record = state
        .records
        .get(dispatch_id)
        .ok_or_else(|| unknown_result_error(state, requested))?;
    if DispatchMode::parse(&record.mode) == Some(DispatchMode::Single) && record.tasks.len() == 1 {
        let task = aggregate_task(state, dispatch_id, 0)
            .ok_or_else(|| unknown_result_error(state, requested))?;
        return Ok(format_task_result(dispatch_id, &task));
    }
    Ok(format_dispatch_result(record))
}

fn unknown_result_error(state: &crate::state::State, id: &str) -> ToolError {
    let mut available: Vec<String> = collect_unique_tasks(state)
        .into_iter()
        .map(|(_, task)| match task.name {
            Some(name) => format!("{} ({name})", task.id),
            None => task.id,
        })
        .collect();
    for record in state.ordered_records() {
        if DispatchMode::parse(&record.mode) == Some(DispatchMode::Chain) {
            available.push(format!("{} (chain)", record.id));
        }
    }
    if available.is_empty() {
        return ToolError(format!(
            "No subagent or dispatch '{id}' in this session; no subagents exist yet."
        ));
    }
    ToolError(format!(
        "No subagent or dispatch '{id}' in this session. Available: {}.",
        available.join(", ")
    ))
}

fn aggregate_task(
    state: &crate::state::State,
    dispatch_id: &str,
    index: usize,
) -> Option<AgentTask> {
    let latest = state.records.get(dispatch_id)?.tasks.get(index)?;
    if latest.id.is_empty() {
        return Some(latest.clone());
    }
    let mut turns = 0u64;
    let mut usage = TokenUsage::default();
    let mut model = String::new();
    let mut runtime = None;
    for task in state
        .ordered_records()
        .flat_map(|record| &record.tasks)
        .filter(|task| task.id == latest.id)
    {
        turns = turns.saturating_add(task.turns);
        usage = add_token_usage(usage, task.usage);
        if !task.model.is_empty() {
            model = task.model.clone();
        }
        if task.runtime.is_some() {
            runtime.clone_from(&task.runtime);
        }
    }
    let mut merged = latest.clone();
    merged.turns = turns;
    merged.usage = usage;
    if merged.model.is_empty() {
        merged.model = model;
    }
    if merged.runtime.is_none() {
        merged.runtime = runtime;
    }
    Some(merged)
}

fn append_output_body(lines: &mut Vec<String>, preview: &str, output_path: Option<&str>) {
    lines.push(String::new());
    if preview.is_empty() {
        lines.push("(no output)".into());
    } else {
        lines.push(preview.to_owned());
    }
    if let Some(path) = output_path {
        lines.push(String::new());
        lines.push(format!(
            "Full output archived at: {path} — use read to inspect the rest."
        ));
    }
}

fn format_task_result(dispatch_id: &str, task: &AgentTask) -> ToolOutput {
    let preview = output::prefix(&task.output, output::PREVIEW_BYTES);
    let truncated = task.output_path.is_some() || task.output.len() > preview.len();
    let model = if task.model.is_empty() {
        "-"
    } else {
        task.model.as_str()
    };
    let mut lines = vec![format!("agent_id: {}", task.id)];
    if let Some(name) = &task.name {
        lines.push(format!("name: {name}"));
    }
    if let Some(runtime) = &task.runtime {
        lines.push(format!("runtime: {runtime}"));
    }
    lines.push(format!("agent: {}", task.agent));
    lines.push(format!("model: {model}"));
    lines.push(format!("state: {:?}", task.state));
    lines.push(format!("turns: {}", task.turns));
    lines.push(format!(
        "usage: {} input / {} output tokens",
        task.usage.input, task.usage.output
    ));
    if task.state.active() {
        lines.push(
            "note: Subagent is still active; wait for its automatic completion notification rather than polling."
                .into(),
        );
    }
    if let Some(diag) = &task.diagnostic {
        lines.push(format!("diagnostic: {diag}"));
    }
    append_output_body(&mut lines, &preview, task.output_path.as_deref());
    let mut structured = serde_json::Map::from_iter([
        ("kind".into(), json!("task")),
        ("agent_id".into(), json!(task.id)),
        ("dispatch_id".into(), json!(dispatch_id)),
        ("name".into(), json!(task.name)),
        ("agent".into(), json!(task.agent)),
        ("model".into(), json!(task.model)),
        ("state".into(), json!(task.state)),
        ("turns".into(), json!(task.turns)),
        ("usage".into(), json!(task.usage)),
        ("diagnostic".into(), json!(task.diagnostic)),
        ("output".into(), json!(preview)),
        ("truncated".into(), json!(truncated)),
        ("output_path".into(), json!(task.output_path)),
    ]);
    if let Some(runtime) = &task.runtime {
        structured.insert("runtime".into(), json!(runtime));
    }
    ToolOutput {
        structured_content: Some(Value::Object(structured)),
        ..ToolOutput::text(lines.join("\n"))
    }
}

fn dispatch_state(record: &AgentDispatch) -> AgentState {
    if record.tasks.iter().any(|t| t.state == AgentState::Running) {
        AgentState::Running
    } else if record.tasks.iter().any(|t| t.state == AgentState::Waiting) {
        AgentState::Waiting
    } else if !record.tasks.is_empty()
        && record
            .tasks
            .iter()
            .all(|t| t.state == AgentState::Completed)
    {
        AgentState::Completed
    } else if record.tasks.iter().any(|t| t.state == AgentState::Failed) {
        AgentState::Failed
    } else {
        AgentState::Cancelled
    }
}

fn format_step_summary(index: usize, task: &AgentTask) -> String {
    let mut line = if task.model.is_empty() {
        format!(
            "- step {}: {} ({}) {:?}",
            index + 1,
            task.id,
            task.agent,
            task.state
        )
    } else {
        format!(
            "- step {}: {} ({}, {}) {:?}",
            index + 1,
            task.id,
            task.agent,
            task.model,
            task.state
        )
    };
    if let Some(diag) = &task.diagnostic {
        line.push_str(&format!(" — diagnostic: {diag}"));
    }
    if let Some(path) = &task.output_path {
        line.push_str(&format!(" — archive: {path}"));
    }
    line
}

fn select_final_step(record: &AgentDispatch) -> Option<&AgentTask> {
    record
        .tasks
        .iter()
        .rev()
        .find(|t| t.state == AgentState::Completed && !t.output.is_empty())
        .or_else(|| record.tasks.iter().rev().find(|t| !t.output.is_empty()))
        .or_else(|| record.tasks.last())
}

fn format_dispatch_result(record: &AgentDispatch) -> ToolOutput {
    let state = dispatch_state(record);
    let completed = record
        .tasks
        .iter()
        .filter(|t| t.state == AgentState::Completed)
        .count();
    let turns: u64 = record.tasks.iter().map(|t| t.turns).sum();
    let usage = record.tasks.iter().fold(TokenUsage::default(), |acc, t| {
        add_token_usage(acc, t.usage)
    });
    let mut lines = vec![
        format!("dispatch_id: {}", record.id),
        format!("mode: {}", record.mode),
        format!("state: {state:?}"),
        format!("steps: {completed}/{}", record.tasks.len()),
        format!("turns: {turns}"),
        format!(
            "usage: {} input / {} output tokens",
            usage.input, usage.output
        ),
    ];
    if state.active() {
        lines.push(
            "note: Dispatch is still active; wait for its automatic completion notification rather than polling."
                .into(),
        );
    }
    lines.push("Steps:".into());
    for (index, task) in record.tasks.iter().enumerate() {
        lines.push(format_step_summary(index, task));
    }
    let final_step = select_final_step(record);
    let preview = final_step
        .map(|task| output::prefix(&task.output, output::PREVIEW_BYTES))
        .unwrap_or_default();
    let output_path = final_step.and_then(|task| task.output_path.clone());
    let truncated =
        output_path.is_some() || final_step.is_some_and(|task| task.output.len() > preview.len());
    append_output_body(&mut lines, &preview, output_path.as_deref());
    let steps_json: Vec<Value> = record
        .tasks
        .iter()
        .map(|task| {
            json!({
                "agent_id": task.id,
                "name": task.name,
                "agent": task.agent,
                "model": task.model,
                "state": task.state,
                "turns": task.turns,
                "diagnostic": task.diagnostic,
                "output_path": task.output_path,
            })
        })
        .collect();
    ToolOutput {
        structured_content: Some(json!({
            "kind": "dispatch",
            "dispatch_id": record.id,
            "mode": record.mode,
            "state": state,
            "completed_steps": completed,
            "total_steps": record.tasks.len(),
            "turns": turns,
            "usage": usage,
            "steps": steps_json,
            "output": preview,
            "truncated": truncated,
            "output_path": output_path,
        })),
        ..ToolOutput::text(lines.join("\n"))
    }
}

fn stop_report(state: &crate::state::State, requested: &str, target: &Target) -> ToolOutput {
    let tasks: Vec<&AgentTask> = match target {
        Target::Task {
            dispatch_id, index, ..
        } => state
            .records
            .get(dispatch_id)
            .and_then(|r| r.tasks.get(*index))
            .into_iter()
            .collect(),
        Target::Dispatch(id) => state
            .records
            .get(id)
            .map(|r| r.tasks.iter().collect())
            .unwrap_or_default(),
    };
    let still_active = tasks.iter().any(|t| t.state.active());
    let text = match tasks.as_slice() {
        [single] if !still_active => format!("Subagent {} {:?}.", single.id, single.state),
        [single] => format!("Stopping subagent {}.", single.id),
        _ if !still_active => format!("Stopped {requested}."),
        _ => format!("Stopping {requested}."),
    };
    ToolOutput {
        structured_content: Some(json!({
            "id": requested,
            "agents": tasks.iter().map(|t| crate::dispatch::task_json(t)).collect::<Vec<_>>(),
        })),
        ..ToolOutput::text(text)
    }
}

impl Service {
    fn execute_command_action(&self, arguments: &str) -> Result<String, ToolError> {
        let mut words = arguments.split_whitespace();
        let (action, id, extra) = (words.next(), words.next(), words.next());
        if extra.is_some() {
            return Err(ToolError(USAGE.into()));
        }
        match (action, id) {
            (Some("background"), Some(id)) => {
                let mut state = self.lock_state()?;
                state.promote_target(id)?;
                drop(state);
                self.changed();
                Ok(format!("{id} moved to the background."))
            }
            (Some("stop"), Some(id)) => {
                let mut state = self.lock_state()?;
                let (_, waiters) = state.stop_target(id)?;
                drop(state);
                self.changed();
                Ok(if waiters.is_empty() {
                    format!("{id} is already settled.")
                } else {
                    format!("Stopping {id}.")
                })
            }
            _ => Err(ToolError(USAGE.into())),
        }
    }

    fn apply_input_action(&self, data: &Value) -> Result<(), ToolError> {
        let mut state = self.lock_state()?;
        if data["background_all"].as_bool() == Some(true) {
            state.promote_all();
        } else if let Some(target) = data["background"].as_str() {
            state.promote_target(target)?;
        } else if let Some(target) = data["stop"].as_str().or_else(|| data["cancel"].as_str()) {
            state.stop_target(target)?;
        }
        drop(state);
        self.changed();
        Ok(())
    }

    async fn emit_view(&self, session: &CommandSession, open: bool) -> Result<(), ToolError> {
        let view = {
            let mut state = self.lock_state()?;
            state.emitted = Some(state.revision);
            state.view(open)
        };
        session
            .host
            .apply(SessionEffect::Emit {
                kind: SUBAGENTS_EVENT.into(),
                data: json!(view),
            })
            .await
    }
}

#[async_trait]
impl Command for Service {
    fn info(&self) -> CommandInfo {
        CommandInfo {
            name: "subagents".into(),
            description:
                "View the main session and child tasks; move a foreground subagent to the background or stop it"
                    .into(),
            argument_hint: Some("[background|stop <id>]".into()),
            kind: Default::default(),
        }
    }
    fn background(&self) -> bool {
        true
    }
    fn allows_busy(&self, _: &str) -> bool {
        true
    }
    async fn run(&self, arguments: &str, _: CancellationToken) -> Result<String, ToolError> {
        if arguments.trim().is_empty() {
            return Err(ToolError(
                "Subagent viewer requires an interactive terminal".into(),
            ));
        }
        self.execute_command_action(arguments)
    }
    async fn session_run(
        &self,
        arguments: &str,
        session: CommandSession,
        _: CancellationToken,
    ) -> Result<String, ToolError> {
        if arguments.trim().is_empty() {
            self.emit_view(&session, true).await?;
            return Ok(String::new());
        }
        let message = self.execute_command_action(arguments)?;
        self.emit_view(&session, false).await?;
        Ok(message)
    }
    async fn input(
        &self,
        data: Value,
        session: CommandSession,
        _: CancellationToken,
    ) -> Result<String, ToolError> {
        if self.lock_state()?.session != session.branch.session_id {
            return Ok(String::new());
        }
        self.apply_input_action(&data)?;
        self.emit_view(&session, false).await?;
        Ok(String::new())
    }
}
