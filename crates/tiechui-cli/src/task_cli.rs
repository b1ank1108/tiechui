use std::io::Write;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use clap::{Arg, ArgAction, ArgMatches, Command};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tiechui_plugin_api::{
    ApprovalInterceptor, ApprovalVerdict, Concurrency, ContextProvider, PromptFragment, Registry,
    Tool, ToolContext, ToolError, ToolOutput, TurnInput, async_trait,
    model::{ToolCall, ToolSpec},
};
use tiechui_protocol::DEFAULT_RUNTIME;
use tiechui_protocol::project_tasks::{
    ProjectTask, ProjectTaskCreator, ProjectTaskPriority, ProjectTaskStatus, ProjectTaskStepInput,
};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio_util::sync::CancellationToken;

pub(crate) const TASK_CREDENTIAL_VERSION: u32 = 1;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_RESPONSE_BYTES: u64 = 16 << 20;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct TaskSessionCredential {
    pub version: u32,
    pub endpoint: String,
    pub token: String,
    pub session_id: String,
    pub runtime: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct TaskLoopbackRequest {
    pub token: String,
    pub method: String,
    #[serde(default)]
    pub params: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct TaskLoopbackResponse {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct TaskCaller {
    pub session_id: String,
    pub cwd: PathBuf,
    pub runtime: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum TaskAgentAction {
    List {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project_path: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        status: Option<ProjectTaskStatus>,
    },
    Show {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project_path: Option<String>,
        task: String,
    },
    Add {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project_path: Option<String>,
        title: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        description: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        status: Option<ProjectTaskStatus>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        priority: Option<ProjectTaskPriority>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        labels: Option<Vec<String>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        steps: Option<Vec<ProjectTaskStepInput>>,
    },
    Update {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project_path: Option<String>,
        task: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        description: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        status: Option<ProjectTaskStatus>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        priority: Option<ProjectTaskPriority>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        labels: Option<Vec<String>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        steps: Option<Vec<ProjectTaskStepInput>>,
    },
}

impl TaskAgentAction {
    pub(crate) fn to_loopback_call(&self) -> (&'static str, Value) {
        match self {
            Self::List {
                project_path,
                status,
            } => (
                "tasks/list",
                json!({
                    "project_path": project_path,
                    "status": status,
                }),
            ),
            Self::Show { project_path, task } => (
                "tasks/get",
                json!({
                    "project_path": project_path,
                    "task": task,
                }),
            ),
            Self::Add {
                project_path,
                title,
                description,
                status,
                priority,
                labels,
                steps,
            } => (
                "tasks/create",
                json!({
                    "project_path": project_path,
                    "title": title,
                    "description": description,
                    "status": status,
                    "priority": priority,
                    "labels": labels,
                    "steps": steps,
                }),
            ),
            Self::Update {
                project_path,
                task,
                title,
                description,
                status,
                priority,
                labels,
                steps,
            } => (
                "tasks/update",
                json!({
                    "project_path": project_path,
                    "task": task,
                    "title": title,
                    "description": description,
                    "status": status,
                    "priority": priority,
                    "labels": labels,
                    "steps": steps,
                }),
            ),
        }
    }
}

pub(crate) trait TaskCredentialHandle: Send + Sync {
    fn revoke(&self);
}

pub(crate) struct TaskSessionBinding {
    pub file_path: PathBuf,
    pub chui_exe: PathBuf,
    pub lease: Arc<dyn TaskCredentialHandle>,
}

#[async_trait]
pub(crate) trait TaskSessionHost: Send + Sync {
    fn issue_session_file(
        &self,
        session_id: &str,
        cwd: &Path,
        runtime: &str,
    ) -> Result<TaskSessionBinding, String>;

    async fn execute(&self, caller: TaskCaller, action: TaskAgentAction) -> Result<Value, String>;
}

#[derive(Clone)]
pub(crate) struct TaskHostRef(pub Arc<dyn TaskSessionHost>);

impl std::fmt::Debug for TaskHostRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TaskHostRef(..)")
    }
}

fn json_flag() -> Arg {
    Arg::new("json").long("json").action(ArgAction::SetTrue)
}

fn project_arg() -> Arg {
    Arg::new("project")
        .long("project")
        .alias("project-path")
        .value_name("PATH")
        .help("Absolute project root path (optional in project sessions; required in Bot sessions)")
}

fn attach_mutation_args(cmd: Command) -> Command {
    cmd.arg(Arg::new("title").long("title").allow_hyphen_values(true))
        .arg(project_arg())
        .arg(
            Arg::new("description")
                .long("description")
                .allow_hyphen_values(true),
        )
        .arg(Arg::new("status").long("status"))
        .arg(Arg::new("priority").long("priority"))
        .arg(
            Arg::new("label")
                .long("label")
                .action(ArgAction::Append)
                .allow_hyphen_values(true),
        )
        .arg(
            Arg::new("labels_json")
                .long("labels-json")
                .allow_hyphen_values(true),
        )
        .arg(
            Arg::new("step")
                .long("step")
                .action(ArgAction::Append)
                .allow_hyphen_values(true),
        )
        .arg(
            Arg::new("steps_json")
                .long("steps-json")
                .allow_hyphen_values(true),
        )
        .arg(json_flag())
}

pub(crate) fn command() -> Command {
    Command::new("task")
        .about("Query, create, and update project tasks from an active session")
        .subcommand_required(true)
        .subcommand(
            Command::new("list")
                .about("List project tasks")
                .arg(project_arg())
                .arg(
                    Arg::new("status")
                        .long("status")
                        .value_name("STATUS")
                        .help("Filter by status: todo|in_progress|in_review|done|canceled"),
                )
                .arg(json_flag()),
        )
        .subcommand(
            Command::new("show")
                .about("Show full details of a project task")
                .arg(Arg::new("task").required(true).value_name("TASK"))
                .arg(project_arg())
                .arg(json_flag()),
        )
        .subcommand(attach_mutation_args(
            Command::new("add")
                .about("Create a project task")
                .arg(Arg::new("positional_title").value_name("TITLE")),
        ))
        .subcommand(attach_mutation_args(
            Command::new("update")
                .about("Update a project task")
                .arg(Arg::new("task").required(true).value_name("TASK")),
        ))
}

pub(crate) async fn run_cli(name: &str, args: &ArgMatches) -> i32 {
    if let Err(error) = run(args).await {
        eprintln!("{name}: {error}");
        return 2;
    }
    0
}

pub(crate) async fn run(args: &ArgMatches) -> Result<(), String> {
    let Some((sub, sub_args)) = args.subcommand() else {
        return Err("missing task subcommand".into());
    };
    let (action, json_out) = parse_cli_action(sub, sub_args)?;
    let cred = load_credential_from_env()?;
    let result = call_loopback(&cred, &action).await?;
    let rendered = render_cli_output(&action, &result, json_out)?;
    write_stdout_line(&rendered)
}

fn opt_str(args: &ArgMatches, key: &str) -> Option<String> {
    args.get_one::<String>(key).cloned()
}

fn req_str(args: &ArgMatches, key: &str) -> Result<String, String> {
    opt_str(args, key).ok_or_else(|| format!("missing {key}"))
}

pub(crate) fn parse_status_str(raw: &str) -> Result<ProjectTaskStatus, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "todo" => Ok(ProjectTaskStatus::Todo),
        "in_progress" | "in-progress" => Ok(ProjectTaskStatus::InProgress),
        "in_review" | "in-review" => Ok(ProjectTaskStatus::InReview),
        "done" => Ok(ProjectTaskStatus::Done),
        "canceled" | "cancelled" => Ok(ProjectTaskStatus::Canceled),
        other => Err(format!(
            "invalid status '{other}' (expected todo|in_progress|in_review|done|canceled)"
        )),
    }
}

