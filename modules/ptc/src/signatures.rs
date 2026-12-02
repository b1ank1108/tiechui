use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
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
const STRUCTURAL_KEYS: [&str; 6] = [
    "type",
    "properties",
    "additionalProperties",
    "required",
    "items",
    "prefixItems",
];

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
        let mut entries = Vec::new();
        let mut unrepresentable_count = 0usize;
        for tool in visible.into_values() {
            match ToolEntry::from_tool(tool.as_ref()) {
                Some(entry) => entries.push(entry),
                None => unrepresentable_count += 1,
            }
        }
        let block = render_catalog(&entries, unrepresentable_count, deferred_count);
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

struct BudgetExceeded;

struct WorkBudget {
    remaining_nodes: usize,
    remaining_bytes: usize,
}

impl WorkBudget {
    fn new() -> Self {
        Self {
            remaining_nodes: MAX_NODES,
            remaining_bytes: MAX_TOOL_BYTES,
        }
    }

    fn take_node(&mut self) -> Result<(), BudgetExceeded> {
        self.remaining_nodes = self.remaining_nodes.checked_sub(1).ok_or(BudgetExceeded)?;
        Ok(())
    }

    fn check_nodes(&self, needed: usize) -> Result<(), BudgetExceeded> {
        if needed > self.remaining_nodes {
            Err(BudgetExceeded)
        } else {
            Ok(())
        }
    }

    fn charge_bytes(&mut self, bytes: usize) -> Result<(), BudgetExceeded> {
        self.remaining_bytes = self
            .remaining_bytes
            .checked_sub(bytes)
            .ok_or(BudgetExceeded)?;
        Ok(())
    }
}

trait RefValue: Clone {
    fn charge_cached(&self, budget: &mut WorkBudget) -> Result<(), BudgetExceeded>;
    fn fallback(budget: &mut WorkBudget) -> Result<Self, BudgetExceeded>;
}

impl RefValue for bool {
    fn charge_cached(&self, _budget: &mut WorkBudget) -> Result<(), BudgetExceeded> {
        Ok(())
    }

    fn fallback(_budget: &mut WorkBudget) -> Result<Self, BudgetExceeded> {
        Ok(false)
    }
}

impl RefValue for TsType {
    fn charge_cached(&self, budget: &mut WorkBudget) -> Result<(), BudgetExceeded> {
        budget.charge_bytes(self.formatted_len())
    }

    fn fallback(budget: &mut WorkBudget) -> Result<Self, BudgetExceeded> {
        budget.charge_bytes("unknown".len())?;
        Ok(TsType::atom("unknown"))
    }
}

struct RefCache<'a, V> {
    exact: HashMap<&'a str, V>,
    at_depth: HashMap<(&'a str, usize), V>,
}

impl<'a, V: Clone> RefCache<'a, V> {
    fn new() -> Self {
        Self {
            exact: HashMap::new(),
            at_depth: HashMap::new(),
        }
    }

    fn get(&self, ptr: &'a str, depth: usize) -> Option<(V, bool)> {
        if let Some(value) = self.exact.get(ptr) {
            return Some((value.clone(), false));
        }
        self.at_depth
            .get(&(ptr, depth))
            .map(|value| (value.clone(), true))
    }

    fn insert(&mut self, ptr: &'a str, depth: usize, value: V, hit_cycle: bool, hit_depth: bool) {
        if hit_cycle {
            return;
        }
        if hit_depth {
            self.at_depth.insert((ptr, depth), value);
        } else {
            self.exact.insert(ptr, value);
        }
    }
}

struct RefTracker<'a, V> {
    root: &'a Value,
    active_refs: Vec<&'a str>,
    cache: RefCache<'a, V>,
    hit_cycle: bool,
    hit_depth: bool,
}

impl<'a, V: RefValue> RefTracker<'a, V> {
    fn new(root: &'a Value) -> Self {
        Self {
            root,
            active_refs: Vec::new(),
            cache: RefCache::new(),
            hit_cycle: false,
            hit_depth: false,
        }
    }

