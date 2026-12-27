//! One session's state as its events leave it, so a client that connects late, or again,
//! starts from a snapshot instead of the session's whole history.

use std::collections::{HashMap, HashSet, VecDeque};
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};
use tiechui_core::SessionProjection;
pub(super) use tiechui_core::is_btw_settled;
use tiechui_protocol::app::{LiveState, ReadImageResult, ReadToolOutputResult};
use tiechui_protocol::{
    ApprovalId, BtwView, Event, EventKind, InputContent, Item, ItemId, KnownItem,
    SUBAGENT_ITEM_KIND, SessionEpoch, SubmissionId, TurnId,
};

use super::textgen::InitialTitleTrigger;

/// Serialized `ToolResult.output` byte threshold above which snapshots emit a bounded preview
/// when the client opts into `defer_outputs`.
pub(super) const DEFER_OUTPUT_THRESHOLD_BYTES: usize = 16 * 1024;
const PREVIEW_HEAD_BYTES: usize = 1024;
const PREVIEW_TAIL_BYTES: usize = 512;

#[derive(Debug, Clone, Copy, Default)]
pub(super) struct SnapshotOptions {
    pub defer_outputs: bool,
    pub defer_images: bool,
}

/// Maximum serialized event bytes retained per live session for incremental resume.
pub(super) const REPLAY_MAX_BYTES: usize = 256 * 1024;
/// Maximum age of replayable events retained per live session.
pub(super) const REPLAY_MAX_AGE: Duration = Duration::from_secs(300);

struct ReplayEntry {
    seq: u64,
    event_json: String,
    at: Instant,
}

struct ReplayBuffer {
    entries: VecDeque<ReplayEntry>,
    bytes: usize,
    /// Minimum `since_seq` that can be replayed contiguously from `entries`.
    base_seq: u64,
    max_bytes: usize,
    max_age: Duration,
}

impl Default for ReplayBuffer {
    fn default() -> Self {
        Self::with_limits(REPLAY_MAX_BYTES, REPLAY_MAX_AGE)
    }
}

impl ReplayBuffer {
    fn with_limits(max_bytes: usize, max_age: Duration) -> Self {
        Self {
            entries: VecDeque::new(),
            bytes: 0,
            base_seq: 0,
            max_bytes,
            max_age,
        }
    }

    fn reset(&mut self, current_seq: u64) {
        self.entries.clear();
        self.bytes = 0;
        self.base_seq = current_seq;
    }

    fn prune_expired(&mut self, now: Instant) {
        while let Some(front) = self.entries.front() {
            if now.saturating_duration_since(front.at) <= self.max_age {
                break;
            }
            if let Some(evicted) = self.entries.pop_front() {
                self.bytes = self.bytes.saturating_sub(evicted.event_json.len());
                self.base_seq = evicted.seq;
            }
        }
    }

    fn push(&mut self, seq: u64, event_json: String, now: Instant) {
        self.prune_expired(now);
        let size = event_json.len();
        if size > self.max_bytes {
            self.entries.clear();
            self.bytes = 0;
            self.base_seq = seq;
            return;
        }
        while self.bytes.saturating_add(size) > self.max_bytes {
            let Some(evicted) = self.entries.pop_front() else {
                break;
            };
            self.bytes = self.bytes.saturating_sub(evicted.event_json.len());
            self.base_seq = evicted.seq;
        }
        self.bytes += size;
        self.entries.push_back(ReplayEntry {
            seq,
            event_json,
            at: now,
        });
    }

    fn delta_since(
        &mut self,
        since_seq: u64,
        current_seq: u64,
        now: Instant,
    ) -> Option<Vec<String>> {
        self.prune_expired(now);
        if since_seq == current_seq {
            return Some(Vec::new());
        }
        if since_seq > current_seq || since_seq < self.base_seq {
            return None;
        }
        let expected_len = usize::try_from(current_seq - self.base_seq).ok()?;
        if self.entries.len() != expected_len {
            return None;
        }
        let start = usize::try_from(since_seq - self.base_seq).ok()?;
        let out: Vec<String> = self
            .entries
            .iter()
            .skip(start)
            .map(|entry| entry.event_json.clone())
            .collect();
        let wanted = usize::try_from(current_seq - since_seq).ok()?;
        (out.len() == wanted).then_some(out)
    }

    #[cfg(test)]
    fn retained_bytes(&self) -> usize {
        self.bytes
    }
}

#[derive(Default)]
struct TrackedSubmission {
    seen: u32,
    rebuilt: bool,
    error: Option<String>,
}

#[derive(Clone)]
struct DeferredToolCacheEntry {
    preview: Value,
    total_bytes: u64,
}

#[derive(Clone)]
struct ImageMetaCacheEntry {
    byte_len: u64,
    width: Option<u32>,
    height: Option<u32>,
}

pub(super) struct DeferredPayloadBatch {
    tool_outputs: Vec<(ItemId, Value, bool)>,
    images: Vec<(ItemId, u32, String)>,
}

impl DeferredPayloadBatch {
    pub(super) fn is_empty(&self) -> bool {
        self.tool_outputs.is_empty() && self.images.is_empty()
    }

    pub(super) fn compute(self) -> ComputedDeferredPayloads {
        let mut deferred_tool_outputs = Vec::new();
        for (call_id, output, is_error) in self.tool_outputs {
            let serialized_len = serde_json::to_vec(&output).map_or(0, |bytes| bytes.len());
            if serialized_len > DEFER_OUTPUT_THRESHOLD_BYTES {
                let preview = build_deferred_tool_output_preview(&output, is_error, serialized_len);
                deferred_tool_outputs.push((
                    call_id,
                    Some(DeferredToolCacheEntry {
                        preview,
                        total_bytes: serialized_len as u64,
                    }),
                ));
            } else {
                deferred_tool_outputs.push((call_id, None));
            }
        }
        let image_meta = self
            .images
            .into_iter()
            .map(|(item_id, image_idx, data)| {
                let (byte_len, width, height) = tiechui_tools::image::inspect_base64_image(&data);
                (
                    (item_id, image_idx),
                    ImageMetaCacheEntry {
                        byte_len,
                        width,
                        height,
                    },
                )
            })
            .collect();
        ComputedDeferredPayloads {
            deferred_tool_outputs,
            image_meta,
        }
    }
}

pub(super) struct ComputedDeferredPayloads {
    deferred_tool_outputs: Vec<(ItemId, Option<DeferredToolCacheEntry>)>,
    image_meta: Vec<((ItemId, u32), ImageMetaCacheEntry)>,
}

#[derive(Default)]
struct PayloadCache {
    deferred_tool_outputs: HashMap<ItemId, Option<DeferredToolCacheEntry>>,
    image_meta: HashMap<(ItemId, u32), ImageMetaCacheEntry>,
}

pub(super) struct Projection {
    pub seq: u64,
    pub items_revision: u64,
    core: SessionProjection,
    pending_ready: Option<SessionEpoch>,
    tracked_submissions: HashMap<SubmissionId, TrackedSubmission>,
    initial_title: InitialTitleTrigger,
    boot_id: String,
    instance_seq: u64,
    resume_gen: u64,
    replay: ReplayBuffer,
    payload_cache: PayloadCache,
    #[cfg(feature = "workspace")]
    pub(super) github: Vec<Event>,
}

impl Default for Projection {
    fn default() -> Self {
        Self::with_resume_identity("local".into(), 0)
    }
}