pub(crate) fn parse_priority_str(raw: &str) -> Result<ProjectTaskPriority, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "none" => Ok(ProjectTaskPriority::None),
        "low" => Ok(ProjectTaskPriority::Low),
        "medium" => Ok(ProjectTaskPriority::Medium),
        "high" => Ok(ProjectTaskPriority::High),
        "urgent" => Ok(ProjectTaskPriority::Urgent),
        other => Err(format!(
            "invalid priority '{other}' (expected none|low|medium|high|urgent)"
        )),
    }
}

fn parse_cli_labels(args: &ArgMatches) -> Result<Option<Vec<String>>, String> {
    let repeated: Vec<String> = args
        .get_many::<String>("label")
        .map(|it| it.cloned().collect())
        .unwrap_or_default();
    let json_raw = opt_str(args, "labels_json");
    if !repeated.is_empty() && json_raw.is_some() {
        return Err("cannot combine --label and --labels-json".into());
    }
    if let Some(raw) = json_raw {
        let parsed: Vec<String> =
            serde_json::from_str(&raw).map_err(|e| format!("invalid --labels-json: {e}"))?;
        return Ok(Some(parsed));
    }
    Ok((!repeated.is_empty()).then_some(repeated))
}

fn parse_cli_step_entry(raw: &str) -> ProjectTaskStepInput {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed
        .strip_prefix("[x] ")
        .or_else(|| trimmed.strip_prefix("[X] "))
    {
        return ProjectTaskStepInput {
            id: None,
            title: rest.trim().to_owned(),
            done: true,
        };
    }
    if let Some(rest) = trimmed.strip_prefix("[ ] ") {
        return ProjectTaskStepInput {
            id: None,
            title: rest.trim().to_owned(),
            done: false,
        };
    }
    ProjectTaskStepInput {
        id: None,
        title: trimmed.to_owned(),
        done: false,
    }
}

