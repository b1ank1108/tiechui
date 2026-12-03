//! Stable tool presentation, local discovery and delegated invocation.

mod search;

use std::collections::{BTreeMap, HashMap, HashSet};
#[cfg(test)]
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use tiechui_plugin_api::{
    CancellationToken, Concurrency, Module, ModuleConfig, PresentationContext, PresentationSync,
    Registry, Tool, ToolContext, ToolError, ToolOutput, ToolPresentation, async_trait,
    model::{Content, ToolCall, ToolSpec},
    serde_json::{self, Value, json},
};

const MAX_RESULT_BYTES: usize = 32 * 1024;
const MAX_SELECT_NAMES: usize = 64;
const MAX_TRACKED_CURSORS: usize = 64;
const METADATA_HEADROOM_BYTES: usize = 512;

const SEARCH_DESCRIPTION: &str = "Some tools are kept out of your tool list to save space; they are listed below. To use one, get its\ndefinition with this tool, then call it with call_tool. Pass {\"names\": [...]} with exact names from the list,\n{\"query\": \"select:<name1>,<name2>\"} for exact multi-select, or {\"query\": \"...\"} to search names,\ndescriptions and parameters (`limit` default 5, max 10). Responses are JSON bounded to 32 KiB; pass\n`offset` with `next_offset` to read more pages. Finding a tool grants no permission.";
const CALL_DESCRIPTION: &str = "Call a tool from tool_search's list by its exact name, with `arguments` matching the parameter schema that\ntool_search returned. The call is permission-checked, executed and reported exactly as if the tool were in\nyour tool list. Tools that are in your tool list must be called directly.";

pub struct ToolSearchModule;

impl ToolSearchModule {
    fn register_with_state(registry: &mut Registry, state: Arc<State>) -> Result<(), ToolError> {
        registry.register_presentation(state.clone())?;
        registry.register_tool(Arc::new(SearchTool {
            spec: search_spec(),
            state: state.clone(),
        }))?;
        registry.register_tool(Arc::new(CallTool {
            spec: call_spec(),
            state,
        }))
    }
}

impl Module for ToolSearchModule {
    fn id(&self) -> &str {
        "tool-search"
    }

    fn register(&self, registry: &mut Registry, _: &ModuleConfig) -> Result<(), ToolError> {
        Self::register_with_state(registry, Arc::new(State::default()))
    }
}

struct Candidate {
    spec: ToolSpec,
    source: String,
}

#[derive(Default)]
struct LazyCatalogIndex {
    index: RwLock<Option<Arc<search::CatalogIndex>>>,
}

impl LazyCatalogIndex {
    fn get_or_build(
        &self,
        snapshot: &Snapshot,
        cancel: &CancellationToken,
        #[cfg(test)] builds: &AtomicUsize,
    ) -> Result<Arc<search::CatalogIndex>, ToolError> {
        if let Some(index) = self
            .index
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .as_ref()
        {
            return Ok(Arc::clone(index));
        }
        let mut guard = self
            .index
            .write()
            .unwrap_or_else(|error| error.into_inner());
        if let Some(index) = guard.as_ref() {
            return Ok(Arc::clone(index));
        }
        let deferred: Vec<_> = snapshot
            .candidates
            .iter()
            .map(|candidate| &candidate.spec)
            .collect();
        let direct: Vec<_> = snapshot.direct.iter().collect();
        let built = Arc::new(search::CatalogIndex::build(&deferred, &direct, cancel)?);
        #[cfg(test)]
        builds.fetch_add(1, Ordering::SeqCst);
        *guard = Some(Arc::clone(&built));
        Ok(built)
    }

    #[cfg(test)]
    fn is_built(&self) -> bool {
        self.index
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .is_some()
    }
}

#[derive(Default)]
struct Snapshot {
    version: u64,
    enabled: bool,
    candidates: Vec<Candidate>,
    direct: Vec<ToolSpec>,
    visible: Vec<ToolSpec>,
    index: Arc<LazyCatalogIndex>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum CursorKey {
    Names(Vec<String>),
    Select(Vec<String>),
    Keyword(String),
}

impl CursorKey {
    fn from_query(query: &SearchQuery<'_>) -> Self {
        match query {
            SearchQuery::Names(names) => {
                Self::Names(names.iter().map(|name| (*name).to_owned()).collect())
            }
            SearchQuery::Select(names) => Self::Select(names.clone()),
            SearchQuery::Keyword { query, .. } => Self::Keyword(query.trim().to_owned()),
        }
    }
}

#[derive(Default)]
struct State {
    snapshot: RwLock<Arc<Snapshot>>,
    cursors: RwLock<HashMap<CursorKey, u64>>,
    #[cfg(test)]
    index_builds: AtomicUsize,
}

impl State {
    fn snapshot(&self) -> Arc<Snapshot> {
        Arc::clone(
            &self
                .snapshot
                .read()
                .unwrap_or_else(|error| error.into_inner()),
        )
    }

