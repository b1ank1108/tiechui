use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::Arc;
use tiechui_plugin_api::{
    Tool, ToolSpecTransform,
    model::ToolSpec,
    serde_json::{self, Map, Value},
};

pub(crate) const MAX_DEPTH: usize = 8;
pub(crate) const MAX_TOOL_BYTES: usize = 1024;
pub(crate) const MAX_CATALOG_BYTES: usize = 12 * 1024;
const MAX_NODES: usize = 256;
const CATALOG_HEADER: &str = "\n\nAvailable programmatic tools (ALL_TOOLS):\n```ts\n";
const CATALOG_FOOTER: &str = "\n```";

pub(crate) struct SignaturesTransform;

impl ToolSpecTransform for SignaturesTransform {
    fn transform(&self, callable: &[Arc<dyn Tool>], specs: &mut Vec<ToolSpec>) {
        let Some(run_code_idx) = specs.iter().position(|spec| spec.name == "run_code") else {
            return;
        };
        let (visible, deferred_count) = partition_programmatic(callable, specs);
        if visible.is_empty() && deferred_count == 0 {
            return;
        }
        let entries: Vec<ToolEntry> = visible
            .into_values()
            .map(|tool| ToolEntry::from_tool(tool.as_ref()))
            .collect();
        let block = render_catalog(&entries, deferred_count);
        specs[run_code_idx].description.push_str(&block);
    }
}

pub(crate) fn is_mcp_server_tool(tool: &dyn Tool) -> bool {
    tool.source()
        .is_some_and(|source| source.starts_with("MCP server:"))
}

fn partition_programmatic<'a>(
    callable: &'a [Arc<dyn Tool>],
    specs: &[ToolSpec],
) -> (BTreeMap<&'a str, &'a Arc<dyn Tool>>, usize) {
    let visible_names: HashSet<&str> = specs.iter().map(|spec| spec.name.as_str()).collect();
    let mut visible = BTreeMap::new();
    let mut deferred = BTreeSet::new();
    for tool in callable.iter().filter(|tool| tool.programmatic()) {
        let name = tool.spec().name.as_str();
        if visible_names.contains(name) {
            visible.entry(name).or_insert(tool);
        } else {
            deferred.insert(name);
        }
    }
    (visible, deferred.len())
}

struct ToolEntry {
    full: String,
    compact: String,
}

impl ToolEntry {
    fn from_tool(tool: &dyn Tool) -> Self {
        let spec = tool.spec();
        let is_mcp = is_mcp_server_tool(tool);
        let full = render_tool_signature(&spec.name, &spec.input_schema, is_mcp);
        let fallback = compact_tool_signature(&spec.name, is_mcp);
        let compact = if full.len() <= fallback.len() {
            full.clone()
        } else {
            fallback
        };
        Self { full, compact }
    }
}

pub(crate) fn render_type(schema: &Value) -> String {
    let mut ctx = RenderCtx {
        root: schema,
        active_refs: Vec::new(),
        remaining_nodes: MAX_NODES,
    };
    ctx.render_schema(schema, 0).format()
}

pub(crate) fn render_tool_signature(name: &str, input_schema: &Value, is_mcp: bool) -> String {
    let target = format_tool_target(name);
    let ret = return_type(is_mcp);
    let param = if args_required(input_schema) {
        "args"
    } else {
        "args?"
    };
    let arg_type = render_type(input_schema);
    let full = format!("{target}({param}: {arg_type}): Promise<{ret}>;");
    if full.len() <= MAX_TOOL_BYTES {
        full
    } else {
        compact_tool_signature(name, is_mcp)
    }
}

fn compact_tool_signature(name: &str, is_mcp: bool) -> String {
    let target = format_tool_target(name);
    let ret = return_type(is_mcp);
    let compact = format!("{target}(args?: Record<string, unknown>): Promise<{ret}>;");
    truncate_utf8(&compact, MAX_TOOL_BYTES)
}

fn return_type(is_mcp: bool) -> &'static str {
    if is_mcp { "unknown" } else { "string" }
}

fn render_catalog(entries: &[ToolEntry], deferred_count: usize) -> String {
    let deferred = deferred_note(deferred_count);
    let overhead = CATALOG_HEADER.len() + CATALOG_FOOTER.len();
    let deferred_extra = deferred
        .as_ref()
        .map_or(0, |note| note.len() + usize::from(!entries.is_empty()));
    let body_budget = MAX_CATALOG_BYTES.saturating_sub(overhead + deferred_extra);
    let mut lines = if entries.is_empty() {
        Vec::new()
    } else {
        select_catalog_lines(entries, body_budget)
    };
    if let Some(note) = deferred {
        lines.push(note);
    }
    let body = lines.join("\n");
    format!("{CATALOG_HEADER}{body}{CATALOG_FOOTER}")
}