fn parse_cli_steps(args: &ArgMatches) -> Result<Option<Vec<ProjectTaskStepInput>>, String> {
    let repeated: Vec<String> = args
        .get_many::<String>("step")
        .map(|it| it.cloned().collect())
        .unwrap_or_default();
    let json_raw = opt_str(args, "steps_json");
    if !repeated.is_empty() && json_raw.is_some() {
        return Err("cannot combine --step and --steps-json".into());
    }
    if let Some(raw) = json_raw {
        let parsed: Vec<ProjectTaskStepInput> =
            serde_json::from_str(&raw).map_err(|e| format!("invalid --steps-json: {e}"))?;
        return Ok(Some(parsed));
    }
    if repeated.is_empty() {
        return Ok(None);
    }
    Ok(Some(
        repeated.iter().map(|s| parse_cli_step_entry(s)).collect(),
    ))
}

fn parse_cli_action(sub: &str, args: &ArgMatches) -> Result<(TaskAgentAction, bool), String> {
    let json_out = args.get_flag("json");
    let project_path = opt_str(args, "project");
    let action = match sub {
        "list" => TaskAgentAction::List {
            project_path,
            status: opt_str(args, "status")
                .as_deref()
                .map(parse_status_str)
                .transpose()?,
        },
        "show" => TaskAgentAction::Show {
            project_path,
            task: req_str(args, "task")?,
        },
        "add" => {
            let title = opt_str(args, "title")
                .or_else(|| opt_str(args, "positional_title"))
                .ok_or_else(|| "missing --title".to_owned())?;
            TaskAgentAction::Add {
                project_path,
                title,
                description: opt_str(args, "description"),
                status: opt_str(args, "status")
                    .as_deref()
                    .map(parse_status_str)
                    .transpose()?,
                priority: opt_str(args, "priority")
                    .as_deref()
                    .map(parse_priority_str)
                    .transpose()?,
                labels: parse_cli_labels(args)?,
                steps: parse_cli_steps(args)?,
            }
        }
        "update" => TaskAgentAction::Update {
            project_path,
            task: req_str(args, "task")?,
            title: opt_str(args, "title"),
            description: opt_str(args, "description"),
            status: opt_str(args, "status")
                .as_deref()
                .map(parse_status_str)
                .transpose()?,
            priority: opt_str(args, "priority")
                .as_deref()
                .map(parse_priority_str)
                .transpose()?,
            labels: parse_cli_labels(args)?,
            steps: parse_cli_steps(args)?,
        },
        other => return Err(format!("unknown task subcommand {other}")),
    };
    Ok((action, json_out))
}

fn load_credential_from_env() -> Result<TaskSessionCredential, String> {
    let raw = std::env::var(tiechui_runtime::TASK_CREDENTIAL_ENV)
        .ok()
        .filter(|v| !v.trim().is_empty())
        .ok_or_else(|| {
            format!(
                "{} is not set; `chui task` requires an active session task credential",
                tiechui_runtime::TASK_CREDENTIAL_ENV
            )
        })?;
    let path = Path::new(&raw);
    verify_credential_file(path)?;
    let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let cred: TaskSessionCredential = serde_json::from_str(&text)
        .map_err(|e| format!("{}: invalid task session credential: {e}", path.display()))?;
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

fn validate_credential(cred: TaskSessionCredential) -> Result<TaskSessionCredential, String> {
    if cred.version != TASK_CREDENTIAL_VERSION || cred.token.trim().is_empty() {
        return Err("invalid or unsupported task session credential".into());
    }
    let addr: SocketAddr = cred
        .endpoint
        .parse()
        .map_err(|e| format!("invalid task loopback endpoint {}: {e}", cred.endpoint))?;
    if !addr.ip().is_loopback() {
        return Err(format!(
            "refusing non-loopback task endpoint {}",
            cred.endpoint
        ));
    }
    Ok(cred)
}

async fn call_loopback(
    cred: &TaskSessionCredential,
    action: &TaskAgentAction,
) -> Result<Value, String> {
    let addr: SocketAddr = cred
        .endpoint
        .parse()
        .map_err(|e| format!("invalid endpoint: {e}"))?;
    let stream = tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(addr))
        .await
        .map_err(|_| "timed out connecting to chui app-server task endpoint".to_owned())?
        .map_err(|e| format!("failed to connect to chui app-server task endpoint: {e}"))?;
    exchange_loopback(stream, cred, action).await
}

