//! Codex items and decisions in the shapes the session protocol and its clients know: the
//! native bash output text, the `write` and `edit` tool arguments the desktop renders, usage per
//! model request, the permission modes as Codex policy, per-model runtime options, and
//! skills as `/` menu entries.

use serde_json::{Value, json};
use tiechui_protocol::{
    ApprovalDecision, CommandInfo, CommandKind, ModelInfo, Question, QuestionOption,
    RuntimeModelOptions, RuntimeOption, TokenUsage,
};

use super::wire::{
    Breakdown, ChangeKind, CommandAction, CommandItem, FileChange, McpItem, Model, OtherItem,
    SkillRoot, UserInputQuestion,
};
use crate::tool_output;

/// The inner command when Codex reports a single action, otherwise the outer command, unredacted.
pub(super) fn raw_command_text<'a>(command: &'a str, actions: &'a [CommandAction]) -> &'a str {
    match actions {
        [only] => only
            .command
            .as_deref()
            .filter(|inner| !inner.is_empty())
            .unwrap_or(command),
        _ => command,
    }
}

/// The command a user reads. Codex runs `/bin/bash -lc "<command>"`; when it reports the inner
/// command as the only action, that is what is shown, with secrets redacted.
pub fn command_text(command: &str, actions: &[CommandAction]) -> String {
    crate::redact::redact_command(raw_command_text(command, actions))
}

/// A command's result in the native bash tool's text: its output (or `(no output)`), and for a
/// failure the status line the desktop parses the exit code from.
pub fn command_result(item: &CommandItem) -> (Value, bool) {
    let output = item.aggregated_output.as_deref().unwrap_or("").trim_end();
    let status = match (item.status.as_str(), item.exit_code) {
        ("declined", _) => Some("Command declined".to_owned()),
        (_, Some(code)) if code != 0 => Some(format!("Command exited with code {code}")),
        ("failed", _) => Some("Command failed".to_owned()),
        _ => None,
    };
    let text = match (&status, output.is_empty()) {
        (None, true) => "(no output)".to_owned(),
        (None, false) => output.to_owned(),
        (Some(status), true) => status.clone(),
        (Some(status), false) => format!("{output}\n\n{status}"),
    };
    let mut value = tool_output(&text, status.is_some(), Value::Null);
    if let Some(ms) = item.effective_duration_ms() {
        value["structured_content"] = json!({
            "output": output,
            "exit_code": item.exit_code,
            "wall_time_seconds": (ms as f64 / 100.0).round() / 10.0,
        });
    }
    (value, status.is_some())
}

pub fn tool_output_text(text: &str, is_error: bool) -> Value {
    tool_output(text, is_error, Value::Null)
}

#[derive(Debug, PartialEq)]
pub struct FileCall {
    pub id: String,
    pub name: &'static str,
    pub arguments: Value,
    pub path: String,
    pub summary: String,
}

/// A file change as one call per file. The first call takes the item's id, which approvals name.
pub fn file_calls(item_id: &str, changes: &[FileChange]) -> Vec<FileCall> {
    changes
        .iter()
        .enumerate()
        .map(|(index, change)| {
            let id = if index == 0 {
                item_id.to_owned()
            } else {
                format!("{item_id}:{index}")
            };
            let path = &change.path;
            let (name, arguments, summary) = match &change.kind {
                ChangeKind::Add => (
                    "write",
                    json!({"path": path, "content": change.diff}),
                    format!("Added {path}"),
                ),
                ChangeKind::Delete => ("delete", json!({"path": path}), format!("Deleted {path}")),
                ChangeKind::Update {
                    move_path: Some(to),
                } => (
                    "move",
                    json!({"path": path, "to": to, "edits": edits_from_diff(&change.diff)}),
                    format!("Moved {path} to {to}"),
                ),
                ChangeKind::Update { move_path: None } => (
                    "edit",
                    json!({"path": path, "edits": edits_from_diff(&change.diff)}),
                    format!("Updated {path}"),
                ),
                ChangeKind::Other => (
                    "patch",
                    json!({"path": path, "diff": change.diff}),
                    format!("Changed {path}"),
                ),
            };
            FileCall {
                id,
                name,
                arguments,
                path: path.clone(),
                summary,
            }
        })
        .collect()
}

