use std::hash::{BuildHasher, Hasher};

use serde_json::{Value, json};
use tiechui_protocol::{ApprovalDecision, ApprovalRequest, Question, QuestionOption, TokenUsage};

use super::wire::{Request, Usage};
use crate::tool_output;

const DENIED: &str = "The user denied this tool call.";
const UNANSWERED: &str = "The user did not answer the questions.";

pub struct Pending {
    pub request_id: String,
    pub subagent_id: Option<String>,
    input: Value,
    asked: Asked,
}

enum Asked {
    Tool { session_grants: Vec<Value> },
    Questions(Vec<AskedQuestion>),
}

struct AskedQuestion {
    card_id: String,
    text: String,
}

impl Pending {
    /// Every decision that does not allow the call is a deny, so Claude carries on with the
    /// reason (or a default) as the call's result.
    pub fn response(&self, decision: &ApprovalDecision) -> Value {
        let allow = |input: Value| json!({"behavior": "allow", "updatedInput": input});
        let deny = |message: &str| json!({"behavior": "deny", "message": message});
        match (&self.asked, decision) {
            (
                Asked::Questions(questions),
                ApprovalDecision::Accept {
                    content: Some(content),
                },
            ) => match answered(&self.input, questions, content) {
                Some(input) => allow(input),
                None => deny(UNANSWERED),
            },
            (Asked::Tool { .. }, ApprovalDecision::AllowOnce | ApprovalDecision::Accept { .. }) => {
                allow(self.input.clone())
            }
            (Asked::Tool { session_grants }, ApprovalDecision::AllowSession { .. }) => {
                let mut response = allow(self.input.clone());
                if !session_grants.is_empty() {
                    response["updatedPermissions"] = json!(session_grants);
                }
                response
            }
            (
                _,
                ApprovalDecision::Deny {
                    reason: Some(reason),
                },
            ) if !reason.trim().is_empty() => deny(reason),
            (Asked::Questions(_), _) => deny(UNANSWERED),
            (Asked::Tool { .. }, _) => deny(DENIED),
        }
    }
}

pub fn ask(
    request_id: &str,
    request: &Request,
    card_input: &Value,
    call_id: &str,
) -> (Pending, ApprovalRequest) {
    let tool = request.tool_name.as_deref().unwrap_or_default();
    let (asked, approval) = if tool == "AskUserQuestion" {
        let (asked, questions) = questions(card_input);
        (
            Asked::Questions(asked),
            ApprovalRequest::Questions { questions },
        )
    } else {
        let (mut grants, mut session_patterns) = session_grants(&request.permission_suggestions);
        let (name, arguments) = native_tool_call(tool, card_input);
        let (surface, value) = subject(&name, &arguments, request.description.as_deref());
        let raw_command = card_input
            .get("command")
            .and_then(Value::as_str)
            .unwrap_or(&value);
        apply_command_session_policy(surface, raw_command, &mut grants, &mut session_patterns);
        let approval = ApprovalRequest::Permission {
            actor: request.agent_id.as_deref().map(Box::from),
            call_id: call_id.to_owned(),
            tool: name,
            arguments,
            surface: surface.to_owned(),
            values: vec![value],
            matched_pattern: None,
            origin: "claude".into(),
            session_patterns,
            preview: None,
            reason: None,
        };
        (
            Asked::Tool {
                session_grants: grants,
            },
            approval,
        )
    };
    let pending = Pending {
        request_id: request_id.to_owned(),
        subagent_id: request.agent_id.clone(),
        input: request.input.clone(),
        asked,
    };
    (pending, approval)
}

fn subject(tool: &str, arguments: &Value, description: Option<&str>) -> (&'static str, String) {
    let text = |key: &str| {
        arguments
            .get(key)
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
            .map(str::to_owned)
    };
    let (surface, value) = match tool {
        "bash" => ("command", text("command")),
        "ExitPlanMode" => ("plan", text("plan")),
        _ => match text("path").or_else(|| text("notebook_path")) {
            Some(path) => ("path", Some(path)),
            None => (
                "tool",
                ["url", "pattern", "query"]
                    .into_iter()
                    .find_map(text)
                    .or_else(|| description.filter(|d| !d.is_empty()).map(str::to_owned)),
            ),
        },
    };
    (surface, value.unwrap_or_else(|| tool.to_owned()))
}

