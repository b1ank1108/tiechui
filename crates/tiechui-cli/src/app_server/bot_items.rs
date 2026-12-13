#[cfg(feature = "workspace")]
use std::collections::HashMap;
use std::sync::Arc;

use serde_json::{Value, json};
use tiechui_protocol::app::BotRecord;
#[cfg(feature = "workspace")]
use tiechui_protocol::app::{BotGroupItemEvent, BotGroupItemEventKind, LiveState};
#[cfg(feature = "workspace")]
use tiechui_protocol::bot_items::{
    BOT_ITEM_QUESTION_CONFLICT_CODE, BOT_ITEM_VERSION_CONFLICT_CODE, BotItem, BotItemActor,
    BotItemAnswerEntry, BotItemCancelStaleParams, BotItemCancelStaleResult, BotItemCommentParams,
    BotItemCreateParams, BotItemDetail, BotItemGetParams, BotItemLinkKind, BotItemLinkParams,
    BotItemSnoozeParams, BotItemSource, BotItemStatus, BotItemUpdateParams, BotItemsListParams,
    BotsItemsChanged, bot_item_stale_days,
};
#[cfg(feature = "workspace")]
use tiechui_protocol::{
    Event, EventKind, InputContent, InputDelivery, Op, SUBAGENTS_EVENT, SteeringMode,
    SubagentsView, ThreadId,
};
#[cfg(feature = "workspace")]
use tiechui_workspace::BotItemSessionOrigin;
#[cfg(feature = "workspace")]
use tokio_util::sync::CancellationToken;

#[cfg(feature = "workspace")]
use super::bots::ensure_or_create_main_chat_session;
#[cfg(feature = "workspace")]
use super::{Live, Reply, Server, failure, internal, invalid, lock, parse, value};
#[cfg(not(feature = "workspace"))]
use super::{Reply, Server};
use crate::bot_items_cli::BotItemAction;
#[cfg(feature = "workspace")]
use crate::bot_items_cli::infer_link_kind;

pub(super) fn handles(method: &str) -> bool {
    matches!(
        method,
        "bots/items/list"
            | "bots/items/get"
            | "bots/items/create"
            | "bots/items/update"
            | "bots/items/cancel_stale"
            | "bots/items/comment"
            | "bots/items/snooze"
            | "bots/items/link"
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
        "bots/items/list" => list(server, params).await,
        "bots/items/get" => get(server, params).await,
        "bots/items/create" => create(server, params).await,
        "bots/items/update" => update(server, params).await,
        "bots/items/cancel_stale" => cancel_stale(server, params).await,
        "bots/items/comment" => comment(server, params).await,
        "bots/items/snooze" => snooze(server, params).await,
        "bots/items/link" => link(server, params).await,
        _ => Err(failure(-32601, format!("unknown method {method}"))),
    }
}

#[cfg(feature = "workspace")]
fn map_item_err(error: tiechui_workspace::BotError) -> tiechui_protocol::rpc::Error {
    match error.kind {
        tiechui_workspace::BotErrorKind::InvalidInput => invalid(error.message),
        tiechui_workspace::BotErrorKind::Conflict => {
            failure(BOT_ITEM_QUESTION_CONFLICT_CODE, error.message)
        }
        tiechui_workspace::BotErrorKind::VersionConflict => {
            failure(BOT_ITEM_VERSION_CONFLICT_CODE, error.message)
        }
        tiechui_workspace::BotErrorKind::Internal => internal(error.message),
    }
}

#[cfg(feature = "workspace")]
async fn run_items_op<T: Send + 'static>(
    server: &Server,
    work: impl FnOnce(&tiechui_workspace::BotItemsStore) -> tiechui_workspace::BotResult<T>
    + Send
    + 'static,
) -> Result<T, tiechui_protocol::rpc::Error> {
    let ws = server.workspace.clone();
    tokio::task::spawn_blocking(move || work(ws.bot_items()?))
        .await
        .map_err(internal)?
        .map_err(map_item_err)
}