impl Projection {
    pub fn with_resume_identity(boot_id: String, instance_seq: u64) -> Self {
        Self {
            seq: 0,
            items_revision: 0,
            core: SessionProjection::default(),
            pending_ready: None,
            tracked_submissions: HashMap::new(),
            initial_title: InitialTitleTrigger::default(),
            boot_id,
            instance_seq,
            resume_gen: 1,
            replay: ReplayBuffer::default(),
            payload_cache: PayloadCache::default(),
            #[cfg(feature = "workspace")]
            github: Vec::new(),
        }
    }

    pub fn resume_token(&self) -> String {
        format!(
            "s:{}:{}:{}",
            self.boot_id, self.instance_seq, self.resume_gen
        )
    }

    pub fn invalidate_resume(&mut self) {
        self.resume_gen = self.resume_gen.saturating_add(1);
        self.replay.reset(self.seq);
    }

    pub fn prune_expired_replay(&mut self, now: Instant) {
        self.replay.prune_expired(now);
    }

    pub fn delta_since(
        &mut self,
        resume_token: &str,
        since_seq: u64,
        now: Instant,
    ) -> Option<(u64, Vec<String>)> {
        if resume_token != self.resume_token() {
            return None;
        }
        let events = self.replay.delta_since(since_seq, self.seq, now)?;
        Some((self.seq, events))
    }

    #[cfg(test)]
    pub(super) fn set_replay_limits_for_test(&mut self, max_bytes: usize, max_age: Duration) {
        self.replay = ReplayBuffer::with_limits(max_bytes, max_age);
        self.replay.base_seq = self.seq;
    }
    pub fn epoch(&self) -> SessionEpoch {
        self.core.epoch
    }

    pub(super) fn applied_through(&self, watermark: (u64, u64)) -> bool {
        self.core.watermark() >= watermark
    }

    pub fn set_epoch(&mut self, epoch: SessionEpoch) {
        self.core.set_epoch(epoch);
    }

    pub fn state(&self) -> LiveState {
        self.core.state()
    }

    pub(super) fn core(&self) -> &SessionProjection {
        &self.core
    }

    /// Whether a turn, a side reply, an approval, a compaction or queued input is under way.
    pub fn busy(&self) -> bool {
        self.core.busy()
    }

    pub(super) fn has_pending_approval(&self) -> bool {
        self.core.has_pending_approval()
    }

    pub(super) fn has_active_subagent(&self) -> bool {
        has_active_subagent(&self.core)
    }

    pub(super) fn side_busy(&self) -> bool {
        self.core.side_busy()
    }

    pub(super) fn btw_view(&self) -> Option<BtwView> {
        self.core.btw_view()
    }

    pub(super) fn extension_data(&self, name: &str) -> Option<&serde_json::Value> {
        self.core.extension_data(name)
    }

    pub(super) fn has_command(&self, name: &str) -> bool {
        self.core.has_command(name)
    }

    pub(super) fn track_submission(&mut self, id: SubmissionId) {
        self.tracked_submissions
            .insert(id, TrackedSubmission::default());
    }

    pub(super) fn submission_ready(
        &self,
        id: &SubmissionId,
        emitted: u32,
        target: (u64, u64),
    ) -> bool {
        let Some(tracked) = self.tracked_submissions.get(id) else {
            return false;
        };
        tracked.seen >= emitted || (tracked.rebuilt && self.core.watermark() >= target)
    }

    pub(super) fn untrack_submission(&mut self, id: &SubmissionId) -> Option<String> {
        self.tracked_submissions.remove(id)?.error
    }

    pub(super) fn tracked_submission_error(&self, id: &SubmissionId) -> Option<&str> {
        self.tracked_submissions
            .get(id)
            .and_then(|tracked| tracked.error.as_deref())
    }

    pub(super) fn pending_approval_turn(
        &self,
        approval_id: &ApprovalId,
    ) -> Option<Option<&TurnId>> {
        self.core.pending_approval_turn(approval_id)
    }

    fn bump_tracked(&mut self, event: &Event) {
        if let Some(sub_id) = &event.submission_id
            && let Some(tracked) = self.tracked_submissions.get_mut(sub_id)
        {
            tracked.seen += 1;
            if let EventKind::Error { message } = &event.event {
                tracked.error = Some(message.clone());
            }
        }
    }

    /// Numbers the event, folds it in, and records its serialized JSON for incremental replay.
    pub fn apply_with_replay(&mut self, event: &Event, now: Instant) -> (u64, String) {
        if matches!(
            &event.event,
            EventKind::ThreadStarted { .. }
                | EventKind::TurnStarted { .. }
                | EventKind::TurnCompleted { .. }
                | EventKind::ItemStarted { .. }
                | EventKind::ItemDelta { .. }
                | EventKind::ItemCompleted { .. }
        ) {
            self.items_revision = self.items_revision.saturating_add(1);
        }
        self.bump_tracked(event);
        if matches!(&event.event, EventKind::ThreadStarted { .. }) {
            self.pending_ready = Some(event.epoch);
            self.payload_cache = PayloadCache::default();
        }
        self.core.apply(event);
        self.record_event(event, now)
    }

    pub(super) fn record_event(&mut self, event: &Event, now: Instant) -> (u64, String) {
        self.seq += 1;
        let event_json = serde_json::to_string(event).unwrap_or_else(|_| "null".into());
        self.replay.push(self.seq, event_json.clone(), now);
        (self.seq, event_json)
    }

    /// Numbers the event and folds it in.
    #[cfg(test)]
    pub fn apply(&mut self, event: &Event) -> u64 {
        self.apply_with_replay(event, Instant::now()).0
    }

    /// Replaces the folded state with an authoritative snapshot after broadcast lag.
    pub fn rebuild_from(&mut self, core: SessionProjection) -> (u64, Option<SessionEpoch>) {
        self.seq += 1;
        self.items_revision = self.items_revision.saturating_add(1);
        self.core = core;
        self.payload_cache = PayloadCache::default();
        self.invalidate_resume();
        for tracked in self.tracked_submissions.values_mut() {
            tracked.rebuilt = true;
        }
        let ready = (self.core.has_started() && self.core.has_retry_event()).then(|| {
            self.pending_ready = None;
            self.core.epoch
        });
        (self.seq, ready)
    }

    pub(super) fn take_ready(&mut self, event: &Event) -> Option<SessionEpoch> {
        matches!(event.event, EventKind::RetryAvailable { .. })
            .then(|| self.pending_ready.take_if(|epoch| *epoch == event.epoch))
            .flatten()
    }

    /// Events that rebuild the current state, in an order a client can apply.
    pub fn snapshot(&self) -> Vec<Event> {
        let events = self.core.snapshot();
        #[cfg(feature = "workspace")]
        let events = events
            .into_iter()
            .chain(self.github.iter().cloned())
            .collect();
        events
    }

    pub fn runtime_options(&self) -> Option<&tiechui_protocol::RuntimeOptions> {
        self.core.runtime_options()
    }

    pub(super) fn collect_uncached_deferred_payloads(
        &self,
        opts: SnapshotOptions,
    ) -> DeferredPayloadBatch {
        let mut batch = DeferredPayloadBatch {
            tool_outputs: Vec::new(),
            images: Vec::new(),
        };
        if !opts.defer_outputs && !opts.defer_images {
            return batch;
        }
        self.core.visit_items(&mut |item| {
            visit_item(item, &mut |known| {
                collect_uncached_known_item(known, opts, &self.payload_cache, &mut batch);
            });
        });
        batch
    }

    pub(super) fn install_deferred_payloads(&mut self, computed: ComputedDeferredPayloads) {
        for (call_id, entry) in computed.deferred_tool_outputs {
            self.payload_cache
                .deferred_tool_outputs
                .insert(call_id, entry);
        }
        for (key, meta) in computed.image_meta {
            self.payload_cache.image_meta.insert(key, meta);
        }
    }