fn select_catalog_lines(entries: &[ToolEntry], budget: usize) -> Vec<String> {
    if joined_len(entries.iter().map(|entry| entry.full.len())) <= budget {
        return entries.iter().map(|entry| entry.full.clone()).collect();
    }
    let compact_total = joined_len(entries.iter().map(|entry| entry.compact.len()));
    if compact_total <= budget {
        return upgrade_compact_entries(entries, compact_total, budget);
    }
    truncate_compact_entries(entries, budget)
}

fn upgrade_compact_entries(entries: &[ToolEntry], mut used: usize, budget: usize) -> Vec<String> {
    entries
        .iter()
        .map(|entry| {
            let extra = entry.full.len() - entry.compact.len();
            if used + extra <= budget {
                used += extra;
                entry.full.clone()
            } else {
                entry.compact.clone()
            }
        })
        .collect()
}

fn truncate_compact_entries(entries: &[ToolEntry], budget: usize) -> Vec<String> {
    let mut lines = Vec::new();
    let mut used = 0;
    for (idx, entry) in entries.iter().enumerate() {
        let remaining_after = entries.len() - idx - 1;
        let sep = usize::from(!lines.is_empty());
        let trailing = if remaining_after > 0 {
            1 + more_tools_line(remaining_after).len()
        } else {
            0
        };
        if used + sep + entry.compact.len() + trailing > budget {
            break;
        }
        used += sep + entry.compact.len();
        lines.push(entry.compact.clone());
    }
    let omitted = entries.len() - lines.len();
    if omitted > 0 {
        let summary = more_tools_line(omitted);
        let sep = usize::from(!lines.is_empty());
        if used + sep + summary.len() <= budget {
            lines.push(summary);
        }
    }
    lines
}

fn joined_len(lens: impl Iterator<Item = usize>) -> usize {
    let mut count = 0usize;
    let mut sum = 0usize;
    for len in lens {
        count += 1;
        sum += len;
    }
    sum + count.saturating_sub(1)
}

fn deferred_note(count: usize) -> Option<String> {
    match count {
        0 => None,
        1 => Some("// 1 deferred tool from tool_search is also callable via tools.<name>.".into()),
        n => Some(format!(
            "// {n} deferred tools from tool_search are also callable via tools.<name>."
        )),
    }
}

fn more_tools_line(count: usize) -> String {
    if count == 1 {
        "// ... +1 more tool".into()
    } else {
        format!("// ... +{count} more tools")
    }
}

enum TsType {
    Atom(String),
    Union(Vec<TsType>),
    Intersection(Vec<TsType>),
}

impl TsType {
    fn atom(text: impl Into<String>) -> Self {
        Self::Atom(text.into())
    }

    fn union(items: Vec<TsType>) -> Self {
        let mut unique = Vec::new();
        let mut seen = BTreeSet::new();
        for item in items {
            Self::push_union_item(item, &mut unique, &mut seen);
        }
        match unique.len() {
            0 => Self::atom("never"),
            1 => unique.pop().unwrap_or_else(|| Self::atom("never")),
            _ => Self::Union(unique),
        }
    }

    fn push_union_item(item: TsType, out: &mut Vec<TsType>, seen: &mut BTreeSet<String>) {
        match item {
            Self::Union(children) => {
                for child in children {
                    Self::push_union_item(child, out, seen);
                }
            }
            other => {
                let key = other.format();
                if key != "never" && seen.insert(key) {
                    out.push(other);
                }
            }
        }
    }

    fn intersection(items: Vec<TsType>) -> Self {
        let mut unique = Vec::new();
        let mut seen = BTreeSet::new();
        for item in items {
            if Self::push_intersection_item(item, &mut unique, &mut seen) {
                return Self::atom("never");
            }
        }
        match unique.len() {
            0 => Self::atom("unknown"),
            1 => unique.pop().unwrap_or_else(|| Self::atom("unknown")),
            _ => Self::Intersection(unique),
        }
    }

    fn push_intersection_item(
        item: TsType,
        out: &mut Vec<TsType>,
        seen: &mut BTreeSet<String>,
    ) -> bool {
        match item {
            Self::Intersection(children) => children
                .into_iter()
                .any(|child| Self::push_intersection_item(child, out, seen)),
            other => {
                let key = other.format();
                if key == "never" {
                    return true;
                }
                if key != "unknown" && seen.insert(key) {
                    out.push(other);
                }
                false
            }
        }
    }

