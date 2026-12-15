use std::collections::HashMap;
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use serde_json::Value;
use tiechui_protocol::ThreadId;
#[cfg(feature = "workspace")]
use tiechui_protocol::project_tasks::{
    ProjectTask, ProjectTaskCreateParams, ProjectTaskCreator, ProjectTaskLinkedSession,
    ProjectTaskListParams, ProjectTaskUpdateParams, TaskGroupOrigin, TaskScope,
};
use tiechui_protocol::project_tasks::{
    ProjectTaskPriority, ProjectTaskStatus, ProjectTaskStepInput,
};
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

use super::bot_sessions::{
    constant_time_eq, generate_secret_token, read_request_line, reject_if_symlink,
    remove_file_quietly, validate_session_filename_id, write_private_temp,
};
use super::{Server, lock};
use crate::task_cli::{
    TASK_CREDENTIAL_VERSION, TaskAgentAction, TaskAgentScopeHint, TaskCaller, TaskCredentialHandle,
    TaskLoopbackRequest, TaskLoopbackResponse, TaskSessionBinding, TaskSessionCredential,
    TaskSessionHost, parse_priority_str, parse_scope_hint_str, parse_status_str,
};

const LOOPBACK_IO_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Clone)]
struct ActiveTaskCredential {
    lease_id: u64,
    token: String,
    session_id: String,
    cwd: PathBuf,
    runtime: String,
    file_path: PathBuf,
}

struct TaskLease {
    hub: Weak<TaskSessionHub>,
    thread_id: ThreadId,
    lease_id: u64,
    file_path: PathBuf,
    revoked: AtomicBool,
}

impl TaskCredentialHandle for TaskLease {
    fn revoke(&self) {
        if self.revoked.swap(true, Ordering::AcqRel) {
            return;
        }
        let should_delete = match self.hub.upgrade() {
            Some(hub) => hub.release_lease(&self.thread_id, self.lease_id),
            None => true,
        };
        if should_delete {
            remove_file_quietly(&self.file_path);
        }
    }
}

impl Drop for TaskLease {
    fn drop(&mut self) {
        self.revoke();
    }
}

pub(super) struct TaskSessionHub {
    home: PathBuf,
    server: Weak<Server>,
    self_weak: Weak<Self>,
    endpoint: Mutex<Option<SocketAddr>>,
    listener_task: Mutex<Option<JoinHandle<()>>>,
    active: Mutex<HashMap<ThreadId, ActiveTaskCredential>>,
    next_lease: AtomicU64,
}

impl TaskSessionHub {
    pub(super) fn new(home: PathBuf, server: Weak<Server>) -> Arc<Self> {
        Arc::new_cyclic(|self_weak| Self {
            home,
            server,
            self_weak: self_weak.clone(),
            endpoint: Mutex::new(None),
            listener_task: Mutex::new(None),
            active: Mutex::default(),
            next_lease: AtomicU64::new(1),
        })
    }

    pub(super) fn shutdown(&self) {
        if let Some(task) = lock(&self.listener_task).take() {
            task.abort();
        }
        *lock(&self.endpoint) = None;
        let drained: Vec<ActiveTaskCredential> =
            lock(&self.active).drain().map(|(_, cred)| cred).collect();
        for cred in drained {
            remove_file_quietly(&cred.file_path);
        }
    }

    fn release_lease(&self, thread_id: &ThreadId, lease_id: u64) -> bool {
        let mut active = lock(&self.active);
        if active
            .get(thread_id)
            .is_some_and(|c| c.lease_id == lease_id)
        {
            active.remove(thread_id);
            return true;
        }
        !active.contains_key(thread_id)
    }

    fn ensure_endpoint(&self) -> Result<SocketAddr, String> {
        let mut guard = lock(&self.endpoint);
        if let Some(addr) = *guard {
            return Ok(addr);
        }
        let handle = tokio::runtime::Handle::try_current()
            .map_err(|e| format!("missing tokio runtime for task endpoint: {e}"))?;
        let std_listener = std::net::TcpListener::bind(("127.0.0.1", 0))
            .map_err(|e| format!("bind task loopback listener: {e}"))?;
        std_listener
            .set_nonblocking(true)
            .map_err(|e| format!("configure task loopback listener: {e}"))?;
        let addr = std_listener
            .local_addr()
            .map_err(|e| format!("task loopback local_addr: {e}"))?;
        let _enter = handle.enter();
        let listener = TcpListener::from_std(std_listener)
            .map_err(|e| format!("adopt task loopback listener: {e}"))?;
        let task = handle.spawn(accept_loop(self.self_weak.clone(), listener));
        *lock(&self.listener_task) = Some(task);
        *guard = Some(addr);
        Ok(addr)
    }