    fn take_stale_cursor(&self, key: &CursorKey, current_version: u64) -> bool {
        let mut cursors = self
            .cursors
            .write()
            .unwrap_or_else(|error| error.into_inner());
        if let Some(&issued_version) = cursors.get(key)
            && issued_version != current_version
        {
            cursors.remove(key);
            return true;
        }
        false
    }

    fn record_cursor(&self, key: CursorKey, version: u64, has_more: bool) {
        let mut cursors = self
            .cursors
            .write()
            .unwrap_or_else(|error| error.into_inner());
        if !has_more {
            cursors.remove(&key);
            return;
        }
        if cursors.len() >= MAX_TRACKED_CURSORS && !cursors.contains_key(&key) {
            cursors.clear();
        }
        cursors.insert(key, version);
    }

    fn index_for(
        &self,
        snapshot: &Snapshot,
        cancel: &CancellationToken,
    ) -> Result<Arc<search::CatalogIndex>, ToolError> {
        snapshot.index.get_or_build(
            snapshot,
            cancel,
            #[cfg(test)]
            &self.index_builds,
        )
    }

    fn publish(
        &self,
        enabled: bool,
        candidates: Vec<Candidate>,
        direct: Vec<ToolSpec>,
        visible: Vec<ToolSpec>,
    ) -> Arc<Snapshot> {
        let mut guard = self
            .snapshot
            .write()
            .unwrap_or_else(|error| error.into_inner());
        let (version, index) = if same_catalog(&guard, &candidates, &direct) {
            (guard.version, Arc::clone(&guard.index))
        } else {
            (guard.version + 1, Arc::new(LazyCatalogIndex::default()))
        };
        let next = Arc::new(Snapshot {
            version,
            enabled,
            candidates,
            direct,
            visible,
            index,
        });
        *guard = Arc::clone(&next);
        next
    }

    #[cfg(test)]
    fn index_build_count(&self) -> usize {
        self.index_builds.load(Ordering::SeqCst)
    }

    #[cfg(test)]
    fn has_cached_index(&self) -> bool {
        self.snapshot().index.is_built()
    }

    #[cfg(test)]
    fn snapshot_version(&self) -> u64 {
        self.snapshot().version
    }
}

fn same_catalog(prev: &Snapshot, candidates: &[Candidate], direct: &[ToolSpec]) -> bool {
    prev.version > 0
        && prev.candidates.len() == candidates.len()
        && prev.direct.len() == direct.len()
        && prev
            .candidates
            .iter()
            .zip(candidates)
            .all(|(a, b)| a.spec == b.spec)
        && prev.direct == direct
}

fn is_dynamic_candidate(tool: &dyn Tool) -> bool {
    tool.deferrable()
        || tool
            .source()
            .is_some_and(|source| source.starts_with("MCP "))
}

fn partition_for_visible(
    tools: &[Arc<dyn Tool>],
    visible: &[ToolSpec],
) -> (Vec<Candidate>, Vec<ToolSpec>) {
    let visible_by_name: HashMap<&str, &ToolSpec> = visible
        .iter()
        .map(|spec| (spec.name.as_str(), spec))
        .collect();
    let mut candidates = Vec::new();
    let mut direct = Vec::new();
    for tool in tools {
        let spec = tool.spec().clone();
        if matches!(spec.name.as_str(), "tool_search" | "call_tool") {
            continue;
        }
        if let Some(frozen) = visible_by_name.get(spec.name.as_str()) {
            if **frozen == spec {
                direct.push(spec);
            }
        } else if is_dynamic_candidate(tool.as_ref()) {
            candidates.push(Candidate {
                source: tool.source().unwrap_or_else(|| "Tools".into()),
                spec,
            });
        }
    }
    (candidates, direct)
}

struct ComputedPresentation {
    enabled: bool,
    candidates: Vec<Candidate>,
    direct: Vec<ToolSpec>,
    visible: Vec<ToolSpec>,
}

fn compute_presentation(ctx: PresentationContext, reserve_gateways: bool) -> ComputedPresentation {
    let mut deferrable = Vec::new();
    let mut direct = Vec::new();
    let mut non_meta = Vec::new();
    let mut has_search = false;
    let mut has_call = false;
    for tool in ctx.tools {
        let spec = tool.spec().clone();
        match spec.name.as_str() {
            "tool_search" => has_search = true,
            "call_tool" => has_call = true,
            _ => {
                if tool.deferrable() {
                    deferrable.push(Candidate {
                        source: tool.source().unwrap_or_else(|| "Tools".into()),
                        spec: spec.clone(),
                    });
                } else {
                    direct.push(spec.clone());
                }
                non_meta.push(spec);
            }
        }
    }
    let specs: Vec<_> = deferrable
        .iter()
        .map(|candidate| candidate.spec.clone())
        .collect();
    let threshold = if ctx.window == 0 {
        20_000
    } else {
        ctx.window / 10
    };
    let defer_existing = (ctx.estimate_tools)(&specs) > threshold && has_search && has_call;
    let enabled = has_search && has_call && (defer_existing || reserve_gateways);
    let (candidates, direct, mut visible) = if defer_existing {
        (deferrable, direct.clone(), direct)
    } else if enabled {
        (Vec::new(), non_meta.clone(), non_meta)
    } else {
        (deferrable, direct, non_meta)
    };
    if enabled {
        let mut search = search_spec();
        search.description.push_str(&catalog(&candidates));
        visible.extend([search, call_spec()]);
    }
    ComputedPresentation {
        enabled,
        candidates,
        direct,
        visible,
    }
}

impl ToolPresentation for State {
    fn present(&self, ctx: PresentationContext) -> Vec<ToolSpec> {
        let computed = compute_presentation(ctx, false);
        self.publish(
            computed.enabled,
            computed.candidates,
            computed.direct,
            computed.visible.clone(),
        );
        computed.visible
    }

