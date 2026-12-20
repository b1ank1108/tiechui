use std::io::Write;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use clap::{Arg, ArgAction, ArgMatches, Command};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tiechui_plugin_api::{
    ApprovalInterceptor, ApprovalVerdict, BeforeToolCall, Concurrency, InterceptorStage,
    LifecycleContext, LifecycleEvent, LifecycleInterceptor, LifecycleOutcome, Registry, Tool,
    ToolContext, ToolError, ToolInterceptor, ToolOutput, async_trait,
    model::{ToolCall, ToolSpec},
};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio_util::sync::CancellationToken;

#[path = "bot_group_cli.rs"]
pub(crate) mod group_cli;
#[path = "bot_worktree_cli.rs"]
mod worktree_cli;
pub(crate) use group_cli::GroupAction;

pub(crate) const BOT_CREDENTIAL_VERSION: u32 = 1;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_RESPONSE_BYTES: u64 = 16 << 20;
const INTERCEPTOR_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct BotSessionCredential {
    pub version: u32,
    pub endpoint: String,
    pub token: String,
    pub session_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bot_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub(crate) enum BotSessionAction {
    List,
    Read {
        session_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<usize>,
    },
    Send {
        session_id: String,
        message: String,
    },
    Stop {
        session_id: String,
    },
    Group(GroupAction),
    WorktreeStart(tiechui_protocol::BotWorktreeStartParams),
    WorktreeList(tiechui_protocol::BotWorktreeListParams),
    WorktreeSend(tiechui_protocol::BotWorktreeSendParams),
    WorktreeStop(tiechui_protocol::BotWorktreeStopParams),
    WorktreeApprove(tiechui_protocol::BotWorktreeApproveParams),
    MemoryForget {
        fact: String,
    },
    TakeContextUpdate,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct BotLoopbackRequest {
    pub token: String,
    pub action: BotSessionAction,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct BotLoopbackResponse {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct BotSessionListResult {
    pub sessions: Vec<BotSessionListItem>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct BotSessionListItem {
    pub session_id: String,
    pub title: String,
    pub cwd: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot_id: Option<String>,
    pub runtime: String,
    pub state: String,
    pub modified: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_user: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_assistant: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub in_flight_tools: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct BotSessionReadResult {
    pub session_id: String,
    pub title: String,
    pub cwd: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot_id: Option<String>,
    pub runtime: String,
    pub state: String,
    pub total_turns: usize,
    pub turns: Vec<BotSessionTurnView>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub in_flight_tools: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct BotSessionTurnView {
    pub turn_id: String,
    pub status: String,
    pub steps: Vec<BotSessionStepView>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct BotSessionStepView {
    pub kind: String,
    pub summary: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct BotSessionSendResult {
    pub session_id: String,
    pub delivery: String,
    pub submission_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct BotSessionStopResult {
    pub session_id: String,
    pub turn_id: String,
    pub submission_id: String,
}

pub(crate) trait BotCredentialHandle: Send + Sync {
    fn revoke(&self);
}

pub(crate) struct BotSessionBinding {
    pub file_path: PathBuf,
    pub is_bot: bool,
    pub allow_worktree: bool,
    pub lease: Arc<dyn BotCredentialHandle>,
}

#[async_trait]
pub(crate) trait BotSessionHost: Send + Sync {
    fn issue_session_file(
        &self,
        session_id: &str,
        cwd: &Path,
    ) -> Result<Option<BotSessionBinding>, String>;

    async fn execute(
        &self,
        caller_session_id: &str,
        action: BotSessionAction,
    ) -> Result<Value, String>;
}

#[derive(Clone)]
pub(crate) struct BotHostRef(pub Arc<dyn BotSessionHost>);

impl std::fmt::Debug for BotHostRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("BotHostRef(..)")
    }
}

fn json_flag() -> Arg {
    Arg::new("json").long("json").action(ArgAction::SetTrue)
}

pub(crate) fn command() -> Command {
    let session_cmd = Command::new("session")
        .about("Inspect and intervene in same-host sessions from an active Bot session")
        .subcommand_required(true)
        .subcommand(Command::new("list").arg(json_flag()))
        .subcommand(
            Command::new("read")
                .arg(Arg::new("session_id").required(true))
                .arg(
                    Arg::new("limit")
                        .long("limit")
                        .value_parser(clap::value_parser!(usize)),
                )
                .arg(json_flag()),
        )
        .subcommand(
            Command::new("send")
                .arg(Arg::new("session_id").required(true))
                .arg(Arg::new("message").required(true).allow_hyphen_values(true))
                .arg(json_flag()),
        )
        .subcommand(
            Command::new("stop")
                .arg(Arg::new("session_id").required(true))
                .arg(json_flag()),
        );
    let memory_cmd = Command::new("memory")
        .about("Manage durable Bot MEMORY.md entries")
        .subcommand_required(true)
        .subcommand(
            Command::new("forget")
                .about("Explicitly remove a fact line from MEMORY.md")
                .arg(Arg::new("fact").long("fact").allow_hyphen_values(true))
                .arg(Arg::new("positional_fact").allow_hyphen_values(false))
                .arg(json_flag()),
        );
    Command::new("bot")
        .about("Bot session autonomy commands")
        .subcommand_required(true)
        .subcommand(session_cmd)
        .subcommand(memory_cmd)
        .subcommand(group_cli::command())
        .subcommand(worktree_cli::worktree_subcommand())
}

pub(crate) async fn run_cli(name: &str, args: &ArgMatches) -> i32 {
    if let Err(error) = run(args).await {
        eprintln!("{name}: {error}");
        return 2;
    }
    0
}

pub(crate) async fn run(args: &ArgMatches) -> Result<(), String> {
    let (action, json_out) = match args.subcommand() {
        Some(("session", sess_args)) => {
            let Some((sub, sub_args)) = sess_args.subcommand() else {
                return Err("missing bot session subcommand".into());
            };
            parse_cli_action(sub, sub_args)?
        }
        Some(("group", group_args)) => group_cli::parse(group_args)?,
        Some(("worktree", wt_args)) => {
            let Some((sub, sub_args)) = wt_args.subcommand() else {
                return Err("missing bot worktree subcommand".into());
            };
            worktree_cli::parse_worktree_cli_action(sub, sub_args)?
        }
        Some(("memory", mem_args)) => {
            let Some((sub, sub_args)) = mem_args.subcommand() else {
                return Err("missing bot memory subcommand".into());
            };
            parse_memory_cli_action(sub, sub_args)?
        }
        _ => return Err("missing bot subcommand".into()),
    };
    let cred = load_credential_from_env()?;
    let result = call_loopback(&cred, &action).await?;
    let rendered = render_cli_output(&action, &result, json_out)?;
    write_stdout_line(&rendered)
}

fn required_arg(args: &ArgMatches, name: &str) -> Result<String, String> {
    args.get_one::<String>(name)
        .cloned()
        .ok_or_else(|| format!("missing {name}"))
}

fn parse_cli_action(sub: &str, args: &ArgMatches) -> Result<(BotSessionAction, bool), String> {
    let json_out = args.get_flag("json");
    let action = match sub {
        "list" => BotSessionAction::List,
        "read" => BotSessionAction::Read {
            session_id: required_arg(args, "session_id")?,
            limit: args.get_one::<usize>("limit").copied(),
        },
        "send" => BotSessionAction::Send {
            session_id: required_arg(args, "session_id")?,
            message: required_arg(args, "message")?,
        },
        "stop" => BotSessionAction::Stop {
            session_id: required_arg(args, "session_id")?,
        },
        other => return Err(format!("unknown bot session command {other}")),
    };
    Ok((action, json_out))
}

fn parse_memory_cli_action(
    sub: &str,
    args: &ArgMatches,
) -> Result<(BotSessionAction, bool), String> {
    let json_out = args.get_flag("json");
    match sub {
        "forget" => {
            let fact = args
                .get_one::<String>("fact")
                .or_else(|| args.get_one::<String>("positional_fact"))
                .cloned()
                .ok_or_else(|| "missing --fact".to_owned())?;
            Ok((BotSessionAction::MemoryForget { fact }, json_out))
        }
        other => Err(format!("unknown bot memory command {other}")),
    }
}

fn load_credential_from_env() -> Result<BotSessionCredential, String> {
    let raw = std::env::var(tiechui_runtime::BOT_SESSION_FILE_ENV)
        .ok()
        .filter(|v| !v.trim().is_empty())
        .ok_or_else(|| {
            format!(
                "{} is not set; `chui bot session` is only available inside an active Bot session",
                tiechui_runtime::BOT_SESSION_FILE_ENV
            )
        })?;
    let path = Path::new(&raw);
    verify_credential_file(path)?;
    let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let cred: BotSessionCredential = serde_json::from_str(&text)
        .map_err(|e| format!("{}: invalid bot session credential: {e}", path.display()))?;
    validate_credential(cred)
}

fn verify_credential_file(path: &Path) -> Result<(), String> {
    let meta = std::fs::symlink_metadata(path).map_err(|e| format!("{}: {e}", path.display()))?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(format!(
            "{}: expected a regular credential file",
            path.display()
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o077 != 0 {
            return Err(format!(
                "{}: insecure credential permissions (expected 0600)",
                path.display()
            ));
        }
    }
    Ok(())
}

fn validate_credential(cred: BotSessionCredential) -> Result<BotSessionCredential, String> {
    if cred.version != BOT_CREDENTIAL_VERSION || cred.token.trim().is_empty() {
        return Err("invalid or unsupported bot session credential".into());
    }
    let addr: SocketAddr = cred
        .endpoint
        .parse()
        .map_err(|e| format!("invalid bot loopback endpoint {}: {e}", cred.endpoint))?;
    if !addr.ip().is_loopback() {
        return Err(format!(
            "refusing non-loopback bot endpoint {}",
            cred.endpoint
        ));
    }
    Ok(cred)
}

async fn call_loopback(
    cred: &BotSessionCredential,
    action: &BotSessionAction,
) -> Result<Value, String> {
    let addr: SocketAddr = cred
        .endpoint
        .parse()
        .map_err(|e| format!("invalid endpoint: {e}"))?;
    let stream = tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(addr))
        .await
        .map_err(|_| "timed out connecting to chui app-server bot endpoint".to_owned())?
        .map_err(|e| format!("failed to connect to chui app-server bot endpoint: {e}"))?;
    exchange_loopback(stream, cred, action).await
}

async fn exchange_loopback(
    stream: TcpStream,
    cred: &BotSessionCredential,
    action: &BotSessionAction,
) -> Result<Value, String> {
    let req = BotLoopbackRequest {
        token: cred.token.clone(),
        action: action.clone(),
    };
    let mut payload = serde_json::to_string(&req).map_err(|e| e.to_string())?;
    payload.push('\n');
    tokio::time::timeout(REQUEST_TIMEOUT, async move {
        let (read_half, mut write_half) = stream.into_split();
        write_half
            .write_all(payload.as_bytes())
            .await
            .map_err(|e| e.to_string())?;
        write_half.flush().await.map_err(|e| e.to_string())?;
        read_loopback_reply(read_half).await
    })
    .await
    .map_err(|_| "bot session request timed out".to_owned())?
}

async fn read_loopback_reply(read_half: tokio::net::tcp::OwnedReadHalf) -> Result<Value, String> {
    let mut reader = BufReader::new(read_half).take(MAX_RESPONSE_BYTES);
    let mut line = String::new();
    let n = reader
        .read_line(&mut line)
        .await
        .map_err(|e| e.to_string())?;
    if n == 0 {
        return Err("chui app-server closed bot connection without replying".into());
    }
    let resp: BotLoopbackResponse =
        serde_json::from_str(&line).map_err(|e| format!("invalid bot response: {e}"))?;
    if !resp.ok {
        return Err(resp
            .error
            .unwrap_or_else(|| "bot session request rejected".into()));
    }
    Ok(resp.result.unwrap_or(Value::Null))
}

fn render_cli_output(
    action: &BotSessionAction,
    value: &Value,
    json_out: bool,
) -> Result<String, String> {
    if json_out {
        serde_json::to_string_pretty(value).map_err(|e| e.to_string())
    } else {
        Ok(format_action_value(action, value))
    }
}

fn write_stdout_line(text: &str) -> Result<(), String> {
    let mut stdout = std::io::stdout().lock();
    writeln!(stdout, "{text}").map_err(|e| e.to_string())
}

pub(crate) fn format_action_value(action: &BotSessionAction, value: &Value) -> String {
    match action {
        BotSessionAction::List => format_list_value(value),
        BotSessionAction::Read { .. } => format_read_value(value),
        BotSessionAction::Send { .. } => format_send_value(value),
        BotSessionAction::Stop { .. } => format_stop_value(value),
        BotSessionAction::WorktreeStart(_) => worktree_cli::format_worktree_start(value),
        BotSessionAction::WorktreeList(_) => worktree_cli::format_worktree_list(value),
        BotSessionAction::WorktreeSend(_) => worktree_cli::format_worktree_send(value),
        BotSessionAction::WorktreeStop(_) => worktree_cli::format_worktree_stop(value),
        BotSessionAction::WorktreeApprove(_) => worktree_cli::format_worktree_approve(value),
        BotSessionAction::MemoryForget { .. } => format_memory_forget_value(value),
        BotSessionAction::Group(GroupAction::Read(_)) => {
            value["history"].as_str().unwrap_or_default().to_owned()
        }
        BotSessionAction::Group(_) | BotSessionAction::TakeContextUpdate => value.to_string(),
    }
}

fn format_memory_forget_value(value: &Value) -> String {
    let removed = value
        .get("removed")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_str).collect::<Vec<_>>())
        .unwrap_or_default();
    let remaining = value
        .get("remaining_facts")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    if removed.is_empty() {
        format!("未在 MEMORY.md 中找到匹配的记忆事实（当前剩余 {remaining} 条）。")
    } else {
        format!(
            "已从 MEMORY.md 显式遗忘 {} 条事实（剩余 {remaining} 条）：\n{}",
            removed.len(),
            removed
                .iter()
                .map(|line| format!("- {line}"))
                .collect::<Vec<_>>()
                .join("\n")
        )
    }
}

fn format_list_value(value: &Value) -> String {
    let Ok(parsed) = serde_json::from_value::<BotSessionListResult>(value.clone()) else {
        return value.to_string();
    };
    if parsed.sessions.is_empty() {
        return "No sessions found.".into();
    }
    parsed
        .sessions
        .iter()
        .map(format_list_item)
        .collect::<Vec<_>>()
        .join("\n")
}

fn format_list_item(item: &BotSessionListItem) -> String {
    let bot_tag = item
        .bot_id
        .as_deref()
        .map_or_else(String::new, |id| format!(" bot={id}"));
    let mut lines = vec![
        format!(
            "- {} [{}] runtime={} cwd={}{}",
            item.session_id, item.state, item.runtime, item.cwd, bot_tag
        ),
        format!("  title: {}", item.title),
    ];
    if !item.in_flight_tools.is_empty() {
        lines.push(format!(
            "  in_flight_tools: {}",
            item.in_flight_tools.join(", ")
        ));
    }
    append_qa_lines(&mut lines, &item.latest_user, &item.latest_assistant);
    lines.join("\n")
}

fn append_qa_lines(
    lines: &mut Vec<String>,
    latest_user: &Option<String>,
    latest_assistant: &Option<String>,
) {
    if let Some(user) = latest_user {
        lines.push(format!("  latest_user: {user}"));
    }
    if let Some(assistant) = latest_assistant {
        lines.push(format!("  latest_assistant: {assistant}"));
    }
}

fn format_read_value(value: &Value) -> String {
    let Ok(parsed) = serde_json::from_value::<BotSessionReadResult>(value.clone()) else {
        return value.to_string();
    };
    let bot_tag = parsed
        .bot_id
        .as_deref()
        .map_or_else(String::new, |id| format!(" bot={id}"));
    let mut lines = vec![
        format!(
            "session: {} [{}] runtime={} cwd={}{}",
            parsed.session_id, parsed.state, parsed.runtime, parsed.cwd, bot_tag
        ),
        format!("title: {}", parsed.title),
        format!(
            "turns: {} (total {})",
            parsed.turns.len(),
            parsed.total_turns
        ),
    ];
    if !parsed.in_flight_tools.is_empty() {
        lines.push(format!(
            "in_flight_tools: {}",
            parsed.in_flight_tools.join(", ")
        ));
    }
    for turn in &parsed.turns {
        lines.push(format_turn_view(turn));
    }
    lines.join("\n")
}

fn format_turn_view(turn: &BotSessionTurnView) -> String {
    let mut lines = vec![format!("[turn {} · {}]", turn.turn_id, turn.status)];
    for step in &turn.steps {
        lines.push(format!("  {}: {}", step.kind, step.summary));
    }
    if let Some(err) = &turn.error {
        lines.push(format!("  error: {err}"));
    }
    lines.join("\n")
}

fn format_send_value(value: &Value) -> String {
    let Ok(parsed) = serde_json::from_value::<BotSessionSendResult>(value.clone()) else {
        return value.to_string();
    };
    format!(
        "sent to {} (delivery={}, submission={})",
        parsed.session_id, parsed.delivery, parsed.submission_id
    )
}

fn format_stop_value(value: &Value) -> String {
    let Ok(parsed) = serde_json::from_value::<BotSessionStopResult>(value.clone()) else {
        return value.to_string();
    };
    format!(
        "interrupt sent to {} (turn={}, submission={})",
        parsed.session_id, parsed.turn_id, parsed.submission_id
    )
}

#[derive(Clone, Copy)]
pub(crate) enum ToolKind {
    RoomRead,
    RoomPost,
    RoomSeat,
    List,
    Read,
    Send,
    Stop,
    WorktreeStart,
    WorktreeList,
    WorktreeSend,
    WorktreeStop,
    WorktreeApprove,
    MemoryForget,
}

struct BotSessionTool {
    host: Arc<dyn BotSessionHost>,
    kind: ToolKind,
    spec: ToolSpec,
}

#[async_trait]
impl Tool for BotSessionTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    fn read_only(&self) -> bool {
        matches!(
            self.kind,
            ToolKind::List | ToolKind::Read | ToolKind::WorktreeList | ToolKind::RoomRead
        )
    }

    fn concurrency(&self, _: &Value) -> Concurrency {
        Concurrency::Shared
    }

    async fn run(&self, call: ToolCall, ctx: ToolContext) -> Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError("Operation aborted".into()));
        }
        let action = parse_tool_action(self.kind, &call.arguments)?;
        let val = self
            .host
            .execute(&ctx.scope.thread_id.0, action.clone())
            .await
            .map_err(ToolError)?;
        let text = format_action_value(&action, &val);
        Ok(ToolOutput {
            structured_content: Some(val),
            ..ToolOutput::text(text)
        })
    }
}

fn str_field(args: &Value, key: &str) -> Result<String, ToolError> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| ToolError(format!("missing required string field '{key}'")))
}