    fn authenticate(&self, candidate: &str) -> Result<TaskCaller, String> {
        let active = lock(&self.active);
        let mut matched: Option<TaskCaller> = None;
        for cred in active.values() {
            if constant_time_eq(cred.token.as_bytes(), candidate.as_bytes()) {
                matched = Some(TaskCaller {
                    session_id: cred.session_id.clone(),
                    cwd: cred.cwd.clone(),
                    runtime: cred.runtime.clone(),
                });
            }
        }
        matched.ok_or_else(|| "unauthorized or revoked task session credential".into())
    }
}

impl Drop for TaskSessionHub {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[tiechui_plugin_api::async_trait]
impl TaskSessionHost for TaskSessionHub {
    fn issue_session_file(
        &self,
        session_id: &str,
        cwd: &Path,
        runtime: &str,
    ) -> Result<TaskSessionBinding, String> {
        let endpoint = self.ensure_endpoint()?;
        let lease_id = self.next_lease.fetch_add(1, Ordering::Relaxed);
        let token = generate_secret_token(lease_id)?;
        let cred = TaskSessionCredential {
            version: TASK_CREDENTIAL_VERSION,
            endpoint: endpoint.to_string(),
            token: token.clone(),
            session_id: session_id.to_owned(),
            runtime: runtime.to_owned(),
        };
        let run_dir = self.home.join("run");
        let file_path = write_task_credential_atomic(&run_dir, session_id, lease_id, &cred)?;
        let thread_id = ThreadId(session_id.to_owned());
        lock(&self.active).insert(
            thread_id.clone(),
            ActiveTaskCredential {
                lease_id,
                token,
                session_id: session_id.to_owned(),
                cwd: cwd.to_path_buf(),
                runtime: runtime.to_owned(),
                file_path: file_path.clone(),
            },
        );
        let lease = Arc::new(TaskLease {
            hub: self.self_weak.clone(),
            thread_id,
            lease_id,
            file_path: file_path.clone(),
            revoked: AtomicBool::new(false),
        });
        Ok(TaskSessionBinding {
            file_path,
            chui_exe: super::bots::resolve_chui_exe(),
            lease,
        })
    }

    async fn execute(
        &self,
        caller: TaskCaller,
        action: TaskAgentAction,
    ) -> Result<Value, String> {
        let server = self
            .server
            .upgrade()
            .ok_or_else(|| "app-server is shutting down".to_owned())?;
        server.touch();
        execute_action(&server, caller, action).await
    }
}

fn write_task_credential_atomic(
    run_dir: &Path,
    session_id: &str,
    lease_id: u64,
    cred: &TaskSessionCredential,
) -> Result<PathBuf, String> {
    validate_session_filename_id(session_id)?;
    tiechui_config::private::create_dir_all(run_dir)
        .map_err(|e| format!("{}: {e}", run_dir.display()))?;
    let target = run_dir.join(format!("task-session-{session_id}.json"));
    reject_if_symlink(&target)?;
    let tmp = run_dir.join(format!(
        ".task-session-{session_id}.tmp.{}.{lease_id}",
        std::process::id()
    ));
    let mut bytes = serde_json::to_vec(cred).map_err(|e| e.to_string())?;
    bytes.push(b'\n');
    write_private_temp(&tmp, &bytes)?;
    if let Err(err) = fs::rename(&tmp, &target) {
        remove_file_quietly(&tmp);
        return Err(format!("{}: {err}", target.display()));
    }
    Ok(target)
}

async fn accept_loop(hub: Weak<TaskSessionHub>, listener: TcpListener) {
    loop {
        let Ok((stream, _)) = listener.accept().await else {
            tokio::time::sleep(Duration::from_millis(25)).await;
            continue;
        };
        let Some(strong) = hub.upgrade() else {
            break;
        };
        tokio::spawn(serve_connection(strong, stream));
    }
}

async fn serve_connection(hub: Arc<TaskSessionHub>, mut stream: TcpStream) {
    let response = match handle_connection(&hub, &mut stream).await {
        Ok(result) => TaskLoopbackResponse {
            ok: true,
            result: Some(result),
            error: None,
        },
        Err(error) => TaskLoopbackResponse {
            ok: false,
            result: None,
            error: Some(error),
        },
    };
    if let Ok(mut line) = serde_json::to_string(&response) {
        line.push('\n');
        let _ = stream.write_all(line.as_bytes()).await;
        let _ = stream.flush().await;
    }
    let _ = stream.shutdown().await;
}

async fn handle_connection(hub: &TaskSessionHub, stream: &mut TcpStream) -> Result<Value, String> {
    let line = tokio::time::timeout(LOOPBACK_IO_TIMEOUT, read_request_line(stream, "task"))
        .await
        .map_err(|_| "task loopback request timed out".to_owned())??;
    let req: TaskLoopbackRequest =
        serde_json::from_str(&line).map_err(|e| format!("invalid task request: {e}"))?;
    let caller = hub.authenticate(&req.token)?;
    let action = parse_loopback_action(&req.method, &req.params)?;
    hub.execute(caller, action).await
}

fn opt_param_str(params: &Value, key: &str) -> Result<Option<String>, String> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(format!("'{key}' must be a string")),
    }
}