    pub fn snapshot_with_options(&mut self, opts: SnapshotOptions) -> Vec<Event> {
        let mut events = self.snapshot();
        if !opts.defer_outputs && !opts.defer_images {
            return events;
        }
        for event in &mut events {
            defer_event_payloads(event, opts, &mut self.payload_cache);
        }
        events
    }

    pub(super) fn find_tool_output(&self, target_call_id: &ItemId) -> Option<(Value, bool)> {
        let mut found: Option<(Value, bool)> = None;
        self.core.visit_items(&mut |item| {
            visit_item(item, &mut |known| {
                if let KnownItem::ToolResult {
                    call_id,
                    output,
                    is_error,
                    ..
                } = known
                    && call_id == target_call_id
                {
                    found = Some((output.clone(), *is_error));
                }
            });
        });
        found
    }

    pub(super) fn find_image(
        &self,
        target_item_id: &ItemId,
        index: u32,
    ) -> Option<(String, String)> {
        let mut found: Option<(String, String)> = None;
        self.core.visit_items(&mut |item| {
            visit_item(item, &mut |known| {
                if let KnownItem::UserMessage { id, content, .. } = known
                    && id == target_item_id
                    && let Some((mime_type, data)) = content
                        .iter()
                        .filter_map(|part| match part {
                            InputContent::Image { mime_type, data } => {
                                Some((mime_type.clone(), data.clone()))
                            }
                            _ => None,
                        })
                        .nth(index as usize)
                {
                    found = Some((mime_type, data));
                }
            });
        });
        found
    }

    #[cfg(test)]
    pub fn read_tool_output(&self, target_call_id: &ItemId) -> Option<ReadToolOutputResult> {
        let (output, is_error) = self.find_tool_output(target_call_id)?;
        Some(build_read_tool_output_result(
            target_call_id.clone(),
            output,
            is_error,
        ))
    }

    #[cfg(test)]
    pub fn read_image(&self, target_item_id: &ItemId, index: u32) -> Option<ReadImageResult> {
        let (mime_type, data) = self.find_image(target_item_id, index)?;
        Some(build_read_image_result(
            target_item_id.clone(),
            index,
            mime_type,
            data,
        ))
    }

    pub(super) fn take_initial_title_trigger(&mut self, event: &Event) -> Option<(String, String)> {
        self.initial_title.take(event)
    }
}

pub(super) fn active_view_subagent_ids(core: &SessionProjection) -> Vec<String> {
    let Some(data) = core.extension_data(tiechui_protocol::SUBAGENTS_EVENT) else {
        return Vec::new();
    };
    let Ok(view) = serde_json::from_value::<tiechui_protocol::SubagentsView>(data.clone()) else {
        return Vec::new();
    };
    let mut seen = HashSet::new();
    let mut ids = Vec::new();
    for record in view.records {
        for task in record.tasks {
            if task.state.active() && !task.id.is_empty() && seen.insert(task.id.clone()) {
                ids.push(task.id);
            }
        }
    }
    ids
}

pub(super) fn active_runtime_subagent_ids(core: &SessionProjection) -> Vec<String> {
    let mut order = Vec::new();
    let mut states: HashMap<String, tiechui_protocol::SubagentState> = HashMap::new();
    core.visit_items(&mut |item| {
        if let Some(status) = tiechui_protocol::SubagentStatus::from_item(item) {
            if !states.contains_key(&status.agent_id) {
                order.push(status.agent_id.clone());
            }
            states.insert(status.agent_id, status.state);
        }
    });
    order
        .into_iter()
        .filter(|id| {
            matches!(
                states.get(id),
                Some(
                    tiechui_protocol::SubagentState::Running
                        | tiechui_protocol::SubagentState::Waiting
                )
            )
        })
        .collect()
}

pub(super) fn has_active_subagent(core: &SessionProjection) -> bool {
    !active_view_subagent_ids(core).is_empty() || !active_runtime_subagent_ids(core).is_empty()
}

pub(super) fn has_pending_subagent_notifications(core: &SessionProjection) -> bool {
    core.extension_data(tiechui_protocol::SUBAGENTS_EVENT)
        .and_then(|data| {
            serde_json::from_value::<tiechui_protocol::SubagentsView>(data.clone()).ok()
        })
        .is_some_and(|view| view.pending_notifications > 0)
}

pub(super) fn build_read_tool_output_result(
    call_id: ItemId,
    output: Value,
    is_error: bool,
) -> ReadToolOutputResult {
    let total_bytes = serde_json::to_vec(&output).map_or(0, |bytes| bytes.len() as u64);
    ReadToolOutputResult {
        call_id,
        output,
        is_error,
        total_bytes,
    }
}

pub(super) fn build_read_image_result(
    item_id: ItemId,
    index: u32,
    mime_type: String,
    data: String,
) -> ReadImageResult {
    let (byte_len, width, height) = tiechui_tools::image::inspect_base64_image(&data);
    ReadImageResult {
        item_id,
        index,
        mime_type,
        data,
        byte_len,
        width,
        height,
    }
}

fn defer_event_payloads(event: &mut Event, opts: SnapshotOptions, cache: &mut PayloadCache) {
    match &mut event.event {
        EventKind::ThreadStarted { thread, .. } => {
            for turn in &mut thread.turns {
                for item in &mut turn.items {
                    defer_item_payload(item, opts, cache);
                }
            }
        }
        EventKind::TurnStarted { turn } | EventKind::TurnCompleted { turn } => {
            for item in &mut turn.items {
                defer_item_payload(item, opts, cache);
            }
        }
        EventKind::ItemStarted { item, .. } | EventKind::ItemCompleted { item, .. } => {
            defer_item_payload(item, opts, cache);
        }
        _ => {}
    }
}

fn defer_item_payload(item: &mut Item, opts: SnapshotOptions, cache: &mut PayloadCache) {
    match item {
        Item::Known(known) => defer_known_item(known, opts, cache),
        Item::Custom { kind, payload } if kind == SUBAGENT_ITEM_KIND => {
            if let Some(raw_nested) = payload.get("item").cloned()
                && let Ok(mut nested) = serde_json::from_value::<KnownItem>(raw_nested)
            {
                let before = nested.clone();
                defer_known_item(&mut nested, opts, cache);
                if nested != before
                    && let Ok(updated) = serde_json::to_value(nested)
                {
                    payload.insert("item".into(), updated);
                }
            }
        }
        Item::Custom { .. } => {}
    }
}

fn collect_uncached_user_images(
    id: &ItemId,
    content: &[InputContent],
    cache: &PayloadCache,
    batch: &mut DeferredPayloadBatch,
) {
    let mut image_idx = 0_u32;
    for part in content {
        if let InputContent::Image { data, .. } = part {
            if !cache.image_meta.contains_key(&(id.clone(), image_idx)) {
                batch.images.push((id.clone(), image_idx, data.clone()));
            }
            image_idx += 1;
        }
    }
}

fn collect_uncached_known_item(
    item: &KnownItem,
    opts: SnapshotOptions,
    cache: &PayloadCache,
    batch: &mut DeferredPayloadBatch,
) {
    match item {
        KnownItem::ToolResult {
            call_id,
            output,
            is_error,
            deferred,
            ..
        } if opts.defer_outputs
            && !*deferred
            && !cache.deferred_tool_outputs.contains_key(call_id) =>
        {
            batch
                .tool_outputs
                .push((call_id.clone(), output.clone(), *is_error));
        }
        KnownItem::UserMessage { id, content, .. } if opts.defer_images => {
            collect_uncached_user_images(id, content, cache, batch);
        }
        _ => {}
    }
}

