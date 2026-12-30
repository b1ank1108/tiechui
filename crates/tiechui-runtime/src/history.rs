//! How an external session lives in the `SessionStore`: normalized messages and usage as the
//! native runtime writes them, plus a few custom entries for what messages cannot hold.
//!
//! - header `runtime`: the runtime that runs the session, fixed when the file is created, so a
//!   listing and a reopen know it without reading entries;
//! - `runtime.thread` entry: the external thread id. It is an entry, not a header field, because
//!   it can change (a resume the runtime refuses starts a new thread) and the file is
//!   append-only; the latest one on the branch wins;
//! - `runtime.item` entry: an item messages cannot express (a sub-agent's item or status);
//! - `runtime.derived_turn` entry: opens a derived turn.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read};
use std::path::Path;
use std::rc::Rc;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tiechui_core::queue::{UserItemIds, replay_users};
use tiechui_model::{Content, Message, Role, Usage};
use tiechui_protocol::{
    DEFAULT_RUNTIME, DerivedReason, DerivedTurnMarker, HANDOFF_KIND, InputContent, Item, ItemId,
    KnownItem, RuntimeHandoff, RuntimeOptions, TokenUsage, Turn, TurnFailure, TurnId, TurnStatus,
};
use tiechui_session::{Entry, EntryKind, Header, RUNTIME_SWITCH_ENTRY, SessionStore};
use tokio_util::sync::CancellationToken;

pub const THREAD_ENTRY: &str = "runtime.thread";
pub(crate) const BRANCH_ENTRY: &str = "session.branch";
const OPTIONS_ENTRY: &str = "runtime.options";
pub const ITEM_ENTRY: &str = "runtime.item";
pub const DERIVED_ENTRY: &str = "runtime.derived_turn";
pub const TURN_END_ENTRY: &str = "runtime.turn_end";
const NOTIFICATION_END_ENTRY: &str = "runtime.notification_end";
const NOTIFICATION_RETRY_ENTRY: &str = "runtime.notification_retry";
const TURN_RETRY_ENTRY: &str = "runtime.turn_retry";

#[derive(Serialize, Deserialize)]
struct ThreadData {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    runtime: Option<String>,
    id: String,
    #[serde(default, rename = "turn_end")]
    tracks_turn_end: bool,
}

