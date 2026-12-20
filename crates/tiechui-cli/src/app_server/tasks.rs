use std::sync::Arc;

use serde_json::Value;
#[cfg(feature = "workspace")]
use tiechui_protocol::project_tasks::{
    ProjectTask, ProjectTaskCreateParams, ProjectTaskDeleteParams, ProjectTaskGetParams,
    ProjectTaskLinkSessionParams, ProjectTaskListParams, ProjectTaskReorderParams,
    ProjectTaskResolvePathsParams, ProjectTaskUnlinkSessionParams, ProjectTaskUpdateParams,
    ProjectTasksChanged, TaskScope,
};

#[cfg(not(feature = "workspace"))]
use super::{Reply, Server};
#[cfg(feature = "workspace")]
use super::{Reply, Server, failure, internal, invalid, parse, value};

pub(super) fn handles(method: &str) -> bool {
    matches!(
        method,
        "tasks/resolve_paths"
            | "tasks/list"
            | "tasks/get"
            | "tasks/create"
            | "tasks/update"
            | "tasks/reorder"
            | "tasks/delete"
            | "tasks/link_session"
            | "tasks/unlink_session"
    )
}

pub(super) async fn handle(server: &Arc<Server>, method: &str, params: Value) -> Reply {
    #[cfg(not(feature = "workspace"))]
    {
        let _ = (server, method, params);
        Err(super::internal("workspace feature is disabled"))
    }
    #[cfg(feature = "workspace")]
    match method {
        "tasks/resolve_paths" => resolve_paths(server, params).await,
        "tasks/list" => list(server, params).await,
        "tasks/get" => get(server, params).await,
        "tasks/create" => create(server, params).await,
        "tasks/update" => update(server, params).await,
        "tasks/reorder" => reorder(server, params).await,
        "tasks/delete" => delete(server, params).await,
        "tasks/link_session" => link_session(server, params).await,
        "tasks/unlink_session" => unlink_session(server, params).await,
        _ => Err(failure(-32601, format!("unknown method {method}"))),
    }
}

#[cfg(feature = "workspace")]
fn map_task_err(error: tiechui_workspace::ProjectTaskError) -> tiechui_protocol::rpc::Error {
    match error.kind {
        tiechui_workspace::ProjectTaskErrorKind::InvalidInput
        | tiechui_workspace::ProjectTaskErrorKind::NotFound => invalid(error.message),
        tiechui_workspace::ProjectTaskErrorKind::Internal => internal(error.message),
    }
}

#[cfg(feature = "workspace")]
fn require_scope_writable(
    server: &Server,
    scope: Option<&TaskScope>,
) -> Result<(), tiechui_protocol::rpc::Error> {
    if scope.is_some_and(TaskScope::is_bot_related) {
        super::bots::require_bots_enabled(server)?;
    }
    Ok(())
}

#[cfg(feature = "workspace")]
async fn run_tasks_op<T: Send + 'static>(
    server: &Server,
    work: impl FnOnce(&tiechui_workspace::ProjectTaskStore) -> tiechui_workspace::ProjectTaskResult<T>
    + Send
    + 'static,
) -> Result<T, tiechui_protocol::rpc::Error> {
    let ws = server.workspace.clone();
    tokio::task::spawn_blocking(move || work(ws.project_tasks()?))
        .await
        .map_err(internal)?
        .map_err(map_task_err)
}

#[cfg(feature = "workspace")]
pub(super) fn notify_tasks_changed(
    server: &Arc<Server>,
    scope: TaskScope,
    tasks: Vec<ProjectTask>,
) {
    let project_path = scope.project_path().map(str::to_owned);
    server.notify(
        "tasks/changed",
        ProjectTasksChanged {
            scope,
            project_path,
            tasks,
        },
    );
}

#[cfg(feature = "workspace")]
async fn resolve_paths(server: &Arc<Server>, params: Value) -> Reply {
    let params: ProjectTaskResolvePathsParams = if params.is_null() {
        ProjectTaskResolvePathsParams::default()
    } else {
        parse(params)?
    };
    let resolved = run_tasks_op(server, move |store| store.resolve_paths(&params)).await?;
    value(resolved)
}

#[cfg(feature = "workspace")]
async fn list(server: &Arc<Server>, params: Value) -> Reply {
    let params: ProjectTaskListParams = if params.is_null() {
        ProjectTaskListParams::default()
    } else {
        parse(params)?
    };
    let tasks = run_tasks_op(server, move |store| store.list(&params)).await?;
    value(tasks)
}

#[cfg(feature = "workspace")]
async fn get(server: &Arc<Server>, params: Value) -> Reply {
    let params: ProjectTaskGetParams = parse(params)?;
    let task = run_tasks_op(server, move |store| store.get(&params)).await?;
    value(task)
}

#[cfg(feature = "workspace")]
async fn create(server: &Arc<Server>, params: Value) -> Reply {
    let params: ProjectTaskCreateParams = parse(params)?;
    require_scope_writable(server, params.scope.as_ref())?;
    let mutation = run_tasks_op(server, move |store| store.create(&params)).await?;
    if mutation.changed {
        notify_tasks_changed(server, mutation.scope, mutation.tasks);
    }
    value(mutation.task)
}

#[cfg(feature = "workspace")]
async fn update(server: &Arc<Server>, params: Value) -> Reply {
    let params: ProjectTaskUpdateParams = parse(params)?;
    require_scope_writable(server, params.scope.as_ref())?;
    let mutation = run_tasks_op(server, move |store| store.update(&params)).await?;
    if mutation.changed {
        notify_tasks_changed(server, mutation.scope, mutation.tasks);
    }
    value(mutation.task)
}

#[cfg(feature = "workspace")]
async fn reorder(server: &Arc<Server>, params: Value) -> Reply {
    let params: ProjectTaskReorderParams = parse(params)?;
    require_scope_writable(server, params.scope.as_ref())?;
    let result = run_tasks_op(server, move |store| store.reorder(&params)).await?;
    if result.changed {
        notify_tasks_changed(server, result.scope, result.tasks.clone());
    }
    value(result.tasks)
}

#[cfg(feature = "workspace")]
async fn delete(server: &Arc<Server>, params: Value) -> Reply {
    let params: ProjectTaskDeleteParams = parse(params)?;
    require_scope_writable(server, params.scope.as_ref())?;
    let (result, tasks) = run_tasks_op(server, move |store| store.delete(&params)).await?;
    notify_tasks_changed(server, result.scope.clone(), tasks);
    value(result)
}

#[cfg(feature = "workspace")]
async fn link_session(server: &Arc<Server>, params: Value) -> Reply {
    let params: ProjectTaskLinkSessionParams = parse(params)?;
    require_scope_writable(server, params.scope.as_ref())?;
    let mutation = run_tasks_op(server, move |store| store.link_session(&params)).await?;
    if mutation.changed {
        notify_tasks_changed(server, mutation.scope, mutation.tasks);
    }
    value(mutation.task)
}

#[cfg(feature = "workspace")]
async fn unlink_session(server: &Arc<Server>, params: Value) -> Reply {
    let params: ProjectTaskUnlinkSessionParams = parse(params)?;
    require_scope_writable(server, params.scope.as_ref())?;
    let mutation = run_tasks_op(server, move |store| store.unlink_session(&params)).await?;
    if mutation.changed {
        notify_tasks_changed(server, mutation.scope, mutation.tasks);
    }
    value(mutation.task)
}
