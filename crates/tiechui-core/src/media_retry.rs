use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::sync::{Arc, Mutex, OnceLock};

use sha2::{Digest, Sha256};
use tiechui_model::{Content, Message, Role};
use tiechui_providers::{ErrorKind, ProviderError};
use tiechui_session::ModelRef;

pub(crate) const MAX_MEDIA_FALLBACK_STAGES: u8 = 3;
const DEFAULT_CACHE_CAPACITY: usize = 256;
const MAX_COUNT_LIMIT_ENTRIES: usize = 64;
const MAX_REASON_CHARS: usize = 160;
const MAX_PLAUSIBLE_IMAGE_LIMIT: usize = 10_000;

const PATH_ARG_KEYS: &[&str] = &["path", "file_path", "filePath", "image_path", "imagePath"];
const ERROR_TOOL_IMAGE_PREFIX: &str = "Images from the error result of tool call ";

const EXCLUDED_NON_MEDIA_PATTERNS: &[&str] = &[
    "prompt is too long",
    "prompt too long",
    "context window",
    "context length",
    "maximum context",
    "tool schema",
    "invalid_tool",
    "invalid schema",
    "function.parameters",
    "input_schema",
    "response_format",
    "json_schema",
    "structured output",
    "tool_choice",
    "max_tokens",
    "temperature",
];

const NON_MEDIA_PARAM_PREFIXES: &[&str] = &[
    "response_format",
    "json_schema",
    "tools",
    "tool_choice",
    "functions",
    "function_call",
    "temperature",
    "top_p",
    "max_tokens",
    "max_completion_tokens",
    "model",
    "metadata",
    "reasoning",
    "thinking",
    "system",
    "stop",
];

const STRUCTURED_COUNT_LIMIT_CODES: &[&str] = &[
    "image_count_limit_exceeded",
    "too_many_images",
    "image_limit_exceeded",
    "max_images_exceeded",
];

const STRUCTURED_CONTENT_REJECTION_CODES: &[&str] = &[
    "invalid_image",
    "invalid_image_format",
    "invalid_image_url",
    "invalid_image_mode",
    "image_parse_error",
    "unsupported_image",
    "image_too_large",
    "invalid_base64",
];

const IMAGE_COUNT_LIMIT_PHRASES: &[&str] = &[
    "too many images",
    "imagecountlimitexceeded",
    "image_count_limit",
    "maximum number of images",
    "max number of images",
    "maximum images",
    "max images",
    "image limit exceeded",
    "image_limit_exceeded",
];

const COUNT_LIMIT_COMPARATORS: &[&str] = &[
    "exceed",
    "limit",
    "maximum",
    "max",
    "more than",
    "larger than",
    "too many",
];

const COUNT_LIMIT_ANCHORS: &[&str] = &[
    "larger than the limit:",
    "larger than the limit",
    "at most ",
    "maximum of ",
    "max of ",
    "up to ",
    "limit of ",
    "limit is ",
    "limit:",
    "maximum allowed",
    "max allowed",
    "per request is ",
    "per request:",
    "images is ",
    "images:",
    "maximum ",
    "max ",
];

const IMAGE_CONTENT_PHRASES: &[&str] = &[
    "invalid image",
    "invalid_image",
    "image_parse_error",
    "could not process image",
    "unable to process image",
    "cannot process image",
    "failed to process image",
    "unable to process input image",
    "could not process input image",
    "could not decode image",
    "unable to decode image",
    "cannot decode image",
    "failed to decode image",
    "image decode",
    "decode image",
    "decoding image",
    "unsupported image",
    "unsupported_image",
    "corrupt image",
    "corrupted image",
    "malformed image",
    "broken image",
    "damaged image",
    "unreadable image",
    "bad image",
    "image_too_large",
    "image too large",
    "image is too large",
    "image is too small",
    "image exceeds",
    "image dimensions",
    "image size must be",
    "image does not match",
    "image is not valid",
    "does not support image",
    "do not support image",
    "not support image",
    "images are not supported",
    "image input not supported",
    "image input is not supported",
    "image_url is not supported",
    "image_url not supported",
    "invalid params, 410 (2013)",
    "invalid param, 410 (2013)",
    "invalid params, 400 (2013)",
    "invalid param, 400 (2013)",
];

const IMAGE_URL_PHRASES: &[&str] = &[
    "invalid image_url",
    "invalid_image_url",
    "invalid \"image_url\"",
    "invalid 'image_url'",
    "invalid `image_url`",
    "invalid base64 image_url",
    "image_url is invalid",
    "image_url invalid",
    "unsupported image_url",
    "malformed image_url",
    "corrupt image_url",
    "could not download image_url",
    "failed to download image_url",
    "unable to download image_url",
    "could not decode image_url",
    "failed to decode image_url",
    "unable to decode image_url",
    "image_url must be",
];

const IMAGE_FORMAT_FAILURE_TERMS: &[&str] = &[
    "not allowed",
    "not supported",
    "unsupported",
    "invalid",
    "unknown",
];

const IMAGE_SIZE_FAILURE_TERMS: &[&str] = &[
    "exceed",
    "too large",
    "greater than",
    "cannot exceed",
    "limit",
    "max",
    "below",
];

const IMAGE_GENERAL_FAILURE_TERMS: &[&str] = &[
    "invalid base64",
    "invalid_base64",
    "aspect ratio",
    "media type",
    "corrupt",
    "malformed",
    "could not download",
    "failed to download",
];

