use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use clap::{Arg, ArgAction, ArgMatches, Command};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tiechui_plugin_api::{
    ApprovalInterceptor, ApprovalVerdict, BeforeToolCall, Concurrency, InterceptorStage,
    LifecycleContext, LifecycleEvent, LifecycleInterceptor, LifecycleOutcome, Registry, Tool,
    ToolContext, ToolError, ToolInterceptor, ToolOutput, TurnObserver, async_trait,
    model::{ToolCall, ToolSpec},
    protocol::{BackgroundNotification, Event, EventKind, NotificationSource},
};
use tiechui_protocol::bot_items::{
    BotItem, BotItemDetail, BotItemEvent, BotItemEventKind, BotItemLinkKind, BotItemQuestionInput,
    BotItemQuestionItem, BotItemQuestionOption, BotItemStatus,
};
use tokio_util::sync::CancellationToken;

use crate::bot::{BotSessionAction, BotSessionHost};

const INTERCEPTOR_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "item_op", rename_all = "snake_case")]
pub(crate) enum BotItemAction {
    Add {
        title: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        description: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        done_means: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        status: Option<BotItemStatus>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        wait_note: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        question: Option<BotItemQuestionInput>,
    },
    Set {
        item: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected_version: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        description: Option<Option<String>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        done_means: Option<Option<String>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        status: Option<BotItemStatus>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        wait_note: Option<Option<String>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        close_note: Option<Option<String>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        question: Option<Option<BotItemQuestionInput>>,
    },
    Comment {
        item: String,
        text: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        files: Vec<String>,
    },
    Done {
        item: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
    },
    Cancel {
        item: String,
        reason: String,
    },
    Link {
        item: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        kind: Option<BotItemLinkKind>,
        target: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
    },
    List {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        status: Option<BotItemStatus>,
        #[serde(default)]
        all: bool,
    },
    Show {
        item: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        after: Option<String>,
    },
    BindSubagent {
        item_number: u64,
        agent_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
    },
    ResolveCompletedSubagents {
        agent_ids: Vec<String>,
    },
}

fn json_flag() -> Arg {
    Arg::new("json").long("json").action(ArgAction::SetTrue)
}

pub(crate) fn item_subcommand() -> Command {
    Command::new("item")
        .about("Manage durable Bot items and structured decision questions")
        .subcommand_required(true)
        .subcommand(build_add_cmd())
        .subcommand(build_set_cmd())
        .subcommand(build_comment_cmd())
        .subcommand(build_done_cmd())
        .subcommand(build_cancel_cmd())
        .subcommand(build_link_cmd())
        .subcommand(build_list_cmd())
        .subcommand(build_show_cmd())
}

fn attach_question_cli_args(cmd: Command) -> Command {
    cmd.arg(
        Arg::new("context")
            .long("context")
            .allow_hyphen_values(true),
    )
    .arg(
        Arg::new("ask")
            .long("ask")
            .action(ArgAction::Append)
            .allow_hyphen_values(true),
    )
    .arg(
        Arg::new("option")
            .long("option")
            .action(ArgAction::Append)
            .allow_hyphen_values(true),
    )
    .arg(
        Arg::new("recommended")
            .long("recommended")
            .value_parser(clap::value_parser!(usize)),
    )
    .arg(Arg::new("multi").long("multi").action(ArgAction::SetTrue))
    .arg(
        Arg::new("question_json")
            .long("question-json")
            .allow_hyphen_values(true),
    )
}

fn build_add_cmd() -> Command {
    attach_question_cli_args(
        Command::new("add")
            .arg(Arg::new("positional_title").allow_hyphen_values(false))
            .arg(Arg::new("title").long("title").allow_hyphen_values(true))
            .arg(
                Arg::new("description")
                    .long("description")
                    .allow_hyphen_values(true),
            )
            .arg(
                Arg::new("done_means")
                    .long("done-means")
                    .allow_hyphen_values(true),
            )
            .arg(Arg::new("status").long("status"))
            .arg(
                Arg::new("wait_note")
                    .long("wait-note")
                    .allow_hyphen_values(true),
            ),
    )
    .arg(json_flag())
}

fn build_set_cmd() -> Command {
    attach_question_cli_args(
        Command::new("set")
            .arg(Arg::new("item").required(true))
            .arg(
                Arg::new("expected_version")
                    .long("expected-version")
                    .value_parser(clap::value_parser!(u64)),
            )
            .arg(Arg::new("title").long("title").allow_hyphen_values(true))
            .arg(
                Arg::new("description")
                    .long("description")
                    .allow_hyphen_values(true),
            )
            .arg(
                Arg::new("done_means")
                    .long("done-means")
                    .allow_hyphen_values(true),
            )
            .arg(Arg::new("status").long("status"))
            .arg(
                Arg::new("wait_note")
                    .long("wait-note")
                    .allow_hyphen_values(true),
            )
            .arg(Arg::new("reason").long("reason").allow_hyphen_values(true))
            .arg(Arg::new("note").long("note").allow_hyphen_values(true)),
    )
    .arg(json_flag())
}

fn build_comment_cmd() -> Command {
    Command::new("comment")
        .arg(Arg::new("item").required(true))
        .arg(Arg::new("positional_text").allow_hyphen_values(true))
        .arg(Arg::new("text").long("text").allow_hyphen_values(true))
        .arg(
            Arg::new("file")
                .long("file")
                .action(ArgAction::Append)
                .allow_hyphen_values(true),
        )
        .arg(json_flag())
}

fn build_done_cmd() -> Command {
    Command::new("done")
        .arg(Arg::new("item").required(true))
        .arg(Arg::new("note").long("note").allow_hyphen_values(true))
        .arg(json_flag())
}

fn build_cancel_cmd() -> Command {
    Command::new("cancel")
        .arg(Arg::new("item").required(true))
        .arg(Arg::new("positional_reason").allow_hyphen_values(true))
        .arg(Arg::new("reason").long("reason").allow_hyphen_values(true))
        .arg(json_flag())
}

