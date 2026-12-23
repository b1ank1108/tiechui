use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use ignore::WalkState;
use ignore::overrides::OverrideBuilder;
use regex::{Regex, RegexBuilder};
use tiechui_protocol::workspace::{SearchGroup, SearchHit, SearchParams, SearchResult};

use crate::{Result, fail, fs, lock};

const MAX_HITS: u32 = 2000;
const MAX_FILE: u64 = 2 << 20;
const MAX_LINE: usize = 1000;

/// Content search over files outside `.gitignore`, in parallel.
pub fn search(root: &Path, params: &SearchParams) -> Result<SearchResult> {
    search_with_home(None, root, params)
}

pub fn search_with_home(
    home: Option<&Path>,
    root: &Path,
    params: &SearchParams,
) -> Result<SearchResult> {
    search_with_home_cancellable(home, root, params, None)
}

fn is_cancelled(cancel: Option<&AtomicBool>) -> bool {
    cancel.is_some_and(|flag| flag.load(Ordering::Relaxed))
}

fn build_search_matcher(params: &SearchParams) -> Result<Regex> {
    let pattern = if params.regex {
        params.query.clone()
    } else {
        regex::escape(&params.query)
    };
    let pattern = if params.whole_word {
        format!(r"\b(?:{pattern})\b")
    } else {
        pattern
    };
    RegexBuilder::new(&pattern)
        .case_insensitive(!params.case_sensitive)
        .build()
        .map_err(|_| crate::Error("Invalid regular expression".into()))
}

fn build_search_overrides(
    root: &Path,
    params: &SearchParams,
) -> Result<ignore::overrides::Override> {
    let mut overrides = OverrideBuilder::new(root);
    for (globs, prefix) in [(&params.include, ""), (&params.exclude, "!")] {
        for glob in globs
            .iter()
            .map(|glob| glob.trim())
            .filter(|glob| !glob.is_empty())
        {
            // A directory matches with its contents, at any depth unless the glob has a `/`.
            let glob = glob.trim_end_matches('/');
            let deep = if glob.contains('/') {
                glob.to_owned()
            } else {
                format!("**/{glob}")
            };
            overrides.add(&format!("{prefix}{glob}"))?;
            overrides.add(&format!("{prefix}{deep}/**"))?;
        }
    }
    Ok(overrides.build()?)
}

fn is_searchable_file(entry: &ignore::DirEntry) -> bool {
    entry.file_type().is_some_and(|kind| kind.is_file())
        && entry.metadata().is_ok_and(|meta| meta.len() <= MAX_FILE)
}

fn search_walk_entry(
    entry: std::result::Result<ignore::DirEntry, ignore::Error>,
    root: &Path,
    matcher: &Regex,
    total: &AtomicU32,
    truncated: &AtomicBool,
    groups: &Mutex<Vec<SearchGroup>>,
    cancel: Option<&AtomicBool>,
) -> WalkState {
    if is_cancelled(cancel) || truncated.load(Ordering::Relaxed) {
        return WalkState::Quit;
    }
    let Ok(entry) = entry else {
        return WalkState::Continue;
    };
    if !is_searchable_file(&entry) {
        return WalkState::Continue;
    }
    if is_cancelled(cancel) {
        return WalkState::Quit;
    }
    let file_hits = std::fs::read(entry.path())
        .ok()
        .and_then(fs::text)
        .map(|text| hits(matcher, &text, total, truncated, cancel))
        .unwrap_or_default();
    if is_cancelled(cancel) {
        return WalkState::Quit;
    }
    if file_hits.is_empty() {
        return WalkState::Continue;
    }
    if let Ok(path) = entry.path().strip_prefix(root) {
        lock(groups).push(SearchGroup {
            path: path
                .to_string_lossy()
                .replace(std::path::MAIN_SEPARATOR, "/"),
            hits: file_hits,
        });
    }
    WalkState::Continue
}

pub fn search_with_home_cancellable(
    home: Option<&Path>,
    root: &Path,
    params: &SearchParams,
    cancel: Option<&AtomicBool>,
) -> Result<SearchResult> {
    if is_cancelled(cancel) {
        return fail("request cancelled");
    }
    if params.query.is_empty() {
        return Ok(SearchResult {
            groups: vec![],
            total: 0,
            truncated: false,
        });
    }
    let matcher = build_search_matcher(params)?;
    let overrides = build_search_overrides(root, params)?;
    let excluded_wt = fs::excluded_managed_worktrees(home, root);
    let groups = Mutex::new(Vec::new());
    let total = AtomicU32::new(0);
    let truncated = AtomicBool::new(false);
    fs::workspace_walk(root, &excluded_wt)
        .overrides(overrides)
        .build_parallel()
        .run(|| {
            Box::new(|entry| {
                search_walk_entry(entry, root, &matcher, &total, &truncated, &groups, cancel)
            })
        });
    if is_cancelled(cancel) {
        return fail("request cancelled");
    }
    let mut groups = groups.into_inner().unwrap_or_else(|e| e.into_inner());
    groups.sort_by(|a, b| a.path.cmp(&b.path));
    let total = total.into_inner();
    Ok(SearchResult {
        groups,
        total,
        truncated: truncated.into_inner(),
    })
}

/// Each hit takes one slot of the shared `MAX_HITS` budget; finding one beyond it marks truncation.
fn hits(
    matcher: &Regex,
    text: &str,
    budget: &AtomicU32,
    truncated: &AtomicBool,
    cancel: Option<&AtomicBool>,
) -> Vec<SearchHit> {
    let utf16 = |s: &str| s.encode_utf16().count() as u32;
    let mut hits = Vec::new();
    for (index, line) in text.lines().enumerate() {
        if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed))
            || truncated.load(Ordering::Relaxed)
        {
            break;
        }
        let mut end = line.len().min(MAX_LINE);
        while !line.is_char_boundary(end) {
            end -= 1;
        }
        let line = &line[..end];
        let ranges: Vec<_> = matcher
            .find_iter(line)
            .filter(|m| !m.is_empty())
            .map(|m| (utf16(&line[..m.start()]), utf16(&line[..m.end()])))
            .collect();
        if !ranges.is_empty() {
            if budget
                .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                    (n < MAX_HITS).then_some(n + 1)
                })
                .is_err()
            {
                truncated.store(true, Ordering::Relaxed);
                break;
            }
            hits.push(SearchHit {
                line: index as u32 + 1,
                text: line.to_owned(),
                ranges,
            });
        }
    }
    hits
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancellable_search_aborts_immediately_when_cancelled() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "needle\n").unwrap();
        let params = SearchParams {
            root: dir.path().to_string_lossy().into_owned(),
            query: "needle".into(),
            regex: false,
            case_sensitive: false,
            whole_word: false,
            include: vec![],
            exclude: vec![],
            request_id: Some("req-1".into()),
        };
        let flag = AtomicBool::new(true);
        let err = search_with_home_cancellable(None, dir.path(), &params, Some(&flag)).unwrap_err();
        assert!(err.0.contains("cancelled"), "unexpected error: {}", err.0);

        flag.store(false, Ordering::Relaxed);
        let ok = search_with_home_cancellable(None, dir.path(), &params, Some(&flag)).unwrap();
        assert_eq!(ok.total, 1);
    }
}
