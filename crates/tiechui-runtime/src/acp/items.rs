use std::collections::HashSet;

use serde_json::{Map, Value, json};
use tiechui_protocol::{CommandInfo, ModelInfo, PlanSource, SessionPlanView, TokenUsage};

use super::dialect::{AcpDialect, ToolLocation, ToolState};
use super::wire::{AcpUsageWire, AvailableCommandWire, SessionSetupWire};

pub struct DiffHunk<'a> {
    pub path: &'a str,
    pub old_text: Option<&'a str>,
    pub new_text: &'a str,
}

impl ToolState {
    pub fn merge_from(&mut self, raw: &Value) {
        if let Some(id) = non_empty_str(&raw["toolCallId"]) {
            self.id = id;
        }
        merge_opt_str(&mut self.name, &raw["name"]);
        merge_opt_str(&mut self.title, &raw["title"]);
        merge_opt_str(&mut self.kind, &raw["kind"]);
        merge_opt_str(&mut self.status, &raw["status"]);
        self.merge_payloads(raw);
    }

    fn merge_payloads(&mut self, raw: &Value) {
        if let Some(locs) = raw["locations"].as_array() {
            self.locations = parse_locations(locs);
        }
        if let Some(input) = raw.get("rawInput").or_else(|| raw.get("args"))
            && !input.is_null()
        {
            self.raw_input = Some(input.clone());
        }
        if let Some(output) = raw.get("rawOutput")
            && !output.is_null()
        {
            self.raw_output = Some(output.clone());
        }
        if let Some(content) = raw["content"].as_array() {
            self.content = content.clone();
        }
        if let Some(Value::Object(meta)) = raw.get("_meta") {
            match &mut self.meta {
                Some(Value::Object(current)) => current.extend(meta.clone()),
                _ => self.meta = Some(Value::Object(meta.clone())),
            }
        }
    }

    pub fn is_terminal(&self) -> bool {
        matches!(self.status.as_deref(), Some("completed" | "failed"))
    }

    pub(super) fn updates_steps(&self) -> bool {
        self.name.as_deref() == Some("update_steps")
            && !self
                .meta
                .as_ref()
                .is_some_and(|meta| meta["is_mcp_tool_call"] == true)
    }

    pub(crate) fn raw_output_text(&self) -> String {
        match self.raw_output.as_ref() {
            None | Some(Value::Null) => String::new(),
            Some(Value::String(text)) => text.clone(),
            Some(Value::Object(map)) => extract_object_output(map),
            Some(other) => other.to_string(),
        }
    }
}

fn non_empty_str(value: &Value) -> Option<String> {
    value
        .as_str()
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

fn merge_opt_str(slot: &mut Option<String>, value: &Value) {
    if let Some(text) = non_empty_str(value) {
        *slot = Some(text);
    }
}

fn parse_locations(items: &[Value]) -> Vec<ToolLocation> {
    items
        .iter()
        .filter_map(|item| {
            let path = non_empty_str(&item["path"])?;
            Some(ToolLocation {
                path,
                line: item["line"].as_u64(),
            })
        })
        .collect()
}

pub fn normalized_call(state: &ToolState) -> (String, Value) {
    let diffs = collect_diffs(&state.content);
    if !diffs.is_empty() {
        return diff_call(state.kind.as_deref(), &diffs);
    }
    match state.kind.as_deref() {
        Some("execute") => ("bash".into(), bash_args(state)),
        Some("read") => (read_tool_name(state).into(), read_args(state)),
        Some("search") => (search_tool_name(state).into(), search_args(state)),
        Some("write") => ("write".into(), write_args(state)),
        Some("edit") => ("edit".into(), path_args(state)),
        Some("delete" | "move") => (state.kind.clone().unwrap_or_default(), path_args(state)),
        _ => fallback_call(state),
    }
}

fn read_tool_name(state: &ToolState) -> &'static str {
    match state.name.as_deref() {
        Some("ls") => "ls",
        _ => "read",
    }
}

fn search_tool_name(state: &ToolState) -> &'static str {
    match state.name.as_deref() {
        Some("find") => "find",
        _ => "grep",
    }
}