fn req_param_task_ref(params: &Value) -> Result<String, String> {
    for key in ["task", "task_id"] {
        match params.get(key) {
            Some(Value::String(s)) if !s.trim().is_empty() => return Ok(s.trim().to_owned()),
            Some(Value::Number(n)) if n.as_u64().is_some_and(|v| v >= 1) => {
                return Ok(n.to_string());
            }
            _ => {}
        }
    }
    if let Some(num) = params.get("number").and_then(Value::as_u64) {
        if num == 0 {
            return Err("task number must be >= 1".into());
        }
        return Ok(num.to_string());
    }
    Err("missing required task reference ('task', 'task_id', or 'number')".into())
}

fn parse_opt_scope(params: &Value) -> Result<Option<TaskAgentScopeHint>, String> {
    opt_param_str(params, "scope")?
        .as_deref()
        .map(parse_scope_hint_str)
        .transpose()
}

fn parse_opt_status(params: &Value) -> Result<Option<ProjectTaskStatus>, String> {
    opt_param_str(params, "status")?
        .as_deref()
        .map(parse_status_str)
        .transpose()
}

fn parse_opt_priority(params: &Value) -> Result<Option<ProjectTaskPriority>, String> {
    opt_param_str(params, "priority")?
        .as_deref()
        .map(parse_priority_str)
        .transpose()
}

fn parse_opt_labels(params: &Value) -> Result<Option<Vec<String>>, String> {
    match params.get("labels") {
        None | Some(Value::Null) => Ok(None),
        Some(v) => serde_json::from_value(v.clone())
            .map(Some)
            .map_err(|e| format!("invalid labels: {e}")),
    }
}

fn parse_opt_steps(params: &Value) -> Result<Option<Vec<ProjectTaskStepInput>>, String> {
    match params.get("steps") {
        None | Some(Value::Null) => Ok(None),
        Some(v) => serde_json::from_value(v.clone())
            .map(Some)
            .map_err(|e| format!("invalid steps: {e}")),
    }
}

fn parse_loopback_action(method: &str, params: &Value) -> Result<TaskAgentAction, String> {
    if !params.is_null() && !params.is_object() {
        return Err("task request params must be a JSON object".into());
    }
    match method {
        "tasks/list" => Ok(TaskAgentAction::List {
            scope: parse_opt_scope(params)?,
            project_path: opt_param_str(params, "project_path")?,
            status: parse_opt_status(params)?,
        }),
        "tasks/get" => Ok(TaskAgentAction::Show {
            scope: parse_opt_scope(params)?,
            project_path: opt_param_str(params, "project_path")?,
            task: req_param_task_ref(params)?,
        }),
        "tasks/create" => {
            let title = opt_param_str(params, "title")?
                .ok_or_else(|| "missing required field 'title'".to_owned())?;
            Ok(TaskAgentAction::Add {
                scope: parse_opt_scope(params)?,
                project_path: opt_param_str(params, "project_path")?,
                title,
                description: opt_param_str(params, "description")?,
                status: parse_opt_status(params)?,
                priority: parse_opt_priority(params)?,
                labels: parse_opt_labels(params)?,
                steps: parse_opt_steps(params)?,
            })
        }
        "tasks/update" => Ok(TaskAgentAction::Update {
            scope: parse_opt_scope(params)?,
            project_path: opt_param_str(params, "project_path")?,
            task: req_param_task_ref(params)?,
            title: opt_param_str(params, "title")?,
            description: opt_param_str(params, "description")?,
            status: parse_opt_status(params)?,
            priority: parse_opt_priority(params)?,
            labels: parse_opt_labels(params)?,
            steps: parse_opt_steps(params)?,
        }),
        "tasks/delete" => Err(
            "tasks/delete is not permitted for agent task credentials; permanent task deletion is user-only"
                .into(),
        ),
        other => Err(format!(
            "method '{other}' is not permitted for agent task credentials"
        )),
    }
}

