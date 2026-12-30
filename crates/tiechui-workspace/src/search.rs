use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use ignore::WalkState;
use ignore::overrides::{Override, OverrideBuilder};
use regex::{Regex, RegexBuilder};
use tiechui_protocol::workspace::{SearchGroup, SearchHit, SearchParams, SearchResult};

use crate::{Result, fail, fs, lock};

const MAX_HITS: u32 = 2000;
const MAX_FILE: u64 = 2 << 20;
const MAX_LINE: usize = 1000;

struct SingleIncludeDir {
    segments: Vec<String>,
    from_folder_glob: bool,
    root_relative: bool,
}

struct WalkSearchState<'a> {
    root: &'a Path,
    matcher: &'a Regex,
    include_filter: Option<&'a Override>,
    total: AtomicU32,
    truncated: AtomicBool,
    groups: Mutex<Vec<SearchGroup>>,
    cancel: Option<&'a AtomicBool>,
}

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

fn strip_leading_dot_slash(mut glob: &str) -> &str {
    while let Some(rest) = glob.strip_prefix("./") {
        glob = rest.trim_start_matches('/');
    }
    glob
}

fn normalize_root_dot_slash(glob: &str) -> String {
    let (neg, rest) = match glob.strip_prefix('!') {
        Some(rest) => ("!", rest),
        None => ("", glob),
    };
    let stripped = strip_leading_dot_slash(rest);
    if stripped.len() == rest.len() || stripped.is_empty() {
        glob.to_owned()
    } else {
        format!("{neg}/{stripped}")
    }
}

fn is_unsafe_segment(segment: &str) -> bool {
    matches!(segment, "" | "." | ".." | ".git" | ".jj") || (cfg!(windows) && segment.contains('\\'))
}

fn unescape_plain_segment(segment: &str) -> Option<String> {
    let mut out = String::with_capacity(segment.len());
    let mut chars = segment.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            let escaped = chars.next()?;
            if escaped == '/' {
                return None;
            }
            out.push(escaped);
        } else if matches!(ch, '*' | '?' | '[' | ']' | '{' | '}' | '!') {
            return None;
        } else {
            out.push(ch);
        }
    }
    (!is_unsafe_segment(&out)).then_some(out)
}

fn has_non_trailing_slash(glob: &str) -> bool {
    glob.find('/')
        .is_some_and(|idx| !glob[idx + 1..].trim_start_matches('/').is_empty())
}

fn parse_single_include_dir(includes: &[&str]) -> Option<SingleIncludeDir> {
    if includes.len() != 1 || includes[0].starts_with('!') {
        return None;
    }
    let normalized = normalize_root_dot_slash(includes[0]);
    let root_relative = has_non_trailing_slash(&normalized);
    let trimmed = normalized.strip_prefix('/').unwrap_or(&normalized);
    let (body, from_folder_glob) = match trimmed.strip_suffix("/**") {
        Some(rest) => (rest.trim_end_matches('/'), true),
        None => (trimmed.trim_end_matches('/'), false),
    };
    if body.is_empty() {
        return None;
    }
    let segments = body
        .split('/')
        .map(unescape_plain_segment)
        .collect::<Option<Vec<_>>>()?;
    let rel: PathBuf = segments.iter().collect();
    if fs::is_excluded_rel_path(&rel) {
        return None;
    }
    Some(SingleIncludeDir {
        segments,
        from_folder_glob,
        root_relative,
    })
}

fn resolve_real_subdir(root: &Path, segments: &[String]) -> Option<PathBuf> {
    let mut prev_canon = root.canonicalize().ok()?;
    let mut current = root.to_path_buf();
    for segment in segments {
        current.push(segment);
        let meta = std::fs::symlink_metadata(&current).ok()?;
        if !meta.file_type().is_dir() {
            return None;
        }
        let canon = current.canonicalize().ok()?;
        let parent = canon.parent()?;
        if !crate::win_path::paths_equal(parent, &prev_canon) {
            return None;
        }
        prev_canon = canon;
    }
    Some(current)
}