    fn array_of(elem: TsType) -> Self {
        let text = match elem {
            Self::Atom(inner) => format!("{inner}[]"),
            other => format!("({})[]", other.format()),
        };
        Self::Atom(text)
    }

    fn format(&self) -> String {
        match self {
            Self::Atom(text) => text.clone(),
            Self::Union(items) => items
                .iter()
                .map(Self::format)
                .collect::<Vec<_>>()
                .join(" | "),
            Self::Intersection(items) => items
                .iter()
                .map(|item| match item {
                    Self::Union(_) => format!("({})", item.format()),
                    _ => item.format(),
                })
                .collect::<Vec<_>>()
                .join(" & "),
        }
    }
}

struct RenderCtx<'a> {
    root: &'a Value,
    active_refs: Vec<&'a str>,
    remaining_nodes: usize,
}

impl<'a> RenderCtx<'a> {
    fn render_schema(&mut self, schema: &'a Value, depth: usize) -> TsType {
        if depth > MAX_DEPTH || self.remaining_nodes == 0 {
            return TsType::atom("unknown");
        }
        self.remaining_nodes -= 1;
        match schema {
            Value::Bool(true) => TsType::atom("unknown"),
            Value::Bool(false) => TsType::atom("never"),
            Value::Object(obj) => self.render_object_schema(obj, depth),
            _ => TsType::atom("unknown"),
        }
    }

    fn render_object_schema(&mut self, obj: &'a Map<String, Value>, depth: usize) -> TsType {
        if let Some(ptr) = obj.get("$ref").and_then(Value::as_str) {
            return self.render_ref(ptr, depth);
        }
        if let Some(value) = obj.get("const") {
            return TsType::atom(render_literal(value, depth));
        }
        if let Some(values) = obj.get("enum").and_then(Value::as_array) {
            return render_enum(values, depth);
        }
        if let Some(combined) = self.render_combinators(obj, depth) {
            return combined;
        }
        self.render_structural(obj, depth)
    }

    fn render_ref(&mut self, ptr: &'a str, depth: usize) -> TsType {
        if self.active_refs.contains(&ptr) {
            return TsType::atom("unknown");
        }
        let Some(target) = resolve_local_ref(self.root, ptr) else {
            return TsType::atom("unknown");
        };
        self.active_refs.push(ptr);
        let rendered = self.render_schema(target, depth + 1);
        self.active_refs.pop();
        rendered
    }

    fn render_combinators(&mut self, obj: &'a Map<String, Value>, depth: usize) -> Option<TsType> {
        let mut parts = Vec::new();
        if let Some(items) = obj.get("allOf").and_then(Value::as_array) {
            parts.extend(items.iter().map(|item| self.render_schema(item, depth + 1)));
        }
        for key in ["anyOf", "oneOf"] {
            if let Some(items) = obj.get(key).and_then(Value::as_array) {
                parts.push(self.render_union_branch(items, depth));
            }
        }
        if parts.is_empty() {
            return None;
        }
        if ["properties", "additionalProperties", "items", "prefixItems"]
            .iter()
            .any(|key| obj.contains_key(*key))
        {
            parts.insert(0, self.render_structural(obj, depth));
        }
        Some(TsType::intersection(parts))
    }

    fn render_union_branch(&mut self, items: &'a [Value], depth: usize) -> TsType {
        if items.is_empty() {
            return TsType::atom("unknown");
        }
        let rendered = items
            .iter()
            .map(|item| self.render_schema(item, depth + 1))
            .collect();
        TsType::union(rendered)
    }

    fn render_structural(&mut self, obj: &'a Map<String, Value>, depth: usize) -> TsType {
        match obj.get("type") {
            Some(Value::String(kind)) => self.render_named_type(kind, obj, depth),
            Some(Value::Array(kinds)) => self.render_type_array(kinds, obj, depth),
            _ => self.render_inferred_type(obj, depth),
        }
    }

    fn render_named_type(
        &mut self,
        kind: &str,
        obj: &'a Map<String, Value>,
        depth: usize,
    ) -> TsType {
        match kind {
            "string" => TsType::atom("string"),
            "number" | "integer" => TsType::atom("number"),
            "boolean" => TsType::atom("boolean"),
            "null" => TsType::atom("null"),
            "array" => self.render_array(obj, depth),
            "object" => self.render_object(obj, depth),
            _ => TsType::atom("unknown"),
        }
    }

    fn render_type_array(
        &mut self,
        kinds: &'a [Value],
        obj: &'a Map<String, Value>,
        depth: usize,
    ) -> TsType {
        let items: Vec<_> = kinds
            .iter()
            .filter_map(Value::as_str)
            .map(|kind| self.render_named_type(kind, obj, depth))
            .collect();
        if items.is_empty() {
            TsType::atom("unknown")
        } else {
            TsType::union(items)
        }
    }