#[derive(Default)]
struct DiffEdits {
    edits: Vec<Value>,
    old: String,
    new: String,
    in_hunk: bool,
}

impl DiffEdits {
    fn flush(&mut self) {
        if !self.old.is_empty() || !self.new.is_empty() {
            self.edits.push(json!({
                "oldText": std::mem::take(&mut self.old),
                "newText": std::mem::take(&mut self.new),
            }));
        }
    }

    fn is_file_header(&self, line: &str) -> bool {
        !self.in_hunk && (line.starts_with("--- ") || line.starts_with("+++ "))
    }

    fn push_line(&mut self, line: &str) {
        if line.starts_with("@@") {
            self.flush();
            self.in_hunk = true;
        } else if self.is_file_header(line) {
        } else if let Some(removed) = line.strip_prefix('-') {
            self.old.push_str(removed);
            self.old.push('\n');
        } else if let Some(added) = line.strip_prefix('+') {
            self.new.push_str(added);
            self.new.push('\n');
        } else if !line.starts_with('\\') {
            // Context, or Codex's header lines: they end a run of changes.
            self.flush();
        }
    }
}

pub fn edits_from_diff(diff: &str) -> Vec<Value> {
    let mut parsed = DiffEdits::default();
    for line in diff.lines() {
        parsed.push_line(line);
    }
    parsed.flush();
    let mut edits = parsed.edits;
    if edits.is_empty() && !diff.is_empty() {
        edits.push(json!({"oldText": "", "newText": diff}));
    }
    edits
}

pub fn mcp_name(item: &McpItem) -> String {
    format!("mcp__{}__{}", item.server, item.tool)
}

pub fn mcp_result(item: &McpItem) -> (Value, bool) {
    let is_error = item.status == "failed" || item.error.is_some();
    let text = match (&item.error, &item.result) {
        (Some(error), _) => error.message.clone(),
        (None, Some(result)) => result
            .content
            .iter()
            .map(|part| match part["text"].as_str() {
                Some(text) => text.to_owned(),
                None => part.to_string(),
            })
            .collect::<Vec<_>>()
            .join("\n"),
        (None, None) => String::new(),
    };
    let mut value = tool_output(&text, is_error, Value::Null);
    if let Some(structured) = item
        .result
        .as_ref()
        .and_then(|r| r.structured_content.clone())
    {
        value["structured_content"] = structured;
    }
    (value, is_error)
}

pub fn other_call(kind: &str, item: &OtherItem) -> Option<(String, Value, String, bool)> {
    match kind {
        "webSearch" => {
            let query = item.query.clone().unwrap_or_default();
            Some((
                "web_search".into(),
                json!({"query": query}),
                format!("Searched the web for: {query}"),
                false,
            ))
        }
        "dynamicToolCall" => {
            let text = item
                .content_items
                .iter()
                .flatten()
                .filter_map(|part| part["text"].as_str())
                .collect::<Vec<_>>()
                .join("\n");
            Some((
                item.tool.clone().unwrap_or_else(|| "tool".into()),
                item.arguments.clone().unwrap_or(Value::Null),
                text,
                item.success == Some(false),
            ))
        }
        "imageView" => {
            let path = item.path.clone().unwrap_or_default();
            Some((
                "view_image".into(),
                json!({"path": path}),
                format!("Viewed {path}"),
                false,
            ))
        }
        _ => None,
    }
}