fn add_glob_pattern(
    overrides: &mut OverrideBuilder,
    raw: &str,
    prefix: &str,
) -> Result<(bool, bool)> {
    let normalized = normalize_root_dot_slash(raw);
    if prefix.is_empty() && normalized.starts_with('!') {
        overrides.add(&normalized)?;
        return Ok((false, false));
    }
    let glob = normalized.trim_end_matches('/');
    if glob.is_empty() {
        return Ok((true, false));
    }
    let deep = if glob.contains('/') {
        glob.to_owned()
    } else {
        format!("**/{glob}")
    };
    overrides.add(&format!("{prefix}{glob}"))?;
    overrides.add(&format!("{prefix}{deep}/**"))?;
    Ok((true, true))
}

fn build_glob_overrides(root: &Path, globs: &[String], prefix: &str) -> Result<Option<Override>> {
    let items: Vec<&str> = globs
        .iter()
        .map(|glob| glob.trim())
        .filter(|glob| !glob.is_empty())
        .collect();
    if items.is_empty() {
        return Ok(None);
    }
    let mut overrides = OverrideBuilder::new(root);
    let mut had_positive = false;
    let mut added_positive = false;
    for raw in items {
        let (positive, added) = add_glob_pattern(&mut overrides, raw, prefix)?;
        had_positive |= positive;
        added_positive |= added;
    }
    if prefix.is_empty() && had_positive && !added_positive {
        overrides.add("!*")?;
    }
    Ok(Some(overrides.build()?))
}

fn is_entry_included(entry: &ignore::DirEntry, include_filter: Option<&Override>) -> bool {
    entry.file_type().is_some_and(|kind| kind.is_file())
        && entry.metadata().is_ok_and(|meta| meta.len() <= MAX_FILE)
        && include_filter.is_none_or(|include| !include.matched(entry.path(), false).is_ignore())
}

fn glob_targets_worktree_rel(glob: &str, wt_parts: &[&str]) -> bool {
    if glob.starts_with('!') {
        return false;
    }
    let normalized = normalize_root_dot_slash(glob);
    let trimmed = normalized
        .strip_prefix('/')
        .unwrap_or(&normalized)
        .trim_end_matches("/**")
        .trim_end_matches('/');
    if trimmed.is_empty() {
        return false;
    }
    let parts: Vec<&str> = trimmed.split('/').collect();
    if parts.len() == 1 && !has_non_trailing_slash(&normalized) {
        return !parts[0].contains(['*', '?', '[', ']', '{', '}'])
            && wt_parts.last() == Some(&parts[0]);
    }
    let lit: Vec<&str> = parts
        .iter()
        .copied()
        .take_while(|seg| !seg.contains(['*', '?', '[', ']', '{', '}']))
        .collect();
    if lit.len() >= wt_parts.len() && lit[..wt_parts.len()] == *wt_parts {
        return true;
    }
    parts.first() == Some(&"**") && parts.windows(wt_parts.len()).any(|win| win == wt_parts)
}

fn excluded_search_worktrees(home: Option<&Path>, root: &Path, includes: &[&str]) -> Vec<PathBuf> {
    let mut excluded = fs::excluded_managed_worktrees(home, root);
    let root_res = crate::ports::resolve_existing_prefix(root);
    for wt in fs::nested_linked_worktrees(root) {
        let targeted = crate::win_path::path_strip_prefix(&wt, &root_res)
            .map(|rel| {
                rel.to_string_lossy()
                    .replace(std::path::MAIN_SEPARATOR, "/")
            })
            .is_some_and(|rel| {
                let wt_parts: Vec<&str> = rel.split('/').collect();
                includes
                    .iter()
                    .any(|glob| glob_targets_worktree_rel(glob, &wt_parts))
            });
        if !targeted {
            excluded.push(wt);
        }
    }
    excluded
}

