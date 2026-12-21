use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Mutex, OnceLock};

use tiechui_protocol::workspace::{GraphCommit, GraphRef, GraphRefKind, GraphResult};

use super::{command, decode_output};
use crate::{Error, Result, fail, fs, lock};

const MAX_GRAPH_LIMIT: u32 = 500;
const MAX_CACHED_GRAPHS: usize = 4;
const HASH_PREFETCH_EXTRA: usize = 2000;
const LOG_FORMAT: &str = "--format=%H%x00%P%x00%s%x00%B%x00%an%x00%ae%x00%ct";

struct CachedGraphOrder {
    root: PathBuf,
    fingerprint: String,
    hashes: Vec<String>,
    exhausted: bool,
}

fn graph_order_cache() -> &'static Mutex<VecDeque<CachedGraphOrder>> {
    static CACHE: OnceLock<Mutex<VecDeque<CachedGraphOrder>>> = OnceLock::new();
    CACHE.get_or_init(Mutex::default)
}

pub fn graph_with_env(
    root: &Path,
    limit: u32,
    cursor: Option<&str>,
    env: &BTreeMap<String, String>,
) -> Result<GraphResult> {
    let refs = graph_refs(root, env)?;
    let fingerprint = fs::hash(refs.canonical.as_bytes());
    let Some(skip) = page_offset(cursor, &fingerprint)? else {
        return Ok(GraphResult {
            stale: true,
            ..Default::default()
        });
    };
    if refs.entries.is_empty() {
        return Ok(GraphResult::default());
    }
    let limit = limit.clamp(1, MAX_GRAPH_LIMIT);
    let (commits, has_more) = read_page(root, &fingerprint, &refs.entries, skip, limit, env)?;
    Ok(GraphResult {
        cursor: has_more.then(|| format!("{fingerprint}:{}", skip + u64::from(limit))),
        commits,
        has_more,
        stale: false,
    })
}

struct VisibleRefs {
    entries: Vec<(String, String)>,
    canonical: String,
}

fn is_visible_ref(name: &str) -> bool {
    name == "HEAD"
        || name.starts_with("refs/heads/")
        || name.starts_with("refs/remotes/")
        || name.starts_with("refs/tags/")
}

fn graph_refs(root: &Path, env: &BTreeMap<String, String>) -> Result<VisibleRefs> {
    let output = command("git", root, &["show-ref", "--head", "--dereference"], env).output()?;
    if output.status.code() == Some(1) && output.stdout.is_empty() && output.stderr.is_empty() {
        return Ok(VisibleRefs {
            entries: Vec::new(),
            canonical: String::new(),
        });
    }
    let (text, _) = decode_output(output)?;
    parse_show_ref_output(&text)
}

fn parse_show_ref_output(text: &str) -> Result<VisibleRefs> {
    let mut entries: Vec<(String, String)> = Vec::new();
    for line in text.lines() {
        let Some((hash, name)) = line.split_once(' ') else {
            return fail("Unexpected git show-ref output");
        };
        if let Some(base) = name.strip_suffix("^{}") {
            if let Some(last) = entries.last_mut()
                && last.0 == base
            {
                last.1 = hash.to_owned();
            }
            continue;
        }
        if is_visible_ref(name) {
            entries.push((name.to_owned(), hash.to_owned()));
        }
    }
    let mut canonical = String::new();
    for (name, hash) in &entries {
        canonical.push_str(name);
        canonical.push(' ');
        canonical.push_str(hash);
        canonical.push('\n');
    }
    Ok(VisibleRefs { entries, canonical })
}

fn page_offset(cursor: Option<&str>, fingerprint: &str) -> Result<Option<u64>> {
    let Some(cursor) = cursor else {
        return Ok(Some(0));
    };
    let (previous, offset) = cursor
        .split_once(':')
        .ok_or_else(|| Error("无效的提交图游标".into()))?;
    if previous != fingerprint {
        return Ok(None);
    }
    Ok(Some(offset.parse()?))
}

fn graph_ref(full: &str) -> Result<GraphRef> {
    let (kind, name) = if full == "HEAD" {
        (GraphRefKind::Head, full)
    } else if let Some(name) = full.strip_prefix("refs/heads/") {
        (GraphRefKind::Branch, name)
    } else if let Some(name) = full.strip_prefix("refs/remotes/") {
        (GraphRefKind::Remote, name)
    } else if let Some(name) = full.strip_prefix("refs/tags/") {
        (GraphRefKind::Tag, name)
    } else {
        return fail(format!("Unexpected Git ref {full}"));
    };
    Ok(GraphRef {
        kind,
        name: name.into(),
    })
}

fn build_revisions_and_labels(
    entries: &[(String, String)],
) -> Result<(String, HashMap<&str, Vec<GraphRef>>)> {
    let mut revisions = String::new();
    let mut seen_tips = HashSet::new();
    let mut labels = HashMap::<&str, Vec<GraphRef>>::new();
    for (name, hash) in entries {
        if seen_tips.insert(hash.as_str()) {
            revisions.push_str(hash);
            revisions.push('\n');
        }
        labels
            .entry(hash.as_str())
            .or_default()
            .push(graph_ref(name)?);
    }
    Ok((revisions, labels))
}