    fn present_specs(&self, ctx: PresentationContext, reserve_gateways: bool) -> Vec<ToolSpec> {
        compute_presentation(ctx, reserve_gateways).visible
    }

    fn sync_snapshot(&self, sync: PresentationSync) {
        let (candidates, direct) = partition_for_visible(&sync.tools, &sync.visible);
        self.publish(sync.enabled, candidates, direct, sync.visible);
    }

    fn isolated_search_tool(&self, sync: PresentationSync) -> Option<Arc<dyn Tool>> {
        let state = Arc::new(State::default());
        state.sync_snapshot(sync);
        Some(Arc::new(SearchTool {
            spec: search_spec(),
            state,
        }))
    }
}

fn catalog(candidates: &[Candidate]) -> String {
    if candidates.is_empty() {
        return "\n\nAvailable through call_tool (0 tools):\nNone initially; tools added later in this session will be announced in tool-availability updates.".into();
    }
    let mut groups: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for candidate in candidates {
        groups
            .entry(&candidate.source)
            .or_default()
            .push(&candidate.spec.name);
    }
    for names in groups.values_mut() {
        names.sort_unstable();
    }
    let header = format!(
        "\n\nAvailable through call_tool ({} tools):\n",
        candidates.len()
    );
    let names = groups
        .iter()
        .map(|(source, names)| format!("{source} — {}", names.join(", ")))
        .collect::<Vec<_>>()
        .join("\n");
    if header.len() + names.len() <= 12 * 1024 {
        return header + &names;
    }
    let counts = groups
        .iter()
        .map(|(source, names)| format!("{source} — {} tools", names.len()))
        .collect::<Vec<_>>()
        .join("\n");
    format!("{header}{counts}\nUse query to search these tools.")
}

fn search_spec() -> ToolSpec {
    ToolSpec {
        name: "tool_search".into(),
        description: SEARCH_DESCRIPTION.into(),
        input_schema: json!({
            "type":"object", "properties": {
                "names":{"type":"array", "items":{"type":"string"}, "minItems":1, "maxItems":20},
                "query":{"type":"string", "minLength":1, "maxLength":512},
                "limit":{"type":"integer", "minimum":1, "maximum":10, "default":5},
                "offset":{"type":"integer", "minimum":0, "default":0}
            },
            "additionalProperties":false
        }),
    }
}

fn call_spec() -> ToolSpec {
    ToolSpec {
        name: "call_tool".into(),
        description: CALL_DESCRIPTION.into(),
        input_schema: json!({
            "type":"object", "properties":{
                "name":{"type":"string"}, "arguments":{"type":"object"}
            }, "required":["name"], "additionalProperties":false
        }),
    }
}

struct SearchTool {
    spec: ToolSpec,
    state: Arc<State>,
}

enum SearchQuery<'a> {
    Names(Vec<&'a str>),
    Select(Vec<String>),
    Keyword { query: &'a str, limit: usize },
}

struct SearchRequest<'a> {
    query: SearchQuery<'a>,
    offset: usize,
}

struct ResolvedSearch<'a> {
    matches: Vec<&'a Candidate>,
    visible: Vec<String>,
    not_found: Vec<String>,
    page_size: usize,
    is_keyword: bool,
    empty_select: bool,
    ignored_select: usize,
}

struct PageEnvelope {
    total: usize,
    offset: usize,
    is_keyword: bool,
    empty_select: bool,
    ignored_select: usize,
    visible: Vec<String>,
    not_found: Vec<String>,
    metadata_truncated: bool,
    omit_notice: bool,
}

