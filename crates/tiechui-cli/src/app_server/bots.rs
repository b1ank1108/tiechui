#[cfg(feature = "workspace")]
use std::cmp::Reverse;
#[cfg(feature = "workspace")]
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::Value;
#[cfg(feature = "workspace")]
use tiechui_model::{ModelId, ReasoningLevel};
#[cfg(feature = "workspace")]
use tiechui_protocol::app::{
    BOTS_DISABLED_CODE, BotCreateParams, BotDeleteParams, BotListParams, BotRecord,
    BotResetHomeParams, BotResetHomeResult, BotSessionDefaults, BotUpdateParams, BotsChanged,
    LiveState, SessionMarks, SessionSummary,
};
use tiechui_protocol::rpc;
use tiechui_protocol::{DEFAULT_RUNTIME, RuntimeOptions, ThinkingLevel};
#[cfg(feature = "workspace")]
use tiechui_protocol::{ThreadId, Turn, TurnStatus};
#[cfg(feature = "workspace")]
use tiechui_session::{EntryKind, ModelRef, SessionStore, Summary};
#[cfg(feature = "workspace")]
use tokio_util::sync::CancellationToken;

#[cfg(feature = "workspace")]
use super::{
    Live, blocking, failure, internal, lock, move_session_to_trash, orchestration_notices, parse,
    value,
};
use super::{Reply, Server, invalid};

pub(super) const BOTS_DISABLED_ERR: &str = "当前主机已停用 Bot，请在「设置 → Bots」重新开启。";

#[cfg(feature = "workspace")]
const MAIN_CHAT_TITLE: &str = "主对话";

const HANDLED_METHODS: &[&str] = &[
    "bots/list",
    "bots/create",
    "bots/update",
    "bots/reset_home",
    "bots/delete",
    "bots/grants_list",
    "bots/grants_set",
    "bots/memory_undo",
];

pub(super) fn handles(method: &str) -> bool {
    HANDLED_METHODS.contains(&method)
}

#[cfg(feature = "workspace")]
async fn handle_aux(server: &Arc<Server>, method: &str, params: Value) -> Reply {
    match method {
        "bots/grants_list" => super::bot_grants::list(server, params).await,
        "bots/grants_set" => super::bot_grants::set(server, params).await,
        "bots/memory_undo" => super::bot_memory::undo(server, params).await,
        _ => Err(failure(-32601, format!("unknown method {method}"))),
    }
}

pub(super) async fn handle(server: &Arc<Server>, method: &str, params: Value) -> Reply {
    #[cfg(not(feature = "workspace"))]
    {
        let _ = (server, method, params);
        Err(super::internal("workspace feature is disabled"))
    }
    #[cfg(feature = "workspace")]
    match method {
        "bots/list" => list(server, params).await,
        "bots/create" => create(server, params).await,
        "bots/update" => update(server, params).await,
        "bots/reset_home" => reset_home(server, params).await,
        "bots/delete" => delete(server, params).await,
        _ => handle_aux(server, method, params).await,
    }
}

pub(super) fn bots_enabled_for_home(home: &Path) -> bool {
    crate::setup::user_config(&home.join("config.toml"))
        .map(|cfg| cfg.bots.enabled)
        .unwrap_or(true)
}

#[cfg(feature = "workspace")]
pub(super) fn require_bots_enabled(server: &Server) -> Result<(), rpc::Error> {
    if !bots_enabled_for_home(&server.home) {
        return Err(failure(BOTS_DISABLED_CODE, BOTS_DISABLED_ERR));
    }
    Ok(())
}

#[cfg(feature = "workspace")]
pub(super) fn map_bot_err(error: tiechui_workspace::BotError) -> rpc::Error {
    match error.kind {
        tiechui_workspace::BotErrorKind::InvalidInput
        | tiechui_workspace::BotErrorKind::Conflict => invalid(error.message),
        tiechui_workspace::BotErrorKind::Internal => internal(error.message),
    }
}

#[cfg(feature = "workspace")]
pub(super) async fn run_bot_op<T: Send + 'static>(
    server: &Server,
    work: impl FnOnce(&tiechui_workspace::BotRegistry) -> tiechui_workspace::BotResult<T>
    + Send
    + 'static,
) -> Result<T, rpc::Error> {
    let ws = server.workspace.clone();
    tokio::task::spawn_blocking(move || work(ws.bots()?))
        .await
        .map_err(internal)?
        .map_err(map_bot_err)
}