/// One model request's usage. Codex counts cached tokens inside the input; the session counts
/// them apart.
pub fn usage(last: &Breakdown) -> TokenUsage {
    let cached = last.cached_input_tokens;
    let written = last.cache_write_input_tokens;
    TokenUsage {
        input: last.input_tokens.saturating_sub(cached + written),
        output: last.output_tokens,
        cache_read: cached,
        cache_write: written,
        reasoning: last.reasoning_output_tokens,
        ..TokenUsage::default()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Policy {
    pub mode: &'static str,
    pub approval: &'static str,
    pub reviewer: &'static str,
    pub sandbox: &'static str,
    pub sandbox_type: &'static str,
}

impl Policy {
    /// `rules` asks about everything and the sandbox is read-only; `auto` lets Codex's reviewer
    /// approve what stays in the workspace; `yolo` asks nothing. No or an unknown mode is `rules`.
    pub fn of(mode: Option<&str>) -> Self {
        match mode {
            Some("auto") => Self {
                mode: "auto",
                approval: "on-request",
                reviewer: "auto_review",
                sandbox: "workspace-write",
                sandbox_type: "workspaceWrite",
            },
            Some("yolo") => Self {
                mode: "yolo",
                approval: "never",
                reviewer: "user",
                sandbox: "danger-full-access",
                sandbox_type: "dangerFullAccess",
            },
            _ => Self {
                mode: "rules",
                approval: "untrusted",
                reviewer: "user",
                sandbox: "read-only",
                sandbox_type: "readOnly",
            },
        }
    }

    pub fn sandbox_policy(
        &self,
        visuals: Option<&tiechui_session::SessionVisuals>,
    ) -> Result<Value, String> {
        let mut policy = json!({"type": self.sandbox_type});
        if self.sandbox_type == "workspaceWrite"
            && let Some(visuals) = visuals
        {
            visuals
                .open_directory()
                .map_err(|_| "Visual directory unavailable")?;
            policy["writableRoots"] = json!([visuals.directory()]);
        }
        Ok(policy)
    }
}

pub fn model_info(model: &Model) -> ModelInfo {
    let choice = |value: &str, label: &Option<String>, description: &Option<String>| {
        (!value.trim().is_empty()).then(|| RuntimeOption {
            value: value.into(),
            label: label
                .as_deref()
                .filter(|name| !name.is_empty())
                .unwrap_or(value)
                .into(),
            description: description.clone(),
        })
    };
    let efforts: Vec<_> = model
        .supported_reasoning_efforts
        .iter()
        .filter_map(|item| choice(&item.reasoning_effort, &item.label, &item.description))
        .collect();
    let service_tiers: Vec<_> = model
        .service_tiers
        .iter()
        .filter_map(|tier| choice(&tier.id, &tier.name, &tier.description))
        .collect();
    let default = |value: &Option<String>, options: &[RuntimeOption]| {
        value
            .as_ref()
            .filter(|id| crate::options::listed(options, id))
            .cloned()
    };
    ModelInfo {
        provider: "codex".into(),
        id: model.id.clone(),
        context_window: 0,
        reasoning: true,
        thinking_levels: Vec::new(),
        runtime_options: Some(Box::new(RuntimeModelOptions {
            default_effort: default(&model.default_reasoning_effort, &efforts),
            default_service_tier: default(&model.default_service_tier, &service_tiers),
            efforts,
            service_tiers,
        })),
    }
}

/// The enabled skills as `/` menu entries, each name once. The description falls back to the
/// short one when a skill has none.
pub fn skill_commands(roots: Vec<SkillRoot>) -> Vec<CommandInfo> {
    let mut commands: Vec<CommandInfo> = Vec::new();
    for skill in roots.into_iter().flat_map(|root| root.skills) {
        if !skill.enabled || commands.iter().any(|known| known.name == skill.name) {
            continue;
        }
        let description = [
            Some(skill.description),
            skill.short_description,
            skill.interface.and_then(|face| face.short_description),
        ]
        .into_iter()
        .flatten()
        .find(|text| !text.is_empty())
        .unwrap_or_default();
        commands.push(CommandInfo {
            name: skill.name,
            description,
            argument_hint: None,
            kind: CommandKind::Skill,
        });
    }
    commands
}

/// Rewrites a mention of a listed skill, `/<name>` or `$<name>` starting a word, to `$<name>`,
/// the only form Codex expands. Everything else stays, `/<name>` of no skill included.
pub fn skill_mentions(text: &str, skills: &[CommandInfo]) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    let mut word_start = true;
    while let Some(c) = rest.chars().next() {
        if word_start
            && matches!(c, '/' | '$')
            && let Some(name) = mentioned(&rest[1..], skills)
        {
            out.push('$');
            out.push_str(name);
            rest = &rest[1 + name.len()..];
            word_start = false;
            continue;
        }
        out.push(c);
        word_start = c.is_whitespace();
        rest = &rest[c.len_utf8()..];
    }
    out
}

/// The longest skill name `text` starts with as a whole word: not followed by a character that
/// would continue a name or a path.
fn mentioned<'a>(text: &str, skills: &'a [CommandInfo]) -> Option<&'a str> {
    skills
        .iter()
        .map(|skill| skill.name.as_str())
        .filter(|name| {
            text.strip_prefix(name).is_some_and(|after| {
                !after.starts_with(|c: char| c.is_alphanumeric() || matches!(c, '-' | '_' | '/'))
            })
        })
        .max_by_key(|name| name.len())
}