#[cfg(feature = "workspace")]
async fn load_bot(
    server: &Server,
    bot_id: &str,
) -> Result<BotRecord, tiechui_protocol::rpc::Error> {
    let ws = server.workspace.clone();
    let id = bot_id.to_owned();
    tokio::task::spawn_blocking(move || ws.bots()?.get(&id))
        .await
        .map_err(internal)?
        .map_err(map_item_err)
}

#[cfg(feature = "workspace")]
async fn broadcast_items_changed(
    server: &Arc<Server>,
    bot_id: &str,
) -> Result<Vec<BotItem>, tiechui_protocol::rpc::Error> {
    let bot = load_bot(server, bot_id).await?;
    let id = bot.id.clone();
    let mut items = run_items_op(server, move |store| store.list(&id)).await?;
    enrich_items(server, &bot, &mut items).await;
    server.notify(
        "bots/items_changed",
        BotsItemsChanged {
            bot_id: bot.id,
            items: items.clone(),
        },
    );
    Ok(items)
}

#[cfg(feature = "workspace")]
async fn list(server: &Arc<Server>, params: Value) -> Reply {
    let params: BotItemsListParams = parse(params)?;
    let bot = load_bot(server, &params.bot_id).await?;
    let bot_id = bot.id.clone();
    let mut items = run_items_op(server, move |store| store.list(&bot_id)).await?;
    enrich_items(server, &bot, &mut items).await;
    value(items)
}

#[cfg(feature = "workspace")]
async fn get(server: &Arc<Server>, params: Value) -> Reply {
    let params: BotItemGetParams = parse(params)?;
    let bot = load_bot(server, &params.bot_id).await?;
    let mut detail = run_items_op(server, move |store| store.get(&params)).await?;
    enrich_single_item(server, &bot, &mut detail.item).await;
    value(detail)
}

#[cfg(feature = "workspace")]
async fn create(server: &Arc<Server>, params: Value) -> Reply {
    super::bots::require_bots_enabled(server)?;
    let mut params: BotItemCreateParams = parse(params)?;
    let bot = load_bot(server, &params.bot_id).await?;
    if params.chat_session_id.is_none() {
        params.chat_session_id = bot.chat_session_id.clone();
    }
    let bot_id = params.bot_id.clone();
    let mut detail = run_items_op(server, move |store| {
        store.create(&params, BotItemActor::Owner)
    })
    .await?;
    enrich_single_item(server, &bot, &mut detail.item).await;
    let _ = broadcast_items_changed(server, &bot_id).await?;
    value(detail)
}

#[cfg(feature = "workspace")]
async fn update(server: &Arc<Server>, params: Value) -> Reply {
    super::bots::require_bots_enabled(server)?;
    let params: BotItemUpdateParams = parse(params)?;
    let bot = load_bot(server, &params.bot_id).await?;
    let prev_id = params.item_id.clone();
    let prev_bot_id = bot.id.clone();
    let prev = run_items_op(server, move |store| {
        store.get_by_ref(&prev_bot_id, &prev_id)
    })
    .await?;
    let bot_id = params.bot_id.clone();
    let mut detail = run_items_op(server, move |store| {
        store.update(&params, BotItemActor::Owner)
    })
    .await?;
    enrich_single_item(server, &bot, &mut detail.item).await;
    let _ = broadcast_items_changed(server, &bot_id).await?;
    if prev.item.status != detail.item.status {
        let prompt = format_status_wakeup_prompt(&detail.item, prev.item.status);
        wake_bot_session_best_effort(
            server,
            &bot,
            &detail.item,
            BotGroupItemEventKind::Status,
            prompt,
        )
        .await;
    }
    value(detail)
}

#[cfg(feature = "workspace")]
async fn cancel_stale(server: &Arc<Server>, params: Value) -> Reply {
    super::bots::require_bots_enabled(server)?;
    let params: BotItemCancelStaleParams = parse(params)?;
    let bot_id = params.bot_id.clone();
    let (live_states, active_subagents) = snapshot_live_activity(server);
    let op_bot_id = bot_id.clone();
    let outcome = run_items_op(server, move |store| {
        store.cancel_stale_with_active(&op_bot_id, BotItemActor::Owner, |target| {
            is_session_link_active(target, &live_states, &active_subagents)
        })
    })
    .await?;
    let items = if outcome.changed {
        broadcast_items_changed(server, &bot_id).await?
    } else {
        let bot = load_bot(server, &bot_id).await?;
        let list_id = bot.id.clone();
        let mut items = run_items_op(server, move |store| store.list(&list_id)).await?;
        enrich_items(server, &bot, &mut items).await;
        items
    };
    value(BotItemCancelStaleResult {
        canceled_ids: outcome.canceled_ids,
        items,
    })
}

