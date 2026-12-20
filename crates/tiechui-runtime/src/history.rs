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
    BackgroundNotification, DEFAULT_RUNTIME, DerivedReason, DerivedTurnMarker, HANDOFF_KIND, Item,
    ItemId, KnownItem, NotificationItem, RuntimeHandoff, RuntimeOptions, TokenUsage, Turn, TurnId,
    TurnStatus,
};
use tiechui_session::{Entry, EntryKind, Header, SessionStore};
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
    let mut builder = TurnBuilder::new();
    for entry in on_branch(store) {
        builder.push_entry(entry);
    }
    builder.finish()
}

struct BuiltTurn {
    turn: Turn,
    fallback_model: Option<String>,
}

struct TurnBuilder {
    turns: Vec<BuiltTurn>,
    usage: Vec<TurnUsage>,
    total: TokenUsage,
    last_closed: Option<usize>,
    tracks_turn_end: bool,
    active_model: Option<String>,
    seen_entry_ids: HashSet<String>,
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
        }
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
                self.turns.push(BuiltTurn {
                    turn: new_turn(
                        &entry.id,
                        entry.timestamp,
                        vec![Item::Known(KnownItem::Compaction {
                            id: ItemId(entry.id.clone()),
                            summary: summary.clone(),
                            tokens_before: *tokens_before,
                            degraded: details["degraded"] == true,
                        })],
                    ),
                    fallback_model: None,
                });
            }
            EntryKind::ModelChange { model } => {
                self.active_model = tiechui_core::model_display_id(model);
            }
            EntryKind::Message {
                message,
                model,
                details,
                ..
            } if push_message(
                &mut self.turns,
                entry,
                message,
                model.as_ref(),
                details.as_ref(),
                self.active_model.as_deref(),
            ) =>
            {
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
        let Some(items) = details
            .get("notifications")
            .and_then(|value| serde_json::from_value::<Vec<NotificationItem>>(value.clone()).ok())
            .filter(|items| !items.is_empty())
        else {
            return;
        };
        let mut turn = new_turn(
            &entry.id,
            entry.timestamp,
            vec![
                BackgroundNotification {
                    id: ItemId(entry.id.clone()),
                    notifications: items,
                }
                .into_item(),
            ],
        );
        if details["record_turn_end"] == true {
            turn.status = TurnStatus::Interrupted;
        }
        self.turns.push(BuiltTurn {
            turn,
            fallback_model: self.active_model.clone(),
        });
    }

    fn push_custom(&mut self, entry: &Entry, kind: &str, data: &Value) {
        match kind {
            THREAD_ENTRY if thread_tracks_turn_end(data) => {
                self.tracks_turn_end = true;
            }
            TURN_END_ENTRY | NOTIFICATION_END_ENTRY => self.record_turn_end(entry, data),
            TURN_RETRY_ENTRY | NOTIFICATION_RETRY_ENTRY => {
                let mut turn = new_turn(&entry.id, entry.timestamp, Vec::new());
                turn.status = TurnStatus::Interrupted;
                self.turns.push(BuiltTurn {
                    turn,
                    fallback_model: self.active_model.clone(),
                });
            }
            DERIVED_ENTRY
                if push_derived(&mut self.turns, entry, data, self.active_model.as_deref()) =>
            {
                self.mark_open();
            }
            ITEM_ENTRY => push_runtime_item(&mut self.turns, entry, data),
            tiechui_protocol::PLAN_EVENT => {
                if let Some(built) = self.turns.last_mut() {
                    built
                        .turn
                        .items
                        .push(tiechui_protocol::plan_item(entry.id.clone(), data.clone()));
                }
            }
            HANDOFF_KIND => {
                if let Ok(handoff) = serde_json::from_value::<RuntimeHandoff>(data.clone())
                    && crate::handoff::handoff_valid_for_branch(&handoff, &self.seen_entry_ids)
                {
                    self.turns.push(BuiltTurn {
                        turn: new_turn(&entry.id, entry.timestamp, vec![handoff.into_item()]),
                        fallback_model: None,
                    });
                }
            }
            _ => {}
        }
    }

    fn mark_open(&mut self) {
        if self.tracks_turn_end
            && let Some(built) = self.turns.last_mut()
        {
            built.turn.status = TurnStatus::Interrupted;
        }
    }

    fn record_turn_end(&mut self, entry: &Entry, data: &Value) {
        let Ok(end) = serde_json::from_value::<TurnEndData>(data.clone()) else {
            return;
        };
        self.tracks_turn_end = true;
        if let Some(start) = end.empty_started_at {
            self.turns.push(BuiltTurn {
                turn: new_turn(&end.turn.0, start, Vec::new()),
                fallback_model: self.active_model.clone(),
            });
        }
        let Some(pos) = self
            .turns
            .iter()
            .rposition(|built| built.turn.id == end.turn)
        else {
            return;
        };
        if self.last_closed.is_none_or(|closed| pos > closed) {
            // Older writers did not mark steers. The end record identifies their opening turn.
            let steers = self.turns.split_off(pos + 1);
            let steer_model = steers.iter().rev().find_map(|s| s.turn.model.clone());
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
            self.last_closed = Some(pos);
        }
        let turn = &mut self.turns[pos].turn;
        turn.status = end.status;
        turn.error = turn_error(end.status, end.error.as_deref());
        if turn.model.is_none() {
            turn.model = end.model.filter(|m| !m.is_empty());
        }
        turn.ended_at = Some(entry.timestamp);
    }
}

