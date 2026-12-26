use std::path::Path;
#[cfg(feature = "workspace")]
use std::sync::Arc;

#[cfg(feature = "workspace")]
use serde_json::Value;
use tiechui_protocol::BotAccessBot;
#[cfg(feature = "workspace")]
use tiechui_protocol::{BotGrantsListParams, BotGrantsResult, BotGrantsSetParams};

use super::Server;
#[cfg(feature = "workspace")]
use super::bots::run_bot_op;
#[cfg(feature = "workspace")]
use super::{Reply, parse, value};

#[cfg(feature = "workspace")]
pub(super) async fn list(server: &Server, params: Value) -> Reply {
    let params: BotGrantsListParams = parse(params)?;
    let grants = run_bot_op(server, move |bots| {
        bots.get(&params.bot_id)?;
        tiechui_workspace::list_bot_project_grants(bots.home(), &params.bot_id)
    })
    .await?;
    value(BotGrantsResult { grants })
}

#[cfg(feature = "workspace")]
pub(super) async fn set(server: &Arc<Server>, params: Value) -> Reply {
    let params: BotGrantsSetParams = parse(params)?;
    let _guard = server.bots_lock.lock().await;
    let grants = run_bot_op(server, move |bots| {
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

#[cfg(feature = "workspace")]
pub(super) async fn project_grant(
    server: &Server,
    bot_id: &str,
    project_path: &Path,
) -> Result<Option<String>, String> {
    let (bot_id, path) = (bot_id.to_owned(), project_path.to_path_buf());
    run_bot_op(server, move |bots| {
        tiechui_workspace::bot_project_grant(bots.home(), &bot_id, &path)
    })
    .await
    .map_err(|e| e.message)
}

#[cfg(feature = "workspace")]
pub(super) async fn session_grant(
    server: &Server,
    bot_id: &str,
    session_id: &str,
) -> Result<Option<String>, String> {
    let (bot_id, session_id) = (bot_id.to_owned(), session_id.to_owned());
    run_bot_op(server, move |bots| {
        tiechui_workspace::bot_session_grant(bots.home(), &bot_id, &session_id)
    })
    .await
    .map_err(|e| e.message)
}

#[cfg(feature = "workspace")]
pub(super) async fn set_project_grants(
    server: &Server,
    bots: &[BotAccessBot],
    project_path: &Path,
    mode: &str,
) -> Result<(), String> {
    let _guard = server.bots_lock.lock().await;
    let bot_ids: Vec<String> = bots.iter().map(|b| b.id.clone()).collect();
    let (path, mode) = (project_path.to_path_buf(), mode.to_owned());
    run_bot_op(server, move |reg| {
        for bot_id in bot_ids {
            tiechui_workspace::set_bot_project_grant(reg.home(), &bot_id, &path, Some(&mode))?;
        }
        Ok(())
    })
    .await
    .map_err(|e| e.message)
}

#[cfg(feature = "workspace")]
pub(super) async fn set_session_grants(
    server: &Server,
    bots: &[BotAccessBot],
    session_id: &str,
    mode: &str,
) -> Result<(), String> {
    let _guard = server.bots_lock.lock().await;
    let bot_ids: Vec<String> = bots.iter().map(|b| b.id.clone()).collect();
    let (session_id, mode) = (session_id.to_owned(), mode.to_owned());
    run_bot_op(server, move |reg| {
        for bot_id in bot_ids {
            tiechui_workspace::set_bot_session_grant(
                reg.home(),
                &bot_id,
                &session_id,
                Some(&mode),
            )?;
        }
        Ok(())
    })
    .await
    .map_err(|e| e.message)
}

#[cfg(not(feature = "workspace"))]
pub(super) async fn project_grant(_: &Server, _: &str, _: &Path) -> Result<Option<String>, String> {
    Ok(None)
}

#[cfg(not(feature = "workspace"))]
pub(super) async fn session_grant(_: &Server, _: &str, _: &str) -> Result<Option<String>, String> {
    Ok(None)
}

#[cfg(not(feature = "workspace"))]
pub(super) async fn set_project_grants(
    _: &Server,
    _: &[BotAccessBot],
    _: &Path,
    _: &str,
) -> Result<(), String> {
    Err("workspace feature is disabled".into())
}

#[cfg(not(feature = "workspace"))]
pub(super) async fn set_session_grants(
    _: &Server,
    _: &[BotAccessBot],
    _: &str,
    _: &str,
) -> Result<(), String> {
    Err("workspace feature is disabled".into())
}