#[cfg(feature = "workspace")]
async fn comment(server: &Arc<Server>, params: Value) -> Reply {
    super::bots::require_bots_enabled(server)?;
    let params: BotItemCommentParams = parse(params)?;
    let bot = load_bot(server, &params.bot_id).await?;
    let plain = params.plain;
    let answers = params.answers.clone();
    let bot_id = params.bot_id.clone();
    let mut detail = run_items_op(server, move |store| {
        store.comment(&params, BotItemActor::Owner)
    })
    .await?;
    enrich_single_item(server, &bot, &mut detail.item).await;
    let _ = broadcast_items_changed(server, &bot_id).await?;
    let (latest_text, latest_files) = detail
        .events
        .iter()
        .rev()
        .find_map(|ev| match &ev.event {
            tiechui_protocol::bot_items::BotItemEventKind::Commented { text, files, .. } => {
                Some((text.clone(), files.clone()))
            }
            _ => None,
        })
        .unwrap_or_default();
    let prompt =
        format_comment_wakeup_prompt(&detail.item, &latest_text, plain, &answers, &latest_files);
    let kind = if plain {
        BotGroupItemEventKind::Comment
    } else {
        BotGroupItemEventKind::Answer
    };
    wake_bot_session_best_effort(server, &bot, &detail.item, kind, prompt).await;
    value(detail)
}

#[cfg(feature = "workspace")]
async fn snooze(server: &Arc<Server>, params: Value) -> Reply {
    super::bots::require_bots_enabled(server)?;
    let params: BotItemSnoozeParams = parse(params)?;
    let bot = load_bot(server, &params.bot_id).await?;
    let bot_id = params.bot_id.clone();
    let mut detail = run_items_op(server, move |store| store.snooze(&params)).await?;
    enrich_single_item(server, &bot, &mut detail.item).await;
    let _ = broadcast_items_changed(server, &bot_id).await?;
    value(detail)
}

#[cfg(feature = "workspace")]
async fn link(server: &Arc<Server>, params: Value) -> Reply {
    super::bots::require_bots_enabled(server)?;
    let params: BotItemLinkParams = parse(params)?;
    let bot = load_bot(server, &params.bot_id).await?;
    let bot_id = params.bot_id.clone();
    let mut detail = run_items_op(server, move |store| {
        store.link(&params, BotItemActor::Owner)
    })
    .await?;
    enrich_single_item(server, &bot, &mut detail.item).await;
    let _ = broadcast_items_changed(server, &bot_id).await?;
    value(detail)
}

pub(super) async fn exec_bot_item_action(
    server: &Arc<Server>,
    caller_id: &str,
    caller_bot: &BotRecord,
    action: BotItemAction,
) -> Result<Value, String> {
    #[cfg(not(feature = "workspace"))]
    {
        let _ = (server, caller_id, caller_bot, action);
        Err("workspace feature is disabled".into())
    }
    #[cfg(feature = "workspace")]
    exec_bot_item_action_ws(server, caller_id, caller_bot, action).await
}