fn fallback_call(state: &ToolState) -> (String, Value) {
    if state
        .raw_input
        .as_ref()
        .and_then(|v| non_empty_str(&v["command"]))
        .is_some()
    {
        return ("bash".into(), bash_args(state));
    }
    let name = state
        .name
        .clone()
        .or_else(|| state.title.clone())
        .or_else(|| state.kind.clone())
        .unwrap_or_else(|| "tool".into());
    let args = state.raw_input.clone().unwrap_or_else(|| json!({}));
    (name, args)
}

pub fn collect_diffs(content: &[Value]) -> Vec<DiffHunk<'_>> {
    content
        .iter()
        .filter_map(|block| {
            if block["type"].as_str() != Some("diff") {
                return None;
            }
            Some(DiffHunk {
                path: block["path"].as_str()?,
                old_text: block["oldText"].as_str(),
                new_text: block["newText"].as_str().unwrap_or_default(),
            })
        })
        .collect()
}

fn diff_call(kind: Option<&str>, diffs: &[DiffHunk<'_>]) -> (String, Value) {
    let first = &diffs[0];
    if kind == Some("write") {
        return (
            "write".into(),
            json!({ "path": first.path, "content": first.new_text }),
        );
    }
    let edits: Vec<Value> = diffs
        .iter()
        .map(|diff| {
            json!({
                "oldText": diff.old_text.unwrap_or_default(),
                "newText": diff.new_text,
            })
        })
        .collect();
    ("edit".into(), json!({ "path": first.path, "edits": edits }))
}

pub(super) fn raw_bash_command(state: &ToolState) -> String {
    state
        .raw_input
        .as_ref()
        .and_then(|v| non_empty_str(&v["command"]))
        .or_else(|| state.title.clone())
        .unwrap_or_default()
}

fn bash_args(state: &ToolState) -> Value {
    let command = crate::redact::redact_command(&raw_bash_command(state));
    let mut map = object_of(state.raw_input.as_ref());
    crate::redact::redact_command_map(&mut map);
    map.insert("command".into(), json!(command));
    Value::Object(map)
}

fn read_args(state: &ToolState) -> Value {
    let mut map = object_of(state.raw_input.as_ref());
    if !map.contains_key("path")
        && let Some(loc) = state.locations.first()
    {
        map.insert("path".into(), json!(loc.path));
        if let Some(line) = loc.line {
            map.entry("offset").or_insert_with(|| json!(line));
        }
    }
    Value::Object(map)
}

fn search_args(state: &ToolState) -> Value {
    let mut map = object_of(state.raw_input.as_ref());
    if !map.contains_key("pattern")
        && !map.contains_key("query")
        && let Some(title) = &state.title
    {
        map.insert("pattern".into(), json!(title));
    }
    Value::Object(map)
}

fn map_with_path(state: &ToolState) -> Map<String, Value> {
    let mut map = object_of(state.raw_input.as_ref());
    if !map.contains_key("path")
        && let Some(loc) = state.locations.first()
    {
        map.insert("path".into(), json!(loc.path));
    }
    map
}

fn path_args(state: &ToolState) -> Value {
    Value::Object(map_with_path(state))
}

fn write_args(state: &ToolState) -> Value {
    let mut map = map_with_path(state);
    map.entry("content").or_insert_with(|| json!(""));
    Value::Object(map)
}

fn object_of(value: Option<&Value>) -> Map<String, Value> {
    match value {
        Some(Value::Object(map)) => map.clone(),
        _ => Map::new(),
    }
}

pub fn normalized_result(tool_name: &str, state: &ToolState) -> (String, bool) {
    let exit_code = extract_exit_code(state.raw_output.as_ref());
    let failed = state.status.as_deref() == Some("failed") || exit_code.is_some_and(|c| c != 0);
    let raw_text = extract_output_text(state);
    let text = if tool_name == "bash" {
        format_bash_text(&raw_text, exit_code, failed)
    } else {
        raw_text
    };
    (text, failed)
}

fn extract_exit_code(raw_output: Option<&Value>) -> Option<i64> {
    let output = raw_output?;
    output["exitCode"]
        .as_i64()
        .or_else(|| output["exit_code"].as_i64())
}

fn extract_output_text(state: &ToolState) -> String {
    let blocks: Vec<&str> = state
        .content
        .iter()
        .filter(|b| b["type"] == "content" && b["content"]["type"] == "text")
        .filter_map(|b| b["content"]["text"].as_str())
        .collect();
    if !blocks.is_empty() {
        return blocks.join("\n");
    }
    state.raw_output_text()
}

fn extract_object_output(map: &Map<String, Value>) -> String {
    if map.is_empty() {
        return String::new();
    }
    let streams: Vec<&str> = [
        "stdout",
        "stderr",
        "output",
        "combinedOutput",
        "combined_output",
    ]
    .iter()
    .filter_map(|key| map.get(*key).and_then(Value::as_str))
    .filter(|text| !text.is_empty())
    .collect();
    if !streams.is_empty() {
        streams.join("\n")
    } else {
        Value::Object(map.clone()).to_string()
    }
}

fn format_bash_text(raw: &str, exit_code: Option<i64>, failed: bool) -> String {
    let trimmed = raw.trim_end();
    let status = match (failed, exit_code) {
        (_, Some(code)) if code != 0 => Some(format!("Command exited with code {code}")),
        (true, _) => Some("Command failed".to_owned()),
        _ => None,
    };
    match (status, trimmed.is_empty()) {
        (None, true) => "(no output)".into(),
        (None, false) => trimmed.to_owned(),
        (Some(line), true) => line,
        (Some(line), false) => format!("{trimmed}\n\n{line}"),
    }
}

fn plan_payload<'a>(kind: &str, update: &'a Value) -> Option<&'a Value> {
    match kind {
        "plan" | "plan_removed" | "update_steps" => Some(update),
        "plan_update" if update["plan"]["type"] == "items" => Some(&update["plan"]),
        _ => None,
    }
}