fn defer_tool_result(
    call_id: &ItemId,
    output: &mut Value,
    is_error: bool,
    deferred: &mut bool,
    total_bytes: &mut Option<u64>,
    cache: &mut PayloadCache,
) {
    if let Some(entry) = cache.deferred_tool_outputs.get(call_id) {
        if let Some(cached) = entry {
            *output = cached.preview.clone();
            *deferred = true;
            *total_bytes = Some(cached.total_bytes);
        }
        return;
    }
    let serialized_len = serde_json::to_vec(&*output).map_or(0, |bytes| bytes.len());
    if serialized_len > DEFER_OUTPUT_THRESHOLD_BYTES {
        let preview = build_deferred_tool_output_preview(output, is_error, serialized_len);
        let total = serialized_len as u64;
        cache.deferred_tool_outputs.insert(
            call_id.clone(),
            Some(DeferredToolCacheEntry {
                preview: preview.clone(),
                total_bytes: total,
            }),
        );
        *output = preview;
        *deferred = true;
        *total_bytes = Some(total);
    } else {
        cache.deferred_tool_outputs.insert(call_id.clone(), None);
    }
}

fn defer_user_images(id: &ItemId, content: &mut [InputContent], cache: &mut PayloadCache) {
    let mut image_idx = 0_u32;
    for part in content.iter_mut() {
        if let InputContent::Image { mime_type, data } = part {
            let meta = cache
                .image_meta
                .entry((id.clone(), image_idx))
                .or_insert_with(|| {
                    let (byte_len, width, height) =
                        tiechui_tools::image::inspect_base64_image(data);
                    ImageMetaCacheEntry {
                        byte_len,
                        width,
                        height,
                    }
                });
            *part = InputContent::ImageRef {
                mime_type: mime_type.clone(),
                byte_len: meta.byte_len,
                width: meta.width,
                height: meta.height,
            };
            image_idx += 1;
        }
    }
}

fn defer_known_item(item: &mut KnownItem, opts: SnapshotOptions, cache: &mut PayloadCache) {
    match item {
        KnownItem::ToolResult {
            call_id,
            output,
            is_error,
            deferred,
            total_bytes,
            ..
        } if opts.defer_outputs && !*deferred => {
            defer_tool_result(call_id, output, *is_error, deferred, total_bytes, cache);
        }
        KnownItem::UserMessage { id, content, .. } if opts.defer_images => {
            defer_user_images(id, content, cache);
        }
        _ => {}
    }
}

fn visit_item(item: &Item, visit: &mut impl FnMut(&KnownItem)) {
    match item {
        Item::Known(known) => visit(known),
        Item::Custom { kind, payload } if kind == SUBAGENT_ITEM_KIND => {
            if let Some(raw_nested) = payload.get("item")
                && let Ok(nested) = serde_json::from_value::<KnownItem>(raw_nested.clone())
            {
                visit(&nested);
            }
        }
        Item::Custom { .. } => {}
    }
}

