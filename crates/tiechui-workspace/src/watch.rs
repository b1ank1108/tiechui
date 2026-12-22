use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use ignore::gitignore::{Gitignore, GitignoreBuilder};
use notify::{RecommendedWatcher, RecursiveMode, Watcher};
use serde_json::json;
use tiechui_protocol::workspace::{FsChanged, GitChanged};

use crate::{Result, Sink};

const SETTLE: Duration = Duration::from_millis(150);
/// The longest wait for changes to settle.
const BATCH: Duration = Duration::from_secs(1);

/// Git state that the status, branch and history views show.
fn tracked_git_state(path: &Path) -> bool {
    let name = path.to_string_lossy();
    [
        "HEAD",
        "ORIG_HEAD",
        "MERGE_HEAD",
        "FETCH_HEAD",
        "index",
        "packed-refs",
    ]
    .contains(&name.as_ref())
        || ["refs", "rebase-merge", "rebase-apply"]
            .iter()
            .any(|dir| path.starts_with(dir))
}

fn workspace_ignores(canonical: &Path, git_dir: Option<&Path>) -> Gitignore {
    let mut ignores = GitignoreBuilder::new(canonical);
    ignores.add(canonical.join(".gitignore"));
    let exclude = crate::fs::linked_worktree_info_exclude(canonical).or_else(|| {
        git_dir
            .map(|dir| dir.join("info/exclude"))
            .filter(|exclude| exclude.is_file())
    });
    if let Some(exclude) = exclude {
        ignores.add(exclude);
    }
    ignores.build().unwrap_or_else(|_| Gitignore::empty())
}

fn reported_path(
    canonical: &Path,
    path: &Path,
    excluded_wt: &[PathBuf],
    ignores: &Gitignore,
) -> Option<String> {
    let relative = path.strip_prefix(canonical).ok()?;
    let hidden = relative.as_os_str().is_empty()
        || crate::fs::should_skip_workspace_entry(canonical, path, excluded_wt)
        || crate::fs::is_worktrees_holder(canonical, path)
        || ignores
            .matched_path_or_any_parents(relative, path.is_dir())
            .is_ignore();
    (!hidden).then(|| {
        relative
            .to_string_lossy()
            .replace(std::path::MAIN_SEPARATOR, "/")
    })
}

pub(crate) struct Watch {
    _watcher: RecommendedWatcher,
}

fn resolve_git_dir(root: &Path) -> Option<PathBuf> {
    let mut git_cmd = crate::git::command(
        "git",
        root,
        &["rev-parse", "--absolute-git-dir"],
        &std::collections::BTreeMap::new(),
    );
    git_cmd
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .and_then(|dir| PathBuf::from(dir.trim()).canonicalize().ok())
}

fn drain_event_batch(
    first: notify::Result<notify::Event>,
    received: &mpsc::Receiver<notify::Result<notify::Event>>,
) -> Vec<notify::Result<notify::Event>> {
    let mut batch = vec![first];
    let deadline = Instant::now() + BATCH;
    while Instant::now() < deadline
        && let Ok(event) = received.recv_timeout(SETTLE)
    {
        batch.push(event);
    }
    batch
}

fn dispatch_watch_batch(
    batch: Vec<notify::Result<notify::Event>>,
    name: &str,
    canonical: &Path,
    git_dir: Option<&Path>,
    excluded_wt: &[PathBuf],
    ignores: &Gitignore,
    sink: &Sink,
) {
    let mut paths = BTreeSet::new();
    let mut git = false;
    for path in batch.into_iter().flatten().flat_map(|event| event.paths) {
        if let Some(inner) = git_dir.and_then(|dir| path.strip_prefix(dir).ok()) {
            git |= tracked_git_state(inner);
        } else if let Some(relative) = reported_path(canonical, &path, excluded_wt, ignores) {
            paths.insert(relative);
        }
    }
    if !paths.is_empty() {
        let paths = paths.into_iter().collect();
        sink(
            "fs/changed",
            json!(FsChanged {
                root: name.to_owned(),
                paths
            }),
        );
    }
    if git {
        sink(
            "git/changed",
            json!(GitChanged {
                root: name.to_owned()
            }),
        );
    }
}

impl Watch {
    pub(crate) fn start(root: &Path, home: Option<&Path>, sink: Sink) -> Result<Self> {
        let canonical = root.canonicalize()?;
        let excluded_wt = crate::fs::excluded_managed_worktrees(home, &canonical);
        let git_dir = resolve_git_dir(root);
        let ignores = workspace_ignores(&canonical, git_dir.as_deref());
        let (events, received) = mpsc::channel();
        let mut watcher = notify::recommended_watcher(events)?;
        watcher.watch(&canonical, RecursiveMode::Recursive)?;
        if let Some(dir) = git_dir.as_ref().filter(|dir| !dir.starts_with(&canonical)) {
            watcher.watch(dir, RecursiveMode::Recursive)?;
        }
        let name = root.display().to_string();
        std::thread::spawn(move || {
            // Ends when the watcher drops its sender.
            while let Ok(first) = received.recv() {
                let batch = drain_event_batch(first, &received);
                dispatch_watch_batch(
                    batch,
                    &name,
                    &canonical,
                    git_dir.as_deref(),
                    &excluded_wt,
                    &ignores,
                    &sink,
                );
            }
        });
        Ok(Self { _watcher: watcher })
    }
}
