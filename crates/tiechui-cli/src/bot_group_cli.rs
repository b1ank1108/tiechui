use super::{BotSessionAction, ToolKind, json_flag, required_arg};
use clap::{Arg, ArgGroup, ArgMatches, Command};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tiechui_plugin_api::ToolError;
use tiechui_protocol::app::{BotGroupHistoryQuery, BotGroupIntent};

const INTENTS: [&str; 4] = ["ask", "handoff", "done", "blocked"];

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RoomPost {
    pub text: String,
    #[serde(default)]
    pub refs: Vec<u64>,
    pub intent: Option<BotGroupIntent>,
    pub to: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "group_op", rename_all = "snake_case")]
pub(crate) enum GroupAction {
    Post(RoomPost),
    Read(BotGroupHistoryQuery),
}

fn sequences(name: &'static str) -> Arg {
    Arg::new(name)
        .long(name)
        .value_parser(clap::value_parser!(u64))
        .value_delimiter(',')
        .value_name("N,...")
}

pub(super) fn command() -> Command {
    Command::new("group")
        .about("在群聊成员回合中发帖或读取消息")
        .subcommand_required(true)
        .subcommand(
            Command::new("post")
                .about("向当前房间发帖，提问和交办用 --to 指定成员，回报用 --refs 引用请求")
                .arg(Arg::new("text").required(true))
                .arg(sequences("refs"))
                .arg(Arg::new("intent").long("intent").value_parser(INTENTS))
                .arg(Arg::new("to").long("to"))
                .arg(json_flag()),
        )
        .subcommand(
            Command::new("read")
                .about("按序号、因果链或起点读取本房间的消息和发言")
                .arg(sequences("seqs"))
                .arg(
                    Arg::new("ancestors-of")
                        .long("ancestors-of")
                        .value_parser(clap::value_parser!(u64)),
                )
                .arg(
                    Arg::new("since")
                        .long("since")
                        .value_parser(clap::value_parser!(u64)),
                )
                .group(
                    ArgGroup::new("query")
                        .args(["seqs", "ancestors-of", "since"])
                        .required(true),
                )
                .arg(json_flag()),
        )
}

pub(super) fn parse(args: &ArgMatches) -> Result<(BotSessionAction, bool), String> {
    let (sub, args) = args.subcommand().ok_or("missing bot group subcommand")?;
    let action = match sub {
        "post" => GroupAction::Post(RoomPost {
            text: required_arg(args, "text")?,
            refs: args
                .get_many::<u64>("refs")
                .into_iter()
                .flatten()
                .copied()
                .collect(),
            intent: serde_json::from_value(json!(args.get_one::<String>("intent")))
                .map_err(|e| e.to_string())?,
            to: args.get_one::<String>("to").cloned(),
        }),
        "read" => GroupAction::Read(if let Some(seqs) = args.get_many::<u64>("seqs") {
            BotGroupHistoryQuery::Seqs {
                seqs: seqs.copied().collect(),
            }
        } else if let Some(&ancestors_of) = args.get_one::<u64>("ancestors-of") {
            BotGroupHistoryQuery::AncestorsOf { ancestors_of }
        } else {
            BotGroupHistoryQuery::Since {
                since: *args.get_one::<u64>("since").ok_or("missing query")?,
            }
        }),
        _ => return Err(format!("unknown bot group command {sub}")),
    };
    Ok((BotSessionAction::Group(action), args.get_flag("json")))
}

pub(crate) fn tool_action(kind: ToolKind, args: &Value) -> Result<BotSessionAction, ToolError> {
    let action = match kind {
        ToolKind::RoomPost => GroupAction::Post(
            serde_json::from_value(args.clone()).map_err(|e| ToolError(e.to_string()))?,
        ),
        ToolKind::RoomRead => {
            GroupAction::Read(serde_json::from_value(args.clone()).map_err(|_| {
                ToolError("room_read 只能指定 seqs、ancestors_of、since 之一".into())
            })?)
        }
        _ => return Err(ToolError("unsupported group action".into())),
    };
    Ok(BotSessionAction::Group(action))
}

pub(crate) fn specs() -> [(ToolKind, &'static str, &'static str, Value); 2] {
    let seq = json!({"type":"integer","minimum":1});
    [
        (
            ToolKind::RoomPost,
            "room_post",
            "在本房间发帖。ask 提问、handoff 交办须用 to 指定其他成员。done 完成、blocked 受阻须用 refs 引用交给你的请求，结果会汇总后送回。",
            json!({
                "type":"object","properties":{
                    "text":{"type":"string","minLength":1},
                    "refs":{"type":"array","items":seq},
                    "intent":{"type":"string","enum":INTENTS},
                    "to":{"type":"string","description":"同房间其他成员的名字或 Bot ID"}
                },"required":["text"],"additionalProperties":false
            }),
        ),
        (
            ToolKind::RoomRead,
            "room_read",
            "只读本房间的消息与发言。可按序号列表、指定消息的因果链或某序号之后的消息读取，参数三选一。",
            json!({
                "type":"object","properties":{
                    "seqs":{"type":"array","items":seq,"minItems":1},
                    "ancestors_of":seq,
                    "since":{"type":"integer","minimum":0}
                },"minProperties":1,"maxProperties":1,"additionalProperties":false
            }),
        ),
    ]
}
