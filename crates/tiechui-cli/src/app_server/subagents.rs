//! `subagents/read`: replays a native subagent's child session for clients.

use std::path::Path;
use std::sync::Arc;

use serde_json::Value;
use tiechui_module_subagents::child_session_path;
use tiechui_protocol::Turn;
use tiechui_protocol::app::SubagentReadParams;
use tiechui_session::SessionStore;
use tokio_util::sync::CancellationToken;

use super::{Reply, Server, blocking, invalid, parse, value};

pub(super) fn handles(method: &str) -> bool {
    method == "subagents/read"
}

pub(super) async fn handle(server: &Arc<Server>, params: Value) -> Reply {
    let params: SubagentReadParams = parse(params)?;
    let path = child_session_path(&server.home, &params.thread_id.0, &params.agent_id)
        .map_err(|error| invalid(error.0))?
        .ok_or_else(|| invalid("thread_id and agent_id are required"))?;
    value(blocking(move |cancel| read(&path, cancel)).await?)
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
