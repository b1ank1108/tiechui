use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tiechui_protocol::app::BotRecord;
use tiechui_protocol::bot_items::{
    BOT_ITEM_COMMENT_FILES_MAX_COUNT, BOT_ITEM_DESCRIPTION_MAX_CHARS,
    BOT_ITEM_DONE_MEANS_MAX_CHARS, BOT_ITEM_LINK_LABEL_MAX_CHARS, BOT_ITEM_LINK_TARGET_MAX_CHARS,
    BOT_ITEM_LINKS_MAX_COUNT, BOT_ITEM_TEXT_MAX_CHARS, BOT_ITEM_WAIT_NOTE_MAX_CHARS, BotItem,
    BotItemActor, BotItemAnswerEntry, BotItemCancelBatchParams, BotItemCommentParams,
    BotItemCreateParams, BotItemDetail, BotItemEvent, BotItemEventKind, BotItemGetParams,
    BotItemLink, BotItemLinkKind, BotItemLinkParams, BotItemQuestion, BotItemQuestionInput,
    BotItemSnoozeParams, BotItemSource, BotItemStatus, BotItemUpdateParams, bot_item_stale_days,
    bot_item_stale_days_with_activity, format_stale_cancel_reason,
    validate_bot_item_question_input, validate_bot_item_title, validate_optional_bounded_text,
    validate_required_bounded_text,
};

use crate::bots::{
    BotError, BotResult, ensure_not_symlink, list_bots, with_bot_file_lock, write_atomic_file,
};
use crate::worktree::{now_ms, random_short_id};

const ITEMS_JSON_FILENAME: &str = "items.json";
const ITEMS_LOCK_FILENAME: &str = ".items.lock";
const ITEMS_FORMAT_VERSION: u32 = 1;
const SILENT_MARKER: &str = "[[SILENT]]";
const LEGACY_SILENT_MARKER: &str = "NO_REPLY";

#[derive(Debug, Clone, Serialize, Deserialize)]
struct BotItemsDiskFile {
    format_version: u32,
    next_number: u64,
    next_event_seq: u64,
    #[serde(default)]
    items: Vec<BotItem>,
    #[serde(default)]
    events: Vec<BotItemEvent>,
}