impl PageEnvelope {
    fn has_trimmable_envelope(&self) -> bool {
        !self.not_found.is_empty()
            || !self.visible.is_empty()
            || self.metadata_truncated
            || self.ignored_select > 0
            || !self.omit_notice
    }

    fn pop_metadata(&mut self) -> bool {
        if self.not_found.pop().is_some() || self.visible.pop().is_some() {
            self.metadata_truncated = true;
            true
        } else {
            false
        }
    }

    fn bare_required(&self) -> Self {
        Self {
            total: self.total,
            offset: self.offset,
            is_keyword: self.is_keyword,
            empty_select: self.empty_select,
            ignored_select: 0,
            visible: Vec::new(),
            not_found: Vec::new(),
            metadata_truncated: false,
            omit_notice: true,
        }
    }
}

struct PagedResult {
    text: String,
    found: Vec<String>,
    oversized: Vec<String>,
    consumed: usize,
}

fn parse_offset(arguments: &Value) -> Result<usize, ToolError> {
    match arguments.get("offset") {
        None => Ok(0),
        Some(value) => value
            .as_u64()
            .map(|offset| usize::try_from(offset).unwrap_or(usize::MAX))
            .ok_or_else(|| ToolError("offset must be a non-negative integer".into())),
    }
}

fn parse_limit(arguments: &Value) -> Result<usize, ToolError> {
    match arguments.get("limit") {
        None => Ok(5),
        Some(value) => value
            .as_u64()
            .filter(|limit| (1..=10).contains(limit))
            .map(|limit| limit as usize)
            .ok_or_else(|| ToolError("limit must be between 1 and 10".into())),
    }
}

fn unquote_outer(text: &str) -> &str {
    let trimmed = text.trim();
    for quote in ['"', '\'', '`'] {
        if trimmed.len() >= 2 && trimmed.starts_with(quote) && trimmed.ends_with(quote) {
            return trimmed[1..trimmed.len() - 1].trim();
        }
    }
    trimmed
}

fn parse_select_query(query: &str) -> Option<Vec<String>> {
    let unquoted = unquote_outer(query);
    let prefix = unquoted.get(..7)?;
    if !prefix.eq_ignore_ascii_case("select:") {
        return None;
    }
    let mut deduped = Vec::new();
    let mut seen = HashSet::new();
    for raw in unquoted[7..].split(',') {
        let name = raw
            .trim()
            .trim_matches(|ch| matches!(ch, '"' | '\'' | '`'))
            .trim();
        if !name.is_empty() && seen.insert(name.to_owned()) {
            deduped.push(name.to_owned());
        }
    }
    Some(deduped)
}

const INVALID_SEARCH_INPUT: &str =
    "Pass exactly one of names (1–20 names) or query (1–512 nonblank characters).";

fn parse_names_query(values: &[Value]) -> Result<SearchQuery<'_>, ToolError> {
    if !(1..=20).contains(&values.len()) {
        return Err(ToolError(INVALID_SEARCH_INPUT.into()));
    }
    values
        .iter()
        .map(|value| {
            value
                .as_str()
                .ok_or_else(|| ToolError("names must contain strings".into()))
        })
        .collect::<Result<Vec<_>, _>>()
        .map(SearchQuery::Names)
}

fn parse_text_query(query: &str, limit: usize) -> Result<SearchQuery<'_>, ToolError> {
    if query.trim().is_empty() || query.chars().count() > 512 {
        return Err(ToolError(INVALID_SEARCH_INPUT.into()));
    }
    Ok(match parse_select_query(query) {
        Some(names) => SearchQuery::Select(names),
        None => SearchQuery::Keyword { query, limit },
    })
}

fn parse_search_request(arguments: &Value) -> Result<SearchRequest<'_>, ToolError> {
    let offset = parse_offset(arguments)?;
    let limit = parse_limit(arguments)?;
    let query = match (arguments.get("names"), arguments.get("query")) {
        (Some(Value::Array(names)), None) => parse_names_query(names)?,
        (None, Some(Value::String(query))) => parse_text_query(query, limit)?,
        _ => return Err(ToolError(INVALID_SEARCH_INPUT.into())),
    };
    Ok(SearchRequest { query, offset })
}

fn find_unique_by_name<'a, T>(
    items: &'a [T],
    name: &str,
    item_name: impl Fn(&T) -> &str,
) -> Option<&'a T> {
    if let Some(exact) = items.iter().find(|item| item_name(item) == name) {
        return Some(exact);
    }
    let mut folded = items
        .iter()
        .filter(|item| item_name(item).eq_ignore_ascii_case(name));
    let first = folded.next()?;
    folded.next().is_none().then_some(first)
}

