use std::collections::{HashMap, HashSet};

use serde_json::Value;
use sha2::{Digest, Sha256};
use tiechui_model::{Content, ToolCall};
use tiechui_protocol::{AgentState, ProgramCall, ProgramCallState, ProgramRun, ShellState};
use tiechui_tools::ToolOutput;

const RUNAWAY_THRESHOLD: u32 = 3;
const TASK_POLLING_NO_PROGRESS_CODE: &str = "TASK_POLLING_NO_PROGRESS";
const MAX_ERROR_CODE_LEN: usize = 128;
const MAX_ERROR_TEXT_CHARS: usize = 512;
const MAX_ERROR_SCAN_BYTES: usize = 4096;

type Digest32 = [u8; 32];

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct FailureFamilyKey {
    tool_name: String,
    error_signature: String,
    arguments_hash: Digest32,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum PollingTarget {
    ShellTask(String),
    ShellList,
    Subagent(String),
    SubagentList,
}

impl PollingTarget {
    fn describe(&self) -> String {
        match self {
            Self::ShellTask(id) => format!("shell task `{id}`"),
            Self::ShellList => "shell tasks (`shell_list`)".into(),
            Self::Subagent(id) => format!("subagent `{id}`"),
            Self::SubagentList => "subagent tasks (`subagent_list`)".into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PollingObservation {
    cursor: Option<u64>,
    explicit_progress: bool,
    snapshot: Option<Digest32>,
    forced_no_progress: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PollingEvent {
    Reset(PollingTarget),
    Observe {
        target: PollingTarget,
        observation: PollingObservation,
    },
}

impl PollingEvent {
    fn target(&self) -> &PollingTarget {
        match self {
            Self::Reset(target) | Self::Observe { target, .. } => target,
        }
    }

    fn is_forced(&self) -> bool {
        matches!(
            self,
            Self::Observe {
                observation: PollingObservation {
                    forced_no_progress: true,
                    ..
                },
                ..
            }
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PollStreakState {
    cursor: Option<u64>,
    snapshot: Option<Digest32>,
    no_progress: u32,
}

impl PollStreakState {
    fn advance(prev: Option<&Self>, obs: &PollingObservation) -> Self {
        let Some(prev) = prev else {
            return Self {
                cursor: obs.cursor,
                snapshot: obs.snapshot,
                no_progress: u32::from(!obs.explicit_progress),
            };
        };
        let (cursor, progressed) = match (prev.cursor, obs.cursor) {
            (Some(p), Some(c)) => (Some(p.max(c)), c > p),
            (p, c) => (
                c.or(p),
                match (prev.snapshot, obs.snapshot) {
                    (Some(p), Some(c)) => c != p,
                    (None, None) => obs.explicit_progress,
                    _ => false,
                },
            ),
        };
        Self {
            cursor,
            snapshot: obs.snapshot.or(prev.snapshot),
            no_progress: if progressed {
                0
            } else {
                prev.no_progress.saturating_add(1)
            },
        }
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct ToolExecution {
    failures: Vec<FailureFamilyKey>,
    polling: Vec<PollingEvent>,
    has_non_polling_success: bool,
}

impl ToolExecution {
    pub(crate) fn from_output(call: &ToolCall, output: &ToolOutput) -> Self {
        if call.name == "run_code"
            && let Some(program) = parse_program_run(output.details.as_ref())
        {
            return project_program_run(call, output, &program);
        }
        if is_polling_tool(&call.name) {
            return project_top_level_polling_call(call, output);
        }
        project_top_level_call(call, output)
    }
}

fn is_polling_tool(name: &str) -> bool {
    matches!(
        name,
        "shell_output" | "shell_list" | "subagent_result" | "subagent_list"
    )
}

fn project_top_level_polling_call(call: &ToolCall, output: &ToolOutput) -> ToolExecution {
    if output.is_error {
        let mut exec = project_top_level_call(call, output);
        if let Some(target) = polling_target_from_args(&call.name, &call.arguments) {
            exec.polling.push(PollingEvent::Reset(target));
        }
        return exec;
    }
    let event = match call.name.as_str() {
        "shell_output" => project_shell_output(&call.arguments, output),
        "shell_list" => project_shell_list(output),
        "subagent_result" => project_subagent_result(&call.arguments, output),
        "subagent_list" => project_subagent_list(output),
        _ => None,
    };
    ToolExecution {
        failures: Vec::new(),
        polling: event.into_iter().collect(),
        has_non_polling_success: false,
    }
}

fn project_top_level_call(call: &ToolCall, output: &ToolOutput) -> ToolExecution {
    if !output.is_error {
        return ToolExecution {
            failures: Vec::new(),
            polling: Vec::new(),
            has_non_polling_success: true,
        };
    }
    let text = joined_text(&output.content);
    if is_cancellation_error(&text) {
        return ToolExecution::default();
    }
    if is_expected_search_no_match(
        &call.name,
        &call.arguments,
        &text,
        output.structured_content.as_ref(),
    ) {
        return ToolExecution {
            failures: Vec::new(),
            polling: Vec::new(),
            has_non_polling_success: true,
        };
    }
    ToolExecution {
        failures: vec![FailureFamilyKey {
            tool_name: call.name.clone(),
            error_signature: normalize_error_signature(
                output.details.as_ref(),
                output.structured_content.as_ref(),
                &text,
            ),
            arguments_hash: hash_canonical_json(&call.arguments),
        }],
        polling: Vec::new(),
        has_non_polling_success: false,
    }
}

fn parse_program_run(details: Option<&Value>) -> Option<ProgramRun> {
    let details = details?;
    serde_json::from_value(details.clone()).ok()
}

fn project_program_run(
    call: &ToolCall,
    output: &ToolOutput,
    program: &ProgramRun,
) -> ToolExecution {
    let last_completed = last_completed_child_indices(&program.calls);
    let outer_text_hash = hash_str(&joined_text(&output.content));
    let mut exec = ToolExecution::default();
    let mut has_failed_child = false;
    for (idx, child) in program.calls.iter().enumerate() {
        has_failed_child |=
            observe_program_child(child, idx, &last_completed, outer_text_hash, &mut exec);
    }
    if !has_failed_child && output.is_error {
        return project_top_level_call(call, output);
    }
    if program.calls.is_empty() && !output.is_error {
        exec.has_non_polling_success = true;
    }
    exec
}

fn observe_program_child(
    child: &ProgramCall,
    idx: usize,
    last_completed: &HashMap<(String, Digest32), usize>,
    outer_text_hash: Digest32,
    exec: &mut ToolExecution,
) -> bool {
    match child.state {
        ProgramCallState::Failed => {
            collect_failed_program_child(
                child,
                idx,
                last_completed,
                &mut exec.failures,
                &mut exec.polling,
            );
            true
        }
        ProgramCallState::Completed => {
            observe_completed_program_child(child, outer_text_hash, exec);
            false
        }
        ProgramCallState::Running | ProgramCallState::Cancelled => false,
    }
}

fn observe_completed_program_child(
    child: &ProgramCall,
    outer_text_hash: Digest32,
    exec: &mut ToolExecution,
) {
    if is_polling_tool(&child.name) {
        if let Some(event) = project_completed_program_polling_child(child, outer_text_hash) {
            exec.polling.push(event);
        }
    } else {
        exec.has_non_polling_success = true;
    }
}

fn last_completed_child_indices(calls: &[ProgramCall]) -> HashMap<(String, Digest32), usize> {
    let mut last = HashMap::new();
    for (idx, child) in calls.iter().enumerate() {
        if child.state == ProgramCallState::Completed {
            last.insert(
                (child.name.clone(), hash_canonical_json(&child.arguments)),
                idx,
            );
        }
    }
    last
}

fn collect_failed_program_child(
    child: &ProgramCall,
    index: usize,
    last_completed: &HashMap<(String, Digest32), usize>,
    failures: &mut Vec<FailureFamilyKey>,
    polling: &mut Vec<PollingEvent>,
) {
    let err_text = child.error.as_deref().unwrap_or("");
    if err_text.contains(TASK_POLLING_NO_PROGRESS_CODE) {
        polling.push(project_ptc_polling_no_progress(child, err_text));
        return;
    }
    if let Some(key) = project_failed_program_child(child, index, last_completed, err_text) {
        failures.push(key);
    }
}

fn project_failed_program_child(
    child: &ProgramCall,
    index: usize,
    last_completed: &HashMap<(String, Digest32), usize>,
    err_text: &str,
) -> Option<FailureFamilyKey> {
    if is_cancellation_error(err_text)
        || is_expected_search_no_match(&child.name, &child.arguments, err_text, None)
    {
        return None;
    }
    let arguments_hash = hash_canonical_json(&child.arguments);
    if last_completed
        .get(&(child.name.clone(), arguments_hash))
        .is_some_and(|&completed_at| completed_at > index)
    {
        return None;
    }
    Some(FailureFamilyKey {
        tool_name: child.name.clone(),
        error_signature: normalize_error_signature(None, None, err_text),
        arguments_hash,
    })
}

fn project_ptc_polling_no_progress(child: &ProgramCall, err_text: &str) -> PollingEvent {
    let task_id = non_empty_str(child.arguments.get("task_id"))
        .or_else(|| parse_task_id_from_polling_error(err_text))
        .unwrap_or("unknown")
        .to_owned();
    let cursor = parse_cursor_from_text(err_text)
        .or_else(|| child.arguments.get("cursor").and_then(Value::as_u64));
    PollingEvent::Observe {
        target: PollingTarget::ShellTask(task_id),
        observation: PollingObservation {
            cursor,
            explicit_progress: false,
            snapshot: None,
            forced_no_progress: true,
        },
    }
}

fn project_completed_program_polling_child(
    child: &ProgramCall,
    outer_text_hash: Digest32,
) -> Option<PollingEvent> {
    let target = polling_target_from_args(&child.name, &child.arguments)?;
    let cursor = child.arguments.get("cursor").and_then(Value::as_u64);
    Some(PollingEvent::Observe {
        target,
        observation: PollingObservation {
            cursor,
            explicit_progress: false,
            snapshot: Some(outer_text_hash),
            forced_no_progress: false,
        },
    })
}

fn polling_target_from_args(name: &str, arguments: &Value) -> Option<PollingTarget> {
    match name {
        "shell_output" => non_empty_str(arguments.get("task_id"))
            .map(|id| PollingTarget::ShellTask(id.to_owned())),
        "shell_list" => Some(PollingTarget::ShellList),
        "subagent_result" => non_empty_str(arguments.get("id"))
            .or_else(|| non_empty_str(arguments.get("result_id")))
            .map(|id| PollingTarget::Subagent(id.to_owned())),
        "subagent_list" => Some(PollingTarget::SubagentList),
        _ => None,
    }
}

fn project_shell_output(arguments: &Value, output: &ToolOutput) -> Option<PollingEvent> {
    let structured = output
        .structured_content
        .as_ref()
        .and_then(Value::as_object);
    let shell_details = output
        .details
        .as_ref()
        .and_then(|d| d.get("shell"))
        .and_then(Value::as_object);
    let task_id = structured
        .and_then(|s| non_empty_str(s.get("task_id")))
        .or_else(|| shell_details.and_then(|d| non_empty_str(d.get("task_id"))))
        .or_else(|| non_empty_str(arguments.get("task_id")))?
        .to_owned();
    let target = PollingTarget::ShellTask(task_id);
    let state = structured
        .and_then(|s| s.get("state"))
        .or_else(|| shell_details.and_then(|d| d.get("state")))
        .and_then(|v| serde_json::from_value::<ShellState>(v.clone()).ok());
    if let Some(state) = state
        && !state.active()
    {
        return Some(PollingEvent::Reset(target));
    }
    let text = joined_text(&output.content);
    let cursor = structured
        .and_then(|s| s.get("cursor"))
        .and_then(Value::as_u64)
        .or_else(|| parse_cursor_from_text(&text))
        .or_else(|| arguments.get("cursor").and_then(Value::as_u64));
    let explicit_progress = shell_details
        .and_then(|d| d.get("new_output"))
        .and_then(Value::as_bool)
        .or_else(|| {
            structured
                .and_then(|s| s.get("output"))
                .and_then(Value::as_str)
                .map(|out| !out.is_empty())
        })
        .unwrap_or(false);
    let snapshot = state.is_none().then(|| hash_str(&text));
    Some(PollingEvent::Observe {
        target,
        observation: PollingObservation {
            cursor,
            explicit_progress,
            snapshot,
            forced_no_progress: false,
        },
    })
}

fn project_shell_list(output: &ToolOutput) -> Option<PollingEvent> {
    let tasks = output
        .structured_content
        .as_ref()
        .and_then(|v| v.get("tasks"))
        .and_then(Value::as_array)?;
    let mut active_any = false;
    let mut summary = Vec::with_capacity(tasks.len());
    for task in tasks {
        let id = non_empty_str(task.get("task_id")).unwrap_or_default();
        let state = task
            .get("state")
            .and_then(|v| serde_json::from_value::<ShellState>(v.clone()).ok());
        if state.is_some_and(ShellState::active) {
            active_any = true;
        }
        summary.push((id.to_owned(), state.map_or("", ShellState::label)));
    }
    if !active_any {
        return Some(PollingEvent::Reset(PollingTarget::ShellList));
    }
    summary.sort_unstable();
    Some(PollingEvent::Observe {
        target: PollingTarget::ShellList,
        observation: PollingObservation {
            cursor: None,
            explicit_progress: false,
            snapshot: Some(hash_str_pairs(&summary)),
            forced_no_progress: false,
        },
    })
}

fn project_subagent_result(arguments: &Value, output: &ToolOutput) -> Option<PollingEvent> {
    let structured = output.structured_content.as_ref()?.as_object()?;
    let target_id = non_empty_str(structured.get("agent_id"))
        .or_else(|| non_empty_str(structured.get("dispatch_id")))
        .or_else(|| non_empty_str(arguments.get("id")))
        .or_else(|| non_empty_str(arguments.get("result_id")))?
        .to_owned();
    let target = PollingTarget::Subagent(target_id);
    let state = structured
        .get("state")
        .and_then(|v| serde_json::from_value::<AgentState>(v.clone()).ok())?;
    if !state.active() {
        return Some(PollingEvent::Reset(target));
    }
    let snapshot = hash_subagent_snapshot(structured);
    Some(PollingEvent::Observe {
        target,
        observation: PollingObservation {
            cursor: None,
            explicit_progress: false,
            snapshot: Some(snapshot),
            forced_no_progress: false,
        },
    })
}

fn project_subagent_list(output: &ToolOutput) -> Option<PollingEvent> {
    let agents = output
        .structured_content
        .as_ref()
        .and_then(|v| v.get("agents"))
        .and_then(Value::as_array)?;
    let mut active_any = false;
    let mut summary = Vec::with_capacity(agents.len());
    for agent in agents {
        let id = non_empty_str(agent.get("id"))
            .or_else(|| non_empty_str(agent.get("agent_id")))
            .unwrap_or_default();
        let state = agent
            .get("state")
            .and_then(|v| serde_json::from_value::<AgentState>(v.clone()).ok());
        if state.is_some_and(AgentState::active) {
            active_any = true;
        }
        let turns = agent.get("turns").and_then(Value::as_u64).unwrap_or(0);
        let state_label = agent
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or_default();
        summary.push((id.to_owned(), format!("{state_label}:{turns}")));
    }
    if !active_any {
        return Some(PollingEvent::Reset(PollingTarget::SubagentList));
    }
    summary.sort_unstable();
    Some(PollingEvent::Observe {
        target: PollingTarget::SubagentList,
        observation: PollingObservation {
            cursor: None,
            explicit_progress: false,
            snapshot: Some(hash_str_pairs(&summary)),
            forced_no_progress: false,
        },
    })
}

fn hash_subagent_snapshot(structured: &serde_json::Map<String, Value>) -> Digest32 {
    let mut hasher = Sha256::new();
    for key in ["state", "turns", "completed_steps", "output"] {
        hasher.update(key.as_bytes());
        hasher.update(b"=");
        if let Some(val) = structured.get(key) {
            feed_canonical_json(&mut hasher, val);
        }
        hasher.update(b";");
    }
    hasher.finalize().into()
}

fn non_empty_str(value: Option<&Value>) -> Option<&str> {
    value.and_then(Value::as_str).filter(|s| !s.is_empty())
}

fn parse_task_id_from_polling_error(err_text: &str) -> Option<&str> {
    let (_, after) = err_text.split_once("Task ")?;
    let id = after.split_whitespace().next()?;
    (!id.is_empty()).then_some(id)
}

fn parse_cursor_from_text(text: &str) -> Option<u64> {
    let (_, after) = text.rsplit_once("cursor ")?;
    let digits: String = after.chars().take_while(char::is_ascii_digit).collect();
    (!digits.is_empty()).then(|| digits.parse().ok()).flatten()
}

#[derive(Default)]
pub(crate) struct RunawayGuard {
    failure_streaks: HashMap<FailureFamilyKey, u32>,
    polling_streaks: HashMap<PollingTarget, PollStreakState>,
    pending_reminder: Option<String>,
}

impl RunawayGuard {
    pub(crate) fn observe_step(&mut self, executions: &[ToolExecution]) {
        if executions.is_empty() {
            return;
        }
        let current_failures = collect_step_failures(executions);
        let step_polling = collect_step_polling(executions);
        let has_non_polling_success = executions.iter().any(|exec| exec.has_non_polling_success);

        let triggered_failure = self.update_failure_streaks(current_failures);
        let triggered_polling = self.update_polling_streaks(step_polling, has_non_polling_success);

        if let Some((tool_name, count)) = triggered_failure {
            self.pending_reminder = Some(repeated_failure_reminder(&tool_name, count));
        } else if let Some((target, count)) = triggered_polling {
            self.pending_reminder = Some(polling_no_progress_reminder(&target, count));
        }
    }

    pub(crate) fn pending_reminder(&self) -> Option<&str> {
        self.pending_reminder.as_deref()
    }

    pub(crate) fn consume_reminder(&mut self) {
        self.pending_reminder = None;
    }

    pub(crate) fn clear_streaks(&mut self) {
        self.failure_streaks.clear();
        self.polling_streaks.clear();
    }

    pub(crate) fn reset(&mut self) {
        self.clear_streaks();
        self.pending_reminder = None;
    }

    fn update_failure_streaks(
        &mut self,
        current_failures: Vec<FailureFamilyKey>,
    ) -> Option<(String, u32)> {
        let mut next = HashMap::new();
        let mut triggered = None;
        for key in current_failures {
            let count = self
                .failure_streaks
                .get(&key)
                .copied()
                .unwrap_or(0)
                .saturating_add(1);
            if count >= RUNAWAY_THRESHOLD {
                triggered.get_or_insert_with(|| (key.tool_name.clone(), count));
            } else {
                next.insert(key, count);
            }
        }
        self.failure_streaks = next;
        triggered
    }

    fn update_polling_streaks(
        &mut self,
        step_polling: Vec<PollingEvent>,
        has_non_polling_success: bool,
    ) -> Option<(String, u32)> {
        if step_polling.is_empty() {
            self.polling_streaks.clear();
            return None;
        }
        if has_non_polling_success {
            let forced_targets: HashSet<PollingTarget> = step_polling
                .iter()
                .filter(|event| event.is_forced())
                .map(|event| event.target().clone())
                .collect();
            self.polling_streaks
                .retain(|target, _| forced_targets.contains(target));
        }
        let mut triggered = None;
        for event in step_polling {
            if has_non_polling_success && !event.is_forced() {
                continue;
            }
            self.apply_polling_event(event, &mut triggered);
        }
        triggered
    }

    fn apply_polling_event(&mut self, event: PollingEvent, triggered: &mut Option<(String, u32)>) {
        match event {
            PollingEvent::Reset(target) => {
                self.polling_streaks.remove(&target);
            }
            PollingEvent::Observe {
                target,
                observation,
            } => {
                let mut next =
                    PollStreakState::advance(self.polling_streaks.get(&target), &observation);
                if next.no_progress >= RUNAWAY_THRESHOLD {
                    triggered.get_or_insert_with(|| (target.describe(), next.no_progress));
                    next.no_progress = 0;
                }
                self.polling_streaks.insert(target, next);
            }
        }
    }
}

fn collect_step_failures(executions: &[ToolExecution]) -> Vec<FailureFamilyKey> {
    let mut seen = HashSet::new();
    let mut ordered = Vec::new();
    for exec in executions {
        for key in &exec.failures {
            if seen.insert(key.clone()) {
                ordered.push(key.clone());
            }
        }
    }
    ordered
}

fn collect_step_polling(executions: &[ToolExecution]) -> Vec<PollingEvent> {
    let mut order: Vec<PollingTarget> = Vec::new();
    let mut merged: HashMap<PollingTarget, PollingEvent> = HashMap::new();
    for exec in executions {
        for event in &exec.polling {
            let target = event.target().clone();
            match merged.get_mut(&target) {
                None => {
                    order.push(target.clone());
                    merged.insert(target, event.clone());
                }
                Some(existing) => merge_polling_event(existing, event),
            }
        }
    }
    order
        .into_iter()
        .filter_map(|target| merged.remove(&target))
        .collect()
}

fn merge_polling_event(existing: &mut PollingEvent, incoming: &PollingEvent) {
    if incoming.is_forced() {
        *existing = incoming.clone();
        return;
    }
    if existing.is_forced() {
        return;
    }
    if matches!(incoming, PollingEvent::Reset(_)) {
        *existing = incoming.clone();
        return;
    }
    if let (
        PollingEvent::Observe {
            observation: cur, ..
        },
        PollingEvent::Observe {
            observation: inc, ..
        },
    ) = (existing, incoming)
    {
        cur.explicit_progress |= inc.explicit_progress;
        cur.cursor = match (cur.cursor, inc.cursor) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        };
        if inc.snapshot.is_some() {
            cur.snapshot = inc.snapshot;
        }
    }
}

fn repeated_failure_reminder(tool_name: &str, count: u32) -> String {
    format!(
        "<system-reminder>\n\
         [runaway guard] The tool `{tool_name}` has failed {count} times in a row with the same error pattern. \
         Do not repeat the same failing call unchanged. Inspect the error, diagnose the root cause, change strategy or parameters, or explain the blocker to the user.\n\
         This is a temporary runtime reminder for the current turn only; do not save or generalize it into persistent instructions.\n\
         </system-reminder>"
    )
}

fn polling_no_progress_reminder(target: &str, count: u32) -> String {
    format!(
        "<system-reminder>\n\
         [runaway guard] You have polled {target} {count} times in a row without new output or state progress. \
         Stop polling in a loop and wait for the automatic completion notification (or work on something else / finish your turn).\n\
         This is a temporary runtime reminder for the current turn only; do not save or generalize it into persistent instructions.\n\
         </system-reminder>"
    )
}

fn joined_text(content: &[Content]) -> String {
    content
        .iter()
        .filter_map(|part| match part {
            Content::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn is_cancellation_error(error_text: &str) -> bool {
    let trimmed = error_text.trim().to_ascii_lowercase();
    matches!(
        trimmed.as_str(),
        "operation aborted" | "command aborted" | "permission request cancelled."
    ) || trimmed.ends_with("\n\ncommand aborted")
}

fn is_expected_search_no_match(
    tool_name: &str,
    arguments: &Value,
    error_text: &str,
    structured: Option<&Value>,
) -> bool {
    match tool_name {
        "grep" => is_grep_no_match_text(error_text),
        "find" => is_find_no_match_text(error_text),
        "bash" | "sh" | "zsh" | "shell" => {
            is_shell_search_no_match(arguments, error_text, structured)
        }
        _ => false,
    }
}

fn is_grep_no_match_text(error_text: &str) -> bool {
    let normalized = error_text.trim().to_ascii_lowercase();
    matches!(
        normalized.as_str(),
        "no matches found"
            | "no matches found."
            | "no matches"
            | "0 matches"
            | "command exited with code 1"
            | "(no output)\n\ncommand exited with code 1"
    ) || normalized.starts_with("no more matches at offset=")
}

fn is_find_no_match_text(error_text: &str) -> bool {
    let normalized = error_text.trim().to_ascii_lowercase();
    matches!(
        normalized.as_str(),
        "no files found matching pattern"
            | "no files found"
            | "no matches found"
            | "no matches found."
    )
}

fn is_shell_search_no_match(
    arguments: &Value,
    error_text: &str,
    structured: Option<&Value>,
) -> bool {
    let Some(command) = extract_shell_command(arguments) else {
        return false;
    };
    if !is_simple_search_command(command) {
        return false;
    }
    if let Some(result) = structured_shell_no_match(structured) {
        return result;
    }
    is_shell_exit_one_no_output(error_text)
}

fn extract_shell_command(arguments: &Value) -> Option<&str> {
    let obj = arguments.as_object()?;
    for key in ["command", "cmd", "script", "input", "_raw"] {
        if let Some(cmd) = obj
            .get(key)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            return Some(cmd);
        }
    }
    None
}

fn is_simple_search_command(command: &str) -> bool {
    let trimmed = command.trim();
    if trimmed.is_empty() || contains_shell_metachar(trimmed) {
        return false;
    }
    let mut words = trimmed.split_whitespace();
    match words.next() {
        Some("rg" | "grep" | "egrep" | "fgrep" | "find" | "fd") => true,
        Some("git") => words.next() == Some("grep"),
        _ => false,
    }
}

fn contains_shell_metachar(command: &str) -> bool {
    command.chars().any(|ch| {
        matches!(
            ch,
            ';' | '&' | '|' | '`' | '$' | '<' | '>' | '\\' | '\r' | '\n'
        )
    })
}

fn structured_shell_no_match(structured: Option<&Value>) -> Option<bool> {
    let obj = structured?.as_object()?;
    let exit_code = obj.get("exit_code")?.as_i64()?;
    if exit_code != 1 {
        return Some(false);
    }
    let empty_output = obj
        .get("output")
        .and_then(Value::as_str)
        .is_none_or(|out| out.trim().is_empty());
    Some(empty_output)
}

fn is_shell_exit_one_no_output(error_text: &str) -> bool {
    let normalized = error_text.trim().to_ascii_lowercase();
    matches!(
        normalized.as_str(),
        "command exited with code 1"
            | "(no output)\n\ncommand exited with code 1"
            | "(no output)\ncommand exited with code 1"
            | "background bash failed: (no output)\n\ncommand exited with code 1"
            | "no matches found"
            | "no matches found."
            | "exited with code 1"
            | "exit code 1"
    )
}

const EXIT_CODE_PREFIX: &str = "command exited with code ";

fn structured_error_code(value: Option<&Value>) -> Option<String> {
    let obj = value?.as_object()?;
    for key in ["error_code", "errorCode", "code"] {
        if let Some(code) = obj.get(key).and_then(parse_error_code_value) {
            return Some(code);
        }
    }
    obj.get("exit_code")
        .and_then(Value::as_i64)
        .filter(|&code| code != 0)
        .map(|code| format!("exit:{code}"))
}

fn parse_error_code_value(value: &Value) -> Option<String> {
    match value {
        Value::String(s) if !s.is_empty() && s.len() <= MAX_ERROR_CODE_LEN => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn trailing_exit_code(error_text: &str) -> Option<i64> {
    let last_line = error_text.trim_end().rsplit('\n').next()?.trim();
    let prefix = last_line.get(..EXIT_CODE_PREFIX.len())?;
    if !prefix.eq_ignore_ascii_case(EXIT_CODE_PREFIX) {
        return None;
    }
    let code: i64 = last_line[EXIT_CODE_PREFIX.len()..].parse().ok()?;
    (code != 0).then_some(code)
}

fn normalize_error_signature(
    details: Option<&Value>,
    structured: Option<&Value>,
    error_text: &str,
) -> String {
    if let Some(code) = structured_error_code(details)
        .or_else(|| structured_error_code(structured))
        .or_else(|| trailing_exit_code(error_text).map(|n| format!("exit:{n}")))
    {
        return format!("code:{code}");
    }
    let slice = truncate_bytes(error_text, MAX_ERROR_SCAN_BYTES);
    let lower = slice.to_ascii_lowercase();
    if let Some(category) = classify_error_category(&lower) {
        return format!("category:{category}");
    }
    let collapsed = collapse_whitespace(&lower, MAX_ERROR_TEXT_CHARS);
    if collapsed.is_empty() {
        "text:error".into()
    } else {
        format!("text:{collapsed}")
    }
}

fn truncate_bytes(text: &str, limit: usize) -> &str {
    if text.len() <= limit {
        return text;
    }
    let mut end = limit;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

fn collapse_whitespace(text: &str, max_chars: usize) -> String {
    let mut out = String::new();
    let mut count = 0usize;
    let mut pending_space = false;
    for ch in text.chars() {
        if ch.is_whitespace() {
            pending_space = !out.is_empty();
            continue;
        }
        if pending_space {
            if count >= max_chars {
                break;
            }
            out.push(' ');
            count += 1;
            pending_space = false;
        }
        if count >= max_chars {
            break;
        }
        out.push(ch);
        count += 1;
    }
    out
}

const ERROR_CATEGORIES: &[(&str, &[&str], &[&str])] = &[
    (
        "timeout",
        &["timeout", "timed out", "deadline exceeded"],
        &[],
    ),
    (
        "rate_limit",
        &[
            "rate limit",
            "rate_limit",
            "rate-limit",
            "too many requests",
        ],
        &["429"],
    ),
    (
        "network",
        &[
            "network",
            "econn",
            "socket",
            "dns",
            "connection reset",
            "connection refused",
        ],
        &[],
    ),
    ("auth", &["unauth", "invalid api key"], &["401"]),
    (
        "permission",
        &[
            "permission",
            "forbidden",
            "access denied",
            "denied by policy",
        ],
        &["403"],
    ),
    (
        "not_found",
        &["not found", "enoent", "no such file"],
        &["404"],
    ),
    (
        "invalid_argument",
        &["invalid argument", "validation failed", "bad request"],
        &["400"],
    ),
    (
        "process_exit",
        &[
            "command exited with code",
            "exit code",
            "non-zero",
            "process failed",
        ],
        &[],
    ),
];

fn classify_error_category(lower: &str) -> Option<&'static str> {
    ERROR_CATEGORIES
        .iter()
        .find(|(_, phrases, words)| {
            phrases.iter().any(|p| lower.contains(p))
                || words.iter().any(|w| contains_ascii_word(lower, w))
        })
        .map(|(name, _, _)| *name)
}

fn contains_ascii_word(haystack: &str, needle: &str) -> bool {
    let bytes = haystack.as_bytes();
    let mut start = 0;
    while let Some(offset) = haystack[start..].find(needle) {
        let idx = start + offset;
        let end = idx + needle.len();
        let before_ok = idx == 0 || !bytes[idx - 1].is_ascii_alphanumeric();
        let after_ok = end == bytes.len() || !bytes[end].is_ascii_alphanumeric();
        if before_ok && after_ok {
            return true;
        }
        start = idx + 1;
    }
    false
}

fn hash_str(text: &str) -> Digest32 {
    Sha256::digest(text.as_bytes()).into()
}

fn hash_str_pairs<V: AsRef<str>>(pairs: &[(String, V)]) -> Digest32 {
    let mut hasher = Sha256::new();
    for (k, v) in pairs {
        let v = v.as_ref();
        hasher.update((k.len() as u64).to_le_bytes());
        hasher.update(k.as_bytes());
        hasher.update(b"=");
        hasher.update((v.len() as u64).to_le_bytes());
        hasher.update(v.as_bytes());
        hasher.update(b";");
    }
    hasher.finalize().into()
}

fn hash_canonical_json(value: &Value) -> Digest32 {
    let mut hasher = Sha256::new();
    feed_canonical_json(&mut hasher, value);
    hasher.finalize().into()
}

fn feed_canonical_json(hasher: &mut Sha256, value: &Value) {
    match value {
        Value::Null => hasher.update(b"null;"),
        Value::Bool(b) => hasher.update(if *b { b"true;".as_slice() } else { b"false;" }),
        Value::Number(n) => {
            hasher.update(b"num:");
            hasher.update(n.to_string().as_bytes());
            hasher.update(b";");
        }
        Value::String(s) => {
            hasher.update(b"str:");
            hasher.update((s.len() as u64).to_le_bytes());
            hasher.update(s.as_bytes());
            hasher.update(b";");
        }
        Value::Array(items) => feed_canonical_array(hasher, items),
        Value::Object(map) => feed_canonical_object(hasher, map),
    }
}

fn feed_canonical_array(hasher: &mut Sha256, items: &[Value]) {
    hasher.update(b"arr:[");
    for item in items {
        feed_canonical_json(hasher, item);
    }
    hasher.update(b"]");
}

fn feed_canonical_object(hasher: &mut Sha256, map: &serde_json::Map<String, Value>) {
    let mut keys: Vec<&str> = map.keys().map(String::as_str).collect();
    keys.sort_unstable();
    hasher.update(b"obj:{");
    for key in keys {
        hasher.update((key.len() as u64).to_le_bytes());
        hasher.update(key.as_bytes());
        hasher.update(b"=");
        feed_canonical_json(hasher, &map[key]);
    }
    hasher.update(b"}");
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn tool_call(name: &str, arguments: serde_json::Value) -> ToolCall {
        ToolCall {
            id: "c1".into(),
            name: name.into(),
            arguments,
            opaque: None,
        }
    }

    fn err_output(text: &str) -> ToolOutput {
        ToolOutput {
            is_error: true,
            ..ToolOutput::text(text)
        }
    }

    #[test]
    fn repeated_tool_failure_triggers_reminder_at_threshold_and_resets_cooldown() {
        let mut guard = RunawayGuard::default();
        let call = tool_call("edit", json!({"path": "src/a.rs", "oldText": "foo"}));
        let step = [ToolExecution::from_output(
            &call,
            &err_output("Could not find oldText in src/a.rs"),
        )];

        guard.observe_step(&step);
        assert!(guard.pending_reminder().is_none());
        guard.observe_step(&step);
        assert!(guard.pending_reminder().is_none());
        guard.observe_step(&step);
        let reminder = guard
            .pending_reminder()
            .expect("third consecutive identical failure must trigger reminder");
        assert!(reminder.contains("[runaway guard]"), "{reminder}");
        assert!(reminder.contains("`edit`"), "{reminder}");

        guard.consume_reminder();
        assert!(guard.pending_reminder().is_none());

        guard.observe_step(&step);
        assert!(guard.pending_reminder().is_none());

        let ok = [ToolExecution::from_output(
            &tool_call("read", json!({"path": "src/a.rs"})),
            &ToolOutput::text("contents"),
        )];
        guard.observe_step(&ok);
        guard.observe_step(&step);
        guard.observe_step(&step);
        assert!(guard.pending_reminder().is_none());
    }

    #[test]
    fn distinct_arguments_do_not_trip_while_normalized_error_variants_do() {
        let mut guard = RunawayGuard::default();
        for path in ["a.rs", "b.rs", "c.rs"] {
            let step = [ToolExecution::from_output(
                &tool_call("read", json!({"path": path})),
                &err_output("ENOENT: file not found"),
            )];
            guard.observe_step(&step);
        }
        assert!(guard.pending_reminder().is_none());

        let call = tool_call("bash", json!({"command": "cargo test"}));
        for err in [
            "test failed in 1.1s\n\nCommand exited with code 101",
            "test failed in 1.4s\n\nCommand exited with code 101",
            "test failed in 1.8s\n\nCommand exited with code 101",
        ] {
            guard.observe_step(&[ToolExecution::from_output(&call, &err_output(err))]);
        }
        assert!(guard.pending_reminder().is_some());
    }

    #[test]
    fn search_no_match_errors_are_exempt_while_real_search_errors_trip() {
        let mut guard = RunawayGuard::default();
        for _ in 0..4 {
            let step = [ToolExecution::from_output(
                &tool_call("grep", json!({"pattern": "missing"})),
                &err_output("No matches found"),
            )];
            guard.observe_step(&step);
            assert!(guard.pending_reminder().is_none());
        }
        for (tool, cmd) in [
            ("bash", "rg nonexistent src/"),
            ("bash", "grep -rn needle src/"),
            ("sh", "git grep missing_symbol"),
            ("zsh", "find . -name '*.xyz'"),
            ("bash", "fd missing_name"),
        ] {
            let mut shell_guard = RunawayGuard::default();
            let call = tool_call(tool, json!({"command": cmd}));
            let out = ToolOutput {
                is_error: true,
                structured_content: Some(json!({"output": "", "exit_code": 1})),
                ..ToolOutput::text("(no output)\n\nCommand exited with code 1")
            };
            for _ in 0..4 {
                shell_guard.observe_step(&[ToolExecution::from_output(&call, &out)]);
                assert!(
                    shell_guard.pending_reminder().is_none(),
                    "{tool} {cmd} must be exempt"
                );
            }
        }

        let mut bad_flag_guard = RunawayGuard::default();
        let bad_flag = tool_call("bash", json!({"command": "rg --no-such-flag"}));
        let bad_out = ToolOutput {
            is_error: true,
            structured_content: Some(json!({"output": "rg: unrecognized flag", "exit_code": 2})),
            ..ToolOutput::text("rg: unrecognized flag\n\nCommand exited with code 2")
        };
        for _ in 0..3 {
            bad_flag_guard.observe_step(&[ToolExecution::from_output(&bad_flag, &bad_out)]);
        }
        assert!(bad_flag_guard.pending_reminder().is_some());

        let mut compound_guard = RunawayGuard::default();
        let compound = tool_call("bash", json!({"command": "rg foo && echo ok"}));
        let exit1 = err_output("(no output)\n\nCommand exited with code 1");
        for _ in 0..3 {
            compound_guard.observe_step(&[ToolExecution::from_output(&compound, &exit1)]);
        }
        assert!(compound_guard.pending_reminder().is_some());
    }

    fn program_output(
        calls: Vec<tiechui_protocol::ProgramCall>,
        is_error: bool,
        text: &str,
    ) -> ToolOutput {
        let run = tiechui_protocol::ProgramRun { calls };
        ToolOutput {
            is_error,
            details: Some(serde_json::to_value(run).unwrap()),
            ..ToolOutput::text(text)
        }
    }

    fn child_call(
        id: &str,
        name: &str,
        arguments: serde_json::Value,
        state: tiechui_protocol::ProgramCallState,
        error: Option<&str>,
    ) -> tiechui_protocol::ProgramCall {
        tiechui_protocol::ProgramCall {
            id: id.into(),
            name: name.into(),
            arguments,
            state,
            error: error.map(str::to_owned),
        }
    }

    #[test]
    fn run_code_swallowed_child_failures_trigger_reminder_even_when_outer_succeeds() {
        use tiechui_protocol::ProgramCallState;

        let mut guard = RunawayGuard::default();
        let single_round_multi = program_output(
            vec![
                child_call(
                    "p.1",
                    "read",
                    json!({"path": "missing.rs"}),
                    ProgramCallState::Failed,
                    Some("File not found"),
                ),
                child_call(
                    "p.2",
                    "read",
                    json!({"path": "missing.rs"}),
                    ProgramCallState::Failed,
                    Some("File not found"),
                ),
                child_call(
                    "p.3",
                    "read",
                    json!({"path": "missing.rs"}),
                    ProgramCallState::Failed,
                    Some("File not found"),
                ),
            ],
            false,
            "caught all",
        );
        guard.observe_step(&[ToolExecution::from_output(
            &tool_call("run_code", json!({"code": "attempt 1"})),
            &single_round_multi,
        )]);
        assert!(guard.pending_reminder().is_none());

        for round in 2..=3 {
            let out = program_output(
                vec![child_call(
                    "p.1",
                    "read",
                    json!({"path": "missing.rs"}),
                    ProgramCallState::Failed,
                    Some("Path not found: missing.rs"),
                )],
                false,
                "caught",
            );
            guard.observe_step(&[ToolExecution::from_output(
                &tool_call("run_code", json!({"code": format!("attempt {round}")})),
                &out,
            )]);
        }
        let reminder = guard
            .pending_reminder()
            .expect("third round with failed run_code child must trigger reminder");
        assert!(reminder.contains("`read`"), "{reminder}");
    }

    #[test]
    fn run_code_child_exemptions_and_intra_program_recovery_do_not_trip() {
        use tiechui_protocol::ProgramCallState;

        let mut exempt_guard = RunawayGuard::default();
        let exempt_call = tool_call(
            "run_code",
            json!({"code": "await tools.bash({command:'rg missing src/'})"}),
        );
        for _ in 0..4 {
            let out = program_output(
                vec![child_call(
                    "p.1",
                    "bash",
                    json!({"command": "rg missing src/"}),
                    ProgramCallState::Failed,
                    Some("(no output)\n\nCommand exited with code 1"),
                )],
                true,
                "(no output)\n\nCommand exited with code 1",
            );
            exempt_guard.observe_step(&[ToolExecution::from_output(&exempt_call, &out)]);
            assert!(exempt_guard.pending_reminder().is_none());
        }

        let mut recovered_guard = RunawayGuard::default();
        for round in 1..=4 {
            let out = program_output(
                vec![
                    child_call(
                        "p.1",
                        "read",
                        json!({"path": "a.rs"}),
                        ProgramCallState::Failed,
                        Some("transient error"),
                    ),
                    child_call(
                        "p.2",
                        "read",
                        json!({"path": "a.rs"}),
                        ProgramCallState::Completed,
                        None,
                    ),
                ],
                false,
                "recovered",
            );
            recovered_guard.observe_step(&[ToolExecution::from_output(
                &tool_call("run_code", json!({"code": format!("retry {round}")})),
                &out,
            )]);
            assert!(recovered_guard.pending_reminder().is_none());
        }
    }

    fn shell_output_result(task_id: &str, state: &str, cursor: u64, output: &str) -> ToolOutput {
        ToolOutput {
            details: Some(json!({
                "shell": {
                    "task_id": task_id,
                    "state": state,
                    "new_output": !output.is_empty(),
                }
            })),
            structured_content: Some(json!({
                "task_id": task_id,
                "state": state,
                "cursor": cursor,
                "output": output,
            })),
            ..ToolOutput::text(format!(
                "{}\n\n[{task_id} · {state} · cursor {cursor}]",
                if output.is_empty() {
                    "(no new output)"
                } else {
                    output
                }
            ))
        }
    }

    #[test]
    fn shell_output_no_progress_polling_triggers_reminder_and_resets_on_cursor_or_work() {
        let mut guard = RunawayGuard::default();
        let call = tool_call("shell_output", json!({"task_id": "sh1", "cursor": 0}));
        let empty = shell_output_result("sh1", "running", 0, "");

        guard.observe_step(&[ToolExecution::from_output(&call, &empty)]);
        guard.observe_step(&[ToolExecution::from_output(&call, &empty)]);
        assert!(guard.pending_reminder().is_none());
        guard.observe_step(&[ToolExecution::from_output(&call, &empty)]);
        let reminder = guard
            .pending_reminder()
            .expect("third empty shell_output poll must trigger reminder");
        assert!(reminder.contains("sh1"), "{reminder}");
        assert!(reminder.contains("completion notification"), "{reminder}");
        guard.consume_reminder();

        guard.observe_step(&[ToolExecution::from_output(&call, &empty)]);
        assert!(guard.pending_reminder().is_none());

        let advanced = shell_output_result("sh1", "running", 42, "line 1\n");
        guard.observe_step(&[ToolExecution::from_output(&call, &advanced)]);
        let empty_42 = shell_output_result("sh1", "running", 42, "");
        guard.observe_step(&[ToolExecution::from_output(&call, &empty_42)]);
        guard.observe_step(&[ToolExecution::from_output(&call, &empty_42)]);
        assert!(guard.pending_reminder().is_none());

        guard.observe_step(&[ToolExecution::from_output(
            &tool_call("read", json!({"path": "a.rs"})),
            &ToolOutput::text("ok"),
        )]);
        guard.observe_step(&[ToolExecution::from_output(&call, &empty_42)]);
        assert!(guard.pending_reminder().is_none());
    }

    #[test]
    fn subagent_status_polling_triggers_on_unchanged_state_and_resets_on_progress() {
        let mut guard = RunawayGuard::default();
        let call = tool_call("subagent_result", json!({"id": "ag1"}));
        let make = |state: &str, turns: u64, output: &str| ToolOutput {
            structured_content: Some(json!({
                "kind": "task",
                "agent_id": "ag1",
                "state": state,
                "turns": turns,
                "output": output,
            })),
            ..ToolOutput::text(format!("agent_id: ag1\nstate: {state}\nturns: {turns}"))
        };

        for _ in 0..2 {
            guard.observe_step(&[ToolExecution::from_output(&call, &make("Running", 1, ""))]);
            assert!(guard.pending_reminder().is_none());
        }
        guard.observe_step(&[ToolExecution::from_output(&call, &make("Running", 1, ""))]);
        let reminder = guard
            .pending_reminder()
            .expect("unchanged subagent_result polling must trigger reminder");
        assert!(reminder.contains("ag1"), "{reminder}");
        guard.consume_reminder();

        for turns in 2..=5 {
            guard.observe_step(&[ToolExecution::from_output(
                &call,
                &make("Running", turns, ""),
            )]);
            assert!(guard.pending_reminder().is_none());
        }
    }

    #[test]
    fn run_code_task_polling_no_progress_and_child_polling_accumulate_across_rounds() {
        use tiechui_protocol::ProgramCallState;

        let mut guard = RunawayGuard::default();
        let top_poll = tool_call("shell_output", json!({"task_id": "sh1", "cursor": 0}));
        let empty = shell_output_result("sh1", "running", 0, "");
        guard.observe_step(&[ToolExecution::from_output(&top_poll, &empty)]);
        guard.observe_step(&[ToolExecution::from_output(&top_poll, &empty)]);
        let ptc_poll_err = program_output(
            vec![child_call(
                "p.1",
                "shell_output",
                json!({"task_id": "sh1", "cursor": 0}),
                ProgramCallState::Failed,
                Some(
                    "TASK_POLLING_NO_PROGRESS: Task sh1 is still running (cursor 0) with no new output after 3 consecutive shell_output reads in this run_code call.",
                ),
            )],
            false,
            "caught poll limit",
        );
        guard.observe_step(&[ToolExecution::from_output(
            &tool_call("run_code", json!({"code": "try { ... } catch {}"})),
            &ptc_poll_err,
        )]);
        let reminder = guard
            .pending_reminder()
            .expect("TASK_POLLING_NO_PROGRESS inside run_code must advance shell polling streak");
        assert!(reminder.contains("sh1"), "{reminder}");
        assert!(reminder.contains("completion notification"), "{reminder}");

        let mut child_guard = RunawayGuard::default();
        for round in 1..=3 {
            let out = program_output(
                vec![child_call(
                    "p.1",
                    "shell_output",
                    json!({"task_id": "sh2", "cursor": 0}),
                    ProgramCallState::Completed,
                    None,
                )],
                false,
                "(no new output)\n\n[sh2 · running · cursor 0]\n\ntool calls: 1 succeeded",
            );
            child_guard.observe_step(&[ToolExecution::from_output(
                &tool_call("run_code", json!({"code": format!("poll {round}")})),
                &out,
            )]);
        }
        assert!(child_guard.pending_reminder().is_some());
    }

    #[test]
    fn shell_output_cursorless_tail_replay_trips_reminder_on_third_repeated_read() {
        let mut guard = RunawayGuard::default();
        let call = tool_call("shell_output", json!({"task_id": "sh1"}));
        let tail = shell_output_result("sh1", "running", 5, "hello");

        guard.observe_step(&[ToolExecution::from_output(&call, &tail)]);
        assert!(guard.pending_reminder().is_none());
        guard.observe_step(&[ToolExecution::from_output(&call, &tail)]);
        assert!(guard.pending_reminder().is_none());
        guard.observe_step(&[ToolExecution::from_output(&call, &tail)]);
        assert!(guard.pending_reminder().is_none());
        guard.observe_step(&[ToolExecution::from_output(&call, &tail)]);
        let reminder = guard.pending_reminder().expect(
            "third repeated cursorless shell_output at constant cursor must trigger reminder",
        );
        assert!(reminder.contains("sh1"), "{reminder}");
        assert!(reminder.contains("completion notification"), "{reminder}");
    }

    #[test]
    fn shell_output_stale_cursor_replay_keeps_high_water_mark_and_trips_reminder() {
        let mut guard = RunawayGuard::default();
        let read_from_0 = tool_call("shell_output", json!({"task_id": "sh1", "cursor": 0}));
        let read_chunk = tool_call(
            "shell_output",
            json!({"task_id": "sh1", "cursor": 0, "max_bytes": 2}),
        );
        let read_from_2 = tool_call("shell_output", json!({"task_id": "sh1", "cursor": 2}));

        guard.observe_step(&[ToolExecution::from_output(
            &read_from_0,
            &shell_output_result("sh1", "running", 5, "hello"),
        )]);
        assert!(guard.pending_reminder().is_none());

        guard.observe_step(&[ToolExecution::from_output(
            &read_chunk,
            &shell_output_result("sh1", "running", 2, "he"),
        )]);
        assert!(guard.pending_reminder().is_none());

        guard.observe_step(&[ToolExecution::from_output(
            &read_from_2,
            &shell_output_result("sh1", "running", 5, "llo"),
        )]);
        assert!(guard.pending_reminder().is_none());

        guard.observe_step(&[ToolExecution::from_output(
            &read_from_0,
            &shell_output_result("sh1", "running", 5, "hello"),
        )]);
        let reminder = guard
            .pending_reminder()
            .expect("stale cursor replays must not regress high-water mark or reset streak");
        assert!(reminder.contains("sh1"), "{reminder}");
    }

    #[test]
    fn shell_output_cursorless_read_after_ptc_no_progress_does_not_reset_streak() {
        use tiechui_protocol::ProgramCallState;

        let mut guard = RunawayGuard::default();
        let ptc_poll_err = program_output(
            vec![child_call(
                "p.1",
                "shell_output",
                json!({"task_id": "sh1"}),
                ProgramCallState::Failed,
                Some(
                    "TASK_POLLING_NO_PROGRESS: Task sh1 is still running (cursor 5) with no new output after 3 consecutive shell_output reads in this run_code call.",
                ),
            )],
            false,
            "caught poll limit",
        );
        guard.observe_step(&[ToolExecution::from_output(
            &tool_call("run_code", json!({"code": "poll()"})),
            &ptc_poll_err,
        )]);
        assert!(guard.pending_reminder().is_none());

        let cursorless = tool_call("shell_output", json!({"task_id": "sh1"}));
        let tail = shell_output_result("sh1", "running", 5, "hello");
        guard.observe_step(&[ToolExecution::from_output(&cursorless, &tail)]);
        assert!(guard.pending_reminder().is_none());
        guard.observe_step(&[ToolExecution::from_output(&cursorless, &tail)]);
        let reminder = guard.pending_reminder().expect(
            "cursorless shell_output at same cursor after TASK_POLLING_NO_PROGRESS must keep streak",
        );
        assert!(reminder.contains("sh1"), "{reminder}");
        assert!(reminder.contains("completion notification"), "{reminder}");
    }

    #[test]
    fn large_bash_failure_with_varying_head_and_structured_exit_code_trips_reminder() {
        let pad = "a".repeat(5000);
        let call = tool_call("bash", json!({"command": "cargo nextest run"}));

        let mut guard = RunawayGuard::default();
        for run_id in 1..=3 {
            let body = format!("run_id={run_id} started\n{pad}");
            let out = ToolOutput {
                is_error: true,
                structured_content: Some(json!({
                    "output": body,
                    "truncated": false,
                    "exit_code": 101,
                })),
                ..ToolOutput::text(format!("{body}\n\nCommand exited with code 101"))
            };
            guard.observe_step(&[ToolExecution::from_output(&call, &out)]);
        }
        let reminder = guard
            .pending_reminder()
            .expect("repeated >4 KiB bash failures with same structured exit_code must trip");
        assert!(reminder.contains("`bash`"), "{reminder}");

        let mut structured_only = RunawayGuard::default();
        for run_id in 1..=3 {
            let body = format!("run_id={run_id} started\n{pad}");
            let out = ToolOutput {
                is_error: true,
                structured_content: Some(json!({
                    "output": body,
                    "exit_code": 101,
                })),
                ..ToolOutput::text(body)
            };
            structured_only.observe_step(&[ToolExecution::from_output(&call, &out)]);
        }
        assert!(
            structured_only.pending_reminder().is_some(),
            "structured non-zero exit_code alone must normalize the failure family"
        );

        let mut zero_exit = RunawayGuard::default();
        for run_id in 1..=3 {
            let body = format!("run_id={run_id} started\n{pad}");
            let out = ToolOutput {
                is_error: true,
                structured_content: Some(json!({
                    "output": body,
                    "exit_code": 0,
                })),
                ..ToolOutput::text(body)
            };
            zero_exit.observe_step(&[ToolExecution::from_output(&call, &out)]);
        }
        assert!(
            zero_exit.pending_reminder().is_none(),
            "exit_code 0 must not be treated as a shared structured error code"
        );
    }

    #[test]
    fn large_run_code_bash_failure_with_varying_head_and_trailing_exit_code_trips_reminder() {
        use tiechui_protocol::ProgramCallState;

        let pad = "a".repeat(5000);
        let mut guard = RunawayGuard::default();
        for run_id in 1..=3 {
            let err_text =
                format!("run_id={run_id} started\n{pad}\n\nCommand exited with code 101");
            let out = program_output(
                vec![child_call(
                    "p.1",
                    "bash",
                    json!({"command": "cargo nextest run"}),
                    ProgramCallState::Failed,
                    Some(&err_text),
                )],
                false,
                "caught test failure",
            );
            guard.observe_step(&[ToolExecution::from_output(
                &tool_call("run_code", json!({"code": format!("attempt {run_id}")})),
                &out,
            )]);
        }
        let reminder = guard
            .pending_reminder()
            .expect("repeated >4 KiB run_code bash failures with trailing exit code must trip");
        assert!(reminder.contains("`bash`"), "{reminder}");

        let mut distinct_codes = RunawayGuard::default();
        for (run_id, code) in [(1, 101), (2, 2), (3, 101)] {
            let err_text =
                format!("run_id={run_id} started\n{pad}\n\nCommand exited with code {code}");
            let out = program_output(
                vec![child_call(
                    "p.1",
                    "bash",
                    json!({"command": "cargo nextest run"}),
                    ProgramCallState::Failed,
                    Some(&err_text),
                )],
                false,
                "caught test failure",
            );
            distinct_codes.observe_step(&[ToolExecution::from_output(
                &tool_call("run_code", json!({"code": format!("attempt {run_id}")})),
                &out,
            )]);
        }
        assert!(distinct_codes.pending_reminder().is_none());
    }
}