fn apply_command_session_policy(
    surface: &str,
    raw_command: &str,
    grants: &mut Vec<Value>,
    session_patterns: &mut Vec<String>,
) {
    if !matches!(surface, "command" | "bash") {
        return;
    }
    if !tiechui_module_permissions::is_safe_for_session_allow(raw_command) {
        grants.clear();
        session_patterns.clear();
        return;
    }
    for pattern in session_patterns {
        *pattern = crate::redact::redact_command(pattern);
    }
}

fn questions(input: &Value) -> (Vec<AskedQuestion>, Vec<Question>) {
    let text = |value: &Value, key: &str| {
        value
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    let list = |value: &Value, key: &str| -> Vec<Value> {
        value
            .get(key)
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
    };
    list(input, "questions")
        .iter()
        .enumerate()
        .map(|(index, question)| {
            let id = format!("q{}", index + 1);
            let options: Vec<QuestionOption> = list(question, "options")
                .iter()
                .map(|option| QuestionOption {
                    label: text(option, "label"),
                    description: text(option, "description"),
                })
                .collect();
            let card = Question {
                id: id.clone(),
                header: text(question, "header"),
                question: text(question, "question"),
                options: (!options.is_empty()).then_some(options),
                secret: false,
                fixed_options: false,
            };
            let asked = AskedQuestion {
                card_id: id,
                text: card.question.clone(),
            };
            (asked, card)
        })
        .unzip()
}

/// The input with the user's answers added as `AskUserQuestion` reads them: each question's text
/// maps to the chosen labels, joined with ", " when several were picked.
fn answered(input: &Value, questions: &[AskedQuestion], content: &Value) -> Option<Value> {
    let answers: serde_json::Map<String, Value> = questions
        .iter()
        .filter_map(|asked| {
            let picked: Vec<&str> = content["answers"][&asked.card_id]["answers"]
                .as_array()?
                .iter()
                .filter_map(Value::as_str)
                .collect();
            (!picked.is_empty()).then(|| (asked.text.clone(), json!(picked.join(", "))))
        })
        .collect();
    if answers.is_empty() {
        return None;
    }
    let mut input = input.clone();
    input
        .as_object_mut()?
        .insert("answers".into(), Value::Object(answers));
    Some(input)
}

/// Claude offers alternatives: for a command that writes a file, a rule for that command, the
/// directory and `acceptEdits` for the whole session. Each is scoped to this session, since a
/// suggestion may name a settings file that would outlive it.
fn session_grants(suggestions: &Value) -> (Vec<Value>, Vec<String>) {
    let (mut rules, mut others) = (Vec::new(), Vec::new());
    for suggestion in suggestions.as_array().into_iter().flatten() {
        let (granted, narrow): (Vec<String>, bool) = match suggestion["type"].as_str() {
            Some("addRules") if suggestion["behavior"] == "allow" => (
                suggestion["rules"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(claude_rule_syntax)
                    .collect(),
                true,
            ),
            Some("setMode") => (
                suggestion["mode"]
                    .as_str()
                    .map(str::to_owned)
                    .into_iter()
                    .collect(),
                false,
            ),
            Some("addDirectories") => (
                suggestion["directories"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect(),
                false,
            ),
            _ => continue,
        };
        if granted.is_empty() {
            continue;
        }
        let mut grant = suggestion.clone();
        grant["destination"] = json!("session");
        let into = if narrow { &mut rules } else { &mut others };
        into.push((grant, granted));
    }
    let chosen = if rules.is_empty() { others } else { rules };
    let (grants, patterns): (Vec<Value>, Vec<Vec<String>>) = chosen.into_iter().unzip();
    (grants, patterns.concat())
}

fn claude_rule_syntax(rule: &Value) -> Option<String> {
    let tool = rule.get("toolName")?.as_str()?;
    Some(match rule.get("ruleContent").and_then(Value::as_str) {
        Some(content) if !content.is_empty() => format!("{tool}({content})"),
        _ => tool.to_owned(),
    })
}

pub fn native_tool_call(name: &str, input: &Value) -> (String, Value) {
    let field = |key: &str| input.get(key).cloned().unwrap_or(Value::Null);
    let present = |keys: &[(&str, &str)]| {
        let fields: serde_json::Map<String, Value> = keys
            .iter()
            .filter(|(from, _)| input.get(from).is_some_and(|value| !value.is_null()))
            .map(|(from, to)| ((*to).to_owned(), field(from)))
            .collect();
        Value::Object(fields)
    };
    match name {
        "Bash" => {
            let mut args = present(&[("command", "command")]);
            crate::redact::redact_command_args(&mut args);
            ("bash".into(), args)
        }
        "Read" => (
            "read".into(),
            present(&[
                ("file_path", "path"),
                ("offset", "offset"),
                ("limit", "limit"),
            ]),
        ),
        "Write" => (
            "write".into(),
            present(&[("file_path", "path"), ("content", "content")]),
        ),
        "Edit" => (
            "edit".into(),
            json!({"path": field("file_path"), "edits": [edit(input)]}),
        ),
        "MultiEdit" => {
            let edits: Vec<Value> = input
                .get("edits")
                .and_then(Value::as_array)
                .map(|edits| edits.iter().map(edit).collect())
                .unwrap_or_default();
            (
                "edit".into(),
                json!({"path": field("file_path"), "edits": edits}),
            )
        }
        "Glob" => (
            "find".into(),
            present(&[("pattern", "pattern"), ("path", "path")]),
        ),
        "Grep" => ("grep".into(), input.clone()),
        _ => (name.to_owned(), input.clone()),
    }
}

fn edit(input: &Value) -> Value {
    json!({
        "oldText": input.get("old_string").cloned().unwrap_or(Value::Null),
        "newText": input.get("new_string").cloned().unwrap_or(Value::Null),
    })
}

pub fn unfinished_result() -> Value {
    tool_output("The tool call did not finish.", true, Value::Null)
}

fn result_text(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter_map(|block| block.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

pub fn tool_result(call_name: &str, content: &Value, is_error: bool) -> Value {
    let text = result_text(content);
    if call_name != "bash" {
        return tool_output(&text, is_error, Value::Null);
    }
    let text = match text.strip_prefix("Exit code ") {
        Some(rest) if is_error => {
            let (code, output) = rest.split_once('\n').unwrap_or((rest, ""));
            let output = output.trim_end();
            match (code.trim().parse::<i64>(), output.is_empty()) {
                (Ok(code), true) => format!("Command exited with code {code}"),
                (Ok(code), false) => format!("{output}\n\nCommand exited with code {code}"),
                (Err(_), _) => text.clone(),
            }
        }
        _ if text.trim().is_empty() || text == "(Bash completed with no output)" => {
            "(no output)".to_owned()
        }
        _ => text,
    };
    tool_output(&text, is_error, Value::Null)
}

/// Claude's `input_tokens` already excludes cache reads and writes.
/// `totals` is a message's final usage (`message_delta`), which does not break the cache write
/// down; `message_start` does.
pub fn usage(totals: &Usage, cache_write_1h: u64) -> TokenUsage {
    TokenUsage {
        input: totals.input_tokens,
        output: totals.output_tokens,
        cache_read: totals.cache_read_input_tokens,
        cache_write: totals.cache_creation_input_tokens,
        reasoning: totals.output_tokens_details.thinking_tokens,
        cache_write_1h,
        cost_nano_usd: None,
    }
}

pub fn permission_mode(mode: Option<&str>) -> &'static str {
    match mode {
        Some("auto") => "auto",
        Some("yolo") => "bypassPermissions",
        _ => "manual",
    }
}

const HOST_VARIABLES: &[&str] = &[
    "CLAUDECODE",
    "CLAUDE_CODE_SESSION_ID",
    "CLAUDE_CODE_CHILD_SESSION",
    "CLAUDE_CODE_ENTRYPOINT",
    "CLAUDE_CODE_EXECPATH",
    "CLAUDE_CODE_MESSAGING_SOCKET",
    "CLAUDE_CODE_MESSAGING_TOKEN",
    "CLAUDE_CODE_SESSION_ATTENDED",
    "CLAUDE_CODE_CHILD_NOTES_DIR",
    "CLAUDE_CODE_STARTER_READS_FOLDER_SETTINGS",
    "CLAUDE_CODE_SSE_PORT",
    "ELECTRON_RUN_AS_NODE",
];

/// The variables of the host's own Claude Code session (and of an Electron host) that must not
/// leak into the Claude the driver starts: it would attach to the host's session or run as Node.
pub fn is_host_variable(name: &str) -> bool {
    HOST_VARIABLES
        .iter()
        .any(|var| name.eq_ignore_ascii_case(var))
}

/// `--session-id` takes a version 4 UUID.
pub fn new_session_id() -> String {
    let mut bytes = os_seeded_random_bytes();
    bytes[6] = bytes[6] & 0x0f | 0x40;
    bytes[8] = bytes[8] & 0x3f | 0x80;
    let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    )
}

fn os_seeded_random_bytes() -> [u8; 16] {
    let random = std::collections::hash_map::RandomState::new();
    let mut bytes = [0u8; 16];
    for (index, chunk) in bytes.chunks_mut(8).enumerate() {
        let mut hasher = random.build_hasher();
        hasher.write_usize(index);
        chunk.copy_from_slice(&hasher.finish().to_le_bytes());
    }
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_ids_are_distinct_version_4_uuids() {
        let (a, b) = (new_session_id(), new_session_id());
        assert_ne!(a, b);
        for id in [a, b] {
            assert_eq!(id.len(), 36);
            assert_eq!(id.as_bytes()[14], b'4', "{id}");
            assert!(
                matches!(id.as_bytes()[19], b'8' | b'9' | b'a' | b'b'),
                "{id}"
            );
            assert!(id.chars().all(|c| c == '-' || c.is_ascii_hexdigit()));
        }
    }

    #[test]
    fn host_variables_match_only_the_listed_names_ignoring_ascii_case() {
        for (name, expected) in [
            ("claudecode", true),
            ("CLAUDE_CODE_SESSION_ID", true),
            ("claude_code_child_session", true),
            ("Claude_Code_Entrypoint", true),
            ("CLAUDE_CODE_EXECPATH", true),
            ("claude_code_messaging_socket", true),
            ("Claude_Code_Messaging_Token", true),
            ("CLAUDE_CODE_SESSION_ATTENDED", true),
            ("claude_code_child_notes_dir", true),
            ("CLAUDE_CODE_STARTER_READS_FOLDER_SETTINGS", true),
            ("claude_code_sse_port", true),
            ("electron_run_as_node", true),
            ("CLAUDE_CODE_USE_BEDROCK", false),
            ("CLAUDE_CODE_USE_VERTEX", false),
            ("CLAUDE_CODE_USE_FOUNDRY", false),
            ("CLAUDE_CODE_USE_MANTLE", false),
            ("CLAUDE_CODE_PLUGIN_DIRS", false),
            ("CLAUDE_CODE_FORCE_TERMINAL_IMAGES", false),
            ("CLAUDE_CODE_ADDITIONAL_DIRECTORIES_CLAUDE_MD", false),
            ("CLAUDECODE_X", false),
            ("CLAUDE_CODE_CUSTOM", false),
            ("CLAUDE_CONFIG_DIR", false),
            ("ANTHROPIC_API_KEY", false),
            ("HOME", false),
            ("CLAUDE_EFFORT", false),
            ("ELECTRON_OTHER", false),
        ] {
            assert_eq!(is_host_variable(name), expected, "{name}");
            let upper = name.to_ascii_uppercase();
            assert_eq!(is_host_variable(&upper), expected, "{upper}");
            let lower = name.to_ascii_lowercase();
            assert_eq!(is_host_variable(&lower), expected, "{lower}");
        }
    }

    #[test]
    fn a_failing_bash_result_ends_with_the_status_line_the_desktop_parses() {
        let output = tool_result("bash", &json!("Exit code 2\nls: x: No such file\n"), true);
        assert_eq!(
            output["content"][0]["text"],
            "ls: x: No such file\n\nCommand exited with code 2"
        );
        let empty = tool_result("bash", &json!("(Bash completed with no output)"), false);
        assert_eq!(empty["content"][0]["text"], "(no output)");
    }

    #[test]
    fn multi_edit_becomes_one_edit_call_with_every_edit() {
        let (name, args) = native_tool_call(
            "MultiEdit",
            &json!({"file_path": "/a", "edits": [
                {"old_string": "1", "new_string": "2"}, {"old_string": "3", "new_string": "4"}]}),
        );
        assert_eq!(name, "edit");
        assert_eq!(
            args,
            json!({"path": "/a", "edits": [
                {"oldText": "1", "newText": "2"}, {"oldText": "3", "newText": "4"}]})
        );
    }

    fn request(tool: &str, input: Value, suggestions: Value) -> Request {
        Request {
            subtype: "can_use_tool".into(),
            tool_name: Some(tool.into()),
            input,
            tool_use_id: Some("toolu_1".into()),
            description: None,
            permission_suggestions: suggestions,
            agent_id: None,
        }
    }

    #[test]
    fn allowing_for_the_session_grants_the_narrowest_suggestion_for_this_session_only() {
        let rule = json!({"type": "addRules", "rules": [{"toolName": "Bash", "ruleContent": "touch a"}],
            "behavior": "allow", "destination": "localSettings"});
        let directory =
            json!({"type": "addDirectories", "directories": ["/w"], "destination": "session"});
        let mode = json!({"type": "setMode", "mode": "acceptEdits", "destination": "session"});
        let deny_rule = json!({"type": "addRules", "rules": [{"toolName": "Bash"}],
            "behavior": "deny", "destination": "session"});

        let (grants, patterns) = session_grants(&json!([rule, directory, mode, deny_rule]));
        let mut scoped = rule.clone();
        scoped["destination"] = json!("session");
        assert_eq!(
            (grants, patterns),
            (vec![scoped], vec!["Bash(touch a)".to_owned()])
        );

        let (grants, patterns) = session_grants(&json!([directory, mode]));
        assert_eq!(grants, [directory.clone(), mode.clone()]);
        assert_eq!(patterns, ["/w", "acceptEdits"]);
        assert_eq!(session_grants(&Value::Null), (vec![], vec![]));
    }

    #[test]
    fn a_permission_answer_carries_the_input_back_or_denies_with_a_message() {
        let input = json!({"command": "touch a"});
        let (pending, _) = ask(
            "r1",
            &request("Bash", input.clone(), json!([])),
            &input,
            "toolu_1",
        );
        let allowed = json!({"behavior": "allow", "updatedInput": input});
        assert_eq!(pending.response(&ApprovalDecision::AllowOnce), allowed);
        let allow_session_with_nothing_to_grant = ApprovalDecision::AllowSession {
            both_directions: false,
        };
        assert_eq!(
            pending.response(&allow_session_with_nothing_to_grant),
            allowed
        );
        for decision in [
            ApprovalDecision::Cancel,
            ApprovalDecision::Decline,
            ApprovalDecision::Deny {
                reason: Some(" ".into()),
            },
        ] {
            assert_eq!(
                pending.response(&decision),
                json!({"behavior": "deny", "message": DENIED})
            );
        }
    }

    #[test]
    fn an_allowed_call_answers_with_the_request_input_not_the_card_input() {
        let plan = json!({"plan": "1. edit"});
        let (pending, _) = ask(
            "r1",
            &request("ExitPlanMode", json!({}), json!([])),
            &plan,
            "toolu_1",
        );
        assert_eq!(
            pending.response(&ApprovalDecision::AllowOnce),
            json!({"behavior": "allow", "updatedInput": {}})
        );
    }

    #[test]
    fn questions_left_unanswered_deny_the_question_call() {
        let input = json!({"questions": [{"question": "Which?", "header": "Pick",
            "options": [{"label": "A", "description": ""}], "multiSelect": false}]});
        let (pending, approval) = ask(
            "r1",
            &request("AskUserQuestion", input.clone(), Value::Null),
            &input,
            "toolu_1",
        );
        assert!(matches!(approval, ApprovalRequest::Questions { .. }));
        let unanswered = json!({"behavior": "deny", "message": UNANSWERED});
        for content in [
            None,
            Some(json!({"answers": {}})),
            Some(json!({"answers": {"q1": {"answers": []}}})),
        ] {
            assert_eq!(
                pending.response(&ApprovalDecision::Accept { content }),
                unanswered
            );
        }
        assert_eq!(pending.response(&ApprovalDecision::AllowOnce), unanswered);
    }

    #[test]
    fn unsafe_bash_command_clears_claude_session_patterns() {
        let suggestions = json!([{"type": "addRules", "behavior": "allow", "rules": [{"toolName": "Bash", "ruleContent": "echo *"}]}]);
        let allow_session = ApprovalDecision::AllowSession {
            both_directions: false,
        };
        for cmd in [
            "echo hi | sh",
            "sudo -u root sh -c 'id'",
            "env -u X bash -c 'id'",
            "bash -ec 'id'",
            "python3.12 -c 'import os'",
            "node -p '1+1'",
            "'sh' -c 'id'",
            "sh < x.sh",
        ] {
            let risky = json!({"command": cmd});
            let (pending, approval) = ask(
                "r1",
                &request("Bash", risky.clone(), suggestions.clone()),
                &risky,
                "toolu_1",
            );
            let ApprovalRequest::Permission {
                session_patterns, ..
            } = approval
            else {
                panic!("expected permission");
            };
            assert!(
                session_patterns.is_empty(),
                "expected empty session_patterns for {cmd}"
            );
            let resp = pending.response(&allow_session);
            assert!(
                resp.get("updatedPermissions").is_none(),
                "AllowSession must not emit updatedPermissions for {cmd}: {resp}"
            );
        }

        let safe = json!({"command": "echo hello"});
        let (pending, approval) = ask(
            "r2",
            &request("Bash", safe.clone(), suggestions),
            &safe,
            "toolu_2",
        );
        let ApprovalRequest::Permission {
            session_patterns, ..
        } = approval
        else {
            panic!("expected permission");
        };
        assert!(!session_patterns.is_empty());
        assert!(
            pending
                .response(&allow_session)
                .get("updatedPermissions")
                .is_some()
        );
    }

    #[test]
    fn claude_bash_redacts_presentation_and_approval_while_preserving_original_updated_input() {
        let pat = ["ghp", "a1B2c3D4e5F6g7H8i9J0k1L2m3N4o5P6q7R8"].join("_");
        let raw_cmd = format!(
            "curl -H 'Authorization: Bearer abcDEF0123456789+/==' https://api.example/{pat}"
        );
        let expected_cmd = "curl -H 'Authorization: Bearer [REDACTED_SECRET]' https://api.example/[REDACTED_SECRET]";
        let input = json!({"command": raw_cmd});
        let (name, args) = native_tool_call("Bash", &input);
        assert_eq!(name, "bash");
        assert_eq!(args, json!({"command": expected_cmd}));

        let suggestions = json!([{
            "type": "addRules",
            "behavior": "allow",
            "rules": [{"toolName": "Bash", "ruleContent": raw_cmd}]
        }]);
        let (pending, approval) = ask(
            "r-secret",
            &request("Bash", input.clone(), suggestions),
            &input,
            "toolu_secret",
        );
        let ApprovalRequest::Permission {
            arguments,
            values,
            session_patterns,
            ..
        } = approval
        else {
            panic!("expected permission approval");
        };
        assert_eq!(arguments, json!({"command": expected_cmd}));
        assert_eq!(values, vec![expected_cmd.to_owned()]);
        assert_eq!(session_patterns, vec![format!("Bash({expected_cmd})")]);

        let allow_once = pending.response(&ApprovalDecision::AllowOnce);
        assert_eq!(allow_once["updatedInput"]["command"], raw_cmd);
        let allow_session = pending.response(&ApprovalDecision::AllowSession {
            both_directions: false,
        });
        assert_eq!(allow_session["updatedInput"]["command"], raw_cmd);
        assert_eq!(
            allow_session["updatedPermissions"][0]["rules"][0]["ruleContent"],
            raw_cmd
        );

        let risky = json!({"command": "echo token=abcdefgh1234|sh"});
        let risky_suggestions = json!([{
            "type": "addRules",
            "behavior": "allow",
            "rules": [{"toolName": "Bash", "ruleContent": "echo *"}]
        }]);
        let (risky_pending, risky_approval) = ask(
            "r-risky",
            &request("Bash", risky.clone(), risky_suggestions),
            &risky,
            "toolu_risky",
        );
        let ApprovalRequest::Permission {
            values,
            session_patterns,
            ..
        } = risky_approval
        else {
            panic!("expected risky permission approval");
        };
        assert_eq!(values, vec!["echo token=[REDACTED_SECRET]".to_owned()]);
        assert!(session_patterns.is_empty());
        assert!(
            risky_pending
                .response(&ApprovalDecision::AllowSession {
                    both_directions: false,
                })
                .get("updatedPermissions")
                .is_none()
        );
    }
}