    fn eval_ref(
        &mut self,
        budget: &mut WorkBudget,
        ptr: &'a str,
        depth: usize,
        eval: impl FnOnce(&mut Self, &mut WorkBudget, &'a Value, usize) -> Result<V, BudgetExceeded>,
    ) -> Result<V, BudgetExceeded> {
        if let Some((cached, hit_depth)) = self.cache.get(ptr, depth) {
            self.hit_depth |= hit_depth;
            cached.charge_cached(budget)?;
            return Ok(cached);
        }
        if self.active_refs.contains(&ptr) {
            self.hit_cycle = true;
            return V::fallback(budget);
        }
        let Some(target) = resolve_local_ref(self.root, ptr) else {
            return V::fallback(budget);
        };
        let (outer_cycle, outer_depth) = (self.hit_cycle, self.hit_depth);
        self.hit_cycle = false;
        self.hit_depth = false;
        self.active_refs.push(ptr);
        let result = eval(self, budget, target, depth + 1);
        self.active_refs.pop();
        let (inner_cycle, inner_depth) = (self.hit_cycle, self.hit_depth);
        self.hit_cycle = outer_cycle | inner_cycle;
        self.hit_depth = outer_depth | inner_depth;
        let value = result?;
        self.cache
            .insert(ptr, depth, value.clone(), inner_cycle, inner_depth);
        Ok(value)
    }
}

struct ToolEntry {
    full: String,
    compact: String,
}

impl ToolEntry {
    fn from_tool(tool: &dyn Tool) -> Option<Self> {
        let spec = tool.spec();
        render_tool_entry(&spec.name, &spec.input_schema, is_mcp_server_tool(tool))
    }
}

#[cfg(test)]
pub(crate) fn render_type(schema: &Value) -> String {
    let mut budget = WorkBudget::new();
    render_schema_with_budget(schema, &mut budget)
        .map(|ty| ty.format())
        .unwrap_or_else(|_| "unknown".into())
}

#[cfg(test)]
pub(crate) fn render_tool_signature(
    name: &str,
    input_schema: &Value,
    is_mcp: bool,
) -> Option<String> {
    render_tool_entry(name, input_schema, is_mcp).map(|entry| entry.full)
}

fn render_tool_entry(name: &str, input_schema: &Value, is_mcp: bool) -> Option<ToolEntry> {
    if name.len() > MAX_TOOL_BYTES {
        return None;
    }
    let target = format_tool_target(name);
    let ret = return_type(is_mcp);
    let mut budget = WorkBudget::new();
    let required = compute_args_required(input_schema, &mut budget);
    let fallback = compact_tool_signature(&target, ret, required);
    let full = try_render_full_signature(&target, ret, required, input_schema, &mut budget);
    match (full, fallback) {
        (Some(full), Some(fb)) => {
            let compact = if full.len() <= fb.len() {
                full.clone()
            } else {
                fb
            };
            Some(ToolEntry { full, compact })
        }
        (Some(full), None) => Some(ToolEntry {
            compact: full.clone(),
            full,
        }),
        (None, Some(fb)) => Some(ToolEntry {
            compact: fb.clone(),
            full: fb,
        }),
        (None, None) => None,
    }
}

fn try_render_full_signature(
    target: &str,
    ret: &str,
    required: bool,
    input_schema: &Value,
    budget: &mut WorkBudget,
) -> Option<String> {
    let param = args_param(required);
    let wrapper_len = target.len() + param.len() + ret.len() + 16;
    budget.charge_bytes(wrapper_len).ok()?;
    let arg_type = render_schema_with_budget(input_schema, budget)
        .ok()?
        .format();
    let full = format!("{target}({param}: {arg_type}): Promise<{ret}>;");
    (full.len() <= MAX_TOOL_BYTES).then_some(full)
}

fn compact_tool_signature(target: &str, ret: &str, required: bool) -> Option<String> {
    let param = args_param(required);
    let compact = format!("{target}({param}: Record<string, unknown>): Promise<{ret}>;");
    (compact.len() <= MAX_TOOL_BYTES).then_some(compact)
}

fn args_param(required: bool) -> &'static str {
    if required { "args" } else { "args?" }
}