#[cfg(feature = "workspace")]
async fn exec_bot_item_action_ws(
    server: &Arc<Server>,
    caller_id: &str,
    caller_bot: &BotRecord,
    action: BotItemAction,
) -> Result<Value, String> {
    let actor = BotItemActor::Bot {
        session_id: Some(ThreadId(caller_id.to_owned())),
    };
    match action {
        BotItemAction::Add {
            title,
            description,
            done_means,
            status,
            wait_note,
            question,
        } => {
            let create_req = BotItemCreateParams {
                bot_id: caller_bot.id.clone(),
                title,
                description,
                done_means,
                status,
                wait_note,
                chat_session_id: Some(ThreadId(caller_id.to_owned())),
                source: Some(BotItemSource::Manual),
                question,
                close_note: None,
            };
            bot_mutate_and_notify(server, caller_bot, move |s| s.create(&create_req, actor)).await
        }
        BotItemAction::Set {
            item,
            expected_version,
            title,
            description,
            done_means,
            status,
            wait_note,
            close_note,
            question,
        } => {
            let update_req = BotItemUpdateParams {
                bot_id: caller_bot.id.clone(),
                item_id: item,
                expected_version,
                title,
                description,
                done_means,
                status,
                wait_note,
                close_note,
                question,
            };
            bot_mutate_and_notify(server, caller_bot, move |s| s.update(&update_req, actor)).await
        }
        BotItemAction::Comment { item, text, files } => {
            let req = BotItemCommentParams {
                bot_id: caller_bot.id.clone(),
                item_id: item,
                text,
                plain: true,
                question_event_id: None,
                answers: Vec::new(),
                files,
            };
            bot_mutate_and_notify(server, caller_bot, move |s| s.comment(&req, actor)).await
        }
        BotItemAction::Done { item, note } => {
            let req = BotItemUpdateParams {
                bot_id: caller_bot.id.clone(),
                item_id: item,
                status: Some(BotItemStatus::Done),
                close_note: note.map(Some),
                ..Default::default()
            };
            bot_mutate_and_notify(server, caller_bot, move |s| s.update(&req, actor)).await
        }
        BotItemAction::Cancel { item, reason } => {
            let req = BotItemUpdateParams {
                bot_id: caller_bot.id.clone(),
                item_id: item,
                status: Some(BotItemStatus::Canceled),
                close_note: Some(Some(reason)),
                ..Default::default()
            };
            bot_mutate_and_notify(server, caller_bot, move |s| s.update(&req, actor)).await
        }
        BotItemAction::Link {
            item,
            kind,
            target,
            label,
        } => {
            let resolved_kind = kind.unwrap_or_else(|| infer_link_kind(&target));
            let clean_target = target
                .strip_prefix("session:")
                .unwrap_or(&target)
                .to_owned();
            let req = BotItemLinkParams {
                bot_id: caller_bot.id.clone(),
                item_id: item,
                kind: resolved_kind,
                target: clean_target,
                label,
            };
            bot_mutate_and_notify(server, caller_bot, move |s| s.link(&req, actor)).await
        }
        BotItemAction::BindSubagent {
            item_number,
            agent_id,
            label,
        } => {
            let bot_id = caller_bot.id.clone();
            let target = format!("{caller_id}/{agent_id}");
            bot_mutate_and_notify(server, caller_bot, move |s| {
                s.bind_subagent(&bot_id, item_number, &target, label.as_deref(), actor)
            })
            .await
        }
        BotItemAction::List { status, all } => exec_bot_list(server, caller_bot, status, all).await,
        BotItemAction::Show { item, after } => {
            exec_bot_show(server, caller_bot, &item, after.as_deref()).await
        }
        BotItemAction::ResolveCompletedSubagents { agent_ids } => {
            exec_resolve_completed_subagents(server, caller_id, caller_bot, &agent_ids).await
        }
    }
}

#[cfg(feature = "workspace")]
async fn bot_mutate_and_notify(
    server: &Arc<Server>,
    bot: &BotRecord,
    work: impl FnOnce(&tiechui_workspace::BotItemsStore) -> tiechui_workspace::BotResult<BotItemDetail>
    + Send
    + 'static,
) -> Result<Value, String> {
    let mut detail = run_items_op(server, work).await.map_err(|e| e.message)?;
    enrich_single_item(server, bot, &mut detail.item).await;
    let _ = broadcast_items_changed(server, &bot.id)
        .await
        .map_err(|e| e.message)?;
    serde_json::to_value(detail).map_err(|e| e.to_string())
}

#[cfg(feature = "workspace")]
async fn exec_bot_list(
    server: &Arc<Server>,
    bot: &BotRecord,
    status: Option<BotItemStatus>,
    all: bool,
) -> Result<Value, String> {
    let bot_id = bot.id.clone();
    let mut items = run_items_op(server, move |s| s.list(&bot_id))
        .await
        .map_err(|e| e.message)?;
    items.retain(|item| match status {
        Some(target) => item.status == target,
        None if all => true,
        None => item.status.is_open(),
    });
    enrich_items(server, bot, &mut items).await;
    Ok(json!({ "items": items }))
}

