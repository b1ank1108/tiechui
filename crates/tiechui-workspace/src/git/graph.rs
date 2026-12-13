use std::collections::{BTreeMap, HashMap};
use std::io::Write;
use std::path::Path;
use std::process::Stdio;

use tiechui_protocol::workspace::{GraphCommit, GraphRef, GraphRefKind, GraphResult};

use super::{command, decode_output, git};
use crate::{Error, Result, fail, fs};

pub fn graph_with_env(
    root: &Path,
    limit: u32,
    cursor: Option<&str>,
    env: &BTreeMap<String, String>,
) -> Result<GraphResult> {
    let refs = graph_refs(root, env)?;
    let fingerprint = fs::hash(refs.as_bytes());
    let Some(skip) = page_offset(cursor, &fingerprint)? else {
        return Ok(GraphResult {
            stale: true,
            ..Default::default()
        });
    };
    if refs.is_empty() {
        return Ok(GraphResult::default());
    }
    let limit = limit.max(1);
    let mut commits = read_commits(root, &refs, skip, limit, env)?;
    let has_more = commits.len() > limit as usize;
    commits.truncate(limit as usize);
    Ok(GraphResult {
        cursor: has_more.then(|| format!("{fingerprint}:{}", skip + u64::from(limit))),
        commits,
        has_more,
        stale: false,
    })
}

fn graph_refs(root: &Path, env: &BTreeMap<String, String>) -> Result<String> {
    let mut refs = git(
        root,
        &[
            "for-each-ref",
            "--format=%(refname) %(objectname) %(*objectname)",
            "refs/heads",
            "refs/remotes",
            "refs/tags",
        ],
        env,
    )?;
    if let Ok(head) = git(root, &["rev-parse", "--verify", "-q", "HEAD"], env) {
        refs.push_str("HEAD ");
        refs.push_str(&head);
    }
    Ok(refs)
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

fn read_commits(
    root: &Path,
    refs: &str,
    skip: u64,
    limit: u32,
    env: &BTreeMap<String, String>,
) -> Result<Vec<GraphCommit>> {
    let mut revisions = String::new();
    let mut labels = HashMap::<&str, Vec<GraphRef>>::new();
    for line in refs.lines() {
        let mut fields = line.split_ascii_whitespace();
        // The last field is the peeled object for an annotated tag, otherwise the tip.
        let (Some(name), Some(hash)) = (fields.next(), fields.next_back()) else {
            return fail("Unexpected git for-each-ref output");
        };
        revisions.push_str(hash);
        revisions.push('\n');
        labels.entry(hash).or_default().push(graph_ref(name)?);
    }
    let log = read_log(root, &revisions, skip, limit, env)?;
    parse_log(&log, labels)
}

fn read_log(
    root: &Path,
    revisions: &str,
    skip: u64,
    limit: u32,
    env: &BTreeMap<String, String>,
) -> Result<String> {
    // Walk the exact tips used for the cursor even if a ref moves during this request.
    let mut child = command(
        "git",
        root,
        &[
            "log",
            "--topo-order",
            "--no-show-signature",
            "--no-color",
            "--encoding=UTF-8",
            "--format=%H%x00%P%x00%s%x00%B%x00%an%x00%ae%x00%ct",
            "-z",
            &format!("--skip={skip}"),
            &format!("-n{}", u64::from(limit) + 1),
            "--stdin",
        ],
        env,
    )
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .spawn()?;
    let write = child
        .stdin
        .take()
        .ok_or_else(|| Error("Missing git log stdin".into()))?
        .write_all(revisions.as_bytes());
    let (text, _) = decode_output(child.wait_with_output()?)?;
    write?;
    Ok(text)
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
            at: at.parse::<u64>()? * 1000,
            refs: labels.remove(hash).unwrap_or_default(),
        });
    }
    Ok(commits)
}