    fn render_inferred_type(&mut self, obj: &'a Map<String, Value>, depth: usize) -> TsType {
        if ["properties", "additionalProperties", "required"]
            .iter()
            .any(|key| obj.contains_key(*key))
        {
            self.render_object(obj, depth)
        } else if obj.contains_key("items") || obj.contains_key("prefixItems") {
            self.render_array(obj, depth)
        } else {
            TsType::atom("unknown")
        }
    }

    fn render_array(&mut self, obj: &'a Map<String, Value>, depth: usize) -> TsType {
        if let Some(Value::Array(prefix)) = obj.get("prefixItems") {
            return self.render_tuple(prefix, obj.get("items"), depth);
        }
        match obj.get("items") {
            Some(Value::Array(tuple)) => self.render_tuple(tuple, None, depth),
            Some(item_schema) => TsType::array_of(self.render_schema(item_schema, depth + 1)),
            None => TsType::atom("unknown[]"),
        }
    }

    fn render_tuple(
        &mut self,
        items: &'a [Value],
        tail: Option<&'a Value>,
        depth: usize,
    ) -> TsType {
        let mut elems: Vec<String> = items
            .iter()
            .map(|item| self.render_schema(item, depth + 1).format())
            .collect();
        if let Some(tail_schema) = tail.filter(|value| !matches!(value, Value::Bool(false))) {
            let rest = TsType::array_of(self.render_schema(tail_schema, depth + 1)).format();
            elems.push(format!("...{rest}"));
        }
        TsType::atom(format!("[{}]", elems.join(", ")))
    }

    fn render_object(&mut self, obj: &'a Map<String, Value>, depth: usize) -> TsType {
        let Some(props) = obj
            .get("properties")
            .and_then(Value::as_object)
            .filter(|map| !map.is_empty())
        else {
            return self.render_empty_object(obj.get("additionalProperties"), depth);
        };
        let required: HashSet<&str> = obj
            .get("required")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        let mut keys: Vec<&str> = props.keys().map(String::as_str).collect();
        keys.sort_unstable();
        let mut fields: Vec<String> = keys
            .into_iter()
            .filter_map(|key| {
                let prop = props.get(key)?;
                let opt = if required.contains(key) { "" } else { "?" };
                let ty = self.render_schema(prop, depth + 1).format();
                Some(format!("{}{opt}: {ty}", format_property_key(key)))
            })
            .collect();
        if let Some(index_sig) = self.render_index_signature(obj.get("additionalProperties"), depth)
        {
            fields.push(index_sig);
        }
        TsType::atom(format!("{{ {} }}", fields.join("; ")))
    }

    fn render_empty_object(&mut self, additional: Option<&'a Value>, depth: usize) -> TsType {
        match additional {
            Some(Value::Bool(false)) => TsType::atom("{}"),
            Some(Value::Bool(true)) | None => TsType::atom("Record<string, unknown>"),
            Some(schema) => {
                let value_ty = self.render_schema(schema, depth + 1).format();
                TsType::atom(format!("Record<string, {value_ty}>"))
            }
        }
    }

    fn render_index_signature(
        &mut self,
        additional: Option<&'a Value>,
        depth: usize,
    ) -> Option<String> {
        match additional {
            Some(Value::Bool(true)) => Some("[key: string]: unknown".into()),
            Some(schema @ Value::Object(_)) => {
                let value_ty = self.render_schema(schema, depth + 1).format();
                Some(format!("[key: string]: {value_ty}"))
            }
            _ => None,
        }
    }
}

fn render_enum(values: &[Value], depth: usize) -> TsType {
    let items = values
        .iter()
        .map(|value| TsType::atom(render_literal(value, depth + 1)))
        .collect();
    TsType::union(items)
}

fn render_literal(value: &Value, depth: usize) -> String {
    if depth > MAX_DEPTH {
        return "unknown".into();
    }
    match value {
        Value::Null => "null".into(),
        Value::Bool(flag) => flag.to_string(),
        Value::Number(num) => num.to_string(),
        Value::String(text) => serde_json::to_string(text).unwrap_or_else(|_| "string".into()),
        Value::Array(items) => {
            let rendered: Vec<_> = items
                .iter()
                .map(|item| render_literal(item, depth + 1))
                .collect();
            format!("[{}]", rendered.join(", "))
        }
        Value::Object(map) => render_literal_object(map, depth),
    }
}