pub(super) fn resolve_chui_exe() -> PathBuf {
    let Ok(exe) = std::env::current_exe() else {
        return PathBuf::from("chui");
    };
    let is_chui = exe
        .file_stem()
        .and_then(|s| s.to_str())
        .is_some_and(|stem| stem == "chui" || stem == "tiechui");
    if is_chui {
        return exe;
    }
    let bin_name = if cfg!(windows) { "chui.exe" } else { "chui" };
    if let Some(sibling) = exe
        .parent()
        .and_then(std::path::Path::parent)
        .map(|d| d.join(bin_name))
        && sibling.is_file()
    {
        return sibling;
    }
    exe
}

pub(super) fn validate_session_defaults(
    server: &Server,
    runtime: &str,
    model: Option<&str>,
    thinking: Option<ThinkingLevel>,
    options: Option<&RuntimeOptions>,
) -> Result<(), rpc::Error> {
    let caps = server
        .runtimes
        .capabilities(runtime)
        .ok_or_else(|| invalid(format!("unknown runtime {runtime}")))?;
    super::validate_option_capabilities(runtime, caps, thinking, options)?;
    if runtime == DEFAULT_RUNTIME
        && let Some(model) = model.map(str::trim).filter(|s| !s.is_empty())
    {
        crate::exec::parse_model(model).map_err(|(_, msg)| invalid(msg))?;
    }
    Ok(())
}

#[cfg(feature = "workspace")]
pub(super) async fn broadcast_bots_changed(server: &Arc<Server>) -> Result<(), rpc::Error> {
    let ws = server.workspace.clone();
    let home = server.home.clone();
    let (bots, bots_enabled) = blocking(move |_| {
        let bots = ws.bots().and_then(|b| b.list()).map_err(|e| e.message)?;
        let bots_enabled = bots_enabled_for_home(&home);
        Ok((bots, bots_enabled))
    })
    .await?;
    server.notify("bots/changed", BotsChanged { bots, bots_enabled });
    Ok(())
}

#[cfg(feature = "workspace")]
pub(super) async fn maybe_complete_first_run(
    server: &Arc<Server>,
    thread: &ThreadId,
    cwd: &Path,
    turn: &Turn,
) {
    if turn.status != TurnStatus::Completed {
        return;
    }
    let home = server.home.clone();
    let cwd = cwd.to_path_buf();
    let thread_id = thread.clone();
    let ws = server.workspace.clone();
    let exe = resolve_chui_exe();
    let flipped = tokio::task::spawn_blocking(move || {
        let Some(bot) = tiechui_workspace::bot_for_cwd(&home, &cwd) else {
            return false;
        };
        if !bot.first_run {
            return false;
        }
        let is_main =
            bot.chat_session_id.as_ref() == Some(&thread_id) || bot.chat_session_id.is_none();
        if !is_main {
            return false;
        }
        ws.bots()
            .and_then(|reg| reg.mark_first_run_complete(&bot.id, &exe))
            .ok()
            .flatten()
            .is_some()
    })
    .await
    .unwrap_or(false);
    if flipped {
        let _ = broadcast_bots_changed(server).await;
    }
}

#[cfg(feature = "workspace")]
async fn list(server: &Server, params: Value) -> Reply {
    if !params.is_null() {
        let _: BotListParams = parse(params)?;
    }
    let listed = run_bot_op(server, |bots| bots.list()).await?;
    value(listed)
}

#[cfg(feature = "workspace")]
async fn create(server: &Arc<Server>, params: Value) -> Reply {
    require_bots_enabled(server)?;
    let params: BotCreateParams = parse(params)?;
    let _guard = server.bots_lock.lock().await;
    let effective_rt = params
        .runtime
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_RUNTIME);
    validate_session_defaults(
        server,
        effective_rt,
        params.model.as_deref(),
        params.thinking,
        params.runtime_options.as_ref(),
    )?;
    let exe = resolve_chui_exe();
    let created = run_bot_op(server, move |bots| bots.create(&params, &exe)).await?;
    broadcast_bots_changed(server).await?;
    value(created)
}

#[cfg(feature = "workspace")]
fn effective_runtime<'a>(patch: Option<&'a str>, current: &'a str) -> &'a str {
    let Some(raw) = patch else {
        return current;
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        DEFAULT_RUNTIME
    } else {
        trimmed
    }
}

