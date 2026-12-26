use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use clap::{Arg, ArgAction, ArgMatches, Command};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tiechui_module_api::{
    ApprovalInterceptor, ApprovalVerdict, BeforeToolCall, Concurrency, InterceptorStage,
    LifecycleContext, LifecycleEvent, LifecycleInterceptor, LifecycleOutcome, Registry, Tool,
    ToolContext, ToolError, ToolInterceptor, ToolOutput, async_trait,
    model::{ToolCall, ToolSpec},
};
use tokio_util::sync::CancellationToken;

use crate::loopback;

pub(crate) const BOT_CREDENTIAL_VERSION: u32 = 1;
const INTERCEPTOR_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct BotSessionCredential {
    pub version: u32,
    pub endpoint: String,
    pub token: String,
    pub session_id: String,
    pub bot_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub(crate) enum BotSessionAction {
    MemoryForget { fact: String },
    TakeContextUpdate,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct BotLoopbackRequest {
    pub token: String,
    pub action: BotSessionAction,
}

pub(crate) trait BotCredentialHandle: Send + Sync {
    fn revoke(&self);
}

pub(crate) struct BotSessionBinding {
    pub file_path: PathBuf,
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
        .about("Bot memory commands")
        .subcommand_required(true)
        .subcommand(memory_cmd)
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
    loopback::write_stdout_line(&rendered)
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
    let cred: BotSessionCredential = loopback::load_credential_file(
        tiechui_runtime::BOT_SESSION_FILE_ENV,
        "`chui bot memory` is only available inside an active Bot session",
        "bot",
    )?;
    loopback::validate_credential_common(
        cred.version,
        BOT_CREDENTIAL_VERSION,
        &cred.token,
        &cred.endpoint,
        "bot",
    )?;
    Ok(cred)
}

async fn call_loopback(
    cred: &BotSessionCredential,
    action: &BotSessionAction,
) -> Result<Value, String> {
    let req = BotLoopbackRequest {
        token: cred.token.clone(),
        action: action.clone(),
    };
    loopback::call_loopback(&cred.endpoint, &req, "bot", "bot memory").await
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

pub(crate) fn format_action_value(action: &BotSessionAction, value: &Value) -> String {
    match action {
        BotSessionAction::MemoryForget { .. } => format_memory_forget_value(value),
        BotSessionAction::TakeContextUpdate => value.to_string(),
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

struct BotMemoryForgetTool {
    host: Arc<dyn BotSessionHost>,
    spec: ToolSpec,
}

#[async_trait]
impl Tool for BotMemoryForgetTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    fn read_only(&self) -> bool {
        false
    }

    fn concurrency(&self, _: &Value) -> Concurrency {
        Concurrency::Shared
    }

    async fn run(&self, call: ToolCall, ctx: ToolContext) -> Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError("Operation aborted".into()));
        }
        let action = BotSessionAction::MemoryForget {
            fact: str_field(&call.arguments, "fact")?,
        };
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

fn memory_forget_spec() -> ToolSpec {
    ToolSpec {
        name: "bot_memory_forget".into(),
        description: "Explicitly forget and remove an outdated fact line from this Bot's MEMORY.md so the end-of-turn memory deletion guard does not restore it.".into(),
        input_schema: json!({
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
    }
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
) -> Result<(), ToolError> {
    registry.register_tool(Arc::new(BotMemoryForgetTool {
        host: host.clone(),
        spec: memory_forget_spec(),
    }))?;
    registry.register_lifecycle_interceptor(Arc::new(BotContextHotSyncHook { host }));
    register_bash_env(registry, session_file);
    Ok(())
}
