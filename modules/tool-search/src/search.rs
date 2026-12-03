use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::Bound;
use tiechui_plugin_api::{CancellationToken, ToolError, model::ToolSpec, serde_json::Value};

fn cjk(c: char) -> bool {
    matches!(c as u32, 0x3400..=0x9fff | 0xf900..=0xfaff | 0x20000..=0x323af | 0x3040..=0x30ff | 0xac00..=0xd7af)
}

fn tokens(text: &str) -> Vec<String> {
    let chars: Vec<_> = text.chars().collect();
    let mut result = Vec::new();
    let mut word = String::new();
    let mut index = 0;
    while index < chars.len() {
        let c = chars[index];
        if cjk(c) {
            if !word.is_empty() {
                result.push(std::mem::take(&mut word));
            }
            let start = index;
            while index < chars.len() && cjk(chars[index]) {
                index += 1;
            }
            if index - start == 1 {
                result.push(c.to_string());
            }
            for pair in chars[start..index].windows(2) {
                result.push(pair.iter().collect());
            }
            continue;
        }
        if c.is_ascii_alphanumeric() {
            if c.is_ascii_uppercase()
                && !word.is_empty()
                && (index > 0 && chars[index - 1].is_ascii_lowercase()
                    || chars.get(index + 1).is_some_and(char::is_ascii_lowercase))
            {
                result.push(std::mem::take(&mut word));
            }
            word.push(c.to_ascii_lowercase());
        } else if !word.is_empty() {
            result.push(std::mem::take(&mut word));
        }
        index += 1;
    }
    if !word.is_empty() {
        result.push(word);
    }
    result
}

fn parameters(schema: &Value, text: &mut String) {
    match schema {
        Value::Object(object) => {
            for (key, value) in object {
                if key == "description"
                    && let Some(description) = value.as_str()
                {
                    text.push(' ');
                    text.push_str(description);
                } else if key == "properties"
                    && let Some(properties) = value.as_object()
                {
                    for (name, schema) in properties {
                        text.push(' ');
                        text.push_str(name);
                        parameters(schema, text);
                    }
                } else {
                    parameters(value, text);
                }
            }
        }
        Value::Array(array) => {
            for value in array {
                parameters(value, text);
            }
        }
        _ => {}
    }
}

struct TermPostings {
    idf: f64,
    docs: Vec<(usize, usize)>,
}

pub(super) struct Bm25Index {
    names: Vec<String>,
    doc_norms: Vec<f64>,
    exact_names: HashMap<String, Vec<usize>>,
    name_postings: BTreeMap<String, Vec<usize>>,
    postings: HashMap<String, TermPostings>,
}

pub(super) struct CatalogIndex {
    deferred: Bm25Index,
    direct: Bm25Index,
}

impl CatalogIndex {
    pub(super) fn build(
        deferred: &[&ToolSpec],
        direct: &[&ToolSpec],
        cancel: &CancellationToken,
    ) -> Result<Self, ToolError> {
        Ok(Self {
            deferred: Bm25Index::build(deferred, cancel)?,
            direct: Bm25Index::build(direct, cancel)?,
        })
    }

    pub(super) fn search(
        &self,
        query: &str,
        direct_limit: usize,
        cancel: &CancellationToken,
    ) -> Result<(Vec<String>, Vec<String>), ToolError> {
        Ok((
            self.deferred.search_all(query, cancel)?,
            self.direct.search(query, direct_limit, cancel)?,
        ))
    }
}

impl Bm25Index {
    pub(super) fn build(
        specs: &[&ToolSpec],
        cancel: &CancellationToken,
    ) -> Result<Self, ToolError> {
        if cancel.is_cancelled() {
            return Err(ToolError("Operation aborted".into()));
        }
        let mut names = Vec::with_capacity(specs.len());
        let mut doc_lengths = Vec::with_capacity(specs.len());
        let mut exact_names = HashMap::<String, Vec<usize>>::new();
        let mut name_postings = BTreeMap::<String, Vec<usize>>::new();
        let mut raw_postings = HashMap::<String, Vec<(usize, usize)>>::new();

        for (doc_id, spec) in specs.iter().enumerate() {
            if cancel.is_cancelled() {
                return Err(ToolError("Operation aborted".into()));
            }
            names.push(spec.name.clone());
            exact_names
                .entry(spec.name.to_ascii_lowercase())
                .or_default()
                .push(doc_id);
            index_name_terms(&spec.name, doc_id, &mut name_postings);
            doc_lengths.push(index_body(spec, doc_id, &mut raw_postings));
        }

        let doc_count = specs.len();
        let average = doc_lengths.iter().sum::<usize>() as f64 / doc_count.max(1) as f64;
        let avg_norm = average.max(1.0);
        let doc_norms = doc_lengths
            .into_iter()
            .map(|length| 1.2 * (0.25 + 0.75 * length as f64 / avg_norm))
            .collect();
        let postings = finalize_postings(raw_postings, doc_count);

        Ok(Self {
            names,
            doc_norms,
            exact_names,
            name_postings,
            postings,
        })
    }