fn plan_from_payload(kind: &str, payload: &Value) -> Option<SessionPlanView> {
    match kind {
        "plan_removed" => crate::plan::from_entries(PlanSource::Agy, &[], "content"),
        "update_steps" => update_steps(&payload["steps"]),
        _ => crate::plan::from_entries(PlanSource::Agy, payload["entries"].as_array()?, "content"),
    }
}

pub fn plan_update(kind: &str, update: &Value, meta: Option<&Value>) -> Option<SessionPlanView> {
    let payload = plan_payload(kind, update)?;
    let plan_id = match payload.get("planId") {
        Some(id) => Some(crate::plan::text(id)?),
        None if kind == "plan_removed" => return None,
        None => None,
    };
    let mut plan = plan_from_payload(kind, payload)?;
    plan.plan_id = plan_id;
    if let Some(agent) = meta.and_then(|meta| meta.get("agentId")) {
        plan.agent_id = Some(crate::plan::text(agent)?);
    }
    plan.explanation = crate::plan::text(&payload["explanation"]);
    Some(plan)
}

fn update_steps(steps: &Value) -> Option<SessionPlanView> {
    let decoded;
    let entries = match steps {
        Value::Array(steps) => steps,
        Value::String(json) => {
            decoded = serde_json::from_str::<Vec<Value>>(json).ok()?;
            &decoded
        }
        _ => return None,
    };
    crate::plan::from_entries(PlanSource::Agy, entries, "title")
}

pub fn map_usage(wire: &AcpUsageWire) -> TokenUsage {
    let cached = wire.cached_read_tokens + wire.cached_write_tokens;
    let sum_parts = wire.input_tokens + cached + wire.output_tokens + wire.thought_tokens;
    let input = if wire.total_tokens > 0 && sum_parts <= wire.total_tokens {
        wire.input_tokens
    } else if wire.total_tokens > 0 && wire.input_tokens + wire.output_tokens == wire.total_tokens {
        wire.input_tokens.saturating_sub(cached)
    } else {
        wire.input_tokens
    };
    TokenUsage {
        input,
        output: wire.output_tokens,
        cache_read: wire.cached_read_tokens,
        cache_write: wire.cached_write_tokens,
        reasoning: wire.thought_tokens,
        ..TokenUsage::default()
    }
}

pub fn map_commands(raw: &[AvailableCommandWire], dialect: &dyn AcpDialect) -> Vec<CommandInfo> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for item in raw {
        let name = item.name.trim().trim_start_matches('/').to_owned();
        if name.is_empty() || !seen.insert(name.clone()) {
            continue;
        }
        let hint = item
            .input
            .as_ref()
            .map(|i| i.hint.trim().to_owned())
            .filter(|h| !h.is_empty());
        let info = CommandInfo {
            name,
            description: item.description.clone(),
            argument_hint: hint,
            kind: Default::default(),
        };
        if dialect.filter_command(&info) {
            out.push(info);
        }
    }
    dialect.classify_commands(&mut out);
    out
}