#[cfg(feature = "workspace")]
async fn exec_bot_show(
    server: &Arc<Server>,
    bot: &BotRecord,
    raw_ref: &str,
    after: Option<&str>,
) -> Result<Value, String> {
    let bot_id = bot.id.clone();
    let owned_ref = raw_ref.to_owned();
    let mut detail = run_items_op(server, move |s| s.get_by_ref(&bot_id, &owned_ref))
        .await
        .map_err(|e| e.message)?;
    if let Some(marker) = after
        && let Some(pos) = detail.events.iter().position(|ev| ev.id == marker)
    {
        detail.events = detail.events.split_off(pos + 1);
    }
    enrich_single_item(server, bot, &mut detail.item).await;
    serde_json::to_value(detail).map_err(|e| e.to_string())
}

#[cfg(feature = "workspace")]
async fn exec_resolve_completed_subagents(
    server: &Server,
    caller_id: &str,
    bot: &BotRecord,
    agent_ids: &[String],
) -> Result<Value, String> {
    let bot_id = bot.id.clone();
    let items = run_items_op(server, move |s| s.list(&bot_id))
        .await
        .map_err(|e| e.message)?;
    let targets: Vec<String> = agent_ids
        .iter()
        .map(|aid| format!("{caller_id}/{aid}"))
        .collect();
    let matched: Vec<&BotItem> = items
        .iter()
        .filter(|item| {
            item.status.is_open()
                && item.links.iter().any(|l| {
                    l.kind == BotItemLinkKind::Session
                        && (targets.contains(&l.target) || agent_ids.contains(&l.target))
                })
        })
        .collect();
    if matched.is_empty() {
        return Ok(json!({ "wakeup_context": Value::Null }));
    }
    let lines: Vec<String> = matched
        .iter()
        .map(|item| {
            let done = item.done_means.as_deref().unwrap_or("未指定显式完成标准");
            format!(
                "- 事项 #{}「{}」（当前状态：{}，完成标准：{}）",
                item.number,
                item.title,
                item.status.as_str(),
                done
            )
        })
        .collect();
    let hint = format!(
        "<bot_item_subagent_wakeup>\n刚结束的后台子代理关联到以下未完结事项：\n{}\n请读取子代理结果后及时更新事项评论、交付物链接或将状态推进至 done / needs_you；若无需在主对话额外输出文字，可仅回复 [[SILENT]]。\n</bot_item_subagent_wakeup>",
        lines.join("\n")
    );
    Ok(json!({ "wakeup_context": hint }))
}

#[cfg(feature = "workspace")]
async fn enrich_single_item(server: &Server, bot: &BotRecord, item: &mut BotItem) {
    enrich_items(server, bot, std::slice::from_mut(item)).await;
}

#[cfg(feature = "workspace")]
async fn enrich_items(server: &Server, bot: &BotRecord, items: &mut [BotItem]) {
    if items.is_empty() {
        return;
    }
    let (live_states, active_subagents) = snapshot_live_activity(server);
    let titles = resolve_bot_session_titles(server, bot).await;
    let now = tiechui_session::now_ms();
    for item in items {
        if let Some(chat_id) = &item.chat_session_id {
            item.chat_title = titles.get(&chat_id.0).cloned();
        }
        for link in &mut item.links {
            if link.kind == BotItemLinkKind::Session {
                link.active = Some(is_session_link_active(
                    &link.target,
                    &live_states,
                    &active_subagents,
                ));
            }
        }
        item.stale_days = bot_item_stale_days(item, now);
    }
}

#[cfg(feature = "workspace")]
fn snapshot_live_activity(
    server: &Server,
) -> (HashMap<String, LiveState>, HashMap<(String, String), bool>) {
    let mut live_states = HashMap::new();
    let mut active_subagents = HashMap::new();
    for (tid, live) in lock(&server.sessions).iter() {
        let proj = lock(&live.projection);
        live_states.insert(tid.0.clone(), proj.state());
        let events = proj.snapshot();
        collect_active_subagents(&tid.0, &events, &mut active_subagents);
    }
    (live_states, active_subagents)
}