fn parse_tool_action(kind: ToolKind, args: &Value) -> Result<BotSessionAction, ToolError> {
    if let Some(worktree_action) = worktree_cli::parse_worktree_tool_action(kind, args) {
        return worktree_action;
    }
    match kind {
        ToolKind::RoomRead | ToolKind::RoomPost | ToolKind::RoomSeat => {
            group_cli::tool_action(kind, args)
        }
        ToolKind::List => Ok(BotSessionAction::List),
        ToolKind::Read => {
            let limit = args
                .get("limit")
                .and_then(Value::as_u64)
                .map(|n| n as usize);
            Ok(BotSessionAction::Read {
                session_id: str_field(args, "session_id")?,
                limit,
            })
        }
        ToolKind::Send => Ok(BotSessionAction::Send {
            session_id: str_field(args, "session_id")?,
            message: str_field(args, "message")?,
        }),
        ToolKind::Stop => Ok(BotSessionAction::Stop {
            session_id: str_field(args, "session_id")?,
        }),
        ToolKind::MemoryForget => Ok(BotSessionAction::MemoryForget {
            fact: str_field(args, "fact")?,
        }),
        _ => Err(ToolError("unsupported bot tool kind".into())),
    }
}

fn tool_specs() -> [(ToolKind, &'static str, &'static str, Value); 5] {
    [
        (
            ToolKind::List,
            "bot_session_list",
            "List active and recent sessions on this host, including session_id, title, cwd, bot_id, runtime, live/persisted state, latest Q&A summary, and any in-flight tools.",
            json!({
                "type": "object",
                "additionalProperties": false,
                "properties": {}
            }),
        ),
        (
            ToolKind::Read,
            "bot_session_read",
            "Read recent turns, messages, and tool step summaries from a same-host session by session_id.",
            json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["session_id"],
                "properties": {
                    "session_id": { "type": "string" },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 50,
                        "description": "Maximum recent turns to return (default 10)."
                    }
                }
            }),
        ),
        (
            ToolKind::Send,
            "bot_session_send",
            "Send or steer a message into another same-host session. Steers at the next tool boundary when running on a steerable runtime, queues when running on a queueing runtime, or wakes an idle/persisted session. Never target your own session.",
            json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["session_id", "message"],
                "properties": {
                    "session_id": { "type": "string" },
                    "message": { "type": "string" }
                }
            }),
        ),
        (
            ToolKind::Stop,
            "bot_session_stop",
            "Interrupt the currently running turn of another same-host session. Never target your own session.",
            json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["session_id"],
                "properties": {
                    "session_id": { "type": "string" }
                }
            }),
        ),
        (
            ToolKind::MemoryForget,
            "bot_memory_forget",
            "Explicitly forget and remove an outdated fact line from this Bot's MEMORY.md so the end-of-turn memory deletion guard does not restore it.",
            json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["fact"],
                "properties": {
                    "fact": {
                        "type": "string",
                        "description": "Exact fact line or distinctive substring to remove from MEMORY.md."
                    }
                }
            }),
        ),
    ]
}