#[cfg(feature = "workspace")]
fn validate_update_target(
    server: &Server,
    old_bot: &BotRecord,
    params: &BotUpdateParams,
) -> Result<(), rpc::Error> {
    let effective_rt = effective_runtime(params.defaults.runtime.as_deref(), &old_bot.runtime);
    let next_model = match &params.defaults.model {
        Some(opt) => opt.as_deref(),
        None if effective_rt == old_bot.runtime => old_bot.model.as_deref(),
        None => None,
    };
    validate_session_defaults(
        server,
        effective_rt,
        next_model,
        params.defaults.thinking.flatten(),
        params
            .defaults
            .runtime_options
            .as_ref()
            .and_then(Option::as_ref),
    )
}

#[cfg(feature = "workspace")]
fn bot_settings_changed(before: &BotRecord, after: &BotRecord) -> bool {
    before.name != after.name
        || before.runtime != after.runtime
        || before.model != after.model
        || before.thinking != after.thinking
        || before.runtime_options != after.runtime_options
        || before.permission_mode != after.permission_mode
}

#[cfg(feature = "workspace")]
async fn persist_bot_update(
    server: &Server,
    params: BotUpdateParams,
) -> Result<BotRecord, rpc::Error> {
    let exe = resolve_chui_exe();
    run_bot_op(server, move |bots| bots.update(&params, &exe)).await
}

#[cfg(feature = "workspace")]
async fn update(server: &Arc<Server>, params: Value) -> Reply {
    let params: BotUpdateParams = parse(params)?;
    let _guard = server.bots_lock.lock().await;
    let old_bot = load_bot(server, &params.bot_id).await?;
    validate_update_target(server, &old_bot, &params)?;
    let updated = persist_bot_update(server, params).await?;
    if bot_settings_changed(&old_bot, &updated) {
        server
            .bot_sessions
            .mark_context_dirty(&updated.id, super::bot_sessions::BotContextChange::Settings);
    }
    let sessions_touched = sync_main_chat_titles(
        server,
        &updated.path,
        &old_bot.chat_session_id,
        &updated.chat_session_id,
    )
    .await?;
    broadcast_bots_changed(server).await?;
    notify_after_bot_update(server, &old_bot, &updated, sessions_touched);
    value(updated)
}

#[cfg(feature = "workspace")]
fn notify_after_bot_update(
    server: &Arc<Server>,
    before: &BotRecord,
    after: &BotRecord,
    sessions_touched: bool,
) {
    if sessions_touched {
        server.notify("sessions/changed", Value::Null);
    }
    if should_wake_memory_consolidation(before, after) {
        super::bot_memory::wake_sweep(server);
    }
}

#[cfg(feature = "workspace")]
fn should_wake_memory_consolidation(before: &BotRecord, after: &BotRecord) -> bool {
    after.memory_auto_consolidate
        && !after.paused
        && (!before.memory_auto_consolidate || before.paused)
}

#[cfg(feature = "workspace")]
pub(super) async fn load_bot(server: &Server, bot_id: &str) -> Result<BotRecord, rpc::Error> {
    let id = bot_id.to_owned();
    run_bot_op(server, move |bots| bots.get(&id)).await
}

#[cfg(feature = "workspace")]
async fn sync_main_chat_titles(
    server: &Server,
    bot_dir: &Path,
    old_id: &Option<ThreadId>,
    new_id: &Option<ThreadId>,
) -> Result<bool, rpc::Error> {
    if old_id == new_id {
        return Ok(false);
    }
    let home = server.home.clone();
    let dir = bot_dir.to_path_buf();
    let old_live = old_id
        .as_ref()
        .and_then(|id| server.live(id).ok().map(|l| l.path.clone()));
    let new_live = new_id
        .as_ref()
        .and_then(|id| server.live(id).ok().map(|l| l.path.clone()));
    let (old_id, new_id) = (old_id.clone(), new_id.clone());
    blocking(move |cancel| {
        let mut changed = false;
        if let Some(old) = old_id
            && let Some(path) = resolve_session_path(&home, &dir, &old, old_live, cancel)
        {
            changed |= release_fixed_main_title(&path)?;
        }
        if let Some(new) = new_id
            && let Some(path) = resolve_session_path(&home, &dir, &new, new_live, cancel)
        {
            changed |= tiechui_session::set_initial_title(&path, MAIN_CHAT_TITLE)
                .map_err(|e| e.to_string())?;
        }
        Ok(changed)
    })
    .await
}