async fn exchange_loopback(
    stream: TcpStream,
    cred: &TaskSessionCredential,
    action: &TaskAgentAction,
) -> Result<Value, String> {
    let (method, params) = action.to_loopback_call();
    let req = TaskLoopbackRequest {
        token: cred.token.clone(),
        method: method.to_owned(),
        params,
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
    .map_err(|_| "task request timed out".to_owned())?
}

async fn read_loopback_reply(read_half: tokio::net::tcp::OwnedReadHalf) -> Result<Value, String> {
    let mut reader = BufReader::new(read_half).take(MAX_RESPONSE_BYTES);
    let mut line = String::new();
    let n = reader
        .read_line(&mut line)
        .await
        .map_err(|e| e.to_string())?;
    if n == 0 {
        return Err("chui app-server closed task connection without replying".into());
    }
    let resp: TaskLoopbackResponse =
        serde_json::from_str(&line).map_err(|e| format!("invalid task response: {e}"))?;
    if !resp.ok {
        return Err(resp.error.unwrap_or_else(|| "task request rejected".into()));
    }
    Ok(resp.result.unwrap_or(Value::Null))
}

fn render_cli_output(
    action: &TaskAgentAction,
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

pub(crate) fn format_action_value(action: &TaskAgentAction, value: &Value) -> String {
    match action {
        TaskAgentAction::List { .. } => format_task_list(value),
        TaskAgentAction::Show { .. } => format_task_detail(value),
        TaskAgentAction::Add { .. } | TaskAgentAction::Update { .. } => format_task_summary(value),
    }
}

fn format_task_list(value: &Value) -> String {
    let Ok(tasks) = serde_json::from_value::<Vec<ProjectTask>>(value.clone()) else {
        return value.to_string();
    };
    if tasks.is_empty() {
        return "No project tasks found.".into();
    }
    tasks
        .iter()
        .map(format_task_line)
        .collect::<Vec<_>>()
        .join("\n")
}

fn format_task_line(task: &ProjectTask) -> String {
    let mut parts = vec![format!("#{} [{}]", task.number, task.status.as_str())];
    if task.priority != ProjectTaskPriority::None {
        parts.push(format!("[{}]", task.priority.as_str()));
    }
    parts.push(task.title.clone());
    let mut meta = vec![
        format!("id={}", task.id),
        format!("project={}", task.project_path),
    ];
    if !task.labels.is_empty() {
        meta.push(format!("labels={}", task.labels.join(",")));
    }
    if !task.steps.is_empty() {
        let done = task.steps.iter().filter(|s| s.done).count();
        meta.push(format!("steps={done}/{}", task.steps.len()));
    }
    format!("{} ({})", parts.join(" "), meta.join(" "))
}

fn format_task_summary(value: &Value) -> String {
    if let Ok(task) = serde_json::from_value::<ProjectTask>(value.clone()) {
        return format_task_line(&task);
    }
    value.to_string()
}

fn format_task_detail(value: &Value) -> String {
    let Ok(task) = serde_json::from_value::<ProjectTask>(value.clone()) else {
        return value.to_string();
    };
    let creator = match &task.created_by {
        ProjectTaskCreator::User => "user".to_owned(),
        ProjectTaskCreator::Agent {
            session_id,
            runtime,
        } => format!("agent ({runtime}, session={})", session_id.0),
    };
    let mut lines = vec![
        format!("#{} [{}] {}", task.number, task.status.as_str(), task.title),
        format!(
            "id: {}  priority: {}  created_by: {}",
            task.id,
            task.priority.as_str(),
            creator
        ),
        format!("project_path: {}", task.project_path),
    ];
    if !task.labels.is_empty() {
        lines.push(format!("labels: {}", task.labels.join(", ")));
    }
    if !task.linked_sessions.is_empty() {
        let linked = task
            .linked_sessions
            .iter()
            .map(|s| match (&s.branch, &s.worktree_path) {
                (Some(br), Some(wt)) => format!("{} ({br} @ {wt})", s.session_id.0),
                (Some(br), None) => format!("{} ({br})", s.session_id.0),
                _ => s.session_id.0.clone(),
            })
            .collect::<Vec<_>>()
            .join(", ");
        lines.push(format!("linked_sessions: {linked}"));
    }
    if !task.description.is_empty() {
        lines.push(format!("description:\n{}", task.description));
    }
    if !task.steps.is_empty() {
        lines.push("steps:".into());
        for step in &task.steps {
            let mark = if step.done { "x" } else { " " };
            lines.push(format!("  [{mark}] {} (id: {})", step.title, step.id));
        }
    }
    lines.join("\n")
}

#[derive(Clone, Copy)]
enum TaskToolKind {
    List,
    Show,
    Add,
    Update,
}

struct ProjectTaskTool {
    host: Arc<dyn TaskSessionHost>,
    cwd: PathBuf,
    kind: TaskToolKind,
    spec: ToolSpec,
}

#[async_trait]
impl Tool for ProjectTaskTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    fn read_only(&self) -> bool {
        matches!(self.kind, TaskToolKind::List | TaskToolKind::Show)
    }

    fn concurrency(&self, _: &Value) -> Concurrency {
        Concurrency::Shared
    }

    async fn run(&self, call: ToolCall, ctx: ToolContext) -> Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError("Operation aborted".into()));
        }
        let action = parse_tool_action(self.kind, &call.arguments)?;
        let caller = TaskCaller {
            session_id: ctx.scope.thread_id.0.clone(),
            cwd: self.cwd.clone(),
            runtime: DEFAULT_RUNTIME.into(),
        };
        let val = self
            .host
            .execute(caller, action.clone())
            .await
            .map_err(ToolError)?;
        let text = format_action_value(&action, &val);
        Ok(ToolOutput {
            structured_content: Some(val),
            ..ToolOutput::text(text)
        })
    }
}

