use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
};
use tiechui_module_api::{
    model::ToolSpec,
    protocol::{DEFAULT_RUNTIME, RuntimeOptions, ThinkingLevel},
    serde_json::{self, Value, json},
    *,
};

use crate::{MAX_CONCURRENT_TASKS, MAX_PARALLEL_TASKS, definitions, state::DispatchMode};

fn runtime_schema(available_runtimes: &[String]) -> Value {
    let description = if available_runtimes.is_empty() {
        "Optional execution runtime (`chui` by default; no external runtimes are currently available on this host).".to_owned()
    } else {
        format!(
            "Optional execution runtime (`chui` by default). Available external runtimes on this host: {}. External runtimes do not support `fork: true`.",
            available_runtimes.join(", ")
        )
    };
    json!({
        "type": "string",
        "description": description,
    })
}

fn task_item_schema(
    thinking: &Value,
    runtime: &Value,
    runtime_options: &Value,
    allow_fork: bool,
) -> Value {
    let mut props = serde_json::Map::from_iter([
        ("agent".into(), json!({"type": "string"})),
        ("name".into(), json!({"type": "string"})),
        ("runtime".into(), runtime.clone()),
        ("background".into(), json!({"type": "boolean"})),
        ("task".into(), json!({"type": "string"})),
        ("cwd".into(), json!({"type": "string"})),
        ("model".into(), json!({"type": "string"})),
        ("thinking".into(), thinking.clone()),
        ("runtime_options".into(), runtime_options.clone()),
    ]);
    if allow_fork {
        props.insert("fork".into(), json!({"type": "boolean"}));
    }
    json!({
        "type": "object",
        "required": ["task"],
        "properties": props,
    })
}

pub(crate) fn dispatch_spec(available_runtimes: &[String]) -> ToolSpec {
    let thinking = json!({
        "type": "string",
        "enum": ["off", "minimal", "low", "medium", "high", "xhigh", "max", "inherit"]
    });
    let runtime = runtime_schema(available_runtimes);
    let runtime_options = RuntimeOptions::tool_schema();
    let parallel_task = task_item_schema(&thinking, &runtime, &runtime_options, true);
    let chain_task = task_item_schema(&thinking, &runtime, &runtime_options, false);
    let runtime_note = if available_runtimes.is_empty() {
        String::new()
    } else {
        format!(
            " Pass `runtime` to delegate to an external runtime on this host instead of native `chui` (available external runtimes: {}; external runtimes do not support `fork: true`).",
            available_runtimes.join(", ")
        )
    };
    ToolSpec {
        name: "subagent".into(),
        description: format!(
            "Delegate isolated tasks to the default general-purpose subagent, a named user/project agent, or a context-sharing fork (`fork: true`, which reuses the parent prompt cache prefix and cannot invoke subagent tools). Use exactly one of task, tasks (at most {MAX_PARALLEL_TASKS}), or chain (supports {{previous}}). Subagents run in the background by default: the call returns at once, you can keep working or end your turn, and you will receive an automatic completion notification when finished (do not poll); then call `subagent_result` with the result_id in that notification to read that execution's output. Set background to false only when you must wait for the result before doing anything else. Use `subagent_send` to steer a running subagent or resume a finished one by agent_id or name. Up to {MAX_CONCURRENT_TASKS} child tasks run concurrently across the session; extras queue. Project definitions require user trust or interactive confirmation.{runtime_note}"
        ),
        input_schema: json!({
            "type": "object",
            "properties": {
                "agent": {"type": "string"},
                "name": {"type": "string"},
                "runtime": runtime,
                "fork": {"type": "boolean"},
                "background": {"type": "boolean"},
                "task": {"type": "string"},
                "cwd": {"type": "string"},
                "model": {"type": "string"},
                "thinking": thinking,
                "runtime_options": runtime_options,
                "tasks": {"type": "array", "items": parallel_task},
                "chain": {"type": "array", "items": chain_task},
                "agentScope": {"type": "string", "enum": ["user", "project", "both"], "default": "user"}
            }
        }),
    }
}