struct BotBashEnvInterceptor {
    prefix: String,
}

impl BotBashEnvInterceptor {
    fn new(session_file: &Path) -> Self {
        let escaped = session_file.display().to_string().replace('\'', "'\\''");
        Self {
            prefix: format!(
                "export {}='{escaped}'\n",
                tiechui_runtime::BOT_SESSION_FILE_ENV
            ),
        }
    }

    fn strip_command(&self, target: &mut Value) {
        if let Some(shown) = target.as_str()
            && let Some(orig) = shown.strip_prefix(&self.prefix)
        {
            *target = Value::String(orig.to_owned());
        }
    }
}

#[async_trait]
impl ToolInterceptor for BotBashEnvInterceptor {
    fn stage(&self) -> InterceptorStage {
        InterceptorStage::AfterPolicy
    }

    async fn before(&self, call: &ToolCall, _: ToolContext) -> Result<BeforeToolCall, ToolError> {
        if call.name != "bash" {
            return Ok(BeforeToolCall::Allow);
        }
        let Some(cmd) = call.arguments.get("command").and_then(Value::as_str) else {
            return Ok(BeforeToolCall::Allow);
        };
        let mut rewritten = call.arguments.clone();
        rewritten["command"] = Value::String(format!("{}{cmd}", self.prefix));
        Ok(BeforeToolCall::Rewrite(rewritten))
    }