pub fn review_decision(decision: &ApprovalDecision, allow_session: bool) -> &'static str {
    match decision {
        ApprovalDecision::AllowOnce | ApprovalDecision::Accept { .. } => "accept",
        ApprovalDecision::AllowSession { .. } if allow_session => "acceptForSession",
        ApprovalDecision::AllowSession { .. } => "accept",
        ApprovalDecision::Deny { .. } | ApprovalDecision::Decline => "decline",
        ApprovalDecision::Cancel => "cancel",
    }
}

pub fn permissions_response(requested: &Value, decision: &ApprovalDecision) -> Value {
    match decision {
        ApprovalDecision::AllowOnce | ApprovalDecision::Accept { .. } => {
            json!({"permissions": requested, "scope": "turn"})
        }
        ApprovalDecision::AllowSession { .. } => {
            json!({"permissions": requested, "scope": "session"})
        }
        _ => json!({"permissions": {}, "scope": "turn"}),
    }
}

pub fn elicitation_response(decision: &ApprovalDecision) -> Value {
    match decision {
        ApprovalDecision::Accept { content } => {
            json!({"action": "accept", "content": content.clone().unwrap_or(Value::Null)})
        }
        ApprovalDecision::AllowOnce | ApprovalDecision::AllowSession { .. } => {
            json!({"action": "accept"})
        }
        ApprovalDecision::Deny { .. } | ApprovalDecision::Decline => json!({"action": "decline"}),
        ApprovalDecision::Cancel => json!({"action": "cancel"}),
    }
}

pub fn user_input_questions(questions: Vec<UserInputQuestion>) -> Vec<Question> {
    questions
        .into_iter()
        .map(|question| {
            let options = question
                .options
                .filter(|opts| !opts.is_empty())
                .map(|opts| {
                    opts.into_iter()
                        .map(|opt| QuestionOption {
                            label: opt.label,
                            description: opt.description,
                        })
                        .collect()
                });
            Question {
                id: question.id,
                header: question.header,
                question: question.question,
                options,
                secret: question.is_secret,
                fixed_options: false,
            }
        })
        .collect()
}

pub fn user_input_response(decision: &ApprovalDecision) -> Value {
    match decision {
        ApprovalDecision::Accept {
            content: Some(content),
        } => match content.get("answers") {
            Some(answers) if answers.is_object() => json!({"answers": answers}),
            _ => json!({"answers": {}}),
        },
        _ => json!({"answers": {}}),
    }
}

pub fn requested_paths(permissions: &Value) -> Vec<String> {
    let files = &permissions["fileSystem"];
    let mut paths: Vec<String> = ["read", "write"]
        .iter()
        .flat_map(|key| files[*key].as_array().into_iter().flatten())
        .filter_map(|path| path.as_str().map(str::to_owned))
        .collect();
    if permissions["network"]["enabled"] == true {
        paths.push("network".into());
    }
    paths
}