#[cfg(feature = "workspace")]
fn collect_active_subagents(
    session_id: &str,
    events: &[Event],
    out: &mut HashMap<(String, String), bool>,
) {
    let latest_view = events.iter().rev().find_map(|ev| match &ev.event {
        EventKind::Extension { name, data } if name == SUBAGENTS_EVENT => {
            serde_json::from_value::<SubagentsView>(data.clone()).ok()
        }
        _ => None,
    });
    if let Some(view) = latest_view {
        for record in view.records {
            for task in record.tasks {
                out.insert((session_id.to_owned(), task.id), task.state.active());
            }
        }
    }
}

#[cfg(feature = "workspace")]
fn is_session_link_active(
    target: &str,
    live_states: &HashMap<String, LiveState>,
    active_subagents: &HashMap<(String, String), bool>,
) -> bool {
    if let Some((sess_id, agent_id)) = target.split_once('/') {
        return active_subagents
            .get(&(sess_id.to_owned(), agent_id.to_owned()))
            .copied()
            .unwrap_or(false);
    }
    matches!(
        live_states.get(target),
        Some(LiveState::Running | LiveState::Waiting)
    )
}

#[cfg(feature = "workspace")]
async fn resolve_bot_session_titles(server: &Server, bot: &BotRecord) -> HashMap<String, String> {
    let home = server.home.clone();
    let bot_dir = bot.path.clone();
    let main_id = bot.chat_session_id.as_ref().map(|t| t.0.clone());
    tokio::task::spawn_blocking(move || {
        let mut map = HashMap::new();
        if let Some(mid) = &main_id {
            map.insert(mid.clone(), "主对话".into());
        }
        if let Ok(listed) = tiechui_session::list(&home, &bot_dir, &CancellationToken::new()) {
            for info in listed.sessions {
                let meta = tiechui_session::meta(&info.path).ok().unwrap_or_default();
                if let Some(title) = meta.title.filter(|t| !t.trim().is_empty()) {
                    map.insert(info.header.id, title);
                }
            }
        }
        map
    })
    .await
    .unwrap_or_default()
}

#[cfg(feature = "workspace")]
fn status_zh(status: BotItemStatus) -> &'static str {
    match status {
        BotItemStatus::Planned => "已计划",
        BotItemStatus::Working => "进行中",
        BotItemStatus::Waiting => "等待外部",
        BotItemStatus::NeedsYou => "待你拍板",
        BotItemStatus::Done => "已完成",
        BotItemStatus::Canceled => "已取消",
    }
}

#[cfg(feature = "workspace")]
fn format_status_wakeup_prompt(item: &BotItem, prev: BotItemStatus) -> String {
    let note_part = if item.status == BotItemStatus::Waiting {
        item.wait_note
            .as_deref()
            .map_or_else(String::new, |n| format!("（等待说明：{n}）"))
    } else {
        item.close_note
            .as_deref()
            .map_or_else(String::new, |n| format!("（说明：{n}）"))
    };
    format!(
        "[事项 #{}] 用户将事项「{}」的状态从「{}」调整为「{}」{}。\n若无需在对话中额外回复用户，请直接仅回复 [[SILENT]]。",
        item.number,
        item.title,
        status_zh(prev),
        status_zh(item.status),
        note_part
    )
}