fn build_link_cmd() -> Command {
    Command::new("link")
        .arg(Arg::new("item").required(true))
        .arg(Arg::new("target").required(true).allow_hyphen_values(true))
        .arg(Arg::new("kind").long("kind"))
        .arg(Arg::new("label").long("label").allow_hyphen_values(true))
        .arg(json_flag())
}

fn build_list_cmd() -> Command {
    Command::new("list")
        .arg(Arg::new("status").long("status"))
        .arg(Arg::new("all").long("all").action(ArgAction::SetTrue))
        .arg(json_flag())
}

fn build_show_cmd() -> Command {
    Command::new("show")
        .arg(Arg::new("item").required(true))
        .arg(Arg::new("after").long("after"))
        .arg(json_flag())
}

pub(crate) fn parse_item_cli_action(
    sub: &str,
    args: &ArgMatches,
) -> Result<(BotItemAction, bool), String> {
    let json_out = args.get_flag("json");
    let action = dispatch_cli_subcommand(sub, args)?;
    Ok((action, json_out))
}

fn dispatch_cli_subcommand(sub: &str, args: &ArgMatches) -> Result<BotItemAction, String> {
    match sub {
        "add" => parse_add_cli(args),
        "set" => parse_set_cli(args),
        "comment" => parse_comment_cli(args),
        "done" => parse_done_cli(args),
        "cancel" => parse_cancel_cli(args),
        "link" => parse_link_cli(args),
        "list" => parse_list_cli(args),
        "show" => parse_show_cli(args),
        other => Err(format!("unknown bot item command {other}")),
    }
}

fn parse_comment_cli(args: &ArgMatches) -> Result<BotItemAction, String> {
    let files = args
        .get_many::<String>("file")
        .map(|it| it.cloned().collect())
        .unwrap_or_default();
    Ok(BotItemAction::Comment {
        item: req_str(args, "item")?,
        text: opt_str(args, "text")
            .or_else(|| opt_str(args, "positional_text"))
            .ok_or_else(|| "missing comment text".to_owned())?,
        files,
    })
}

fn parse_done_cli(args: &ArgMatches) -> Result<BotItemAction, String> {
    Ok(BotItemAction::Done {
        item: req_str(args, "item")?,
        note: opt_str(args, "note"),
    })
}

fn parse_cancel_cli(args: &ArgMatches) -> Result<BotItemAction, String> {
    Ok(BotItemAction::Cancel {
        item: req_str(args, "item")?,
        reason: opt_str(args, "reason")
            .or_else(|| opt_str(args, "positional_reason"))
            .ok_or_else(|| "missing --reason for cancel".to_owned())?,
    })
}

fn parse_link_cli(args: &ArgMatches) -> Result<BotItemAction, String> {
    Ok(BotItemAction::Link {
        item: req_str(args, "item")?,
        kind: opt_str(args, "kind")
            .as_deref()
            .map(parse_link_kind_str)
            .transpose()?,
        target: req_str(args, "target")?,
        label: opt_str(args, "label"),
    })
}

fn parse_list_cli(args: &ArgMatches) -> Result<BotItemAction, String> {
    Ok(BotItemAction::List {
        status: opt_str(args, "status")
            .as_deref()
            .map(parse_status_str)
            .transpose()?,
        all: args.get_flag("all"),
    })
}

fn parse_show_cli(args: &ArgMatches) -> Result<BotItemAction, String> {
    Ok(BotItemAction::Show {
        item: req_str(args, "item")?,
        after: opt_str(args, "after"),
    })
}

fn parse_add_cli(args: &ArgMatches) -> Result<BotItemAction, String> {
    let title = opt_str(args, "title")
        .or_else(|| opt_str(args, "positional_title"))
        .ok_or_else(|| "missing --title".to_owned())?;
    let status = opt_str(args, "status")
        .as_deref()
        .map(parse_status_str)
        .transpose()?;
    let question = parse_set_question_flags(args)?.flatten();
    Ok(BotItemAction::Add {
        title,
        description: opt_str(args, "description"),
        done_means: opt_str(args, "done_means"),
        status,
        wait_note: opt_str(args, "wait_note"),
        question,
    })
}

fn parse_set_cli(args: &ArgMatches) -> Result<BotItemAction, String> {
    let item = req_str(args, "item")?;
    let expected_version = args.get_one::<u64>("expected_version").copied();
    let status = opt_str(args, "status")
        .as_deref()
        .map(parse_status_str)
        .transpose()?;
    let wait_note = opt_str(args, "wait_note").map(|s| (!s.is_empty()).then_some(s));
    let close_note = opt_str(args, "reason")
        .or_else(|| opt_str(args, "note"))
        .map(|s| if s.is_empty() { None } else { Some(s) });
    let question = parse_set_question_flags(args)?;
    let description = opt_str(args, "description").map(|s| (!s.is_empty()).then_some(s));
    let done_means = opt_str(args, "done_means").map(|s| (!s.is_empty()).then_some(s));
    Ok(BotItemAction::Set {
        item,
        expected_version,
        title: opt_str(args, "title"),
        description,
        done_means,
        status,
        wait_note,
        close_note,
        question,
    })
}

fn parse_set_question_flags(
    args: &ArgMatches,
) -> Result<Option<Option<BotItemQuestionInput>>, String> {
    if let Some(raw_json) = opt_str(args, "question_json") {
        if raw_json.trim().is_empty() {
            return Ok(Some(None));
        }
        return parse_question_json(&raw_json).map(|q| Some(Some(q)));
    }
    let asks: Vec<String> = args
        .get_many::<String>("ask")
        .map(|it| it.cloned().collect())
        .unwrap_or_default();
    if asks.is_empty() {
        return Ok(None);
    }
    let raw_opts: Vec<String> = args
        .get_many::<String>("option")
        .map(|it| it.cloned().collect())
        .unwrap_or_default();
    let options: Vec<BotItemQuestionOption> = raw_opts
        .iter()
        .map(|entry| parse_cli_option_entry(entry))
        .collect();
    let recommended = args.get_one::<usize>("recommended").copied();
    let multi = args.get_flag("multi");
    if asks.len() > 1 && (!options.is_empty() || recommended.is_some() || multi) {
        return Err(
            "multiple --ask flags cannot be combined with --option/--recommended/--multi; pass --question-json for multi-question option cards".into(),
        );
    }
    let questions = build_cli_question_items(&asks, &options, recommended, multi);
    Ok(Some(Some(BotItemQuestionInput {
        context: opt_str(args, "context"),
        questions,
    })))
}