fn return_type(is_mcp: bool) -> &'static str {
    if is_mcp { "unknown" } else { "string" }
}

fn render_catalog(
    entries: &[ToolEntry],
    unrepresentable_count: usize,
    deferred_count: usize,
) -> String {
    let deferred = deferred_note(deferred_count);
    let overhead = CATALOG_HEADER.len() + CATALOG_FOOTER.len();
    let has_visible = !entries.is_empty() || unrepresentable_count > 0;
    let deferred_extra = deferred
        .as_ref()
        .map_or(0, |note| note.len() + usize::from(has_visible));
    let body_budget = MAX_CATALOG_BYTES.saturating_sub(overhead + deferred_extra);
    let mut lines = if has_visible {
        select_catalog_lines(entries, unrepresentable_count, body_budget)
    } else {
        Vec::new()
    };
    if let Some(note) = deferred {
        lines.push(note);
    }
    let body = lines.join("\n");
    format!("{CATALOG_HEADER}{body}{CATALOG_FOOTER}")
}

fn select_catalog_lines(
    entries: &[ToolEntry],
    unrepresentable_count: usize,
    budget: usize,
) -> Vec<String> {
    if entries.is_empty() {
        return truncate_compact_entries(entries, unrepresentable_count, budget);
    }
    let omitted_note = (unrepresentable_count > 0).then(|| more_tools_line(unrepresentable_count));
    let omitted_extra = omitted_note.as_ref().map_or(0, |note| 1 + note.len());
    let Some(entries_budget) = budget.checked_sub(omitted_extra) else {
        return truncate_compact_entries(entries, unrepresentable_count, budget);
    };
    let mut lines = if joined_len(entries.iter().map(|entry| entry.full.len())) <= entries_budget {
        entries.iter().map(|entry| entry.full.clone()).collect()
    } else {
        let compact_total = joined_len(entries.iter().map(|entry| entry.compact.len()));
        if compact_total <= entries_budget {
            upgrade_compact_entries(entries, compact_total, entries_budget)
        } else {
            return truncate_compact_entries(entries, unrepresentable_count, budget);
        }
    };
    if let Some(note) = omitted_note {
        lines.push(note);
    }
    lines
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

fn truncate_compact_entries(
    entries: &[ToolEntry],
    unrepresentable_count: usize,
    budget: usize,
) -> Vec<String> {
    let mut lines = Vec::new();
    let mut used = 0;
    for (idx, entry) in entries.iter().enumerate() {
        let remaining_after = (entries.len() - idx - 1) + unrepresentable_count;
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
    let omitted = (entries.len() - lines.len()) + unrepresentable_count;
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

#[derive(Clone)]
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

    fn formatted_len(&self) -> usize {
        match self {
            Self::Atom(text) => text.len(),
            Self::Union(items) => {
                let body: usize = items.iter().map(Self::formatted_len).sum();
                body + items.len().saturating_sub(1) * 3
            }
            Self::Intersection(items) => {
                let body: usize = items
                    .iter()
                    .map(|item| {
                        item.formatted_len() + usize::from(matches!(item, Self::Union(_))) * 2
                    })
                    .sum();
                body + items.len().saturating_sub(1) * 3
            }
        }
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

fn render_schema_with_budget(
    schema: &Value,
    budget: &mut WorkBudget,
) -> Result<TsType, BudgetExceeded> {
    let mut refs = RefTracker::new(schema);
    RenderCtx {
        refs: &mut refs,
        budget,
    }
    .render_schema(schema, 0)
}

struct RenderCtx<'a, 'b> {
    refs: &'b mut RefTracker<'a, TsType>,
    budget: &'b mut WorkBudget,
}

impl<'a> RenderCtx<'a, '_> {
    fn atom(&mut self, text: &str) -> Result<TsType, BudgetExceeded> {
        self.budget.charge_bytes(text.len())?;
        Ok(TsType::atom(text))
    }

    fn union(&mut self, items: Vec<TsType>) -> Result<TsType, BudgetExceeded> {
        let ty = TsType::union(items);
        if let TsType::Union(ref members) = ty {
            self.budget
                .charge_bytes(members.len().saturating_sub(1) * 3)?;
        }
        Ok(ty)
    }

    fn intersect(&mut self, items: Vec<TsType>) -> Result<TsType, BudgetExceeded> {
        let ty = TsType::intersection(items);
        if let TsType::Intersection(ref members) = ty {
            let parens = members
                .iter()
                .filter(|item| matches!(item, TsType::Union(_)))
                .count();
            self.budget
                .charge_bytes(members.len().saturating_sub(1) * 3 + parens * 2)?;
        }
        Ok(ty)
    }

    fn array_of(&mut self, elem: TsType) -> Result<TsType, BudgetExceeded> {
        let extra = match elem {
            TsType::Atom(_) => 2,
            _ => 4,
        };
        self.budget.charge_bytes(extra)?;
        Ok(TsType::array_of(elem))
    }

    fn render_schema(&mut self, schema: &'a Value, depth: usize) -> Result<TsType, BudgetExceeded> {
        self.budget.take_node()?;
        if depth > MAX_DEPTH {
            self.refs.hit_depth = true;
            return self.atom("unknown");
        }
        match schema {
            Value::Bool(true) => self.atom("unknown"),
            Value::Bool(false) => self.atom("never"),
            Value::Object(obj) => self.render_object_schema(obj, depth),
            _ => self.atom("unknown"),
        }
    }

    fn render_object_schema(
        &mut self,
        obj: &'a Map<String, Value>,
        depth: usize,
    ) -> Result<TsType, BudgetExceeded> {
        let mut parts = Vec::new();
        if let Some(ptr) = obj.get("$ref").and_then(Value::as_str) {
            parts.push(self.render_ref(ptr, depth)?);
        }
        let has_value_constraint = self.push_value_constraint(obj, depth, &mut parts)?;
        if !has_value_constraint && has_structural_keywords(obj) {
            parts.push(self.render_structural(obj, depth)?);
        }
        self.push_combinators(obj, depth, &mut parts)?;
        if parts.is_empty() {
            self.atom("unknown")
        } else {
            self.intersect(parts)
        }
    }

    fn push_value_constraint(
        &mut self,
        obj: &'a Map<String, Value>,
        depth: usize,
        parts: &mut Vec<TsType>,
    ) -> Result<bool, BudgetExceeded> {
        if let Some(value) = obj.get("const") {
            parts.push(TsType::atom(self.render_literal(value, depth)?));
            return Ok(true);
        }
        if let Some(values) = obj.get("enum").and_then(Value::as_array) {
            parts.push(self.render_enum(values, depth)?);
            return Ok(true);
        }
        Ok(false)
    }

    fn render_ref(&mut self, ptr: &'a str, depth: usize) -> Result<TsType, BudgetExceeded> {
        self.refs.eval_ref(
            self.budget,
            ptr,
            depth,
            |refs, budget, target, next_depth| {
                RenderCtx { refs, budget }.render_schema(target, next_depth)
            },
        )
    }

    fn push_combinators(
        &mut self,
        obj: &'a Map<String, Value>,
        depth: usize,
        parts: &mut Vec<TsType>,
    ) -> Result<(), BudgetExceeded> {
        if let Some(items) = obj.get("allOf").and_then(Value::as_array) {
            self.budget.check_nodes(items.len())?;
            for item in items {
                parts.push(self.render_schema(item, depth + 1)?);
            }
        }
        for key in ["anyOf", "oneOf"] {
            if let Some(items) = obj.get(key).and_then(Value::as_array) {
                parts.push(self.render_union_branch(items, depth)?);
            }
        }
        Ok(())
    }

    fn render_union_branch(
        &mut self,
        items: &'a [Value],
        depth: usize,
    ) -> Result<TsType, BudgetExceeded> {
        if items.is_empty() {
            return self.atom("unknown");
        }
        self.budget.check_nodes(items.len())?;
        let mut rendered = Vec::with_capacity(items.len());
        for item in items {
            rendered.push(self.render_schema(item, depth + 1)?);
        }
        self.union(rendered)
    }

    fn render_structural(
        &mut self,
        obj: &'a Map<String, Value>,
        depth: usize,
    ) -> Result<TsType, BudgetExceeded> {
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
    ) -> Result<TsType, BudgetExceeded> {
        match kind {
            "string" => self.atom("string"),
            "number" | "integer" => self.atom("number"),
            "boolean" => self.atom("boolean"),
            "null" => self.atom("null"),
            "array" => self.render_array(obj, depth),
            "object" => self.render_object(obj, depth),
            _ => self.atom("unknown"),
        }
    }

    fn render_type_array(
        &mut self,
        kinds: &'a [Value],
        obj: &'a Map<String, Value>,
        depth: usize,
    ) -> Result<TsType, BudgetExceeded> {
        self.budget.check_nodes(kinds.len())?;
        let mut items = Vec::with_capacity(kinds.len());
        for kind in kinds {
            self.budget.take_node()?;
            if let Some(name) = kind.as_str() {
                items.push(self.render_named_type(name, obj, depth)?);
            }
        }
        if items.is_empty() {
            self.atom("unknown")
        } else {
            self.union(items)
        }
    }

    fn render_inferred_type(
        &mut self,
        obj: &'a Map<String, Value>,
        depth: usize,
    ) -> Result<TsType, BudgetExceeded> {
        if ["properties", "additionalProperties", "required"]
            .iter()
            .any(|key| obj.contains_key(*key))
        {
            self.render_object(obj, depth)
        } else if obj.contains_key("items") || obj.contains_key("prefixItems") {
            self.render_array(obj, depth)
        } else {
            self.atom("unknown")
        }
    }

    fn render_array(
        &mut self,
        obj: &'a Map<String, Value>,
        depth: usize,
    ) -> Result<TsType, BudgetExceeded> {
        if let Some(Value::Array(prefix)) = obj.get("prefixItems") {
            return self.render_tuple(prefix, obj.get("items"), depth);
        }
        match obj.get("items") {
            Some(Value::Array(tuple)) => self.render_tuple(tuple, None, depth),
            Some(item_schema) => {
                let elem = self.render_schema(item_schema, depth + 1)?;
                self.array_of(elem)
            }
            None => self.atom("unknown[]"),
        }
    }

    fn render_tuple(
        &mut self,
        items: &'a [Value],
        tail: Option<&'a Value>,
        depth: usize,
    ) -> Result<TsType, BudgetExceeded> {
        self.budget.check_nodes(items.len())?;
        self.budget.charge_bytes(2)?;
        let mut elems = Vec::with_capacity(items.len());
        for (idx, item) in items.iter().enumerate() {
            self.budget.take_node()?;
            self.budget.charge_bytes(usize::from(idx > 0) * 2)?;
            elems.push(self.render_schema(item, depth + 1)?.format());
        }
        if let Some(rest) = self.render_tuple_tail(tail, !elems.is_empty(), depth)? {
            elems.push(rest);
        }
        Ok(TsType::atom(format!("[{}]", elems.join(", "))))
    }

    fn render_tuple_tail(
        &mut self,
        tail: Option<&'a Value>,
        has_prefix: bool,
        depth: usize,
    ) -> Result<Option<String>, BudgetExceeded> {
        let Some(tail_schema) = tail.filter(|value| !matches!(value, Value::Bool(false))) else {
            return Ok(None);
        };
        self.budget.charge_bytes(usize::from(has_prefix) * 2 + 3)?;
        let elem = self.render_schema(tail_schema, depth + 1)?;
        let rest = self.array_of(elem)?.format();
        Ok(Some(format!("...{rest}")))
    }

    fn render_object(
        &mut self,
        obj: &'a Map<String, Value>,
        depth: usize,
    ) -> Result<TsType, BudgetExceeded> {
        let Some(props) = obj
            .get("properties")
            .and_then(Value::as_object)
            .filter(|map| !map.is_empty())
        else {
            return self.render_empty_object(obj.get("additionalProperties"), depth);
        };
        self.budget.check_nodes(props.len())?;
        let required = collect_required_keys(obj, self.budget)?;
        let mut entries: Vec<(&str, &Value)> = props.iter().map(|(k, v)| (k.as_str(), v)).collect();
        entries.sort_unstable_by_key(|(k, _)| *k);
        self.budget.charge_bytes(4)?;
        let mut fields = self.render_object_fields(entries, &required, depth)?;
        if let Some(index_sig) =
            self.render_index_signature(obj.get("additionalProperties"), depth)?
        {
            fields.push(index_sig);
        }
        Ok(TsType::atom(format!("{{ {} }}", fields.join("; "))))
    }

    fn render_object_fields(
        &mut self,
        entries: Vec<(&str, &'a Value)>,
        required: &HashSet<&str>,
        depth: usize,
    ) -> Result<Vec<String>, BudgetExceeded> {
        let mut fields = Vec::with_capacity(entries.len());
        for (idx, (key, prop)) in entries.into_iter().enumerate() {
            self.budget.take_node()?;
            let formatted_key = format_property_key(key, self.budget.remaining_bytes)?;
            let opt = if required.contains(key) { "" } else { "?" };
            self.budget
                .charge_bytes(usize::from(idx > 0) * 2 + formatted_key.len() + opt.len() + 2)?;
            let ty = self.render_schema(prop, depth + 1)?.format();
            fields.push(format!("{formatted_key}{opt}: {ty}"));
        }
        Ok(fields)
    }

    fn render_empty_object(
        &mut self,
        additional: Option<&'a Value>,
        depth: usize,
    ) -> Result<TsType, BudgetExceeded> {
        match additional {
            Some(Value::Bool(false)) => self.atom("{}"),
            Some(Value::Bool(true)) | None => self.atom("Record<string, unknown>"),
            Some(schema) => {
                self.budget.charge_bytes("Record<string, >".len())?;
                let value_ty = self.render_schema(schema, depth + 1)?.format();
                Ok(TsType::atom(format!("Record<string, {value_ty}>")))
            }
        }
    }

    fn render_index_signature(
        &mut self,
        additional: Option<&'a Value>,
        depth: usize,
    ) -> Result<Option<String>, BudgetExceeded> {
        match additional {
            Some(Value::Bool(true)) => {
                self.budget
                    .charge_bytes(2 + "[key: string]: unknown".len())?;
                Ok(Some("[key: string]: unknown".into()))
            }
            Some(schema @ Value::Object(_)) => {
                self.budget.charge_bytes(2 + "[key: string]: ".len())?;
                let value_ty = self.render_schema(schema, depth + 1)?.format();
                Ok(Some(format!("[key: string]: {value_ty}")))
            }
            _ => Ok(None),
        }
    }

    fn render_enum(&mut self, values: &[Value], depth: usize) -> Result<TsType, BudgetExceeded> {
        if values.is_empty() {
            return self.atom("never");
        }
        self.budget.check_nodes(values.len())?;
        let mut items = Vec::with_capacity(values.len());
        for value in values {
            items.push(TsType::atom(self.render_literal(value, depth + 1)?));
        }
        self.union(items)
    }

    fn render_literal(&mut self, value: &Value, depth: usize) -> Result<String, BudgetExceeded> {
        self.budget.take_node()?;
        if depth > MAX_DEPTH {
            self.refs.hit_depth = true;
            return self.charge_literal("unknown");
        }
        match value {
            Value::Null => self.charge_literal("null"),
            Value::Bool(flag) => self.charge_literal(bool_literal(*flag)),
            Value::Number(num) => self.charge_literal(&num.to_string()),
            Value::String(text) => self.render_literal_string(text),
            Value::Array(items) => self.render_literal_array(items, depth),
            Value::Object(map) => self.render_literal_object(map, depth),
        }
    }

    fn charge_literal(&mut self, text: &str) -> Result<String, BudgetExceeded> {
        self.budget.charge_bytes(text.len())?;
        Ok(text.to_owned())
    }

    fn render_literal_string(&mut self, text: &str) -> Result<String, BudgetExceeded> {
        if text.len().saturating_add(2) > self.budget.remaining_bytes {
            return Err(BudgetExceeded);
        }
        let quoted = serde_json::to_string(text).unwrap_or_else(|_| "string".into());
        self.budget.charge_bytes(quoted.len())?;
        Ok(quoted)
    }

    fn render_literal_array(
        &mut self,
        items: &[Value],
        depth: usize,
    ) -> Result<String, BudgetExceeded> {
        self.budget.check_nodes(items.len())?;
        self.budget.charge_bytes(2)?;
        let mut rendered = Vec::with_capacity(items.len());
        for (idx, item) in items.iter().enumerate() {
            self.budget.charge_bytes(usize::from(idx > 0) * 2)?;
            rendered.push(self.render_literal(item, depth + 1)?);
        }
        Ok(format!("[{}]", rendered.join(", ")))
    }

    fn render_literal_object(
        &mut self,
        map: &Map<String, Value>,
        depth: usize,
    ) -> Result<String, BudgetExceeded> {
        if map.is_empty() {
            return self.charge_literal("{}");
        }
        self.budget.check_nodes(map.len())?;
        self.budget.charge_bytes(4)?;
        let mut entries: Vec<(&str, &Value)> = map.iter().map(|(k, v)| (k.as_str(), v)).collect();
        entries.sort_unstable_by_key(|(k, _)| *k);
        let mut fields = Vec::with_capacity(entries.len());
        for (idx, (key, val)) in entries.into_iter().enumerate() {
            fields.push(self.render_literal_entry(idx, key, val, depth)?);
        }
        Ok(format!("{{ {} }}", fields.join("; ")))
    }

    fn render_literal_entry(
        &mut self,
        idx: usize,
        key: &str,
        val: &Value,
        depth: usize,
    ) -> Result<String, BudgetExceeded> {
        let formatted_key = format_property_key(key, self.budget.remaining_bytes)?;
        self.budget
            .charge_bytes(usize::from(idx > 0) * 2 + formatted_key.len() + 2)?;
        let rendered_val = self.render_literal(val, depth + 1)?;
        Ok(format!("{formatted_key}: {rendered_val}"))
    }
}

fn bool_literal(flag: bool) -> &'static str {
    if flag { "true" } else { "false" }
}

fn has_structural_keywords(obj: &Map<String, Value>) -> bool {
    STRUCTURAL_KEYS.iter().any(|key| obj.contains_key(*key))
}

fn has_non_empty_required(obj: &Map<String, Value>) -> bool {
    obj.get("required")
        .and_then(Value::as_array)
        .is_some_and(|arr| !arr.is_empty())
}

fn collect_required_keys<'a>(
    obj: &'a Map<String, Value>,
    budget: &WorkBudget,
) -> Result<HashSet<&'a str>, BudgetExceeded> {
    let Some(arr) = obj.get("required").and_then(Value::as_array) else {
        return Ok(HashSet::new());
    };
    budget.check_nodes(arr.len())?;
    Ok(arr.iter().filter_map(Value::as_str).collect())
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
    match current {
        Value::Object(map) => {
            if segment.contains('~') {
                let decoded = segment.replace("~1", "/").replace("~0", "~");
                map.get(&decoded)
            } else {
                map.get(segment)
            }
        }
        Value::Array(items) => items.get(segment.parse::<usize>().ok()?),
        _ => None,
    }
}

#[cfg(test)]
pub(crate) fn args_required(schema: &Value) -> bool {
    let mut budget = WorkBudget::new();
    compute_args_required(schema, &mut budget)
}

fn compute_args_required(schema: &Value, budget: &mut WorkBudget) -> bool {
    if schema.as_object().is_some_and(has_non_empty_required) {
        return true;
    }
    let mut refs = RefTracker::new(schema);
    RequiredCtx {
        refs: &mut refs,
        budget,
    }
    .schema_requires_args(schema, 0)
    .unwrap_or(false)
}

struct RequiredCtx<'a, 'b> {
    refs: &'b mut RefTracker<'a, bool>,
    budget: &'b mut WorkBudget,
}

impl<'a> RequiredCtx<'a, '_> {
    fn schema_requires_args(
        &mut self,
        schema: &'a Value,
        depth: usize,
    ) -> Result<bool, BudgetExceeded> {
        self.budget.take_node()?;
        if depth > MAX_DEPTH {
            self.refs.hit_depth = true;
            return Ok(false);
        }
        match schema {
            Value::Bool(flag) => Ok(!*flag),
            Value::Object(obj) => self.object_requires_args(obj, depth),
            _ => Ok(false),
        }
    }

    fn object_requires_args(
        &mut self,
        obj: &'a Map<String, Value>,
        depth: usize,
    ) -> Result<bool, BudgetExceeded> {
        if has_non_empty_required(obj) {
            return Ok(true);
        }
        if let Some(ptr) = obj.get("$ref").and_then(Value::as_str)
            && self.ref_requires_args(ptr, depth)?
        {
            return Ok(true);
        }
        if self.all_of_requires_args(obj, depth)? {
            return Ok(true);
        }
        self.union_branches_require_args(obj, depth)
    }

    fn all_of_requires_args(
        &mut self,
        obj: &'a Map<String, Value>,
        depth: usize,
    ) -> Result<bool, BudgetExceeded> {
        let Some(items) = obj.get("allOf").and_then(Value::as_array) else {
            return Ok(false);
        };
        for item in items {
            if self.schema_requires_args(item, depth + 1)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn union_branches_require_args(
        &mut self,
        obj: &'a Map<String, Value>,
        depth: usize,
    ) -> Result<bool, BudgetExceeded> {
        for key in ["anyOf", "oneOf"] {
            let Some(items) = obj
                .get(key)
                .and_then(Value::as_array)
                .filter(|items| !items.is_empty())
            else {
                continue;
            };
            if self.all_items_require_args(items, depth + 1)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn all_items_require_args(
        &mut self,
        items: &'a [Value],
        depth: usize,
    ) -> Result<bool, BudgetExceeded> {
        for item in items {
            if !self.schema_requires_args(item, depth)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn ref_requires_args(&mut self, ptr: &'a str, depth: usize) -> Result<bool, BudgetExceeded> {
        self.refs.eval_ref(
            self.budget,
            ptr,
            depth,
            |refs, budget, target, next_depth| {
                RequiredCtx { refs, budget }.schema_requires_args(target, next_depth)
            },
        )
    }
}

fn is_js_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    let valid_start = first.is_ascii_alphabetic() || first == '_' || first == '$';
    valid_start && chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '$')
}

fn format_property_key(key: &str, max_bytes: usize) -> Result<String, BudgetExceeded> {
    if key.len() > max_bytes {
        return Err(BudgetExceeded);
    }
    if is_js_identifier(key) {
        return Ok(key.to_owned());
    }
    if key.len().saturating_add(2) > max_bytes {
        return Err(BudgetExceeded);
    }
    Ok(serde_json::to_string(key).unwrap_or_else(|_| "\"\"".to_owned()))
}

fn format_tool_target(name: &str) -> String {
    if is_js_identifier(name) {
        format!("tools.{name}")
    } else {
        let quoted = serde_json::to_string(name).unwrap_or_else(|_| "\"\"".to_owned());
        format!("tools[{quoted}]")
    }
}