#[cfg(not(feature = "workspace"))]
async fn execute_action(
    _server: &Arc<Server>,
    _caller: TaskCaller,
    _action: TaskAgentAction,
) -> Result<Value, String> {
    Err("workspace feature is disabled".into())
}

#[cfg(feature = "workspace")]
async fn execute_action(
    server: &Arc<Server>,
    caller: TaskCaller,
    action: TaskAgentAction,
) -> Result<Value, String> {
    let ws = server.workspace.clone();
    let home = server.home.clone();
    let (value, changed) = tokio::task::spawn_blocking(move || {
        let store = ws.project_tasks().map_err(|e| e.message)?;
        execute_action_sync(&home, store, &caller, action)
    })
    .await
    .map_err(|e| e.to_string())??;
    if let Some((scope, tasks)) = changed {
        super::tasks::notify_tasks_changed(server, scope, tasks);
    }
    Ok(value)
}

#[cfg(feature = "workspace")]
enum CallerScope {
    Project {
        root: String,
    },
    Bot {
        bot_id: String,
        open_roots: Vec<String>,
    },
    BotGroupMember {
        bot_id: String,
        origin: TaskGroupOrigin,
        open_roots: Vec<String>,
    },
}

#[cfg(feature = "workspace")]
struct ResolvedTarget {
    scope: TaskScope,
    auto_link: bool,
    group_origin: Option<TaskGroupOrigin>,
    creator_bot_id: Option<String>,
}

#[cfg(feature = "workspace")]
fn load_normalized_open_roots(
    home: &Path,
    store: &tiechui_workspace::ProjectTaskStore,
) -> Result<Vec<String>, String> {
    let entries = tiechui_workspace::load_bot_open_projects(home).map_err(|e| e.message)?;
    let mut open_roots = Vec::with_capacity(entries.len());
    for entry in entries {
        if let Ok(normalized) = store.normalize_project_path(&entry.path)
            && !open_roots.iter().any(|existing: &String| {
                tiechui_workspace::paths_equal(Path::new(existing), Path::new(&normalized))
            })
        {
            open_roots.push(normalized);
        }
    }
    Ok(open_roots)
}

#[cfg(feature = "workspace")]
fn validate_open_project_path(
    store: &tiechui_workspace::ProjectTaskStore,
    open_roots: &[String],
    raw: &str,
) -> Result<String, String> {
    let normalized = store.normalize_project_path(raw).map_err(|e| e.message)?;
    if !open_roots
        .iter()
        .any(|allowed| tiechui_workspace::paths_equal(Path::new(allowed), Path::new(&normalized)))
    {
        return Err(format!(
            "project scope violation: '{normalized}' is not in this host's opened projects list"
        ));
    }
    Ok(normalized)
}

#[cfg(feature = "workspace")]
impl CallerScope {
    fn resolve(
        home: &Path,
        store: &tiechui_workspace::ProjectTaskStore,
        caller: &TaskCaller,
    ) -> Result<Self, String> {
        if let Some(bot) = super::bot_sessions::resolve_bot(home, &caller.cwd) {
            let open_roots = load_normalized_open_roots(home, store)?;
            let sid = ThreadId(caller.session_id.clone());
            let origin = tiechui_workspace::bot_session_origin(home, &bot.id, Some(&sid))
                .map_err(|e| e.message)?;
            return match origin {
                tiechui_workspace::BotSessionOrigin::Group(origin) => Ok(Self::BotGroupMember {
                    bot_id: bot.id,
                    origin,
                    open_roots,
                }),
                tiechui_workspace::BotSessionOrigin::Chat(_)
                | tiechui_workspace::BotSessionOrigin::Unavailable => Ok(Self::Bot {
                    bot_id: bot.id,
                    open_roots,
                }),
            };
        }
        let cwd_str = caller
            .cwd
            .to_str()
            .ok_or_else(|| "session cwd is not valid UTF-8".to_owned())?;
        let root = store
            .normalize_project_path(cwd_str)
            .map_err(|e| e.message)?;
        Ok(Self::Project { root })
    }

