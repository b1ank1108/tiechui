use std::collections::HashSet;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{ThreadId, is_false};

pub const BOT_ITEM_TITLE_MAX_CHARS: usize = 200;
pub const BOT_ITEM_DESCRIPTION_MAX_CHARS: usize = 20_000;
pub const BOT_ITEM_DONE_MEANS_MAX_CHARS: usize = 2_000;
pub const BOT_ITEM_TEXT_MAX_CHARS: usize = 8_000;
pub const BOT_ITEM_LINKS_MAX_COUNT: usize = 1_000;
pub const BOT_ITEM_LINK_TARGET_MAX_CHARS: usize = 2_000;
pub const BOT_ITEM_LINK_LABEL_MAX_CHARS: usize = 200;
pub const BOT_ITEM_QUESTIONS_MAX_COUNT: usize = 5;
pub const BOT_ITEM_OPTIONS_MAX_COUNT: usize = 8;
pub const BOT_ITEM_QUESTION_PROMPT_MAX_CHARS: usize = 500;
pub const BOT_ITEM_OPTION_LABEL_MAX_CHARS: usize = 150;
pub const BOT_ITEM_OPTION_DETAIL_MAX_CHARS: usize = 500;
pub const BOT_ITEM_WAIT_NOTE_MAX_CHARS: usize = 200;
pub const BOT_ITEM_COMMENT_FILES_MAX_COUNT: usize = 20;
pub const BOT_ITEM_STALE_ACTIVE_DAYS: u32 = 5;
pub const BOT_ITEM_STALE_PLANNED_DAYS: u32 = 15;
pub const BOT_ITEM_DAY_MS: u64 = 86_400_000;

/// JSON-RPC error code returned when a user submits an answer against a stale question version.
pub const BOT_ITEM_QUESTION_CONFLICT_CODE: i64 = -32049;
/// JSON-RPC error code returned when an update carries a stale `expected_version`.
pub const BOT_ITEM_VERSION_CONFLICT_CODE: i64 = -32050;

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum BotItemStatus {
    Planned,
    Working,
    Waiting,
    NeedsYou,
    Done,
    Canceled,
}