impl Default for BotItemsDiskFile {
    fn default() -> Self {
        Self {
            format_version: ITEMS_FORMAT_VERSION,
            next_number: 1,
            next_event_seq: 1,
            items: Vec::new(),
            events: Vec::new(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct BotItemLookup<'a> {
    pub item_id: Option<&'a str>,
    pub number: Option<u64>,
}

impl<'a> BotItemLookup<'a> {
    pub fn parse_flexible(raw: &'a str) -> BotResult<Self> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(BotError::invalid("事项标识不能为空"));
        }
        if let Some(num_raw) = trimmed.strip_prefix('#') {
            let n = num_raw
                .parse::<u64>()
                .ok()
                .filter(|&n| n >= 1)
                .ok_or_else(|| BotError::invalid(format!("无效的事项编号 {trimmed}")))?;
            return Ok(Self {
                item_id: None,
                number: Some(n),
            });
        }
        if let Ok(n) = trimmed.parse::<u64>() {
            if n == 0 {
                return Err(BotError::invalid("事项编号必须从 1 开始"));
            }
            return Ok(Self {
                item_id: None,
                number: Some(n),
            });
        }
        Ok(Self {
            item_id: Some(trimmed),
            number: None,
        })
    }
}

pub fn is_silent_bot_reply(raw: &str) -> bool {
    let trimmed = raw.trim();
    trimmed == SILENT_MARKER || trimmed == LEGACY_SILENT_MARKER
}

pub struct BotItemsStore {
    home: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BotItemCancelStaleOutcome {
    pub canceled_ids: Vec<String>,
    pub changed: bool,
}

impl BotItemsStore {
    pub fn new(home: PathBuf) -> Self {
        Self { home }
    }

    pub fn list(&self, bot_id: &str) -> BotResult<Vec<BotItem>> {
        self.list_at(bot_id, now_ms())
    }

    pub fn list_at(&self, bot_id: &str, now: u64) -> BotResult<Vec<BotItem>> {
        let bot = self.resolve_bot(bot_id)?;
        let items_path = bot.path.join(ITEMS_JSON_FILENAME);
        if !items_file_exists(&items_path)? {
            return Ok(Vec::new());
        }
        with_bot_file_lock(&bot.path.join(ITEMS_LOCK_FILENAME), || {
            let Some(mut disk) = read_items_file(&items_path)? else {
                return Ok(Vec::new());
            };
            if expire_due_snoozes(&mut disk, now) {
                write_items_file(&items_path, &disk)?;
            }
            Ok(sorted_items_at(&disk.items, now))
        })
    }

    pub fn get(&self, params: &BotItemGetParams) -> BotResult<BotItemDetail> {
        self.get_at(params, now_ms())
    }

    pub fn get_at(&self, params: &BotItemGetParams, now: u64) -> BotResult<BotItemDetail> {
        let bot = self.resolve_bot(&params.bot_id)?;
        let lookup = BotItemLookup {
            item_id: params.item_id.as_deref(),
            number: params.number,
        };
        self.read_detail(&bot, lookup, now)
    }

    pub fn get_by_ref(&self, bot_id: &str, raw_ref: &str) -> BotResult<BotItemDetail> {
        let bot = self.resolve_bot(bot_id)?;
        let lookup = BotItemLookup::parse_flexible(raw_ref)?;
        self.read_detail(&bot, lookup, now_ms())
    }

    fn read_detail(
        &self,
        bot: &BotRecord,
        lookup: BotItemLookup<'_>,
        now: u64,
    ) -> BotResult<BotItemDetail> {
        if lookup.item_id.is_none() && lookup.number.is_none() {
            return Err(BotError::invalid("必须提供 item_id 或 number"));
        }
        let items_path = bot.path.join(ITEMS_JSON_FILENAME);
        if !items_file_exists(&items_path)? {
            return Err(not_found_error(lookup));
        }
        with_bot_file_lock(&bot.path.join(ITEMS_LOCK_FILENAME), || {
            let mut disk = read_items_file(&items_path)?.unwrap_or_default();
            if expire_due_snoozes(&mut disk, now) {
                write_items_file(&items_path, &disk)?;
            }
            let idx = find_item_index(&disk.items, lookup)?;
            Ok(detail_for_item_at(&disk, idx, now))
        })
    }

    pub fn create(
        &self,
        params: &BotItemCreateParams,
        actor: BotItemActor,
    ) -> BotResult<BotItemDetail> {
        self.create_at(params, actor, now_ms())
    }

    pub fn create_at(
        &self,
        params: &BotItemCreateParams,
        actor: BotItemActor,
        now: u64,
    ) -> BotResult<BotItemDetail> {
        let bot = self.resolve_bot(&params.bot_id)?;
        let validated = validate_create_fields(params)?;
        self.mutate_bot(&bot, |disk| {
            expire_due_snoozes(disk, now);
            let idx = append_created_item(disk, &bot.id, validated, actor, now)?;
            if matches!(
                disk.items[idx].status,
                BotItemStatus::Done | BotItemStatus::Canceled
            ) {
                append_closed_item_journal(&bot.path, &disk.items[idx], now)?;
            }
            Ok(detail_for_item_at(disk, idx, now))
        })
    }

    pub fn update(
        &self,
        params: &BotItemUpdateParams,
        actor: BotItemActor,
    ) -> BotResult<BotItemDetail> {
        self.update_at(params, actor, now_ms())
    }

    pub fn update_at(
        &self,
        params: &BotItemUpdateParams,
        actor: BotItemActor,
        now: u64,
    ) -> BotResult<BotItemDetail> {
        let bot = self.resolve_bot(&params.bot_id)?;
        self.mutate_bot(&bot, |disk| {
            expire_due_snoozes(disk, now);
            let lookup = BotItemLookup::parse_flexible(&params.item_id)?;
            let idx = find_item_index(&disk.items, lookup)?;
            let prev_status = disk.items[idx].status;
            apply_item_update(disk, idx, params, &actor, now)?;
            let next_status = disk.items[idx].status;
            if prev_status != next_status
                && matches!(next_status, BotItemStatus::Done | BotItemStatus::Canceled)
            {
                append_closed_item_journal(&bot.path, &disk.items[idx], now)?;
            }
            Ok(detail_for_item_at(disk, idx, now))
        })
    }

    pub fn cancel_batch(
        &self,
        params: &BotItemCancelBatchParams,
        actor: BotItemActor,
    ) -> BotResult<Vec<BotItem>> {
        self.cancel_batch_at(params, actor, now_ms())
    }

    pub fn cancel_batch_at(
        &self,
        params: &BotItemCancelBatchParams,
        actor: BotItemActor,
        now: u64,
    ) -> BotResult<Vec<BotItem>> {
        if params.entries.is_empty() {
            return self.list_at(&params.bot_id, now);
        }
        let bot = self.resolve_bot(&params.bot_id)?;
        self.mutate_bot(&bot, |disk| {
            expire_due_snoozes(disk, now);
            let newly_canceled = apply_batch_cancels(disk, params, &actor, now)?;
            for idx in newly_canceled {
                append_closed_item_journal(&bot.path, &disk.items[idx], now)?;
            }
            Ok(sorted_items_at(&disk.items, now))
        })
    }

    pub fn cancel_stale_with_active(
        &self,
        bot_id: &str,
        actor: BotItemActor,
        is_link_active: impl Fn(&str) -> bool,
    ) -> BotResult<BotItemCancelStaleOutcome> {
        self.cancel_stale_at(bot_id, actor, now_ms(), is_link_active)
    }

    pub fn cancel_stale_at(
        &self,
        bot_id: &str,
        actor: BotItemActor,
        now: u64,
        is_link_active: impl Fn(&str) -> bool,
    ) -> BotResult<BotItemCancelStaleOutcome> {
        let bot = self.resolve_bot(bot_id)?;
        let items_path = bot.path.join(ITEMS_JSON_FILENAME);
        if !items_file_exists(&items_path)? {
            return Ok(BotItemCancelStaleOutcome {
                canceled_ids: Vec::new(),
                changed: false,
            });
        }
        with_bot_file_lock(&bot.path.join(ITEMS_LOCK_FILENAME), || {
            let Some(mut disk) = read_items_file(&items_path)? else {
                return Ok(BotItemCancelStaleOutcome {
                    canceled_ids: Vec::new(),
                    changed: false,
                });
            };
            let expired = expire_due_snoozes(&mut disk, now);
            let newly_canceled = apply_stale_cancels(&mut disk, &actor, now, &is_link_active);
            for &idx in &newly_canceled {
                append_closed_item_journal(&bot.path, &disk.items[idx], now)?;
            }
            let changed = expired || !newly_canceled.is_empty();
            if changed {
                write_items_file(&items_path, &disk)?;
            }
            let canceled_ids = newly_canceled
                .into_iter()
                .map(|idx| disk.items[idx].id.clone())
                .collect();
            Ok(BotItemCancelStaleOutcome {
                canceled_ids,
                changed,
            })
        })
    }

    pub fn comment(
        &self,
        params: &BotItemCommentParams,
        actor: BotItemActor,
    ) -> BotResult<BotItemDetail> {
        self.comment_at(params, actor, now_ms())
    }

    pub fn comment_at(
        &self,
        params: &BotItemCommentParams,
        actor: BotItemActor,
        now: u64,
    ) -> BotResult<BotItemDetail> {
        let bot = self.resolve_bot(&params.bot_id)?;
        self.mutate_bot(&bot, |disk| {
            expire_due_snoozes(disk, now);
            let lookup = BotItemLookup::parse_flexible(&params.item_id)?;
            let idx = find_item_index(&disk.items, lookup)?;
            apply_item_comment(disk, idx, params, &actor, now)?;
            Ok(detail_for_item_at(disk, idx, now))
        })
    }

    pub fn snooze(&self, params: &BotItemSnoozeParams) -> BotResult<BotItemDetail> {
        self.snooze_at(params, now_ms())
    }

    pub fn snooze_at(&self, params: &BotItemSnoozeParams, now: u64) -> BotResult<BotItemDetail> {
        let bot = self.resolve_bot(&params.bot_id)?;
        self.mutate_bot(&bot, |disk| {
            expire_due_snoozes(disk, now);
            let lookup = BotItemLookup::parse_flexible(&params.item_id)?;
            let idx = find_item_index(&disk.items, lookup)?;
            apply_item_snooze(disk, idx, params.snoozed_until, now)?;
            Ok(detail_for_item_at(disk, idx, now))
        })
    }

    pub fn link(
        &self,
        params: &BotItemLinkParams,
        actor: BotItemActor,
    ) -> BotResult<BotItemDetail> {
        self.link_at(params, actor, now_ms())
    }

    pub fn link_at(
        &self,
        params: &BotItemLinkParams,
        actor: BotItemActor,
        now: u64,
    ) -> BotResult<BotItemDetail> {
        let bot = self.resolve_bot(&params.bot_id)?;
        let link = validate_link(params.kind, &params.target, params.label.as_deref())?;
        self.mutate_bot(&bot, |disk| {
            expire_due_snoozes(disk, now);
            let lookup = BotItemLookup::parse_flexible(&params.item_id)?;
            let idx = find_item_index(&disk.items, lookup)?;
            apply_item_link(disk, idx, link, &actor, now)?;
            Ok(detail_for_item_at(disk, idx, now))
        })
    }

    pub fn bind_subagent(
        &self,
        bot_id: &str,
        item_number: u64,
        session_target: &str,
        label: Option<&str>,
        actor: BotItemActor,
    ) -> BotResult<BotItemDetail> {
        self.bind_subagent_at(bot_id, item_number, session_target, label, actor, now_ms())
    }

    pub fn bind_subagent_at(
        &self,
        bot_id: &str,
        item_number: u64,
        session_target: &str,
        label: Option<&str>,
        actor: BotItemActor,
        now: u64,
    ) -> BotResult<BotItemDetail> {
        let bot = self.resolve_bot(bot_id)?;
        let link = validate_link(BotItemLinkKind::Session, session_target, label)?;
        self.mutate_bot(&bot, |disk| {
            expire_due_snoozes(disk, now);
            let lookup = BotItemLookup {
                item_id: None,
                number: Some(item_number),
            };
            let idx = find_item_index(&disk.items, lookup)?;
            apply_subagent_binding(disk, idx, link, &actor, now)?;
            Ok(detail_for_item_at(disk, idx, now))
        })
    }

    fn resolve_bot(&self, bot_id: &str) -> BotResult<BotRecord> {
        list_bots(&self.home)?
            .into_iter()
            .find(|item| item.id == bot_id)
            .ok_or_else(|| BotError::invalid(format!("bot {bot_id} does not exist")))
    }

    fn mutate_bot<T>(
        &self,
        bot: &BotRecord,
        work: impl FnOnce(&mut BotItemsDiskFile) -> BotResult<T>,
    ) -> BotResult<T> {
        let items_path = bot.path.join(ITEMS_JSON_FILENAME);
        with_bot_file_lock(&bot.path.join(ITEMS_LOCK_FILENAME), || {
            let mut disk = read_items_file(&items_path)?.unwrap_or_default();
            let result = work(&mut disk)?;
            write_items_file(&items_path, &disk)?;
            Ok(result)
        })
    }
}

struct ValidatedCreate {
    title: String,
    description: Option<String>,
    done_means: Option<String>,
    status: BotItemStatus,
    wait_note: Option<String>,
    source: BotItemSource,
    chat_session_id: Option<tiechui_protocol::ThreadId>,
    question: Option<BotItemQuestionInput>,
    close_note: Option<String>,
}

fn validate_wait_note_for_status(
    status: BotItemStatus,
    raw_note: Option<&str>,
) -> BotResult<Option<String>> {
    if status == BotItemStatus::Waiting {
        let note = validate_required_bounded_text(
            raw_note.unwrap_or(""),
            "等待说明",
            BOT_ITEM_WAIT_NOTE_MAX_CHARS,
        )
        .map_err(|_| {
            BotError::invalid(format!(
                "waiting 状态必须填写等待说明（最长 {BOT_ITEM_WAIT_NOTE_MAX_CHARS} 字符）"
            ))
        })?;
        return Ok(Some(note));
    }
    if let Some(raw) = raw_note
        && !raw.trim().is_empty()
    {
        return Err(BotError::invalid("仅在 waiting 状态下允许设置等待说明"));
    }
    Ok(None)
}

fn validate_create_fields(params: &BotItemCreateParams) -> BotResult<ValidatedCreate> {
    let title = validate_bot_item_title(&params.title).map_err(BotError::invalid)?;
    let description = validate_optional_bounded_text(
        params.description.as_deref(),
        "事项说明",
        BOT_ITEM_DESCRIPTION_MAX_CHARS,
    )
    .map_err(BotError::invalid)?;
    let done_means = validate_optional_bounded_text(
        params.done_means.as_deref(),
        "完成标准",
        BOT_ITEM_DONE_MEANS_MAX_CHARS,
    )
    .map_err(BotError::invalid)?;
    let mut status = params.status.unwrap_or(BotItemStatus::Planned);
    let question = params
        .question
        .as_ref()
        .map(validate_bot_item_question_input)
        .transpose()
        .map_err(BotError::invalid)?;
    if question.is_some() && params.status.is_none() {
        status = BotItemStatus::NeedsYou;
    }
    if question.is_some() && status != BotItemStatus::NeedsYou {
        return Err(BotError::invalid("仅在 needs_you 状态下允许附带决策问题"));
    }
    let wait_note = validate_wait_note_for_status(status, params.wait_note.as_deref())?;
    let close_note = validate_close_note_for_status(status, params.close_note.as_deref())?;
    let chat_session_id = params
        .chat_session_id
        .as_ref()
        .filter(|id| !id.0.trim().is_empty())
        .cloned();
    Ok(ValidatedCreate {
        title,
        description,
        done_means,
        status,
        wait_note,
        source: params.source.unwrap_or_default(),
        chat_session_id,
        question,
        close_note,
    })
}

fn validate_close_note_for_status(
    status: BotItemStatus,
    raw_note: Option<&str>,
) -> BotResult<Option<String>> {
    if status == BotItemStatus::Canceled {
        let reason = validate_required_bounded_text(
            raw_note.unwrap_or(""),
            "取消原因",
            BOT_ITEM_TEXT_MAX_CHARS,
        )
        .map_err(|_| BotError::invalid("取消事项必须填写原因（最长 8000 字符）"))?;
        return Ok(Some(reason));
    }
    validate_optional_bounded_text(raw_note, "关闭说明", BOT_ITEM_TEXT_MAX_CHARS)
        .map_err(BotError::invalid)
}

fn append_created_item(
    disk: &mut BotItemsDiskFile,
    bot_id: &str,
    input: ValidatedCreate,
    actor: BotItemActor,
    now: u64,
) -> BotResult<usize> {
    let number = disk.next_number.max(1);
    disk.next_number = number.saturating_add(1);
    let item_id = format!("item-{}{}", random_short_id(0), random_short_id(1));
    let created_ev_id = alloc_event_id(disk);
    let mut last_event_id = created_ev_id.clone();
    let canceled_by_owner =
        input.status == BotItemStatus::Canceled && matches!(actor, BotItemActor::Owner);
    disk.events.push(BotItemEvent {
        id: created_ev_id,
        item_id: item_id.clone(),
        item_number: number,
        actor: actor.clone(),
        event: BotItemEventKind::Created {
            status: input.status,
            source: input.source,
        },
        at: now,
    });
    let question = input.question.map(|q| {
        let q_ev_id = alloc_event_id(disk);
        let built = BotItemQuestion {
            event_id: q_ev_id.clone(),
            context: q.context,
            questions: q.questions,
        };
        last_event_id = q_ev_id.clone();
        disk.events.push(BotItemEvent {
            id: q_ev_id,
            item_id: item_id.clone(),
            item_number: number,
            actor,
            event: BotItemEventKind::QuestionAsked {
                question: built.clone(),
            },
            at: now,
        });
        built
    });
    disk.items.push(BotItem {
        id: item_id,
        bot_id: bot_id.to_owned(),
        number,
        title: input.title,
        description: input.description,
        done_means: input.done_means,
        status: input.status,
        wait_note: input.wait_note,
        chat_session_id: input.chat_session_id,
        chat_title: None,
        source: input.source,
        links: Vec::new(),
        question,
        close_note: input.close_note,
        canceled_by_owner,
        snoozed_until: None,
        stale_days: None,
        version: 1,
        last_event_id,
        created_at: now,
        updated_at: now,
        last_activity_at: now,
    });
    Ok(disk.items.len() - 1)
}

fn apply_status_or_close_note_change(
    disk: &mut BotItemsDiskFile,
    idx: usize,
    next_status: BotItemStatus,
    has_close_note_patch: bool,
    next_close_note: Option<String>,
    actor: &BotItemActor,
    now: u64,
) -> bool {
    if next_status != disk.items[idx].status {
        transition_item_status(disk, idx, next_status, next_close_note, actor, now);
        return true;
    }
    if has_close_note_patch && disk.items[idx].close_note != next_close_note {
        disk.items[idx].close_note = next_close_note;
        return true;
    }
    false
}

fn apply_item_update(
    disk: &mut BotItemsDiskFile,
    idx: usize,
    params: &BotItemUpdateParams,
    actor: &BotItemActor,
    now: u64,
) -> BotResult<()> {
    if let Some(expected) = params.expected_version
        && disk.items[idx].version != expected
    {
        return Err(BotError::version_conflict(format!(
            "事项 #{} 已被更新（期望版本 v{expected}，当前版本 v{}），请刷新后再操作。",
            disk.items[idx].number, disk.items[idx].version
        )));
    }
    let prev_status = disk.items[idx].status;
    let next_status = resolve_target_status(&disk.items[idx], params, actor)?;
    let next_wait_note =
        resolve_updated_wait_note(&disk.items[idx], next_status, &params.wait_note)?;
    let validated_question = validate_question_patch(next_status, &params.question)?;
    let next_close_note = resolve_updated_close_note(
        &disk.items[idx],
        prev_status,
        next_status,
        &params.close_note,
    )?;
    let mut changed_fields = update_metadata_fields(&mut disk.items[idx], params)?;
    if disk.items[idx].wait_note != next_wait_note {
        disk.items[idx].wait_note = next_wait_note;
        if next_status == BotItemStatus::Waiting {
            changed_fields.push("wait_note".into());
        }
    }

    clear_snooze_for_actor(disk, idx, actor, now);
    let mut touched = !changed_fields.is_empty();
    if touched {
        record_event(
            disk,
            idx,
            actor.clone(),
            BotItemEventKind::Updated {
                fields: changed_fields,
            },
            now,
        );
    }
    touched |= apply_status_or_close_note_change(
        disk,
        idx,
        next_status,
        params.close_note.is_some(),
        next_close_note,
        actor,
        now,
    );
    touched |= apply_question_patch(disk, idx, validated_question, actor, now);
    if touched {
        bump_item_activity(&mut disk.items[idx], now);
    }
    Ok(())
}

fn resolve_updated_wait_note(
    item: &BotItem,
    next_status: BotItemStatus,
    patch: &Option<Option<String>>,
) -> BotResult<Option<String>> {
    if next_status == BotItemStatus::Waiting {
        let candidate = match patch {
            Some(opt) => opt.as_deref(),
            None => item.wait_note.as_deref(),
        };
        return validate_wait_note_for_status(BotItemStatus::Waiting, candidate);
    }
    if let Some(Some(raw)) = patch
        && !raw.trim().is_empty()
    {
        return Err(BotError::invalid("仅在 waiting 状态下允许设置等待说明"));
    }
    Ok(None)
}

fn resolve_target_status(
    item: &BotItem,
    params: &BotItemUpdateParams,
    actor: &BotItemActor,
) -> BotResult<BotItemStatus> {
    let target = match params.status {
        Some(status) => status,
        None if matches!(params.question, Some(Some(_))) => BotItemStatus::NeedsYou,
        None => item.status,
    };
    if item.status == BotItemStatus::Canceled
        && item.canceled_by_owner
        && target != BotItemStatus::Canceled
        && matches!(actor, BotItemActor::Bot { .. })
    {
        return Err(BotError::invalid(
            "该事项已被用户取消（canceled_by_owner），Bot 不能直接重新打开或变更状态；请先调用 comment 说明理由，由用户确认后再调整。",
        ));
    }
    Ok(target)
}

fn update_metadata_fields(
    item: &mut BotItem,
    params: &BotItemUpdateParams,
) -> BotResult<Vec<String>> {
    let mut fields = Vec::new();
    if let Some(raw_title) = &params.title {
        let title = validate_bot_item_title(raw_title).map_err(BotError::invalid)?;
        if item.title != title {
            item.title = title;
            fields.push("title".into());
        }
    }
    if let Some(patch_desc) = &params.description {
        let next = validate_optional_bounded_text(
            patch_desc.as_deref(),
            "事项说明",
            BOT_ITEM_DESCRIPTION_MAX_CHARS,
        )
        .map_err(BotError::invalid)?;
        if item.description != next {
            item.description = next;
            fields.push("description".into());
        }
    }
    if let Some(patch_done) = &params.done_means {
        let next = validate_optional_bounded_text(
            patch_done.as_deref(),
            "完成标准",
            BOT_ITEM_DONE_MEANS_MAX_CHARS,
        )
        .map_err(BotError::invalid)?;
        if item.done_means != next {
            item.done_means = next;
            fields.push("done_means".into());
        }
    }
    Ok(fields)
}

fn validate_question_patch(
    next_status: BotItemStatus,
    patch: &Option<Option<BotItemQuestionInput>>,
) -> BotResult<Option<Option<BotItemQuestionInput>>> {
    match patch {
        None => Ok(None),
        Some(None) => Ok(Some(None)),
        Some(Some(raw)) => {
            if next_status != BotItemStatus::NeedsYou {
                return Err(BotError::invalid("仅在 needs_you 状态下允许设置决策问题"));
            }
            let validated = validate_bot_item_question_input(raw).map_err(BotError::invalid)?;
            Ok(Some(Some(validated)))
        }
    }
}

fn resolve_updated_close_note(
    item: &BotItem,
    prev_status: BotItemStatus,
    next_status: BotItemStatus,
    patch_note: &Option<Option<String>>,
) -> BotResult<Option<String>> {
    let candidate = match patch_note {
        Some(opt) => opt.as_deref(),
        None if next_status == prev_status => item.close_note.as_deref(),
        None => None,
    };
    if next_status.is_open() && patch_note.is_none() {
        return Ok(None);
    }
    validate_close_note_for_status(next_status, candidate)
}

fn transition_item_status(
    disk: &mut BotItemsDiskFile,
    idx: usize,
    next_status: BotItemStatus,
    close_note: Option<String>,
    actor: &BotItemActor,
    now: u64,
) {
    let prev = disk.items[idx].status;
    disk.items[idx].status = next_status;
    disk.items[idx].close_note = close_note.clone();
    if prev == BotItemStatus::NeedsYou && next_status != BotItemStatus::NeedsYou {
        disk.items[idx].question = None;
    }
    if prev == BotItemStatus::Waiting && next_status != BotItemStatus::Waiting {
        disk.items[idx].wait_note = None;
    }
    if next_status == BotItemStatus::Canceled {
        disk.items[idx].canceled_by_owner = matches!(actor, BotItemActor::Owner);
        disk.items[idx].snoozed_until = None;
    } else if next_status == BotItemStatus::Done {
        disk.items[idx].snoozed_until = None;
    } else if matches!(actor, BotItemActor::Owner) {
        disk.items[idx].canceled_by_owner = false;
    }
    record_event(
        disk,
        idx,
        actor.clone(),
        BotItemEventKind::StatusChanged {
            from: prev,
            to: next_status,
            note: close_note,
        },
        now,
    );
}

fn apply_question_patch(
    disk: &mut BotItemsDiskFile,
    idx: usize,
    patch: Option<Option<BotItemQuestionInput>>,
    actor: &BotItemActor,
    now: u64,
) -> bool {
    match patch {
        None => false,
        Some(None) => disk.items[idx].question.take().is_some(),
        Some(Some(q_input)) => {
            let ev_id = alloc_event_id(disk);
            let question = BotItemQuestion {
                event_id: ev_id.clone(),
                context: q_input.context,
                questions: q_input.questions,
            };
            disk.items[idx].question = Some(question.clone());
            push_event_with_id(
                disk,
                idx,
                ev_id,
                actor.clone(),
                BotItemEventKind::QuestionAsked { question },
                now,
            );
            true
        }
    }
}

fn apply_batch_cancels(
    disk: &mut BotItemsDiskFile,
    params: &BotItemCancelBatchParams,
    actor: &BotItemActor,
    now: u64,
) -> BotResult<Vec<usize>> {
    let mut resolved = Vec::with_capacity(params.entries.len());
    for entry in &params.entries {
        let lookup = BotItemLookup::parse_flexible(&entry.item_id)?;
        let idx = find_item_index(&disk.items, lookup)?;
        let reason =
            validate_required_bounded_text(&entry.reason, "取消原因", BOT_ITEM_TEXT_MAX_CHARS)
                .map_err(BotError::invalid)?;
        resolved.push((idx, reason));
    }
    let mut newly_canceled = Vec::new();
    for (idx, reason) in resolved {
        if disk.items[idx].status == BotItemStatus::Canceled {
            continue;
        }
        clear_snooze_for_actor(disk, idx, actor, now);
        transition_item_status(disk, idx, BotItemStatus::Canceled, Some(reason), actor, now);
        bump_item_activity(&mut disk.items[idx], now);
        newly_canceled.push(idx);
    }
    Ok(newly_canceled)
}

fn apply_stale_cancels(
    disk: &mut BotItemsDiskFile,
    actor: &BotItemActor,
    now: u64,
    is_link_active: &impl Fn(&str) -> bool,
) -> Vec<usize> {
    let mut newly_canceled = Vec::new();
    for idx in 0..disk.items.len() {
        let has_active_session = disk.items[idx]
            .links
            .iter()
            .any(|link| link.kind == BotItemLinkKind::Session && is_link_active(&link.target));
        let Some(days) =
            bot_item_stale_days_with_activity(&disk.items[idx], now, has_active_session)
        else {
            continue;
        };
        let reason = format_stale_cancel_reason(days);
        clear_snooze_for_actor(disk, idx, actor, now);
        transition_item_status(disk, idx, BotItemStatus::Canceled, Some(reason), actor, now);
        bump_item_activity(&mut disk.items[idx], now);
        newly_canceled.push(idx);
    }
    newly_canceled
}

fn sanitize_comment_files(raw: &[String]) -> BotResult<Vec<String>> {
    let mut out = Vec::with_capacity(raw.len());
    for entry in raw {
        let Some(cleaned) = validate_optional_bounded_text(
            Some(entry.as_str()),
            "附件路径",
            BOT_ITEM_LINK_TARGET_MAX_CHARS,
        )
        .map_err(BotError::invalid)?
        else {
            continue;
        };
        if !out.contains(&cleaned) {
            out.push(cleaned);
        }
    }
    if out.len() > BOT_ITEM_COMMENT_FILES_MAX_COUNT {
        return Err(BotError::invalid(format!(
            "单条评论最多附带 {BOT_ITEM_COMMENT_FILES_MAX_COUNT} 个文件路径"
        )));
    }
    Ok(out)
}

fn apply_item_comment(
    disk: &mut BotItemsDiskFile,
    idx: usize,
    params: &BotItemCommentParams,
    actor: &BotItemActor,
    now: u64,
) -> BotResult<()> {
    let files = sanitize_comment_files(&params.files)?;
    if matches!(actor, BotItemActor::Owner) {
        apply_owner_comment(disk, idx, params, files, now)
    } else {
        let text =
            validate_required_bounded_text(&params.text, "评论内容", BOT_ITEM_TEXT_MAX_CHARS)
                .map_err(BotError::invalid)?;
        clear_snooze_for_actor(disk, idx, actor, now);
        record_event(
            disk,
            idx,
            actor.clone(),
            BotItemEventKind::Commented {
                text,
                plain: true,
                answered_event_id: None,
                answers: Vec::new(),
                files,
            },
            now,
        );
        bump_item_activity(&mut disk.items[idx], now);
        Ok(())
    }
}

fn apply_owner_comment(
    disk: &mut BotItemsDiskFile,
    idx: usize,
    params: &BotItemCommentParams,
    files: Vec<String>,
    now: u64,
) -> BotResult<()> {
    let answered_event_id = verify_owner_question_version(&disk.items[idx], params)?;
    let answers = sanitize_answer_entries(&params.answers)?;
    let text = resolve_owner_comment_text(&params.text, &answers, &files)?;

    clear_snooze_for_actor(disk, idx, &BotItemActor::Owner, now);
    record_event(
        disk,
        idx,
        BotItemActor::Owner,
        BotItemEventKind::Commented {
            text,
            plain: params.plain,
            answered_event_id,
            answers,
            files,
        },
        now,
    );
    if disk.items[idx].status == BotItemStatus::NeedsYou && !params.plain {
        transition_item_status(
            disk,
            idx,
            BotItemStatus::Working,
            None,
            &BotItemActor::Owner,
            now,
        );
    }
    bump_item_activity(&mut disk.items[idx], now);
    Ok(())
}

fn verify_owner_question_version(
    item: &BotItem,
    params: &BotItemCommentParams,
) -> BotResult<Option<String>> {
    if params.plain {
        return Ok(None);
    }
    let current_id = item.question.as_ref().map(|q| q.event_id.as_str());
    if let Some(expected) = params.question_event_id.as_deref() {
        if current_id != Some(expected) {
            return Err(BotError::conflict(format!(
                "事项 #{} 上的提问已更新或已结束，请核对最新问题后再发送。",
                item.number
            )));
        }
        return Ok(Some(expected.to_owned()));
    }
    if !params.answers.is_empty() && current_id.is_none() {
        return Err(BotError::conflict(format!(
            "事项 #{} 当前没有待回答的问题，请刷新后重试。",
            item.number
        )));
    }
    Ok(current_id.map(str::to_owned))
}

fn sanitize_answer_entries(raw: &[BotItemAnswerEntry]) -> BotResult<Vec<BotItemAnswerEntry>> {
    let mut out = Vec::with_capacity(raw.len());
    for entry in raw {
        let prompt =
            validate_required_bounded_text(&entry.prompt, "问题题干", BOT_ITEM_TEXT_MAX_CHARS)
                .map_err(BotError::invalid)?;
        let mut selected = Vec::with_capacity(entry.selected.len());
        for choice in &entry.selected {
            selected.push(
                validate_required_bounded_text(choice, "已选选项", BOT_ITEM_TEXT_MAX_CHARS)
                    .map_err(BotError::invalid)?,
            );
        }
        let custom_text = validate_optional_bounded_text(
            entry.custom_text.as_deref(),
            "补充回答",
            BOT_ITEM_TEXT_MAX_CHARS,
        )
        .map_err(BotError::invalid)?;
        let skipped = entry.skipped || (selected.is_empty() && custom_text.is_none());
        out.push(BotItemAnswerEntry {
            prompt,
            selected,
            custom_text,
            skipped,
        });
    }
    Ok(out)
}

fn resolve_owner_comment_text(
    raw_text: &str,
    answers: &[BotItemAnswerEntry],
    files: &[String],
) -> BotResult<String> {
    if let Some(explicit) =
        validate_optional_bounded_text(Some(raw_text), "评论内容", BOT_ITEM_TEXT_MAX_CHARS)
            .map_err(BotError::invalid)?
    {
        return Ok(explicit);
    }
    if answers.is_empty() || answers.iter().all(|a| a.skipped) {
        if !files.is_empty() {
            return Ok(format!("附加了 {} 个文件", files.len()));
        }
        return Err(BotError::invalid("回答或评论内容不能为空"));
    }
    let synthesized = answers
        .iter()
        .map(format_single_answer_line)
        .collect::<Vec<_>>()
        .join("\n");
    validate_required_bounded_text(&synthesized, "回答汇总", BOT_ITEM_TEXT_MAX_CHARS)
        .map_err(BotError::invalid)
}

fn format_single_answer_line(entry: &BotItemAnswerEntry) -> String {
    if entry.skipped {
        return format!("- {}：未作答（已跳过）", entry.prompt);
    }
    let mut parts = entry.selected.clone();
    if let Some(custom) = &entry.custom_text {
        parts.push(custom.clone());
    }
    format!("- {}：{}", entry.prompt, parts.join("；"))
}

fn apply_item_snooze(
    disk: &mut BotItemsDiskFile,
    idx: usize,
    snoozed_until: Option<u64>,
    now: u64,
) -> BotResult<()> {
    match snoozed_until {
        Some(until) => {
            if !disk.items[idx].status.is_open() {
                return Err(BotError::invalid("仅未完结事项支持设置延后提醒"));
            }
            if until <= now {
                return Err(BotError::invalid("延后到期时间必须晚于当前时间"));
            }
            disk.items[idx].snoozed_until = Some(until);
            disk.items[idx].updated_at = now.max(disk.items[idx].updated_at);
            disk.items[idx].version = disk.items[idx].version.saturating_add(1);
            record_event(
                disk,
                idx,
                BotItemActor::Owner,
                BotItemEventKind::Snoozed {
                    snoozed_until: until,
                },
                now,
            );
        }
        None => {
            if disk.items[idx].snoozed_until.take().is_some() {
                disk.items[idx].updated_at = now.max(disk.items[idx].updated_at);
                disk.items[idx].version = disk.items[idx].version.saturating_add(1);
                record_event(
                    disk,
                    idx,
                    BotItemActor::Owner,
                    BotItemEventKind::Unsnoozed {
                        reason: "manual".into(),
                    },
                    now,
                );
            }
        }
    }
    Ok(())
}

fn validate_link(
    kind: BotItemLinkKind,
    raw_target: &str,
    raw_label: Option<&str>,
) -> BotResult<BotItemLink> {
    let target =
        validate_required_bounded_text(raw_target, "关联引用目标", BOT_ITEM_LINK_TARGET_MAX_CHARS)
            .map_err(BotError::invalid)?;
    if kind == BotItemLinkKind::Url
        && !target.starts_with("http://")
        && !target.starts_with("https://")
    {
        return Err(BotError::invalid("外部链接必须以 http:// 或 https:// 开头"));
    }
    let label =
        validate_optional_bounded_text(raw_label, "引用标签", BOT_ITEM_LINK_LABEL_MAX_CHARS)
            .map_err(BotError::invalid)?;
    Ok(BotItemLink {
        kind,
        target,
        label,
        active: None,
    })
}

fn upsert_link_entry(links: &mut Vec<BotItemLink>, link: &BotItemLink) -> BotResult<bool> {
    if let Some(existing) = links
        .iter_mut()
        .find(|item| item.kind == link.kind && item.target == link.target)
    {
        if link.label.is_some() && existing.label != link.label {
            existing.label = link.label.clone();
            return Ok(true);
        }
        return Ok(false);
    }
    if links.len() >= BOT_ITEM_LINKS_MAX_COUNT {
        return Err(BotError::invalid(format!(
            "单条事项最多绑定 {BOT_ITEM_LINKS_MAX_COUNT} 条关联引用"
        )));
    }
    links.push(link.clone());
    Ok(true)
}

fn apply_item_link(
    disk: &mut BotItemsDiskFile,
    idx: usize,
    link: BotItemLink,
    actor: &BotItemActor,
    now: u64,
) -> BotResult<()> {
    clear_snooze_for_actor(disk, idx, actor, now);
    if upsert_link_entry(&mut disk.items[idx].links, &link)? {
        record_event(
            disk,
            idx,
            actor.clone(),
            BotItemEventKind::Linked { link },
            now,
        );
        bump_item_activity(&mut disk.items[idx], now);
    }
    Ok(())
}

fn apply_subagent_binding(
    disk: &mut BotItemsDiskFile,
    idx: usize,
    link: BotItemLink,
    actor: &BotItemActor,
    now: u64,
) -> BotResult<()> {
    if disk.items[idx].status == BotItemStatus::Canceled && disk.items[idx].canceled_by_owner {
        return Err(BotError::invalid(
            "该事项已被用户取消，不能直接绑定后台子代理重开；请先发表事项评论征询用户。",
        ));
    }
    clear_snooze_for_actor(disk, idx, actor, now);
    let inserted = upsert_link_entry(&mut disk.items[idx].links, &link)?;
    if inserted {
        record_event(
            disk,
            idx,
            actor.clone(),
            BotItemEventKind::Linked { link },
            now,
        );
    }
    if disk.items[idx].status == BotItemStatus::Planned {
        transition_item_status(disk, idx, BotItemStatus::Working, None, actor, now);
    }
    bump_item_activity(&mut disk.items[idx], now);
    Ok(())
}

fn expire_due_snoozes(disk: &mut BotItemsDiskFile, now: u64) -> bool {
    let mut changed = false;
    for idx in 0..disk.items.len() {
        let expired = disk.items[idx]
            .snoozed_until
            .is_some_and(|until| until <= now);
        if expired {
            disk.items[idx].snoozed_until = None;
            disk.items[idx].updated_at = now.max(disk.items[idx].updated_at);
            disk.items[idx].version = disk.items[idx].version.saturating_add(1);
            record_event(
                disk,
                idx,
                BotItemActor::System {
                    reason: "snooze_expired".into(),
                },
                BotItemEventKind::Unsnoozed {
                    reason: "expired".into(),
                },
                now,
            );
            changed = true;
        }
    }
    changed
}

fn clear_snooze_for_actor(disk: &mut BotItemsDiskFile, idx: usize, actor: &BotItemActor, now: u64) {
    if disk.items[idx].snoozed_until.take().is_some() {
        let reason = match actor {
            BotItemActor::Owner => "owner_reply",
            BotItemActor::Bot { .. } => "bot_activity",
            BotItemActor::System { .. } => "system",
        };
        record_event(
            disk,
            idx,
            actor.clone(),
            BotItemEventKind::Unsnoozed {
                reason: reason.into(),
            },
            now,
        );
    }
}

fn bump_item_activity(item: &mut BotItem, now: u64) {
    let ts = now.max(item.updated_at);
    item.updated_at = ts;
    item.last_activity_at = ts.max(item.last_activity_at);
    item.version = item.version.saturating_add(1);
}

fn alloc_event_id(disk: &mut BotItemsDiskFile) -> String {
    let seq = disk.next_event_seq.max(1);
    disk.next_event_seq = seq.saturating_add(1);
    format!("e{seq}")
}

fn record_event(
    disk: &mut BotItemsDiskFile,
    idx: usize,
    actor: BotItemActor,
    kind: BotItemEventKind,
    now: u64,
) {
    let ev_id = alloc_event_id(disk);
    push_event_with_id(disk, idx, ev_id, actor, kind, now);
}

fn push_event_with_id(
    disk: &mut BotItemsDiskFile,
    idx: usize,
    ev_id: String,
    actor: BotItemActor,
    kind: BotItemEventKind,
    now: u64,
) {
    let item_id = disk.items[idx].id.clone();
    let item_number = disk.items[idx].number;
    disk.items[idx].last_event_id = ev_id.clone();
    disk.events.push(BotItemEvent {
        id: ev_id,
        item_id,
        item_number,
        actor,
        event: kind,
        at: now,
    });
}

fn find_item_index(items: &[BotItem], lookup: BotItemLookup<'_>) -> BotResult<usize> {
    items
        .iter()
        .position(|item| {
            let id_ok = lookup.item_id.is_none_or(|id| item.id == id);
            let num_ok = lookup.number.is_none_or(|num| item.number == num);
            id_ok && num_ok
        })
        .ok_or_else(|| not_found_error(lookup))
}

fn not_found_error(lookup: BotItemLookup<'_>) -> BotError {
    if let Some(num) = lookup.number {
        BotError::invalid(format!("事项 #{num} 不存在"))
    } else if let Some(id) = lookup.item_id {
        BotError::invalid(format!("事项 {id} 不存在"))
    } else {
        BotError::invalid("事项不存在")
    }
}

fn detail_for_item_at(disk: &BotItemsDiskFile, idx: usize, now: u64) -> BotItemDetail {
    let mut item = disk.items[idx].clone();
    item.stale_days = bot_item_stale_days(&item, now);
    let events = disk
        .events
        .iter()
        .filter(|ev| ev.item_id == item.id)
        .cloned()
        .collect();
    BotItemDetail { item, events }
}

fn sorted_items_at(items: &[BotItem], now: u64) -> Vec<BotItem> {
    let mut out = items.to_vec();
    for item in &mut out {
        item.stale_days = bot_item_stale_days(item, now);
    }
    out.sort_by(|a, b| {
        b.last_activity_at
            .cmp(&a.last_activity_at)
            .then_with(|| b.number.cmp(&a.number))
    });
    out
}

fn items_file_exists(path: &Path) -> BotResult<bool> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_file() {
                return Err(BotError::invalid(format!(
                    "{} must be a regular file",
                    path.display()
                )));
            }
            Ok(true)
        }
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err.into()),
    }
}

