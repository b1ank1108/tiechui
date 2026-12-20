use super::{BotSessionAction, ToolKind, json_flag, required_arg};
use clap::{Arg, ArgAction, ArgGroup, ArgMatches, Command};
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
#[serde(untagged, deny_unknown_fields)]
pub(crate) enum RoomSeat {
    Fork {
        from: String,
        brief: String,
    },
    Batch {
        from: String,
        briefs: Vec<String>,
    },
    Cold {
        name: String,
        brief: String,
        runtime: Option<String>,
        model: Option<String>,
        permission_mode: Option<String>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "group_op", rename_all = "snake_case")]
pub(crate) enum GroupAction {
    Post(RoomPost),
    Read(BotGroupHistoryQuery),
    Seat(RoomSeat),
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
        .about("在群聊成员回合中发帖、读取消息或开席交办任务")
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
        .subcommand(
            Command::new("seat")
                .about("用 --from 分叉本房间的席位，重复 --brief 批量分叉，或用 --name 冷启动")
                .arg(Arg::new("from").long("from").value_name("成员名或席位ID"))
                .arg(Arg::new("name").long("name"))
                .group(
                    ArgGroup::new("source")
                        .args(["from", "name"])
                        .required(true),
                )
                .arg(
                    Arg::new("brief")
                        .long("brief")
                        .required(true)
                        .action(ArgAction::Append),
                )
                .arg(Arg::new("runtime").long("runtime").requires("name"))
                .arg(Arg::new("model").long("model").requires("name"))
                .arg(
                    Arg::new("permission-mode")
                        .long("permission-mode")
                        .requires("name"),
                )
                .arg(json_flag()),
        )
}

fn parse_seat(args: &ArgMatches) -> Result<RoomSeat, String> {
    let briefs = args.get_many::<String>("brief").ok_or("missing brief")?;
    if let Some(from) = args.get_one::<String>("from").cloned() {
        return Ok(if briefs.len() == 1 {
            RoomSeat::Fork {
                from,
                brief: required_arg(args, "brief")?,
            }
        } else {
            RoomSeat::Batch {
                from,
                briefs: briefs.cloned().collect(),
            }
        });
    }
    if briefs.len() != 1 {
        return Err("冷启动只能指定一条 --brief".into());
    }
    Ok(RoomSeat::Cold {
        name: required_arg(args, "name")?,
        brief: required_arg(args, "brief")?,
        runtime: args.get_one::<String>("runtime").cloned(),
        model: args.get_one::<String>("model").cloned(),
        permission_mode: args.get_one::<String>("permission-mode").cloned(),
    })
}

fn parse_post(args: &ArgMatches) -> Result<RoomPost, String> {
    Ok(RoomPost {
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
    })
}

fn parse_read(args: &ArgMatches) -> Result<BotGroupHistoryQuery, String> {
    if let Some(seqs) = args.get_many::<u64>("seqs") {
        Ok(BotGroupHistoryQuery::Seqs {
            seqs: seqs.copied().collect(),
        })
    } else if let Some(&ancestors_of) = args.get_one::<u64>("ancestors-of") {
        Ok(BotGroupHistoryQuery::AncestorsOf { ancestors_of })
    } else {
        Ok(BotGroupHistoryQuery::Since {
            since: *args.get_one::<u64>("since").ok_or("missing query")?,
        })
    }
}

pub(super) fn parse(args: &ArgMatches) -> Result<(BotSessionAction, bool), String> {
    let (sub, args) = args.subcommand().ok_or("missing bot group subcommand")?;
    let action = match sub {
        "post" => GroupAction::Post(parse_post(args)?),
        "read" => GroupAction::Read(parse_read(args)?),
        "seat" => GroupAction::Seat(parse_seat(args)?),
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
        ToolKind::RoomSeat => {
            GroupAction::Seat(serde_json::from_value(args.clone()).map_err(|_| {
                ToolError("room_seat 需要 from 和 brief 或 briefs，冷启动用 name 和 brief".into())
            })?)
        }
        _ => return Err(ToolError("unsupported group action".into())),
    };
    Ok(BotSessionAction::Group(action))
}

pub(crate) fn specs() -> [(ToolKind, &'static str, &'static str, Value); 3] {
    let seq = json!({"type":"integer","minimum":1});
    let brief = json!({"type":"string","minLength":1});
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
                    "to":{"type":"string","description":"同房间其他成员的名字或席位 ID"}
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
        (
            ToolKind::RoomSeat,
            "room_seat",
            "在本房间开派生席并交办任务。用 from 和 brief 分叉一席，from 和 briefs 批量分叉，或用 name 和 brief 冷启动一席。分叉自己在本回合结束后执行。仅冷启动可指定运行配置。",
            json!({
                "type":"object","properties":{
                    "from":{"type":"string","description":"本房间的成员名或席位 ID"},
                    "brief":brief,
                    "briefs":{"type":"array","items":brief,"minItems":1},
                    "name":{"type":"string","minLength":1},
                    "runtime":{"type":"string"},
                    "model":{"type":"string"},
                    "permission_mode":{"type":"string"}
                },"oneOf":[
                    {"required":["from","brief"],"maxProperties":2},
                    {"required":["from","briefs"],"maxProperties":2},
                    {"required":["name","brief"],"not":{"anyOf":[{"required":["from"]},{"required":["briefs"]}]}}
                ],"additionalProperties":false
            }),
        ),
    ]
}