impl BotItemStatus {
    pub fn is_open(self) -> bool {
        matches!(
            self,
            Self::Planned | Self::Working | Self::Waiting | Self::NeedsYou
        )
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Planned => "planned",
            Self::Working => "working",
            Self::Waiting => "waiting",
            Self::NeedsYou => "needs_you",
            Self::Done => "done",
            Self::Canceled => "canceled",
        }
    }
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum BotItemSource {
    #[default]
    Manual,
    Subagent,
    Schedule,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum BotItemLinkKind {
    File,
    Url,
    Session,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BotItemLink {
    pub kind: BotItemLinkKind,
    pub target: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// Populated on read for `session` links when a linked background subagent or session is still running.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active: Option<bool>,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BotItemQuestionOption {
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BotItemQuestionItem {
    pub prompt: String,
    #[serde(default)]
    pub options: Vec<BotItemQuestionOption>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recommended: Option<usize>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub multi: bool,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BotItemQuestionInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<String>,
    pub questions: Vec<BotItemQuestionItem>,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BotItemQuestion {
    pub event_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<String>,
    pub questions: Vec<BotItemQuestionItem>,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BotItemAnswerEntry {
    pub prompt: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub selected: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_text: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub skipped: bool,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BotItemActor {
    Owner,
    Bot {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<ThreadId>,
    },
    System {
        reason: String,
    },
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BotItemEventKind {
    Created {
        status: BotItemStatus,
        source: BotItemSource,
    },
    Updated {
        fields: Vec<String>,
    },
    StatusChanged {
        from: BotItemStatus,
        to: BotItemStatus,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
    },
    QuestionAsked {
        question: BotItemQuestion,
    },
    Commented {
        text: String,
        #[serde(default, skip_serializing_if = "is_false")]
        plain: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        answered_event_id: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        answers: Vec<BotItemAnswerEntry>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        files: Vec<String>,
    },
    Linked {
        link: BotItemLink,
    },
    Snoozed {
        snoozed_until: u64,
    },
    Unsnoozed {
        reason: String,
    },
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BotItemEvent {
    pub id: String,
    pub item_id: String,
    pub item_number: u64,
    pub actor: BotItemActor,
    pub event: BotItemEventKind,
    pub at: u64,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BotItem {
    pub id: String,
    pub bot_id: String,
    pub number: u64,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub done_means: Option<String>,
    pub status: BotItemStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_note: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat_session_id: Option<ThreadId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat_title: Option<String>,
    pub source: BotItemSource,
    #[serde(default)]
    pub links: Vec<BotItemLink>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub question: Option<BotItemQuestion>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub close_note: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub canceled_by_owner: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snoozed_until: Option<u64>,
    /// Stale threshold in days (`5` or `15`) when stale; computed on read and never persisted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub stale_days: Option<u32>,
    pub version: u64,
    pub last_event_id: String,
    pub created_at: u64,
    pub updated_at: u64,
    pub last_activity_at: u64,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BotItemsListParams {
    pub bot_id: String,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BotItemGetParams {
    pub bot_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub item_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub number: Option<u64>,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BotItemDetail {
    pub item: BotItem,
    pub events: Vec<BotItemEvent>,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BotItemCreateParams {
    pub bot_id: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub done_means: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub status: Option<BotItemStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub wait_note: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub chat_session_id: Option<ThreadId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub source: Option<BotItemSource>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub question: Option<BotItemQuestionInput>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub close_note: Option<String>,
}

fn deserialize_patch<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BotItemUpdateParams {
    pub bot_id: String,
    pub item_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub expected_version: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub title: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_patch"
    )]
    #[cfg_attr(feature = "typescript", ts(optional = nullable, as = "Option<String>"))]
    #[schemars(with = "Option<String>")]
    pub description: Option<Option<String>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_patch"
    )]
    #[cfg_attr(feature = "typescript", ts(optional = nullable, as = "Option<String>"))]
    #[schemars(with = "Option<String>")]
    pub done_means: Option<Option<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub status: Option<BotItemStatus>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_patch"
    )]
    #[cfg_attr(feature = "typescript", ts(optional = nullable, as = "Option<String>"))]
    #[schemars(with = "Option<String>")]
    pub wait_note: Option<Option<String>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_patch"
    )]
    #[cfg_attr(feature = "typescript", ts(optional = nullable, as = "Option<String>"))]
    #[schemars(with = "Option<String>")]
    pub close_note: Option<Option<String>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_patch"
    )]
    #[cfg_attr(
        feature = "typescript",
        ts(optional = nullable, as = "Option<BotItemQuestionInput>")
    )]
    #[schemars(with = "Option<BotItemQuestionInput>")]
    pub question: Option<Option<BotItemQuestionInput>>,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BotItemCancelEntry {
    pub item_id: String,
    pub reason: String,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BotItemCancelBatchParams {
    pub bot_id: String,
    pub entries: Vec<BotItemCancelEntry>,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BotItemCancelStaleParams {
    pub bot_id: String,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BotItemCancelStaleResult {
    pub canceled_ids: Vec<String>,
    pub items: Vec<BotItem>,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BotItemCommentParams {
    pub bot_id: String,
    pub item_id: String,
    pub text: String,
    #[serde(default)]
    #[cfg_attr(feature = "typescript", ts(optional, as = "Option<bool>"))]
    pub plain: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub question_event_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(
        feature = "typescript",
        ts(optional, as = "Option<Vec<BotItemAnswerEntry>>")
    )]
    pub answers: Vec<BotItemAnswerEntry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(feature = "typescript", ts(optional, as = "Option<Vec<String>>"))]
    pub files: Vec<String>,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BotItemSnoozeParams {
    pub bot_id: String,
    pub item_id: String,
    #[serde(default)]
    pub snoozed_until: Option<u64>,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BotItemLinkParams {
    pub bot_id: String,
    pub item_id: String,
    pub kind: BotItemLinkKind,
    pub target: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub label: Option<String>,
}

/// The `bots/items_changed` notification.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BotsItemsChanged {
    pub bot_id: String,
    pub items: Vec<BotItem>,
}

pub fn bot_item_has_active_session_link(item: &BotItem) -> bool {
    item.links
        .iter()
        .any(|link| link.kind == BotItemLinkKind::Session && link.active == Some(true))
}

pub fn bot_item_stale_days_with_activity(
    item: &BotItem,
    now_ms: u64,
    has_active_session: bool,
) -> Option<u32> {
    if !item.status.is_open() {
        return None;
    }
    if item.snoozed_until.is_some_and(|until| until > now_ms) {
        return None;
    }
    let threshold = match item.status {
        BotItemStatus::Planned => BOT_ITEM_STALE_PLANNED_DAYS,
        BotItemStatus::NeedsYou => BOT_ITEM_STALE_ACTIVE_DAYS,
        BotItemStatus::Working | BotItemStatus::Waiting => {
            if has_active_session {
                return None;
            }
            BOT_ITEM_STALE_ACTIVE_DAYS
        }
        BotItemStatus::Done | BotItemStatus::Canceled => return None,
    };
    let threshold_ms = u64::from(threshold) * BOT_ITEM_DAY_MS;
    (now_ms.saturating_sub(item.last_activity_at) >= threshold_ms).then_some(threshold)
}

pub fn bot_item_stale_days(item: &BotItem, now_ms: u64) -> Option<u32> {
    bot_item_stale_days_with_activity(item, now_ms, bot_item_has_active_session_link(item))
}

pub fn format_stale_cancel_reason(stale_days: u32) -> String {
    format!("超过 {stale_days} 天无活动")
}

pub fn validate_bot_item_title(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("事项标题不能为空".into());
    }
    let count = trimmed.chars().count();
    if count > BOT_ITEM_TITLE_MAX_CHARS {
        return Err(format!(
            "事项标题长度为 {count} 字符，超出上限 {BOT_ITEM_TITLE_MAX_CHARS} 字符"
        ));
    }
    Ok(trimmed.to_owned())
}

pub fn validate_optional_bounded_text(
    raw: Option<&str>,
    field_label: &str,
    max_chars: usize,
) -> Result<Option<String>, String> {
    let Some(value) = raw else {
        return Ok(None);
    };
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let count = trimmed.chars().count();
    if count > max_chars {
        return Err(format!(
            "{field_label}长度为 {count} 字符，超出上限 {max_chars} 字符"
        ));
    }
    Ok(Some(trimmed.to_owned()))
}

pub fn validate_required_bounded_text(
    raw: &str,
    field_label: &str,
    max_chars: usize,
) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(format!("{field_label}不能为空"));
    }
    let count = trimmed.chars().count();
    if count > max_chars {
        return Err(format!(
            "{field_label}长度为 {count} 字符，超出上限 {max_chars} 字符"
        ));
    }
    Ok(trimmed.to_owned())
}

fn validate_question_option(opt: &BotItemQuestionOption) -> Result<BotItemQuestionOption, String> {
    let label =
        validate_required_bounded_text(&opt.label, "问题选项", BOT_ITEM_OPTION_LABEL_MAX_CHARS)?;
    let detail = validate_optional_bounded_text(
        opt.detail.as_deref(),
        "选项说明",
        BOT_ITEM_OPTION_DETAIL_MAX_CHARS,
    )?;
    Ok(BotItemQuestionOption { label, detail })
}

fn validate_single_question_item(
    item: &BotItemQuestionItem,
) -> Result<BotItemQuestionItem, String> {
    let prompt = validate_required_bounded_text(
        &item.prompt,
        "问题正文",
        BOT_ITEM_QUESTION_PROMPT_MAX_CHARS,
    )?;
    if item.options.len() > BOT_ITEM_OPTIONS_MAX_COUNT {
        return Err(format!(
            "单道问题最多包含 {BOT_ITEM_OPTIONS_MAX_COUNT} 个预设选项"
        ));
    }
    let mut seen_labels = HashSet::new();
    let mut options = Vec::with_capacity(item.options.len());
    for raw_opt in &item.options {
        let opt = validate_question_option(raw_opt)?;
        if !seen_labels.insert(opt.label.clone()) {
            return Err(format!("问题选项「{}」重复", opt.label));
        }
        options.push(opt);
    }
    if let Some(rec) = item.recommended
        && rec >= options.len()
    {
        return Err(format!(
            "推荐项下标 {rec} 超出预设选项范围（共 {} 项）",
            options.len()
        ));
    }
    Ok(BotItemQuestionItem {
        prompt,
        options,
        recommended: item.recommended,
        multi: item.multi,
    })
}

pub fn validate_bot_item_question_input(
    input: &BotItemQuestionInput,
) -> Result<BotItemQuestionInput, String> {
    let context = validate_optional_bounded_text(
        input.context.as_deref(),
        "提问说明",
        BOT_ITEM_TEXT_MAX_CHARS,
    )?;
    let count = input.questions.len();
    if !(1..=BOT_ITEM_QUESTIONS_MAX_COUNT).contains(&count) {
        return Err(format!(
            "决策提问须包含 1 至 {BOT_ITEM_QUESTIONS_MAX_COUNT} 道问题（当前 {count} 道）"
        ));
    }
    let mut seen_prompts = HashSet::new();
    let mut questions = Vec::with_capacity(count);
    for raw_q in &input.questions {
        let q = validate_single_question_item(raw_q)?;
        if !seen_prompts.insert(q.prompt.clone()) {
            return Err(format!("重复的问题题干：「{}」", q.prompt));
        }
        questions.push(q);
    }
    Ok(BotItemQuestionInput { context, questions })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn status_and_source_serialize_with_exact_wire_names() {
        let statuses = [
            BotItemStatus::Planned,
            BotItemStatus::Working,
            BotItemStatus::Waiting,
            BotItemStatus::NeedsYou,
            BotItemStatus::Done,
            BotItemStatus::Canceled,
        ];
        let encoded = serde_json::to_value(statuses).unwrap();
        assert_eq!(
            encoded,
            json!([
                "planned",
                "working",
                "waiting",
                "needs_you",
                "done",
                "canceled"
            ])
        );
        assert!(BotItemStatus::Planned.is_open());
        assert!(BotItemStatus::Working.is_open());
        assert!(BotItemStatus::Waiting.is_open());
        assert!(BotItemStatus::NeedsYou.is_open());
        assert!(!BotItemStatus::Done.is_open());
        assert!(!BotItemStatus::Canceled.is_open());

        let sources = [
            BotItemSource::Manual,
            BotItemSource::Subagent,
            BotItemSource::Schedule,
        ];
        assert_eq!(
            serde_json::to_value(sources).unwrap(),
            json!(["manual", "subagent", "schedule"])
        );
    }

    #[test]
    fn title_and_question_validators_reject_overlong_or_invalid_inputs_without_truncating() {
        let long_title = "测".repeat(BOT_ITEM_TITLE_MAX_CHARS + 1);
        assert!(validate_bot_item_title(&long_title).is_err());
        let exact_title = "测".repeat(BOT_ITEM_TITLE_MAX_CHARS);
        assert_eq!(validate_bot_item_title(&exact_title).unwrap(), exact_title);

        let empty_q = BotItemQuestionInput {
            context: None,
            questions: vec![],
        };
        assert!(validate_bot_item_question_input(&empty_q).is_err());

        let too_many_q = BotItemQuestionInput {
            context: None,
            questions: (0..6)
                .map(|i| BotItemQuestionItem {
                    prompt: format!("问题 {i}"),
                    options: vec![],
                    recommended: None,
                    multi: false,
                })
                .collect(),
        };
        assert!(validate_bot_item_question_input(&too_many_q).is_err());

        let bad_recommended = BotItemQuestionInput {
            context: None,
            questions: vec![BotItemQuestionItem {
                prompt: "选择环境".into(),
                options: vec![BotItemQuestionOption {
                    label: "Staging".into(),
                    detail: None,
                }],
                recommended: Some(1),
                multi: false,
            }],
        };
        assert!(validate_bot_item_question_input(&bad_recommended).is_err());

        let valid = BotItemQuestionInput {
            context: Some("请拍板发布窗口".into()),
            questions: vec![BotItemQuestionItem {
                prompt: "选择环境".into(),
                options: vec![
                    BotItemQuestionOption {
                        label: "Staging".into(),
                        detail: Some("先灰度验证".into()),
                    },
                    BotItemQuestionOption {
                        label: "Prod".into(),
                        detail: None,
                    },
                ],
                recommended: Some(0),
                multi: false,
            }],
        };
        let checked = validate_bot_item_question_input(&valid).unwrap();
        assert_eq!(checked.questions.len(), 1);
        assert_eq!(checked.questions[0].recommended, Some(0));
    }

    #[test]
    fn update_params_distinguishes_omitted_fields_from_null_clear_patches() {
        let parsed: BotItemUpdateParams = serde_json::from_value(json!({
            "bot_id": "bot-1",
            "item_id": "item-1",
            "description": null,
            "done_means": "全部检查通过"
        }))
        .unwrap();
        assert_eq!(parsed.title, None);
        assert_eq!(parsed.description, Some(None));
        assert_eq!(parsed.done_means, Some(Some("全部检查通过".into())));
        assert_eq!(parsed.close_note, None);
        assert_eq!(parsed.question, None);
    }

    fn sample_item(status: BotItemStatus, last_activity_at: u64) -> BotItem {
        BotItem {
            id: "item-1".into(),
            bot_id: "bot-1".into(),
            number: 1,
            title: "测试事项".into(),
            description: None,
            done_means: None,
            status,
            wait_note: None,
            chat_session_id: None,
            chat_title: None,
            source: BotItemSource::Manual,
            links: Vec::new(),
            question: None,
            close_note: None,
            canceled_by_owner: false,
            snoozed_until: None,
            stale_days: None,
            version: 1,
            last_event_id: "e1".into(),
            created_at: last_activity_at,
            updated_at: last_activity_at,
            last_activity_at,
        }
    }

    #[test]
    fn bot_item_stale_days_enforces_thresholds_snooze_and_active_subagent_exemption() {
        let now = 30 * BOT_ITEM_DAY_MS;

        let working_just_under = sample_item(BotItemStatus::Working, now - 5 * BOT_ITEM_DAY_MS + 1);
        assert_eq!(bot_item_stale_days(&working_just_under, now), None);

        let working_exact = sample_item(BotItemStatus::Working, now - 5 * BOT_ITEM_DAY_MS);
        assert_eq!(bot_item_stale_days(&working_exact, now), Some(5));

        let waiting_exact = sample_item(BotItemStatus::Waiting, now - 5 * BOT_ITEM_DAY_MS);
        assert_eq!(bot_item_stale_days(&waiting_exact, now), Some(5));

        let mut working_with_active =
            sample_item(BotItemStatus::Working, now - 10 * BOT_ITEM_DAY_MS);
        working_with_active.links.push(BotItemLink {
            kind: BotItemLinkKind::Session,
            target: "sess-1/ag-1".into(),
            label: None,
            active: Some(true),
        });
        assert_eq!(bot_item_stale_days(&working_with_active, now), None);

        let mut needs_you_with_active =
            sample_item(BotItemStatus::NeedsYou, now - 5 * BOT_ITEM_DAY_MS);
        needs_you_with_active.links.push(BotItemLink {
            kind: BotItemLinkKind::Session,
            target: "sess-1/ag-1".into(),
            label: None,
            active: Some(true),
        });
        assert_eq!(bot_item_stale_days(&needs_you_with_active, now), Some(5));

        let planned_just_under =
            sample_item(BotItemStatus::Planned, now - 15 * BOT_ITEM_DAY_MS + 1);
        assert_eq!(bot_item_stale_days(&planned_just_under, now), None);

        let planned_exact = sample_item(BotItemStatus::Planned, now - 15 * BOT_ITEM_DAY_MS);
        assert_eq!(bot_item_stale_days(&planned_exact, now), Some(15));

        let mut snoozed = sample_item(BotItemStatus::Working, now - 10 * BOT_ITEM_DAY_MS);
        snoozed.snoozed_until = Some(now + 1);
        assert_eq!(bot_item_stale_days(&snoozed, now), None);
        snoozed.snoozed_until = Some(now);
        assert_eq!(bot_item_stale_days(&snoozed, now), Some(5));

        let done = sample_item(BotItemStatus::Done, now - 20 * BOT_ITEM_DAY_MS);
        assert_eq!(bot_item_stale_days(&done, now), None);
        let canceled = sample_item(BotItemStatus::Canceled, now - 20 * BOT_ITEM_DAY_MS);
        assert_eq!(bot_item_stale_days(&canceled, now), None);

        let encoded_none = serde_json::to_value(&working_exact).unwrap();
        assert!(encoded_none.get("stale_days").is_none());
        let mut with_stale = working_exact;
        with_stale.stale_days = Some(5);
        let encoded_some = serde_json::to_value(&with_stale).unwrap();
        assert_eq!(encoded_some["stale_days"], json!(5));
        assert_eq!(format_stale_cancel_reason(5), "超过 5 天无活动");
        assert_eq!(format_stale_cancel_reason(15), "超过 15 天无活动");
    }
}