#[cfg(feature = "workspace")]
fn format_comment_wakeup_prompt(
    item: &BotItem,
    text: &str,
    plain: bool,
    answers: &[BotItemAnswerEntry],
    files: &[String],
) -> String {
    let files_hint = if files.is_empty() {
        String::new()
    } else {
        format!("\n附加文件：{}", files.join("、"))
    };
    if plain {
        return format!(
            "[事项 #{}] 用户对事项「{}」发表了补充评论（状态保持为「{}」）：\n{}{files_hint}\n请结合补充说明跟进事项 #{}；若无需在对话中额外回复用户，请直接仅回复 [[SILENT]]。",
            item.number,
            item.title,
            status_zh(item.status),
            text,
            item.number
        );
    }
    let skipped: Vec<&str> = answers
        .iter()
        .filter(|a| a.skipped)
        .map(|a| a.prompt.as_str())
        .collect();
    let skip_hint = if skipped.is_empty() {
        String::new()
    } else {
        format!("\n（用户跳过了未作答的问题：{}）", skipped.join("、"))
    };
    format!(
        "[事项 #{}] 用户已回答事项「{}」的待拍板问题（状态已推进为「{}」）：\n{}{files_hint}{}\n请按回答继续推进事项 #{}；若无需在对话中额外回复用户，请直接仅回复 [[SILENT]]。",
        item.number,
        item.title,
        status_zh(item.status),
        text,
        skip_hint,
        item.number
    )
}

#[cfg(feature = "workspace")]
async fn wake_bot_session_best_effort(
    server: &Arc<Server>,
    bot: &BotRecord,
    item: &BotItem,
    kind: BotGroupItemEventKind,
    mut prompt: String,
) {
    if bot.paused || !super::bots::bots_enabled_for_home(&server.home) {
        return;
    }
    let origin = if let Some(origin) = &item.group_origin {
        BotItemSessionOrigin::Group(origin.clone())
    } else {
        let bot_id = item.bot_id.clone();
        let session_id = item.chat_session_id.clone();
        let Ok(origin) = run_items_op(server, move |store| {
            store.group_origin_for_session(&bot_id, session_id.as_ref())
        })
        .await
        else {
            return;
        };
        origin
    };
    let original_chat = match origin {
        BotItemSessionOrigin::Group(origin) => {
            let event = BotGroupItemEvent {
                bot_id: item.bot_id.clone(),
                item_id: item.id.clone(),
                number: item.number,
                kind,
            };
            let Ok(None) = super::bot_groups::enqueue_member_wake(
                server,
                origin.group_id,
                origin.thread_id,
                event,
                &prompt,
            )
            .await
            else {
                return;
            };
            prompt.insert_str(0, "[原群聊话题已删除或成员已移出，通知已回退至主对话]\n");
            None
        }
        BotItemSessionOrigin::Chat(session) => Some(session),
        BotItemSessionOrigin::Unavailable => None,
    };
    let Ok((target_thread, live, woke)) =
        resolve_wakeup_target(server, bot, original_chat.as_ref()).await
    else {
        return;
    };
    let delivery = choose_wakeup_delivery(&live, woke);
    let op = Op::UserInput {
        content: vec![InputContent::Text { text: prompt }],
        delivery,
        client_id: None,
    };
    let _ = server.submit(&target_thread, op).await;
}

#[cfg(feature = "workspace")]
async fn resolve_wakeup_target(
    server: &Arc<Server>,
    bot: &BotRecord,
    original_chat: Option<&ThreadId>,
) -> Result<(ThreadId, Arc<Live>, bool), String> {
    if let Some(orig_id) = original_chat
        && bot.chat_session_id.as_ref() != Some(orig_id)
        && let Ok(live) = server.live(orig_id)
    {
        return Ok((orig_id.clone(), live, false));
    }
    let (updated_bot, main_path) = ensure_or_create_main_chat_session(server, bot)
        .await
        .map_err(|e| e.message)?;
    let main_id = updated_bot
        .chat_session_id
        .ok_or_else(|| "missing bot main chat session id".to_owned())?;
    if let Ok(live) = server.live(&main_id) {
        return Ok((main_id, live, false));
    }
    let live = server
        .open_existing_headless(main_path)
        .await
        .map_err(|e| e.message)?;
    server.notify("sessions/changed", Value::Null);
    Ok((main_id, live, true))
}

#[cfg(feature = "workspace")]
fn choose_wakeup_delivery(live: &Live, woke: bool) -> InputDelivery {
    let has_active_turn = {
        let events = lock(&live.projection).snapshot();
        super::bot_sessions::active_turn_id_in_events(&events).is_some()
    };
    if has_active_turn && live.capabilities.steering == SteeringMode::Inject && !woke {
        InputDelivery::Steer
    } else {
        InputDelivery::FollowUp
    }
}