#[cfg(test)]
mod tests {
    use super::*;

    fn change(path: &str, kind: Value, diff: &str) -> FileChange {
        serde_json::from_value(json!({"path": path, "kind": kind, "diff": diff})).unwrap()
    }

    #[test]
    fn the_inner_command_is_shown_when_it_is_the_only_action() {
        let one = vec![CommandAction {
            command: Some("ls -la".into()),
        }];
        assert_eq!(command_text("/bin/bash -lc \"ls -la\"", &one), "ls -la");
        assert_eq!(command_text("a && b", &[]), "a && b");
        let two = vec![
            CommandAction { command: None },
            CommandAction { command: None },
        ];
        assert_eq!(command_text("a && b", &two), "a && b");
    }

    #[test]
    fn a_diff_becomes_one_edit_per_run_of_changed_lines() {
        let diff = "--- a/x\n+++ b/x\n@@ -1,6 +1,6 @@\n keep\n-one\n-two\n+uno\n mid\n-three\n+tres\n\\ No newline at end of file\n";
        assert_eq!(
            edits_from_diff(diff),
            vec![
                json!({"oldText": "one\ntwo\n", "newText": "uno\n"}),
                json!({"oldText": "three\n", "newText": "tres\n"}),
            ]
        );
        assert_eq!(
            edits_from_diff("plain"),
            vec![json!({"oldText": "", "newText": "plain"})]
        );
        assert!(edits_from_diff("").is_empty());
    }

    #[test]
    fn file_changes_become_the_calls_the_desktop_renders() {
        let calls = file_calls(
            "fc",
            &[
                change("/a", json!({"type": "add"}), "hi\n"),
                change(
                    "/b",
                    json!({"type": "update", "move_path": null}),
                    "@@ -1 +1 @@\n-x\n+y\n",
                ),
                change("/c", json!({"type": "update", "move_path": "/d"}), ""),
                change("/e", json!({"type": "delete"}), ""),
                change("/f", json!({"type": "somethingNew"}), "?"),
            ],
        );
        let shape: Vec<_> = calls.iter().map(|c| (c.id.as_str(), c.name)).collect();
        assert_eq!(
            shape,
            [
                ("fc", "write"),
                ("fc:1", "edit"),
                ("fc:2", "move"),
                ("fc:3", "delete"),
                ("fc:4", "patch")
            ]
        );
        assert_eq!(calls[0].arguments, json!({"path": "/a", "content": "hi\n"}));
        assert_eq!(
            calls[1].arguments,
            json!({"path": "/b", "edits": [{"oldText": "x\n", "newText": "y\n"}]})
        );
    }

    fn command(status: &str, code: Option<i64>, output: Option<&str>) -> CommandItem {
        serde_json::from_value(json!({"id": "c", "command": "x", "status": status,
            "exitCode": code, "aggregatedOutput": output, "durationMs": 1250}))
        .unwrap()
    }

    #[test]
    fn a_command_result_has_the_native_text_shape() {
        let (ok, failed) = command_result(&command("completed", Some(0), Some("a\nb\n")));
        assert!(!failed);
        assert_eq!(ok["content"][0]["text"], "a\nb");
        assert_eq!(ok["structured_content"]["wall_time_seconds"], 1.3);
        let (quiet, _) = command_result(&command("completed", Some(0), Some("")));
        assert_eq!(quiet["content"][0]["text"], "(no output)");
        let (bad, failed) = command_result(&command("failed", Some(2), Some("boom\n")));
        assert!(failed && bad["is_error"] == true);
        assert_eq!(
            bad["content"][0]["text"],
            "boom\n\nCommand exited with code 2"
        );
        let (declined, failed) = command_result(&command("declined", None, None));
        assert!(failed);
        assert_eq!(declined["content"][0]["text"], "Command declined");
    }