#[derive(PartialEq, Eq, Hash)]
enum ResolvedIdentity<'a> {
    Candidate(&'a str),
    Visible(&'a str),
    Missing(&'a str),
}

fn resolve_exact<'a, 'b>(
    snapshot: &'a Snapshot,
    names: impl Iterator<Item = &'b str>,
    empty_select: bool,
    max_unique: Option<usize>,
) -> ResolvedSearch<'a> {
    let mut matches = Vec::new();
    let mut visible = Vec::new();
    let mut not_found = Vec::new();
    let mut seen_accepted = HashSet::new();
    let mut seen_ignored = HashSet::new();
    let mut ignored_select = 0usize;
    for name in names {
        let candidate = find_unique_by_name(&snapshot.candidates, name, |c| c.spec.name.as_str());
        let direct = if candidate.is_none() {
            find_unique_by_name(&snapshot.direct, name, |spec| spec.name.as_str())
        } else {
            None
        };
        let identity = if let Some(candidate) = candidate {
            ResolvedIdentity::Candidate(candidate.spec.name.as_str())
        } else if let Some(direct) = direct {
            ResolvedIdentity::Visible(direct.name.as_str())
        } else {
            ResolvedIdentity::Missing(name)
        };
        if seen_accepted.contains(&identity) {
            continue;
        }
        if max_unique.is_some_and(|cap| seen_accepted.len() >= cap) {
            if seen_ignored.insert(identity) {
                ignored_select += 1;
            }
            continue;
        }
        seen_accepted.insert(identity);
        if let Some(candidate) = candidate {
            matches.push(candidate);
        } else if let Some(direct) = direct {
            visible.push(direct.name.clone());
        } else {
            not_found.push(name.to_owned());
        }
    }
    let page_size = matches.len();
    ResolvedSearch {
        matches,
        visible,
        not_found,
        page_size,
        is_keyword: false,
        empty_select,
        ignored_select,
    }
}

fn resolve_search<'a>(
    state: &State,
    snapshot: &'a Snapshot,
    request: &SearchRequest<'_>,
    cancel: &CancellationToken,
) -> Result<ResolvedSearch<'a>, ToolError> {
    match &request.query {
        SearchQuery::Names(names) => {
            Ok(resolve_exact(snapshot, names.iter().copied(), false, None))
        }
        SearchQuery::Select(names) => Ok(resolve_exact(
            snapshot,
            names.iter().map(String::as_str),
            names.is_empty(),
            Some(MAX_SELECT_NAMES),
        )),
        SearchQuery::Keyword { query, limit } => {
            let index = state.index_for(snapshot, cancel)?;
            let (found_names, visible) = index.search(query, *limit, cancel)?;
            let by_name: HashMap<&str, &Candidate> = snapshot
                .candidates
                .iter()
                .map(|candidate| (candidate.spec.name.as_str(), candidate))
                .collect();
            let matches = found_names
                .iter()
                .filter_map(|name| by_name.get(name.as_str()).copied())
                .collect();
            Ok(ResolvedSearch {
                matches,
                visible,
                not_found: Vec::new(),
                page_size: *limit,
                is_keyword: true,
                empty_select: false,
                ignored_select: 0,
            })
        }
    }
}

fn candidate_hit_value(candidate: &Candidate) -> Value {
    json!({
        "name": candidate.spec.name,
        "source": candidate.source,
        "description": candidate.spec.description,
        "input_schema": candidate.spec.input_schema,
    })
}

fn empty_or_range_notice(envelope: &PageEnvelope) -> Option<String> {
    if envelope.empty_select {
        return Some("No tool names provided after select:.".into());
    }
    if envelope.total == 0 && envelope.is_keyword && envelope.visible.is_empty() {
        return Some(
            "No matching tools. Check the list in tool_search's description and try another query."
                .into(),
        );
    }
    if envelope.total > 0 && envelope.offset >= envelope.total {
        return Some(format!(
            "offset {} is at or beyond total {} matches.",
            envelope.offset, envelope.total
        ));
    }
    None
}

fn metadata_notices(envelope: &PageEnvelope, parts: &mut Vec<String>) {
    if !envelope.visible.is_empty() {
        parts.push("Tools in `visible` are already in your tool list; call them directly.".into());
    }
    if envelope.ignored_select > 0 {
        parts.push(format!(
            "{} names beyond the first {MAX_SELECT_NAMES} were ignored; select them in another call.",
            envelope.ignored_select
        ));
    }
    if envelope.metadata_truncated {
        parts.push("Some metadata entries were omitted to stay within the 32 KiB budget.".into());
    }
}

fn build_notice(
    envelope: &PageEnvelope,
    returned: usize,
    consumed: usize,
    oversized_count: usize,
) -> Option<String> {
    let mut parts = Vec::new();
    if let Some(notice) = empty_or_range_notice(envelope) {
        parts.push(notice);
    }
    if consumed < envelope.total {
        parts.push(format!(
            "More results remain: repeat this search with offset {consumed}, or narrow your query."
        ));
    }
    if oversized_count > 0 {
        parts.push(
            "`oversized` definitions exceed the 32 KiB response budget and were not truncated."
                .into(),
        );
    }
    metadata_notices(envelope, &mut parts);
    if returned > 0 {
        parts.push("Call returned tools with call_tool.".into());
    }
    (!parts.is_empty()).then(|| parts.join(" "))
}