    pub(super) fn search_all(
        &self,
        query: &str,
        cancel: &CancellationToken,
    ) -> Result<Vec<String>, ToolError> {
        if cancel.is_cancelled() {
            return Err(ToolError("Operation aborted".into()));
        }
        if self.names.is_empty() {
            return Ok(Vec::new());
        }
        let mut scores = HashMap::<usize, f64>::new();
        let trimmed = query.trim().to_ascii_lowercase();
        if let Some(doc_ids) = self.exact_names.get(&trimmed) {
            for &doc_id in doc_ids {
                *scores.entry(doc_id).or_default() += 100.0;
            }
        }
        let query_terms = tokens(query);
        let mut seen = HashSet::<usize>::new();
        for term in &query_terms {
            if cancel.is_cancelled() {
                return Err(ToolError("Operation aborted".into()));
            }
            self.score_name_prefix(term, &mut seen, &mut scores);
            self.score_bm25_term(term, &mut scores);
        }
        let mut ranked: Vec<(&str, f64)> = scores
            .into_iter()
            .map(|(doc_id, score)| (self.names[doc_id].as_str(), score))
            .collect();
        ranked.sort_by(|(a, x), (b, y)| y.total_cmp(x).then_with(|| a.cmp(b)));
        Ok(ranked
            .into_iter()
            .map(|(name, _)| name.to_owned())
            .collect())
    }

    pub(super) fn search(
        &self,
        query: &str,
        limit: usize,
        cancel: &CancellationToken,
    ) -> Result<Vec<String>, ToolError> {
        if cancel.is_cancelled() {
            return Err(ToolError("Operation aborted".into()));
        }
        if limit == 0 {
            return Ok(Vec::new());
        }
        let mut ranked = self.search_all(query, cancel)?;
        ranked.truncate(limit);
        Ok(ranked)
    }

    fn score_name_prefix(
        &self,
        term: &str,
        seen: &mut HashSet<usize>,
        scores: &mut HashMap<usize, f64>,
    ) {
        seen.clear();
        for (name_term, doc_ids) in self
            .name_postings
            .range::<str, _>((Bound::Included(term), Bound::Unbounded))
        {
            if !name_term.starts_with(term) {
                break;
            }
            for &doc_id in doc_ids {
                if seen.insert(doc_id) {
                    *scores.entry(doc_id).or_default() += 2.0;
                }
            }
        }
    }

    fn score_bm25_term(&self, term: &str, scores: &mut HashMap<usize, f64>) {
        let Some(postings) = self.postings.get(term) else {
            return;
        };
        for &(doc_id, tf) in &postings.docs {
            let tf = tf as f64;
            *scores.entry(doc_id).or_default() +=
                postings.idf * tf * 2.2 / (tf + self.doc_norms[doc_id]);
        }
    }
}

fn index_name_terms(name: &str, doc_id: usize, name_postings: &mut BTreeMap<String, Vec<usize>>) {
    let mut name_terms = tokens(name);
    name_terms.sort_unstable();
    name_terms.dedup();
    for term in name_terms {
        name_postings.entry(term).or_default().push(doc_id);
    }
}

fn index_body(
    spec: &ToolSpec,
    doc_id: usize,
    raw_postings: &mut HashMap<String, Vec<(usize, usize)>>,
) -> usize {
    let mut text = format!("{} {}", spec.name, spec.description);
    parameters(&spec.input_schema, &mut text);
    let words = tokens(&text);
    let length = words.len();
    let mut counts = HashMap::<String, usize>::new();
    for word in words {
        *counts.entry(word).or_default() += 1;
    }
    for (term, tf) in counts {
        raw_postings.entry(term).or_default().push((doc_id, tf));
    }
    length
}

fn finalize_postings(
    raw_postings: HashMap<String, Vec<(usize, usize)>>,
    doc_count: usize,
) -> HashMap<String, TermPostings> {
    let doc_count = doc_count as f64;
    raw_postings
        .into_iter()
        .map(|(term, docs)| {
            let df = docs.len() as f64;
            let idf = (1.0 + (doc_count - df + 0.5) / (df + 0.5)).ln();
            (term, TermPostings { idf, docs })
        })
        .collect()
}