#[derive(Serialize, Deserialize)]
struct DerivedData {
    derived_from: TurnId,
    reason: DerivedReason,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeTurn {
    pub thread: String,
    pub id: String,
}

#[derive(Serialize, Deserialize)]
struct TurnEndData {
    turn: TurnId,
    status: TurnStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    empty_started_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    failure: Option<TurnFailure>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    native_turn: Option<NativeTurn>,
}

pub fn turn_error(status: TurnStatus, error: Option<&str>) -> Option<String> {
    (status == TurnStatus::Failed)
        .then_some(error)
        .flatten()
        .filter(|message| !message.is_empty())
        .map(str::to_owned)
}

pub fn turn_failure(status: TurnStatus, failure: Option<TurnFailure>) -> Option<TurnFailure> {
    (status == TurnStatus::Failed).then_some(failure).flatten()
}

pub fn thread_entry(runtime: &str, external_id: &str) -> EntryKind {
    EntryKind::Custom {
        kind: THREAD_ENTRY.into(),
        data: serde_json::to_value(ThreadData {
            runtime: (!runtime.is_empty()).then(|| runtime.to_owned()),
            id: external_id.into(),
            tracks_turn_end: true,
        })
        .unwrap_or(Value::Null),
    }
}

pub fn handoff_entry(handoff: &RuntimeHandoff) -> EntryKind {
    EntryKind::Custom {
        kind: HANDOFF_KIND.into(),
        data: serde_json::to_value(handoff).unwrap_or(Value::Null),
    }
}

pub fn turn_end_entry(
    turn: &TurnId,
    status: TurnStatus,
    error: Option<&str>,
    failure: Option<TurnFailure>,
    model: Option<&str>,
    empty_started_at: Option<u64>,
    native_turn: Option<NativeTurn>,
) -> EntryKind {
    EntryKind::Custom {
        kind: TURN_END_ENTRY.into(),
        data: serde_json::to_value(TurnEndData {
            turn: turn.clone(),
            status,
            empty_started_at,
            error: turn_error(status, error),
            failure: turn_failure(status, failure),
            model: model.filter(|m| !m.is_empty()).map(str::to_owned),
            native_turn,
        })
        .unwrap_or(Value::Null),
    }
}

pub fn item_entry(item: &Item) -> EntryKind {
    EntryKind::Custom {
        kind: ITEM_ENTRY.into(),
        data: serde_json::to_value(item).unwrap_or(Value::Null),
    }
}

pub fn derived_entry(derived_from: &TurnId, reason: DerivedReason) -> EntryKind {
    EntryKind::Custom {
        kind: DERIVED_ENTRY.into(),
        data: json!({ "derived_from": derived_from, "reason": reason }),
    }
}

pub fn usage_entry(usage: &TokenUsage, model: tiechui_session::ModelRef) -> EntryKind {
    EntryKind::Usage {
        usage: usage_of(usage),
        model: Some(model),
        request_id: None,
        prefix: None,
        tail_tokens: None,
    }
}

pub fn usage_of(usage: &TokenUsage) -> Usage {
    Usage {
        partial: false,
        input: usage.input,
        output: usage.output,
        cache_read: usage.cache_read,
        cache_write: usage.cache_write,
        reasoning: usage.reasoning,
        cache_write_1h: usage.cache_write_1h,
        cost_nano_usd: usage.cost_nano_usd,
    }
}

pub fn tokens_of(usage: &Usage) -> TokenUsage {
    TokenUsage {
        input: usage.input,
        output: usage.output,
        cache_read: usage.cache_read,
        cache_write: usage.cache_write,
        reasoning: usage.reasoning,
        cache_write_1h: usage.cache_write_1h,
        cost_nano_usd: usage.cost_nano_usd,
    }
}

pub fn item_message(item: &KnownItem, model: &tiechui_session::ModelRef) -> Option<EntryKind> {
    let assistant = |content| EntryKind::Message {
        message: Message {
            role: Role::Assistant,
            content: vec![content],
            opaque: None,
        },
        usage: None,
        model: Some(model.clone()),
        stop_reason: None,
        reasoning: None,
        details: None,
    };
    match item {
        KnownItem::AssistantMessage { text, .. } => Some(assistant(Content::Text {
            text: text.clone(),
            opaque: None,
        })),
        KnownItem::Thinking { text, .. } => Some(assistant(Content::Thinking {
            text: text.clone(),
            redacted: false,
            opaque: None,
        })),
        KnownItem::ToolCall {
            id,
            name,
            arguments,
        } => Some(assistant(Content::ToolCall(tiechui_model::ToolCall {
            id: id.0.clone(),
            name: name.clone(),
            arguments: arguments.clone(),
            opaque: None,
        }))),
        KnownItem::ToolResult {
            call_id,
            output,
            is_error,
            ..
        } => Some(EntryKind::Message {
            message: Message {
                role: Role::Tool,
                content: vec![Content::ToolResult(tiechui_model::ToolResult {
                    call_id: call_id.0.clone(),
                    content: vec![Content::Text {
                        text: output_text(output),
                        opaque: None,
                    }],
                    is_error: *is_error,
                })],
                opaque: None,
            },
            usage: None,
            model: None,
            stop_reason: None,
            reasoning: None,
            details: Some(output.clone()),
        }),
        KnownItem::UserMessage { .. } | KnownItem::Compaction { .. } => None,
    }
}

fn output_text(output: &Value) -> String {
    match output {
        Value::String(text) => text.clone(),
        Value::Object(map) => map
            .get("content")
            .and_then(Value::as_array)
            .map(|parts| {
                parts
                    .iter()
                    .filter_map(|part| part.get("text").and_then(Value::as_str))
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .unwrap_or_default(),
        _ => String::new(),
    }
}

pub fn external_id(store: &SessionStore) -> Option<String> {
    let runtime = store.header().runtime.as_deref().unwrap_or(DEFAULT_RUNTIME);
    external_id_for(store, runtime)
}

pub fn external_id_for(store: &SessionStore, runtime: &str) -> Option<String> {
    on_branch(store)
        .iter()
        .rev()
        .find_map(|entry| thread_id_for(entry, store.header(), runtime))
}

/// The id and owning thread recorded at the end of this local turn on the active branch.
pub fn native_turn_for(store: &SessionStore, turn: &TurnId) -> Option<NativeTurn> {
    native_turn_on(&on_branch(store), &turn.0)
}

fn turn_end(entry: &Entry) -> Option<TurnEndData> {
    match &entry.kind {
        EntryKind::Custom { kind, data } if kind == TURN_END_ENTRY => {
            TurnEndData::deserialize(data).ok()
        }
        _ => None,
    }
}

fn native_turn_on(branch: &[&Entry], turn: &str) -> Option<NativeTurn> {
    branch
        .iter()
        .rev()
        .filter_map(|entry| turn_end(entry))
        .find(|end| end.turn.0 == turn)
        .and_then(|end| end.native_turn)
}

pub(crate) fn pending_revert(store: &SessionStore, thread: &str) -> Option<NativeTurn> {
    let branch = on_branch(store);
    let marker = branch.iter().rposition(
        |entry| matches!(&entry.kind, EntryKind::Custom { kind, .. } if kind == BRANCH_ENTRY),
    )?;
    let (kept, after) = branch.split_at(marker);
    let mut root = None;
    for entry in after {
        if crate::starts_turn(entry) {
            root = Some(entry.id.as_str());
        } else if let Some(end) = turn_end(entry)
            && end.status == TurnStatus::Completed
            && root == Some(end.turn.0.as_str())
        {
            return None;
        }
    }
    let last = kept.iter().rev().find(|entry| crate::starts_turn(entry))?;
    native_turn_on(kept, &last.id).filter(|turn| turn.thread == thread)
}

fn thread_id_for(entry: &Entry, header: &Header, runtime: &str) -> Option<String> {
    let EntryKind::Custom { kind, data } = &entry.kind else {
        return None;
    };
    if kind != THREAD_ENTRY {
        return None;
    }
    let parsed = ThreadData::deserialize(data).ok()?;
    let owner = parsed.runtime.as_deref().or(header.runtime.as_deref());
    (owner == Some(runtime)).then_some(parsed.id)
}

#[derive(Deserialize)]
struct ThreadLink {
    id: String,
    parent_id: Option<String>,
    #[serde(rename = "timestamp")]
    _timestamp: u64,
    kind: String,
    custom_kind: Option<String>,
}

impl ThreadLink {
    fn message_prefix(prefix: &[u8]) -> Option<Self> {
        // SessionStore writes the branch link before the message. A missing parent
        // might follow the body in a reordered record, so read that record normally.
        const BODY: &[u8] = br#","message":{"#;
        let end = prefix.windows(BODY.len()).position(|s| s == BODY)?;
        let link: Self = serde_json::from_slice(&[&prefix[..end], b"}"].concat()).ok()?;
        (link.kind == "message" && link.parent_id.is_some()).then_some(link)
    }

    fn read(reader: &mut BufReader<File>, line: &mut Vec<u8>) -> io::Result<Option<Self>> {
        line.clear();
        if reader.by_ref().take(512).read_until(b'\n', line)? == 0 {
            return Ok(None);
        }
        if !line.ends_with(b"\n") {
            if let Some(link) = Self::message_prefix(line)
                && skip_nonfinal_line(reader)?
            {
                return Ok(Some(link));
            }
            reader.read_until(b'\n', line)?;
        }
        Self::parse_line(line)
    }

    fn parse_line(line: &[u8]) -> io::Result<Option<Self>> {
        match serde_json::from_slice(line) {
            Ok(link) => Ok(Some(link)),
            Err(err) if !line.ends_with(b"\n") && !err.is_data() => Ok(None),
            Err(err) => Err(err.into()),
        }
    }

    fn thread_id(&self, line: &[u8], header: &Header, runtime: &str) -> Option<String> {
        if self.kind != "custom" || self.custom_kind.as_deref() != Some(THREAD_ENTRY) {
            return None;
        }
        thread_id_for(&serde_json::from_slice(line).ok()?, header, runtime)
    }
}

fn skip_nonfinal_line(reader: &mut BufReader<File>) -> io::Result<bool> {
    let skipped = reader.skip_until(b'\n')?;
    if !reader.fill_buf()?.is_empty() {
        return Ok(true);
    }
    reader.seek_relative(-(skipped as i64))?;
    Ok(false)
}

#[derive(Default)]
struct BranchThreads {
    by_entry: HashMap<String, Option<Rc<str>>>,
    active: Option<Rc<str>>,
}

impl BranchThreads {
    fn record(
        &mut self,
        link: ThreadLink,
        line: &[u8],
        header: &Header,
        runtime: &str,
    ) -> Option<()> {
        let inherited = match &link.parent_id {
            Some(parent) => self.by_entry.get(parent)?.clone(),
            None => None,
        };
        self.active = link
            .thread_id(line, header, runtime)
            .map(Rc::from)
            .or(inherited);
        if link.id.is_empty()
            || link.id == header.id
            || self.by_entry.insert(link.id, self.active.clone()).is_some()
        {
            return None;
        }
        Some(())
    }
}

/// Each entry inherits its parent's thread, so the final entry selects the active branch.
pub fn read_external_id_for(
    path: &Path,
    header: &Header,
    runtime: &str,
    cancel: &CancellationToken,
) -> Option<String> {
    let mut reader = BufReader::with_capacity(64 * 1024, File::open(path).ok()?);
    reader.skip_until(b'\n').ok()?;
    let mut threads = BranchThreads::default();
    let mut line = Vec::new();
    while let Some(link) = ThreadLink::read(&mut reader, &mut line).ok()? {
        if cancel.is_cancelled() {
            return None;
        }
        threads.record(link, &line, header, runtime)?;
    }
    threads.active.map(|id| id.to_string())
}

pub fn stored_model(store: &SessionStore, runtime: &str) -> Option<String> {
    on_branch(store)
        .iter()
        .rev()
        .find_map(|entry| match &entry.kind {
            EntryKind::ModelChange { model } if model.provider == runtime => {
                Some(model.model.0.clone())
            }
            _ => None,
        })
}

pub fn runtime_options_entry(runtime: &str, options: &RuntimeOptions) -> EntryKind {
    EntryKind::Custom {
        kind: OPTIONS_ENTRY.into(),
        data: json!({"runtime": runtime, "options": options}),
    }
}

pub fn stored_options(store: &SessionStore, runtime: &str) -> Option<RuntimeOptions> {
    on_branch(store)
        .iter()
        .rev()
        .find_map(|entry| match &entry.kind {
            EntryKind::Custom { kind, data }
                if kind == OPTIONS_ENTRY && data["runtime"] == runtime =>
            {
                serde_json::from_value(data["options"].clone()).ok()
            }
            _ => None,
        })
}

pub fn usage(store: &SessionStore) -> (Option<TokenUsage>, TokenUsage) {
    let mut context = None;
    let mut total = TokenUsage::default();
    for entry in on_branch(store) {
        if let EntryKind::Usage { usage, .. } = &entry.kind {
            let usage = tokens_of(usage);
            context = Some(usage);
            total.input += usage.input;
            total.output += usage.output;
            total.cache_read += usage.cache_read;
            total.cache_write += usage.cache_write;
            total.reasoning += usage.reasoning;
            total.cache_write_1h += usage.cache_write_1h;
            total.cost_nano_usd = match (total.cost_nano_usd, usage.cost_nano_usd) {
                (None, None) => None,
                (a, b) => Some(a.unwrap_or(0) + b.unwrap_or(0)),
            };
        }
    }
    (context, total)
}

fn on_branch(store: &SessionStore) -> Vec<&Entry> {
    store
        .path_to_root(store.current_leaf().unwrap_or(&store.header().id))
        .unwrap_or_default()
}

pub fn marker_item(turn_entry: &str, derived_from: &TurnId, reason: DerivedReason) -> Item {
    DerivedTurnMarker {
        id: marker_id(turn_entry),
        derived_from: derived_from.clone(),
        reason,
    }
    .into_item()
}

pub fn marker_id(turn_entry: &str) -> ItemId {
    ItemId(format!("{turn_entry}-derived"))
}

fn thread_tracks_turn_end(data: &Value) -> bool {
    serde_json::from_value::<ThreadData>(data.clone()).is_ok_and(|thread| thread.tracks_turn_end)
}

pub fn tracks_turn_end(store: &SessionStore) -> bool {
    on_branch(store)
        .iter()
        .any(|entry| entry_enables_turn_end(entry))
}

fn entry_enables_turn_end(entry: &Entry) -> bool {
    let EntryKind::Custom { kind, data } = &entry.kind else {
        return false;
    };
    match kind.as_str() {
        THREAD_ENTRY => thread_tracks_turn_end(data),
        TURN_END_ENTRY => serde_json::from_value::<TurnEndData>(data.clone()).is_ok(),
        _ => false,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnUsage {
    pub turn_id: TurnId,
    pub last: TokenUsage,
    pub total: TokenUsage,
    pub turn_total: TokenUsage,
}

pub fn turns(store: &SessionStore) -> Vec<Turn> {
    turns_with_usage(store).0
}

pub fn turns_with_usage(store: &SessionStore) -> (Vec<Turn>, Vec<TurnUsage>) {
    build_turns(store).finish()
}

pub fn retryable_input(store: &SessionStore) -> Option<Vec<InputContent>> {
    build_turns(store).retryable_input()
}

fn build_turns(store: &SessionStore) -> TurnBuilder {
    let mut builder = TurnBuilder::new();
    for entry in on_branch(store) {
        builder.push_entry(entry);
    }
    builder
}

struct BuiltTurn {
    turn: Turn,
    fallback_model: Option<String>,
    user_root: bool,
    last_user_content: Option<Vec<InputContent>>,
}

impl BuiltTurn {
    fn other(turn: Turn, fallback_model: Option<String>) -> Self {
        Self {
            turn,
            fallback_model,
            user_root: false,
            last_user_content: None,
        }
    }
}

struct TurnBuilder {
    turns: Vec<BuiltTurn>,
    usage: Vec<TurnUsage>,
    total: TokenUsage,
    last_closed: Option<usize>,
    tracks_turn_end: bool,
    active_model: Option<String>,
    seen_entry_ids: HashSet<String>,
    switched_since_last_turn: bool,
}

impl TurnBuilder {
    fn new() -> Self {
        Self {
            turns: Vec::new(),
            usage: Vec::new(),
            total: TokenUsage::default(),
            last_closed: None,
            tracks_turn_end: false,
            active_model: None,
            seen_entry_ids: HashSet::new(),
            switched_since_last_turn: false,
        }
    }

    fn push_turn(&mut self, built: BuiltTurn) {
        self.switched_since_last_turn = false;
        self.turns.push(built);
    }

    fn retryable_input(&self) -> Option<Vec<InputContent>> {
        if self.switched_since_last_turn {
            return None;
        }
        let last = self.turns.last()?;
        (last.user_root && last.turn.status == TurnStatus::Failed)
            .then(|| last.last_user_content.clone())
            .flatten()
            .filter(|content| !content.is_empty())
    }

    fn finish(self) -> (Vec<Turn>, Vec<TurnUsage>) {
        let turns = self
            .turns
            .into_iter()
            .map(|mut built| {
                if built.turn.model.is_none() {
                    built.turn.model = built.fallback_model;
                }
                built.turn
            })
            .collect();
        (turns, self.usage)
    }

    fn push_entry(&mut self, entry: &Entry) {
        match &entry.kind {
            EntryKind::Custom { kind, data } => self.push_custom(entry, kind, data),
            EntryKind::CustomMessage { details, .. } => self.push_notification(entry, details),
            EntryKind::Compaction {
                summary,
                tokens_before,
                details,
                ..
            } => {
                self.push_turn(BuiltTurn::other(
                    new_turn(
                        &entry.id,
                        entry.timestamp,
                        vec![Item::Known(KnownItem::Compaction {
                            id: ItemId(entry.id.clone()),
                            summary: summary.clone(),
                            tokens_before: *tokens_before,
                            degraded: details["degraded"] == true,
                        })],
                    ),
                    None,
                ));
            }
            EntryKind::ModelChange { model } => {
                self.active_model = tiechui_core::model_display_id(model);
            }
            EntryKind::Message {
                message,
                model,
                details,
                ..
            } if self.push_message_entry(entry, message, model.as_ref(), details.as_ref()) => {
                self.mark_open();
            }
            EntryKind::Usage { usage, model, .. } => self.push_usage(usage, model.as_ref()),
            _ => {}
        }
        self.seen_entry_ids.insert(entry.id.clone());
    }

    fn push_usage(&mut self, usage: &Usage, model: Option<&tiechui_session::ModelRef>) {
        let last = tokens_of(usage);
        self.total.accumulate(last);
        if let Some(built) = self.turns.last_mut() {
            if built.turn.model.is_none()
                && let Some(model) = model.and_then(tiechui_core::model_display_id)
            {
                built.turn.model = Some(model);
            }
            let turn_id = built.turn.id.clone();
            self.upsert_usage(turn_id, last, self.total, last);
        }
    }

    fn upsert_usage(
        &mut self,
        turn_id: TurnId,
        last: TokenUsage,
        total: TokenUsage,
        delta: TokenUsage,
    ) {
        if let Some(existing) = self.usage.iter_mut().find(|item| item.turn_id == turn_id) {
            existing.last = last;
            existing.total = total;
            existing.turn_total.accumulate(delta);
        } else {
            self.usage.push(TurnUsage {
                turn_id,
                last,
                total,
                turn_total: delta,
            });
        }
    }

    fn push_notification(&mut self, entry: &Entry, details: &Value) {
        let Some(turn) = tiechui_core::build_notification_turn(entry, details) else {
            return;
        };
        let fallback = self.active_model.clone();
        self.push_turn(BuiltTurn::other(turn, fallback));
    }

    fn push_derived_entry(&mut self, entry: &Entry, data: &Value) {
        let Ok(derived) = serde_json::from_value::<DerivedData>(data.clone()) else {
            return;
        };
        let fallback = self.active_model.clone();
        self.push_turn(BuiltTurn::other(
            new_turn(
                &entry.id,
                entry.timestamp,
                vec![marker_item(
                    &entry.id,
                    &derived.derived_from,
                    derived.reason,
                )],
            ),
            fallback,
        ));
        self.mark_open();
    }

    fn push_handoff_entry(&mut self, entry: &Entry, data: &Value) {
        if let Ok(handoff) = serde_json::from_value::<RuntimeHandoff>(data.clone())
            && crate::handoff::handoff_valid_for_branch(&handoff, &self.seen_entry_ids)
        {
            self.push_turn(BuiltTurn::other(
                new_turn(&entry.id, entry.timestamp, vec![handoff.into_item()]),
                None,
            ));
        }
    }

    fn push_memory_consolidated_entry(&mut self, entry: &Entry, data: &Value) {
        let Ok(parsed) =
            serde_json::from_value::<tiechui_protocol::BotMemoryConsolidatedData>(data.clone())
        else {
            return;
        };
        let item = parsed.into_item();
        for built in self.turns.iter_mut().rev() {
            if let Some(slot) = built.turn.items.iter_mut().find(|existing| {
                tiechui_protocol::BotMemoryConsolidatedData::from_item(existing)
                    .is_some_and(|prev| prev.consolidation_id == parsed.consolidation_id)
            }) {
                *slot = item;
                return;
            }
        }
        self.push_turn(BuiltTurn::other(
            new_turn(&entry.id, entry.timestamp, vec![item]),
            None,
        ));
    }

    fn push_plan_entry(&mut self, entry: &Entry, data: &Value) {
        if let Some(built) = self.turns.last_mut() {
            built
                .turn
                .items
                .push(tiechui_protocol::plan_item(entry.id.clone(), data.clone()));
        }
    }

    fn push_session_started_entry(&mut self, entry: &Entry, data: &Value) {
        if let Some(built) = self.turns.last_mut()
            && let Some(item) = tiechui_core::session_started_item(&entry.id, data)
        {
            built.turn.items.push(item);
        }
    }

    fn push_custom_item(&mut self, entry: &Entry, kind: &str, data: &Value) {
        match kind {
            ITEM_ENTRY => push_runtime_item(&mut self.turns, entry, data),
            tiechui_protocol::PLAN_EVENT => self.push_plan_entry(entry, data),
            tiechui_protocol::SESSION_STARTED_KIND => self.push_session_started_entry(entry, data),
            tiechui_protocol::BOT_MEMORY_CONSOLIDATED_KIND => {
                self.push_memory_consolidated_entry(entry, data);
            }
            HANDOFF_KIND => self.push_handoff_entry(entry, data),
            RUNTIME_SWITCH_ENTRY => self.switched_since_last_turn = true,
            _ => {}
        }
    }

    fn push_custom(&mut self, entry: &Entry, kind: &str, data: &Value) {
        match kind {
            THREAD_ENTRY => {
                self.tracks_turn_end |= thread_tracks_turn_end(data);
            }
            TURN_END_ENTRY | NOTIFICATION_END_ENTRY => self.record_turn_end(entry, data),
            TURN_RETRY_ENTRY | NOTIFICATION_RETRY_ENTRY => {
                let mut turn = new_turn(&entry.id, entry.timestamp, Vec::new());
                turn.status = TurnStatus::Interrupted;
                let fallback = self.active_model.clone();
                self.push_turn(BuiltTurn::other(turn, fallback));
            }
            DERIVED_ENTRY => self.push_derived_entry(entry, data),
            _ => self.push_custom_item(entry, kind, data),
        }
    }

    fn mark_open(&mut self) {
        if self.tracks_turn_end
            && let Some(built) = self.turns.last_mut()
        {
            built.turn.status = TurnStatus::Interrupted;
        }
    }

    fn push_message_entry(
        &mut self,
        entry: &Entry,
        message: &Message,
        model: Option<&tiechui_session::ModelRef>,
        details: Option<&Value>,
    ) -> bool {
        if replay_late_steer_built(&mut self.turns, entry, message, details) {
            return false;
        }
        let steer = is_steered_message(details, &self.turns);
        let user_root = message.role == Role::User && !steer;
        let opened = self.turns.is_empty() || user_root;
        if opened {
            let fallback = self.active_model.clone();
            self.push_turn(BuiltTurn {
                turn: new_turn(&entry.id, entry.timestamp, vec![]),
                fallback_model: fallback,
                user_root,
                last_user_content: None,
            });
        }
        append_message_to_last(&mut self.turns, entry, message, model, details);
        opened
    }

    fn fold_unmarked_steers(&mut self, pos: usize) {
        // Older writers did not mark steers. The end record identifies their opening turn.
        let steers = self.turns.split_off(pos + 1);
        let steer_model = steers.iter().rev().find_map(|s| s.turn.model.clone());
        let steer_user = steers
            .iter()
            .rev()
            .find_map(|s| s.last_user_content.clone());
        if !steers.is_empty() {
            let target_id = self.turns[pos].turn.id.clone();
            let nested_ids: Vec<TurnId> = steers.iter().map(|s| s.turn.id.clone()).collect();
            let mut latest = None;
            let mut nested_turn_total = TokenUsage::default();
            self.usage.retain(|item| {
                if nested_ids.contains(&item.turn_id) {
                    latest = Some((item.last, item.total));
                    nested_turn_total.accumulate(item.turn_total);
                    false
                } else {
                    true
                }
            });
            if let Some((last, total)) = latest {
                self.upsert_usage(target_id, last, total, nested_turn_total);
            }
        }
        self.turns[pos]
            .turn
            .items
            .extend(steers.into_iter().flat_map(|s| s.turn.items));
        if let Some(model) = steer_model {
            self.turns[pos].turn.model = Some(model);
        }
        if let Some(content) = steer_user {
            self.turns[pos].last_user_content = Some(content);
        }
        self.last_closed = Some(pos);
    }

    fn record_turn_end(&mut self, entry: &Entry, data: &Value) {
        let Ok(end) = serde_json::from_value::<TurnEndData>(data.clone()) else {
            return;
        };
        self.tracks_turn_end = true;
        if let Some(start) = end.empty_started_at {
            let fallback = self.active_model.clone();
            self.push_turn(BuiltTurn::other(
                new_turn(&end.turn.0, start, Vec::new()),
                fallback,
            ));
        }
        let Some(pos) = self
            .turns
            .iter()
            .rposition(|built| built.turn.id == end.turn)
        else {
            return;
        };
        if self.last_closed.is_none_or(|closed| pos > closed) {
            self.fold_unmarked_steers(pos);
        }
        let turn = &mut self.turns[pos].turn;
        turn.status = end.status;
        turn.error = turn_error(end.status, end.error.as_deref());
        turn.failure = turn_failure(end.status, end.failure);
        if turn.model.is_none() {
            turn.model = end.model.filter(|m| !m.is_empty());
        }
        turn.ended_at = Some(entry.timestamp);
    }
}

fn push_runtime_item(turns: &mut [BuiltTurn], entry: &Entry, data: &Value) {
    if let (Some(built), Ok(item)) = (
        turns.last_mut(),
        serde_json::from_value::<Item>(data.clone()),
    ) {
        upsert(&mut built.turn, item);
        built.turn.ended_at = Some(entry.timestamp);
    }
}

fn is_steered_message(details: Option<&Value>, turns: &[BuiltTurn]) -> bool {
    details.and_then(|d| d.get("runtime.steer")) == Some(&Value::Bool(true))
        || details
            .and_then(|d| d.get("notification_turn"))
            .and_then(Value::as_str)
            .is_some_and(|anchor| turns.last().is_some_and(|b| b.turn.id.0 == anchor))
}

fn message_items(entry: &Entry, message: &Message, details: Option<&Value>) -> Vec<Item> {
    if message.role == Role::User {
        return replay_users(UserItemIds::Indexed(&entry.id), &message.content, details)
            .into_iter()
            .map(Item::Known)
            .collect();
    }
    let mut items = Vec::new();
    for (index, content) in message.content.iter().enumerate() {
        let id = ItemId(format!("{}-{index}", entry.id));
        items.extend(content_item(message.role, content, id, details));
    }
    items
}

fn replay_late_steer_built(
    turns: &mut [BuiltTurn],
    entry: &Entry,
    message: &Message,
    details: Option<&Value>,
) -> bool {
    if !tiechui_core::queue::replay_late_steer(entry, turns.iter_mut().map(|built| &mut built.turn))
    {
        return false;
    }
    if let Some(anchor) = details.and_then(|d| d["runtime.steer_turn"].as_str())
        && let Some(built) = turns.iter_mut().rev().find(|b| b.turn.id.0 == anchor)
    {
        built.last_user_content = Some(tiechui_core::input_content(&message.content));
    }
    true
}

fn append_message_to_last(
    turns: &mut [BuiltTurn],
    entry: &Entry,
    message: &Message,
    model: Option<&tiechui_session::ModelRef>,
    details: Option<&Value>,
) {
    let items = message_items(entry, message, details);
    if let Some(built) = turns.last_mut() {
        built.turn.items.extend(items);
        if message.role == Role::User {
            built.last_user_content = Some(tiechui_core::input_content(&message.content));
        } else if message.role == Role::Assistant
            && let Some(model) = model.and_then(tiechui_core::model_display_id)
        {
            built.turn.model = Some(model);
        }
        built.turn.ended_at = Some(entry.timestamp);
    }
}

fn new_turn(id: &str, at: u64, items: Vec<Item>) -> Turn {
    Turn {
        id: TurnId(id.to_owned()),
        status: TurnStatus::Completed,
        items,
        started_at: at,
        ended_at: Some(at),
        error: None,
        failure: None,
        model: None,
    }
}

pub fn upsert(turn: &mut Turn, item: Item) {
    let id = item_id(&item);
    match id.and_then(|id| {
        turn.items
            .iter()
            .position(|kept| item_id(kept).as_ref() == Some(&id))
    }) {
        Some(index) => turn.items[index] = item,
        None => turn.items.push(item),
    }
}

pub fn item_id(item: &Item) -> Option<ItemId> {
    item.id()
}

fn content_item(
    role: Role,
    content: &Content,
    id: ItemId,
    details: Option<&Value>,
) -> Option<Item> {
    let known = match (role, content) {
        (Role::Assistant, Content::Text { text, .. }) => KnownItem::AssistantMessage {
            id,
            text: text.clone(),
        },
        (Role::Assistant, Content::Thinking { text, .. }) => KnownItem::Thinking {
            id,
            text: text.clone(),
        },
        (Role::Assistant, Content::ToolCall(call)) => KnownItem::ToolCall {
            id: ItemId(call.id.clone()),
            name: call.name.clone(),
            arguments: call.arguments.clone(),
        },
        (Role::Tool, Content::ToolResult(result)) => KnownItem::ToolResult {
            id,
            call_id: ItemId(result.call_id.clone()),
            output: details.cloned().unwrap_or_else(
                || json!({ "content": result.content, "is_error": result.is_error }),
            ),
            is_error: result.is_error,
            deferred: false,
            total_bytes: None,
        },
        _ => return None,
    };
    Some(Item::Known(known))
}

#[cfg(test)]
pub(crate) fn sample_user(text: &str, delivery: tiechui_protocol::InputDelivery) -> EntryKind {
    use tiechui_protocol::{InputContent, QueueTarget, SubmissionId};
    let input = tiechui_core::queue::queued_input(
        SubmissionId("fixture".into()),
        vec![InputContent::Text { text: text.into() }],
        None,
        QueueTarget {
            runtime: "mock".into(),
            provider: "mock".into(),
            model: "m".into(),
            runtime_options: RuntimeOptions::default(),
            thinking: None,
        },
    );
    tiechui_core::queue::user_entry(&input.into(), delivery, None)
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use tiechui_protocol::InputDelivery;
    use tokio_util::sync::CancellationToken;

    use super::*;

    fn new_store() -> (tempfile::TempDir, SessionStore) {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let cwd = dir.path().join("work");
        std::fs::create_dir_all(&cwd).unwrap();
        let store = SessionStore::create_for_runtime(
            &home,
            &cwd,
            Some("mock"),
            false,
            None,
            &CancellationToken::new(),
        )
        .unwrap();
        (dir, store)
    }

    fn append(store: &mut SessionStore, kind: EntryKind) -> (String, u64) {
        let entry = store.append(kind, &CancellationToken::new()).unwrap();
        (entry.id.clone(), entry.timestamp)
    }

    fn text_user(text: &str) -> EntryKind {
        sample_user(text, InputDelivery::FollowUp)
    }

    fn assistant_text(text: &str) -> EntryKind {
        let model = tiechui_session::ModelRef {
            provider: "mock".into(),
            model: tiechui_model::ModelId("m".into()),
        };
        item_message(
            &KnownItem::AssistantMessage {
                id: ItemId("a".into()),
                text: text.into(),
            },
            &model,
        )
        .unwrap()
    }

    fn legacy_thread_entry(id: &str) -> EntryKind {
        EntryKind::Custom {
            kind: THREAD_ENTRY.into(),
            data: json!({ "id": id }),
        }
    }

    fn assert_scanned_threads(path: &Path) {
        let cancel = CancellationToken::new();
        let store = SessionStore::open_read_only(path, &cancel).unwrap();
        for runtime in ["mock", "other", "missing"] {
            assert_eq!(
                read_external_id_for(path, store.header(), runtime, &cancel),
                external_id_for(&store, runtime),
                "{runtime} at leaf {:?}",
                store.current_leaf()
            );
        }
    }

    #[test]
    fn thread_scan_skips_large_message_bodies_without_buffering_them() {
        let (_dir, mut store) = new_store();
        append(&mut store, legacy_thread_entry("original"));
        let body = "x".repeat(1024 * 1024);
        let (message, _) = append(&mut store, text_user(&body));
        append(&mut store, thread_entry("mock", "next"));

        let mut reader = BufReader::new(File::open(store.path()).unwrap());
        reader.skip_until(b'\n').unwrap();
        let mut line = Vec::new();
        let first = ThreadLink::read(&mut reader, &mut line).unwrap().unwrap();
        let large = ThreadLink::read(&mut reader, &mut line).unwrap().unwrap();
        assert_eq!(large.id, message);
        assert_eq!(large.parent_id, Some(first.id));
        assert!(line.len() < body.len());
        let next = ThreadLink::read(&mut reader, &mut line).unwrap().unwrap();
        assert_eq!(next.parent_id, Some(message));
    }

    #[test]
    fn scanned_thread_ids_match_history_across_branches_and_root_rewind() {
        let (_dir, mut store) = new_store();
        let (base, _) = append(&mut store, legacy_thread_entry("first"));
        let (fork, _) = append(&mut store, text_user("before branching"));
        append(&mut store, thread_entry("mock", "replacement"));
        append(&mut store, thread_entry("other", "second-runtime"));
        assert_scanned_threads(store.path());
        store.branch_to(&fork).unwrap();
        append(&mut store, thread_entry("other", "new-branch"));
        append(
            &mut store,
            EntryKind::Custom {
                kind: THREAD_ENTRY.into(),
                data: json!({"runtime": "mock", "id": 7}),
            },
        );
        assert_scanned_threads(store.path());
        store.branch_to(&base).unwrap();
        append(&mut store, text_user("back to the original thread"));
        assert_scanned_threads(store.path());
        let root = store.header().id.clone();
        store.branch_to(&root).unwrap();
        append(&mut store, text_user("no external thread here"));
        assert_scanned_threads(store.path());
    }

    #[test]
    fn scanned_thread_ids_follow_reordered_links_and_ignore_a_torn_tail() {
        use std::io::Write;

        let (_dir, mut store) = new_store();
        let (base, _) = append(&mut store, legacy_thread_entry("original"));
        let (discarded, _) = append(&mut store, thread_entry("mock", "discarded"));
        let path = store.path().to_owned();
        drop(store);
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        let text = "x".repeat(4096);
        let body = json!({"role": "user", "content": [{"kind": "text", "text": text}]});
        write!(
            file,
            r#"{{"id":"reordered","timestamp":1,"kind":"message","message":{body},"parent_id":"{base}"}}"#
        )
        .unwrap();
        assert_scanned_threads(&path);
        writeln!(file).unwrap();
        assert_scanned_threads(&path);
        let torn = serde_json::to_vec(&Entry {
            id: "torn".into(),
            parent_id: Some(discarded),
            timestamp: 2,
            kind: text_user(&text),
        })
        .unwrap();
        file.write_all(&torn[..torn.len() / 2]).unwrap();
        assert_scanned_threads(&path);
    }

    fn raw_turn_end(turn: &str, status: &str, error: Option<&str>) -> EntryKind {
        let data = match error {
            Some(error) => json!({ "turn": turn, "status": status, "error": error }),
            None => json!({ "turn": turn, "status": status }),
        };
        EntryKind::Custom {
            kind: "runtime.turn_end".into(),
            data,
        }
    }

    #[test]
    fn turn_end_preserves_native_turn_and_reads_legacy_entries() {
        let legacy = json!({"turn": "local", "status": "completed"});
        let mut current = legacy.clone();
        current["native_turn"] = json!({"thread": "thread-a", "id": "external-1"});
        for data in [legacy, current] {
            let end: TurnEndData = serde_json::from_value(data.clone()).unwrap();
            assert_eq!(serde_json::to_value(end).unwrap(), data);
        }
    }

    #[test]
    fn native_turn_lookup_follows_the_active_branch_and_the_original_thread() {
        let (_dir, mut store) = new_store();
        append(&mut store, thread_entry("mock", "thread-a"));
        let (legacy, _) = append(&mut store, text_user("legacy"));
        append(&mut store, raw_turn_end(&legacy, "completed", None));
        let (local, _) = append(&mut store, text_user("current"));
        let turn = TurnId(local);
        let native = NativeTurn {
            thread: "thread-a".into(),
            id: "external-1".into(),
        };
        append(
            &mut store,
            turn_end_entry(
                &turn,
                TurnStatus::Completed,
                None,
                None,
                None,
                None,
                Some(native.clone()),
            ),
        );
        append(&mut store, thread_entry("mock", "thread-b"));
        let reopened =
            SessionStore::open_read_only(store.path(), &CancellationToken::new()).unwrap();
        assert_eq!(native_turn_for(&reopened, &turn), Some(native));
        assert_eq!(native_turn_for(&reopened, &TurnId(legacy)), None);

        store.branch_to(&turn.0).unwrap();
        append(&mut store, raw_turn_end(&turn.0, "interrupted", None));
        assert_eq!(native_turn_for(&store, &turn), None);
    }

    #[test]
    fn thread_entry_sets_turn_end_flag_and_external_id_reads_legacy_entries() {
        let EntryKind::Custom { kind, data } = thread_entry("mock", "ext-new") else {
            panic!("expected custom thread entry");
        };
        assert_eq!(kind, THREAD_ENTRY);
        assert_eq!(
            data,
            json!({ "runtime": "mock", "id": "ext-new", "turn_end": true })
        );

        let (_dir, mut store) = new_store();
        append(&mut store, legacy_thread_entry("ext-legacy"));
        assert_eq!(external_id(&store).as_deref(), Some("ext-legacy"));
        assert!(!tracks_turn_end(&store));

        let EntryKind::Custom { kind, data } = turn_end_entry(
            &TurnId("t1".into()),
            TurnStatus::Failed,
            Some("boom"),
            None,
            Some("m1"),
            None,
            None,
        ) else {
            panic!("expected custom turn_end entry");
        };
        assert_eq!(kind, TURN_END_ENTRY);
        assert_eq!(
            data,
            json!({ "turn": "t1", "status": "failed", "error": "boom", "model": "m1" })
        );

        let EntryKind::Custom { data, .. } = turn_end_entry(
            &TurnId("t2".into()),
            TurnStatus::Failed,
            Some(""),
            None,
            Some(""),
            None,
            None,
        ) else {
            panic!("expected custom turn_end entry");
        };
        assert_eq!(data, json!({ "turn": "t2", "status": "failed" }));

        let EntryKind::Custom { data, .. } = turn_end_entry(
            &TurnId("t3".into()),
            TurnStatus::Interrupted,
            Some("ignored"),
            None,
            None,
            None,
            None,
        ) else {
            panic!("expected custom turn_end entry");
        };
        assert_eq!(data, json!({ "turn": "t3", "status": "interrupted" }));
    }

    #[test]
    fn turns_restores_status_and_distinct_errors_for_root_and_derived_turns() {
        let (_dir, mut store) = new_store();
        append(&mut store, thread_entry("mock", "ext-1"));

        let (t1, _) = append(&mut store, text_user("first"));
        append(&mut store, raw_turn_end(&t1, "failed", Some("err one")));

        let (t2, _) = append(&mut store, text_user("second"));
        append(&mut store, raw_turn_end(&t2, "interrupted", None));

        let (t3, _) = append(&mut store, text_user("third"));
        append(&mut store, raw_turn_end(&t3, "failed", Some("stale error")));
        let (_, t3_end_at) = append(&mut store, raw_turn_end(&t3, "failed", Some("err two")));

        let (t4, _) = append(&mut store, text_user("fourth"));
        append(&mut store, assistant_text("done"));
        append(&mut store, raw_turn_end(&t4, "completed", None));

        let (t5, _) = append(
            &mut store,
            derived_entry(&TurnId(t4.clone()), DerivedReason::Subagent),
        );
        append(&mut store, raw_turn_end(&t5, "interrupted", None));

        let restored = turns(&store);
        assert_eq!(restored.len(), 5);
        assert_eq!(
            (restored[0].status, restored[0].error.as_deref()),
            (TurnStatus::Failed, Some("err one"))
        );
        assert_eq!(
            (restored[1].status, restored[1].error.as_deref()),
            (TurnStatus::Interrupted, None)
        );
        assert_eq!(
            (
                restored[2].status,
                restored[2].error.as_deref(),
                restored[2].ended_at
            ),
            (TurnStatus::Failed, Some("err two"), Some(t3_end_at))
        );
        assert_eq!(
            (restored[3].status, restored[3].error.as_deref()),
            (TurnStatus::Completed, None)
        );
        assert_eq!(
            (restored[4].status, restored[4].error.as_deref()),
            (TurnStatus::Interrupted, None)
        );
    }

    #[test]
    fn turns_marks_unclosed_final_turn_interrupted_on_tracked_sessions_only() {
        let (_dir, mut tracked_new) = new_store();
        append(&mut tracked_new, thread_entry("mock", "ext-1"));
        append(&mut tracked_new, text_user("crashed first turn"));
        let restored = turns(&tracked_new);
        assert_eq!(restored.len(), 1);
        assert_eq!(
            (restored[0].status, restored[0].error.as_deref()),
            (TurnStatus::Interrupted, None)
        );

        let (_dir, mut tracked_by_end) = new_store();
        append(&mut tracked_by_end, legacy_thread_entry("ext-2"));
        let (t1, _) = append(&mut tracked_by_end, text_user("failed turn"));
        append(
            &mut tracked_by_end,
            raw_turn_end(&t1, "failed", Some("upstream 529")),
        );
        append(&mut tracked_by_end, text_user("crashed second turn"));
        let restored = turns(&tracked_by_end);
        assert_eq!(restored.len(), 2);
        assert_eq!(
            (restored[0].status, restored[0].error.as_deref()),
            (TurnStatus::Failed, Some("upstream 529"))
        );
        assert_eq!(
            (restored[1].status, restored[1].error.as_deref()),
            (TurnStatus::Interrupted, None)
        );

        let (_dir, mut legacy) = new_store();
        append(&mut legacy, legacy_thread_entry("ext-legacy"));
        append(&mut legacy, text_user("old turn 1"));
        append(&mut legacy, assistant_text("old reply 1"));
        append(&mut legacy, text_user("old turn 2"));
        append(&mut legacy, assistant_text("old reply 2"));
        let restored = turns(&legacy);
        assert_eq!(restored.len(), 2);
        assert!(
            restored
                .iter()
                .all(|turn| turn.status == TurnStatus::Completed && turn.error.is_none())
        );
    }

    #[test]
    fn turns_keeps_legacy_turns_completed_after_upgrade_and_does_not_interrupt_steered_turn() {
        let (_dir, mut reopened_legacy) = new_store();
        append(&mut reopened_legacy, legacy_thread_entry("ext-old"));
        append(&mut reopened_legacy, text_user("legacy turn"));
        append(&mut reopened_legacy, assistant_text("legacy answer"));
        append(&mut reopened_legacy, thread_entry("mock", "ext-new"));
        let before_new_turn = turns(&reopened_legacy);
        assert_eq!(before_new_turn.len(), 1);
        assert_eq!(before_new_turn[0].status, TurnStatus::Completed);

        append(&mut reopened_legacy, text_user("new crashed turn"));
        let after_crash = turns(&reopened_legacy);
        assert_eq!(after_crash.len(), 2);
        assert_eq!(after_crash[0].status, TurnStatus::Completed);
        assert_eq!(after_crash[1].status, TurnStatus::Interrupted);

        let (_dir, mut steered) = new_store();
        append(&mut steered, thread_entry("mock", "ext-steer"));
        let (t1, _) = append(&mut steered, text_user("first"));
        append(&mut steered, text_user("steered"));
        append(&mut steered, assistant_text("both"));
        append(&mut steered, raw_turn_end(&t1, "completed", None));
        let restored = turns(&steered);
        assert_eq!(restored.len(), 1);
        assert_eq!(restored[0].items.len(), 3);
        assert_eq!(restored[0].status, TurnStatus::Completed);
    }

    #[test]
    fn crash_after_a_steer_keeps_both_messages_in_one_interrupted_turn() {
        let (_dir, mut store) = new_store();
        append(&mut store, thread_entry("mock", "ext"));
        let (root, _) = append(&mut store, text_user("first"));
        append(&mut store, sample_user("more", InputDelivery::Steer));
        append(&mut store, assistant_text("partial output"));
        let turns = turns(&store);
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].id.0, root);
        assert_eq!(turns[0].status, TurnStatus::Interrupted);
        assert_eq!(turns[0].items.len(), 3);
    }

    #[test]
    fn turns_keeps_earlier_crashed_turn_interrupted_after_later_turn_completes() {
        let (_dir, mut store) = new_store();
        append(&mut store, thread_entry("mock", "ext-crash-continue"));
        append(&mut store, text_user("crashed turn"));
        append(&mut store, assistant_text("partial"));
        let (t2, _) = append(&mut store, text_user("later completed turn"));
        append(&mut store, assistant_text("done"));
        append(&mut store, raw_turn_end(&t2, "completed", None));

        let restored = turns(&store);
        assert_eq!(
            restored
                .iter()
                .map(|turn| (turn.status, turn.error.as_deref()))
                .collect::<Vec<_>>(),
            vec![
                (TurnStatus::Interrupted, None),
                (TurnStatus::Completed, None)
            ]
        );
    }

    #[test]
    fn turns_with_usage_attributes_root_steered_and_derived_turns_chronologically() {
        let (_dir, mut store) = new_store();
        let model = tiechui_session::ModelRef {
            provider: "mock".into(),
            model: tiechui_model::ModelId("m".into()),
        };
        let u = |input, output| TokenUsage {
            input,
            output,
            ..Default::default()
        };
        append(&mut store, thread_entry("mock", "ext-usage"));
        let (t1, _) = append(&mut store, text_user("first"));
        append(&mut store, usage_entry(&u(10, 2), model.clone()));
        append(&mut store, text_user("legacy steer"));
        append(&mut store, usage_entry(&u(20, 3), model.clone()));
        append(&mut store, raw_turn_end(&t1, "completed", None));
        append(&mut store, usage_entry(&u(5, 1), model.clone()));

        let (t2, _) = append(
            &mut store,
            derived_entry(&TurnId(t1.clone()), DerivedReason::Subagent),
        );
        append(&mut store, usage_entry(&u(30, 4), model));
        append(&mut store, raw_turn_end(&t2, "completed", None));

        let (restored, usage) = turns_with_usage(&store);
        assert_eq!(restored.len(), 2);
        assert_eq!(
            usage,
            vec![
                TurnUsage {
                    turn_id: TurnId(t1),
                    last: u(5, 1),
                    total: u(35, 6),
                    turn_total: u(35, 6),
                },
                TurnUsage {
                    turn_id: TurnId(t2),
                    last: u(30, 4),
                    total: u(65, 10),
                    turn_total: u(30, 4),
                },
            ]
        );
    }

    #[test]
    fn turns_restores_per_turn_model_across_switches_steers_usage_and_derived() {
        let (_dir, mut store) = new_store();
        let mref = |provider: &str, model: &str| tiechui_session::ModelRef {
            provider: provider.into(),
            model: tiechui_model::ModelId(model.into()),
        };
        let assistant_with = |text: &str, provider: &str, model: &str| {
            item_message(
                &KnownItem::AssistantMessage {
                    id: ItemId("a".into()),
                    text: text.into(),
                },
                &mref(provider, model),
            )
            .unwrap()
        };

        append(&mut store, thread_entry("mock", "ext-models"));

        let (t1, _) = append(&mut store, text_user("first"));
        append(
            &mut store,
            EntryKind::ModelChange {
                model: mref("codex", "gpt-5.4-mini"),
            },
        );
        append(&mut store, assistant_with("one", "codex", "gpt-5.4"));
        append(&mut store, raw_turn_end(&t1, "completed", None));

        let (t2, _) = append(&mut store, text_user("second"));
        append(&mut store, text_user("legacy steer"));
        append(&mut store, assistant_with("two", "claude", "claude/sonnet"));
        append(&mut store, raw_turn_end(&t2, "completed", None));

        let (t3, _) = append(&mut store, text_user("third"));
        append(
            &mut store,
            usage_entry(
                &TokenUsage {
                    input: 10,
                    output: 5,
                    ..Default::default()
                },
                mref("agy", "gemini-4-neon-high"),
            ),
        );
        append(&mut store, raw_turn_end(&t3, "completed", None));

        let (t4, _) = append(&mut store, text_user("fourth"));
        append(
            &mut store,
            EntryKind::Custom {
                kind: TURN_END_ENTRY.into(),
                data: json!({
                    "turn": t4,
                    "status": "failed",
                    "error": "boom",
                    "model": "fake-small"
                }),
            },
        );

        append(
            &mut store,
            EntryKind::ModelChange {
                model: mref("fake", "fake-model"),
            },
        );
        let (t5, _) = append(
            &mut store,
            derived_entry(&TurnId(t4.clone()), DerivedReason::Subagent),
        );
        append(&mut store, raw_turn_end(&t5, "completed", None));

        let restored = turns(&store);
        let models: Vec<Option<&str>> = restored.iter().map(|t| t.model.as_deref()).collect();
        assert_eq!(
            models,
            vec![
                Some("gpt-5.4"),
                Some("sonnet"),
                Some("gemini-4-neon-high"),
                Some("fake-small"),
                Some("fake-model"),
            ]
        );
    }

    #[test]
    fn replays_native_notification_wakeup_turns_separately_on_external_runtime() {
        let (_dir, mut store) = new_store();
        let model = tiechui_session::ModelRef {
            provider: "local".into(),
            model: tiechui_model::ModelId("local/mock-model".into()),
        };
        let assistant = |text: &str| {
            item_message(
                &KnownItem::AssistantMessage {
                    id: ItemId("a".into()),
                    text: text.into(),
                },
                &model,
            )
            .unwrap()
        };

        let (t1, _) = append(&mut store, text_user("dispatch native subagent"));
        append(&mut store, assistant("dispatched"));
        append(
            &mut store,
            EntryKind::Custom {
                kind: TURN_END_ENTRY.into(),
                data: json!({"turn": t1, "status": "completed", "model": "mock-model"}),
            },
        );

        let (notif_id, _) = append(
            &mut store,
            EntryKind::CustomMessage {
                kind: "tiechui.subagents.completed".into(),
                text: String::new(),
                blocks: vec!["Background subagent finished.".into()],
                hidden: true,
                details: json!({
                    "record_turn_end": true,
                    "notifications": [{
                        "source": "subagent",
                        "task_id": "ag1",
                        "name": "native-inspector",
                        "outcome": "completed",
                        "summary": "default (2 turns)",
                        "timestamp": 100
                    }]
                }),
            },
        );
        append(
            &mut store,
            EntryKind::Message {
                message: Message {
                    role: Role::User,
                    content: vec![Content::Text {
                        text: "steer during wakeup".into(),
                        opaque: None,
                    }],
                    opaque: None,
                },
                usage: None,
                model: None,
                reasoning: None,
                stop_reason: None,
                details: Some(json!({"notification_turn": notif_id})),
            },
        );
        append(&mut store, assistant("parent got result"));
        append(
            &mut store,
            EntryKind::Custom {
                kind: NOTIFICATION_END_ENTRY.into(),
                data: json!({"turn": notif_id, "status": "completed", "model": "mock-model"}),
            },
        );

        let restored = turns(&store);
        assert_eq!(restored.len(), 2);
        assert_eq!(restored[0].id.0, t1);
        assert_eq!(restored[0].status, TurnStatus::Completed);
        assert!(restored[0].items.iter().any(|item| matches!(
            item,
            Item::Known(KnownItem::AssistantMessage { text, .. }) if text == "dispatched"
        )));
        assert_eq!(restored[1].id.0, notif_id);
        assert_eq!(restored[1].status, TurnStatus::Completed);
        assert_eq!(restored[1].model.as_deref(), Some("mock-model"));
        assert!(
            tiechui_protocol::BackgroundNotification::from_item(&restored[1].items[0]).is_some(),
            "wakeup turn should start with BackgroundNotification"
        );
        assert!(
            restored[1]
                .items
                .iter()
                .any(|item| matches!(item, Item::Known(KnownItem::UserMessage { .. })))
        );
        assert!(restored[1].items.iter().any(|item| matches!(
            item,
            Item::Known(KnownItem::AssistantMessage { text, .. }) if text == "parent got result"
        )));
    }

    #[test]
    fn runtime_failure_reads_back_through_turns() {
        use tiechui_protocol::{TurnFailure, TurnFailureKind};

        let (_dir, mut store) = new_store();
        append(&mut store, thread_entry("mock", "ext-1"));

        let usage_failure = TurnFailure {
            kind: TurnFailureKind::UsageLimit,
            window_minutes: Some(300),
            resets_at: Some(1_767_225_600_000),
            login_command: None,
        };
        let billing_failure = TurnFailure {
            kind: TurnFailureKind::Billing,
            window_minutes: None,
            resets_at: None,
            login_command: None,
        };
        let login_failure = TurnFailure {
            kind: TurnFailureKind::LoginRequired,
            window_minutes: None,
            resets_at: None,
            login_command: Some("claude auth login".into()),
        };
        let rate_failure = TurnFailure {
            kind: TurnFailureKind::RateLimit,
            window_minutes: None,
            resets_at: Some(1_767_225_700_000),
            login_command: None,
        };

        for (prompt, status, error, failure) in [
            ("usage", "failed", Some("quota reached"), &usage_failure),
            (
                "billing",
                "failed",
                Some("credit balance is too low"),
                &billing_failure,
            ),
            ("login", "failed", Some("session expired"), &login_failure),
            (
                "completed ignores failure",
                "completed",
                None,
                &billing_failure,
            ),
        ] {
            let (id, _) = append(&mut store, text_user(prompt));
            let mut data = json!({ "turn": id, "status": status, "failure": failure });
            if let Some(error) = error {
                data["error"] = error.into();
            }
            append(
                &mut store,
                EntryKind::Custom {
                    kind: TURN_END_ENTRY.into(),
                    data,
                },
            );
        }

        let (t_legacy, _) = append(&mut store, text_user("legacy failed"));
        append(
            &mut store,
            raw_turn_end(&t_legacy, "failed", Some("old error")),
        );

        let (t_interrupted, _) = append(&mut store, text_user("interrupted ignores failure"));
        append(
            &mut store,
            turn_end_entry(
                &TurnId(t_interrupted),
                TurnStatus::Interrupted,
                Some("ignored"),
                Some(usage_failure.clone()),
                None,
                None,
                None,
            ),
        );

        let (t_rate, _) = append(&mut store, text_user("rate limit via helper"));
        append(
            &mut store,
            turn_end_entry(
                &TurnId(t_rate),
                TurnStatus::Failed,
                Some("rate limited"),
                Some(rate_failure.clone()),
                None,
                None,
                None,
            ),
        );

        let reopened =
            SessionStore::open_read_only(store.path(), &CancellationToken::new()).unwrap();
        let restored = crate::turns(&reopened);
        assert_eq!(restored.len(), 7);
        assert_eq!(restored[0].failure, Some(usage_failure));
        assert_eq!(restored[1].failure, Some(billing_failure));
        assert_eq!(restored[2].failure, Some(login_failure));
        assert_eq!(restored[3].status, TurnStatus::Completed);
        assert_eq!(restored[3].failure, None);
        assert_eq!(restored[4].status, TurnStatus::Failed);
        assert_eq!(restored[4].failure, None);
        assert_eq!(restored[5].status, TurnStatus::Interrupted);
        assert_eq!(restored[5].failure, None);
        assert_eq!(restored[6].status, TurnStatus::Failed);
        assert_eq!(restored[6].failure, Some(rate_failure));
    }

    fn user_with_image(text: &str, delivery: InputDelivery) -> EntryKind {
        use tiechui_protocol::{QueueTarget, SubmissionId};
        let input = tiechui_core::queue::queued_input(
            SubmissionId("fixture".into()),
            vec![
                InputContent::Image {
                    mime_type: "image/png".into(),
                    data: "AQID".into(),
                },
                InputContent::Text { text: text.into() },
            ],
            None,
            QueueTarget {
                runtime: "mock".into(),
                provider: "mock".into(),
                model: "m".into(),
                runtime_options: RuntimeOptions::default(),
                thinking: None,
            },
        );
        tiechui_core::queue::user_entry(&input.into(), delivery, None)
    }

    #[test]
    fn runtime_manual_retry_history_rules() {
        let (_dir, mut store) = new_store();
        append(&mut store, thread_entry("mock", "ext-1"));
        let (t1, _) = append(&mut store, text_user("root"));
        append(&mut store, user_with_image("steer", InputDelivery::Steer));
        let (t1_end, _) = append(&mut store, raw_turn_end(&t1, "failed", Some("boom")));
        let expected_steer = vec![
            InputContent::Image {
                mime_type: "image/png".into(),
                data: "AQID".into(),
            },
            InputContent::Text {
                text: "steer".into(),
            },
        ];
        assert_eq!(retryable_input(&store), Some(expected_steer.clone()));

        append(
            &mut store,
            tiechui_session::runtime_switch_entry("mock", "other"),
        );
        assert_eq!(retryable_input(&store), None, "runtime.switch clears retry");

        store.branch_to(&t1_end).unwrap();
        append(
            &mut store,
            EntryKind::Custom {
                kind: BRANCH_ENTRY.into(),
                data: Value::Null,
            },
        );
        assert_eq!(
            retryable_input(&store),
            Some(expected_steer),
            "rewind to failed root restores retry"
        );

        let (derived, _) = append(
            &mut store,
            derived_entry(&TurnId(t1.clone()), DerivedReason::Subagent),
        );
        append(&mut store, raw_turn_end(&derived, "failed", Some("sub")));
        assert_eq!(retryable_input(&store), None, "derived turn not retryable");

        append(
            &mut store,
            turn_end_entry(
                &TurnId("empty-turn".into()),
                TurnStatus::Failed,
                Some("rejected"),
                None,
                None,
                Some(123),
                None,
            ),
        );
        assert_eq!(
            retryable_input(&store),
            None,
            "empty failed turn has no user message"
        );
    }
}

#[cfg(test)]
mod proptests {
    use proptest::prelude::*;
    use tiechui_core::queue::{InputBatch, InputQueue, UserAnchor, queued_input, user_entry};
    use tiechui_protocol::{InputContent, InputDelivery, MessageId, QueueTarget, SubmissionId};
    use tiechui_session::FORMAT_VERSION;

    use super::*;

    fn config() -> ProptestConfig {
        ProptestConfig {
            cases: 192,
            failure_persistence: None,
            ..ProptestConfig::default()
        }
    }

    #[derive(Debug, Clone)]
    struct GenUsage {
        input: u64,
        output: u64,
        cache_read: u64,
        cache_write: u64,
        reasoning: u64,
        cache_write_1h: u64,
        cost_nano_usd: Option<u64>,
    }

    impl GenUsage {
        fn to_tokens(&self) -> TokenUsage {
            TokenUsage {
                input: self.input,
                output: self.output,
                cache_read: self.cache_read,
                cache_write: self.cache_write,
                reasoning: self.reasoning,
                cache_write_1h: self.cache_write_1h,
                cost_nano_usd: self.cost_nano_usd,
            }
        }
    }

    #[derive(Debug, Clone)]
    enum GenTurnOp {
        SteerBatch { count: usize },
        LegacyUnmarkedSteer,
        AssistantText,
        RuntimeItem,
        Usage(GenUsage),
        ModelChange { model_idx: usize },
        QueueUpdateNoise,
    }

    #[derive(Debug, Clone)]
    enum GenEnd {
        Completed { with_native: bool },
        Failed { with_error: bool, with_native: bool },
        Interrupted,
        NoTurnEnd,
    }

    #[derive(Debug, Clone)]
    enum GenTurnKind {
        UserBatch { count: usize },
        Derived,
        NotificationWakeup,
    }

    #[derive(Debug, Clone)]
    struct GenTurn {
        kind: GenTurnKind,
        ops: Vec<GenTurnOp>,
        end: GenEnd,
        post_end_usage: Option<GenUsage>,
        late_steer_count: usize,
    }

    fn arb_usage() -> impl Strategy<Value = GenUsage> {
        (
            1u64..5000,
            1u64..2000,
            0u64..1000,
            0u64..1000,
            0u64..500,
            0u64..500,
            prop::option::of(1u64..100_000),
        )
            .prop_map(
                |(
                    input,
                    output,
                    cache_read,
                    cache_write,
                    reasoning,
                    cache_write_1h,
                    cost_nano_usd,
                )| {
                    GenUsage {
                        input,
                        output,
                        cache_read,
                        cache_write,
                        reasoning,
                        cache_write_1h,
                        cost_nano_usd,
                    }
                },
            )
    }

    fn arb_turn_op(allow_legacy_unmarked_steer: bool) -> impl Strategy<Value = GenTurnOp> {
        if allow_legacy_unmarked_steer {
            prop_oneof![
                3 => (1usize..=3).prop_map(|count| GenTurnOp::SteerBatch { count }),
                1 => Just(GenTurnOp::LegacyUnmarkedSteer),
                3 => Just(GenTurnOp::AssistantText),
                2 => Just(GenTurnOp::RuntimeItem),
                4 => arb_usage().prop_map(GenTurnOp::Usage),
                1 => (0usize..3).prop_map(|model_idx| GenTurnOp::ModelChange { model_idx }),
                1 => Just(GenTurnOp::QueueUpdateNoise),
            ]
            .boxed()
        } else {
            prop_oneof![
                3 => (1usize..=3).prop_map(|count| GenTurnOp::SteerBatch { count }),
                3 => Just(GenTurnOp::AssistantText),
                2 => Just(GenTurnOp::RuntimeItem),
                4 => arb_usage().prop_map(GenTurnOp::Usage),
                1 => (0usize..3).prop_map(|model_idx| GenTurnOp::ModelChange { model_idx }),
                1 => Just(GenTurnOp::QueueUpdateNoise),
            ]
            .boxed()
        }
    }

    fn arb_end() -> impl Strategy<Value = GenEnd> {
        prop_oneof![
            4 => any::<bool>().prop_map(|with_native| GenEnd::Completed { with_native }),
            2 => (any::<bool>(), any::<bool>()).prop_map(|(with_error, with_native)| {
                GenEnd::Failed {
                    with_error,
                    with_native,
                }
            }),
            1 => Just(GenEnd::Interrupted),
            3 => Just(GenEnd::NoTurnEnd),
        ]
    }

    fn arb_turn(allow_legacy_unmarked_steer: bool) -> impl Strategy<Value = GenTurn> {
        let kind = prop_oneof![
            5 => (1usize..=3).prop_map(|count| GenTurnKind::UserBatch { count }),
            1 => Just(GenTurnKind::Derived),
            1 => Just(GenTurnKind::NotificationWakeup),
        ];
        (
            kind,
            prop::collection::vec(arb_turn_op(allow_legacy_unmarked_steer), 0..7),
            arb_end(),
            prop::option::of(arb_usage()),
            prop_oneof![4 => Just(0usize), 1 => 1usize..=2],
        )
            .prop_map(
                |(kind, ops, end, post_end_usage, late_steer_count)| GenTurn {
                    kind,
                    ops,
                    end,
                    post_end_usage,
                    late_steer_count,
                },
            )
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct ExpectedUser {
        message_id: MessageId,
        text: String,
    }

    #[derive(Debug, Clone)]
    struct ExpectedTurn {
        id: TurnId,
        is_root_user: bool,
        status: TurnStatus,
        error: Option<String>,
        native_turn: Option<NativeTurn>,
        users: Vec<ExpectedUser>,
    }

    struct StreamBuilder {
        entries: Vec<Entry>,
        parent: Option<String>,
        next_id: u64,
        next_ts: u64,
        next_user: u64,
        next_native: u64,
        target: QueueTarget,
        models: [tiechui_session::ModelRef; 3],
    }

    impl StreamBuilder {
        fn new() -> Self {
            Self {
                entries: Vec::new(),
                parent: None,
                next_id: 1,
                next_ts: 1_000,
                next_user: 1,
                next_native: 1,
                target: QueueTarget {
                    runtime: "mock".into(),
                    provider: "mock".into(),
                    model: "m0".into(),
                    runtime_options: RuntimeOptions::default(),
                    thinking: None,
                },
                models: [
                    tiechui_session::ModelRef {
                        provider: "mock".into(),
                        model: tiechui_model::ModelId("m0".into()),
                    },
                    tiechui_session::ModelRef {
                        provider: "mock".into(),
                        model: tiechui_model::ModelId("m1".into()),
                    },
                    tiechui_session::ModelRef {
                        provider: "mock".into(),
                        model: tiechui_model::ModelId("m2".into()),
                    },
                ],
            }
        }

        fn push(&mut self, kind: EntryKind) -> String {
            let id = format!("e{}", self.next_id);
            self.next_id += 1;
            let timestamp = self.next_ts;
            self.next_ts += 10;
            let parent_id = self.parent.clone();
            self.entries.push(Entry {
                id: id.clone(),
                parent_id,
                timestamp,
                kind,
            });
            self.parent = Some(id.clone());
            id
        }

        fn make_batch(
            &mut self,
            count: usize,
            delivery: InputDelivery,
        ) -> (InputBatch, Vec<ExpectedUser>, Vec<EntryKind>) {
            let mut queue = InputQueue::default();
            let mut queue_entries = Vec::new();
            let mut expected = Vec::new();
            let mut first_id = None;
            for _ in 0..count {
                let n = self.next_user;
                self.next_user += 1;
                let text = format!("u-{n}");
                let input = queued_input(
                    SubmissionId(format!("sub-{n}")),
                    vec![InputContent::Text { text: text.clone() }],
                    Some(format!("cid-{n}")),
                    self.target.clone(),
                );
                if first_id.is_none() {
                    first_id = Some(input.message_id.clone());
                }
                expected.push(ExpectedUser {
                    message_id: input.message_id.clone(),
                    text,
                });
                queue_entries.push(queue.push(input, delivery));
            }
            let first = first_id.unwrap();
            let batch = match delivery {
                InputDelivery::FollowUp => {
                    queue.reserve(&first, count);
                    queue.start_next(&self.target).unwrap()
                }
                InputDelivery::Steer => queue.begin_steer(&first, count),
            };
            queue_entries.push(queue.dispatch_entry(&batch, delivery));
            (batch, expected, queue_entries)
        }

        fn emit_turns(
            &mut self,
            spec: &[GenTurn],
            thread: &str,
            expected_turns: &mut Vec<ExpectedTurn>,
            expected_total: &mut TokenUsage,
            expected_last_usage: &mut Option<TokenUsage>,
        ) {
            for turn_spec in spec {
                let (turn_id, is_root_user, is_notification, mut turn_users) = match turn_spec.kind
                {
                    GenTurnKind::Derived if !expected_turns.is_empty() => {
                        let parent_turn = expected_turns.last().unwrap().id.clone();
                        let id = self.push(derived_entry(&parent_turn, DerivedReason::Subagent));
                        (TurnId(id), false, false, Vec::new())
                    }
                    GenTurnKind::NotificationWakeup => {
                        let id = self.push(EntryKind::CustomMessage {
                            kind: "tiechui.subagents.completed".into(),
                            text: String::new(),
                            blocks: vec!["Background subagent finished.".into()],
                            hidden: true,
                            details: json!({
                                "record_turn_end": true,
                                "notifications": [{
                                    "source": "subagent",
                                    "task_id": format!("ag-{}", self.next_id),
                                    "name": "worker",
                                    "outcome": "completed",
                                    "summary": "done",
                                    "timestamp": self.next_ts
                                }]
                            }),
                        });
                        (TurnId(id), false, true, Vec::new())
                    }
                    GenTurnKind::UserBatch { count } => {
                        let (batch, users, _) = self.make_batch(count, InputDelivery::FollowUp);
                        let id = self.push(user_entry(&batch, InputDelivery::FollowUp, None));
                        (TurnId(id), true, false, users)
                    }
                    GenTurnKind::Derived => {
                        let (batch, users, _) = self.make_batch(1, InputDelivery::FollowUp);
                        let id = self.push(user_entry(&batch, InputDelivery::FollowUp, None));
                        (TurnId(id), true, false, users)
                    }
                };

                let closes = !matches!(turn_spec.end, GenEnd::NoTurnEnd);
                for op in &turn_spec.ops {
                    match op {
                        GenTurnOp::SteerBatch { count } => {
                            let anchor = is_notification
                                .then_some(UserAnchor::Notification(turn_id.0.as_str()));
                            let (batch, users, _) = self.make_batch(*count, InputDelivery::Steer);
                            self.push(user_entry(&batch, InputDelivery::Steer, anchor));
                            turn_users.extend(users);
                        }
                        GenTurnOp::LegacyUnmarkedSteer => {
                            // Unmarked legacy steers fold back into `turn_id` only when closed.
                            if closes {
                                let (batch, users, _) = self.make_batch(1, InputDelivery::FollowUp);
                                self.push(user_entry(&batch, InputDelivery::FollowUp, None));
                                turn_users.extend(users);
                            }
                        }
                        GenTurnOp::AssistantText => {
                            let entry = item_message(
                                &KnownItem::AssistantMessage {
                                    id: ItemId(format!("asst-{}", self.next_id)),
                                    text: "reply".into(),
                                },
                                &self.models[0],
                            )
                            .unwrap();
                            self.push(entry);
                        }
                        GenTurnOp::RuntimeItem => {
                            let item = Item::Known(KnownItem::Thinking {
                                id: ItemId(format!("think-{}", self.next_id)),
                                text: "thought".into(),
                            });
                            self.push(item_entry(&item));
                        }
                        GenTurnOp::Usage(gen_u) => {
                            let u = gen_u.to_tokens();
                            expected_total.accumulate(u);
                            *expected_last_usage = Some(u);
                            self.push(usage_entry(&u, self.models[0].clone()));
                        }
                        GenTurnOp::ModelChange { model_idx } => {
                            self.push(EntryKind::ModelChange {
                                model: self.models[*model_idx].clone(),
                            });
                        }
                        GenTurnOp::QueueUpdateNoise => {
                            let mut queue = InputQueue::default();
                            let input = queued_input(
                                SubmissionId(format!("noise-{}", self.next_id)),
                                vec![InputContent::Text {
                                    text: "queued-only".into(),
                                }],
                                None,
                                self.target.clone(),
                            );
                            let entry = queue.push(input, InputDelivery::FollowUp);
                            self.push(entry);
                        }
                    }
                }

                let (status, error, native_turn) = match &turn_spec.end {
                    GenEnd::Completed { with_native } => {
                        let native = (!is_notification && *with_native).then(|| {
                            let n = self.next_native;
                            self.next_native += 1;
                            NativeTurn {
                                thread: thread.into(),
                                id: format!("nt-{n}"),
                            }
                        });
                        if is_notification {
                            self.push(EntryKind::Custom {
                                kind: NOTIFICATION_END_ENTRY.into(),
                                data: json!({
                                    "turn": turn_id.0,
                                    "status": "completed",
                                    "model": "m0"
                                }),
                            });
                        } else {
                            self.push(turn_end_entry(
                                &turn_id,
                                TurnStatus::Completed,
                                None,
                                None,
                                Some("m0"),
                                None,
                                native.clone(),
                            ));
                        }
                        (TurnStatus::Completed, None, native)
                    }
                    GenEnd::Failed {
                        with_error,
                        with_native,
                    } => {
                        let err = with_error.then_some("boom");
                        let native = (!is_notification && *with_native).then(|| {
                            let n = self.next_native;
                            self.next_native += 1;
                            NativeTurn {
                                thread: thread.into(),
                                id: format!("nt-{n}"),
                            }
                        });
                        if is_notification {
                            let mut data = json!({
                                "turn": turn_id.0,
                                "status": "failed"
                            });
                            if let Some(err) = err {
                                data["error"] = Value::String(err.into());
                            }
                            self.push(EntryKind::Custom {
                                kind: NOTIFICATION_END_ENTRY.into(),
                                data,
                            });
                        } else {
                            self.push(turn_end_entry(
                                &turn_id,
                                TurnStatus::Failed,
                                err,
                                None,
                                None,
                                None,
                                native.clone(),
                            ));
                        }
                        (TurnStatus::Failed, err.map(str::to_owned), native)
                    }
                    GenEnd::Interrupted => {
                        if is_notification {
                            self.push(EntryKind::Custom {
                                kind: NOTIFICATION_END_ENTRY.into(),
                                data: json!({
                                    "turn": turn_id.0,
                                    "status": "interrupted"
                                }),
                            });
                        } else {
                            self.push(turn_end_entry(
                                &turn_id,
                                TurnStatus::Interrupted,
                                Some("ignored"),
                                None,
                                None,
                                None,
                                None,
                            ));
                        }
                        (TurnStatus::Interrupted, None, None)
                    }
                    GenEnd::NoTurnEnd => (TurnStatus::Interrupted, None, None),
                };

                if let Some(gen_u) = &turn_spec.post_end_usage {
                    let u = gen_u.to_tokens();
                    expected_total.accumulate(u);
                    *expected_last_usage = Some(u);
                    self.push(usage_entry(&u, self.models[1].clone()));
                }

                if turn_spec.late_steer_count > 0 {
                    let (batch, users, _) =
                        self.make_batch(turn_spec.late_steer_count, InputDelivery::Steer);
                    self.push(user_entry(
                        &batch,
                        InputDelivery::Steer,
                        Some(UserAnchor::LateSteer(&turn_id)),
                    ));
                    turn_users.extend(users);
                }

                expected_turns.push(ExpectedTurn {
                    id: turn_id,
                    is_root_user,
                    status,
                    error,
                    native_turn,
                    users: turn_users,
                });
            }
        }

        fn open_store(&self, path: &Path, cwd: &Path) -> SessionStore {
            let header = Header {
                format_version: FORMAT_VERSION,
                id: "sess-prop".into(),
                cwd: cwd.to_path_buf(),
                created_at: 100,
                parent_session: None,
                runtime: Some("mock".into()),
                inline_visuals: false,
                origin: None,
            };
            let mut bytes = serde_json::to_vec(&header).unwrap();
            bytes.push(b'\n');
            for entry in &self.entries {
                serde_json::to_writer(&mut bytes, entry).unwrap();
                bytes.push(b'\n');
            }
            std::fs::write(path, &bytes).unwrap();
            SessionStore::open_read_only(path, &CancellationToken::new()).unwrap()
        }
    }

    fn extract_turn_users(turn: &Turn) -> Vec<ExpectedUser> {
        turn.items
            .iter()
            .filter_map(|item| match item {
                Item::Known(KnownItem::UserMessage {
                    message_id,
                    content,
                    ..
                }) => {
                    let text = content
                        .iter()
                        .filter_map(|part| match part {
                            InputContent::Text { text } => Some(text.as_str()),
                            _ => None,
                        })
                        .collect::<String>();
                    Some(ExpectedUser {
                        message_id: message_id.clone().unwrap(),
                        text,
                    })
                }
                _ => None,
            })
            .collect()
    }

    fn assert_replay_conservation(
        store: &SessionStore,
        expected_turns: &[ExpectedTurn],
        expected_total: TokenUsage,
        expected_last_usage: Option<TokenUsage>,
    ) -> Result<(), TestCaseError> {
        let (replayed, turn_usages) = turns_with_usage(store);

        prop_assert_eq!(replayed.len(), expected_turns.len());
        let mut actual_all_users = Vec::new();
        let mut expected_all_users = Vec::new();
        for (actual, expected) in replayed.iter().zip(expected_turns.iter()) {
            prop_assert_eq!(&actual.id, &expected.id);
            prop_assert_eq!(actual.status, expected.status);
            prop_assert_eq!(&actual.error, &expected.error);
            let actual_native = native_turn_for(store, &actual.id);
            prop_assert_eq!(actual_native.as_ref(), expected.native_turn.as_ref());

            let turn_users = extract_turn_users(actual);
            prop_assert_eq!(&turn_users, &expected.users);
            actual_all_users.extend(turn_users);
            expected_all_users.extend(expected.users.iter().cloned());
        }
        prop_assert_eq!(actual_all_users, expected_all_users);

        let (hist_last, hist_total) = usage(store);
        prop_assert_eq!(hist_total, expected_total);
        prop_assert_eq!(hist_last, expected_last_usage);

        let mut sum = TokenUsage::default();
        let mut prev_pos: Option<usize> = None;
        for u in &turn_usages {
            let pos = replayed
                .iter()
                .position(|t| t.id == u.turn_id)
                .expect("TurnUsage references unknown turn");
            if let Some(prev) = prev_pos {
                prop_assert!(pos > prev, "TurnUsage duplicate or out of order");
            }
            prev_pos = Some(pos);
            sum.accumulate(u.turn_total);
            prop_assert_eq!(u.total, sum);
        }
        prop_assert_eq!(sum, expected_total);
        if let Some(last) = turn_usages.last() {
            prop_assert_eq!(last.total, expected_total);
            prop_assert_eq!(Some(last.last), expected_last_usage);
        } else {
            prop_assert_eq!(expected_last_usage, None);
        }
        Ok(())
    }

    #[test]
    fn turns_with_usage_conserves_users_usage_status_and_steer_turn_count() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.jsonl");
        let strategy = prop::collection::vec(arb_turn(true), 1..=10);

        let mut runner = proptest::test_runner::TestRunner::new(config());
        runner
            .run(&strategy, |turns_spec| {
                let mut builder = StreamBuilder::new();
                builder.push(thread_entry("mock", "ext-1"));
                let mut expected_turns = Vec::new();
                let mut expected_total = TokenUsage::default();
                let mut expected_last_usage = None;
                builder.emit_turns(
                    &turns_spec,
                    "ext-1",
                    &mut expected_turns,
                    &mut expected_total,
                    &mut expected_last_usage,
                );
                let store = builder.open_store(&path, dir.path());
                assert_replay_conservation(
                    &store,
                    &expected_turns,
                    expected_total,
                    expected_last_usage,
                )
            })
            .unwrap();
    }

    #[test]
    fn branch_rewind_conserves_kept_prefix_usage_users_and_pending_revert() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("branch.jsonl");
        let strategy = (
            prop::collection::vec(arb_turn(false), 1..=4),
            prop::collection::vec(arb_turn(false), 1..=3),
            prop::collection::vec(arb_turn(false), 0..=3),
        );

        let mut runner = proptest::test_runner::TestRunner::new(config());
        runner
            .run(&strategy, |(kept_spec, discarded_spec, new_branch_spec)| {
                let mut builder = StreamBuilder::new();
                builder.push(thread_entry("mock", "ext-branch"));

                let mut kept_turns = Vec::new();
                let mut kept_total = TokenUsage::default();
                let mut kept_last = None;
                builder.emit_turns(
                    &kept_spec,
                    "ext-branch",
                    &mut kept_turns,
                    &mut kept_total,
                    &mut kept_last,
                );
                let checkpoint = builder.parent.clone();

                let mut discarded_turns = kept_turns.clone();
                let mut discarded_total = kept_total;
                let mut discarded_last = kept_last;
                builder.emit_turns(
                    &discarded_spec,
                    "ext-branch",
                    &mut discarded_turns,
                    &mut discarded_total,
                    &mut discarded_last,
                );

                builder.parent = checkpoint;
                builder.push(EntryKind::Custom {
                    kind: BRANCH_ENTRY.into(),
                    data: Value::Null,
                });

                let mut active_turns = kept_turns.clone();
                let mut active_total = kept_total;
                let mut active_last = kept_last;
                let before_new = active_turns.len();
                builder.emit_turns(
                    &new_branch_spec,
                    "ext-branch",
                    &mut active_turns,
                    &mut active_total,
                    &mut active_last,
                );

                let store = builder.open_store(&path, dir.path());
                assert_replay_conservation(&store, &active_turns, active_total, active_last)?;

                let new_completed_root = active_turns[before_new..]
                    .iter()
                    .any(|t| t.is_root_user && t.status == TurnStatus::Completed);
                let expected_pending = if new_completed_root {
                    None
                } else {
                    kept_turns
                        .iter()
                        .rev()
                        .find(|t| t.is_root_user)
                        .and_then(|t| t.native_turn.clone())
                };
                prop_assert_eq!(pending_revert(&store, "ext-branch"), expected_pending);
                Ok(())
            })
            .unwrap();
    }
}