fn truncate_utf8_prefix(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

fn truncate_utf8_suffix(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut start = text.len() - max_bytes;
    while start < text.len() && !text.is_char_boundary(start) {
        start += 1;
    }
    &text[start..]
}

pub(super) fn extract_tool_output_text(output: &Value) -> String {
    if let Some(text) = output.as_str() {
        return text.to_owned();
    }
    if let Some(parts) = output.get("content").and_then(Value::as_array) {
        let mut texts = Vec::new();
        for part in parts {
            if let Some(text) = part.get("text").and_then(Value::as_str) {
                texts.push(text);
            }
        }
        if !texts.is_empty() {
            return texts.join("\n");
        }
    }
    serde_json::to_string(output).unwrap_or_default()
}

fn keep_compact_metadata(source: &Map<String, Value>) -> Option<Value> {
    let mut kept = Map::new();
    for key in [
        "exit_code",
        "exitCode",
        "wall_time_seconds",
        "truncated",
        "total_lines",
        "status",
        "path",
    ] {
        if let Some(val) = source.get(key) {
            let compact = match val {
                Value::Null | Value::Bool(_) | Value::Number(_) => true,
                Value::String(s) => s.len() <= 256,
                _ => false,
            };
            if compact {
                kept.insert(key.to_owned(), val.clone());
            }
        }
    }
    (!kept.is_empty()).then_some(Value::Object(kept))
}

fn build_deferred_tool_output_preview(output: &Value, is_error: bool, total_bytes: usize) -> Value {
    let raw_text = extract_tool_output_text(output);
    let preview = if raw_text.len() <= PREVIEW_HEAD_BYTES + PREVIEW_TAIL_BYTES {
        raw_text
    } else {
        let head = truncate_utf8_prefix(&raw_text, PREVIEW_HEAD_BYTES);
        let tail = truncate_utf8_suffix(&raw_text, PREVIEW_TAIL_BYTES);
        format!("{head}\n… (deferred output, {total_bytes} bytes total) …\n{tail}")
    };
    let mut map = Map::new();
    map.insert(
        "content".into(),
        json!([{ "kind": "text", "text": preview }]),
    );
    map.insert("is_error".into(), Value::Bool(is_error));
    if let Some(details) = output
        .get("details")
        .and_then(Value::as_object)
        .and_then(keep_compact_metadata)
    {
        map.insert("details".into(), details);
    }
    if let Some(structured) = output
        .get("structured_content")
        .and_then(Value::as_object)
        .and_then(keep_compact_metadata)
    {
        map.insert("structured_content".into(), structured);
    }
    Value::Object(map)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tiechui_protocol::{
        ApprovalId, ApprovalRequest, BTW_EVENT, BtwEvent, Item, ItemId, KnownItem, Thread,
        ThreadId, Turn, TurnId, TurnStatus,
    };

    fn event(kind: EventKind) -> Event {
        Event {
            submission_id: None,
            thread_id: ThreadId("t".into()),
            epoch: SessionEpoch(1),
            event: kind,
        }
    }

    fn turn(status: TurnStatus, items: Vec<Item>) -> Turn {
        Turn {
            id: TurnId("turn".into()),
            status,
            items,
            started_at: 1,
            ended_at: None,
            error: None,
            failure: None,
            model: None,
        }
    }

    fn text(id: &str, text: &str) -> Item {
        Item::Known(KnownItem::AssistantMessage {
            id: ItemId(id.into()),
            text: text.into(),
        })
    }

    fn delta(id: &str, delta: &str) -> EventKind {
        EventKind::ItemDelta {
            turn_id: TurnId("turn".into()),
            item_id: ItemId(id.into()),
            delta: delta.into(),
        }
    }

    #[test]
    fn snapshot_merges_text_replaces_progress_and_tracks_state() {
        let mut p = Projection::default();
        p.apply(&event(EventKind::ThreadStarted {
            thread: Thread {
                id: ThreadId("t".into()),
                epoch: SessionEpoch(1),
                turns: vec![],
            },
            replay: false,
        }));
        p.apply(&event(EventKind::QueueUpdated {
            paused: false,
            pause_reason: None,
            steering: vec![],
            follow_up: vec![],
        }));
        p.apply(&event(EventKind::TurnStarted {
            turn: turn(TurnStatus::InProgress, vec![]),
        }));
        p.apply(&event(EventKind::ItemStarted {
            turn_id: TurnId("turn".into()),
            item: text("a", ""),
        }));
        p.apply(&event(delta("a", "hel")));
        p.apply(&event(delta("a", "lo")));
        p.apply(&event(delta("r", "{\"n\":1}")));
        p.apply(&event(delta("r", "{\"n\":2}")));
        assert_eq!(p.state(), LiveState::Running);
        let snapshot = p.snapshot();
        assert_eq!(snapshot.len(), 6);
        assert!(
            matches!(&snapshot[4].event, EventKind::ItemDelta { delta, .. } if delta == "hello")
        );
        assert!(
            matches!(&snapshot[5].event, EventKind::ItemDelta { delta, .. } if delta == "{\"n\":2}")
        );

        p.apply(&event(EventKind::ItemCompleted {
            turn_id: TurnId("turn".into()),
            item: text("a", "hello"),
        }));
        assert_eq!(p.snapshot().len(), 5);
        p.apply(&event(EventKind::ApprovalRequested {
            turn_id: None,
            approval_id: ApprovalId("x".into()),
            request: ApprovalRequest::Information {
                title: "t".into(),
                text: "t".into(),
            },
        }));
        assert_eq!(p.state(), LiveState::Waiting);
        p.apply(&event(EventKind::ApprovalResolved {
            approval_id: ApprovalId("x".into()),
        }));
        p.apply(&event(EventKind::Error {
            message: "boom".into(),
        }));
        p.apply(&event(EventKind::TurnCompleted {
            turn: turn(TurnStatus::Failed, vec![text("a", "hello")]),
        }));
        let seq = p.apply(&event(EventKind::RetryAvailable { available: true }));
        assert_eq!((seq, p.state()), (14, LiveState::Failed));
        let snapshot = p.snapshot();
        assert_eq!(snapshot.len(), 4);
        assert!(
            matches!(&snapshot[0].event, EventKind::ThreadStarted { thread, .. } if thread.turns.len() == 1)
        );
        assert_eq!(
            serde_json::to_value(&snapshot[2].event).unwrap(),
            json!({"kind": "retry_available", "available": true})
        );
        assert!(matches!(&snapshot[3].event, EventKind::Error { message } if message == "boom"));
    }

    #[test]
    fn snapshot_session_carries_the_latest_usage() {
        use tiechui_protocol::{ModelInfo, ThinkingLevel, TokenUsage};

        let usage = |input| TokenUsage {
            input,
            output: input / 50,
            ..Default::default()
        };
        let mut p = Projection::default();
        p.apply(&event(EventKind::SessionUpdated {
            model: ModelInfo {
                provider: "fixture".into(),
                id: "model".into(),
                context_window: 200000,
                reasoning: false,
                runtime_options: None,
                thinking_levels: vec![ThinkingLevel::Off],
            },
            thinking: Some(ThinkingLevel::Off),
            runtime_options: None,
            context: None,
            total: TokenUsage::default(),
        }));
        for total in [100, 200] {
            p.apply(&event(EventKind::TokenUsageUpdated {
                turn_id: TurnId("turn".into()),
                last: usage(100),
                total: usage(total),
                turn_total: Some(usage(total)),
            }));
        }
        let snapshot = p.snapshot();
        assert!(matches!(
            &snapshot[..],
            [
                Event {
                    event: EventKind::TokenUsageUpdated {
                        turn_id,
                        last,
                        total: usage_total,
                        turn_total: Some(turn_total),
                    },
                    ..
                },
                Event {
                    event: EventKind::SessionUpdated { context: Some(context), total, .. },
                    ..
                },
            ] if turn_id == &TurnId("turn".into())
                && *last == usage(100)
                && *usage_total == usage(200)
                && *turn_total == usage(200)
                && *context == usage(100)
                && *total == usage(200)
        ));
    }

    fn user(id: &str, parts: &[&str]) -> Item {
        Item::Known(KnownItem::UserMessage {
            message_id: None,
            id: ItemId(id.into()),
            content: parts
                .iter()
                .map(|part| tiechui_protocol::InputContent::Text {
                    text: (*part).into(),
                })
                .collect(),
            client_id: None,
        })
    }

    #[test]
    fn initial_title_trigger_extracts_opening_prompt_and_locks_once() {
        let empty_thread = || Thread {
            id: ThreadId("t".into()),
            epoch: SessionEpoch(1),
            turns: vec![],
        };

        let mut fresh = Projection::default();
        assert_eq!(
            fresh.take_initial_title_trigger(&event(EventKind::ThreadStarted {
                thread: empty_thread(),
                replay: false,
            })),
            None
        );
        assert_eq!(
            fresh.take_initial_title_trigger(&event(EventKind::TurnCompleted {
                turn: turn(TurnStatus::Failed, vec![user("u0", &["failed"])]),
            })),
            None
        );
        assert_eq!(
            fresh.take_initial_title_trigger(&event(EventKind::TurnCompleted {
                turn: turn(
                    TurnStatus::Completed,
                    vec![
                        user("u1", &["首轮主问题", "补充上下文"]),
                        text("a1", "先检查配置"),
                        user("u2", &["中途 steer 提示"]),
                        text("a2", "已定位根因"),
                    ]
                ),
            })),
            Some((
                "首轮主问题\n补充上下文".into(),
                "先检查配置\n\n已定位根因".into()
            ))
        );
        assert_eq!(
            fresh.take_initial_title_trigger(&event(EventKind::TurnCompleted {
                turn: turn(TurnStatus::Completed, vec![user("u3", &["第二轮"])]),
            })),
            None
        );

        let mut blank_first = Projection::default();
        blank_first.take_initial_title_trigger(&event(EventKind::ThreadStarted {
            thread: empty_thread(),
            replay: false,
        }));
        assert_eq!(
            blank_first.take_initial_title_trigger(&event(EventKind::TurnCompleted {
                turn: turn(
                    TurnStatus::Completed,
                    vec![user("u1", &["   "]), user("u2", &["hook 注入提示"])]
                ),
            })),
            None
        );
        assert_eq!(
            blank_first.take_initial_title_trigger(&event(EventKind::TurnCompleted {
                turn: turn(TurnStatus::Completed, vec![user("u3", &["第二轮"])]),
            })),
            None
        );

        let mut replayed = Projection::default();
        assert_eq!(
            replayed.take_initial_title_trigger(&event(EventKind::ThreadStarted {
                thread: empty_thread(),
                replay: true,
            })),
            None
        );
        assert_eq!(
            replayed.take_initial_title_trigger(&event(EventKind::ThreadStarted {
                thread: empty_thread(),
                replay: false,
            })),
            None
        );
        assert_eq!(
            replayed.take_initial_title_trigger(&event(EventKind::TurnCompleted {
                turn: turn(TurnStatus::Completed, vec![user("u1", &["不生成"])]),
            })),
            None
        );

        let mut resumed = Projection::default();
        assert_eq!(
            resumed.take_initial_title_trigger(&event(EventKind::ThreadStarted {
                thread: Thread {
                    turns: vec![turn(TurnStatus::Completed, vec![])],
                    ..empty_thread()
                },
                replay: false,
            })),
            None
        );
        assert_eq!(
            resumed.take_initial_title_trigger(&event(EventKind::TurnCompleted {
                turn: turn(TurnStatus::Completed, vec![user("u2", &["恢复会话"])]),
            })),
            None
        );
    }

    #[test]
    fn btw_projection_tracks_busy_preserves_view_and_scopes_side_approvals() {
        use tiechui_protocol::{ModelInfo, ThinkingLevel, TokenUsage};

        let side_view = |busy: bool| BtwView {
            id: "side-7".into(),
            model: ModelInfo {
                provider: "alpha".into(),
                id: "main".into(),
                context_window: 128000,
                reasoning: false,
                runtime_options: None,
                thinking_levels: vec![ThinkingLevel::Off],
            },
            thinking: ThinkingLevel::Off,
            messages: vec![],
            busy,
            context: None,
            total: TokenUsage::default(),
            notice: None,
        };

        let mut p = Projection::default();
        p.apply(&event(EventKind::ThreadStarted {
            thread: Thread {
                id: ThreadId("t".into()),
                epoch: SessionEpoch(1),
                turns: vec![],
            },
            replay: false,
        }));
        assert!(!p.busy());

        p.apply(&event(EventKind::Extension {
            name: BTW_EVENT.into(),
            data: serde_json::to_value(BtwEvent::Update {
                view: side_view(true),
                open: true,
            })
            .unwrap(),
        }));
        assert!(p.busy());
        assert_eq!(p.state(), LiveState::Idle);
        assert_eq!(p.btw_view().unwrap().id, "side-7");

        p.apply(&event(EventKind::Extension {
            name: BTW_EVENT.into(),
            data: serde_json::to_value(BtwEvent::Models {
                models: vec![],
                current: None,
            })
            .unwrap(),
        }));
        assert_eq!(p.btw_view().unwrap().id, "side-7");

        let side_perm = event(EventKind::ApprovalRequested {
            turn_id: Some(TurnId("side-7".into())),
            approval_id: ApprovalId("a-side".into()),
            request: ApprovalRequest::Permission {
                actor: None,
                call_id: "command-side-7-call_w1".into(),
                tool: "write".into(),
                arguments: json!({}),
                surface: "write".into(),
                values: vec![],
                matched_pattern: None,
                origin: "direct".into(),
                session_patterns: vec![],
                preview: None,
                reason: None,
            },
        });
        p.apply(&side_perm);
        assert_eq!(
            p.pending_approval_turn(&ApprovalId("a-side".into())),
            Some(Some(&TurnId("side-7".into())))
        );
        assert_eq!(p.state(), LiveState::Idle);
        assert!(p.busy());

        p.apply(&event(EventKind::TurnStarted {
            turn: turn(TurnStatus::InProgress, vec![]),
        }));
        assert_eq!(p.state(), LiveState::Running);
        p.apply(&event(EventKind::TurnCompleted {
            turn: turn(TurnStatus::Completed, vec![]),
        }));
        p.apply(&event(EventKind::ApprovalResolved {
            approval_id: ApprovalId("a-side".into()),
        }));
        p.apply(&event(EventKind::Extension {
            name: BTW_EVENT.into(),
            data: serde_json::to_value(BtwEvent::Update {
                view: side_view(false),
                open: false,
            })
            .unwrap(),
        }));
        assert!(!p.busy());

        p.apply(&event(EventKind::Extension {
            name: BTW_EVENT.into(),
            data: serde_json::to_value(BtwEvent::Closed).unwrap(),
        }));
        assert!(p.btw_view().is_none());
    }

    #[test]
    fn snapshot_preserves_distinct_error_per_failed_turn() {
        let mut p = Projection::default();
        p.apply(&event(EventKind::ThreadStarted {
            thread: Thread {
                id: ThreadId("t".into()),
                epoch: SessionEpoch(1),
                turns: vec![],
            },
            replay: false,
        }));
        for (id, message) in [("t1", "first failure"), ("t2", "second failure")] {
            p.apply(&event(EventKind::TurnStarted {
                turn: Turn {
                    id: TurnId(id.into()),
                    status: TurnStatus::InProgress,
                    items: vec![],
                    started_at: 1,
                    ended_at: None,
                    error: None,
                    failure: None,
                    model: None,
                },
            }));
            p.apply(&event(EventKind::Error {
                message: message.into(),
            }));
            p.apply(&event(EventKind::TurnCompleted {
                turn: Turn {
                    id: TurnId(id.into()),
                    status: TurnStatus::Failed,
                    items: vec![],
                    started_at: 1,
                    ended_at: Some(2),
                    error: Some(message.into()),
                    failure: None,
                    model: None,
                },
            }));
        }
        let snapshot = p.snapshot();
        let EventKind::ThreadStarted { thread, .. } = &snapshot[0].event else {
            panic!("expected ThreadStarted first: {snapshot:?}");
        };
        assert_eq!(
            thread
                .turns
                .iter()
                .map(|t| (t.id.0.as_str(), t.status, t.error.as_deref()))
                .collect::<Vec<_>>(),
            vec![
                ("t1", TurnStatus::Failed, Some("first failure")),
                ("t2", TurnStatus::Failed, Some("second failure")),
            ]
        );
    }

    #[test]
    fn snapshot_replays_per_turn_usage_in_order_handles_active_turn_and_resets_on_thread_started() {
        use tiechui_protocol::{ModelInfo, ThinkingLevel, TokenUsage};

        let usage = |input, output| TokenUsage {
            input,
            output,
            ..Default::default()
        };
        let make_turn = |id: &str, status: TurnStatus| Turn {
            id: TurnId(id.into()),
            status,
            items: vec![],
            started_at: 1,
            ended_at: (status != TurnStatus::InProgress).then_some(2),
            error: None,
            failure: None,
            model: None,
        };
        let model = ModelInfo {
            provider: "fixture".into(),
            id: "model".into(),
            context_window: 200000,
            reasoning: false,
            runtime_options: None,
            thinking_levels: vec![ThinkingLevel::Off],
        };

        let mut p = Projection::default();
        p.apply(&event(EventKind::ThreadStarted {
            thread: Thread {
                id: ThreadId("t".into()),
                epoch: SessionEpoch(1),
                turns: vec![],
            },
            replay: false,
        }));
        p.apply(&event(EventKind::SessionUpdated {
            model: model.clone(),
            thinking: Some(ThinkingLevel::Off),
            runtime_options: None,
            context: None,
            total: TokenUsage::default(),
        }));

        p.apply(&event(EventKind::TurnStarted {
            turn: make_turn("t1", TurnStatus::InProgress),
        }));
        p.apply(&event(EventKind::TokenUsageUpdated {
            turn_id: TurnId("t1".into()),
            last: usage(100, 10),
            total: usage(100, 10),
            turn_total: Some(usage(100, 10)),
        }));
        p.apply(&event(EventKind::TokenUsageUpdated {
            turn_id: TurnId("t1".into()),
            last: usage(200, 20),
            total: usage(300, 30),
            turn_total: Some(usage(300, 30)),
        }));
        p.apply(&event(EventKind::TurnCompleted {
            turn: make_turn("t1", TurnStatus::Completed),
        }));

        p.apply(&event(EventKind::TurnStarted {
            turn: make_turn("t2", TurnStatus::InProgress),
        }));
        p.apply(&event(EventKind::TokenUsageUpdated {
            turn_id: TurnId("t2".into()),
            last: usage(400, 40),
            total: usage(700, 70),
            turn_total: Some(usage(400, 40)),
        }));
        p.apply(&event(EventKind::TurnCompleted {
            turn: make_turn("t2", TurnStatus::Completed),
        }));

        p.apply(&event(EventKind::TurnStarted {
            turn: make_turn("t3", TurnStatus::InProgress),
        }));
        p.apply(&event(EventKind::TokenUsageUpdated {
            turn_id: TurnId("t3".into()),
            last: usage(500, 50),
            total: usage(1200, 120),
            turn_total: Some(usage(500, 50)),
        }));

        let mid = p.snapshot();
        let kinds: Vec<_> = mid
            .iter()
            .map(|e| match &e.event {
                EventKind::ThreadStarted { .. } => "thread".to_owned(),
                EventKind::TokenUsageUpdated {
                    turn_id,
                    last,
                    total,
                    ..
                } => format!("usage:{}:{}:{}", turn_id.0, last.input, total.input),
                EventKind::SessionUpdated { context, total, .. } => {
                    format!("session:{}:{}", context.map_or(0, |u| u.input), total.input)
                }
                EventKind::TurnStarted { turn } => format!("start:{}", turn.id.0),
                other => format!("{other:?}"),
            })
            .collect();
        assert_eq!(
            kinds,
            vec![
                "thread",
                "usage:t1:200:300",
                "usage:t2:400:700",
                "session:400:700",
                "start:t3",
                "usage:t3:500:1200",
            ]
        );

        p.apply(&event(EventKind::TurnCompleted {
            turn: make_turn("t3", TurnStatus::Completed),
        }));
        let after = p.snapshot();
        let after_kinds: Vec<_> = after
            .iter()
            .map(|e| match &e.event {
                EventKind::ThreadStarted { .. } => "thread".to_owned(),
                EventKind::TokenUsageUpdated {
                    turn_id,
                    last,
                    total,
                    ..
                } => format!("usage:{}:{}:{}", turn_id.0, last.input, total.input),
                EventKind::SessionUpdated { context, total, .. } => {
                    format!("session:{}:{}", context.map_or(0, |u| u.input), total.input)
                }
                other => format!("{other:?}"),
            })
            .collect();
        assert_eq!(
            after_kinds,
            vec![
                "thread",
                "usage:t1:200:300",
                "usage:t2:400:700",
                "usage:t3:500:1200",
                "session:500:1200",
            ]
        );

        p.apply(&event(EventKind::ThreadStarted {
            thread: Thread {
                id: ThreadId("t".into()),
                epoch: SessionEpoch(2),
                turns: vec![],
            },
            replay: true,
        }));
        assert!(
            !p.snapshot()
                .iter()
                .any(|e| matches!(e.event, EventKind::TokenUsageUpdated { .. }))
        );
    }

    #[test]
    fn snapshot_preserves_compaction_none_context_after_compaction_usage() {
        use tiechui_protocol::{ModelInfo, ThinkingLevel, TokenUsage};

        let usage = |input| TokenUsage {
            input,
            ..Default::default()
        };
        let make_turn = |id: &str, status: TurnStatus| Turn {
            id: TurnId(id.into()),
            status,
            items: vec![],
            started_at: 1,
            ended_at: (status != TurnStatus::InProgress).then_some(2),
            error: None,
            failure: None,
            model: None,
        };
        let model = ModelInfo {
            provider: "fixture".into(),
            id: "model".into(),
            context_window: 200000,
            reasoning: false,
            runtime_options: None,
            thinking_levels: vec![ThinkingLevel::Off],
        };

        let mut p = Projection::default();
        p.apply(&event(EventKind::ThreadStarted {
            thread: Thread {
                id: ThreadId("t".into()),
                epoch: SessionEpoch(1),
                turns: vec![],
            },
            replay: false,
        }));
        p.apply(&event(EventKind::SessionUpdated {
            model: model.clone(),
            thinking: Some(ThinkingLevel::Off),
            runtime_options: None,
            context: None,
            total: TokenUsage::default(),
        }));
        p.apply(&event(EventKind::TurnStarted {
            turn: make_turn("t1", TurnStatus::InProgress),
        }));
        p.apply(&event(EventKind::TokenUsageUpdated {
            turn_id: TurnId("t1".into()),
            last: usage(100),
            total: usage(100),
            turn_total: Some(usage(100)),
        }));
        p.apply(&event(EventKind::TurnCompleted {
            turn: make_turn("t1", TurnStatus::Completed),
        }));
        p.apply(&event(EventKind::TurnStarted {
            turn: make_turn("cmp", TurnStatus::InProgress),
        }));
        p.apply(&event(EventKind::TokenUsageUpdated {
            turn_id: TurnId("cmp".into()),
            last: usage(50),
            total: usage(150),
            turn_total: Some(usage(50)),
        }));
        p.apply(&event(EventKind::SessionUpdated {
            model,
            thinking: Some(ThinkingLevel::Off),
            runtime_options: None,
            context: None,
            total: usage(150),
        }));
        p.apply(&event(EventKind::TurnCompleted {
            turn: make_turn("cmp", TurnStatus::Completed),
        }));

        let snap = p.snapshot();
        let session = snap
            .iter()
            .find_map(|e| match &e.event {
                EventKind::SessionUpdated { context, total, .. } => Some((*context, *total)),
                _ => None,
            })
            .unwrap();
        assert_eq!(session, (None, usage(150)));
    }

    #[test]
    fn session_resume_delta_boundaries_and_invalidation() {
        let mut p = Projection::with_resume_identity("boot1".into(), 7);
        let t0 = Instant::now();
        let token1 = p.resume_token();
        assert_eq!(token1, "s:boot1:7:1");

        let (seq1, _) = p.apply_with_replay(
            &event(EventKind::ThreadStarted {
                thread: Thread {
                    id: ThreadId("t".into()),
                    epoch: SessionEpoch(1),
                    turns: vec![],
                },
                replay: false,
            }),
            t0,
        );
        let (seq2, _) = p.apply_with_replay(&event(delta("a", "one")), t0);
        let (seq3, _) = p.apply_with_replay(&event(delta("a", "two")), t0);
        assert_eq!((seq1, seq2, seq3), (1, 2, 3));

        // Zero-delta when client is already at current seq.
        assert_eq!(p.delta_since(&token1, 3, t0), Some((3, vec![])));
        // Exact contiguous slice after seq 1 returns events 2 and 3.
        let (seq, evs) = p.delta_since(&token1, 1, t0).unwrap();
        assert_eq!((seq, evs.len()), (3, 2));
        let parsed: Vec<Event> = evs
            .iter()
            .map(|raw| serde_json::from_str(raw).unwrap())
            .collect();
        assert!(matches!(&parsed[0].event, EventKind::ItemDelta { delta, .. } if delta == "one"));
        assert!(matches!(&parsed[1].event, EventKind::ItemDelta { delta, .. } if delta == "two"));

        // Wrong token or ahead seq falls back to full.
        assert!(p.delta_since("s:other:7:1", 1, t0).is_none());
        assert!(p.delta_since(&token1, 4, t0).is_none());

        // rebuild_from rotates generation and invalidates prior cursor.
        let (rebuilt_seq, _) = p.rebuild_from(SessionProjection::default());
        assert_eq!(rebuilt_seq, 4);
        let token2 = p.resume_token();
        assert_eq!(token2, "s:boot1:7:2");
        assert!(p.delta_since(&token1, 3, t0).is_none());
        assert!(p.delta_since(&token2, 3, t0).is_none());
        assert_eq!(p.delta_since(&token2, 4, t0), Some((4, vec![])));
    }

    #[test]
    fn session_resume_replay_caps_bytes_and_age() {
        let mut p = Projection::with_resume_identity("boot2".into(), 1);
        p.set_replay_limits_for_test(400, Duration::from_secs(10));
        let token = p.resume_token();
        let t0 = Instant::now();

        let (s1, j1) = p.apply_with_replay(&event(delta("a", "1111111111")), t0);
        let (s2, _) = p.apply_with_replay(&event(delta("a", "2222222222")), t0);
        assert!(p.replay.retained_bytes() <= 400);
        assert!(p.delta_since(&token, s1, t0).is_some());

        // Push more events until byte cap evicts earlier ones.
        let mut last = s2;
        for i in 0..8 {
            let (s, _) =
                p.apply_with_replay(&event(delta("a", &format!("chunk-{i:04}-payload"))), t0);
            last = s;
            assert!(p.replay.retained_bytes() <= 400);
        }
        assert!(p.delta_since(&token, s1, t0).is_none());
        assert!(p.delta_since(&token, last - 1, t0).is_some());

        // Oversized single event clears buffer and advances base_seq.
        let big = "x".repeat(450);
        let (s_big, _) = p.apply_with_replay(&event(delta("a", &big)), t0);
        assert_eq!(p.replay.retained_bytes(), 0);
        assert!(p.delta_since(&token, last, t0).is_none());
        assert_eq!(p.delta_since(&token, s_big, t0), Some((s_big, vec![])));

        // Age cap expires buffered events and releases bytes.
        let (s_fresh, _) = p.apply_with_replay(&event(delta("a", "fresh")), t0);
        assert!(p.replay.retained_bytes() >= j1.len() / 2);
        let expired_at = t0 + Duration::from_secs(11);
        assert!(p.delta_since(&token, s_big, expired_at).is_none());
        assert_eq!(p.replay.retained_bytes(), 0);
        // Client already at `s_fresh` still gets zero-delta even after expiry.
        assert_eq!(
            p.delta_since(&token, s_fresh, expired_at),
            Some((s_fresh, vec![]))
        );
    }

    #[test]
    fn deferred_snapshot_prunes_large_tool_outputs_and_images_and_reads_them_back() {
        // Minimal valid 2x3 PNG header (IHDR width=2, height=3)
        let png_bytes: Vec<u8> = vec![
            0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, b'I', b'H',
            b'D', b'R', 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x03, 0x08, 0x02, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00,
        ];
        use base64::Engine;
        let png_b64 = base64::engine::general_purpose::STANDARD.encode(&png_bytes);
        let big_text = format!(
            "HEAD_MARKER_{}_TAIL_MARKER",
            "中".repeat(DEFER_OUTPUT_THRESHOLD_BYTES)
        );
        let big_output = json!({
            "content": [{ "kind": "text", "text": big_text }],
            "is_error": false,
            "details": { "exit_code": 0, "wall_time_seconds": 1.25 }
        });
        let small_output = json!({
            "content": [{ "kind": "text", "text": "small ok" }],
            "is_error": false
        });

        let mut p = Projection::default();
        assert_eq!(p.items_revision, 0);
        p.apply(&event(EventKind::ThreadStarted {
            thread: Thread {
                id: ThreadId("t".into()),
                epoch: SessionEpoch(1),
                turns: vec![turn(
                    TurnStatus::Completed,
                    vec![
                        Item::Known(KnownItem::UserMessage {
                            message_id: None,
                            id: ItemId("u-img".into()),
                            content: vec![
                                InputContent::Text {
                                    text: "look".into(),
                                },
                                InputContent::Image {
                                    mime_type: "image/png".into(),
                                    data: png_b64.clone(),
                                },
                            ],
                            client_id: None,
                        }),
                        Item::Known(KnownItem::ToolResult {
                            id: ItemId("r-small".into()),
                            call_id: ItemId("c-small".into()),
                            output: small_output.clone(),
                            is_error: false,
                            deferred: false,
                            total_bytes: None,
                        }),
                        Item::Known(KnownItem::ToolResult {
                            id: ItemId("r-big".into()),
                            call_id: ItemId("c-big".into()),
                            output: big_output.clone(),
                            is_error: false,
                            deferred: false,
                            total_bytes: None,
                        }),
                    ],
                )],
            },
            replay: false,
        }));
        assert!(p.items_revision >= 1);

        // Default options preserve full inline payload.
        let full_events = p.snapshot_with_options(SnapshotOptions::default());
        let full_json = serde_json::to_vec(&full_events).unwrap();

        // Deferred options prune >16 KiB tool output and replace image with ImageRef.
        let deferred_events = p.snapshot_with_options(SnapshotOptions {
            defer_outputs: true,
            defer_images: true,
        });
        let deferred_json = serde_json::to_vec(&deferred_events).unwrap();
        assert!(
            deferred_json.len() * 4 < full_json.len(),
            "expected large reduction: full={} deferred={}",
            full_json.len(),
            deferred_json.len()
        );

        let EventKind::ThreadStarted { thread, .. } = &deferred_events[0].event else {
            panic!("expected ThreadStarted");
        };
        let items = &thread.turns[0].items;
        let Item::Known(KnownItem::UserMessage { content, .. }) = &items[0] else {
            panic!("expected UserMessage");
        };
        assert_eq!(
            content[1],
            InputContent::ImageRef {
                mime_type: "image/png".into(),
                byte_len: png_bytes.len() as u64,
                width: Some(2),
                height: Some(3),
            }
        );

        let Item::Known(KnownItem::ToolResult {
            deferred: small_def,
            total_bytes: small_bytes,
            output: small_out,
            ..
        }) = &items[1]
        else {
            panic!("expected small ToolResult");
        };
        assert!(!small_def);
        assert_eq!(*small_bytes, None);
        assert_eq!(small_out, &small_output);

        let Item::Known(KnownItem::ToolResult {
            deferred: big_def,
            total_bytes: big_bytes,
            output: big_preview,
            ..
        }) = &items[2]
        else {
            panic!("expected big ToolResult");
        };
        assert!(*big_def);
        assert!(big_bytes.unwrap() as usize > DEFER_OUTPUT_THRESHOLD_BYTES);
        let preview_text = big_preview["content"][0]["text"].as_str().unwrap();
        assert!(preview_text.starts_with("HEAD_MARKER_"), "{preview_text}");
        assert!(preview_text.ends_with("_TAIL_MARKER"), "{preview_text}");
        assert_eq!(big_preview["details"]["exit_code"], 0);
        assert_eq!(big_preview["details"]["wall_time_seconds"], 1.25);

        // On-demand reads restore exact full payloads.
        let read_out = p.read_tool_output(&ItemId("c-big".into())).unwrap();
        assert_eq!(read_out.output, big_output);
        assert_eq!(read_out.total_bytes, big_bytes.unwrap());
        assert!(!read_out.is_error);

        let read_img = p.read_image(&ItemId("u-img".into()), 0).unwrap();
        assert_eq!(read_img.mime_type, "image/png");
        assert_eq!(read_img.data, png_b64);
        assert_eq!(read_img.byte_len, png_bytes.len() as u64);
        assert_eq!(read_img.width, Some(2));
        assert_eq!(read_img.height, Some(3));
        assert!(p.read_image(&ItemId("u-img".into()), 1).is_none());
        assert!(p.read_tool_output(&ItemId("missing".into())).is_none());

        // Pre-warming deferred payloads off-lock produces the exact same deferred snapshot
        // and empties subsequent uncached batches.
        let mut prewarmed = Projection::default();
        prewarmed.apply(&full_events[0]);
        let batch = prewarmed.collect_uncached_deferred_payloads(SnapshotOptions {
            defer_outputs: true,
            defer_images: true,
        });
        assert!(!batch.is_empty());
        let computed = batch.compute();
        prewarmed.install_deferred_payloads(computed);
        assert!(
            prewarmed
                .collect_uncached_deferred_payloads(SnapshotOptions {
                    defer_outputs: true,
                    defer_images: true,
                })
                .is_empty()
        );
        let prewarmed_events = prewarmed.snapshot_with_options(SnapshotOptions {
            defer_outputs: true,
            defer_images: true,
        });
        assert_eq!(deferred_events, prewarmed_events);
    }
}