fn opt_tool_str(args: &Value, key: &str) -> Option<String> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn opt_raw_tool_str(args: &Value, key: &str) -> Option<String> {
    args.get(key).and_then(Value::as_str).map(str::to_owned)
}

fn req_tool_str(args: &Value, key: &str) -> Result<String, ToolError> {
    opt_tool_str(args, key)
        .ok_or_else(|| ToolError(format!("missing required string field '{key}'")))
}

fn task_ref_field(args: &Value) -> Result<String, ToolError> {
    if let Some(num) = args.get("task").and_then(Value::as_u64) {
        return Ok(num.to_string());
    }
    if let Some(raw) = opt_tool_str(args, "task") {
        return Ok(raw);
    }
    Err(ToolError(
        "missing required field 'task' (e.g. 1, '#1', or task_id)".into(),
    ))
}

fn parse_tool_labels(args: &Value) -> Result<Option<Vec<String>>, ToolError> {
    let Some(val) = args.get("labels").filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    serde_json::from_value::<Vec<String>>(val.clone())
        .map(Some)
        .map_err(|e| ToolError(format!("invalid labels payload: {e}")))
}

fn parse_tool_steps(args: &Value) -> Result<Option<Vec<ProjectTaskStepInput>>, ToolError> {
    let Some(val) = args.get("steps").filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    serde_json::from_value::<Vec<ProjectTaskStepInput>>(val.clone())
        .map(Some)
        .map_err(|e| ToolError(format!("invalid steps payload: {e}")))
}

fn parse_tool_action(kind: TaskToolKind, args: &Value) -> Result<TaskAgentAction, ToolError> {
    let project_path = opt_raw_tool_str(args, "project_path");
    match kind {
        TaskToolKind::List => Ok(TaskAgentAction::List {
            project_path,
            status: opt_tool_str(args, "status")
                .as_deref()
                .map(parse_status_str)
                .transpose()
                .map_err(ToolError)?,
        }),
        TaskToolKind::Show => Ok(TaskAgentAction::Show {
            project_path,
            task: task_ref_field(args)?,
        }),
        TaskToolKind::Add => Ok(TaskAgentAction::Add {
            project_path,
            title: req_tool_str(args, "title")?,
            description: opt_raw_tool_str(args, "description"),
            status: opt_tool_str(args, "status")
                .as_deref()
                .map(parse_status_str)
                .transpose()
                .map_err(ToolError)?,
            priority: opt_tool_str(args, "priority")
                .as_deref()
                .map(parse_priority_str)
                .transpose()
                .map_err(ToolError)?,
            labels: parse_tool_labels(args)?,
            steps: parse_tool_steps(args)?,
        }),
        TaskToolKind::Update => Ok(TaskAgentAction::Update {
            project_path,
            task: task_ref_field(args)?,
            title: opt_raw_tool_str(args, "title"),
            description: opt_raw_tool_str(args, "description"),
            status: opt_tool_str(args, "status")
                .as_deref()
                .map(parse_status_str)
                .transpose()
                .map_err(ToolError)?,
            priority: opt_tool_str(args, "priority")
                .as_deref()
                .map(parse_priority_str)
                .transpose()
                .map_err(ToolError)?,
            labels: parse_tool_labels(args)?,
            steps: parse_tool_steps(args)?,
        }),
    }
}

