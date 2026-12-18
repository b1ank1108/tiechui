use clap::{Arg, ArgAction, ArgMatches, Command};
use serde_json::{Value, json};
use tiechui_plugin_api::ToolError;
use tiechui_protocol::{
    ApprovalDecision, ApprovalId, BotWorktreeApproveParams, BotWorktreeApproveResult,
    BotWorktreeItem, BotWorktreeListParams, BotWorktreeListResult, BotWorktreeSendParams,
    BotWorktreeSendResult, BotWorktreeStartParams, BotWorktreeStartResult, BotWorktreeStopParams,
    BotWorktreeStopResult, RuntimeOptions, ThinkingLevel,
};

use super::{BotSessionAction, json_flag, required_arg, str_field};

pub(super) fn worktree_subcommand() -> Command {
    Command::new("worktree")
        .about("Create and coordinate cross-project managed worktree worker sessions")
        .subcommand_required(true)
        .subcommand(build_start_cmd())
        .subcommand(build_list_cmd())
        .subcommand(build_send_cmd())
        .subcommand(build_stop_cmd())
        .subcommand(build_approve_cmd())
}

fn build_start_cmd() -> Command {
    Command::new("start")
        .arg(Arg::new("project").required(true))
        .arg(Arg::new("prompt").required(true).allow_hyphen_values(true))
        .arg(Arg::new("base").long("base"))
        .arg(Arg::new("runtime").long("runtime"))
        .arg(Arg::new("model").long("model"))
        .arg(
            Arg::new("thinking")
                .long("thinking")
                .conflicts_with_all(["effort", "service-tier"]),
        )
        .arg(Arg::new("effort").long("effort"))
        .arg(Arg::new("service-tier").long("service-tier"))
        .arg(json_flag())
}

fn build_list_cmd() -> Command {
    Command::new("list")
        .arg(Arg::new("project").long("project"))
        .arg(json_flag())
}

fn build_send_cmd() -> Command {
    Command::new("send")
        .arg(Arg::new("target").required(true))
        .arg(Arg::new("message").required(true).allow_hyphen_values(true))
        .arg(json_flag())
}

fn build_stop_cmd() -> Command {
    Command::new("stop")
        .arg(Arg::new("target").required(true))
        .arg(json_flag())
}

fn build_approve_cmd() -> Command {
    Command::new("approve")
        .arg(Arg::new("target").required(true))
        .arg(Arg::new("approval_id").long("approval-id"))
        .arg(Arg::new("allow").long("allow").action(ArgAction::SetTrue))
        .arg(
            Arg::new("allow_session")
                .long("allow-session")
                .action(ArgAction::SetTrue),
        )
        .arg(Arg::new("deny").long("deny").allow_hyphen_values(true))
        .arg(json_flag())
}

fn parse_thinking_level(raw: &str) -> Result<ThinkingLevel, String> {
    serde_json::from_value(Value::String(raw.trim().to_lowercase()))
        .map_err(|_| format!("invalid thinking level '{raw}'"))
}

pub(super) fn parse_worktree_cli_action(
    sub: &str,
    args: &ArgMatches,
) -> Result<(BotSessionAction, bool), String> {
    let json_out = args.get_flag("json");
    let action = parse_worktree_cli_sub(sub, args)?;
    Ok((action, json_out))
}

fn parse_worktree_cli_sub(sub: &str, args: &ArgMatches) -> Result<BotSessionAction, String> {
    match sub {
        "start" => parse_cli_start(args),
        "list" => Ok(BotSessionAction::WorktreeList(BotWorktreeListParams {
            bot_id: None,
            project: args.get_one::<String>("project").cloned(),
        })),
        "send" => parse_cli_send(args),
        "stop" => parse_cli_stop(args),
        "approve" => parse_cli_approve(args),
        other => Err(format!("unknown bot worktree command {other}")),
    }
}

fn parse_cli_send(args: &ArgMatches) -> Result<BotSessionAction, String> {
    Ok(BotSessionAction::WorktreeSend(BotWorktreeSendParams {
        target: required_arg(args, "target")?,
        message: required_arg(args, "message")?,
    }))
}

fn parse_cli_stop(args: &ArgMatches) -> Result<BotSessionAction, String> {
    Ok(BotSessionAction::WorktreeStop(BotWorktreeStopParams {
        target: required_arg(args, "target")?,
    }))
}

pub(super) fn parse_worktree_tool_action(
    kind: super::ToolKind,
    args: &Value,
) -> Option<Result<BotSessionAction, ToolError>> {
    match kind {
        super::ToolKind::WorktreeStart => Some(parse_worktree_tool_start(args)),
        super::ToolKind::WorktreeList => Some(Ok(parse_worktree_tool_list(args))),
        super::ToolKind::WorktreeSend => Some(parse_worktree_tool_send(args)),
        super::ToolKind::WorktreeStop => Some(parse_worktree_tool_stop(args)),
        super::ToolKind::WorktreeApprove => Some(parse_worktree_tool_approve(args)),
        _ => None,
    }
}