#[derive(Debug, Clone, PartialEq, Eq)]
enum MediaRejection {
    Content {
        reason: String,
        normalized_reason: &'static str,
    },
    CountLimit {
        limit: Option<usize>,
        reason: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum MediaVerdict {
    Accepted,
    Rejected { reason: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct ImageSlot {
    message_index: usize,
    block_index: usize,
    tool_content_index: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct OutboundImage {
    slot: ImageSlot,
    fingerprint: String,
    path: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct VerdictKey {
    provider: String,
    model: String,
    fingerprint: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ModelKey {
    provider: String,
    model: String,
}

impl ModelKey {
    fn from_ref(model: &ModelRef) -> Self {
        Self {
            provider: model.provider.clone(),
            model: model.model.0.clone(),
        }
    }
}

struct LruEntry<V> {
    value: V,
    last_used: u64,
}

struct CacheInner {
    capacity: usize,
    tick: u64,
    verdicts: HashMap<VerdictKey, LruEntry<MediaVerdict>>,
    count_limits: HashMap<ModelKey, LruEntry<usize>>,
}

impl CacheInner {
    fn next_tick(&mut self) -> u64 {
        self.tick = self.tick.saturating_add(1);
        self.tick
    }

    fn insert_lru<K: Eq + std::hash::Hash + Clone, V>(
        map: &mut HashMap<K, LruEntry<V>>,
        capacity: usize,
        tick: u64,
        key: K,
        value: V,
    ) {
        if capacity == 0 {
            return;
        }
        if !map.contains_key(&key)
            && map.len() >= capacity
            && let Some(oldest) = map
                .iter()
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(k, _)| k.clone())
        {
            map.remove(&oldest);
        }
        map.insert(
            key,
            LruEntry {
                value,
                last_used: tick,
            },
        );
    }
}

pub(crate) struct RejectedMediaCache {
    inner: Mutex<CacheInner>,
}

impl RejectedMediaCache {
    pub(crate) fn new(capacity: usize) -> Self {
        Self {
            inner: Mutex::new(CacheInner {
                capacity,
                tick: 0,
                verdicts: HashMap::new(),
                count_limits: HashMap::new(),
            }),
        }
    }

    pub(crate) fn verdict(&self, model: &ModelRef, fingerprint: &str) -> Option<MediaVerdict> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let key = VerdictKey {
            provider: model.provider.clone(),
            model: model.model.0.clone(),
            fingerprint: fingerprint.to_owned(),
        };
        let tick = inner.next_tick();
        let entry = inner.verdicts.get_mut(&key)?;
        entry.last_used = tick;
        Some(entry.value.clone())
    }

    pub(crate) fn record_rejected(&self, model: &ModelRef, fingerprint: String, reason: String) {
        self.record_verdict(model, fingerprint, MediaVerdict::Rejected { reason });
    }

    pub(crate) fn record_accepted(&self, model: &ModelRef, fingerprint: String) {
        self.record_verdict(model, fingerprint, MediaVerdict::Accepted);
    }

    fn record_verdict(&self, model: &ModelRef, fingerprint: String, verdict: MediaVerdict) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let tick = inner.next_tick();
        let capacity = inner.capacity;
        let key = VerdictKey {
            provider: model.provider.clone(),
            model: model.model.0.clone(),
            fingerprint,
        };
        CacheInner::insert_lru(&mut inner.verdicts, capacity, tick, key, verdict);
    }

    pub(crate) fn count_limit(&self, model: &ModelRef) -> Option<usize> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let key = ModelKey::from_ref(model);
        let tick = inner.next_tick();
        let entry = inner.count_limits.get_mut(&key)?;
        entry.last_used = tick;
        Some(entry.value)
    }

    pub(crate) fn record_count_limit(&self, model: &ModelRef, limit: usize) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let tick = inner.next_tick();
        let key = ModelKey::from_ref(model);
        CacheInner::insert_lru(
            &mut inner.count_limits,
            MAX_COUNT_LIMIT_ENTRIES,
            tick,
            key,
            limit,
        );
    }
}

static PROCESS_CACHE: OnceLock<Arc<RejectedMediaCache>> = OnceLock::new();

pub(crate) fn process_cache() -> Arc<RejectedMediaCache> {
    Arc::clone(
        PROCESS_CACHE.get_or_init(|| Arc::new(RejectedMediaCache::new(DEFAULT_CACHE_CAPACITY))),
    )
}

pub(crate) fn image_fingerprint(mime_type: &str, data: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(mime_type.to_ascii_lowercase().as_bytes());
    hasher.update(b"\0");
    hasher.update(data.as_bytes());
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

fn is_non_media_param(param: &str) -> bool {
    let lower = param.trim().to_ascii_lowercase();
    NON_MEDIA_PARAM_PREFIXES.iter().any(|prefix| {
        lower == *prefix
            || lower.starts_with(&format!("{prefix}."))
            || lower.starts_with(&format!("{prefix}["))
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ParamRoot {
    Messages,
    HoistedSystem,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ParamImageTarget {
    root: ParamRoot,
    message_index: usize,
    block_index: usize,
    tool_content_index: Option<usize>,
}

fn parse_param_image_target(param: &str) -> Option<ParamImageTarget> {
    let lower = param.trim().to_ascii_lowercase();
    let tokens: Vec<&str> = lower
        .split(['.', '[', ']'])
        .filter(|tok| !tok.is_empty())
        .collect();
    if tokens.len() < 4 {
        return None;
    }
    let root = match tokens[0] {
        "messages" | "input" => ParamRoot::Messages,
        "contents" => ParamRoot::HoistedSystem,
        _ => return None,
    };
    let message_index = tokens[1].parse::<usize>().ok()?;
    if !matches!(tokens[2], "content" | "parts") {
        return None;
    }
    let block_index = tokens[3].parse::<usize>().ok()?;
    let tool_content_index = if tokens.get(4).copied() == Some("content") {
        tokens.get(5).and_then(|s| s.parse::<usize>().ok())
    } else {
        None
    };
    Some(ParamImageTarget {
        root,
        message_index,
        block_index,
        tool_content_index,
    })
}

fn is_image_input_param(param: &str) -> bool {
    const EXACT: &[&str] = &["image", "images", "image_url"];
    const SUFFIXES: &[&str] = &[".image", ".image_url"];
    const SUBSTRINGS: &[&str] = &[".image.", ".image_url", "image.source"];

    let lower = param.trim().to_ascii_lowercase();
    !lower.is_empty()
        && !is_non_media_param(&lower)
        && (EXACT.contains(&lower.as_str())
            || SUFFIXES.iter().any(|suffix| lower.ends_with(suffix))
            || contains_any(&lower, SUBSTRINGS))
}

fn normalized_content_reason(code: Option<&str>, lower: &str) -> &'static str {
    const SIZE_PATTERNS: &[&str] = &[
        "too large",
        "too small",
        "dimensions",
        "aspect ratio",
        "image exceeds",
        "image size",
    ];
    const FORMAT_PATTERNS: &[&str] = &[
        "unsupported",
        "not support",
        "not allowed",
        "media type",
        "image format",
    ];
    const DECODE_PATTERNS: &[&str] = &[
        "decode",
        "corrupt",
        "malformed",
        "invalid base64",
        "invalid_base64",
        "invalid image",
        "could not process",
        "unable to process",
        "cannot process",
    ];

    if matches!(code, Some("image_too_large")) || contains_any(lower, SIZE_PATTERNS) {
        return "image too large or dimensions unsupported";
    }
    if matches!(code, Some("invalid_image_format" | "unsupported_image"))
        || contains_any(lower, FORMAT_PATTERNS)
    {
        return "unsupported image format or media type";
    }
    if matches!(
        code,
        Some(
            "invalid_image"
                | "invalid_image_url"
                | "invalid_image_mode"
                | "image_parse_error"
                | "invalid_base64"
        )
    ) || contains_any(lower, DECODE_PATTERNS)
    {
        return "invalid or unreadable image data";
    }
    "provider rejected image"
}

fn is_eligible_media_error(error: &ProviderError) -> bool {
    !error.is_terminal_rejection()
        && matches!(
            error.kind,
            ErrorKind::InvalidRequest | ErrorKind::AmbiguousRequest
        )
        && !tiechui_providers::is_terminal_rejection_message(&error.message)
        && !error.param.as_deref().is_some_and(is_non_media_param)
}

fn classify_structured_media_rejection(
    code: &str,
    lower: &str,
    message: &str,
) -> Option<MediaRejection> {
    if STRUCTURED_COUNT_LIMIT_CODES.contains(&code) {
        return Some(MediaRejection::CountLimit {
            limit: parse_image_count_limit(lower),
            reason: summarize_reason(message),
        });
    }
    if STRUCTURED_CONTENT_REJECTION_CODES.contains(&code) {
        return Some(MediaRejection::Content {
            reason: summarize_reason(message),
            normalized_reason: normalized_content_reason(Some(code), lower),
        });
    }
    None
}

fn classify_media_rejection(error: &ProviderError) -> Option<MediaRejection> {
    if !is_eligible_media_error(error) {
        return None;
    }
    let lower = error.message.to_ascii_lowercase();
    if contains_any(&lower, EXCLUDED_NON_MEDIA_PATTERNS) {
        return None;
    }
    let code_lower = error.code.as_deref().map(str::to_ascii_lowercase);
    if let Some(rejection) = code_lower
        .as_deref()
        .and_then(|code| classify_structured_media_rejection(code, &lower, &error.message))
    {
        return Some(rejection);
    }
    if is_image_count_limit(&lower) {
        return Some(MediaRejection::CountLimit {
            limit: parse_image_count_limit(&lower),
            reason: summarize_reason(&error.message),
        });
    }
    if is_image_content_rejection(&lower)
        || error.param.as_deref().is_some_and(is_image_input_param)
    {
        return Some(MediaRejection::Content {
            reason: summarize_reason(&error.message),
            normalized_reason: normalized_content_reason(code_lower.as_deref(), &lower),
        });
    }
    None
}

fn contains_any(text: &str, patterns: &[&str]) -> bool {
    patterns.iter().any(|pattern| text.contains(pattern))
}

fn is_image_count_limit(lower: &str) -> bool {
    contains_any(lower, IMAGE_COUNT_LIMIT_PHRASES)
        || matches_image_count_phrase(lower)
        || matches_image_bound_phrase(lower)
}

fn matches_image_count_phrase(lower: &str) -> bool {
    if lower.contains("the num of image") && lower.contains("larger than the limit") {
        return true;
    }
    if (lower.contains("image count") || lower.contains("number of images"))
        && contains_any(lower, COUNT_LIMIT_COMPARATORS)
    {
        return true;
    }
    lower.contains("images")
        && lower.contains("per request")
        && contains_any(lower, COUNT_LIMIT_COMPARATORS)
}

fn matches_image_bound_phrase(lower: &str) -> bool {
    const PREFIXES: &[&str] = &["at most ", "maximum of ", "max of ", "up to "];
    lower.contains("image")
        && PREFIXES
            .iter()
            .any(|prefix| contains_number_before(lower, prefix, " image"))
}

fn contains_number_before(lower: &str, prefix: &str, suffix: &str) -> bool {
    let Some(pos) = lower.find(prefix) else {
        return false;
    };
    let rest = lower[pos + prefix.len()..].trim_start();
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    digits > 0 && rest[digits..].starts_with(suffix)
}

fn parse_image_count_limit(lower: &str) -> Option<usize> {
    parse_comparison_rhs(lower).or_else(|| parse_anchor_number(lower))
}

fn parse_comparison_rhs(lower: &str) -> Option<usize> {
    for (idx, _) in lower.match_indices('>') {
        let before = lower[..idx].trim_end();
        let has_lhs_digit = before.as_bytes().last().is_some_and(u8::is_ascii_digit);
        if has_lhs_digit && let Some(limit) = parse_leading_limit(&lower[idx + 1..]) {
            return Some(limit);
        }
    }
    None
}

fn parse_anchor_number(lower: &str) -> Option<usize> {
    for anchor in COUNT_LIMIT_ANCHORS {
        if let Some(pos) = lower.find(anchor)
            && let Some(limit) = parse_leading_limit(&lower[pos + anchor.len()..])
        {
            return Some(limit);
        }
    }
    None
}

fn parse_leading_limit(text: &str) -> Option<usize> {
    let trimmed = text.trim_start_matches([' ', ':', '=', '(', '[']);
    let digits = trimmed.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 {
        return None;
    }
    let parsed: usize = trimmed[..digits].parse().ok()?;
    (parsed < MAX_PLAUSIBLE_IMAGE_LIMIT).then_some(parsed)
}

fn is_image_content_rejection(lower: &str) -> bool {
    contains_any(lower, IMAGE_CONTENT_PHRASES)
        || contains_any(lower, IMAGE_URL_PHRASES)
        || matches_image_content_context(lower)
}

const IMAGE_CONTEXT_RULES: &[(&str, &[&str])] = &[
    ("image format", IMAGE_FORMAT_FAILURE_TERMS),
    ("image size", IMAGE_SIZE_FAILURE_TERMS),
    ("image", IMAGE_GENERAL_FAILURE_TERMS),
];

fn matches_image_content_context(lower: &str) -> bool {
    IMAGE_CONTEXT_RULES
        .iter()
        .any(|(anchor, terms)| lower.contains(anchor) && contains_any(lower, terms))
        || (lower.contains("invalid param") && lower.contains("image") && lower.contains("(2013)"))
}

fn summarize_reason(message: &str) -> String {
    let collapsed = message.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = collapsed.chars();
    let mut prefix: String = chars.by_ref().take(MAX_REASON_CHARS).collect();
    if chars.next().is_some() {
        prefix.push('…');
    }
    if prefix.is_empty() {
        "provider rejected media".into()
    } else {
        prefix
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum OmissionKind {
    Content { normalized_reason: &'static str },
    CountLimit,
}

#[derive(Debug, Clone)]
struct OmittedImage {
    fingerprint: String,
    placeholder: String,
    kind: OmissionKind,
}

#[derive(Debug, Default)]
pub(crate) struct MediaFallbackState {
    bound_model: Option<ModelRef>,
    has_leading_system: bool,
    stage: u8,
    omissions: HashMap<ImageSlot, OmittedImage>,
    last_stage_omitted: Vec<OmittedImage>,
    last_failed_other_fingerprints: Vec<String>,
    last_sent: Vec<OutboundImage>,
    learned_count_limit: Option<usize>,
    count_limit_exceeded_again: bool,
}

impl MediaFallbackState {
    pub(crate) fn reset_slots(&mut self) {
        *self = Self::default();
    }

    pub(crate) fn prepare_outbound(
        &mut self,
        messages: &mut [Message],
        model: &ModelRef,
        cache: &RejectedMediaCache,
    ) -> usize {
        if self
            .bound_model
            .as_ref()
            .is_some_and(|bound| bound != model)
        {
            self.reset_slots();
        }
        self.bound_model = Some(model.clone());
        self.has_leading_system = messages.first().is_some_and(|msg| msg.role == Role::System);
        let images = collect_outbound_images(messages);
        if images.is_empty() {
            self.last_sent.clear();
            return 0;
        }
        let mut replacements = HashMap::new();
        self.apply_active_omissions(&images, &mut replacements);
        apply_remembered_rejections(&images, model, cache, &mut replacements);
        apply_remembered_count_limit(&images, model, cache, &mut replacements);
        self.last_sent = images
            .into_iter()
            .filter(|image| !replacements.contains_key(&image.slot))
            .collect();
        apply_replacements(messages, &replacements)
    }

    fn apply_active_omissions(
        &mut self,
        images: &[OutboundImage],
        replacements: &mut HashMap<ImageSlot, String>,
    ) {
        let mut stale_slots = Vec::new();
        for image in images {
            if let Some(omitted) = self.omissions.get(&image.slot) {
                if omitted.fingerprint == image.fingerprint {
                    replacements.insert(image.slot, omitted.placeholder.clone());
                } else {
                    stale_slots.push(image.slot);
                }
            }
        }
        for slot in stale_slots {
            self.omissions.remove(&slot);
        }
    }

    pub(crate) fn advance_on_rejection(
        &mut self,
        error: &ProviderError,
        model: &ModelRef,
        cache: &RejectedMediaCache,
    ) -> bool {
        if self
            .bound_model
            .as_ref()
            .is_some_and(|bound| bound != model)
            || self.stage >= MAX_MEDIA_FALLBACK_STAGES
            || self.last_sent.is_empty()
        {
            return false;
        }
        let Some(rejection) = classify_media_rejection(error) else {
            return false;
        };
        let target_param = error.param.as_deref().and_then(parse_param_image_target);
        let is_content_rejection = matches!(rejection, MediaRejection::Content { .. });
        let selected = match rejection {
            MediaRejection::Content {
                reason,
                normalized_reason,
            } => self.select_content_omissions(
                &reason,
                normalized_reason,
                target_param,
                model,
                cache,
            ),
            MediaRejection::CountLimit { limit, reason } => {
                self.select_count_omissions(limit, &reason)
            }
        };
        if selected.is_empty() {
            return false;
        }
        self.last_stage_omitted = selected
            .iter()
            .map(|(_, omitted)| omitted.clone())
            .collect();
        if is_content_rejection {
            let omitted_set: HashSet<&str> = self
                .last_stage_omitted
                .iter()
                .map(|omitted| omitted.fingerprint.as_str())
                .collect();
            self.last_failed_other_fingerprints = self
                .last_sent
                .iter()
                .filter(|img| !omitted_set.contains(img.fingerprint.as_str()))
                .map(|img| img.fingerprint.clone())
                .collect();
            self.last_failed_other_fingerprints.sort();
            self.last_failed_other_fingerprints.dedup();
        } else {
            self.last_failed_other_fingerprints.clear();
        }
        for (slot, omitted) in selected {
            self.omissions.insert(slot, omitted);
        }
        self.stage += 1;
        true
    }

    fn match_param_target(&self, target: ParamImageTarget) -> Option<&OutboundImage> {
        let shift = usize::from(self.has_leading_system);
        let primary_msg = match target.root {
            ParamRoot::HoistedSystem => target.message_index.checked_add(shift)?,
            ParamRoot::Messages => target.message_index,
        };
        let find_at = |msg_idx: usize| {
            self.last_sent.iter().find(|img| {
                img.slot.message_index == msg_idx
                    && img.slot.block_index == target.block_index
                    && img.slot.tool_content_index == target.tool_content_index
            })
        };
        find_at(primary_msg).or_else(|| {
            if target.root == ParamRoot::Messages && self.has_leading_system {
                target.message_index.checked_add(1).and_then(find_at)
            } else {
                None
            }
        })
    }

    fn select_content_omissions(
        &self,
        reason: &str,
        normalized_reason: &'static str,
        target_param: Option<ParamImageTarget>,
        model: &ModelRef,
        cache: &RejectedMediaCache,
    ) -> Vec<(ImageSlot, OmittedImage)> {
        let targeted = target_param.and_then(|target| self.match_param_target(target));
        let unaccepted: Vec<&OutboundImage> = self
            .last_sent
            .iter()
            .filter(|img| cache.verdict(model, &img.fingerprint) != Some(MediaVerdict::Accepted))
            .collect();
        let chosen: Vec<&OutboundImage> = if let Some(img) = targeted {
            vec![img]
        } else {
            match self.stage {
                0 => unaccepted
                    .last()
                    .copied()
                    .or_else(|| self.last_sent.last())
                    .into_iter()
                    .collect(),
                1 if !unaccepted.is_empty() => unaccepted,
                _ => self.last_sent.iter().collect(),
            }
        };
        chosen
            .into_iter()
            .map(|img| {
                (
                    img.slot,
                    OmittedImage {
                        fingerprint: img.fingerprint.clone(),
                        placeholder: content_rejection_placeholder(img.path.as_deref(), reason),
                        kind: OmissionKind::Content { normalized_reason },
                    },
                )
            })
            .collect()
    }

    fn select_count_omissions(
        &mut self,
        limit: Option<usize>,
        reason: &str,
    ) -> Vec<(ImageSlot, OmittedImage)> {
        let total = self.last_sent.len();
        let drop_count = self.count_limit_drop_count(total, limit);
        self.last_sent
            .iter()
            .take(drop_count)
            .map(|img| {
                (
                    img.slot,
                    OmittedImage {
                        fingerprint: img.fingerprint.clone(),
                        placeholder: count_limit_placeholder(img.path.as_deref(), limit, reason),
                        kind: OmissionKind::CountLimit,
                    },
                )
            })
            .collect()
    }

    fn count_limit_drop_count(&mut self, total: usize, limit: Option<usize>) -> usize {
        if self.stage + 1 >= MAX_MEDIA_FALLBACK_STAGES || total <= 1 {
            self.count_limit_exceeded_again = true;
            return total;
        }
        if let Some(max_images) = limit
            && total > max_images
            && self.stage == 0
        {
            self.learned_count_limit = Some(max_images);
            return total - max_images;
        }
        self.count_limit_exceeded_again = true;
        if self.stage == 0 {
            total.div_ceil(2)
        } else {
            total - 1
        }
    }

    pub(crate) fn record_success(&self, model: &ModelRef, cache: &RejectedMediaCache) {
        if self
            .bound_model
            .as_ref()
            .is_some_and(|bound| bound != model)
        {
            return;
        }
        for image in &self.last_sent {
            cache.record_accepted(model, image.fingerprint.clone());
        }
        if self.stage == 0 {
            return;
        }
        // Only write to the process-wide rejected LRU when the final stage that resolved the
        // failure stripped a single unique image fingerprint (definitive attribution).
        if let Some((fingerprint, normalized_reason)) = self.definitive_rejected_image() {
            cache.record_rejected(model, fingerprint, normalized_reason.to_owned());
        }
        if let Some(limit) = self.learned_count_limit
            && !self.count_limit_exceeded_again
        {
            cache.record_count_limit(model, limit);
        }
    }

    fn definitive_rejected_image(&self) -> Option<(String, &'static str)> {
        let first = self.last_stage_omitted.first()?;
        let OmissionKind::Content { normalized_reason } = first.kind else {
            return None;
        };
        let single_fingerprint = self.last_stage_omitted.iter().all(|omitted| {
            matches!(omitted.kind, OmissionKind::Content { .. })
                && omitted.fingerprint == first.fingerprint
        });
        if !single_fingerprint {
            return None;
        }
        let target_still_sent = self
            .last_sent
            .iter()
            .any(|img| img.fingerprint == first.fingerprint);
        if target_still_sent {
            return None;
        }
        let all_other_failed_still_present = self
            .last_failed_other_fingerprints
            .iter()
            .all(|fp| self.last_sent.iter().any(|img| img.fingerprint == *fp));
        all_other_failed_still_present.then(|| (first.fingerprint.clone(), normalized_reason))
    }
}

fn apply_remembered_rejections(
    images: &[OutboundImage],
    model: &ModelRef,
    cache: &RejectedMediaCache,
    replacements: &mut HashMap<ImageSlot, String>,
) {
    for image in images {
        if replacements.contains_key(&image.slot) {
            continue;
        }
        if let Some(MediaVerdict::Rejected { reason }) = cache.verdict(model, &image.fingerprint) {
            replacements.insert(
                image.slot,
                remembered_rejection_placeholder(image.path.as_deref(), &reason),
            );
        }
    }
}

fn apply_remembered_count_limit(
    images: &[OutboundImage],
    model: &ModelRef,
    cache: &RejectedMediaCache,
    replacements: &mut HashMap<ImageSlot, String>,
) {
    let Some(limit) = cache.count_limit(model) else {
        return;
    };
    let active: Vec<&OutboundImage> = images
        .iter()
        .filter(|image| !replacements.contains_key(&image.slot))
        .collect();
    if active.len() <= limit {
        return;
    }
    let drop_count = active.len() - limit;
    for image in &active[..drop_count] {
        replacements.insert(
            image.slot,
            count_limit_placeholder(
                image.path.as_deref(),
                Some(limit),
                "learned request image limit",
            ),
        );
    }
}

fn format_omission(label: &str, path: Option<&str>, detail: &str) -> String {
    match path {
        Some(path) => format!("[{label} ({path}): {detail}]"),
        None => format!("[{label}: {detail}]"),
    }
}

fn content_rejection_placeholder(path: Option<&str>, reason: &str) -> String {
    format_omission(
        "Image omitted",
        path,
        &format!(
            "provider rejected image ({reason}). Ask for a re-exported PNG/JPEG if its content is needed."
        ),
    )
}

fn remembered_rejection_placeholder(path: Option<&str>, reason: &str) -> String {
    format_omission(
        "Image omitted",
        path,
        &format!(
            "previously rejected by provider ({reason}). Ask for a re-exported PNG/JPEG if its content is needed."
        ),
    )
}

fn count_limit_placeholder(path: Option<&str>, limit: Option<usize>, reason: &str) -> String {
    let scope = match limit {
        Some(limit) => format!("provider accepts at most {limit} images per request ({reason})"),
        None => format!("provider image count limit exceeded ({reason})"),
    };
    format_omission(
        "Earlier image omitted",
        path,
        &format!("{scope}. Read it again if still needed."),
    )
}

fn collect_outbound_images(messages: &[Message]) -> Vec<OutboundImage> {
    let tool_call_paths = collect_tool_call_paths(messages);
    let mut images = Vec::new();
    for (message_index, message) in messages.iter().enumerate() {
        let user_paths = user_message_image_paths(message, &tool_call_paths);
        let mut user_image_index = 0usize;
        for (block_index, block) in message.content.iter().enumerate() {
            match block {
                Content::Image { mime_type, data } => {
                    let path = user_paths.get(user_image_index).cloned().flatten();
                    user_image_index += 1;
                    images.push(OutboundImage {
                        slot: ImageSlot {
                            message_index,
                            block_index,
                            tool_content_index: None,
                        },
                        fingerprint: image_fingerprint(mime_type, data),
                        path,
                    });
                }
                Content::ToolResult(result) => {
                    collect_tool_result_images(
                        message_index,
                        block_index,
                        result,
                        &tool_call_paths,
                        &mut images,
                    );
                }
                _ => {}
            }
        }
    }
    images
}

fn collect_tool_result_images(
    message_index: usize,
    block_index: usize,
    result: &tiechui_model::ToolResult,
    tool_call_paths: &HashMap<&str, String>,
    out: &mut Vec<OutboundImage>,
) {
    let path = tool_call_paths.get(result.call_id.as_str()).cloned();
    for (tool_idx, inner) in result.content.iter().enumerate() {
        if let Content::Image { mime_type, data } = inner {
            out.push(OutboundImage {
                slot: ImageSlot {
                    message_index,
                    block_index,
                    tool_content_index: Some(tool_idx),
                },
                fingerprint: image_fingerprint(mime_type, data),
                path: path.clone(),
            });
        }
    }
}

fn collect_tool_call_paths(messages: &[Message]) -> HashMap<&str, String> {
    let mut paths = HashMap::new();
    for message in messages {
        if message.role != Role::Assistant {
            continue;
        }
        for block in &message.content {
            if let Content::ToolCall(call) = block
                && let Some(path) = extract_path_arg(&call.arguments)
            {
                paths.insert(call.id.as_str(), path);
            }
        }
    }
    paths
}

fn extract_path_arg(arguments: &serde_json::Value) -> Option<String> {
    let object = arguments.as_object()?;
    for key in PATH_ARG_KEYS {
        if let Some(value) = object.get(*key).and_then(serde_json::Value::as_str) {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
    }
    None
}

fn user_message_image_paths(
    message: &Message,
    tool_call_paths: &HashMap<&str, String>,
) -> Vec<Option<String>> {
    if message.role != Role::User {
        return Vec::new();
    }
    let image_count = message
        .content
        .iter()
        .filter(|block| matches!(block, Content::Image { .. }))
        .count();
    if image_count == 0 {
        return Vec::new();
    }
    relocated_error_tool_paths(message, image_count, tool_call_paths).unwrap_or_default()
}

fn relocated_error_tool_paths(
    message: &Message,
    image_count: usize,
    tool_call_paths: &HashMap<&str, String>,
) -> Option<Vec<Option<String>>> {
    let mut paths = Vec::with_capacity(image_count);
    let mut current: Option<String> = None;
    let mut matched = false;
    for block in &message.content {
        match block {
            Content::Text { text, .. } => {
                if let Some(rest) = text.strip_prefix(ERROR_TOOL_IMAGE_PREFIX) {
                    let call_id = rest.split_whitespace().next().unwrap_or("");
                    current = tool_call_paths.get(call_id).cloned();
                    matched = true;
                }
            }
            Content::Image { .. } => paths.push(current.clone()),
            _ => {}
        }
    }
    matched.then_some(paths)
}

fn apply_replacements(
    messages: &mut [Message],
    replacements: &HashMap<ImageSlot, String>,
) -> usize {
    let mut replaced = 0;
    for (slot, placeholder) in replacements {
        if replace_slot(messages, *slot, placeholder) {
            replaced += 1;
        }
    }
    replaced
}

fn replace_slot(messages: &mut [Message], slot: ImageSlot, placeholder: &str) -> bool {
    let Some(block) = messages
        .get_mut(slot.message_index)
        .and_then(|msg| msg.content.get_mut(slot.block_index))
    else {
        return false;
    };
    let replacement = Content::Text {
        text: placeholder.to_owned(),
        opaque: None,
    };
    match slot.tool_content_index {
        None => {
            *block = replacement;
            true
        }
        Some(tool_idx) => {
            let Content::ToolResult(result) = block else {
                return false;
            };
            let Some(inner) = result.content.get_mut(tool_idx) else {
                return false;
            };
            *inner = replacement;
            true
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use tiechui_model::{ModelId, Role, ToolCall, ToolResult};
    use tiechui_providers::ErrorKind;

    use super::*;

    fn model(provider: &str, name: &str) -> ModelRef {
        ModelRef {
            provider: provider.into(),
            model: ModelId(name.into()),
        }
    }

    fn err(kind: ErrorKind, message: &str) -> ProviderError {
        ProviderError::new(kind, message)
    }

    fn text(s: &str) -> Content {
        Content::Text {
            text: s.into(),
            opaque: None,
        }
    }

    fn image(mime: &str, data: &str) -> Content {
        Content::Image {
            mime_type: mime.into(),
            data: data.into(),
        }
    }

    fn user(content: Vec<Content>) -> Message {
        Message {
            role: Role::User,
            content,
            opaque: None,
        }
    }

    fn assistant_call(id: &str, name: &str, path: &str) -> Message {
        Message {
            role: Role::Assistant,
            content: vec![Content::ToolCall(ToolCall {
                id: id.into(),
                name: name.into(),
                arguments: json!({ "path": path }),
                opaque: None,
            })],
            opaque: None,
        }
    }

    fn tool_result(call_id: &str, content: Vec<Content>) -> Message {
        Message {
            role: Role::Tool,
            content: vec![Content::ToolResult(ToolResult {
                call_id: call_id.into(),
                content,
                is_error: false,
            })],
            opaque: None,
        }
    }

    fn count_images(messages: &[Message]) -> usize {
        messages
            .iter()
            .map(|msg| {
                msg.content
                    .iter()
                    .map(|part| match part {
                        Content::Image { .. } => 1,
                        Content::ToolResult(res) => res
                            .content
                            .iter()
                            .filter(|inner| matches!(inner, Content::Image { .. }))
                            .count(),
                        _ => 0,
                    })
                    .sum::<usize>()
            })
            .sum()
    }

    #[test]
    fn classifies_image_decode_and_format_rejections() {
        let cases = [
            "Invalid image data: could not decode image",
            "Could not process image",
            "Unable to process input image.",
            "You uploaded an unsupported image. Please make sure your image is below 20 MB",
            "messages.0.content.1.image.source.base64.data: Image does not match the provided media type",
            "Image dimensions exceed max allowed size",
            "Image exceeds 5 MB maximum",
            "image_too_large: image is too large",
            "invalid_image_url: failed to download image",
            "Invalid base64 image_url",
            "Model does not support image inputs",
            "invalid param: image format \".bmp\" not allowed (2013)",
            "invalid params, 410 (2013)",
            "corrupt image payload",
            "malformed image",
        ];
        for message in cases {
            assert!(
                matches!(
                    classify_media_rejection(&err(ErrorKind::InvalidRequest, message)),
                    Some(MediaRejection::Content { .. })
                ),
                "expected content media rejection for: {message}"
            );
        }
        assert!(matches!(
            classify_media_rejection(&err(
                ErrorKind::AmbiguousRequest,
                "invalid image: failed to decode image"
            )),
            Some(MediaRejection::Content { .. })
        ));
    }

    #[test]
    fn classifies_image_count_limit_rejections_and_parses_limits() {
        let cases = [
            ("Too many images in request: 31 > 30", Some(30)),
            ("Too many images in request", None),
            ("InvalidParameter.ImageCountLimitExceededError", None),
            (
                "invalid params, the num of images is larger than the limit:  20 (2013)",
                Some(20),
            ),
            ("Maximum number of images per request is 8", Some(8)),
            ("You may provide at most 5 images per request", Some(5)),
            ("A maximum of 10 images are allowed", Some(10)),
            (
                "Number of images (12) exceeds maximum allowed (10)",
                Some(10),
            ),
            ("Request exceeds max images limit of 20", Some(20)),
            ("Image count exceeds the allowed limit", None),
        ];
        for (message, expected_limit) in cases {
            match classify_media_rejection(&err(ErrorKind::InvalidRequest, message)) {
                Some(MediaRejection::CountLimit { limit, .. }) => {
                    assert_eq!(limit, expected_limit, "limit mismatch for: {message}");
                }
                other => panic!("expected CountLimit for {message:?}, got {other:?}"),
            }
        }
    }

    #[test]
    fn rejects_non_media_and_non_invalid_request_errors() {
        let non_media = [
            "invalid tool schema",
            "invalid tool schema: image_url property must be a string",
            "Your organization has reached its monthly spend limit",
            "Billing hard limit has been reached",
            "Your request was rejected due to content policy violation",
            "Image rejected due to content policy",
            "Request contains an invalid argument",
            "prompt is too long: 210000 tokens > 200000 maximum",
            "temperature must be between 0 and 2",
        ];
        for message in non_media {
            assert_eq!(
                classify_media_rejection(&err(ErrorKind::InvalidRequest, message)),
                None,
                "should not classify as media rejection: {message}"
            );
        }
        for kind in [
            ErrorKind::Auth,
            ErrorKind::RateLimit,
            ErrorKind::Overloaded,
            ErrorKind::ContextOverflow,
            ErrorKind::Cancelled,
            ErrorKind::TransientNetwork,
        ] {
            assert_eq!(
                classify_media_rejection(&err(kind, "Invalid image data: could not decode image")),
                None,
                "error kind {kind:?} must never trigger media fallback"
            );
        }
    }

    #[test]
    fn excludes_terminal_spend_and_policy_errors_even_with_image_terms() {
        let terminal_with_image = [
            "Org budget exceeded for image input",
            "Org budget exceeded: could not process image",
            "data_inspection_failed: invalid image",
            "safety_policy violation on image_url",
            "safety_policy violation: invalid image_url",
            "spending limit reached while processing image",
            "spend_limit reached: failed to decode image",
            "invalid_prompt: bad image",
            "hard_limit exceeded: too many images",
        ];
        for message in terminal_with_image {
            assert_eq!(
                classify_media_rejection(&err(ErrorKind::InvalidRequest, message)),
                None,
                "terminal rejection must not classify as media rejection: {message}"
            );
        }
    }

    #[test]
    fn lru_cache_evicts_least_recently_used_and_scopes_by_provider_and_model() {
        let cache = RejectedMediaCache::new(2);
        let m1 = model("openai", "gpt-5");
        let m2 = model("openai", "gpt-5-mini");
        let m3 = model("anthropic", "gpt-5");

        let fp_a = image_fingerprint("image/png", "AAA");
        let fp_b = image_fingerprint("image/png", "BBB");
        let fp_c = image_fingerprint("image/png", "CCC");
        assert_ne!(fp_a, fp_b);
        assert_eq!(fp_a.len(), 64);
        assert_eq!(fp_a, image_fingerprint("IMAGE/PNG", "AAA"));
        assert_ne!(fp_a, image_fingerprint("image/jpeg", "AAA"));

        cache.record_rejected(&m1, fp_a.clone(), "bad png".into());
        cache.record_rejected(&m1, fp_b.clone(), "bad b".into());
        assert!(matches!(
            cache.verdict(&m1, &fp_a),
            Some(MediaVerdict::Rejected { .. })
        ));
        assert_eq!(cache.verdict(&m2, &fp_a), None);
        assert_eq!(cache.verdict(&m3, &fp_a), None);

        cache.record_rejected(&m1, fp_c.clone(), "bad c".into());
        assert!(matches!(
            cache.verdict(&m1, &fp_a),
            Some(MediaVerdict::Rejected { .. })
        ));
        assert_eq!(cache.verdict(&m1, &fp_b), None);
        assert!(matches!(
            cache.verdict(&m1, &fp_c),
            Some(MediaVerdict::Rejected { .. })
        ));
    }

    #[test]
    fn replaces_top_level_and_tool_result_images_with_path_hints() {
        let cache = RejectedMediaCache::new(16);
        let m = model("mock", "alpha");
        let original = vec![
            user(vec![
                text("check this screenshot"),
                image("image/png", "BAD_USER_IMG"),
            ]),
            assistant_call("c1", "read", "assets/broken.png"),
            tool_result(
                "c1",
                vec![
                    text("Read image file [image/png]"),
                    image("image/png", "BAD_TOOL_IMG"),
                ],
            ),
        ];

        let mut fallback = MediaFallbackState::default();
        let mut req1 = original.clone();
        assert_eq!(fallback.prepare_outbound(&mut req1, &m, &cache), 0);
        assert_eq!(count_images(&req1), 2);

        let rejection = err(
            ErrorKind::InvalidRequest,
            "Invalid image data: decode failed",
        );
        assert!(fallback.advance_on_rejection(&rejection, &m, &cache));
        let mut req2 = original.clone();
        assert_eq!(fallback.prepare_outbound(&mut req2, &m, &cache), 1);
        assert_eq!(count_images(&req2), 1);
        let Content::ToolResult(res) = &req2[2].content[0] else {
            panic!("expected tool result");
        };
        let Content::Text { text: note, .. } = &res.content[1] else {
            panic!("expected placeholder text for tool image");
        };
        assert!(note.contains("assets/broken.png"), "note={note}");
        assert!(note.contains("decode failed"), "note={note}");

        assert!(fallback.advance_on_rejection(&rejection, &m, &cache));
        let mut req3 = original.clone();
        assert_eq!(fallback.prepare_outbound(&mut req3, &m, &cache), 2);
        assert_eq!(count_images(&req3), 0);
        let Content::Text {
            text: user_note, ..
        } = &req3[0].content[1]
        else {
            panic!("expected placeholder text for user image");
        };
        assert!(
            user_note.starts_with("[Image omitted: provider rejected image"),
            "note={user_note}"
        );
        assert!(user_note.contains("decode failed"), "note={user_note}");

        assert!(!fallback.advance_on_rejection(&rejection, &m, &cache));
        fallback.record_success(&m, &cache);

        // Only BAD_USER_IMG had definitive single-image attribution (failed alone in req2,
        // succeeded when removed in req3); BAD_TOOL_IMG is NOT poisoned globally.
        assert!(matches!(
            cache.verdict(&m, &image_fingerprint("image/png", "BAD_USER_IMG")),
            Some(MediaVerdict::Rejected { ref reason })
                if reason == "invalid or unreadable image data"
        ));
        assert_eq!(
            cache.verdict(&m, &image_fingerprint("image/png", "BAD_TOOL_IMG")),
            None
        );

        let mut next_turn_fallback = MediaFallbackState::default();
        let mut next_req = original;
        assert_eq!(
            next_turn_fallback.prepare_outbound(&mut next_req, &m, &cache),
            1
        );
        assert_eq!(count_images(&next_req), 1);
    }

    #[test]
    fn three_stage_escalation_preserves_previously_accepted_images_until_stage_three() {
        let cache = RejectedMediaCache::new(16);
        let m = model("mock", "alpha");
        cache.record_accepted(&m, image_fingerprint("image/png", "GOOD_OLD"));

        let original = vec![
            user(vec![image("image/png", "GOOD_OLD")]),
            user(vec![image("image/png", "BAD_MID")]),
            user(vec![image("image/png", "NEW_TAIL")]),
        ];
        let rejection = err(ErrorKind::InvalidRequest, "Could not process image");
        let mut fallback = MediaFallbackState::default();

        let mut r0 = original.clone();
        assert_eq!(fallback.prepare_outbound(&mut r0, &m, &cache), 0);
        assert_eq!(count_images(&r0), 3);

        assert!(fallback.advance_on_rejection(&rejection, &m, &cache));
        let mut r1 = original.clone();
        assert_eq!(fallback.prepare_outbound(&mut r1, &m, &cache), 1);
        assert_eq!(count_images(&r1), 2);

        assert!(fallback.advance_on_rejection(&rejection, &m, &cache));
        let mut r2 = original.clone();
        assert_eq!(fallback.prepare_outbound(&mut r2, &m, &cache), 2);
        assert_eq!(count_images(&r2), 1);
        assert!(matches!(r2[0].content[0], Content::Image { .. }));

        assert!(fallback.advance_on_rejection(&rejection, &m, &cache));
        let mut r3 = original.clone();
        assert_eq!(fallback.prepare_outbound(&mut r3, &m, &cache), 3);
        assert_eq!(count_images(&r3), 0);

        assert!(!fallback.advance_on_rejection(&rejection, &m, &cache));
    }

    fn numbered_png_messages(count: usize) -> Vec<Message> {
        (1..=count)
            .map(|i| user(vec![image("image/png", &format!("IMG_{i}"))]))
            .collect()
    }

    #[test]
    fn count_limit_fallback_strips_oldest_without_poisoning_fingerprints() {
        let cache = RejectedMediaCache::new(16);
        let m = model("mock", "alpha");
        let original = numbered_png_messages(3);
        let rejection = err(
            ErrorKind::InvalidRequest,
            "Too many images in request: 3 > 1",
        );
        let mut fallback = MediaFallbackState::default();

        let mut r0 = original.clone();
        assert_eq!(fallback.prepare_outbound(&mut r0, &m, &cache), 0);
        assert!(fallback.advance_on_rejection(&rejection, &m, &cache));

        let mut r1 = original.clone();
        assert_eq!(fallback.prepare_outbound(&mut r1, &m, &cache), 2);
        assert_eq!(count_images(&r1), 1);
        assert!(matches!(r1[2].content[0], Content::Image { .. }));

        fallback.record_success(&m, &cache);
        assert_eq!(
            cache.verdict(&m, &image_fingerprint("image/png", "IMG_1")),
            None
        );
        assert_eq!(
            cache.verdict(&m, &image_fingerprint("image/png", "IMG_2")),
            None
        );
        assert_eq!(
            cache.verdict(&m, &image_fingerprint("image/png", "IMG_3")),
            Some(MediaVerdict::Accepted)
        );
        assert_eq!(cache.count_limit(&m), Some(1));

        let mut next_fallback = MediaFallbackState::default();
        let mut next_req = original;
        assert_eq!(next_fallback.prepare_outbound(&mut next_req, &m, &cache), 2);
        assert_eq!(count_images(&next_req), 1);
        assert!(matches!(next_req[2].content[0], Content::Image { .. }));
    }

    #[test]
    fn unnumbered_count_limit_escalates_within_three_stages_without_caching_limit() {
        let cache = RejectedMediaCache::new(16);
        let m = model("mock", "alpha");
        let original = numbered_png_messages(5);
        let rejection = err(ErrorKind::InvalidRequest, "Too many images in request");
        let mut fallback = MediaFallbackState::default();

        let mut r0 = original.clone();
        assert_eq!(fallback.prepare_outbound(&mut r0, &m, &cache), 0);
        assert_eq!(count_images(&r0), 5);

        assert!(fallback.advance_on_rejection(&rejection, &m, &cache));
        let mut r1 = original.clone();
        assert_eq!(fallback.prepare_outbound(&mut r1, &m, &cache), 3);
        assert_eq!(count_images(&r1), 2);

        assert!(fallback.advance_on_rejection(&rejection, &m, &cache));
        let mut r2 = original.clone();
        assert_eq!(fallback.prepare_outbound(&mut r2, &m, &cache), 4);
        assert_eq!(count_images(&r2), 1);

        assert!(fallback.advance_on_rejection(&rejection, &m, &cache));
        let mut r3 = original.clone();
        assert_eq!(fallback.prepare_outbound(&mut r3, &m, &cache), 5);
        assert_eq!(count_images(&r3), 0);

        assert!(!fallback.advance_on_rejection(&rejection, &m, &cache));
        fallback.record_success(&m, &cache);
        assert_eq!(cache.count_limit(&m), None);
        assert_eq!(
            cache.verdict(&m, &image_fingerprint("image/png", "IMG_1")),
            None
        );
    }

    #[test]
    fn extracts_path_for_relocated_error_tool_result_images() {
        let cache = RejectedMediaCache::new(16);
        let m = model("mock", "alpha");
        let original = vec![
            assistant_call("c9", "read", "docs/err.png"),
            user(vec![
                text("Images from the error result of tool call c9 (read):"),
                image("image/png", "ERR_IMG"),
            ]),
        ];
        let mut fallback = MediaFallbackState::default();
        let mut req = original.clone();
        assert_eq!(fallback.prepare_outbound(&mut req, &m, &cache), 0);
        assert!(fallback.advance_on_rejection(
            &err(ErrorKind::InvalidRequest, "Invalid image data"),
            &m,
            &cache,
        ));
        let mut retry_req = original;
        assert_eq!(fallback.prepare_outbound(&mut retry_req, &m, &cache), 1);
        let Content::Text { text: note, .. } = &retry_req[1].content[1] else {
            panic!("expected placeholder text");
        };
        assert!(note.contains("docs/err.png"), "note={note}");
    }

    #[test]
    fn structured_terminal_rejection_non_media_param_and_response_format_never_trigger_fallback() {
        let policy_invalid_img = ProviderError::new(ErrorKind::InvalidRequest, "Invalid image")
            .with_code("content_policy_violation")
            .with_terminal_rejection(tiechui_providers::TerminalRejection::ContentPolicy);
        assert_eq!(classify_media_rejection(&policy_invalid_img), None);

        let response_format_err = err(
            ErrorKind::InvalidRequest,
            r#"Invalid response_format property "image_url""#,
        );
        assert_eq!(classify_media_rejection(&response_format_err), None);

        let non_media_param = ProviderError::new(ErrorKind::InvalidRequest, "Invalid image_url")
            .with_param("response_format");
        assert_eq!(classify_media_rejection(&non_media_param), None);

        // Structured media code still triggers even with a generic message.
        let structured_code =
            ProviderError::new(ErrorKind::InvalidRequest, "Bad request").with_code("invalid_image");
        assert!(matches!(
            classify_media_rejection(&structured_code),
            Some(MediaRejection::Content {
                normalized_reason: "invalid or unreadable image data",
                ..
            })
        ));
    }

    #[test]
    fn batch_stripping_stays_request_local_and_global_cache_stores_normalized_reason() {
        let cache = RejectedMediaCache::new(16);
        let m = model("mock", "alpha");
        let rejection = err(
            ErrorKind::InvalidRequest,
            "Invalid image data: trace_id=secret-session-A-999",
        );

        // 3 images: stage 0 strips IMG_3 (still fails), stage 1 strips [IMG_1, IMG_2] as a batch.
        // Neither IMG_1, IMG_2, nor IMG_3 has definitive single-image attribution.
        let three = numbered_png_messages(3);
        let mut batch_fb = MediaFallbackState::default();
        let mut r0 = three.clone();
        batch_fb.prepare_outbound(&mut r0, &m, &cache);
        assert!(batch_fb.advance_on_rejection(&rejection, &m, &cache));
        let mut r1 = three.clone();
        batch_fb.prepare_outbound(&mut r1, &m, &cache);
        assert!(batch_fb.advance_on_rejection(&rejection, &m, &cache));
        let mut r2 = three.clone();
        batch_fb.prepare_outbound(&mut r2, &m, &cache);
        assert_eq!(count_images(&r2), 0);
        batch_fb.record_success(&m, &cache);
        for i in 1..=3 {
            assert_eq!(
                cache.verdict(&m, &image_fingerprint("image/png", &format!("IMG_{i}"))),
                None,
                "batch-stripped IMG_{i} must not poison global LRU"
            );
        }

        // Single-image rejection writes normalized reason only, never leaking raw upstream trace_id.
        let single = vec![user(vec![image("image/png", "SOLO_BAD")])];
        let mut solo_fb = MediaFallbackState::default();
        let mut s0 = single.clone();
        solo_fb.prepare_outbound(&mut s0, &m, &cache);
        assert!(solo_fb.advance_on_rejection(&rejection, &m, &cache));
        let mut s1 = single.clone();
        solo_fb.prepare_outbound(&mut s1, &m, &cache);
        solo_fb.record_success(&m, &cache);

        let mut other_session = MediaFallbackState::default();
        let mut s_next = single;
        assert_eq!(other_session.prepare_outbound(&mut s_next, &m, &cache), 1);
        let Content::Text { text: note, .. } = &s_next[0].content[0] else {
            panic!("expected remembered placeholder");
        };
        assert!(note.contains("invalid or unreadable image data"), "{note}");
        assert!(!note.contains("secret-session-A-999"), "{note}");
    }

    #[test]
    fn active_omissions_check_fingerprint_and_reset_when_model_changes() {
        let cache = RejectedMediaCache::new(16);
        let m1 = model("mock", "alpha");
        let m2 = model("mock", "beta");
        let rejection = err(ErrorKind::InvalidRequest, "Could not decode image");

        let mut fb = MediaFallbackState::default();
        let mut req1 = vec![user(vec![image("image/png", "OLD_BAD")])];
        fb.prepare_outbound(&mut req1, &m1, &cache);
        assert!(fb.advance_on_rejection(&rejection, &m1, &cache));

        // Same slot, different fingerprint (e.g. extension replaced the image): must NOT inherit old placeholder.
        let mut replaced = vec![user(vec![image("image/png", "NEW_GOOD")])];
        assert_eq!(fb.prepare_outbound(&mut replaced, &m1, &cache), 0);
        assert_eq!(count_images(&replaced), 1);

        // Switching model resets bound state and never records old model's verdict under new model.
        let mut req_a = vec![user(vec![image("image/png", "MODEL_A_BAD")])];
        let mut fb2 = MediaFallbackState::default();
        fb2.prepare_outbound(&mut req_a, &m1, &cache);
        assert!(fb2.advance_on_rejection(&rejection, &m1, &cache));
        fb2.record_success(&m2, &cache);
        assert_eq!(
            cache.verdict(&m2, &image_fingerprint("image/png", "MODEL_A_BAD")),
            None
        );
        let mut req_b = vec![user(vec![image("image/png", "MODEL_A_BAD")])];
        assert_eq!(fb2.prepare_outbound(&mut req_b, &m2, &cache), 0);
        assert_eq!(count_images(&req_b), 1);
    }

    #[test]
    fn external_removal_of_other_image_blocks_global_lru_attribution() {
        let cache = RejectedMediaCache::new(16);
        let m = model("mock", "vision");
        let rejection = err(ErrorKind::InvalidRequest, "Could not decode image");

        let mut fb = MediaFallbackState::default();
        let mut req1 = vec![user(vec![
            image("image/png", "BAD_FIRST"),
            image("image/png", "GOOD_SECOND"),
        ])];
        fb.prepare_outbound(&mut req1, &m, &cache);
        assert!(fb.advance_on_rejection(&rejection, &m, &cache));

        // Before retry, an external extension replaces BAD_FIRST with text while GOOD_SECOND
        // stays at slot 1 and gets stripped by stage 0. The retry succeeds with 0 images,
        // so GOOD_SECOND must NOT be poisoned in global LRU.
        let mut req2 = vec![user(vec![
            text("extension removed BAD_FIRST"),
            image("image/png", "GOOD_SECOND"),
        ])];
        assert_eq!(fb.prepare_outbound(&mut req2, &m, &cache), 1);
        assert_eq!(count_images(&req2), 0);
        fb.record_success(&m, &cache);
        assert_eq!(
            cache.verdict(&m, &image_fingerprint("image/png", "GOOD_SECOND")),
            None,
            "GOOD_SECOND must not be globally cached rejected when BAD_FIRST disappeared"
        );
    }

    #[test]
    fn structured_error_param_targets_named_image_instead_of_last_image() {
        let cache = RejectedMediaCache::new(16);
        let m = model("mock", "vision");

        // Leading system message + user message with 2 images (block 0 BAD, block 1 GOOD).
        let base = vec![
            Message {
                role: Role::System,
                content: vec![text("sys")],
                opaque: None,
            },
            user(vec![
                image("image/png", "FIRST_BAD"),
                image("image/png", "SECOND_GOOD"),
            ]),
        ];

        // OpenAI Chat format: messages[1].content[0].image_url points to FIRST_BAD.
        let mut fb = MediaFallbackState::default();
        let mut r1 = base.clone();
        fb.prepare_outbound(&mut r1, &m, &cache);
        let targeted_err = ProviderError::new(ErrorKind::InvalidRequest, "Invalid image")
            .with_param("messages[1].content[0].image_url");
        assert!(fb.advance_on_rejection(&targeted_err, &m, &cache));

        let mut r2 = base.clone();
        assert_eq!(fb.prepare_outbound(&mut r2, &m, &cache), 1);
        assert!(matches!(r2[1].content[0], Content::Text { .. }));
        assert!(matches!(
            &r2[1].content[1],
            Content::Image { data, .. } if data == "SECOND_GOOD"
        ));
        fb.record_success(&m, &cache);
        assert!(matches!(
            cache.verdict(&m, &image_fingerprint("image/png", "FIRST_BAD")),
            Some(MediaVerdict::Rejected { .. })
        ));
        assert_eq!(
            cache.verdict(&m, &image_fingerprint("image/png", "SECOND_GOOD")),
            Some(MediaVerdict::Accepted)
        );

        // Responses format with non-empty system puts system at input[0] and first user at input[1].
        let cache2 = RejectedMediaCache::new(16);
        let mut fb2 = MediaFallbackState::default();
        let mut r3 = base.clone();
        fb2.prepare_outbound(&mut r3, &m, &cache2);
        let responses_err = ProviderError::new(ErrorKind::InvalidRequest, "Invalid image")
            .with_param("input[1].content[0].image_url");
        assert!(fb2.advance_on_rejection(&responses_err, &m, &cache2));
        let mut r4 = base.clone();
        assert_eq!(fb2.prepare_outbound(&mut r4, &m, &cache2), 1);
        assert!(matches!(r4[1].content[0], Content::Text { .. }));
        assert!(matches!(
            &r4[1].content[1],
            Content::Image { data, .. } if data == "SECOND_GOOD"
        ));

        // Hoisted-system formats (Anthropic messages.0 / Gemini contents[0]) shift past system[0].
        for param in [
            "messages.0.content.0.source",
            "contents[0].parts[0].inlineData",
        ] {
            let cache3 = RejectedMediaCache::new(16);
            let mut fb3 = MediaFallbackState::default();
            let mut r5 = base.clone();
            fb3.prepare_outbound(&mut r5, &m, &cache3);
            let hoisted_err =
                ProviderError::new(ErrorKind::InvalidRequest, "Invalid image").with_param(param);
            assert!(
                fb3.advance_on_rejection(&hoisted_err, &m, &cache3),
                "{param}"
            );
            let mut r6 = base.clone();
            assert_eq!(fb3.prepare_outbound(&mut r6, &m, &cache3), 1, "{param}");
            assert!(matches!(r6[1].content[0], Content::Text { .. }), "{param}");
            assert!(
                matches!(&r6[1].content[1], Content::Image { data, .. } if data == "SECOND_GOOD"),
                "{param}"
            );
        }
    }
}
