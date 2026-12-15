//! `subagents/read` and `subagents/send`: read persisted child turns and send direct follow-ups.

use std::path::Path;
use std::sync::Arc;

use serde_json::Value;
use tiechui_module_subagents::child_session_path;
use tiechui_protocol::Turn;
use tiechui_protocol::app::{SubagentReadParams, SubagentSendParams, SubagentSendResult};
use tiechui_session::SessionStore;
use tokio_util::sync::CancellationToken;

use super::{Reply, Server, blocking, failure, invalid, parse, value};

pub(super) fn handles(method: &str) -> bool {
    matches!(method, "subagents/read" | "subagents/send")
}

pub(super) async fn handle(server: &Arc<Server>, method: &str, params: Value) -> Reply {
    match method {
        "subagents/read" => handle_read(server, params).await,
        "subagents/send" => handle_send(server, params).await,
        _ => Err(failure(-32601, format!("unknown method {method}"))),
    }
}

async fn handle_read(server: &Arc<Server>, params: Value) -> Reply {
    let params: SubagentReadParams = parse(params)?;
    let path = child_session_path(&server.home, &params.thread_id.0, &params.agent_id)
        .map_err(|error| invalid(error.0))?
        .ok_or_else(|| invalid("thread_id and agent_id are required"))?;
    value(blocking(move |cancel| read(&path, cancel)).await?)
}

async fn handle_send(server: &Arc<Server>, params: Value) -> Reply {
    let params: SubagentSendParams = parse(params)?;
    if params.agent_id.trim().is_empty() || params.message.trim().is_empty() {
        return Err(invalid("agent_id and message are required"));
    }
    let live = server.live(&params.thread_id)?;
    if let Some(handle) = &live.subagents {
        let (agent_id, status) = handle
            .send_direct(
                &params.thread_id.0,
                live.cwd.clone(),
                &params.agent_id,
                &params.message,
                params.wake_parent,
            )
            .await
            .map_err(|err| invalid(err.0))?;
        return value(SubagentSendResult {
            agent_id,
            status: status.to_owned(),
        });
    }
    let (agent_id, status) = server
        .builtin_mcp
        .direct_send(
            &params.thread_id,
            live.cwd.clone(),
            &params.agent_id,
            &params.message,
            params.wake_parent,
        )
        .await
        .map_err(invalid)?;
    value(SubagentSendResult { agent_id, status })
}

fn read(path: &Path, cancel: &CancellationToken) -> Result<Vec<Turn>, String> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    let store = SessionStore::open_read_only(path, cancel).map_err(|e| e.to_string())?;
    match store.header().runtime.as_deref() {
        None | Some(tiechui_protocol::DEFAULT_RUNTIME) => tiechui_core::child_turns(&store),
        Some(_) => Ok(tiechui_runtime::turns(&store)),
    }
}