fn read_page(
    root: &Path,
    fingerprint: &str,
    entries: &[(String, String)],
    skip: u64,
    limit: u32,
    env: &BTreeMap<String, String>,
) -> Result<(Vec<GraphCommit>, bool)> {
    let (revisions, labels) = build_revisions_and_labels(entries)?;
    if skip == 0 {
        return read_first_page(root, &revisions, labels, limit, env);
    }
    let skip_usize = usize::try_from(skip).unwrap_or(usize::MAX);
    read_cached_page(
        root,
        fingerprint,
        &revisions,
        labels,
        skip_usize,
        limit as usize,
        env,
    )
}

fn read_first_page(
    root: &Path,
    revisions: &str,
    labels: HashMap<&str, Vec<GraphRef>>,
    limit: u32,
    env: &BTreeMap<String, String>,
) -> Result<(Vec<GraphCommit>, bool)> {
    let log = run_git_stdin(
        root,
        &[
            "log",
            "--topo-order",
            "--no-show-signature",
            "--no-color",
            "--encoding=UTF-8",
            LOG_FORMAT,
            "-z",
            &format!("-n{}", u64::from(limit) + 1),
            "--stdin",
        ],
        revisions,
        env,
    )?;
    let mut commits = parse_log(&log, labels)?;
    let has_more = commits.len() > limit as usize;
    commits.truncate(limit as usize);
    Ok((commits, has_more))
}

fn read_cached_page(
    root: &Path,
    fingerprint: &str,
    revisions: &str,
    labels: HashMap<&str, Vec<GraphRef>>,
    skip: usize,
    limit: usize,
    env: &BTreeMap<String, String>,
) -> Result<(Vec<GraphCommit>, bool)> {
    let (page_hashes, has_more) =
        resolve_page_hashes(root, fingerprint, revisions, skip, limit, env)?;
    if page_hashes.is_empty() {
        return Ok((Vec::new(), false));
    }
    let mut hash_input = String::with_capacity(page_hashes.len() * 41);
    for hash in &page_hashes {
        hash_input.push_str(hash);
        hash_input.push('\n');
    }
    let log = run_git_stdin(
        root,
        &[
            "log",
            "--no-walk=unsorted",
            "--no-show-signature",
            "--no-color",
            "--encoding=UTF-8",
            LOG_FORMAT,
            "-z",
            "--stdin",
        ],
        &hash_input,
        env,
    )?;
    let commits = parse_log(&log, labels)?;
    Ok((commits, has_more))
}

fn lookup_cached_page(
    root: &Path,
    fingerprint: &str,
    skip: usize,
    limit: usize,
) -> Option<(Vec<String>, bool)> {
    let needed = skip.saturating_add(limit).saturating_add(1);
    let mut cache = lock(graph_order_cache());
    let pos = cache
        .iter()
        .position(|entry| entry.root == root && entry.fingerprint == fingerprint)?;
    let entry = cache.get(pos)?;
    if entry.hashes.len() < needed && !entry.exhausted {
        return None;
    }
    let entry = cache.remove(pos)?;
    let slice = slice_cached_hashes(&entry.hashes, entry.exhausted, skip, limit);
    cache.push_back(entry);
    Some(slice)
}

fn store_cached_order(root: &Path, fingerprint: &str, hashes: Vec<String>, exhausted: bool) {
    let mut cache = lock(graph_order_cache());
    cache.retain(|entry| entry.root != root);
    if cache.len() >= MAX_CACHED_GRAPHS {
        cache.pop_front();
    }
    cache.push_back(CachedGraphOrder {
        root: root.to_path_buf(),
        fingerprint: fingerprint.to_owned(),
        hashes,
        exhausted,
    });
}

fn slice_cached_hashes(
    hashes: &[String],
    exhausted: bool,
    skip: usize,
    limit: usize,
) -> (Vec<String>, bool) {
    if skip >= hashes.len() {
        return (Vec::new(), false);
    }
    let end = skip.saturating_add(limit).min(hashes.len());
    let has_more = hashes.len() > end || !exhausted;
    (hashes[skip..end].to_vec(), has_more)
}

fn resolve_page_hashes(
    root: &Path,
    fingerprint: &str,
    revisions: &str,
    skip: usize,
    limit: usize,
    env: &BTreeMap<String, String>,
) -> Result<(Vec<String>, bool)> {
    if let Some(hit) = lookup_cached_page(root, fingerprint, skip, limit) {
        return Ok(hit);
    }
    let needed = skip.saturating_add(limit).saturating_add(1);
    let fetch_count = needed.saturating_add(HASH_PREFETCH_EXTRA);
    let raw = run_git_stdin(
        root,
        &[
            "rev-list",
            "--topo-order",
            &format!("-n{fetch_count}"),
            "--stdin",
        ],
        revisions,
        env,
    )?;
    let hashes: Vec<String> = raw
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect();
    let exhausted = hashes.len() < fetch_count;
    let slice = slice_cached_hashes(&hashes, exhausted, skip, limit);
    store_cached_order(root, fingerprint, hashes, exhausted);
    Ok(slice)
}