    fn resolve_single_target(
        &self,
        store: &tiechui_workspace::ProjectTaskStore,
        scope_hint: Option<TaskAgentScopeHint>,
        requested_project: Option<&str>,
    ) -> Result<ResolvedTarget, String> {
        match self {
            Self::Project { root } => {
                if matches!(
                    scope_hint,
                    Some(TaskAgentScopeHint::Bot | TaskAgentScopeHint::Group)
                ) {
                    return Err(
                        "scope violation: project session cannot access bot or group tasks".into(),
                    );
                }
                if let Some(raw) = requested_project {
                    let normalized = store.normalize_project_path(raw).map_err(|e| e.message)?;
                    if !tiechui_workspace::paths_equal(Path::new(&normalized), Path::new(root)) {
                        return Err(format!(
                            "project scope violation: session is locked to '{root}', refusing access to '{normalized}'"
                        ));
                    }
                }
                Ok(ResolvedTarget {
                    scope: TaskScope::Project {
                        project_path: root.clone(),
                    },
                    auto_link: true,
                    group_origin: None,
                    creator_bot_id: None,
                })
            }
            Self::Bot { bot_id, open_roots } => {
                if scope_hint == Some(TaskAgentScopeHint::Group) {
                    return Err(
                        "scope violation: single Bot session is not a Bot Group member session"
                            .into(),
                    );
                }
                if scope_hint == Some(TaskAgentScopeHint::Bot) && requested_project.is_some() {
                    return Err("cannot combine scope 'bot' with project_path".into());
                }
                if let Some(raw) = requested_project {
                    let normalized = validate_open_project_path(store, open_roots, raw)?;
                    return Ok(ResolvedTarget {
                        scope: TaskScope::Project {
                            project_path: normalized,
                        },
                        auto_link: false,
                        group_origin: None,
                        creator_bot_id: Some(bot_id.clone()),
                    });
                }
                if scope_hint == Some(TaskAgentScopeHint::Project) {
                    return Err(
                        "Bot session must specify project_path when scope is 'project'".into(),
                    );
                }
                Ok(ResolvedTarget {
                    scope: TaskScope::Bot {
                        bot_id: bot_id.clone(),
                    },
                    auto_link: true,
                    group_origin: None,
                    creator_bot_id: Some(bot_id.clone()),
                })
            }
            Self::BotGroupMember {
                bot_id,
                origin,
                open_roots,
            } => {
                if matches!(
                    scope_hint,
                    Some(TaskAgentScopeHint::Bot | TaskAgentScopeHint::Group)
                ) && requested_project.is_some()
                {
                    return Err("cannot combine scope 'bot' or 'group' with project_path".into());
                }
                if let Some(raw) = requested_project {
                    let normalized = validate_open_project_path(store, open_roots, raw)?;
                    return Ok(ResolvedTarget {
                        scope: TaskScope::Project {
                            project_path: normalized,
                        },
                        auto_link: false,
                        group_origin: Some(origin.clone()),
                        creator_bot_id: Some(bot_id.clone()),
                    });
                }
                if scope_hint == Some(TaskAgentScopeHint::Project) {
                    return Err(
                        "Bot Group session must specify project_path when scope is 'project'"
                            .into(),
                    );
                }
                if scope_hint == Some(TaskAgentScopeHint::Bot) {
                    return Ok(ResolvedTarget {
                        scope: TaskScope::Bot {
                            bot_id: bot_id.clone(),
                        },
                        auto_link: false,
                        group_origin: None,
                        creator_bot_id: Some(bot_id.clone()),
                    });
                }
                Ok(ResolvedTarget {
                    scope: TaskScope::BotGroup {
                        group_id: origin.group_id.clone(),
                    },
                    auto_link: false,
                    group_origin: Some(origin.clone()),
                    creator_bot_id: Some(bot_id.clone()),
                })
            }
        }
    }

    fn resolve_list_scopes(
        &self,
        store: &tiechui_workspace::ProjectTaskStore,
        scope_hint: Option<TaskAgentScopeHint>,
        requested_project: Option<&str>,
    ) -> Result<Vec<TaskScope>, String> {
        if scope_hint == Some(TaskAgentScopeHint::Project) && requested_project.is_none() {
            match self {
                Self::Bot { open_roots, .. } | Self::BotGroupMember { open_roots, .. } => {
                    return Ok(open_roots
                        .iter()
                        .cloned()
                        .map(|project_path| TaskScope::Project { project_path })
                        .collect());
                }
                Self::Project { .. } => {}
            }
        }
        Ok(vec![
            self.resolve_single_target(store, scope_hint, requested_project)?
                .scope,
        ])
    }
}