fn read_items_file(path: &Path) -> BotResult<Option<BotItemsDiskFile>> {
    if !items_file_exists(path)? {
        return Ok(None);
    }
    let bytes = fs::read(path)?;
    let mut parsed: BotItemsDiskFile = serde_json::from_slice(&bytes)
        .map_err(|e| BotError::internal(format!("invalid {}: {e}", path.display())))?;
    if parsed.format_version != ITEMS_FORMAT_VERSION {
        return Err(BotError::internal(format!(
            "unsupported items.json format_version {}",
            parsed.format_version
        )));
    }
    for item in &mut parsed.items {
        item.stale_days = None;
    }
    Ok(Some(parsed))
}

fn write_items_file(path: &Path, disk: &BotItemsDiskFile) -> BotResult<()> {
    ensure_not_symlink(path)?;
    debug_assert!(disk.items.iter().all(|item| item.stale_days.is_none()));
    let mut bytes = serde_json::to_vec_pretty(disk)?;
    bytes.push(b'\n');
    write_atomic_file(path, &bytes, true)?;
    Ok(())
}

fn utc_ymd_from_ms(epoch_ms: u64) -> (i32, u32, u32) {
    let days = (epoch_ms / 86_400_000) as i64;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = (y + i64::from(m <= 2)) as i32;
    (year, m as u32, d as u32)
}

fn sanitize_journal_title(title: &str) -> String {
    title
        .replace(['\r', '\n'], " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn append_closed_item_journal(bot_dir: &Path, item: &BotItem, now: u64) -> BotResult<()> {
    let (year, month, day) = utc_ymd_from_ms(now);
    let journal_dir = bot_dir.join("memory").join("journal");
    tiechui_config::private::create_dir_all(&journal_dir)?;
    let journal_path = journal_dir.join(format!("{year:04}-{month:02}.md"));
    let line = format!(
        "- {year:04}-{month:02}-{day:02} | #{} | {} | {}",
        item.number,
        item.status.as_str(),
        sanitize_journal_title(&item.title)
    );
    let existing = match fs::read_to_string(&journal_path) {
        Ok(text) => text,
        Err(err) if err.kind() == ErrorKind::NotFound => String::new(),
        Err(err) => return Err(err.into()),
    };
    if existing
        .lines()
        .any(|existing_line| existing_line.trim() == line)
    {
        return Ok(());
    }
    let mut next = existing;
    if !next.is_empty() && !next.ends_with('\n') {
        next.push('\n');
    }
    next.push_str(&line);
    next.push('\n');
    write_atomic_file(&journal_path, next.as_bytes(), true)?;
    Ok(())
}
