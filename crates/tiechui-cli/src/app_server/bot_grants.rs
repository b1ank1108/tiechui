use std::path::Path;
use std::sync::Arc;

use serde_json::Value;
use tiechui_protocol::{BotGrantsListParams, BotGrantsResult, BotGrantsSetParams};

use super::{Reply, Server, parse, value};

pub(super) async fn list(server: &Server, params: Value) -> Reply {
    let params: BotGrantsListParams = parse(params)?;
    let grants = super::bots::run_bot_op(server, move |bots| {
        bots.get(&params.bot_id)?;
        tiechui_workspace::list_bot_project_grants(bots.home(), &params.bot_id)
    })
    .await?;
    value(BotGrantsResult { grants })
}

pub(super) async fn set(server: &Arc<Server>, params: Value) -> Reply {
    let params: BotGrantsSetParams = parse(params)?;
    let _guard = server.bots_lock.lock().await;
    let grants = super::bots::run_bot_op(server, move |bots| {
        tiechui_workspace::set_bot_project_grant(
            bots.home(),
            &params.bot_id,
            Path::new(&params.project_path),
            params.permission_mode.as_deref(),
        )
    })
    .await?;
    value(BotGrantsResult { grants })
}
