use std::collections::hash_map::DefaultHasher;
use std::collections::{HashSet, VecDeque};
use std::hash::Hasher;
use std::io::Write;
use std::sync::Arc;

use tiechui_model::{Message, Role, StopReason, ToolSpec, Usage};
use tiechui_plugin_api::RequestProjection;
use tiechui_providers::estimate;
use tiechui_session::{Entry, EntryKind, ModelRef, SessionStore};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct UsageAnchorMeta {
    pub prefix: u64,
    pub tail_tokens: u64,
    pub durable_len: usize,
    pub durable_hash: u64,
}

pub(super) struct AnchorContext<'a> {
    pub store: &'a SessionStore,
    pub excluded: &'a HashSet<String>,
    pub model: &'a ModelRef,
    pub prefix: u64,
    pub projected: bool,
    pub durable_messages: &'a [Message],
    pub ephemeral_tail: &'a [Message],
    pub usage_prefixes: &'a VecDeque<(String, UsageAnchorMeta)>,
    pub projections: &'a [Arc<dyn RequestProjection>],
}

struct HashWriter(DefaultHasher);
impl Write for HashWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.write(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

pub(super) fn messages_hash(messages: &[Message]) -> u64 {
    let mut writer = HashWriter(DefaultHasher::new());
    for message in messages {
        let _ = serde_json::to_writer(&mut writer, message);
    }
    writer.0.finish()
}

pub(super) fn input(
    ctx: &AnchorContext<'_>,
    messages: &[Message],
    tools: &[ToolSpec],
) -> Result<u64, String> {
    Ok(anchored(ctx)?.unwrap_or_else(|| estimate::input(messages, tools)))
}

fn is_fold_entry(
    projections: &[Arc<dyn RequestProjection>],
    kind: &str,
    data: &serde_json::Value,
) -> bool {
    projections
        .iter()
        .any(|projection| projection.fold(kind, data).is_some())
}

fn anchor_matches(
    ctx: &AnchorContext<'_>,
    usage_id: Option<&str>,
    model: Option<&ModelRef>,
) -> Option<UsageAnchorMeta> {
    if model != Some(ctx.model) {
        return None;
    }
    let Some(meta) = usage_id.and_then(|id| {
        ctx.usage_prefixes
            .iter()
            .find(|(key, _)| key == id)
            .map(|(_, meta)| *meta)
    }) else {
        return (!ctx.projected).then(UsageAnchorMeta::default);
    };
    if meta.prefix != ctx.prefix || ctx.durable_messages.len() < meta.durable_len {
        return None;
    }
    let durable_matches =
        messages_hash(&ctx.durable_messages[..meta.durable_len]) == meta.durable_hash;
    durable_matches.then_some(meta)
}

#[allow(clippy::too_many_arguments)]
fn update_message_anchor(
    ctx: &AnchorContext<'_>,
    index: usize,
    entry: &Entry,
    message: &Message,
    stop_reason: Option<StopReason>,
    usage: Option<Usage>,
    model: Option<&ModelRef>,
    pending: &mut Option<(String, Usage, Option<ModelRef>)>,
    anchor: &mut Option<(usize, Usage, UsageAnchorMeta)>,
) {
    if message.role == Role::System {
        *anchor = None;
        *pending = None;
        return;
    }
    let pending_entry = pending.take();
    if message.role != Role::Assistant
        || ctx.excluded.contains(&entry.id)
        || matches!(stop_reason, Some(StopReason::Error | StopReason::Cancelled))
    {
        return;
    }
    let effective_usage = usage
        .or_else(|| pending_entry.as_ref().map(|(_, u, _)| *u))
        .unwrap_or_default();
    if effective_usage == Usage::default() {
        return;
    }
    let effective_model = model.or_else(|| pending_entry.as_ref().and_then(|(_, _, m)| m.as_ref()));
    let usage_id = pending_entry.as_ref().map(|(id, _, _)| id.as_str());
    *anchor =
        anchor_matches(ctx, usage_id, effective_model).map(|meta| (index, effective_usage, meta));
}

fn trailing_messages<'a>(
    path: &'a [&'a Entry],
    excluded: &'a HashSet<String>,
) -> impl Iterator<Item = &'a Message> {
    path.iter().filter_map(move |entry| match &entry.kind {
        EntryKind::Message {
            message,
            stop_reason,
            ..
        } if !excluded.contains(&entry.id)
            && !matches!(stop_reason, Some(StopReason::Error | StopReason::Cancelled)) =>
        {
            Some(message)
        }
        _ => None,
    })
}

fn is_anchor_reset(ctx: &AnchorContext<'_>, entry: &Entry) -> bool {
    match &entry.kind {
        EntryKind::Compaction { .. } => true,
        EntryKind::ModelChange { model } => model != ctx.model,
        EntryKind::Custom { kind, data } => is_fold_entry(ctx.projections, kind, data),
        _ => false,
    }
}

/// The latest valid usage plus estimated trailing and ephemeral messages; `None` when unanchored or invalidated.
pub(super) fn anchored(ctx: &AnchorContext<'_>) -> Result<Option<u64>, String> {
    let path = ctx
        .store
        .path_to_root(ctx.store.current_leaf().unwrap_or(&ctx.store.header().id))
        .map_err(|error| error.to_string())?;
    let mut pending = None;
    let mut anchor = None;
    for (index, entry) in path.iter().enumerate() {
        if is_anchor_reset(ctx, entry) {
            anchor = None;
            pending = None;
            continue;
        }
        match &entry.kind {
            EntryKind::Usage {
                usage,
                model,
                request_id,
            } => {
                let id = request_id.as_deref().unwrap_or(&entry.id).to_owned();
                pending = Some((id, *usage, model.clone()));
            }
            EntryKind::Message {
                message,
                stop_reason,
                usage,
                model,
                ..
            } => update_message_anchor(
                ctx,
                index,
                entry,
                message,
                *stop_reason,
                *usage,
                model.as_ref(),
                &mut pending,
                &mut anchor,
            ),
            _ => {}
        }
    }
    let Some((index, usage, meta)) = anchor else {
        return Ok(None);
    };
    let base = usage
        .input
        .saturating_add(usage.output)
        .saturating_add(usage.cache_read)
        .saturating_add(usage.cache_write)
        .saturating_sub(meta.tail_tokens);
    let tail = estimate::messages(ctx.ephemeral_tail);
    let trailing = estimate::messages(trailing_messages(&path[index + 1..], ctx.excluded));
    Ok(Some(base.saturating_add(tail).saturating_add(trailing)))
}