#[cfg(feature = "workspace")]
fn resolve_session_path(
    home: &Path,
    bot_dir: &Path,
    thread_id: &ThreadId,
    live_path: Option<PathBuf>,
    cancel: &CancellationToken,
) -> Option<PathBuf> {
    if let Some(path) = live_path {
        return Some(path);
    }
    tiechui_session::list(home, bot_dir, cancel)
        .ok()?
        .sessions
        .into_iter()
        .find(|info| info.header.id == thread_id.0)
        .map(|info| info.path)
}

#[cfg(feature = "workspace")]
fn release_fixed_main_title(path: &Path) -> Result<bool, String> {
    let current = tiechui_session::meta(path).map_err(|e| e.to_string())?;
    if current.title.as_deref() != Some(MAIN_CHAT_TITLE) {
        return Ok(false);
    }
    tiechui_session::update_meta(path, |meta| meta.title = None).map_err(|e| e.to_string())?;
    Ok(true)
}

#[cfg(feature = "workspace")]
struct EffectiveSessionDefaults {
    runtime: String,
    model: Option<String>,
    thinking: Option<ThinkingLevel>,
    runtime_options: Option<RuntimeOptions>,
    permission_mode: Option<String>,
}

#[cfg(feature = "workspace")]
fn resolve_reset_defaults(
    server: &Server,
    bot: &BotRecord,
    params: &BotResetHomeParams,
) -> Result<EffectiveSessionDefaults, rpc::Error> {
    let patch = &params.defaults;
    let runtime = effective_runtime(patch.runtime.as_deref(), &bot.runtime).to_owned();
    let model = match &patch.model {
        Some(opt) => opt
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
        None if runtime == bot.runtime => bot.model.clone(),
        None => None,
    };
    let defaults = (runtime == bot.runtime).then_some(bot);
    let thinking = patch
        .thinking
        .unwrap_or_else(|| defaults.and_then(|bot| bot.thinking));
    let runtime_options = patch
        .runtime_options
        .clone()
        .unwrap_or_else(|| defaults.and_then(|bot| bot.runtime_options.clone()));
    let permission_mode = match &patch.permission_mode {
        Some(opt) => opt
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
        None => bot.permission_mode.clone(),
    };
    if let Some(mode) = &permission_mode
        && tiechui_session::normalize_permission_mode(mode).is_none()
    {
        return Err(invalid(format!("invalid permission_mode {mode}")));
    }
    validate_session_defaults(
        server,
        &runtime,
        model.as_deref(),
        thinking,
        runtime_options.as_ref(),
    )?;
    Ok(EffectiveSessionDefaults {
        runtime,
        model,
        thinking,
        runtime_options,
        permission_mode,
    })
}

#[cfg(feature = "workspace")]
async fn reset_home(server: &Arc<Server>, params: Value) -> Reply {
    require_bots_enabled(server)?;
    let params: BotResetHomeParams = parse(params)?;
    let _guard = server.bots_lock.lock().await;
    let old_bot = load_bot(server, &params.bot_id).await?;
    let defaults = resolve_reset_defaults(server, &old_bot, &params)?;
    let previous_session_id = old_bot.chat_session_id.clone();
    demote_previous_main_chat(server, &old_bot.path, previous_session_id.as_ref()).await?;

    let session = create_main_chat_session(&server.home, &old_bot.path, &defaults).await?;
    let update_req = BotUpdateParams {
        bot_id: old_bot.id,
        name: None,
        avatar: None,
        sidebar_order: None,
        paused: None,
        memory_auto_consolidate: None,
        defaults: BotSessionDefaults {
            runtime: Some(defaults.runtime),
            model: Some(defaults.model),
            thinking: Some(defaults.thinking),
            runtime_options: Some(defaults.runtime_options),
            permission_mode: Some(defaults.permission_mode),
        },
        chat_session_id: Some(Some(session.thread_id.clone())),
    };
    let exe = resolve_chui_exe();
    let updated = run_bot_op(server, move |bots| bots.update(&update_req, &exe)).await?;

    broadcast_bots_changed(server).await?;
    server.notify("sessions/changed", Value::Null);
    value(BotResetHomeResult {
        bot: updated,
        session,
        previous_session_id,
    })
}