    #[test]
    fn command_result_falls_back_to_item_timestamps_when_duration_ms_is_missing() {
        let from_timestamps: CommandItem = serde_json::from_value(json!({
            "id": "c-v3",
            "command": "echo hi",
            "status": "completed",
            "exitCode": 0,
            "aggregatedOutput": "hi\n",
            "startedAtMs": 1_700_000_000_000_i64,
            "completedAtMs": 1_700_000_001_250_i64,
        }))
        .unwrap();
        let (ok, failed) = command_result(&from_timestamps);
        assert!(!failed);
        assert_eq!(ok["structured_content"]["wall_time_seconds"], 1.3);

        let explicit_null_duration: CommandItem = serde_json::from_value(json!({
            "id": "c-v3-null",
            "command": "echo hi",
            "status": "completed",
            "exitCode": 0,
            "aggregatedOutput": "hi\n",
            "durationMs": null,
            "startedAtMs": 1000,
            "completedAtMs": 2500,
        }))
        .unwrap();
        let (ok, _) = command_result(&explicit_null_duration);
        assert_eq!(ok["structured_content"]["wall_time_seconds"], 1.5);

        let prefers_duration: CommandItem = serde_json::from_value(json!({
            "id": "c-both",
            "command": "echo hi",
            "status": "completed",
            "exitCode": 0,
            "aggregatedOutput": "hi\n",
            "durationMs": 400,
            "startedAtMs": 1000,
            "completedAtMs": 5000,
        }))
        .unwrap();
        let (ok, _) = command_result(&prefers_duration);
        assert_eq!(ok["structured_content"]["wall_time_seconds"], 0.4);

        let reversed_timestamps: CommandItem = serde_json::from_value(json!({
            "id": "c-bad",
            "command": "echo hi",
            "status": "completed",
            "exitCode": 0,
            "aggregatedOutput": "hi\n",
            "startedAtMs": 5000,
            "completedAtMs": 4000,
        }))
        .unwrap();
        let (ok, _) = command_result(&reversed_timestamps);
        assert!(ok.get("structured_content").is_none());
    }

    #[test]
    fn usage_counts_cached_input_apart() {
        let breakdown = Breakdown {
            input_tokens: 1000,
            cached_input_tokens: 400,
            cache_write_input_tokens: 100,
            output_tokens: 50,
            reasoning_output_tokens: 20,
            total_tokens: 1050,
        };
        let usage = usage(&breakdown);
        assert_eq!(
            (
                usage.input,
                usage.cache_read,
                usage.cache_write,
                usage.output,
                usage.reasoning
            ),
            (500, 400, 100, 50, 20)
        );
    }

    #[test]
    fn modes_map_to_policy_and_a_missing_or_unknown_mode_asks() {
        assert_eq!(Policy::of(None), Policy::of(Some("rules")));
        assert_eq!(Policy::of(Some("bogus")), Policy::of(Some("rules")));
        assert_eq!(Policy::of(Some("bogus")).mode, "rules");
        assert_eq!(Policy::of(Some("rules")).approval, "untrusted");
        assert_eq!(Policy::of(Some("auto")).reviewer, "auto_review");
        assert_eq!(
            Policy::of(Some("yolo")).sandbox_policy(None).unwrap(),
            json!({"type": "dangerFullAccess"})
        );
    }

    #[test]
    fn codex_efforts_are_separate_from_native_thinking_levels() {
        let model: Model = serde_json::from_value(json!({
            "id": "m", "model": "m", "defaultReasoningEffort": "low",
            "supportedReasoningEfforts": [{"reasoningEffort": "none"},
                {"reasoningEffort": "minimal"}, {"reasoningEffort": "xhigh"},
                {"reasoningEffort": "max"}, {"reasoningEffort": "ultra"}]}))
        .unwrap();
        let info = model_info(&model);
        assert!(info.thinking_levels.is_empty());
        assert!(info.reasoning);
        let options = info.runtime_options.unwrap();
        let efforts: Vec<_> = options.efforts.iter().map(|e| e.value.as_str()).collect();
        assert_eq!(efforts, ["none", "minimal", "xhigh", "max", "ultra"]);
        assert_eq!(options.default_effort, None);
    }