fn serialize_page(
    envelope: &PageEnvelope,
    hits: &[Value],
    oversized: &[String],
    consumed: usize,
) -> Result<String, ToolError> {
    let mut map = serde_json::Map::new();
    map.insert("hits".into(), Value::Array(hits.to_vec()));
    map.insert("total".into(), json!(envelope.total));
    map.insert("returned".into(), json!(hits.len()));
    let omitted = envelope.total.saturating_sub(consumed);
    if omitted > 0 {
        map.insert("next_offset".into(), json!(consumed));
        map.insert("omitted".into(), json!(omitted));
    }
    if !oversized.is_empty() {
        map.insert("oversized".into(), json!(oversized));
    }
    if !envelope.not_found.is_empty() {
        map.insert("not_found".into(), json!(envelope.not_found));
    }
    if !envelope.visible.is_empty() {
        map.insert("visible".into(), json!(envelope.visible));
    }
    if !envelope.omit_notice
        && let Some(notice) = build_notice(envelope, hits.len(), consumed, oversized.len())
    {
        map.insert("notice".into(), json!(notice));
    }
    serde_json::to_string(&Value::Object(map))
        .map_err(|error| ToolError(format!("Failed to serialize tool_search response: {error}")))
}

fn fit_metadata_to_budget(
    envelope: &mut PageEnvelope,
    start: usize,
    has_matches: bool,
) -> Result<(), ToolError> {
    let target = if has_matches {
        MAX_RESULT_BYTES.saturating_sub(METADATA_HEADROOM_BYTES)
    } else {
        MAX_RESULT_BYTES
    };
    while serialize_page(envelope, &[], &[], start)?.len() > target {
        if !envelope.pop_metadata() {
            break;
        }
    }
    Ok(())
}

fn truncate_oversized_name(
    envelope: &PageEnvelope,
    name: &str,
    consumed: usize,
) -> Result<(String, String), ToolError> {
    let mut end = name.len().min(MAX_RESULT_BYTES);
    while end > 0 {
        while !name.is_char_boundary(end) {
            end -= 1;
        }
        let candidate = format!("{}...", &name[..end]);
        let probe = [candidate.clone()];
        let payload = serialize_page(envelope, &[], &probe, consumed + 1)?;
        if payload.len() <= MAX_RESULT_BYTES {
            return Ok((candidate, payload));
        }
        end /= 2;
    }
    let fallback = "...".to_owned();
    let payload = serialize_page(envelope, &[], std::slice::from_ref(&fallback), consumed + 1)?;
    Ok((fallback, payload))
}

struct PageBuilder<'a> {
    envelope: &'a mut PageEnvelope,
    start: usize,
    hits: Vec<Value>,
    found: Vec<String>,
    oversized: Vec<String>,
    consumed: usize,
    last_payload: Option<String>,
}

impl<'a> PageBuilder<'a> {
    fn new(envelope: &'a mut PageEnvelope, start: usize) -> Self {
        Self {
            envelope,
            start,
            hits: Vec::new(),
            found: Vec::new(),
            oversized: Vec::new(),
            consumed: start,
            last_payload: None,
        }
    }

    fn serialize_next(&self) -> Result<String, ToolError> {
        serialize_page(
            self.envelope,
            &self.hits,
            &self.oversized,
            self.consumed + 1,
        )
    }

    fn fits_bare(&self, sole: &Value) -> Result<bool, ToolError> {
        let bare = self.envelope.bare_required();
        let payload = serialize_page(&bare, std::slice::from_ref(sole), &[], self.consumed + 1)?;
        Ok(payload.len() <= MAX_RESULT_BYTES)
    }

    fn fits_as_sole_item(&self, sole: &Value) -> Result<bool, ToolError> {
        if self.consumed == self.start {
            return Ok(false);
        }
        self.fits_bare(sole)
    }

    fn trim_metadata_for_first_hit(&mut self) -> Result<Option<String>, ToolError> {
        if self.consumed != self.start || !self.envelope.has_trimmable_envelope() {
            return Ok(None);
        }
        if !self.fits_bare(&self.hits[0])? {
            return Ok(None);
        }
        while self.envelope.pop_metadata() {
            let payload = self.serialize_next()?;
            if payload.len() <= MAX_RESULT_BYTES {
                return Ok(Some(payload));
            }
        }
        if self.envelope.metadata_truncated {
            self.envelope.metadata_truncated = false;
            let payload = self.serialize_next()?;
            if payload.len() <= MAX_RESULT_BYTES {
                return Ok(Some(payload));
            }
        }
        if self.envelope.ignored_select > 0 {
            self.envelope.ignored_select = 0;
            let payload = self.serialize_next()?;
            if payload.len() <= MAX_RESULT_BYTES {
                return Ok(Some(payload));
            }
        }
        if !self.envelope.omit_notice {
            self.envelope.omit_notice = true;
            let payload = self.serialize_next()?;
            if payload.len() <= MAX_RESULT_BYTES {
                return Ok(Some(payload));
            }
        }
        Ok(None)
    }