pub fn extract_models(
    provider: &str,
    setup: &SessionSetupWire,
    requested: Option<&str>,
) -> (ModelInfo, Vec<ModelInfo>) {
    if let Some(state) = &setup.models {
        let list: Vec<ModelInfo> = state
            .available_models
            .iter()
            .map(|m| {
                let win = m
                    .meta
                    .as_ref()
                    .and_then(|meta| meta["totalContextTokens"].as_u64())
                    .unwrap_or(0);
                crate::options::model_without_options(provider, &m.model_id, win)
            })
            .collect();
        let current_id = if state.current_model_id.is_empty() {
            requested.unwrap_or(provider)
        } else {
            &state.current_model_id
        };
        let current = list
            .iter()
            .find(|m| m.id == current_id)
            .cloned()
            .unwrap_or_else(|| crate::options::model_without_options(provider, current_id, 0));
        let all = if list.is_empty() {
            vec![current.clone()]
        } else {
            list
        };
        return (current, all);
    }
    let fallback =
        crate::options::model_without_options(provider, requested.unwrap_or(provider), 0);
    (fallback.clone(), vec![fallback])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collects_all_diff_blocks_into_edit_hunks() {
        let state = ToolState {
            id: "call-multi".into(),
            kind: Some("edit".into()),
            content: vec![
                json!({
                    "type": "diff",
                    "path": "src/lib.rs",
                    "oldText": "const A: i32 = 1;",
                    "newText": "const A: i32 = 2;"
                }),
                json!({
                    "type": "diff",
                    "path": "src/lib.rs",
                    "oldText": "const B: i32 = 3;",
                    "newText": "const B: i32 = 4;"
                }),
            ],
            ..ToolState::default()
        };
        let (name, args) = normalized_call(&state);
        assert_eq!(name, "edit");
        assert_eq!(args["path"], "src/lib.rs");
        assert_eq!(
            args["edits"],
            json!([
                { "oldText": "const A: i32 = 1;", "newText": "const A: i32 = 2;" },
                { "oldText": "const B: i32 = 3;", "newText": "const B: i32 = 4;" },
            ])
        );
    }

    #[test]
    fn agy_run_command_and_execute_calls_redact_secrets_across_command_fields() {
        let dialect = crate::agy::AgyDialect::default();
        let pat = ["ghp", "a1B2c3D4e5F6g7H8i9J0k1L2m3N4o5P6q7R8"].join("_");
        let raw_cmd = format!("GITHUB_TOKEN={pat} gh pr list");
        let expected = "GITHUB_TOKEN=[REDACTED_SECRET] gh pr list";

        let mut run_cmd = ToolState {
            id: "call-run".into(),
            name: Some("run_command".into()),
            raw_input: Some(json!({ "CommandLine": raw_cmd, "Cwd": "/repo" })),
            ..ToolState::default()
        };
        dialect.normalize_tool(&mut run_cmd);
        let (name, args) = normalized_call(&run_cmd);
        assert_eq!(name, "bash");
        assert_eq!(args["command"], expected);
        assert_eq!(args["CommandLine"], expected);
        assert_eq!(args["Cwd"], "/repo");

        let mut exec_cmd = ToolState {
            id: "call-exec".into(),
            kind: Some("execute".into()),
            raw_input: Some(json!({ "CommandLine": raw_cmd })),
            ..ToolState::default()
        };
        dialect.normalize_tool(&mut exec_cmd);
        let (name, args) = normalized_call(&exec_cmd);
        assert_eq!(name, "bash");
        assert_eq!(args["command"], expected);
        assert_eq!(args["CommandLine"], expected);

        let mut title_only = ToolState {
            id: "call-title".into(),
            kind: Some("execute".into()),
            title: Some(raw_cmd),
            ..ToolState::default()
        };
        dialect.normalize_tool(&mut title_only);
        let (name, args) = normalized_call(&title_only);
        assert_eq!(name, "bash");
        assert_eq!(args["command"], expected);
    }
}