    #[test]
    fn only_enabled_skills_are_listed_once_each() {
        let roots: Vec<SkillRoot> = serde_json::from_value(json!([
            {"skills": [
                {"name": "a", "description": "first", "enabled": true},
                {"name": "off", "description": "x", "enabled": false}]},
            {"skills": [
                {"name": "b", "description": "", "shortDescription": "legacy", "enabled": true},
                {"name": "c", "description": "", "enabled": true,
                    "interface": {"shortDescription": "short"}},
                {"name": "a", "description": "again", "enabled": true}]},
        ]))
        .unwrap();
        let listed: Vec<_> = skill_commands(roots)
            .into_iter()
            .map(|command| (command.name, command.description, command.kind))
            .collect();
        assert_eq!(
            listed,
            [
                ("a".into(), "first".into(), CommandKind::Skill),
                ("b".into(), "legacy".into(), CommandKind::Skill),
                ("c".into(), "short".into(), CommandKind::Skill),
            ]
        );
    }

    #[test]
    fn skill_mentions_become_dollar_names_and_nothing_else_changes() {
        let skills: Vec<CommandInfo> = ["fix", "fix-all", "ns:tool"]
            .into_iter()
            .map(|name| CommandInfo {
                name: name.into(),
                description: String::new(),
                argument_hint: None,
                kind: CommandKind::Skill,
            })
            .collect();
        let cases = [
            ("/fix it", "$fix it"),
            ("$fix", "$fix"),
            ("run /fix-all, then /fix.", "run $fix-all, then $fix."),
            ("/ns:tool now", "$ns:tool now"),
            (
                "keep /foo, src/fix, /fixer, /fix/a.txt",
                "keep /foo, src/fix, /fixer, /fix/a.txt",
            ),
            ("price$fix ünï /fix", "price$fix ünï $fix"),
        ];
        for (typed, sent) in cases {
            assert_eq!(skill_mentions(typed, &skills), sent, "{typed}");
        }
    }

    #[test]
    fn decisions_map_onto_codex_decisions() {
        let deny = ApprovalDecision::Deny { reason: None };
        let allow_session = ApprovalDecision::AllowSession {
            both_directions: false,
        };
        assert_eq!(
            review_decision(&ApprovalDecision::AllowOnce, true),
            "accept"
        );
        assert_eq!(review_decision(&allow_session, true), "acceptForSession");
        assert_eq!(review_decision(&allow_session, false), "accept");
        assert_eq!(review_decision(&deny, true), "decline");
        assert_eq!(review_decision(&ApprovalDecision::Cancel, true), "cancel");
        let requested = json!({"network": {"enabled": true}});
        assert_eq!(
            permissions_response(&requested, &ApprovalDecision::AllowOnce)["scope"],
            "turn"
        );
        assert_eq!(
            permissions_response(&requested, &deny)["permissions"],
            json!({})
        );
        assert_eq!(elicitation_response(&deny), json!({"action": "decline"}));
        assert_eq!(
            elicitation_response(&ApprovalDecision::Accept {
                content: Some(json!({"a": 1}))
            }),
            json!({"action": "accept", "content": {"a": 1}})
        );
        assert_eq!(requested_paths(&requested), ["network"]);
    }