    fn record_hit(&mut self, name: &str, payload: String) {
        self.found.push(name.to_owned());
        self.last_payload = Some(payload);
        self.consumed += 1;
    }

    fn try_record_oversized(&mut self, name: &str) -> Result<Option<String>, ToolError> {
        self.oversized.push(name.to_owned());
        let payload = self.serialize_next()?;
        if payload.len() <= MAX_RESULT_BYTES {
            return Ok(Some(payload));
        }
        self.oversized.pop();
        if self.consumed > self.start {
            return Ok(None);
        }
        let (truncated, payload) = truncate_oversized_name(self.envelope, name, self.consumed)?;
        self.oversized.push(truncated);
        Ok(Some(payload))
    }

    fn try_fit_hit(&mut self, candidate: &Candidate) -> Result<bool, ToolError> {
        self.hits.push(candidate_hit_value(candidate));
        let payload = self.serialize_next()?;
        if payload.len() <= MAX_RESULT_BYTES {
            self.record_hit(&candidate.spec.name, payload);
            return Ok(true);
        }
        if let Some(payload) = self.trim_metadata_for_first_hit()? {
            self.record_hit(&candidate.spec.name, payload);
            return Ok(true);
        }
        Ok(false)
    }

    fn try_push(&mut self, candidate: &Candidate) -> Result<bool, ToolError> {
        if self.try_fit_hit(candidate)? {
            return Ok(true);
        }
        if let Some(sole) = self.hits.pop()
            && self.fits_as_sole_item(&sole)?
        {
            return Ok(false);
        }
        let Some(payload) = self.try_record_oversized(&candidate.spec.name)? else {
            return Ok(false);
        };
        self.last_payload = Some(payload);
        self.consumed += 1;
        Ok(true)
    }

    fn finish(self) -> Result<PagedResult, ToolError> {
        let text = match self.last_payload {
            Some(payload) => payload,
            None => serialize_page(self.envelope, &self.hits, &self.oversized, self.consumed)?,
        };
        Ok(PagedResult {
            text,
            found: self.found,
            oversized: self.oversized,
            consumed: self.consumed,
        })
    }
}

fn paginate_matches(
    matches: &[&Candidate],
    offset: usize,
    page_size: usize,
    envelope: &mut PageEnvelope,
) -> Result<PagedResult, ToolError> {
    let start = offset.min(matches.len());
    let page_end = matches.len().min(start.saturating_add(page_size));
    let mut page = PageBuilder::new(envelope, start);
    for candidate in &matches[start..page_end] {
        if !page.try_push(candidate)? {
            break;
        }
    }
    page.finish()
}

fn build_details(envelope: &PageEnvelope, paged: &PagedResult) -> Value {
    let mut map = serde_json::Map::new();
    map.insert("found".into(), json!(paged.found));
    map.insert("visible".into(), json!(envelope.visible));
    map.insert("not_found".into(), json!(envelope.not_found));
    map.insert("total".into(), json!(envelope.total));
    map.insert("returned".into(), json!(paged.found.len()));
    let omitted = envelope.total.saturating_sub(paged.consumed);
    if omitted > 0 {
        map.insert("next_offset".into(), json!(paged.consumed));
        map.insert("omitted".into(), json!(omitted));
    }
    if !paged.oversized.is_empty() {
        map.insert("oversized".into(), json!(paged.oversized));
    }
    Value::Object(map)
}