fn build_cli_question_items(
    asks: &[String],
    options: &[BotItemQuestionOption],
    recommended: Option<usize>,
    multi: bool,
) -> Vec<BotItemQuestionItem> {
    asks.iter()
        .enumerate()
        .map(|(idx, prompt)| BotItemQuestionItem {
            prompt: prompt.clone(),
            options: if idx == 0 {
                options.to_vec()
            } else {
                Vec::new()
            },
            recommended: if idx == 0 { recommended } else { None },
            multi: idx == 0 && multi,
        })
        .collect()
}

fn parse_cli_option_entry(raw: &str) -> BotItemQuestionOption {
    if let Some((label, detail)) = raw.split_once('|') {
        let d = detail.trim();
        BotItemQuestionOption {
            label: label.trim().to_owned(),
            detail: (!d.is_empty()).then(|| d.to_owned()),
        }
    } else {
        BotItemQuestionOption {
            label: raw.trim().to_owned(),
            detail: None,
        }
    }
}

fn parse_question_json(raw: &str) -> Result<BotItemQuestionInput, String> {
    serde_json::from_str(raw).map_err(|e| format!("invalid --question-json: {e}"))
}

pub(crate) fn parse_status_str(raw: &str) -> Result<BotItemStatus, String> {
    match raw.trim() {
        "planned" => Ok(BotItemStatus::Planned),
        "working" | "in_progress" | "in-progress" => Ok(BotItemStatus::Working),
        "waiting" => Ok(BotItemStatus::Waiting),
        "needs_you" | "needs-you" => Ok(BotItemStatus::NeedsYou),
        "done" => Ok(BotItemStatus::Done),
        "canceled" | "cancelled" => Ok(BotItemStatus::Canceled),
        other => Err(format!(
            "invalid status '{other}' (expected planned|working|waiting|needs_you|done|canceled)"
        )),
    }
}

pub(crate) fn parse_link_kind_str(raw: &str) -> Result<BotItemLinkKind, String> {
    match raw.trim() {
        "file" => Ok(BotItemLinkKind::File),
        "url" => Ok(BotItemLinkKind::Url),
        "session" => Ok(BotItemLinkKind::Session),
        other => Err(format!(
            "invalid link kind '{other}' (expected file|url|session)"
        )),
    }
}

pub(crate) fn infer_link_kind(target: &str) -> BotItemLinkKind {
    let trimmed = target.trim();
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        BotItemLinkKind::Url
    } else if trimmed.starts_with("session:") {
        BotItemLinkKind::Session
    } else {
        BotItemLinkKind::File
    }
}

fn req_str(args: &ArgMatches, key: &str) -> Result<String, String> {
    args.get_one::<String>(key)
        .cloned()
        .ok_or_else(|| format!("missing {key}"))
}

fn opt_str(args: &ArgMatches, key: &str) -> Option<String> {
    args.get_one::<String>(key).cloned()
}

pub(crate) fn format_item_action_value(action: &BotItemAction, value: &Value) -> String {
    match action {
        BotItemAction::List { .. } => format_items_list(value),
        BotItemAction::Show { .. } => format_item_detail(value),
        _ => format_mutated_detail(value),
    }
}

fn format_items_list(value: &Value) -> String {
    let Some(arr) = value.get("items").and_then(Value::as_array) else {
        return value.to_string();
    };
    let items: Vec<BotItem> = arr
        .iter()
        .filter_map(|v| serde_json::from_value(v.clone()).ok())
        .collect();
    if items.is_empty() {
        return "No matching items.".into();
    }
    items
        .iter()
        .map(format_item_summary_line)
        .collect::<Vec<_>>()
        .join("\n")
}

fn format_item_summary_line(item: &BotItem) -> String {
    let mut line = format!(
        "#{} [{}] (v{}) {}",
        item.number,
        item.status.as_str(),
        item.version,
        item.title
    );
    if let Some(days) = item.stale_days {
        line.push_str(&format!(" [stale >={days}d]"));
    }
    if let Some(wait_note) = &item.wait_note {
        line.push_str(&format!(" — 等待：{wait_note}"));
    }
    if let Some(q) = &item.question {
        line.push_str(&format!(" ({} question(s) pending)", q.questions.len()));
    }
    if let Some(note) = &item.close_note {
        line.push_str(&format!(" — {note}"));
    }
    line
}

fn format_mutated_detail(value: &Value) -> String {
    if let Ok(detail) = serde_json::from_value::<BotItemDetail>(value.clone()) {
        return format_item_summary_line(&detail.item);
    }
    value.to_string()
}

fn format_item_detail(value: &Value) -> String {
    let Ok(detail) = serde_json::from_value::<BotItemDetail>(value.clone()) else {
        return value.to_string();
    };
    let item = &detail.item;
    let mut lines = vec![
        format!("#{} [{}] {}", item.number, item.status.as_str(), item.title),
        format!("id: {}  source: {:?}", item.id, item.source),
    ];
    if let Some(days) = item.stale_days {
        lines.push(format!("stale: >={days}d"));
    }
    if let Some(desc) = &item.description {
        lines.push(format!("description: {desc}"));
    }
    if let Some(done) = &item.done_means {
        lines.push(format!("done_means: {done}"));
    }
    if let Some(wait_note) = &item.wait_note {
        lines.push(format!("wait_note: {wait_note}"));
    }
    if let Some(note) = &item.close_note {
        lines.push(format!("close_note: {note}"));
    }
    if !item.links.is_empty() {
        let joined = item
            .links
            .iter()
            .map(|l| format!("{:?}:{}", l.kind, l.target))
            .collect::<Vec<_>>()
            .join(", ");
        lines.push(format!("links: {joined}"));
    }
    if let Some(q) = &item.question {
        lines.push(format!(
            "pending_question ({}): {} question(s)",
            q.event_id,
            q.questions.len()
        ));
    }
    for ev in &detail.events {
        lines.push(format_event_line(ev));
    }
    lines.join("\n")
}