pub(crate) fn send_spec() -> ToolSpec {
    ToolSpec {
        name: "subagent_send".into(),
        description: "Send a follow-up message to a running or queued subagent (injected at its next tool/turn boundary) or resume a finished subagent from its persisted session by agent_id or name. Defaults to background=true, sends an automatic completion notification when finished, and its output can be read via `subagent_result`.".into(),
        input_schema: json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["to", "message"],
            "properties": {
                "to": {"type": "string"},
                "message": {"type": "string"},
                "background": {"type": "boolean"}
            }
        }),
    }
}

pub(crate) fn result_spec() -> ToolSpec {
    ToolSpec {
        name: "subagent_result".into(),
        description: "Read-only lookup of a subagent task or chain dispatch result by result_id from its completion notification. Alternatively use id to read the latest result by agent_id or name, or a dispatch by dispatch_id. Pass exactly one identifier. Returns status, output preview (up to 50 KiB), diagnostic, turns, token usage, and archive path if output overflowed. Works after --resume. Do not poll subagent_result in a loop while a background subagent is running; wait for the automatic completion notification.".into(),
        input_schema: json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "result_id": {
                    "type": "string",
                    "description": "The exact execution identifier from a completion notification."
                },
                "id": {
                    "type": "string",
                    "description": "The agent_id (e.g. ag1), subagent name, or chain dispatch_id to read."
                }
            }
        }),
    }
}

pub(crate) fn stop_spec() -> ToolSpec {
    ToolSpec {
        name: "subagent_stop".into(),
        description: "Stop a running or queued subagent task or dispatch by agent_id, name, or dispatch ID. Stopped subagents do not send a completion notification.".into(),
        input_schema: json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["id"],
            "properties": {
                "id": {"type": "string"}
            }
        }),
    }
}