#[cfg(feature = "workspace")]
async fn demote_previous_main_chat(
    server: &Server,
    bot_dir: &Path,
    previous_id: Option<&ThreadId>,
) -> Result<(), rpc::Error> {
    let Some(prev) = previous_id else {
        return Ok(());
    };
    let live_path = server.live(prev).ok().map(|l| l.path.clone());
    server.force_close(prev).await;
    let home = server.home.clone();
    let dir = bot_dir.to_path_buf();
    let prev = prev.clone();
    blocking(move |cancel| {
        if let Some(path) = resolve_session_path(&home, &dir, &prev, live_path, cancel) {
            let _ = release_fixed_main_title(&path)?;
        }
        Ok(())
    })
    .await
}

#[cfg(feature = "workspace")]
async fn create_main_chat_session(
    home: &Path,
    bot_dir: &Path,
    defaults: &EffectiveSessionDefaults,
) -> Result<SessionSummary, rpc::Error> {
    let home = home.to_path_buf();
    let bot_dir = bot_dir.to_path_buf();
    let runtime = defaults.runtime.clone();
    let model = defaults.model.clone();
    let thinking = defaults.thinking;
    let runtime_options = defaults.runtime_options.clone();
    let mode = defaults.permission_mode.clone();
    blocking(move |cancel| {
        let mut store = SessionStore::create_for_runtime(
            &home,
            &bot_dir,
            super::requested_runtime(Some(&runtime)),
            false,
            None,
            cancel,
        )
        .map_err(|e| e.to_string())?;
        seed_session_defaults(
            &mut store,
            &runtime,
            model.as_deref(),
            thinking,
            runtime_options.as_ref(),
            mode.as_deref(),
            cancel,
        )?;
        tiechui_session::update_meta(store.path(), |meta| {
            meta.title = Some(MAIN_CHAT_TITLE.into());
        })
        .map_err(|e| e.to_string())?;
        let header = store.header().clone();
        let path = store.path().display().to_string();
        Ok(SessionSummary {
            thread_id: ThreadId(header.id),
            path,
            cwd: header.cwd.display().to_string(),
            worktree: None,
            created_at: header.created_at,
            modified: header.created_at,
            first_message: String::new(),
            title: Some(MAIN_CHAT_TITLE.into()),
            archived_at: None,
            parent: None,
            live: None,
            capabilities: Some(tiechui_runtime::capabilities_of(&runtime)),
            runtime: Some(runtime),
            marks: Some(SessionMarks::default()),
            origin: None,
        })
    })
    .await
}