fn task_ref_schema() -> Value {
    json!({
        "anyOf": [
            { "type": "integer", "minimum": 1 },
            { "type": "string" }
        ],
        "description": "Task number (e.g. 1 or '#1') or task_id."
    })
}

fn steps_schema() -> Value {
    json!({
        "type": "array",
        "items": {
            "type": "object",
            "additionalProperties": false,
            "required": ["title"],
            "properties": {
                "id": { "type": "string" },
                "title": { "type": "string" },
                "done": { "type": "boolean" }
            }
        }
    })
}

fn status_schema() -> Value {
    json!({
        "type": "string",
        "enum": ["todo", "in_progress", "in_review", "done", "canceled"]
    })
}

fn priority_schema() -> Value {
    json!({
        "type": "string",
        "enum": ["none", "low", "medium", "high", "urgent"]
    })
}

fn task_tool_specs() -> [(TaskToolKind, &'static str, &'static str, Value); 4] {
    [
        (
            TaskToolKind::List,
            "project_task_list",
            "List persistent project tasks for the current project (or opened same-host projects in a Bot session).",
            json!({
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "project_path": {
                        "type": "string",
                        "description": "Absolute project root path. Omit in project sessions (locked to current project); optional in Bot sessions."
                    },
                    "status": status_schema()
                }
            }),
        ),
        (
            TaskToolKind::Show,
            "project_task_show",
            "Show full details, description, steps, and linked sessions of a project task by number or id.",
            json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["task"],
                "properties": {
                    "project_path": {
                        "type": "string",
                        "description": "Absolute project root path. Omit in project sessions; required in Bot sessions."
                    },
                    "task": task_ref_schema()
                }
            }),
        ),
        (
            TaskToolKind::Add,
            "project_task_add",
            "Create a persistent project task. In project sessions this locks to the current project and auto-links the current session; in Bot sessions specify an opened same-host project_path.",
            json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["title"],
                "properties": {
                    "project_path": {
                        "type": "string",
                        "description": "Absolute project root path. Omit in project sessions; required in Bot sessions."
                    },
                    "title": { "type": "string" },
                    "description": { "type": "string" },
                    "status": status_schema(),
                    "priority": priority_schema(),
                    "labels": {
                        "type": "array",
                        "items": { "type": "string" }
                    },
                    "steps": steps_schema()
                }
            }),
        ),
        (
            TaskToolKind::Update,
            "project_task_update",
            "Update a project task's title, description, status, priority, labels, or checklist steps.",
            json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["task"],
                "properties": {
                    "project_path": {
                        "type": "string",
                        "description": "Absolute project root path. Omit in project sessions; required in Bot sessions."
                    },
                    "task": task_ref_schema(),
                    "title": { "type": "string" },
                    "description": { "type": "string" },
                    "status": status_schema(),
                    "priority": priority_schema(),
                    "labels": {
                        "type": "array",
                        "items": { "type": "string" }
                    },
                    "steps": steps_schema()
                }
            }),
        ),
    ]
}

struct TaskToolsApprovalInterceptor;

#[async_trait]
impl ApprovalInterceptor for TaskToolsApprovalInterceptor {
    async fn review(
        &self,
        call: &ToolCall,
        _: ToolContext,
    ) -> Result<Option<ApprovalVerdict>, ToolError> {
        if matches!(
            call.name.as_str(),
            "project_task_list" | "project_task_show" | "project_task_add" | "project_task_update"
        ) {
            return Ok(Some(ApprovalVerdict::Allow));
        }
        Ok(None)
    }
}

pub(crate) fn register_task_approval_interceptor(registry: &mut Registry) {
    registry.register_approval_interceptor(Arc::new(TaskToolsApprovalInterceptor));
}