pub(crate) fn list_spec() -> ToolSpec {
    ToolSpec {
        name: "subagent_list".into(),
        description: "List all subagent tasks in the current session with their agent_id, name, agent, mode, state, model, turns, and task summary. Do not poll subagent_list in a loop waiting for background subagents; wait for the automatic completion notification and call `subagent_result` to read output.".into(),
        input_schema: json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {}
        }),
    }
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ResultLookup {
    Id(String),
    ResultId(String),
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSendParams {
    to: String,
    message: String,
    background: Option<bool>,
}

pub(crate) struct SendParams {
    pub to: String,
    pub message: String,
    pub background: bool,
}

pub(crate) fn parse_send_params(value: &Value) -> Result<SendParams, ToolError> {
    let raw: RawSendParams =
        serde_json::from_value(value.clone()).map_err(|e| ToolError(e.to_string()))?;
    let to = raw.to.trim().to_owned();
    if to.is_empty() {
        return Err(ToolError("`to` must not be empty".into()));
    }
    if raw.message.trim().is_empty() {
        return Err(ToolError("`message` must not be empty".into()));
    }
    Ok(SendParams {
        to,
        message: raw.message,
        background: raw.background.unwrap_or(true),
    })
}

#[derive(serde::Deserialize)]
pub(crate) struct RawTask {
    pub agent: Option<String>,
    pub name: Option<String>,
    pub runtime: Option<String>,
    pub fork: Option<bool>,
    pub background: Option<bool>,
    pub task: String,
    pub cwd: Option<String>,
    pub model: Option<String>,
    pub thinking: Option<String>,
    pub runtime_options: Option<RuntimeOptions>,
}

pub(crate) struct ValidatedTask {
    pub agent: Option<String>,
    pub name: Option<String>,
    pub runtime: Option<String>,
    pub fork: bool,
    pub background: Option<bool>,
    pub task: String,
    pub cwd: Option<String>,
    pub model: Option<String>,
    pub thinking: Option<ChildThinking>,
    pub runtime_options: Option<RuntimeOptions>,
}

#[derive(Clone)]
pub(crate) struct PreparedTask {
    pub id: String,
    pub name: Option<String>,
    pub runtime: Option<String>,
    pub background: bool,
    pub fork: bool,
    pub resumed: bool,
    pub label: String,
    pub custom_agent: Option<definitions::Definition>,
    pub task: String,
    pub cwd: Option<String>,
    pub resolved_cwd: Option<PathBuf>,
    pub model: Option<String>,
    pub thinking: Option<ThinkingLevel>,
    pub runtime_options: Option<RuntimeOptions>,
    pub silent_notify: bool,
}

pub(crate) fn resolve_background(
    item: Option<bool>,
    top_level: Option<bool>,
    agent: Option<bool>,
) -> bool {
    item.or(top_level).or(agent).unwrap_or(true)
}

fn has_value(value: &Value, key: &str) -> bool {
    value.get(key).is_some_and(|v| !v.is_null())
}

fn parse_top_background(value: &Value) -> Result<Option<bool>, ToolError> {
    let Some(raw) = value.get("background").filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    raw.as_bool()
        .map(Some)
        .ok_or_else(|| ToolError("`background` must be a boolean".into()))
}

fn parse_task_array(value: &Value, key: &str) -> Result<Option<Vec<RawTask>>, ToolError> {
    let Some(raw) = value.get(key).filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    serde_json::from_value(raw.clone())
        .map(Some)
        .map_err(|e| ToolError(e.to_string()))
}

fn reject_chain_fork_flag(value: &Value) -> Result<(), ToolError> {
    if has_value(value, "chain") && value.get("fork").and_then(Value::as_bool) == Some(true) {
        return Err(ToolError(
            "`fork: true` is not supported in `chain` mode".into(),
        ));
    }
    Ok(())
}

fn parse_mode(value: &Value) -> Result<(DispatchMode, Option<bool>, Vec<RawTask>), ToolError> {
    let top_bg = parse_top_background(value)?;
    reject_chain_fork_flag(value)?;
    let single = [
        "task",
        "agent",
        "name",
        "runtime",
        "fork",
        "cwd",
        "model",
        "thinking",
        "runtime_options",
    ]
    .into_iter()
    .any(|key| has_value(value, key));
    let modes = usize::from(single)
        + usize::from(has_value(value, "tasks"))
        + usize::from(has_value(value, "chain"));
    if modes != 1 {
        return Err(ToolError("Use exactly one of task, tasks, or chain".into()));
    }
    if let Some(parsed) = parse_task_array(value, "tasks")? {
        return Ok((DispatchMode::Parallel, top_bg, parsed));
    }
    if let Some(parsed) = parse_task_array(value, "chain")? {
        return Ok((DispatchMode::Chain, top_bg, parsed));
    }
    let parsed: RawTask =
        serde_json::from_value(value.clone()).map_err(|e| ToolError(e.to_string()))?;
    Ok((DispatchMode::Single, top_bg, vec![parsed]))
}

fn validate_name(raw: Option<String>) -> Result<Option<String>, ToolError> {
    let Some(name) = raw else {
        return Ok(None);
    };
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err(ToolError("Subagent name must not be blank".into()));
    }
    Ok(Some(trimmed.to_owned()))
}

fn validate_runtime(raw: Option<String>) -> Result<Option<String>, ToolError> {
    let Some(runtime) = raw else {
        return Ok(None);
    };
    let trimmed = runtime.trim();
    if trimmed.is_empty() {
        return Err(ToolError("Subagent runtime must not be blank".into()));
    }
    Ok(Some(trimmed.to_owned()))
}

fn validate_fork_exclusions(raw: &RawTask) -> Result<bool, ToolError> {
    let fork = raw.fork.unwrap_or(false);
    if !fork {
        return Ok(false);
    }
    if let Some(rt) = raw
        .runtime
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != DEFAULT_RUNTIME)
    {
        return Err(ToolError(format!(
            "`fork: true` is not supported with external runtime '{rt}'"
        )));
    }
    if raw.agent.is_some() {
        return Err(ToolError(
            "`fork: true` cannot be combined with `agent`".into(),
        ));
    }
    if raw.model.is_some() {
        return Err(ToolError(
            "`fork: true` cannot be combined with `model`".into(),
        ));
    }
    if raw.thinking.is_some() {
        return Err(ToolError(
            "`fork: true` cannot be combined with `thinking`".into(),
        ));
    }
    if raw.runtime_options.is_some() {
        return Err(ToolError(
            "`fork: true` cannot be combined with `runtime_options`".into(),
        ));
    }
    Ok(true)
}