#[cfg(feature = "workspace")]
fn seed_session_defaults(
    store: &mut SessionStore,
    runtime: &str,
    model: Option<&str>,
    thinking: Option<ThinkingLevel>,
    runtime_options: Option<&RuntimeOptions>,
    mode: Option<&str>,
    cancel: &CancellationToken,
) -> Result<(), String> {
    if let Some(model_raw) = model {
        let model_ref = build_seed_model_ref(runtime, model_raw)?;
        store
            .append(EntryKind::ModelChange { model: model_ref }, cancel)
            .map_err(|e| e.to_string())?;
    }
    if runtime == DEFAULT_RUNTIME
        && let Some(level) = thinking
    {
        store
            .append(
                EntryKind::ThinkingChange {
                    level: to_reasoning_level(level),
                },
                cancel,
            )
            .map_err(|e| e.to_string())?;
    }
    if runtime != DEFAULT_RUNTIME
        && let Some(options) = runtime_options
    {
        store
            .append(
                tiechui_runtime::runtime_options_entry(runtime, options),
                cancel,
            )
            .map_err(|e| e.to_string())?;
    }
    if let Some(mode) = mode
        && let Some(entry) = tiechui_session::permission_mode_entry(mode)
    {
        store.append(entry, cancel).map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[cfg(feature = "workspace")]
fn build_seed_model_ref(runtime: &str, model_raw: &str) -> Result<ModelRef, String> {
    if runtime == DEFAULT_RUNTIME {
        crate::exec::parse_model(model_raw).map_err(|(_, msg)| msg)
    } else {
        let stripped = model_raw
            .strip_prefix(&format!("{runtime}/"))
            .unwrap_or(model_raw);
        Ok(ModelRef {
            provider: runtime.to_owned(),
            model: ModelId(stripped.to_owned()),
        })
    }
}

#[cfg(feature = "workspace")]
fn to_reasoning_level(level: ThinkingLevel) -> Option<ReasoningLevel> {
    const TABLE: [(ThinkingLevel, ReasoningLevel); 6] = [
        (ThinkingLevel::Minimal, ReasoningLevel::Minimal),
        (ThinkingLevel::Low, ReasoningLevel::Low),
        (ThinkingLevel::Medium, ReasoningLevel::Medium),
        (ThinkingLevel::High, ReasoningLevel::High),
        (ThinkingLevel::Xhigh, ReasoningLevel::Xhigh),
        (ThinkingLevel::Max, ReasoningLevel::Max),
    ];
    TABLE
        .into_iter()
        .find_map(|(k, v)| (k == level).then_some(v))
}

#[cfg(feature = "workspace")]
pub(super) async fn ensure_bot_main_chat(
    server: &Arc<Server>,
    bot: &BotRecord,
) -> Result<ThreadId, String> {
    if let Some(existing_id) = &bot.chat_session_id
        && is_main_session_present(server, &bot.path, existing_id).await
    {
        return Ok(existing_id.clone());
    }
    let _guard = server.bots_lock.lock().await;
    let fresh = load_bot(server, &bot.id).await.map_err(|e| e.message)?;
    if let Some(existing_id) = &fresh.chat_session_id
        && is_main_session_present(server, &fresh.path, existing_id).await
    {
        return Ok(existing_id.clone());
    }
    let defaults = EffectiveSessionDefaults {
        runtime: fresh.runtime.clone(),
        model: fresh.model.clone(),
        thinking: fresh.thinking,
        runtime_options: fresh.runtime_options.clone(),
        permission_mode: fresh.permission_mode.clone(),
    };
    let created = create_main_chat_session(&server.home, &fresh.path, &defaults)
        .await
        .map_err(|e| e.message)?;
    let main_id = created.thread_id.clone();
    let update_req = BotUpdateParams {
        bot_id: fresh.id,
        name: None,
        avatar: None,
        sidebar_order: None,
        paused: None,
        memory_auto_consolidate: None,
        defaults: BotSessionDefaults::default(),
        chat_session_id: Some(Some(main_id.clone())),
    };
    let exe = resolve_chui_exe();
    run_bot_op(server, move |bots| bots.update(&update_req, &exe))
        .await
        .map_err(|e| e.message)?;
    let _ = broadcast_bots_changed(server).await;
    server.notify("sessions/changed", Value::Null);
    Ok(main_id)
}

#[cfg(feature = "workspace")]
async fn is_main_session_present(server: &Server, bot_dir: &Path, id: &ThreadId) -> bool {
    let live_path = server.live(id).ok().map(|l| l.path.clone());
    let home = server.home.clone();
    let dir = bot_dir.to_path_buf();
    let id = id.clone();
    tokio::task::spawn_blocking(move || {
        let Some(path) =
            resolve_session_path(&home, &dir, &id, live_path, &CancellationToken::new())
        else {
            return false;
        };
        tiechui_session::meta(&path)
            .map(|m| m.archived_at.is_none())
            .unwrap_or(true)
    })
    .await
    .unwrap_or(false)
}

#[cfg(feature = "workspace")]
async fn delete(server: &Arc<Server>, params: Value) -> Reply {
    let params: BotDeleteParams = parse(params)?;
    let _guard = server.bots_lock.lock().await;
    let check_id = params.bot_id.clone();
    let bot_dir = run_bot_op(server, move |bots| bots.verify_delete_target(&check_id)).await?;

    let home_for_wt = server.home.clone();
    let wt_bot_id = params.bot_id.clone();
    blocking(move |_| {
        tiechui_workspace::release_all_bot_worktrees(&home_for_wt, &wt_bot_id)
            .map(|_| ())
            .map_err(|e| e.0)
    })
    .await?;

    close_sessions_under(server, &bot_dir).await;
    server.workspace.unwatch_under(&bot_dir);
    server.workspace.kill_terminals_under(&bot_dir);

    if params.delete_folder {
        trash_bot_sessions(&server.home, &bot_dir).await?;
    }

    let result = run_bot_op(server, move |bots| {
        bots.finish_delete(&params.bot_id, params.delete_folder)
    })
    .await?;

    broadcast_bots_changed(server).await?;
    server.notify("sessions/changed", Value::Null);
    value(result)
}

#[cfg(feature = "workspace")]
async fn close_sessions_under(server: &Arc<Server>, bot_dir: &Path) {
    let matching: Vec<(ThreadId, Arc<Live>)> = lock(&server.sessions)
        .iter()
        .filter(|(_, live)| tiechui_workspace::is_path_within(&live.cwd, bot_dir))
        .map(|(thread, live)| (thread.clone(), Arc::clone(live)))
        .collect();
    for (thread, live) in matching {
        server.force_close(&thread).await;
        orchestration_notices::on_user_delete(server, Some(&thread), Some(live.as_ref()));
    }
}

#[cfg(feature = "workspace")]
async fn trash_bot_sessions(home: &Path, bot_dir: &Path) -> Result<(), rpc::Error> {
    let home = home.to_path_buf();
    let bot_dir = bot_dir.to_path_buf();
    blocking(move |cancel| {
        let listed = tiechui_session::list(&home, &bot_dir, cancel).map_err(|e| e.to_string())?;
        for info in listed.sessions {
            let _ = move_session_to_trash(&home, &info.path, cancel)?;
        }
        Ok(())
    })
    .await
}

#[cfg(feature = "workspace")]
#[derive(Clone)]
struct LiveBotSession {
    thread_id: ThreadId,
    path: PathBuf,
    cwd: PathBuf,
    state: LiveState,
}

#[cfg(feature = "workspace")]
fn snapshot_live_bot_sessions(server: &Server, bot_dir: &Path) -> Vec<LiveBotSession> {
    lock(&server.sessions)
        .iter()
        .filter(|(_, live)| tiechui_workspace::is_path_within(&live.cwd, bot_dir))
        .map(|(thread_id, live)| LiveBotSession {
            thread_id: thread_id.clone(),
            path: live.path.clone(),
            cwd: live.cwd.clone(),
            state: lock(&live.projection).state(),
        })
        .collect()
}

#[cfg(feature = "workspace")]
pub(super) async fn list_bot_sessions(
    server: &Server,
    bot: &BotRecord,
    include_archived: bool,
) -> Reply {
    let home = server.home.clone();
    let bot_dir = bot.path.clone();
    let chat_id = bot.chat_session_id.clone();
    let live_sessions = snapshot_live_bot_sessions(server, &bot_dir);
    let listed = blocking(move |cancel| {
        collect_bot_summaries(
            &home,
            &bot_dir,
            chat_id.as_ref(),
            &live_sessions,
            include_archived,
            cancel,
        )
    })
    .await?;
    value(listed)
}

#[cfg(feature = "workspace")]
pub(super) fn bot_session_cwds(bot_dir: &Path, live_cwds: &[PathBuf]) -> Vec<PathBuf> {
    let mut cwds = vec![bot_dir.to_path_buf()];
    for cwd in live_cwds {
        if tiechui_workspace::is_path_within(cwd, bot_dir) && cwd.is_dir() && !cwds.contains(cwd) {
            cwds.push(cwd.clone());
        }
    }
    cwds
}

#[cfg(feature = "workspace")]
fn collect_bot_summaries(
    home: &Path,
    bot_dir: &Path,
    chat_id: Option<&ThreadId>,
    live_sessions: &[LiveBotSession],
    include_archived: bool,
    cancel: &CancellationToken,
) -> Result<Vec<SessionSummary>, String> {
    let live_cwds: Vec<PathBuf> = live_sessions.iter().map(|item| item.cwd.clone()).collect();
    let cwds = bot_session_cwds(bot_dir, &live_cwds);
    let (persisted, _) = tiechui_session::summaries_in_without_text(home, &cwds, cancel)
        .map_err(|e| e.to_string())?;
    let live_map: HashMap<ThreadId, LiveState> = live_sessions
        .iter()
        .map(|s| (s.thread_id.clone(), s.state))
        .collect();
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for summary in persisted {
        let item = summary_from_persisted(summary, &live_map);
        if seen.insert(item.thread_id.clone()) {
            out.push(item);
        }
    }
    let unspoken_ctx = UnspokenSessionsCtx {
        home,
        bot_dir,
        chat_id,
        cancel,
    };
    append_unspoken_sessions(&unspoken_ctx, live_sessions, &mut seen, &mut out);
    out.retain(|item| include_archived || item.archived_at.is_none());
    super::fill_session_origins(home, &mut out, cancel);
    sort_bot_summaries(&mut out);
    Ok(out)
}

#[cfg(feature = "workspace")]
struct UnspokenSessionsCtx<'a> {
    home: &'a Path,
    bot_dir: &'a Path,
    chat_id: Option<&'a ThreadId>,
    cancel: &'a CancellationToken,
}

#[cfg(feature = "workspace")]
fn append_unspoken_sessions(
    ctx: &UnspokenSessionsCtx<'_>,
    live_sessions: &[LiveBotSession],
    seen: &mut HashSet<ThreadId>,
    out: &mut Vec<SessionSummary>,
) {
    for live in live_sessions {
        if seen.insert(live.thread_id.clone())
            && let Some(item) = summary_from_header_file(&live.path, Some(live.state), ctx.cancel)
        {
            out.push(item);
        }
    }
    if let Some(main_id) = ctx.chat_id
        && !seen.contains(main_id)
        && let Some(path) = resolve_session_path(ctx.home, ctx.bot_dir, main_id, None, ctx.cancel)
        && let Some(item) = summary_from_header_file(&path, None, ctx.cancel)
    {
        seen.insert(main_id.clone());
        out.push(item);
    }
}

#[cfg(feature = "workspace")]
fn summary_from_persisted(
    summary: Summary,
    live_map: &HashMap<ThreadId, LiveState>,
) -> SessionSummary {
    let runtime = summary
        .effective_runtime()
        .map(str::to_owned)
        .unwrap_or_else(|| DEFAULT_RUNTIME.into());
    let thread_id = ThreadId(summary.header.id);
    SessionSummary {
        live: live_map.get(&thread_id).copied(),
        thread_id,
        path: summary.path.display().to_string(),
        cwd: summary.header.cwd.display().to_string(),
        worktree: None,
        created_at: summary.header.created_at,
        modified: summary.modified,
        first_message: summary.first_message,
        title: summary.meta.title,
        archived_at: summary.meta.archived_at,
        parent: summary
            .header
            .parent_session
            .map(|p| p.display().to_string()),
        capabilities: Some(tiechui_runtime::capabilities_of(&runtime)),
        runtime: Some(runtime),
        marks: Some(SessionMarks {
            pinned: summary.meta.pinned,
            unread: summary.meta.unread,
        }),
        origin: super::raw_origin_view(summary.header.origin),
    }
}

#[cfg(feature = "workspace")]
fn summary_from_header_file(
    path: &Path,
    live: Option<LiveState>,
    cancel: &CancellationToken,
) -> Option<SessionSummary> {
    let store = SessionStore::open_read_only(path, cancel).ok()?;
    let meta = tiechui_session::meta(path).ok().unwrap_or_default();
    let header = store.header();
    let runtime = meta
        .runtime
        .or_else(|| tiechui_session::stored_runtime(&store))
        .unwrap_or_else(|| DEFAULT_RUNTIME.into());
    Some(SessionSummary {
        thread_id: ThreadId(header.id.clone()),
        path: path.display().to_string(),
        cwd: header.cwd.display().to_string(),
        worktree: None,
        created_at: header.created_at,
        modified: header.created_at,
        first_message: String::new(),
        title: meta.title,
        archived_at: meta.archived_at,
        parent: header
            .parent_session
            .as_ref()
            .map(|p| p.display().to_string()),
        live,
        capabilities: Some(tiechui_runtime::capabilities_of(&runtime)),
        runtime: Some(runtime),
        marks: Some(SessionMarks {
            pinned: meta.pinned,
            unread: meta.unread,
        }),
        origin: super::raw_origin_view(header.origin.clone()),
    })
}

#[cfg(feature = "workspace")]
fn sort_bot_summaries(listed: &mut [SessionSummary]) {
    listed.sort_by(|a, b| {
        Reverse(a.modified)
            .cmp(&Reverse(b.modified))
            .then_with(|| Reverse(a.created_at).cmp(&Reverse(b.created_at)))
            .then_with(|| a.thread_id.0.cmp(&b.thread_id.0))
    });
}