#[async_trait]
impl Tool for SearchTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }
    fn concurrency(&self, _: &Value) -> Concurrency {
        Concurrency::Shared
    }

    async fn run(&self, call: ToolCall, ctx: ToolContext) -> Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError("Operation aborted".into()));
        }
        let mut snapshot = self.state.snapshot();
        if !snapshot.enabled {
            return Ok(ToolOutput {
                details: Some(json!({"found":[], "visible":[], "not_found":[]})),
                ..ToolOutput::text("All tools are already in your tool list; call them directly.")
            });
        }
        if let Some(live_tools) = ctx
            .invoker
            .as_ref()
            .and_then(|invoker| invoker.live_tools())
        {
            let (candidates, direct) = partition_for_visible(&live_tools, &snapshot.visible);
            if !same_catalog(&snapshot, &candidates, &direct) {
                snapshot = self
                    .state
                    .publish(true, candidates, direct, snapshot.visible.clone());
            }
        }
        let request = parse_search_request(&call.arguments)?;
        let cursor_key = CursorKey::from_query(&request.query);
        let resolved = resolve_search(&self.state, &snapshot, &request, &ctx.cancel)?;
        if request.offset > 0 && self.state.take_stale_cursor(&cursor_key, snapshot.version) {
            let total = resolved.matches.len();
            let mut body = serde_json::Map::new();
            body.insert("hits".into(), json!([]));
            body.insert("total".into(), json!(total));
            body.insert("returned".into(), json!(0));
            body.insert("catalog_changed".into(), json!(true));
            if total > 0 {
                body.insert("next_offset".into(), json!(0));
                body.insert("omitted".into(), json!(total));
            }
            body.insert(
                "notice".into(),
                json!("The available tool catalog changed since the previous page; repeat this search with offset 0 to avoid skipping tools."),
            );
            let text = serde_json::to_string(&Value::Object(body)).map_err(|error| {
                ToolError(format!("Failed to serialize tool_search response: {error}"))
            })?;
            let mut details = serde_json::Map::new();
            details.insert("found".into(), json!([]));
            details.insert("visible".into(), json!(resolved.visible));
            details.insert("not_found".into(), json!(resolved.not_found));
            details.insert("total".into(), json!(total));
            details.insert("returned".into(), json!(0));
            details.insert("catalog_changed".into(), json!(true));
            if total > 0 {
                details.insert("next_offset".into(), json!(0));
                details.insert("omitted".into(), json!(total));
            }
            return Ok(ToolOutput {
                details: Some(Value::Object(details)),
                ..ToolOutput::text(text)
            });
        }
        let start = request.offset.min(resolved.matches.len());
        let mut envelope = PageEnvelope {
            total: resolved.matches.len(),
            offset: request.offset,
            is_keyword: resolved.is_keyword,
            empty_select: resolved.empty_select,
            ignored_select: resolved.ignored_select,
            visible: resolved.visible,
            not_found: resolved.not_found,
            metadata_truncated: false,
            omit_notice: false,
        };
        fit_metadata_to_budget(&mut envelope, start, start < resolved.matches.len())?;
        let paged = paginate_matches(
            &resolved.matches,
            request.offset,
            resolved.page_size,
            &mut envelope,
        )?;
        self.state.record_cursor(
            cursor_key,
            snapshot.version,
            paged.consumed < envelope.total,
        );
        Ok(ToolOutput {
            details: Some(build_details(&envelope, &paged)),
            ..ToolOutput::text(paged.text)
        })
    }
}

struct CallTool {
    spec: ToolSpec,
    state: Arc<State>,
}

#[async_trait]
impl Tool for CallTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }
    fn concurrency(&self, _: &Value) -> Concurrency {
        Concurrency::Delegated
    }

    async fn run(&self, call: ToolCall, mut ctx: ToolContext) -> Result<ToolOutput, ToolError> {
        let invoker = ctx
            .invoker
            .clone()
            .ok_or_else(|| ToolError("Tool invocation is unavailable.".into()))?;
        let name = call.arguments["name"]
            .as_str()
            .ok_or_else(|| ToolError("name must be a string".into()))?;
        let Some(tool) = invoker.get(name) else {
            return Ok(failure(format!(
                "Unknown tool {name}; use tool_search to find tools."
            )));
        };
        let is_deferred_candidate = !tool.deferrable()
            && self
                .state
                .snapshot()
                .candidates
                .iter()
                .any(|candidate| candidate.spec.name == name);
        if !tool.deferrable() && !is_deferred_candidate {
            return Ok(failure(format!(
                "{name} is in your tool list; call it directly."
            )));
        }
        let arguments = call
            .arguments
            .get("arguments")
            .cloned()
            .unwrap_or_else(|| json!({}));
        if !arguments.is_object() {
            return Err(ToolError("arguments must be an object".into()));
        }
        let child = ToolCall {
            id: format!("{}.1", call.id),
            name: name.into(),
            arguments,
            opaque: None,
        };
        let updates = ctx.updates.clone();
        ctx.updates = Arc::new(move |mut update| {
            update.call_id = call.id.clone();
            updates(update);
        });
        let mut output = invoker.invoke(child, ctx).await;
        if output.is_error {
            for content in &mut output.content {
                if let Content::Text { text, .. } = content
                    && text.starts_with(&format!("Validation failed for tool \"{name}\":"))
                {
                    text.push_str(&format!("\n\nParameters:\n{}", tool.spec().input_schema));
                    break;
                }
            }
        }
        Ok(output)
    }
}

fn failure(text: String) -> ToolOutput {
    ToolOutput {
        is_error: true,
        ..ToolOutput::text(text)
    }
}

#[cfg(test)]
mod tests;