fn search_walk_entry(
    entry: std::result::Result<ignore::DirEntry, ignore::Error>,
    state: &WalkSearchState<'_>,
) -> WalkState {
    if is_cancelled(state.cancel) || state.truncated.load(Ordering::Relaxed) {
        return WalkState::Quit;
    }
    let Ok(entry) = entry else {
        return WalkState::Continue;
    };
    if !is_entry_included(&entry, state.include_filter) {
        return WalkState::Continue;
    }
    let file_hits = std::fs::read(entry.path())
        .ok()
        .and_then(fs::text)
        .map(|text| {
            hits(
                state.matcher,
                &text,
                &state.total,
                &state.truncated,
                state.cancel,
            )
        })
        .unwrap_or_default();
    if is_cancelled(state.cancel) {
        return WalkState::Quit;
    }
    if file_hits.is_empty() {
        return WalkState::Continue;
    }
    if let Ok(path) = entry.path().strip_prefix(state.root) {
        lock(&state.groups).push(SearchGroup {
            path: path
                .to_string_lossy()
                .replace(std::path::MAIN_SEPARATOR, "/"),
            hits: file_hits,
        });
    }
    WalkState::Continue
}

fn run_search_walk(
    mut walker: ignore::WalkBuilder,
    exclude_overrides: Option<&Override>,
    root: &Path,
    matcher: &Regex,
    include_filter: Option<&Override>,
    cancel: Option<&AtomicBool>,
) -> Result<SearchResult> {
    if let Some(overrides) = exclude_overrides {
        walker.overrides(overrides.clone());
    }
    let state = WalkSearchState {
        root,
        matcher,
        include_filter,
        total: AtomicU32::new(0),
        truncated: AtomicBool::new(false),
        groups: Mutex::new(Vec::new()),
        cancel,
    };
    walker
        .build_parallel()
        .run(|| Box::new(|entry| search_walk_entry(entry, &state)));
    if is_cancelled(cancel) {
        return fail("request cancelled");
    }
    let mut groups = state.groups.into_inner().unwrap_or_else(|e| e.into_inner());
    groups.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(SearchResult {
        groups,
        total: state.total.into_inner(),
        truncated: state.truncated.into_inner(),
    })
}

fn run_primary_search(
    root: &Path,
    params: &SearchParams,
    matcher: &Regex,
    exclude_overrides: Option<&Override>,
    direct_subdir: Option<&Path>,
    excluded_wt: &[PathBuf],
    cancel: Option<&AtomicBool>,
) -> Result<SearchResult> {
    if let Some(subdir) = direct_subdir {
        let walker = fs::workspace_walk(root, subdir, excluded_wt);
        return run_search_walk(walker, exclude_overrides, root, matcher, None, cancel);
    }
    let include_filter = build_glob_overrides(root, &params.include, "")?;
    let walker = fs::workspace_walk(root, root, excluded_wt);
    run_search_walk(
        walker,
        exclude_overrides,
        root,
        matcher,
        include_filter.as_ref(),
        cancel,
    )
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
    let exclude_overrides = build_glob_overrides(root, &params.exclude, "!")?;
    let includes: Vec<&str> = params
        .include
        .iter()
        .map(|glob| glob.trim())
        .filter(|glob| !glob.is_empty())
        .collect();
    let single_dir = parse_single_include_dir(&includes);
    let real_subdir = single_dir
        .as_ref()
        .and_then(|dir| resolve_real_subdir(root, &dir.segments));
    let excluded_wt = excluded_search_worktrees(home, root, &includes);
    let direct_subdir = single_dir
        .as_ref()
        .filter(|dir| dir.root_relative)
        .and(real_subdir.as_deref());

    let result = run_primary_search(
        root,
        params,
        &matcher,
        exclude_overrides.as_ref(),
        direct_subdir,
        &excluded_wt,
        cancel,
    )?;

    let fallback_subdir = single_dir
        .as_ref()
        .filter(|dir| !dir.from_folder_glob && result.total == 0 && !result.truncated)
        .and(real_subdir.as_deref());
    if let Some(subdir) = fallback_subdir {
        let walker = fs::workspace_walk_without_gitignore(root, subdir, &excluded_wt);
        return run_search_walk(
            walker,
            exclude_overrides.as_ref(),
            root,
            &matcher,
            None,
            cancel,
        );
    }
    Ok(result)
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
