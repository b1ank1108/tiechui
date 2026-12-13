use super::{BotSessionAction, ToolKind, json_flag, required_arg, str_field};
use clap::{Arg, ArgMatches, Command};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tiechui_plugin_api::ToolError;
use tiechui_protocol::app::BotGroupPeerRequestKind;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ReportStatus {
    #[default]
    Done,
    Blocked,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "group_op", rename_all = "snake_case")]
pub(crate) enum GroupAction {
    Request {
        kind: BotGroupPeerRequestKind,
        to: String,
        text: String,
    },
    Report {
        request_id: String,
        #[serde(default)]
        status: ReportStatus,
        result: String,
    },
}

pub(super) fn command() -> Command {
    let request = |name: &'static str, field: &'static str| {
        Command::new(name)
            .arg(Arg::new("to").required(true))
            .arg(Arg::new(field).required(true))
            .arg(json_flag())
    };
    Command::new("group")
        .about("在群聊成员回合中提问、交办或回报")
        .subcommand_required(true)
        .subcommand(request("ask", "question").about("向同房间成员提问"))
        .subcommand(request("handoff", "task").about("向同房间成员交办任务"))
        .subcommand(
            Command::new("report")
                .about("回报请求结果或受阻原因")
                .arg(Arg::new("request_id").required(true))
                .arg(
                    Arg::new("status")
                        .long("status")
                        .value_parser(["done", "blocked"])
                        .default_value("done"),
                )
                .arg(Arg::new("result").required(true))
                .arg(json_flag()),
        )
}

pub(super) fn parse(args: &ArgMatches) -> Result<(BotSessionAction, bool), String> {
    let (sub, args) = args.subcommand().ok_or("missing bot group subcommand")?;
    let action = match sub {
        "ask" | "handoff" => {
            let (kind, field) = if sub == "ask" {
                (BotGroupPeerRequestKind::Ask, "question")
            } else {
                (BotGroupPeerRequestKind::Handoff, "task")
            };
            GroupAction::Request {
                kind,
                to: required_arg(args, "to")?,
                text: required_arg(args, field)?,
            }
        }
        "report" => GroupAction::Report {
            request_id: required_arg(args, "request_id")?,
            status: if required_arg(args, "status")? == "blocked" {
                ReportStatus::Blocked
            } else {
                ReportStatus::Done
            },
            result: required_arg(args, "result")?,
        },
        _ => return Err(format!("unknown bot group command {sub}")),
    };
    Ok((BotSessionAction::Group(action), args.get_flag("json")))
}

pub(super) fn tool_action(kind: ToolKind, args: &Value) -> Result<BotSessionAction, ToolError> {
    let action = match kind {
        ToolKind::GroupAsk => GroupAction::Request {
            kind: BotGroupPeerRequestKind::Ask,
            to: str_field(args, "to")?,
            text: str_field(args, "question")?,
        },
        ToolKind::GroupHandoff => GroupAction::Request {
            kind: BotGroupPeerRequestKind::Handoff,
            to: str_field(args, "to")?,
            text: str_field(args, "task")?,
        },
        ToolKind::GroupReport => GroupAction::Report {
            request_id: str_field(args, "request_id")?,
            status: args
                .get("status")
                .map(|v| serde_json::from_value(v.clone()))
                .transpose()
                .map_err(|e| ToolError(e.to_string()))?
                .unwrap_or_default(),
            result: str_field(args, "result")?,
        },
        _ => return Err(ToolError("unsupported group action".into())),
    };
    Ok(BotSessionAction::Group(action))
}

pub(super) fn specs() -> [(ToolKind, &'static str, &'static str, Value); 3] {
    let request = |field: &str| {
        json!({
            "type":"object","properties":{
                "to":{"type":"string","description":"同房间的其他成员名或 Bot ID"},
                (field):{"type":"string"}
            },"required":["to",field],"additionalProperties":false
        })
    };
    [
        (
            ToolKind::GroupAsk,
            "bot_group_ask",
            "向同房间的另一名成员提问，回答将汇总后送回。",
            request("question"),
        ),
        (
            ToolKind::GroupHandoff,
            "bot_group_handoff",
            "把任务交给同房间的另一名成员，结果将汇总后送回。",
            request("task"),
        ),
        (
            ToolKind::GroupReport,
            "bot_group_report",
            "回报交给你的群聊请求。默认完成，受阻时用 blocked 并说明原因。",
            json!({
                "type":"object","properties":{
                    "request_id":{"type":"string"},
                    "status":{"type":"string","enum":["done","blocked"],"default":"done"},
                    "result":{"type":"string"}
                },"required":["request_id","result"],"additionalProperties":false
            }),
        ),
    ]
}