    #[test]
    fn user_input_questions_preserve_fields_and_treat_empty_options_as_text() {
        let request: super::super::wire::UserInputRequest = serde_json::from_value(json!({
            "threadId": "thr-1",
            "turnId": "turn-1",
            "itemId": "ask-1",
            "isBlocking": true,
            "questions": [
                {
                    "id": "choice",
                    "header": "Target",
                    "question": "Pick one",
                    "isOther": true,
                    "isSecret": false,
                    "options": [
                        {"label": "A", "description": "First"},
                        {"label": "B", "description": "Second"}
                    ]
                },
                {
                    "id": "secret_text",
                    "header": "Secret",
                    "question": "Paste token",
                    "isOther": false,
                    "isSecret": true,
                    "options": null
                },
                {
                    "id": "empty_opts",
                    "header": "Note",
                    "question": "Anything else?",
                    "options": []
                }
            ]
        }))
        .unwrap();
        assert_eq!(
            user_input_questions(request.questions),
            vec![
                Question {
                    id: "choice".into(),
                    header: "Target".into(),
                    question: "Pick one".into(),
                    options: Some(vec![
                        QuestionOption {
                            label: "A".into(),
                            description: "First".into(),
                        },
                        QuestionOption {
                            label: "B".into(),
                            description: "Second".into(),
                        },
                    ]),
                    secret: false,
                    fixed_options: false,
                },
                Question {
                    id: "secret_text".into(),
                    header: "Secret".into(),
                    question: "Paste token".into(),
                    options: None,
                    secret: true,
                    fixed_options: false,
                },
                Question {
                    id: "empty_opts".into(),
                    header: "Note".into(),
                    question: "Anything else?".into(),
                    options: None,
                    secret: false,
                    fixed_options: false,
                },
            ]
        );
    }

    #[test]
    fn user_input_response_forwards_answers_object_and_falls_back_to_empty() {
        let answers = json!({
            "choice": {"answers": ["A"]},
            "secret_text": {"answers": ["tok_1"]}
        });
        assert_eq!(
            user_input_response(&ApprovalDecision::Accept {
                content: Some(json!({"answers": answers, "ignored": true})),
            }),
            json!({"answers": answers})
        );
        let empty = json!({"answers": {}});
        for decision in [
            ApprovalDecision::Accept { content: None },
            ApprovalDecision::Accept {
                content: Some(json!({})),
            },
            ApprovalDecision::Accept {
                content: Some(json!({"answers": "bad"})),
            },
            ApprovalDecision::Cancel,
            ApprovalDecision::Decline,
            ApprovalDecision::Deny { reason: None },
            ApprovalDecision::Deny {
                reason: Some("no".into()),
            },
            ApprovalDecision::AllowOnce,
            ApprovalDecision::AllowSession {
                both_directions: false,
            },
        ] {
            assert_eq!(user_input_response(&decision), empty, "{decision:?}");
        }
    }

    #[test]
    fn command_text_redacts_secrets_in_inner_and_outer_commands() {
        let pat = ["ghp", "a1B2c3D4e5F6g7H8i9J0k1L2m3N4o5P6q7R8"].join("_");
        let fine = ["github", "pat", "11ABCDEFG0123456789", "examplevalue"].join("_");
        let sk = ["sk", "proj", "AbCdEfGhIjKlMnOpQrSt_012345-6789"].join("-");
        let aws = ["AKIA", "0123456789ABCDEF"].join("");
        let bearer = ["Bearer", "abcDEF0123456789+/=="].join(" ");
        let inner = vec![CommandAction {
            command: Some(format!("GITHUB_TOKEN={pat} gh pr list")),
        }];
        assert_eq!(
            command_text(
                &format!("/bin/bash -lc \"GITHUB_TOKEN={pat} gh pr list\""),
                &inner
            ),
            "GITHUB_TOKEN=[REDACTED_SECRET] gh pr list"
        );
        let combined = format!(
            "GH_TOKEN={fine} OPENAI_API_KEY=\"{sk}\" AWS_ACCESS_KEY_ID={aws} curl -H \"Authorization: {bearer}\" --api-key=supersecret123"
        );
        assert_eq!(
            command_text(&combined, &[]),
            "GH_TOKEN=[REDACTED_SECRET] OPENAI_API_KEY=\"[REDACTED_SECRET]\" AWS_ACCESS_KEY_ID=[REDACTED_SECRET] curl -H \"Authorization: Bearer [REDACTED_SECRET]\" --api-key=[REDACTED_SECRET]"
        );
    }
}