fn normalize_agent_param(raw: Option<String>) -> Result<Option<String>, ToolError> {
    let Some(agent) = raw else {
        return Ok(None);
    };
    let trimmed = agent.trim();
    if trimmed.is_empty() {
        return Err(ToolError(
            "Agent name must not be blank; omit `agent` to use the default subagent".into(),
        ));
    }
    if definitions::is_reserved_name(trimmed) {
        return Err(ToolError(definitions::RESERVED_DEFAULT_ERROR.into()));
    }
    Ok(Some(trimmed.to_owned()))
}

fn validate_raw_task(raw: RawTask) -> Result<ValidatedTask, ToolError> {
    if raw.task.trim().is_empty() {
        return Err(ToolError("Tasks must not be empty".into()));
    }
    let fork = validate_fork_exclusions(&raw)?;
    let agent = normalize_agent_param(raw.agent)?;
    let name = validate_name(raw.name)?;
    let runtime = validate_runtime(raw.runtime)?;
    let thinking = raw
        .thinking
        .as_deref()
        .map(parse_child_thinking)
        .transpose()?;
    Ok(ValidatedTask {
        agent,
        name,
        runtime,
        fork,
        background: raw.background,
        task: raw.task,
        cwd: raw.cwd,
        model: raw.model,
        thinking,
        runtime_options: raw.runtime_options,
    })
}

fn ensure_unique_batch_names(tasks: &[ValidatedTask]) -> Result<(), ToolError> {
    let mut seen = BTreeSet::new();
    for name in tasks.iter().filter_map(|task| task.name.as_deref()) {
        if !seen.insert(name) {
            return Err(ToolError(format!(
                "Duplicate subagent name '{name}' in the same dispatch"
            )));
        }
    }
    Ok(())
}

pub(crate) fn parameters(
    value: &Value,
) -> Result<(DispatchMode, Option<bool>, Vec<ValidatedTask>), ToolError> {
    let (mode, top_bg, raw_tasks) = parse_mode(value)?;
    if raw_tasks.is_empty() {
        return Err(ToolError("Tasks must not be empty".into()));
    }
    if mode == DispatchMode::Parallel && raw_tasks.len() > MAX_PARALLEL_TASKS {
        return Err(ToolError(format!(
            "At most {MAX_PARALLEL_TASKS} parallel tasks are allowed"
        )));
    }
    let tasks = raw_tasks
        .into_iter()
        .map(validate_raw_task)
        .collect::<Result<Vec<_>, _>>()?;
    if mode == DispatchMode::Chain && tasks.iter().any(|task| task.fork) {
        return Err(ToolError(
            "`fork: true` is not supported in `chain` mode".into(),
        ));
    }
    ensure_unique_batch_names(&tasks)?;
    Ok((mode, top_bg, tasks))
}

fn unknown_agent_error(
    name: &str,
    agents: &BTreeMap<String, definitions::Definition>,
) -> ToolError {
    if agents.is_empty() {
        return ToolError(format!(
            "Unknown agent: {name}. No custom agents are defined in scope; omit `agent` to use the default subagent."
        ));
    }
    let available = agents.keys().cloned().collect::<Vec<_>>().join(", ");
    ToolError(format!(
        "Unknown agent: {name}. Available custom agents: {available} (or omit `agent` to use the default subagent)."
    ))
}

pub(crate) fn lookup_agent<'a>(
    name: &str,
    catalog: &'a definitions::Catalog,
) -> Result<&'a definitions::Definition, ToolError> {
    let key = name.trim();
    if definitions::is_reserved_name(key) {
        return Err(ToolError(definitions::RESERVED_DEFAULT_ERROR.into()));
    }
    if let Some(def) = catalog.agents.get(key) {
        return Ok(def);
    }
    if let Some((path, reason)) = catalog.invalid.get(key) {
        return Err(ToolError(format!(
            "Invalid agent definition '{key}' in {}: {reason}",
            path.display()
        )));
    }
    Err(unknown_agent_error(key, &catalog.agents))
}