#[cfg(feature = "workspace")]
fn build_linked_session(home: &Path, caller: &TaskCaller) -> ProjectTaskLinkedSession {
    let wt = tiechui_workspace::session_worktree(home, &caller.cwd);
    ProjectTaskLinkedSession {
        session_id: ThreadId(caller.session_id.clone()),
        worktree_path: wt.as_ref().map(|w| w.path.clone()),
        branch: wt.map(|w| w.branch),
    }
}

#[cfg(feature = "workspace")]
type ActionSyncResult = (Value, Option<(TaskScope, Vec<ProjectTask>)>);

#[cfg(feature = "workspace")]
fn execute_action_sync(
    home: &Path,
    store: &tiechui_workspace::ProjectTaskStore,
    caller: &TaskCaller,
    action: TaskAgentAction,
) -> Result<ActionSyncResult, String> {
    let caller_scope = CallerScope::resolve(home, store, caller)?;
    match action {
        TaskAgentAction::List {
            scope,
            project_path,
            status,
        } => {
            let scopes = caller_scope.resolve_list_scopes(store, scope, project_path.as_deref())?;
            let mut tasks = if scopes.is_empty() {
                Vec::new()
            } else {
                store
                    .list(&ProjectTaskListParams {
                        scopes: Some(scopes),
                        ..Default::default()
                    })
                    .map_err(|e| e.message)?
            };
            if let Some(expected) = status {
                tasks.retain(|t| t.status == expected);
            }
            let val = serde_json::to_value(tasks).map_err(|e| e.to_string())?;
            Ok((val, None))
        }
        TaskAgentAction::Show {
            scope,
            project_path,
            task,
        } => {
            let target =
                caller_scope.resolve_single_target(store, scope, project_path.as_deref())?;
            let found = store
                .get_by_ref_in_scope(&target.scope, &task)
                .map_err(|e| e.message)?;
            let val = serde_json::to_value(found).map_err(|e| e.to_string())?;
            Ok((val, None))
        }
        TaskAgentAction::Add {
            scope,
            project_path,
            title,
            description,
            status,
            priority,
            labels,
            steps,
        } => {
            let target =
                caller_scope.resolve_single_target(store, scope, project_path.as_deref())?;
            if target.scope.is_bot_related() && !super::bots::bots_enabled_for_home(home) {
                return Err("当前主机已停用 Bot，请在「设置 → Bots」重新开启。".into());
            }
            let linked_sessions = target
                .auto_link
                .then(|| vec![build_linked_session(home, caller)]);
            let mutation = store
                .create(&ProjectTaskCreateParams {
                    scope: Some(target.scope),
                    project_path: None,
                    title,
                    description,
                    status,
                    priority,
                    labels,
                    steps,
                    created_by: Some(ProjectTaskCreator::Agent {
                        session_id: ThreadId(caller.session_id.clone()),
                        runtime: caller.runtime.clone(),
                        bot_id: target.creator_bot_id,
                    }),
                    linked_sessions,
                    group_origin: target.group_origin,
                })
                .map_err(|e| e.message)?;
            let val = serde_json::to_value(mutation.task).map_err(|e| e.to_string())?;
            Ok((val, Some((mutation.scope, mutation.tasks))))
        }
        TaskAgentAction::Update {
            scope,
            project_path,
            task,
            title,
            description,
            status,
            priority,
            labels,
            steps,
        } => {
            let target =
                caller_scope.resolve_single_target(store, scope, project_path.as_deref())?;
            if target.scope.is_bot_related() && !super::bots::bots_enabled_for_home(home) {
                return Err("当前主机已停用 Bot，请在「设置 → Bots」重新开启。".into());
            }
            let mutation = store
                .update(&ProjectTaskUpdateParams {
                    scope: Some(target.scope),
                    project_path: None,
                    task_id: task,
                    title,
                    description,
                    status,
                    priority,
                    labels,
                    steps,
                })
                .map_err(|e| e.message)?;
            let val = serde_json::to_value(mutation.task).map_err(|e| e.to_string())?;
            Ok((val, Some((mutation.scope, mutation.tasks))))
        }
    }
}