fn format_event_line(ev: &BotItemEvent) -> String {
    let body = match &ev.event {
        BotItemEventKind::Created { status, .. } => format!("created ({})", status.as_str()),
        BotItemEventKind::Updated { fields } => format!("updated {}", fields.join(",")),
        BotItemEventKind::StatusChanged { from, to, note } => match note {
            Some(n) => format!("status {} -> {} ({n})", from.as_str(), to.as_str()),
            None => format!("status {} -> {}", from.as_str(), to.as_str()),
        },
        BotItemEventKind::QuestionAsked { question } => {
            format!("question_asked ({} question(s))", question.questions.len())
        }
        BotItemEventKind::Commented {
            text, plain, files, ..
        } => {
            let tag = if *plain { "comment" } else { "answer" };
            if files.is_empty() {
                format!("{tag}: {text}")
            } else {
                format!("{tag}: {text} [files: {}]", files.join(", "))
            }
        }
        BotItemEventKind::Linked { link } => format!("linked {:?}:{}", link.kind, link.target),
        BotItemEventKind::Snoozed { snoozed_until } => format!("snoozed until {snoozed_until}"),
        BotItemEventKind::Unsnoozed { reason } => format!("unsnoozed ({reason})"),
    };
    format!("  [{}] {}", ev.id, body)
}

#[derive(Clone, Copy)]
enum ItemToolKind {
    Add,
    Set,
    Comment,
    Done,
    Cancel,
    Link,
    List,
    Show,
}

struct BotItemTool {
    host: Arc<dyn BotSessionHost>,
    kind: ItemToolKind,
    spec: ToolSpec,
}

#[async_trait]
impl Tool for BotItemTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    fn read_only(&self) -> bool {
        matches!(self.kind, ItemToolKind::List | ItemToolKind::Show)
    }

    fn concurrency(&self, _: &Value) -> Concurrency {
        Concurrency::Shared
    }

    async fn run(&self, call: ToolCall, ctx: ToolContext) -> Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError("Operation aborted".into()));
        }
        let item_action = parse_item_tool_call(self.kind, &call.arguments)?;
        let val = self
            .host
            .execute(
                &ctx.scope.thread_id.0,
                BotSessionAction::Item(item_action.clone()),
            )
            .await
            .map_err(ToolError)?;
        let text = format_item_action_value(&item_action, &val);
        Ok(ToolOutput {
            structured_content: Some(val),
            ..ToolOutput::text(text)
        })
    }
}

fn item_ref_field(args: &Value) -> Result<String, ToolError> {
    if let Some(num) = args.get("item").and_then(Value::as_u64) {
        return Ok(num.to_string());
    }
    args.get("item")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| ToolError("missing required field 'item' (e.g. 1 or '#1')".into()))
}

fn req_tool_str(args: &Value, key: &str) -> Result<String, ToolError> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| ToolError(format!("missing required string field '{key}'")))
}

fn opt_tool_str(args: &Value, key: &str) -> Option<String> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn opt_nullable_str(args: &Value, key: &str) -> Option<Option<String>> {
    let val = args.get(key)?;
    if val.is_null() {
        return Some(None);
    }
    let s = val.as_str()?.trim();
    if s.is_empty() {
        Some(None)
    } else {
        Some(Some(s.to_owned()))
    }
}

fn parse_item_tool_call(kind: ItemToolKind, args: &Value) -> Result<BotItemAction, ToolError> {
    match kind {
        ItemToolKind::Add => parse_tool_add(args),
        ItemToolKind::Set => parse_tool_set(args),
        ItemToolKind::Comment => parse_tool_comment(args),
        ItemToolKind::Done => parse_tool_done(args),
        ItemToolKind::Cancel => parse_tool_cancel(args),
        ItemToolKind::Link => parse_tool_link(args),
        ItemToolKind::List => parse_tool_list(args),
        ItemToolKind::Show => parse_tool_show(args),
    }
}

fn parse_tool_comment(args: &Value) -> Result<BotItemAction, ToolError> {
    let files = match args.get("files") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => items
            .iter()
            .map(|v| {
                v.as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| ToolError("`files` entries must be strings".into()))
            })
            .collect::<Result<Vec<_>, _>>()?,
        Some(_) => return Err(ToolError("`files` must be an array of file paths".into())),
    };
    Ok(BotItemAction::Comment {
        item: item_ref_field(args)?,
        text: req_tool_str(args, "text")?,
        files,
    })
}

fn parse_tool_done(args: &Value) -> Result<BotItemAction, ToolError> {
    Ok(BotItemAction::Done {
        item: item_ref_field(args)?,
        note: opt_tool_str(args, "note"),
    })
}

fn parse_tool_cancel(args: &Value) -> Result<BotItemAction, ToolError> {
    Ok(BotItemAction::Cancel {
        item: item_ref_field(args)?,
        reason: req_tool_str(args, "reason")?,
    })
}

fn parse_tool_link(args: &Value) -> Result<BotItemAction, ToolError> {
    Ok(BotItemAction::Link {
        item: item_ref_field(args)?,
        kind: opt_tool_str(args, "kind")
            .as_deref()
            .map(parse_link_kind_str)
            .transpose()
            .map_err(ToolError)?,
        target: req_tool_str(args, "target")?,
        label: opt_tool_str(args, "label"),
    })
}

fn parse_tool_list(args: &Value) -> Result<BotItemAction, ToolError> {
    Ok(BotItemAction::List {
        status: opt_tool_str(args, "status")
            .as_deref()
            .map(parse_status_str)
            .transpose()
            .map_err(ToolError)?,
        all: args.get("all").and_then(Value::as_bool).unwrap_or(false),
    })
}