struct ProjectTasksContextProvider {
    #[cfg(feature = "workspace")]
    home: PathBuf,
    is_bot: bool,
}

impl ProjectTasksContextProvider {
    fn render_project_guidelines() -> String {
        "<project_tasks_guidelines>\n\
当前项目支持持久化项目任务（状态：`todo | in_progress | in_review | done | canceled`，优先级：`none | low | medium | high | urgent`）。可通过免审批内置工具 `project_task_list`、`project_task_show`、`project_task_add`、`project_task_update` 查询、创建或更新当前项目任务（省略 `project_path` 即默认当前项目根，Worktree 会话会自动归一到所属原项目根并关联当前会话）。不可操作其他项目，也不提供永久删除接口。\n\
</project_tasks_guidelines>"
            .into()
    }

    fn render_bot_guidelines(open_projects: &[tiechui_protocol::BotProjectEntry]) -> String {
        let mut out = String::from(
            "<project_tasks_guidelines>\n\
可通过免审批内置工具 `project_task_list`、`project_task_show`、`project_task_add`、`project_task_update` 查询、创建或更新同主机已打开项目的任务（与 Bot 私有的 `bot_item_*` 独立）。`show` / `add` / `update` 必须传入同机已打开项目的绝对路径 `project_path`，`list` 省略时返回同机全部已打开项目任务；Bot 创建的任务不自动关联当前 Bot 会话，且不提供永久删除接口。\n",
        );
        if !open_projects.is_empty() {
            out.push_str("当前同机已打开项目：\n");
            for entry in open_projects {
                out.push_str(&format!("- {} ({})\n", entry.name, entry.path));
            }
        }
        out.push_str("</project_tasks_guidelines>");
        out
    }
}

#[async_trait]
impl ContextProvider for ProjectTasksContextProvider {
    fn describe(&self, fragments: &[String]) -> Vec<PromptFragment> {
        fragments
            .iter()
            .map(|text| PromptFragment {
                label: "project_tasks_guidelines".into(),
                category: "Instructions".into(),
                source: "project-tasks".into(),
                text: text.to_owned(),
                references: Vec::new(),
            })
            .collect()
    }

    async fn fragments(
        &self,
        _: &TurnInput,
        cancel: CancellationToken,
    ) -> Result<Vec<String>, ToolError> {
        if cancel.is_cancelled() {
            return Err(ToolError("Operation aborted".into()));
        }
        if !self.is_bot {
            return Ok(vec![Self::render_project_guidelines()]);
        }
        #[cfg(feature = "workspace")]
        let open_projects = {
            let home = self.home.clone();
            tokio::task::spawn_blocking(move || tiechui_workspace::load_bot_open_projects(&home))
                .await
                .ok()
                .and_then(Result::ok)
                .unwrap_or_default()
        };
        #[cfg(not(feature = "workspace"))]
        let open_projects: Vec<tiechui_protocol::BotProjectEntry> = Vec::new();
        Ok(vec![Self::render_bot_guidelines(&open_projects)])
    }
}