fn resolve_model(task_model: Option<&str>, agent_model: Option<&str>) -> Option<String> {
    match task_model.or(agent_model) {
        None | Some("inherit") => None,
        Some(value) => Some(value.to_owned()),
    }
}

pub(crate) fn resolve_thinking(
    task_thinking: Option<ChildThinking>,
    agent_thinking: Option<ChildThinking>,
) -> Option<ThinkingLevel> {
    match task_thinking.or(agent_thinking) {
        None | Some(ChildThinking::Inherit) => None,
        Some(ChildThinking::Level(level)) => Some(level),
    }
}

pub(crate) fn resolve_runtime(
    task_runtime: Option<&str>,
    agent_runtime: Option<&str>,
) -> Option<String> {
    match task_runtime.or(agent_runtime) {
        None | Some(DEFAULT_RUNTIME) => None,
        Some(value) => Some(value.to_owned()),
    }
}

fn prepare_task(
    task: ValidatedTask,
    top_bg: Option<bool>,
    catalog: &definitions::Catalog,
    runner: &dyn ChildRunner,
) -> Result<PreparedTask, ToolError> {
    if task.fork {
        return Ok(PreparedTask {
            id: String::new(),
            name: task.name,
            runtime: None,
            background: resolve_background(task.background, top_bg, None),
            fork: true,
            resumed: false,
            label: "fork".into(),
            custom_agent: None,
            task: task.task,
            cwd: task.cwd,
            resolved_cwd: None,
            model: None,
            thinking: None,
            runtime_options: None,
            silent_notify: false,
        });
    }
    let (label, custom_agent) = match task.agent {
        None => ("default".to_owned(), None),
        Some(name) => {
            let def = lookup_agent(&name, catalog)?.clone();
            (def.name.clone(), Some(def))
        }
    };
    let agent_model = custom_agent.as_ref().and_then(|def| def.model.as_deref());
    let agent_thinking = custom_agent.as_ref().and_then(|def| def.thinking);
    let agent_bg = custom_agent.as_ref().and_then(|def| def.background);
    let agent_runtime = custom_agent.as_ref().and_then(|def| def.runtime.as_deref());
    let runtime = resolve_runtime(task.runtime.as_deref(), agent_runtime);
    let model = resolve_model(task.model.as_deref(), agent_model);
    let thinking = if runtime.is_some() {
        if task.thinking.is_some() {
            return Err(ToolError("external agents use runtime_options".into()));
        }
        None
    } else {
        if task.runtime_options.is_some() {
            return Err(ToolError("native agents use thinking".into()));
        }
        resolve_thinking(task.thinking, agent_thinking)
    };
    let background = resolve_background(task.background, top_bg, agent_bg);
    if runtime.is_none()
        && let Some(m) = model.as_deref()
    {
        runner.validate_model(m)?;
    }
    Ok(PreparedTask {
        id: String::new(),
        name: task.name,
        runtime,
        background,
        fork: false,
        resumed: false,
        label,
        custom_agent,
        task: task.task,
        cwd: task.cwd,
        resolved_cwd: None,
        model,
        thinking,
        runtime_options: task.runtime_options,
        silent_notify: false,
    })
}

pub(crate) fn prepare_tasks(
    mode: DispatchMode,
    top_bg: Option<bool>,
    tasks: Vec<ValidatedTask>,
    catalog: &definitions::Catalog,
    runner: &dyn ChildRunner,
) -> Result<Vec<PreparedTask>, ToolError> {
    let prepared = tasks
        .into_iter()
        .map(|task| prepare_task(task, top_bg, catalog, runner))
        .collect::<Result<Vec<_>, _>>()?;
    if mode == DispatchMode::Chain
        && prepared
            .windows(2)
            .any(|pair| pair[0].background != pair[1].background)
    {
        return Err(ToolError(
            "Chain steps cannot mix foreground and background execution".into(),
        ));
    }
    Ok(prepared)
}