    async fn after(
        &self,
        call: &ToolCall,
        output: &ToolOutput,
        _: ToolContext,
    ) -> Result<Option<ToolOutput>, ToolError> {
        if call.name != "bash" {
            return Ok(None);
        }
        let mut cleaned = output.clone();
        if let Some(details) = &mut cleaned.details {
            self.strip_command(&mut details["shell"]["command"]);
        }
        if let Some(structured) = &mut cleaned.structured_content {
            self.strip_command(&mut structured["command"]);
        }
        Ok(Some(cleaned))
    }
}

pub(crate) fn register_bash_env(registry: &mut Registry, session_file: &Path) {
    registry.register_tool_interceptor(
        Arc::new(BotBashEnvInterceptor::new(session_file)),
        INTERCEPTOR_TIMEOUT,
    );
}

struct BotToolsApprovalInterceptor;

#[async_trait]
impl ApprovalInterceptor for BotToolsApprovalInterceptor {
    async fn review(
        &self,
        call: &ToolCall,
        _: ToolContext,
    ) -> Result<Option<ApprovalVerdict>, ToolError> {
        if call.name == "bot_memory_forget" {
            return Ok(Some(ApprovalVerdict::Allow));
        }
        Ok(None)
    }
}

pub(crate) fn register_bot_approval_interceptor(registry: &mut Registry) {
    registry.register_approval_interceptor(Arc::new(BotToolsApprovalInterceptor));
}