pub(crate) fn register_native_task_tools(
    registry: &mut Registry,
    host: Arc<dyn TaskSessionHost>,
    #[cfg_attr(not(feature = "workspace"), allow(unused_variables))] home: PathBuf,
    cwd: PathBuf,
    is_bot: bool,
) -> Result<(), ToolError> {
    for (kind, name, description, input_schema) in task_tool_specs() {
        registry.register_tool(Arc::new(ProjectTaskTool {
            host: host.clone(),
            cwd: cwd.clone(),
            kind,
            spec: ToolSpec {
                name: name.into(),
                description: description.into(),
                input_schema,
            },
        }))?;
    }
    registry.register_context_provider(Arc::new(ProjectTasksContextProvider {
        #[cfg(feature = "workspace")]
        home,
        is_bot,
    }));
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn parse_cmd(argv: &[&str]) -> (TaskAgentAction, bool) {
        let matches = command().try_get_matches_from(argv).unwrap();
        let (sub, sub_args) = matches.subcommand().unwrap();
        parse_cli_action(sub, sub_args).unwrap()
    }

    #[test]
    fn project_task_cli_help_omits_delete_and_parses_all_agent_subcommands() {
        let mut cmd = command();
        let mut help = Vec::new();
        cmd.write_long_help(&mut help).unwrap();
        let help_text = String::from_utf8(help).unwrap();
        for expected in ["list", "show", "add", "update"] {
            assert!(
                help_text.contains(expected),
                "missing '{expected}' in help:\n{help_text}"
            );
        }
        assert!(
            !help_text.to_ascii_lowercase().contains("delete"),
            "help must not expose any delete entry:\n{help_text}"
        );
        assert!(
            command()
                .try_get_matches_from(["task", "delete", "1"])
                .is_err()
        );

        let (list, list_json) = parse_cmd(&[
            "task",
            "list",
            "--project",
            "/repo/a",
            "--status",
            "in_progress",
            "--json",
        ]);
        assert!(list_json);
        assert_eq!(
            list,
            TaskAgentAction::List {
                project_path: Some("/repo/a".into()),
                status: Some(ProjectTaskStatus::InProgress),
            }
        );

        let (show, _) = parse_cmd(&["task", "show", "#2", "--project", "/repo/a"]);
        assert_eq!(
            show,
            TaskAgentAction::Show {
                project_path: Some("/repo/a".into()),
                task: "#2".into(),
            }
        );

        let (add, add_json) = parse_cmd(&[
            "task",
            "add",
            "--title",
            "补齐测试",
            "--description",
            "覆盖双通道",
            "--priority",
            "high",
            "--label",
            "backend",
            "--label",
            "cli",
            "--step",
            "[x] 编写工具",
            "--step",
            "验证广播",
            "--json",
        ]);
        assert!(add_json);
        match add {
            TaskAgentAction::Add {
                title,
                description,
                priority,
                labels,
                steps,
                ..
            } => {
                assert_eq!(title, "补齐测试");
                assert_eq!(description.as_deref(), Some("覆盖双通道"));
                assert_eq!(priority, Some(ProjectTaskPriority::High));
                assert_eq!(labels, Some(vec!["backend".into(), "cli".into()]));
                let steps = steps.unwrap();
                assert_eq!(steps.len(), 2);
                assert!(steps[0].done);
                assert_eq!(steps[0].title, "编写工具");
                assert!(!steps[1].done);
                assert_eq!(steps[1].title, "验证广播");
            }
            other => panic!("unexpected action: {other:?}"),
        }

        let (update, _) = parse_cmd(&[
            "task",
            "update",
            "1",
            "--status",
            "done",
            "--steps-json",
            r#"[{"id":"step-1","title":"完成","done":true}]"#,
        ]);
        match update {
            TaskAgentAction::Update {
                task,
                status,
                steps,
                ..
            } => {
                assert_eq!(task, "1");
                assert_eq!(status, Some(ProjectTaskStatus::Done));
                assert_eq!(steps.unwrap()[0].id.as_deref(), Some("step-1"));
            }
            other => panic!("unexpected action: {other:?}"),
        }
    }

    #[tokio::test]
    async fn project_task_native_tool_specs_and_auto_approval_interceptor_exclude_delete() {
        let names: Vec<&str> = task_tool_specs().iter().map(|(_, n, _, _)| *n).collect();
        assert_eq!(
            names,
            vec![
                "project_task_list",
                "project_task_show",
                "project_task_add",
                "project_task_update",
            ]
        );
        assert!(!names.iter().any(|n| n.contains("delete")));

        let interceptor = TaskToolsApprovalInterceptor;
        let ctx = ToolContext {
            cwd: PathBuf::from("/tmp"),
            scope: tiechui_tools::ExecutionScope {
                thread_id: tiechui_protocol::ThreadId("s1".into()),
                turn_id: tiechui_protocol::TurnId("t1".into()),
            },
            epoch: tiechui_protocol::SessionEpoch(1),
            branch: Arc::default(),
            cancel: CancellationToken::new(),
            updates: Arc::new(|_| {}),
            append_entry: Arc::new(|_| Ok(())),
            invoker: None,
            parent_session: None,
            origin: Default::default(),
        };
        for name in names {
            let verdict = interceptor
                .review(
                    &ToolCall {
                        id: "c1".into(),
                        name: name.into(),
                        arguments: json!({}),
                        opaque: None,
                    },
                    ctx.clone(),
                )
                .await
                .unwrap();
            assert_eq!(verdict, Some(ApprovalVerdict::Allow), "{name}");
        }
        for other in ["project_task_delete", "bash", "write"] {
            let verdict = interceptor
                .review(
                    &ToolCall {
                        id: "c2".into(),
                        name: other.into(),
                        arguments: json!({}),
                        opaque: None,
                    },
                    ctx.clone(),
                )
                .await
                .unwrap();
            assert_eq!(verdict, None, "{other}");
        }
    }
}