fn parse_tool_show(args: &Value) -> Result<BotItemAction, ToolError> {
    Ok(BotItemAction::Show {
        item: item_ref_field(args)?,
        after: opt_tool_str(args, "after"),
    })
}

fn parse_tool_add(args: &Value) -> Result<BotItemAction, ToolError> {
    let status = opt_tool_str(args, "status")
        .as_deref()
        .map(parse_status_str)
        .transpose()
        .map_err(ToolError)?;
    let question = match args.get("question").filter(|v| !v.is_null()) {
        Some(v) => Some(
            serde_json::from_value::<BotItemQuestionInput>(v.clone())
                .map_err(|e| ToolError(format!("invalid question payload: {e}")))?,
        ),
        None => None,
    };
    Ok(BotItemAction::Add {
        title: req_tool_str(args, "title")?,
        description: opt_tool_str(args, "description"),
        done_means: opt_tool_str(args, "done_means"),
        status,
        wait_note: opt_tool_str(args, "wait_note"),
        question,
    })
}

fn parse_tool_set(args: &Value) -> Result<BotItemAction, ToolError> {
    let expected_version = match args.get("expected_version") {
        None | Some(Value::Null) => None,
        Some(v) => Some(v.as_u64().ok_or_else(|| {
            ToolError("`expected_version` must be a non-negative integer".into())
        })?),
    };
    let status = opt_tool_str(args, "status")
        .as_deref()
        .map(parse_status_str)
        .transpose()
        .map_err(ToolError)?;
    let wait_note = opt_nullable_str(args, "wait_note");
    let close_note =
        opt_nullable_str(args, "reason").or_else(|| opt_nullable_str(args, "close_note"));
    let question = match args.get("question") {
        None => None,
        Some(v) if v.is_null() => Some(None),
        Some(v) => Some(Some(
            serde_json::from_value::<BotItemQuestionInput>(v.clone())
                .map_err(|e| ToolError(format!("invalid question payload: {e}")))?,
        )),
    };
    Ok(BotItemAction::Set {
        item: item_ref_field(args)?,
        expected_version,
        title: opt_tool_str(args, "title"),
        description: opt_nullable_str(args, "description"),
        done_means: opt_nullable_str(args, "done_means"),
        status,
        wait_note,
        close_note,
        question,
    })
}

fn question_input_json_schema() -> Value {
    json!({
        "type": "object",
        "required": ["questions"],
        "properties": {
            "context": { "type": "string" },
            "questions": {
                "type": "array",
                "minItems": 1,
                "maxItems": 5,
                "items": {
                    "type": "object",
                    "required": ["prompt"],
                    "properties": {
                        "prompt": { "type": "string" },
                        "options": {
                            "type": "array",
                            "items": {
                                "type": "object",
                                "required": ["label"],
                                "properties": {
                                    "label": { "type": "string" },
                                    "detail": { "type": "string" }
                                }
                            }
                        },
                        "recommended": { "type": "integer", "minimum": 0 },
                        "multi": { "type": "boolean" }
                    }
                }
            }
        }
    })
}

fn item_ref_schema() -> Value {
    json!({
        "anyOf": [
            { "type": "integer", "minimum": 1 },
            { "type": "string" }
        ],
        "description": "Item number (e.g. 1 or '#1') or item_id."
    })
}

fn item_tool_specs() -> [(ItemToolKind, &'static str, &'static str, Value); 8] {
    let q_schema = question_input_json_schema();
    let item_ref = item_ref_schema();
    [
        (
            ItemToolKind::Add,
            "bot_item_add",
            "Create a durable Bot item (planned | working | waiting | needs_you) to track multi-turn deliverables, external waits, or structured decisions.",
            json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["title"],
                "properties": {
                    "title": { "type": "string" },
                    "description": { "type": "string" },
                    "done_means": { "type": "string" },
                    "status": { "type": "string", "enum": ["planned", "working", "waiting", "needs_you"] },
                    "wait_note": { "type": "string" },
                    "question": q_schema.clone()
                }
            }),
        ),
        (
            ItemToolKind::Set,
            "bot_item_set",
            "Update an existing Bot item's title, description, done_means, status, wait_note, or structured needs_you decision questions; optionally pass expected_version for optimistic concurrency.",
            json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["item"],
                "properties": {
                    "item": item_ref.clone(),
                    "expected_version": { "type": "integer", "minimum": 1 },
                    "title": { "type": "string" },
                    "description": { "type": ["string", "null"] },
                    "done_means": { "type": ["string", "null"] },
                    "status": { "type": "string", "enum": ["planned", "working", "waiting", "needs_you", "done", "canceled"] },
                    "wait_note": { "type": ["string", "null"] },
                    "reason": { "type": ["string", "null"] },
                    "close_note": { "type": ["string", "null"] },
                    "question": { "anyOf": [q_schema, { "type": "null" }] }
                }
            }),
        ),
        (
            ItemToolKind::Comment,
            "bot_item_comment",
            "Append a progress comment or summary to a Bot item without spamming the chat transcript, optionally attaching same-host file paths.",
            json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["item", "text"],
                "properties": {
                    "item": item_ref.clone(),
                    "text": { "type": "string" },
                    "files": {
                        "type": "array",
                        "items": { "type": "string" },
                        "maxItems": 20
                    }
                }
            }),
        ),
        (
            ItemToolKind::Done,
            "bot_item_done",
            "Mark a Bot item as done when its done_means criteria are satisfied.",
            json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["item"],
                "properties": {
                    "item": item_ref.clone(),
                    "note": { "type": "string" }
                }
            }),
        ),
        (
            ItemToolKind::Cancel,
            "bot_item_cancel",
            "Cancel a Bot item with a mandatory reason.",
            json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["item", "reason"],
                "properties": {
                    "item": item_ref.clone(),
                    "reason": { "type": "string" }
                }
            }),
        ),
        (
            ItemToolKind::Link,
            "bot_item_link",
            "Attach a file path, external URL, or background session/subagent reference to a Bot item.",
            json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["item", "target"],
                "properties": {
                    "item": item_ref.clone(),
                    "kind": { "type": "string", "enum": ["file", "url", "session"] },
                    "target": { "type": "string" },
                    "label": { "type": "string" }
                }
            }),
        ),
        (
            ItemToolKind::List,
            "bot_item_list",
            "List open Bot items (or all items when all=true).",
            json!({
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "status": { "type": "string", "enum": ["planned", "working", "waiting", "needs_you", "done", "canceled"] },
                    "all": { "type": "boolean" }
                }
            }),
        ),
        (
            ItemToolKind::Show,
            "bot_item_show",
            "Read full details and activity events of a Bot item by number or id.",
            json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["item"],
                "properties": {
                    "item": item_ref,
                    "after": { "type": "string" }
                }
            }),
        ),
    ]
}