fn push_derived(
    turns: &mut Vec<BuiltTurn>,
    entry: &Entry,
    data: &Value,
    active_model: Option<&str>,
) -> bool {
    let Ok(derived) = serde_json::from_value::<DerivedData>(data.clone()) else {
        return false;
    };
    turns.push(BuiltTurn {
        turn: new_turn(
            &entry.id,
            entry.timestamp,
            vec![marker_item(
                &entry.id,
                &derived.derived_from,
                derived.reason,
            )],
        ),
        fallback_model: active_model.map(str::to_owned),
    });
    true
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

fn push_message(
    turns: &mut Vec<BuiltTurn>,
    entry: &Entry,
    message: &Message,
    model: Option<&tiechui_session::ModelRef>,
    details: Option<&Value>,
    active_model: Option<&str>,
) -> bool {
    if tiechui_core::queue::replay_late_steer(entry, turns.iter_mut().map(|built| &mut built.turn))
    {
        return false;
    }
    let steer = details.and_then(|d| d.get("runtime.steer")) == Some(&Value::Bool(true))
        || details
            .and_then(|d| d.get("notification_turn"))
            .and_then(Value::as_str)
            .is_some_and(|anchor| turns.last().is_some_and(|b| b.turn.id.0 == anchor));
    let opened = turns.is_empty() || (message.role == Role::User && !steer);
    if opened {
        turns.push(BuiltTurn {
            turn: new_turn(&entry.id, entry.timestamp, vec![]),
            fallback_model: active_model.map(str::to_owned),
        });
    }
    let mut items = Vec::new();
    if message.role == Role::User {
        items.extend(
            replay_users(UserItemIds::Indexed(&entry.id), &message.content, details)
                .into_iter()
                .map(Item::Known),
        );
    } else {
        for (index, content) in message.content.iter().enumerate() {
            let id = ItemId(format!("{}-{index}", entry.id));
            items.extend(content_item(message.role, content, id, details));
        }
    }
    if let Some(built) = turns.last_mut() {
        built.turn.items.extend(items);
        if message.role == Role::Assistant
            && let Some(model) = model.and_then(tiechui_core::model_display_id)
        {
            built.turn.model = Some(model);
        }
        built.turn.ended_at = Some(entry.timestamp);
    }
    opened
}

fn new_turn(id: &str, at: u64, items: Vec<Item>) -> Turn {
    Turn {
        id: TurnId(id.to_owned()),
        status: TurnStatus::Completed,
        items,
        started_at: at,
        ended_at: Some(at),
        error: None,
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
#[allow(clippy::unwrap_used)]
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
            BackgroundNotification::from_item(&restored[1].items[0]).is_some(),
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
}