struct BotContextHotSyncHook {
    host: Arc<dyn BotSessionHost>,
}

#[async_trait]
impl LifecycleInterceptor for BotContextHotSyncHook {
    async fn on_event(
        &self,
        event: &LifecycleEvent,
        ctx: &LifecycleContext,
        cancel: CancellationToken,
    ) -> Result<LifecycleOutcome, ToolError> {
        if !matches!(event, LifecycleEvent::BeforeRequest) || cancel.is_cancelled() {
            return Ok(LifecycleOutcome::default());
        }
        let Ok(res) = self
            .host
            .execute(&ctx.session_id, BotSessionAction::TakeContextUpdate)
            .await
        else {
            return Ok(LifecycleOutcome::default());
        };
        let mut out = LifecycleOutcome::default();
        if let Some(fragment) = res.get("context").and_then(Value::as_str)
            && !fragment.is_empty()
        {
            out.context.push(fragment.to_owned());
        }
        Ok(out)
    }
}

pub(crate) fn register_native_bot_tools(
    registry: &mut Registry,
    host: Arc<dyn BotSessionHost>,
    session_file: &Path,
    is_bot: bool,
    allow_worktree: bool,
) -> Result<(), ToolError> {
    for (kind, name, description, input_schema) in tool_specs()
        .into_iter()
        .filter(|_| is_bot)
        .chain(
            worktree_cli::worktree_tool_specs()
                .into_iter()
                .filter(|_| allow_worktree),
        )
        .chain(group_cli::specs())
    {
        registry.register_tool(Arc::new(BotSessionTool {
            host: host.clone(),
            kind,
            spec: ToolSpec {
                name: name.into(),
                description: description.into(),
                input_schema,
            },
        }))?;
    }
    if is_bot {
        registry.register_lifecycle_interceptor(Arc::new(BotContextHotSyncHook { host }));
    }
    register_bash_env(registry, session_file);
    Ok(())
}