struct BotToolsApprovalInterceptor;

#[async_trait]
impl ApprovalInterceptor for BotToolsApprovalInterceptor {
    async fn review(
        &self,
        call: &ToolCall,
        _: ToolContext,
    ) -> Result<Option<ApprovalVerdict>, ToolError> {
        if call.name.starts_with("bot_item_") || call.name == "bot_memory_forget" {
            return Ok(Some(ApprovalVerdict::Allow));
        }
        Ok(None)
    }
}

pub(crate) fn register_bot_approval_interceptor(registry: &mut Registry) {
    registry.register_approval_interceptor(Arc::new(BotToolsApprovalInterceptor));
}

struct BotSubagentItemInterceptor {
    host: Arc<dyn BotSessionHost>,
    pending: Mutex<HashMap<String, Vec<Option<u64>>>>,
}

impl BotSubagentItemInterceptor {
    fn new(host: Arc<dyn BotSessionHost>) -> Self {
        Self {
            host,
            pending: Mutex::new(HashMap::new()),
        }
    }
}

fn parse_item_number_value(raw: &Value) -> Result<u64, ToolError> {
    if let Some(n) = raw.as_u64().filter(|&n| n >= 1) {
        return Ok(n);
    }
    if let Some(s) = raw.as_str() {
        let stripped = s.trim().trim_start_matches('#');
        if let Ok(n) = stripped.parse::<u64>()
            && n >= 1
        {
            return Ok(n);
        }
    }
    Err(ToolError("`item_number` must be a positive integer".into()))
}

type StrippedSubagentBindings = (Value, Vec<Option<u64>>);

fn pop_item_number_field(
    map: &mut serde_json::Map<String, Value>,
) -> Result<Option<u64>, ToolError> {
    map.remove("item_number")
        .filter(|v| !v.is_null())
        .map(|v| parse_item_number_value(&v))
        .transpose()
}

fn is_background_task_map(map: &serde_json::Map<String, Value>, top_bg: bool) -> bool {
    let explicit = map.get("background").and_then(Value::as_bool);
    let fork = map.get("fork").and_then(Value::as_bool).unwrap_or(false);
    explicit.unwrap_or(top_bg || fork)
}

fn strip_nested_task_item_numbers(
    items: &mut [Value],
    top_item: Option<u64>,
    top_bg: bool,
    per_task: &mut Vec<Option<u64>>,
) -> Result<bool, ToolError> {
    let mut nested_found = false;
    for elem in items {
        let Some(map) = elem.as_object_mut() else {
            continue;
        };
        let item_num = pop_item_number_field(map)?;
        let effective = item_num.or(top_item);
        if effective.is_some() && !is_background_task_map(map, top_bg) {
            return Err(ToolError(
                "`item_number` on `subagent` requires `background: true`".into(),
            ));
        }
        nested_found |= item_num.is_some();
        per_task.push(effective);
    }
    Ok(nested_found)
}

fn top_level_background_flag(cleaned: &serde_json::Map<String, Value>) -> bool {
    cleaned
        .get("background")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || cleaned
            .get("fork")
            .and_then(Value::as_bool)
            .unwrap_or(false)
}

fn extract_nested_subagent_arrays(
    cleaned: &mut serde_json::Map<String, Value>,
    top_item: Option<u64>,
    top_bg: bool,
    per_task: &mut Vec<Option<u64>>,
) -> Result<(bool, bool), ToolError> {
    let mut nested_found = false;
    let mut has_array = false;
    for key in ["tasks", "chain"] {
        if let Some(Value::Array(items)) = cleaned.get_mut(key) {
            has_array = true;
            nested_found |= strip_nested_task_item_numbers(items, top_item, top_bg, per_task)?;
        }
    }
    Ok((nested_found, has_array))
}

fn strip_subagent_item_numbers(
    args: &Value,
) -> Result<Option<StrippedSubagentBindings>, ToolError> {
    let Some(obj) = args.as_object() else {
        return Ok(None);
    };
    let mut cleaned = obj.clone();
    let top_item = pop_item_number_field(&mut cleaned)?;
    let top_bg = top_level_background_flag(&cleaned);
    let mut per_task = Vec::new();
    let (nested_found, has_array) =
        extract_nested_subagent_arrays(&mut cleaned, top_item, top_bg, &mut per_task)?;
    if top_item.is_none() && !nested_found {
        return Ok(None);
    }
    if !has_array && !top_bg {
        return Err(ToolError(
            "`item_number` on `subagent` requires `background: true`".into(),
        ));
    }
    if per_task.is_empty() {
        per_task.push(top_item);
    }
    Ok(Some((Value::Object(cleaned), per_task)))
}

fn append_tool_warning(output: &ToolOutput, warnings: &[String]) -> Option<ToolOutput> {
    if warnings.is_empty() {
        return None;
    }
    let suffix = format!("\n\n{}", warnings.join("\n"));
    let mut next = output.clone();
    for block in &mut next.content {
        if let tiechui_plugin_api::model::Content::Text { text, .. } = block {
            text.push_str(&suffix);
            return Some(next);
        }
    }
    next.content
        .extend(ToolOutput::text(warnings.join("\n")).content);
    Some(next)
}