fn parse_cli_start(args: &ArgMatches) -> Result<BotSessionAction, String> {
    let thinking = args
        .get_one::<String>("thinking")
        .map(|s| parse_thinking_level(s))
        .transpose()?;
    let effort = args.get_one::<String>("effort").cloned();
    let service_tier = args.get_one::<String>("service-tier").cloned();
    let runtime_options = (effort.is_some() || service_tier.is_some()).then_some(RuntimeOptions {
        effort,
        service_tier,
    });
    Ok(BotSessionAction::WorktreeStart(BotWorktreeStartParams {
        runtime_options,
        project: required_arg(args, "project")?,
        prompt: required_arg(args, "prompt")?,
        base_branch: args.get_one::<String>("base").cloned(),
        runtime: args.get_one::<String>("runtime").cloned(),
        model: args.get_one::<String>("model").cloned(),
        thinking,
    }))
}

fn parse_cli_approve(args: &ArgMatches) -> Result<BotSessionAction, String> {
    let allow = args.get_flag("allow");
    let allow_session = args.get_flag("allow_session");
    let deny = args.get_one::<String>("deny").cloned();
    let count = usize::from(allow) + usize::from(allow_session) + usize::from(deny.is_some());
    if count != 1 {
        return Err("specify exactly one of --deny <reason>, --allow, or --allow-session".into());
    }
    let decision = if let Some(reason) = deny {
        ApprovalDecision::Deny {
            reason: Some(reason),
        }
    } else if allow_session {
        ApprovalDecision::AllowSession {
            both_directions: false,
        }
    } else {
        ApprovalDecision::AllowOnce
    };
    Ok(BotSessionAction::WorktreeApprove(
        BotWorktreeApproveParams {
            target: required_arg(args, "target")?,
            approval_id: args
                .get_one::<String>("approval_id")
                .cloned()
                .map(ApprovalId),
            decision,
        },
    ))
}

fn opt_str_field(args: &Value, key: &str) -> Option<String> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

pub(super) fn parse_worktree_tool_start(args: &Value) -> Result<BotSessionAction, ToolError> {
    let thinking = match opt_str_field(args, "thinking") {
        Some(raw) => Some(parse_thinking_level(&raw).map_err(ToolError)?),
        None => None,
    };
    Ok(BotSessionAction::WorktreeStart(BotWorktreeStartParams {
        runtime_options: serde_json::from_value(args["runtime_options"].clone())
            .map_err(|e| ToolError(e.to_string()))?,
        project: str_field(args, "project")?,
        prompt: str_field(args, "prompt")?,
        base_branch: opt_str_field(args, "base_branch"),
        runtime: opt_str_field(args, "runtime"),
        model: opt_str_field(args, "model"),
        thinking,
    }))
}

pub(super) fn parse_worktree_tool_list(args: &Value) -> BotSessionAction {
    BotSessionAction::WorktreeList(BotWorktreeListParams {
        bot_id: None,
        project: opt_str_field(args, "project"),
    })
}

pub(super) fn parse_worktree_tool_send(args: &Value) -> Result<BotSessionAction, ToolError> {
    Ok(BotSessionAction::WorktreeSend(BotWorktreeSendParams {
        target: str_field(args, "target")?,
        message: str_field(args, "message")?,
    }))
}

pub(super) fn parse_worktree_tool_stop(args: &Value) -> Result<BotSessionAction, ToolError> {
    Ok(BotSessionAction::WorktreeStop(BotWorktreeStopParams {
        target: str_field(args, "target")?,
    }))
}

pub(super) fn parse_worktree_tool_approve(args: &Value) -> Result<BotSessionAction, ToolError> {
    let decision_str = opt_str_field(args, "decision").unwrap_or_else(|| "deny".into());
    let decision = match decision_str.as_str() {
        "deny" => ApprovalDecision::Deny {
            reason: opt_str_field(args, "reason"),
        },
        "allow" | "allow_once" => ApprovalDecision::AllowOnce,
        "allow_session" => ApprovalDecision::AllowSession {
            both_directions: false,
        },
        other => {
            return Err(ToolError(format!(
                "invalid decision '{other}'; expected 'deny'"
            )));
        }
    };
    Ok(BotSessionAction::WorktreeApprove(
        BotWorktreeApproveParams {
            target: str_field(args, "target")?,
            approval_id: opt_str_field(args, "approval_id").map(ApprovalId),
            decision,
        },
    ))
}

pub(super) fn format_worktree_start(value: &Value) -> String {
    let Ok(parsed) = serde_json::from_value::<BotWorktreeStartResult>(value.clone()) else {
        return value.to_string();
    };
    format!(
        "started worktree session {} in {} ({} -> {}, path={}, runtime={})",
        parsed.session_id.0,
        parsed.project_name,
        parsed.worktree.branch,
        parsed.worktree.base_branch,
        parsed.worktree.path,
        parsed.runtime
    )
}