fn run_git_stdin(
    root: &Path,
    args: &[&str],
    stdin_text: &str,
    env: &BTreeMap<String, String>,
) -> Result<String> {
    let mut child = command("git", root, args, env)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let write = child
        .stdin
        .take()
        .ok_or_else(|| Error("Missing git stdin".into()))?
        .write_all(stdin_text.as_bytes());
    let (text, _) = decode_output(child.wait_with_output()?)?;
    write?;
    Ok(text)
}

fn parse_commit_timestamp_ms(raw: &str) -> Result<u64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(0);
    }
    let secs = trimmed.parse::<i64>()?;
    Ok(u64::try_from(secs).unwrap_or(0).saturating_mul(1000))
}

fn parse_log(text: &str, mut labels: HashMap<&str, Vec<GraphRef>>) -> Result<Vec<GraphCommit>> {
    let mut commits = Vec::new();
    let fields: Vec<_> = text.split_terminator('\0').collect();
    for row in fields.chunks(7) {
        let [hash, parents, subject, body, author, email, at] = *row else {
            return fail("Unexpected git log output");
        };
        commits.push(GraphCommit {
            hash: hash.into(),
            parents: parents.split_whitespace().map(str::to_owned).collect(),
            subject: subject.into(),
            body: body.into(),
            author: author.into(),
            email: email.into(),
            at: parse_commit_timestamp_ms(at)?,
            refs: labels.remove(hash).unwrap_or_default(),
        });
    }
    Ok(commits)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_commit_timestamp_allows_pre_1970_and_clamps_to_zero() {
        assert_eq!(parse_commit_timestamp_ms("").unwrap(), 0);
        assert_eq!(parse_commit_timestamp_ms("-1").unwrap(), 0);
        assert_eq!(parse_commit_timestamp_ms("-86400").unwrap(), 0);
        assert_eq!(parse_commit_timestamp_ms("0").unwrap(), 0);
        assert_eq!(
            parse_commit_timestamp_ms("1700000000").unwrap(),
            1_700_000_000_000
        );
        assert!(parse_commit_timestamp_ms("not-a-number").is_err());
    }

    #[test]
    fn parse_show_ref_output_peels_annotated_tags_and_filters_hidden_refs() {
        let raw = "\
1111111111111111111111111111111111111111 HEAD
1111111111111111111111111111111111111111 refs/heads/main
2222222222222222222222222222222222222222 refs/remotes/origin/main
3333333333333333333333333333333333333333 refs/tags/v1
4444444444444444444444444444444444444444 refs/tags/v1^{}
5555555555555555555555555555555555555555 refs/tiechui/checkpoints/x
6666666666666666666666666666666666666666 refs/stash
";
        let refs = parse_show_ref_output(raw).unwrap();
        assert_eq!(
            refs.entries,
            vec![
                (
                    "HEAD".into(),
                    "1111111111111111111111111111111111111111".into()
                ),
                (
                    "refs/heads/main".into(),
                    "1111111111111111111111111111111111111111".into()
                ),
                (
                    "refs/remotes/origin/main".into(),
                    "2222222222222222222222222222222222222222".into()
                ),
                (
                    "refs/tags/v1".into(),
                    "4444444444444444444444444444444444444444".into()
                ),
            ]
        );
        let (revisions, labels) = build_revisions_and_labels(&refs.entries).unwrap();
        assert_eq!(revisions.lines().count(), 3);
        assert_eq!(labels["1111111111111111111111111111111111111111"].len(), 2);
    }

    #[test]
    fn graph_order_cache_hits_and_invalidates_on_fingerprint_change() {
        let root = PathBuf::from("/tmp/tiechui-graph-cache-unit-test");
        let hashes: Vec<String> = (0..10).map(|i| format!("{i:040x}")).collect();
        store_cached_order(&root, "fp-a", hashes.clone(), true);
        let (page, has_more) = lookup_cached_page(&root, "fp-a", 3, 4).unwrap();
        assert_eq!(page, hashes[3..7]);
        assert!(has_more);
        let (tail, has_more) = lookup_cached_page(&root, "fp-a", 8, 4).unwrap();
        assert_eq!(tail, hashes[8..10]);
        assert!(!has_more);
        assert!(lookup_cached_page(&root, "fp-b", 0, 4).is_none());
        store_cached_order(&root, "fp-b", hashes[..2].to_vec(), false);
        assert!(lookup_cached_page(&root, "fp-b", 0, 2).is_none());
    }
}