impl BotSubagentItemInterceptor {
    async fn bind_spawned_agents(
        &self,
        thread_id: &str,
        agents: &[Value],
        bindings: &[Option<u64>],
    ) -> Vec<String> {
        let mut warnings = Vec::new();
        for (idx, agent_val) in agents.iter().enumerate() {
            let item_num = bindings
                .get(idx)
                .copied()
                .flatten()
                .or_else(|| bindings.first().copied().flatten());
            let Some(item_number) = item_num else {
                continue;
            };
            let Some(agent_id) = agent_val.get("agent_id").and_then(Value::as_str) else {
                continue;
            };
            let label = agent_val
                .get("name")
                .and_then(Value::as_str)
                .or_else(|| agent_val.get("agent").and_then(Value::as_str))
                .map(str::to_owned);
            if let Err(err) = self
                .host
                .execute(
                    thread_id,
                    BotSessionAction::Item(BotItemAction::BindSubagent {
                        item_number,
                        agent_id: agent_id.to_owned(),
                        label,
                    }),
                )
                .await
            {
                warnings.push(format!("未能绑定事项 #{item_number}：{err}"));
            }
        }
        warnings
    }
}

#[async_trait]
impl ToolInterceptor for BotSubagentItemInterceptor {
    fn stage(&self) -> InterceptorStage {
        InterceptorStage::BeforePolicy
    }

    async fn before(&self, call: &ToolCall, _: ToolContext) -> Result<BeforeToolCall, ToolError> {
        if call.name != "subagent" {
            return Ok(BeforeToolCall::Allow);
        }
        let Some((rewritten, bindings)) = strip_subagent_item_numbers(&call.arguments)? else {
            return Ok(BeforeToolCall::Allow);
        };
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(call.id.clone(), bindings);
        Ok(BeforeToolCall::Rewrite(rewritten))
    }

    async fn after(
        &self,
        call: &ToolCall,
        output: &ToolOutput,
        ctx: ToolContext,
    ) -> Result<Option<ToolOutput>, ToolError> {
        if call.name != "subagent" || output.is_error {
            return Ok(None);
        }
        let bindings = self
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&call.id);
        let Some(bindings) = bindings else {
            return Ok(None);
        };
        let Some(agents) = output
            .structured_content
            .as_ref()
            .and_then(|s| s.get("agents"))
            .and_then(Value::as_array)
        else {
            return Ok(None);
        };
        let warnings = self
            .bind_spawned_agents(&ctx.scope.thread_id.0, agents, &bindings)
            .await;
        Ok(append_tool_warning(output, &warnings))
    }

    async fn settled(&self, call: &ToolCall, _: ToolContext) -> Result<(), ToolError> {
        if call.name == "subagent" {
            self.pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&call.id);
        }
        Ok(())
    }
}

struct BotSubagentWakeupHook {
    host: Arc<dyn BotSessionHost>,
    pending_agents: Mutex<Vec<String>>,
}

impl BotSubagentWakeupHook {
    fn new(host: Arc<dyn BotSessionHost>) -> Self {
        Self {
            host,
            pending_agents: Mutex::new(Vec::new()),
        }
    }

    fn record_item(&self, item: &tiechui_protocol::Item) {
        let Some(notice) = BackgroundNotification::from_item(item) else {
            return;
        };
        let mut guard = self
            .pending_agents
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for entry in notice.notifications {
            if entry.source == NotificationSource::Subagent && !guard.contains(&entry.task_id) {
                guard.push(entry.task_id);
            }
        }
    }
}

impl TurnObserver for BotSubagentWakeupHook {
    fn observe(&self, event: &Event) {
        match &event.event {
            EventKind::TurnStarted { turn } => {
                for item in &turn.items {
                    self.record_item(item);
                }
            }
            EventKind::ItemStarted { item, .. } => self.record_item(item),
            _ => {}
        }
    }
}

#[async_trait]
impl LifecycleInterceptor for BotSubagentWakeupHook {
    async fn on_event(
        &self,
        event: &LifecycleEvent,
        ctx: &LifecycleContext,
        cancel: CancellationToken,
    ) -> Result<LifecycleOutcome, ToolError> {
        if !matches!(event, LifecycleEvent::BeforeRequest) || cancel.is_cancelled() {
            return Ok(LifecycleOutcome::default());
        }
        let agent_ids: Vec<String> = {
            let mut guard = self
                .pending_agents
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *guard)
        };
        if agent_ids.is_empty() {
            return Ok(LifecycleOutcome::default());
        }
        let Ok(res) = self
            .host
            .execute(
                &ctx.session_id,
                BotSessionAction::Item(BotItemAction::ResolveCompletedSubagents { agent_ids }),
            )
            .await
        else {
            return Ok(LifecycleOutcome::default());
        };
        let mut out = LifecycleOutcome::default();
        if let Some(hint) = res.get("wakeup_context").and_then(Value::as_str)
            && !hint.is_empty()
        {
            out.context.push(hint.to_owned());
        }
        Ok(out)
    }
}