pub(super) fn format_worktree_list(value: &Value) -> String {
    let Ok(parsed) = serde_json::from_value::<BotWorktreeListResult>(value.clone()) else {
        return value.to_string();
    };
    if parsed.worktrees.is_empty() {
        return "No bot worktrees found.".into();
    }
    parsed
        .worktrees
        .iter()
        .map(format_worktree_item)
        .collect::<Vec<_>>()
        .join("\n")
}

fn format_worktree_item(item: &BotWorktreeItem) -> String {
    let sess = item.session_id.as_ref().map_or("none", |id| id.0.as_str());
    let proj = item
        .project_name
        .as_deref()
        .unwrap_or(&item.worktree.project_root);
    let approval = item
        .pending_approval_id
        .as_ref()
        .map_or_else(String::new, |id| format!(" pending_approval={}", id.0));
    format!(
        "- {} [{}] session={} project={} branch={} base={} path={}{}",
        item.worktree.name,
        item.state,
        sess,
        proj,
        item.worktree.branch,
        item.worktree.base_branch,
        item.worktree.path,
        approval
    )
}

pub(super) fn format_worktree_send(value: &Value) -> String {
    let Ok(parsed) = serde_json::from_value::<BotWorktreeSendResult>(value.clone()) else {
        return value.to_string();
    };
    format!(
        "sent to worktree session {} (delivery={}, submission={}, path={})",
        parsed.session_id.0, parsed.delivery, parsed.submission_id.0, parsed.worktree_path
    )
}

pub(super) fn format_worktree_stop(value: &Value) -> String {
    let Ok(parsed) = serde_json::from_value::<BotWorktreeStopResult>(value.clone()) else {
        return value.to_string();
    };
    format!(
        "interrupt sent to worktree session {} (turn={}, submission={})",
        parsed.session_id.0, parsed.turn_id.0, parsed.submission_id.0
    )
}

pub(super) fn format_worktree_approve(value: &Value) -> String {
    let Ok(parsed) = serde_json::from_value::<BotWorktreeApproveResult>(value.clone()) else {
        return value.to_string();
    };
    format!(
        "denied approval {} on worktree session {} (submission={})",
        parsed.approval_id.0, parsed.session_id.0, parsed.submission_id.0
    )
}

pub(super) fn worktree_tool_specs() -> [(super::ToolKind, &'static str, &'static str, Value); 5] {
    [
        (
            super::ToolKind::WorktreeStart,
            "bot_worktree_start",
            "Create an isolated managed Git worktree (<project_root>/.tiechui/worktrees/<name> on branch tiechui/<name>) in a registered same-host open Git project and start an independent background worker session. Returns immediately; you will be notified automatically when the worker turn finishes or pauses for approval.",
            json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["project", "prompt"],
                "properties": {
                    "project": { "type": "string", "description": "Registered same-host project name, id, or absolute path." },
                    "prompt": { "type": "string", "description": "Task instructions for the background worktree worker session." },
                    "base_branch": { "type": "string" },
                    "runtime": { "type": "string" },
                    "model": { "type": "string" },
                    "thinking": { "type": "string", "enum": ["off", "minimal", "low", "medium", "high", "xhigh", "max"] },
                    "runtime_options": RuntimeOptions::tool_schema()
                }
            }),
        ),
        (
            super::ToolKind::WorktreeList,
            "bot_worktree_list",
            "List managed worktrees currently owned by this Bot, including worker session_id, state, branch, base_branch, path, and any pending_approval_id.",
            json!({
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "project": { "type": "string" }
                }
            }),
        ),
        (
            super::ToolKind::WorktreeSend,
            "bot_worktree_send",
            "Send follow-up or steering instructions to an existing managed worktree worker session owned by this Bot (by session_id, worktree name, or worktree path).",
            json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["target", "message"],
                "properties": {
                    "target": { "type": "string" },
                    "message": { "type": "string" }
                }
            }),
        ),
        (
            super::ToolKind::WorktreeStop,
            "bot_worktree_stop",
            "Interrupt the active turn of a running managed worktree worker session owned by this Bot.",
            json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["target"],
                "properties": {
                    "target": { "type": "string" }
                }
            }),
        ),
        (
            super::ToolKind::WorktreeApprove,
            "bot_worktree_approve",
            "Respond to a pending tool permission approval on a managed worktree worker session owned by this Bot. Allowing permissions requires human confirmation in the desktop UI; bots may only deny with a reason to guide the worker toward an alternative approach.",
            json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["target", "reason"],
                "properties": {
                    "target": { "type": "string" },
                    "approval_id": { "type": "string" },
                    "decision": { "type": "string", "enum": ["deny", "allow"] },
                    "reason": { "type": "string" }
                }
            }),
        ),
    ]
}