fn render_literal_object(map: &Map<String, Value>, depth: usize) -> String {
    if map.is_empty() {
        return "{}".into();
    }
    let mut keys: Vec<&str> = map.keys().map(String::as_str).collect();
    keys.sort_unstable();
    let fields: Vec<_> = keys
        .into_iter()
        .filter_map(|key| {
            let val = map.get(key)?;
            Some(format!(
                "{}: {}",
                format_property_key(key),
                render_literal(val, depth + 1)
            ))
        })
        .collect();
    format!("{{ {} }}", fields.join("; "))
}

fn resolve_local_ref<'a>(root: &'a Value, pointer: &str) -> Option<&'a Value> {
    let rest = pointer.strip_prefix('#')?;
    if rest.is_empty() {
        return Some(root);
    }
    let rest = rest.strip_prefix('/')?;
    rest.split('/').try_fold(root, pointer_step)
}

fn pointer_step<'a>(current: &'a Value, segment: &str) -> Option<&'a Value> {
    let decoded = segment.replace("~1", "/").replace("~0", "~");
    match current {
        Value::Object(map) => map.get(&decoded),
        Value::Array(items) => items.get(decoded.parse::<usize>().ok()?),
        _ => None,
    }
}

fn args_required(schema: &Value) -> bool {
    let mut active_refs = Vec::new();
    schema_requires_args(schema, schema, &mut active_refs, 0)
}

fn schema_requires_args<'a>(
    root: &'a Value,
    schema: &'a Value,
    active_refs: &mut Vec<&'a str>,
    depth: usize,
) -> bool {
    if depth > MAX_DEPTH {
        return false;
    }
    match schema {
        Value::Bool(flag) => !*flag,
        Value::Object(obj) => object_schema_requires_args(root, obj, active_refs, depth),
        _ => false,
    }
}

fn object_schema_requires_args<'a>(
    root: &'a Value,
    obj: &'a Map<String, Value>,
    active_refs: &mut Vec<&'a str>,
    depth: usize,
) -> bool {
    if let Some(ptr) = obj.get("$ref").and_then(Value::as_str) {
        return ref_requires_args(root, ptr, active_refs, depth);
    }
    if obj
        .get("required")
        .and_then(Value::as_array)
        .is_some_and(|arr| !arr.is_empty())
    {
        return true;
    }
    if obj
        .get("allOf")
        .and_then(Value::as_array)
        .is_some_and(|items| {
            items
                .iter()
                .any(|item| schema_requires_args(root, item, active_refs, depth + 1))
        })
    {
        return true;
    }
    union_branches_require_args(root, obj, active_refs, depth)
}

fn union_branches_require_args<'a>(
    root: &'a Value,
    obj: &'a Map<String, Value>,
    active_refs: &mut Vec<&'a str>,
    depth: usize,
) -> bool {
    ["anyOf", "oneOf"].iter().any(|key| {
        obj.get(*key)
            .and_then(Value::as_array)
            .filter(|items| !items.is_empty())
            .is_some_and(|items| {
                items
                    .iter()
                    .all(|item| schema_requires_args(root, item, active_refs, depth + 1))
            })
    })
}

fn ref_requires_args<'a>(
    root: &'a Value,
    ptr: &'a str,
    active_refs: &mut Vec<&'a str>,
    depth: usize,
) -> bool {
    if active_refs.contains(&ptr) {
        return false;
    }
    let Some(target) = resolve_local_ref(root, ptr) else {
        return false;
    };
    active_refs.push(ptr);
    let required = schema_requires_args(root, target, active_refs, depth + 1);
    active_refs.pop();
    required
}

fn is_js_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    let valid_start = first.is_ascii_alphabetic() || first == '_' || first == '$';
    valid_start && chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '$')
}

fn format_property_key(key: &str) -> String {
    if is_js_identifier(key) {
        key.to_owned()
    } else {
        serde_json::to_string(key).unwrap_or_else(|_| "\"\"".to_owned())
    }
}

fn format_tool_target(name: &str) -> String {
    if is_js_identifier(name) {
        format!("tools.{name}")
    } else {
        let quoted = serde_json::to_string(name).unwrap_or_else(|_| "\"\"".to_owned());
        format!("tools[{quoted}]")
    }
}

fn truncate_utf8(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let suffix = if max_bytes >= 3 { "..." } else { "" };
    let limit = max_bytes - suffix.len();
    let end = text
        .char_indices()
        .take_while(|(idx, ch)| idx + ch.len_utf8() <= limit)
        .map(|(idx, ch)| idx + ch.len_utf8())
        .last()
        .unwrap_or(0);
    format!("{}{suffix}", &text[..end])
}