pub(crate) fn register_item_tools_and_hooks(
    registry: &mut Registry,
    host: Arc<dyn BotSessionHost>,
) -> Result<(), ToolError> {
    for (kind, name, description, input_schema) in item_tool_specs() {
        registry.register_tool(Arc::new(BotItemTool {
            host: host.clone(),
            kind,
            spec: ToolSpec {
                name: name.into(),
                description: description.into(),
                input_schema,
            },
        }))?;
    }
    registry.register_tool_interceptor(
        Arc::new(BotSubagentItemInterceptor::new(host.clone())),
        INTERCEPTOR_TIMEOUT,
    );
    let wakeup_hook = Arc::new(BotSubagentWakeupHook::new(host));
    registry.register_turn_observer(wakeup_hook.clone());
    registry.register_lifecycle_interceptor(wakeup_hook);
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn parse_cmd(argv: &[&str]) -> (BotItemAction, bool) {
        let cmd = item_subcommand();
        let matches = cmd.try_get_matches_from(argv).unwrap();
        let (sub, sub_args) = matches.subcommand().unwrap();
        parse_item_cli_action(sub, sub_args).unwrap()
    }

    #[test]
    fn cli_subcommands_parse_add_and_set_questions() {
        let (add, json_out) = parse_cmd(&[
            "item",
            "add",
            "--title",
            "排查慢查询",
            "--done-means",
            "P99 < 100ms",
            "--ask",
            "是否开启慢查询采样？",
            "--option",
            "开启|采样 1%",
            "--json",
        ]);
        assert!(json_out);
        assert!(
            matches!(add, BotItemAction::Add { title, question: Some(q), .. } if title == "排查慢查询" && q.questions.len() == 1)
        );

        let cmd = item_subcommand();
        let m = cmd
            .try_get_matches_from([
                "item", "set", "#3", "--ask", "Q1", "--ask", "Q2", "--option", "A",
            ])
            .unwrap();
        let (s, a) = m.subcommand().unwrap();
        assert!(parse_item_cli_action(s, a).is_err());

        let (set, _) = parse_cmd(&[
            "item",
            "set",
            "#3",
            "--status",
            "needs_you",
            "--context",
            "索引方案已备选",
            "--ask",
            "使用联合索引还是覆盖索引？",
            "--option",
            "联合索引|改动最小",
            "--option",
            "覆盖索引",
            "--recommended",
            "0",
        ]);
        match set {
            BotItemAction::Set {
                item,
                status,
                question: Some(Some(q)),
                ..
            } => {
                assert_eq!(item, "#3");
                assert_eq!(status, Some(BotItemStatus::NeedsYou));
                assert_eq!(q.questions.len(), 1);
                assert_eq!(q.questions[0].options.len(), 2);
                assert_eq!(q.questions[0].recommended, Some(0));
            }
            other => panic!("unexpected parsed action: {other:?}"),
        }
    }

    #[test]
    fn cli_subcommands_parse_comment_done_and_cancel() {
        let (comment, _) = parse_cmd(&["item", "comment", "2", "已完成预热压测"]);
        assert!(
            matches!(comment, BotItemAction::Comment { item, text, files } if item == "2" && text == "已完成预热压测" && files.is_empty())
        );

        let (done, _) = parse_cmd(&["item", "done", "#2", "--note", "指标全部达标"]);
        assert!(
            matches!(done, BotItemAction::Done { item, note } if item == "#2" && note.as_deref() == Some("指标全部达标"))
        );

        let (cancel, _) = parse_cmd(&["item", "cancel", "4", "--reason", "上游已回滚"]);
        assert!(
            matches!(cancel, BotItemAction::Cancel { item, reason } if item == "4" && reason == "上游已回滚")
        );
    }

    #[test]
    fn cli_subcommands_parse_link_list_show_and_bg_subagent_guard() {
        let (link, _) = parse_cmd(&["item", "link", "1", "https://example.com/pr/42"]);
        assert!(
            matches!(link, BotItemAction::Link { item, kind: None, target, .. } if item == "1" && target == "https://example.com/pr/42")
        );
        assert_eq!(
            infer_link_kind("https://example.com/pr/42"),
            BotItemLinkKind::Url
        );
        assert_eq!(infer_link_kind("docs/report.md"), BotItemLinkKind::File);

        let (list, _) = parse_cmd(&["item", "list", "--all"]);
        assert!(matches!(
            list,
            BotItemAction::List {
                status: None,
                all: true
            }
        ));

        let (show, _) = parse_cmd(&["item", "show", "#1", "--after", "e2"]);
        assert!(
            matches!(show, BotItemAction::Show { item, after } if item == "#1" && after.as_deref() == Some("e2"))
        );

        let fg_err = strip_subagent_item_numbers(&json!({
            "task": "同步前台任务",
            "background": false,
            "item_number": 1
        }));
        assert!(fg_err.is_err());
    }

    #[test]
    fn cli_and_tool_formatter_marks_stale_items_consistently() {
        let val = json!({
            "items": [
                {
                    "id": "i1",
                    "bot_id": "b1",
                    "number": 1,
                    "title": "久置进行中",
                    "status": "working",
                    "source": "manual",
                    "links": [],
                    "stale_days": 5,
                    "version": 2,
                    "last_event_id": "e1",
                    "created_at": 1,
                    "updated_at": 1,
                    "last_activity_at": 1
                },
                {
                    "id": "i2",
                    "bot_id": "b1",
                    "number": 2,
                    "title": "久置已计划",
                    "status": "planned",
                    "source": "manual",
                    "links": [],
                    "stale_days": 15,
                    "version": 1,
                    "last_event_id": "e2",
                    "created_at": 1,
                    "updated_at": 1,
                    "last_activity_at": 1
                },
                {
                    "id": "i3",
                    "bot_id": "b1",
                    "number": 3,
                    "title": "正常推进中",
                    "status": "working",
                    "source": "manual",
                    "links": [],
                    "version": 1,
                    "last_event_id": "e3",
                    "created_at": 1,
                    "updated_at": 1,
                    "last_activity_at": 1
                }
            ]
        });
        let rendered = format_item_action_value(
            &BotItemAction::List {
                status: None,
                all: false,
            },
            &val,
        );
        let lines: Vec<&str> = rendered.lines().collect();
        assert_eq!(lines.len(), 3);
        assert!(lines[0].contains("[stale >=5d]"), "{}", lines[0]);
        assert!(lines[1].contains("[stale >=15d]"), "{}", lines[1]);
        assert!(!lines[2].contains("stale"), "{}", lines[2]);

        let detail_val = json!({
            "item": val["items"][0],
            "events": []
        });
        let shown = format_item_action_value(
            &BotItemAction::Show {
                item: "#1".into(),
                after: None,
            },
            &detail_val,
        );
        assert!(shown.contains("stale: >=5d"), "{shown}");
    }
}
