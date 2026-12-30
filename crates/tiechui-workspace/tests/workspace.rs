#![allow(clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;
use tiechui_protocol::workspace::*;
use tiechui_workspace as ws;

fn git(root: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(root)
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "git {args:?}: {output:?}");
    String::from_utf8(output.stdout).unwrap()
}

fn write(root: &Path, path: &str, text: &str) {
    let path = root.join(path);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

/// A repository on `main` with one commit of `a.txt` and `src/lib.rs`.
fn repo() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    git(root, &["init", "-q", "-b", "main"]);
    for (key, value) in [
        ("user.name", "Test"),
        ("user.email", "test@example.com"),
        ("commit.gpgsign", "false"),
        ("core.autocrlf", "false"),
    ] {
        git(root, &["config", key, value]);
    }
    write(root, ".gitignore", "target/\n");
    write(root, "a.txt", "one\ntwo\n");
    write(root, "src/lib.rs", "fn main() {}\n");
    git(root, &["add", "."]);
    git(root, &["commit", "-q", "-m", "first"]);
    dir
}

fn changes(root: &Path) -> Vec<(String, GitFileStatus, bool, u32, u32)> {
    ws::status_with_env(root, &BTreeMap::new())
        .unwrap()
        .unwrap()
        .changes
        .into_iter()
        .map(|c| (c.path, c.status, c.staged, c.added, c.removed))
        .collect()
}

#[test]
fn tree_marks_ignored_entries_without_descending() {
    let dir = repo();
    let root = dir.path();
    write(root, "target/debug/out", "x");
    let tree = ws::tree(root).unwrap();
    let entries: Vec<_> = tree
        .entries
        .iter()
        .map(|e| (e.path.as_str(), e.dir, e.ignored))
        .collect();
    assert_eq!(
        entries,
        [
            (".gitignore", false, false),
            ("a.txt", false, false),
            ("src", true, false),
            ("src/lib.rs", false, false),
            ("target", true, true),
        ]
    );
    assert!(!tree.truncated);
    let inside: Vec<_> = ws::list(root, "target")
        .unwrap()
        .into_iter()
        .map(|e| (e.path, e.dir, e.ignored))
        .collect();
    assert_eq!(inside, [("target/debug".to_owned(), true, true)]);
    assert!(ws::list(root, "../").is_err());
}

#[test]
#[cfg(unix)]
fn tree_and_list_preserve_backslashes_in_filenames() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    for path in [r"a\b.txt", "a/b.txt"] {
        write(root, path, path);
    }
    for entries in [ws::tree(root).unwrap().entries, ws::list(root, "").unwrap()] {
        let literal = entries
            .iter()
            .find(|entry| entry.path == r"a\b.txt")
            .unwrap();
        assert_eq!(
            ws::read(root, &literal.path).unwrap().text.as_deref(),
            Some(r"a\b.txt")
        );
    }
    assert_eq!(
        ws::read(root, "a/b.txt").unwrap().text.as_deref(),
        Some("a/b.txt")
    );
}

#[test]
fn writes_refuse_stale_hashes() {
    let dir = repo();
    let root = dir.path();
    let read = ws::read(root, "a.txt").unwrap();
    assert_eq!(read.text.as_deref(), Some("one\ntwo\n"));
    let written = ws::write(root, "a.txt", "three\n", Some(&read.hash)).unwrap();
    assert!(ws::write(root, "a.txt", "four\n", Some(&read.hash)).is_err());
    assert!(ws::write(root, "new.txt", "x", Some("")).is_ok());
    assert!(ws::write(root, "new.txt", "y", Some("")).is_err());
    assert_eq!(ws::read(root, "a.txt").unwrap().hash, written.hash);
    write(root, "bin", "a\0b");
    assert_eq!(ws::read(root, "bin").unwrap().text, None);
    ws::rename(root, "new.txt", "src/new.txt").unwrap();
    assert!(ws::rename(root, "src/new.txt", "a.txt").is_err());
}

#[test]
fn search_reports_utf16_ranges_and_filters_paths() {
    let dir = repo();
    let root = dir.path();
    write(root, "src/text.rs", "é hello Hello\nnone\n");
    write(root, "docs/hello.md", "hello\n");
    let search = |params: SearchParams| {
        let result = ws::search(
            root,
            &SearchParams {
                root: String::new(),
                ..params
            },
        )
        .unwrap();
        result
            .groups
            .into_iter()
            .map(|g| {
                (
                    g.path,
                    g.hits.into_iter().map(|h| (h.line, h.ranges)).collect(),
                )
            })
            .collect::<Vec<(String, Vec<_>)>>()
    };
    let query = |query: &str| SearchParams {
        query: query.into(),
        ..Default::default()
    };
    assert_eq!(
        search(SearchParams {
            include: vec!["src".into()],
            ..query("hello")
        }),
        [("src/text.rs".to_owned(), vec![(1, vec![(2, 7), (8, 13)])])]
    );
    assert_eq!(
        search(SearchParams {
            case_sensitive: true,
            exclude: vec!["*.md".into()],
            ..query("Hello")
        }),
        [("src/text.rs".to_owned(), vec![(1, vec![(8, 13)])])]
    );
    assert_eq!(
        search(SearchParams {
            regex: true,
            whole_word: true,
            include: vec!["docs/".into()],
            ..query("hel+o")
        }),
        [("docs/hello.md".to_owned(), vec![(1, vec![(0, 5)])])]
    );
    assert!(
        ws::search(
            root,
            &SearchParams {
                regex: true,
                ..query("(")
            }
        )
        .is_err()
    );
}

#[test]
#[cfg(unix)]
fn search_preserves_backslashes_in_filenames() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(root, r"a\b.txt", "needle backslash\n");
    write(root, "a/b.txt", "needle slash\n");
    let result = ws::search(
        root,
        &SearchParams {
            query: "needle".into(),
            ..Default::default()
        },
    )
    .unwrap();
    let found: Vec<(String, String)> = result
        .groups
        .into_iter()
        .map(|g| (g.path, g.hits[0].text.clone()))
        .collect();
    assert_eq!(
        found,
        vec![
            ("a/b.txt".to_owned(), "needle slash".to_owned()),
            (r"a\b.txt".to_owned(), "needle backslash".to_owned()),
        ]
    );
}

#[test]
fn search_caps_hits_within_a_single_file() {
    let dir = repo();
    let root = dir.path();
    write(root, "big.txt", &"needle\n".repeat(3000));
    let result = ws::search(
        root,
        &SearchParams {
            query: "needle".into(),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!((result.total, result.truncated), (2000, true));
    assert_eq!(result.groups[0].hits.len(), 2000);
}

#[test]
fn search_exact_max_hits_is_not_truncated_and_one_more_marks_truncated() {
    let dir = repo();
    let root = dir.path();
    let query = || SearchParams {
        query: "needle".into(),
        ..Default::default()
    };

    write(root, "exact.txt", &"needle\n".repeat(2000));
    let exact = ws::search(root, &query()).unwrap();
    assert_eq!((exact.total, exact.truncated), (2000, false));
    assert_eq!(exact.groups[0].hits.len(), 2000);

    write(root, "extra.txt", "needle\n");
    let cross_file = ws::search(root, &query()).unwrap();
    assert_eq!((cross_file.total, cross_file.truncated), (2000, true));

    std::fs::remove_file(root.join("extra.txt")).unwrap();
    write(root, "exact.txt", &"needle\n".repeat(2001));
    let over_one = ws::search(root, &query()).unwrap();
    assert_eq!((over_one.total, over_one.truncated), (2000, true));

    write(root, "exact.txt", &"needle\n".repeat(1000));
    write(root, "second.txt", &"needle\n".repeat(1000));
    let split_exact = ws::search(root, &query()).unwrap();
    assert_eq!((split_exact.total, split_exact.truncated), (2000, false));
}

#[test]
fn status_splits_staged_and_unstaged_changes() {
    let dir = repo();
    let root = dir.path();
    write(root, "a.txt", "one\nTWO\nthree\n");
    git(root, &["add", "a.txt"]);
    write(root, "a.txt", "one\nTWO\nthree\nfour\n");
    write(root, "src/new.rs", "a\nb\n");
    git(root, &["mv", "src/lib.rs", "src/main.rs"]);
    let env = BTreeMap::new();
    let status = ws::status_with_env(root, &env).unwrap().unwrap();
    assert_eq!(status.branch.as_deref(), Some("main"));
    assert!(status.head.is_some() && status.upstream.is_none() && status.operation.is_none());
    assert_eq!(
        changes(root),
        [
            ("a.txt".into(), GitFileStatus::Modified, true, 2, 1),
            ("a.txt".into(), GitFileStatus::Modified, false, 1, 0),
            ("src/main.rs".into(), GitFileStatus::Renamed, true, 0, 0),
            ("src/new.rs".into(), GitFileStatus::Untracked, false, 2, 0),
        ]
    );
    // A project inside the repository sees its own paths.
    assert_eq!(
        changes(&root.join("src")),
        [
            ("main.rs".into(), GitFileStatus::Renamed, true, 0, 0),
            ("new.rs".into(), GitFileStatus::Untracked, false, 2, 0),
        ]
    );
    assert!(
        ws::status_with_env(tempfile::tempdir().unwrap().path(), &env)
            .unwrap()
            .is_none()
    );

    ws::run_with_env(
        root,
        &GitOp::Unstage {
            paths: vec!["a.txt".into()],
        },
        &env,
    )
    .unwrap();
    ws::run_with_env(
        root,
        &GitOp::Discard {
            paths: vec!["a.txt".into(), "src/new.rs".into()],
        },
        &env,
    )
    .unwrap();
    assert_eq!(
        changes(root),
        [("src/main.rs".into(), GitFileStatus::Renamed, true, 0, 0)]
    );
    assert!(!root.join("src/new.rs").exists());
    assert_eq!(
        std::fs::read_to_string(root.join("a.txt")).unwrap(),
        "one\ntwo\n"
    );
}

fn checkout(root: &Path, create: bool) -> ws::Result<String> {
    ws::run_with_env(
        root,
        &GitOp::Checkout {
            branch: if create { "new" } else { "feature" }.into(),
            create,
        },
        &BTreeMap::new(),
    )
}

fn assert_checkout_refused(root: &Path, create: bool, reason: &str) {
    let branch = || git(root, &["branch", "--show-current"]);
    let before = branch();
    let error = checkout(root, create).unwrap_err().0;
    assert!(error.contains(reason), "{error}");
    assert_eq!(branch(), before);
}

#[test]
fn git_checkout_refuses_unstaged_changes_outside_request_subdirectory() {
    let dir = repo();
    let root = dir.path();
    git(root, &["branch", "feature"]);
    write(root, "a.txt", "changed\n");
    assert_checkout_refused(
        &root.join("src"),
        false,
        "1 个文件有未提交改动，第一个是 a.txt",
    );
}

#[test]
fn git_checkout_refuses_staged_changes_and_counts_each_path_once() {
    let dir = repo();
    let root = dir.path();
    git(root, &["branch", "feature"]);
    git(root, &["mv", "a.txt", "a 新文件.txt"]);
    assert_checkout_refused(root, false, "1 个文件有未提交改动，第一个是 a 新文件.txt");
    write(root, "a 新文件.txt", "edited\n");
    write(root, "src/lib.rs", "changed\n");
    write(root, "untracked", "keep\n");
    assert_checkout_refused(root, true, "2 个文件有未提交改动，第一个是 a 新文件.txt");
}

#[test]
fn git_checkout_allows_untracked_files() {
    let dir = repo();
    let root = dir.path();
    git(root, &["branch", "feature"]);
    write(root, "notes", "keep\n");
    checkout(root, false).unwrap();
    assert_eq!(git(root, &["branch", "--show-current"]).trim(), "feature");
    assert_eq!(
        std::fs::read_to_string(root.join("notes")).unwrap(),
        "keep\n"
    );
}

#[test]
fn git_checkout_allows_detached_head_reachable_from_a_branch() {
    let dir = repo();
    let root = dir.path();
    git(root, &["commit", "--allow-empty", "-m", "later"]);
    git(root, &["branch", "feature"]);
    git(root, &["switch", "--detach", "HEAD^"]);
    checkout(root, false).unwrap();
    assert_eq!(git(root, &["branch", "--show-current"]).trim(), "feature");
}

#[test]
fn git_checkout_detached_head_protects_unreferenced_commits() {
    let dir = repo();
    let root = dir.path();
    git(root, &["branch", "feature"]);
    git(root, &["switch", "--detach"]);
    git(root, &["commit", "--allow-empty", "-m", "detached"]);
    let before = git(root, &["rev-parse", "HEAD"]);
    git(root, &["update-ref", "refs/tiechui/checkpoints/x", "HEAD"]);
    assert_checkout_refused(
        root,
        false,
        "分离 HEAD 上有不属于任何分支或标签的提交，无法切换分支",
    );
    assert_eq!(git(root, &["rev-parse", "HEAD"]), before);
    let op = GitOp::CheckoutCommit {
        hash: oid(root, "main"),
    };
    let error = ws::run_with_env(root, &op, &BTreeMap::new()).unwrap_err();
    assert!(error.0.contains("不属于任何分支或标签"));
    write(root, "a.txt", "changed\n");
    assert_checkout_refused(root, true, "未提交改动");
    write(root, "a.txt", "one\ntwo\n");
    checkout(root, true).unwrap();
    assert_eq!(git(root, &["branch", "--show-current"]).trim(), "new");
}

#[test]
fn git_checkout_unborn_head_only_allows_creating_a_branch() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    git(root, &["init", "-q", "-b", "main"]);
    assert_checkout_refused(root, false, "还没有提交");
    checkout(root, true).unwrap();
    assert_eq!(git(root, &["branch", "--show-current"]).trim(), "new");
}

fn diverged_repo() -> tempfile::TempDir {
    let dir = repo();
    let root = dir.path();
    git(root, &["switch", "-c", "feature"]);
    write(root, "a.txt", "feature\n");
    git(root, &["commit", "-am", "feature"]);
    git(root, &["switch", "main"]);
    write(root, "a.txt", "main\n");
    git(root, &["commit", "-am", "main"]);
    dir
}

fn conflicted_repo(op: &str) -> (tempfile::TempDir, String) {
    let dir = diverged_repo();
    let root = dir.path();
    let before = git(root, &["rev-parse", "HEAD"]);
    let output = Command::new("git")
        .current_dir(root)
        .args([op, "feature"])
        .output()
        .unwrap();
    assert!(!output.status.success(), "{output:?}");
    assert!(git(root, &["status", "--porcelain"]).contains("UU a.txt"));
    (dir, before)
}

fn git_checkout_during_conflict(op: &str, reason: &str) {
    let (dir, _) = conflicted_repo(op);
    let root = dir.path();
    let head = git(root, &["rev-parse", "HEAD"]);
    assert_checkout_refused(root, false, reason);
    assert_checkout_refused(root, true, reason);
    assert_eq!(git(root, &["rev-parse", "HEAD"]), head);
}

#[test]
fn git_checkout_refuses_merge() {
    git_checkout_during_conflict("merge", "合并正在进行，无法切换分支");
}

#[test]
fn git_checkout_refuses_rebase() {
    git_checkout_during_conflict("rebase", "变基正在进行，无法切换分支");
}

#[test]
fn git_checkout_refuses_cherry_pick() {
    git_checkout_during_conflict("cherry-pick", "cherry-pick 正在进行，无法切换分支");
}

#[test]
fn git_checkout_refuses_revert() {
    git_checkout_during_conflict("revert", "revert 正在进行，无法切换分支");
}

fn git_status(root: &Path) -> GitStatus {
    ws::status_with_env(root, &BTreeMap::new())
        .unwrap()
        .unwrap()
}

fn continue_conflict(op: &str, expected: GitOperation, markers: &[&str]) {
    let (dir, _) = conflicted_repo(op);
    let root = dir.path();
    let marker_exists = || {
        markers
            .iter()
            .any(|name| root.join(".git").join(name).exists())
    };
    assert!(marker_exists());
    let status = git_status(root);
    assert_eq!(status.conflicts, ["a.txt"]);
    assert_eq!(status.operation, Some(expected));
    assert_eq!(
        serde_json::to_value(status.operation).unwrap(),
        op.replace('-', "_")
    );

    let head = git(root, &["rev-parse", "HEAD"]);
    let env = BTreeMap::new();
    assert!(ws::run_with_env(root, &GitOp::Continue, &env).is_err());
    let still_conflicted = git_status(root);
    assert_eq!(still_conflicted.operation, Some(expected));
    assert_eq!(still_conflicted.conflicts, ["a.txt"]);
    assert_eq!(git(root, &["rev-parse", "HEAD"]), head);
    assert!(marker_exists());

    write(root, "a.txt", "resolved\n");
    ws::run_with_env(
        root,
        &GitOp::Stage {
            paths: vec!["a.txt".into()],
        },
        &env,
    )
    .unwrap();
    let staged = git_status(root);
    assert!(staged.conflicts.is_empty());
    assert_eq!(staged.operation, status.operation);
    ws::run_with_env(root, &GitOp::Continue, &env).unwrap();
    assert_eq!(git(root, &["rev-parse", "HEAD^"]), head);
    assert_eq!(git(root, &["show", "HEAD:a.txt"]), "resolved\n");
    assert!(!marker_exists());
    assert_eq!(git_status(root).operation, None);
}

#[test]
fn git_continue_cherry_pick() {
    continue_conflict(
        "cherry-pick",
        GitOperation::CherryPick,
        &["CHERRY_PICK_HEAD"],
    );
}

#[test]
fn git_continue_revert() {
    continue_conflict("revert", GitOperation::Revert, &["REVERT_HEAD"]);
}

#[test]
fn git_continue_merge() {
    continue_conflict("merge", GitOperation::Merge, &["MERGE_HEAD"]);
}

#[test]
fn git_continue_rebase() {
    continue_conflict(
        "rebase",
        GitOperation::Rebase,
        &["rebase-merge", "rebase-apply"],
    );
}

#[test]
fn git_rebase_takes_precedence_over_cherry_pick() {
    let (dir, before) = conflicted_repo("rebase");
    let root = dir.path();
    write(root, ".git/CHERRY_PICK_HEAD", &before);
    assert_eq!(git_status(root).operation, Some(GitOperation::Rebase));
}

#[test]
fn git_operation_distinguishes_rebase_merges_am_and_sequencer_todo() {
    // 1. `rebase --rebase-merges` creates both `rebase-merge` and `MERGE_HEAD` on conflict.
    let (rebase_dir, before) = conflicted_repo("rebase");
    let rebase_root = rebase_dir.path();
    write(rebase_root, ".git/MERGE_HEAD", &before);
    assert_eq!(
        git_status(rebase_root).operation,
        Some(GitOperation::Rebase)
    );

    // 2. `git am` creates `.git/rebase-apply/applying`; must NOT be reported as Rebase,
    //    yet branch switch must still be blocked cleanly.
    let am_dir = repo();
    let am_root = am_dir.path();
    git(am_root, &["branch", "feature"]);
    write(am_root, ".git/rebase-apply/applying", "");
    assert_eq!(git_status(am_root).operation, None);
    assert_checkout_refused(am_root, false, "git am 正在进行，无法切换分支");
    assert_checkout_refused(am_root, true, "git am 正在进行，无法切换分支");

    // 3. Multi-commit `cherry-pick`: after resolving & committing the first commit,
    //    `CHERRY_PICK_HEAD` is gone while `.git/sequencer/todo` still has `pick ...`.
    let seq_dir = repo();
    let seq_root = seq_dir.path();
    git(seq_root, &["switch", "-c", "feature"]);
    write(seq_root, "a.txt", "c1\n");
    git(seq_root, &["commit", "-am", "c1"]);
    let c1 = oid(seq_root, "HEAD");
    write(seq_root, "a.txt", "c2\n");
    git(seq_root, &["commit", "-am", "c2"]);
    let c2 = oid(seq_root, "HEAD");
    git(seq_root, &["switch", "main"]);
    write(seq_root, "a.txt", "main-conflict\n");
    git(seq_root, &["commit", "-am", "main-conflict"]);
    let cp = Command::new("git")
        .current_dir(seq_root)
        .args(["cherry-pick", &c1, &c2])
        .output()
        .unwrap();
    assert!(!cp.status.success());
    write(seq_root, "a.txt", "resolved-c1\n");
    git(seq_root, &["add", "a.txt"]);
    git(seq_root, &["commit", "--no-edit"]);
    assert!(!seq_root.join(".git/CHERRY_PICK_HEAD").exists());
    assert!(seq_root.join(".git/sequencer/todo").exists());
    assert_eq!(
        git_status(seq_root).operation,
        Some(GitOperation::CherryPick)
    );
    assert_checkout_refused(seq_root, false, "cherry-pick 正在进行，无法切换分支");

    // 4. `sequencer/todo` starting with `revert` reports `GitOperation::Revert`.
    write(
        seq_root,
        ".git/sequencer/todo",
        &format!("# comment\nrevert {c2} c2\n"),
    );
    assert_eq!(git_status(seq_root).operation, Some(GitOperation::Revert));
}

#[test]
fn git_checkout_does_not_parse_branch_names_as_git_flags() {
    let dir = repo();
    let root = dir.path();
    let before = oid(root, "HEAD");
    let env = BTreeMap::new();
    for create in [false, true] {
        let op = GitOp::Checkout {
            branch: "--orphan=x".into(),
            create,
        };
        assert!(
            ws::run_with_env(root, &op, &env).is_err(),
            "expected flag-like branch name to be rejected (create={create})"
        );
        assert_eq!(git(root, &["branch", "--show-current"]).trim(), "main");
        assert_eq!(oid(root, "HEAD"), before);
        assert!(
            !git(root, &["branch", "--list", "x"]).contains('x'),
            "flag-like branch must not create branch x"
        );
    }
}

fn abort_conflict(op: &str) {
    let (dir, before) = conflicted_repo(op);
    let root = dir.path();
    ws::run_with_env(root, &GitOp::Abort, &BTreeMap::new()).unwrap();
    assert_eq!(git(root, &["rev-parse", "HEAD"]), before);
    assert!(git(root, &["status", "--porcelain"]).is_empty());
    assert_eq!(git_status(root).operation, None);
}

#[test]
fn git_abort_cherry_pick() {
    abort_conflict("cherry-pick");
}

#[test]
fn git_abort_revert() {
    abort_conflict("revert");
}

#[test]
fn git_abort_merge() {
    abort_conflict("merge");
}

#[test]
fn git_abort_rebase() {
    abort_conflict("rebase");
}

#[test]
fn git_continue_and_abort_require_an_operation() {
    let dir = repo();
    for op in [GitOp::Continue, GitOp::Abort] {
        let error = ws::run_with_env(dir.path(), &op, &BTreeMap::new()).unwrap_err();
        assert_eq!(
            error.0,
            "No merge, rebase, cherry-pick, or revert is in progress"
        );
    }
}

#[cfg(unix)]
fn during_git_transfer(op: GitOp, check: impl FnOnce(&Path)) {
    let dir = repo();
    let root = dir.path();
    git(root, &["branch", "feature"]);
    git(root, &["remote", "add", "origin", "."]);
    git(root, &["config", "branch.main.remote", "origin"]);
    git(root, &["config", "branch.main.merge", "refs/heads/main"]);
    git(
        root,
        &["config", "remote.origin.uploadpack", "sh .git/slow-upload"],
    );
    write(
        root,
        ".git/slow-upload",
        r#"
        echo started > .git/started
        i=0
        while [ ! -f .git/release ]; do
            i=$((i+1))
            [ "$i" -lt 200 ] || exit 1
            sleep 0.05
        done
        exec git upload-pack "$@"
    "#,
    );
    std::thread::scope(|scope| {
        let transfer = scope.spawn(|| ws::run_with_env(root, &op, &BTreeMap::new()));
        let deadline = Instant::now() + Duration::from_secs(5);
        while !root.join(".git/started").exists() {
            assert!(!transfer.is_finished() && Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
        check(root);
        assert!(!transfer.is_finished());
        write(root, ".git/release", "ready");
        transfer.join().unwrap().unwrap();
    });
}

#[cfg(unix)]
#[test]
fn git_checkout_refuses_while_pull_holds_the_same_checkout_lock() {
    during_git_transfer(GitOp::Pull { ff_only: true }, |root| {
        for create in [false, true] {
            assert_checkout_refused(&root.join("src"), create, "另一个 Git 操作正在进行");
        }
        let op = GitOp::CheckoutCommit {
            hash: oid(root, "HEAD"),
        };
        let error = ws::run_with_env(&root.join("src"), &op, &BTreeMap::new()).unwrap_err();
        assert!(error.0.contains("另一个 Git 操作正在进行"));
        let other = root.join("other");
        git(root, &["worktree", "add", "-b", "other", "other"]);
        checkout(&other, false).unwrap();
    });
}

#[cfg(unix)]
#[test]
fn git_checkout_succeeds_during_fetch() {
    during_git_transfer(GitOp::Fetch, |root| {
        checkout(root, false).unwrap();
        assert_eq!(git(root, &["branch", "--show-current"]).trim(), "feature");
    });
}

#[test]
fn git_checkout_commit_checks_worktree_and_sessions_before_detaching() {
    let dir = repo();
    let root = dir.path();
    let hash = oid(root, "HEAD");
    git(root, &["commit", "--allow-empty", "-m", "second"]);
    let before = oid(root, "HEAD");
    let op = GitOp::CheckoutCommit { hash: hash.clone() };
    let env = BTreeMap::new();
    write(root, "a.txt", "changed\n");
    let error = ws::run_with_env(root, &op, &env).unwrap_err();
    assert!(error.0.contains("未提交改动，第一个是 a.txt"));
    git(root, &["restore", "a.txt"]);
    let error = ws::run_with_checkout_check(&root.join("src"), &op, &env, |checkout| {
        assert_eq!(checkout, root.canonicalize().unwrap());
        Err(ws::Error("有会话正在运行".into()))
    })
    .unwrap_err();
    assert_eq!(error.0, "有会话正在运行");
    assert_eq!(oid(root, "HEAD"), before);
    ws::run_with_env(root, &op, &env).unwrap();
    assert_eq!(oid(root, "HEAD"), hash);
    assert!(git(root, &["branch", "--show-current"]).is_empty());

    // CherryPick and Revert also invoke the session safety hook before mutating the worktree.
    git(root, &["switch", "-c", "cp-src"]);
    write(root, "picked.txt", "picked\n");
    git(root, &["add", "picked.txt"]);
    git(root, &["commit", "-q", "-m", "picked"]);
    let pick_hash = oid(root, "HEAD");
    git(root, &["switch", "main"]);
    let main_before = oid(root, "HEAD");
    for op in [
        GitOp::CherryPick {
            hash: pick_hash.clone(),
        },
        GitOp::Revert { hash: pick_hash },
    ] {
        let err = ws::run_with_checkout_check(root, &op, &env, |_| {
            Err(ws::Error("有会话正在运行".into()))
        })
        .unwrap_err();
        assert_eq!(err.0, "有会话正在运行");
        assert_eq!(oid(root, "HEAD"), main_before);
    }
}

#[test]
fn git_create_branch_at_commit_does_not_switch_or_overwrite() {
    let dir = repo();
    let root = dir.path();
    let hash = oid(root, "HEAD");
    git(root, &["commit", "--allow-empty", "-m", "second"]);
    let before = oid(root, "HEAD");
    let create = |name: &str| {
        ws::run_with_env(
            root,
            &GitOp::CreateBranch {
                name: name.into(),
                hash: hash.clone(),
            },
            &BTreeMap::new(),
        )
    };
    create("topic-x").unwrap();
    assert_eq!(oid(root, "topic-x"), hash);
    assert_eq!(create("topic-x").unwrap_err().0, "分支 topic-x 已存在");
    for name in ["bad name", "-bad", "topic..x"] {
        assert_eq!(create(name).unwrap_err().0, "分支名不合法");
    }
    assert_eq!(git(root, &["branch", "--show-current"]).trim(), "main");
    assert_eq!(oid(root, "HEAD"), before);
}

fn oid(root: &Path, rev: &str) -> String {
    git(root, &["rev-parse", rev]).trim().into()
}

fn commit_actions(hash: &str) -> [GitOp; 2] {
    [
        GitOp::CherryPick { hash: hash.into() },
        GitOp::Revert { hash: hash.into() },
    ]
}

#[test]
fn git_cherry_pick_and_revert_commit_and_leave_no_state_on_empty_retries() {
    let dir = repo();
    let root = dir.path();
    git(root, &["switch", "-c", "feature"]);
    write(root, "a.txt", "feature\n");
    git(root, &["commit", "-am", "feature change"]);
    let hash = oid(root, "HEAD");
    git(root, &["switch", "main"]);
    git(root, &["commit", "--allow-empty", "-m", "main"]);
    let env = BTreeMap::new();
    let [pick, revert] = commit_actions(&hash);
    for (op, text, subject) in [
        (pick, "feature\n", "feature change"),
        (revert, "one\ntwo\n", "Revert \"feature change\""),
    ] {
        let before = oid(root, "HEAD");
        ws::run_with_env(root, &op, &env).unwrap();
        assert_eq!(oid(root, "HEAD^"), before);
        assert_ne!(oid(root, "HEAD"), hash);
        assert_eq!(git(root, &["log", "-1", "--format=%s"]).trim(), subject);
        assert_eq!(git(root, &["show", "HEAD:a.txt"]), text);
        let applied = oid(root, "HEAD");
        write(root, "src/lib.rs", "unrelated\n");
        let error = ws::run_with_env(root, &op, &env).unwrap_err();
        assert_eq!(error.0, "该提交的改动已在当前分支上");
        assert_eq!(oid(root, "HEAD"), applied);
        assert_eq!(git_status(root).operation, None);
        assert!(!root.join(".git/CHERRY_PICK_HEAD").exists());
        assert!(!root.join(".git/REVERT_HEAD").exists());
        assert_eq!(
            std::fs::read_to_string(root.join("src/lib.rs")).unwrap(),
            "unrelated\n"
        );
        git(root, &["restore", "src/lib.rs"]);
    }
}

#[test]
fn git_cherry_pick_and_revert_preserve_conflicts_for_abort() {
    let dir = diverged_repo();
    let root = dir.path();
    let before = oid(root, "HEAD");
    let [pick, revert] = commit_actions(&oid(root, "feature"));
    let env = BTreeMap::new();
    for (op, expected) in [
        (pick, GitOperation::CherryPick),
        (revert, GitOperation::Revert),
    ] {
        let error = ws::run_with_env(root, &op, &env).unwrap_err();
        assert!(error.0.contains("冲突"), "{error:?}");
        let status = git_status(root);
        assert_eq!(status.operation, Some(expected));
        assert_eq!(status.conflicts, ["a.txt"]);
        ws::run_with_env(root, &GitOp::Abort, &env).unwrap();
        assert_eq!(oid(root, "HEAD"), before);
        assert_eq!(git_status(root).operation, None);
    }
}

#[test]
fn git_commit_actions_refuse_operations_in_progress_and_merge_commits() {
    let (dir, before) = conflicted_repo("merge");
    let root = dir.path();
    let env = BTreeMap::new();
    let hash = oid(root, "feature");
    let [pick, revert] = commit_actions(&hash);
    for op in [pick, revert, GitOp::CheckoutCommit { hash }] {
        let error = ws::run_with_env(root, &op, &env).unwrap_err();
        assert!(error.0.contains("合并正在进行"));
    }
    assert_eq!(git(root, &["rev-parse", "HEAD"]), before);
    write(root, "a.txt", "resolved\n");
    git(root, &["commit", "-am", "merge"]);
    let merge = oid(root, "HEAD");
    for op in commit_actions(&merge) {
        let error = ws::run_with_env(root, &op, &env).unwrap_err();
        assert_eq!(error.0, "不支持合并提交");
        assert_eq!(oid(root, "HEAD"), merge);
    }
}

fn merged_repo() -> tempfile::TempDir {
    let dir = repo();
    let root = dir.path();
    git(root, &["switch", "-c", "merged"]);
    write(root, "a.txt", "one\nthree\nfour\n");
    git(root, &["commit", "-am", "edit"]);
    git(root, &["switch", "main"]);
    write(root, "main.txt", "main\n");
    git(root, &["add", "."]);
    git(root, &["commit", "-m", "main"]);
    git(root, &["merge", "--no-ff", "merged", "-m", "merge"]);
    dir
}

#[test]
fn git_commit_files_use_first_parent_including_merges_and_empty_tree_for_root() {
    let dir = merged_repo();
    let root = dir.path();
    let files = |rev| ws::commit_files_with_env(root, &oid(root, rev), &BTreeMap::new()).unwrap();
    let edit = CommitFile {
        path: "a.txt".into(),
        status: GitFileStatus::Modified,
        added: 2,
        removed: 1,
    };
    for rev in ["merged", "main"] {
        assert_eq!(files(rev), std::slice::from_ref(&edit));
    }
    let initial = files("main~2");
    assert_eq!(
        initial
            .iter()
            .map(|f| (f.path.as_str(), f.added))
            .collect::<Vec<_>>(),
        [(".gitignore", 1), ("a.txt", 2), ("src/lib.rs", 1)]
    );
    assert!(
        initial
            .iter()
            .all(|f| f.status == GitFileStatus::Added && f.removed == 0)
    );

    let blob_oid = oid(root, "HEAD:a.txt");
    let tree_oid = oid(root, "HEAD^{tree}");
    git(root, &["tag", "-a", "v-tag", "-m", "annotated tag"]);
    let tag_oid = git(root, &["rev-parse", "refs/tags/v-tag"])
        .trim()
        .to_owned();
    for non_commit in [&blob_oid, &tree_oid, &tag_oid] {
        assert!(
            ws::commit_files_with_env(root, non_commit, &BTreeMap::new()).is_err(),
            "expected non-commit object {non_commit} to be rejected"
        );
    }
}

#[test]
fn git_graph_matches_topological_log_and_decorates_only_visible_refs() {
    let dir = merged_repo();
    let root = dir.path();
    git(root, &["switch", "-c", "feature", "main^"]);
    let message = "feature, 新功能\n\nbody\nline\u{1e}break\u{1f}here";
    git(root, &["commit", "--allow-empty", "-m", message]);
    git(root, &["switch", "--detach", "main"]);
    git(root, &["commit", "--allow-empty", "-m", "remote"]);
    git(root, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
    git(root, &["commit", "--allow-empty", "-m", "tag only"]);
    git(root, &["tag", "-a", "v1", "-m", "annotated"]);
    git(root, &["tag", "light,tag", "merged"]);
    git(root, &["commit", "--allow-empty", "-m", "checkpoint only"]);
    git(root, &["update-ref", "refs/tiechui/checkpoints/x", "HEAD"]);
    git(root, &["switch", "main"]);
    write(root, "a.txt", "stash only\n");
    git(root, &["stash", "push"]);

    let graph = ws::graph_with_env(root, 200, None, &BTreeMap::new()).unwrap();
    let rows: Vec<_> = graph
        .commits
        .iter()
        .map(|c| format!("{} {}", c.hash, c.parents.join(" ")))
        .collect();
    let log = git(
        root,
        &[
            "log",
            "--branches",
            "--remotes",
            "--tags",
            "HEAD",
            "--topo-order",
            "--format=%H %P",
        ],
    );
    assert_eq!(rows, log.lines().collect::<Vec<_>>());
    let commit = |rev| {
        let hash = oid(root, rev);
        graph.commits.iter().find(|c| c.hash == hash).unwrap()
    };
    let mut refs = Vec::new();
    for c in &graph.commits {
        for r in &c.refs {
            refs.push((c.hash.clone(), r.kind, r.name.as_str()));
        }
    }
    use GraphRefKind::*;
    assert_eq!(refs.len(), 7);
    for (rev, kind, name) in [
        ("HEAD", Head, "HEAD"),
        ("main", Branch, "main"),
        ("feature", Branch, "feature"),
        ("merged", Branch, "merged"),
        ("origin/main", Remote, "origin/main"),
        ("v1^{}", Tag, "v1"),
        ("merged", Tag, "light,tag"),
    ] {
        assert!(refs.contains(&(oid(root, rev), kind, name)), "{refs:?}");
    }
    let feature = commit("feature");
    assert_eq!(feature.body, format!("{message}\n"));
    assert_eq!(feature.subject, "feature, 新功能");
    assert_eq!(feature.author, "Test");
    assert_eq!(feature.email, "test@example.com");
    let at = git(root, &["show", "-s", "--format=%ct", "feature"]);
    assert_eq!(feature.at, at.trim().parse::<u64>().unwrap() * 1000);
    assert_eq!(commit("main").parents.len(), 2);
}

#[test]
fn git_graph_pages_match_one_read_and_expire_when_a_branch_moves() {
    let dir = merged_repo();
    let root = dir.path();
    for i in 0..6 {
        git(
            root,
            &["commit", "--allow-empty", "-m", &format!("commit {i}")],
        );
    }
    let env = BTreeMap::new();
    let all = ws::graph_with_env(root, 200, None, &env).unwrap();
    assert_eq!(all.commits.len(), 10);
    let mut commits = Vec::new();
    let mut cursor = None;
    for n in [3, 3, 3, 1] {
        let page = ws::graph_with_env(root, 3, cursor.as_deref(), &env).unwrap();
        assert!(!page.stale);
        assert_eq!(page.commits.len(), n);
        assert_eq!(page.has_more, n == 3);
        assert_eq!(page.cursor.is_some(), page.has_more);
        commits.extend(page.commits);
        cursor = page.cursor;
    }
    assert_eq!(commits, all.commits);
    let first = ws::graph_with_env(root, 3, None, &env).unwrap();
    git(root, &["branch", "-f", "merged", "HEAD^"]);
    let stale = ws::graph_with_env(root, 3, first.cursor.as_deref(), &env).unwrap();
    assert!(stale.stale && stale.commits.is_empty());
    assert!(!stale.has_more && stale.cursor.is_none());
}

#[test]
fn git_graph_empty_repository_has_no_next_page() {
    let dir = tempfile::tempdir().unwrap();
    git(dir.path(), &["init", "-q", "-b", "main"]);
    let page = ws::graph_with_env(dir.path(), 200, None, &BTreeMap::new()).unwrap();
    assert!(page.commits.is_empty() && !page.has_more && !page.stale);
    assert!(page.cursor.is_none());
}

#[test]
fn git_graph_handles_pre_1970_timestamps_and_clamps_limit() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    git(root, &["init", "-q", "-b", "main"]);

    // Import 505 commits rapidly, starting with a pre-1970 negative unix timestamp.
    let mut stream = String::new();
    for i in 1..=505 {
        let ts = if i == 1 {
            -86_400_i64
        } else {
            1_700_000_000 + i
        };
        let msg = format!("commit {i}\n\nbody line {i}");
        stream.push_str("commit refs/heads/main\n");
        stream.push_str(&format!("mark :{i}\n"));
        stream.push_str(&format!("committer Test <test@example.com> {ts} +0000\n"));
        stream.push_str(&format!("data {}\n{msg}\n", msg.len()));
        if i > 1 {
            stream.push_str(&format!("from :{}\n", i - 1));
        }
    }
    let mut child = Command::new("git")
        .current_dir(root)
        .args(["fast-import", "--quiet"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    use std::io::Write as _;
    child
        .stdin
        .take()
        .unwrap()
        .write_all(stream.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "{out:?}");

    let env = BTreeMap::new();
    let zero_limit = ws::graph_with_env(root, 0, None, &env).unwrap();
    assert_eq!(zero_limit.commits.len(), 1);
    assert!(zero_limit.has_more);

    let first = ws::graph_with_env(root, 5_000, None, &env).unwrap();
    assert_eq!(first.commits.len(), 500);
    assert!(first.has_more);

    let second = ws::graph_with_env(root, 5_000, first.cursor.as_deref(), &env).unwrap();
    assert!(!second.stale);
    assert_eq!(second.commits.len(), 5);
    assert!(!second.has_more);
    let oldest = second.commits.last().unwrap();
    assert_eq!(oldest.subject, "commit 1");
    assert_eq!(oldest.body, "commit 1\n\nbody line 1");
    assert_eq!(oldest.at, 0);
}

#[test]
fn git_graph_tracks_detached_head_but_ignores_hidden_ref_updates() {
    let dir = repo();
    let root = dir.path();
    git(root, &["branch", "feature"]);
    git(root, &["switch", "--detach"]);
    git(root, &["commit", "--allow-empty", "-m", "detached"]);
    let env = BTreeMap::new();
    let page = ws::graph_with_env(root, 1, None, &env).unwrap();
    assert_eq!(page.commits[0].hash, oid(root, "HEAD"));
    assert_eq!(
        page.commits[0].refs,
        [GraphRef {
            kind: GraphRefKind::Head,
            name: "HEAD".into()
        }]
    );
    let cursor = page.cursor.as_deref().unwrap();
    git(root, &["update-ref", "refs/tiechui/checkpoints/x", "HEAD"]);
    let last = ws::graph_with_env(root, 1, Some(cursor), &env).unwrap();
    assert!(!last.stale && !last.has_more);
    assert_eq!(last.commits[0].hash, oid(root, "main"));
    git(root, &["tag", "saved"]);
    let tagged = ws::graph_with_env(root, 1, None, &env).unwrap();
    assert_ne!(tagged.cursor, page.cursor);
    checkout(root, false).unwrap();
    let stale = ws::graph_with_env(root, 1, tagged.cursor.as_deref(), &env).unwrap();
    assert!(stale.stale && stale.commits.is_empty());
}

#[test]
fn history_compare_and_show() {
    let dir = repo();
    let root = dir.path();
    let env = BTreeMap::new();
    ws::run_with_env(
        root,
        &GitOp::Checkout {
            branch: "feature".into(),
            create: true,
        },
        &env,
    )
    .unwrap();
    write(root, "a.txt", "one\n");
    write(root, "b.txt", "b\n");
    ws::run_with_env(
        root,
        &GitOp::Stage {
            paths: vec![".".into()],
        },
        &env,
    )
    .unwrap();
    ws::run_with_env(
        root,
        &GitOp::Commit {
            message: "second\n\nbody".into(),
        },
        &env,
    )
    .unwrap();
    let log = ws::log_with_env(root, 10, &env).unwrap();
    assert_eq!(log.len(), 2);
    assert_eq!(log[0].subject, "second");
    assert_eq!(log[0].refs, ["HEAD -> feature"]);
    assert_eq!(log[0].parents, [log[1].hash.clone()]);
    let files: Vec<_> = log[0]
        .files
        .iter()
        .map(|f| (f.path.as_str(), f.status, f.added, f.removed))
        .collect();
    assert_eq!(
        files,
        [
            ("a.txt", GitFileStatus::Modified, 0, 1),
            ("b.txt", GitFileStatus::Added, 1, 0),
        ]
    );
    assert_eq!(log[1].refs, ["main"]);
    assert_eq!(log[1].files.len(), 3);
    let comparison = ws::compare_with_env(root, "main", &env).unwrap();
    assert_eq!(comparison.merge_base.as_deref(), Some(log[1].hash.as_str()));
    assert_eq!((comparison.ahead, comparison.behind), (1, 0));
    assert_eq!(comparison.files.len(), 2);
    assert_eq!(
        ws::compare_with_env(root, "missing", &env)
            .unwrap()
            .merge_base,
        None
    );
    assert_eq!(
        ws::show_with_env(root, "main", "a.txt", &env)
            .unwrap()
            .as_deref(),
        Some("one\ntwo\n")
    );
    assert_eq!(
        ws::show_with_env(root, "main", "b.txt", &env).unwrap(),
        None
    );
    let branches = ws::branches_with_env(root, &env).unwrap();
    assert_eq!(branches.local, ["feature", "main"]);
}

#[test]
fn terminals_replay_output_after_attach() {
    let dir = tempfile::tempdir().unwrap();
    let notices = Arc::new(Mutex::new(Vec::<(&str, Value)>::new()));
    let sink = notices.clone();
    let workspace = ws::Workspace::new(Arc::new(move |method, params| {
        sink.lock().unwrap().push((method, params));
    }));
    let create = TerminalCreateParams {
        id: "t".into(),
        cwd: dir.path().display().to_string(),
        cols: 80,
        rows: 24,
        env: None,
    };
    workspace.create_terminal(create.clone()).unwrap();
    assert!(workspace.create_terminal(create).is_err());
    let initial = workspace.attach_terminal("t").unwrap();
    let launched_shell = initial
        .shell
        .as_deref()
        .expect("attached terminal reports shell name");
    assert!(!launched_shell.is_empty());
    let command = match launched_shell {
        "pwsh" | "powershell" => "Write-Output \"tiechui-$(40 + 2)\"\r\n",
        "cmd" => "set /a tc=40+2\r\necho tiechui-%tc%\r\n",
        _ if cfg!(windows) => "echo tiechui-$((40 + 2))\r\n",
        _ => "echo tiechui-$((40 + 2))\n",
    };
    workspace.write_terminal("t", command).unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    #[cfg(windows)]
    let mut cursor_reported = false;
    loop {
        let attached = workspace.attach_terminal("t").unwrap();
        if attached.buffer.contains("tiechui-42") {
            break;
        }
        #[cfg(windows)]
        if !cursor_reported && attached.buffer.contains("\x1b[6n") {
            workspace.write_terminal("t", "\x1b[1;1R").unwrap();
            cursor_reported = true;
        }
        assert!(Instant::now() < deadline, "no terminal output");
        std::thread::sleep(Duration::from_millis(50));
    }
    let attached = workspace.attach_terminal("t").unwrap();
    let last = notices
        .lock()
        .unwrap()
        .iter()
        .filter(|(method, _)| *method == "terminal/output")
        .map(|(_, params)| params["seq"].as_u64().unwrap())
        .max();
    assert!(last <= Some(attached.seq) && attached.exit.is_none());
    workspace
        .resize_terminal(&TerminalResizeParams {
            id: "t".into(),
            cols: 100,
            rows: 30,
        })
        .unwrap();
    workspace
        .write_terminal(
            "t",
            if cfg!(windows) {
                "exit 3\r\n"
            } else {
                "exit 3\n"
            },
        )
        .unwrap();
    while workspace.attach_terminal("t").unwrap().exit.is_none() {
        assert!(Instant::now() < deadline, "the shell did not exit");
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(workspace.attach_terminal("t").unwrap().exit, Some(3));
    workspace
        .resize_terminal(&TerminalResizeParams {
            id: "t".into(),
            cols: 120,
            rows: 40,
        })
        .unwrap();
    workspace.kill_terminal("t");
    assert!(workspace.attach_terminal("t").is_err());
}

#[test]
fn terminal_shells_and_home_config_switch_shell_for_new_terminals() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    let work = temp.path().join("work");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&work).unwrap();

    let workspace = ws::Workspace::with_home(home.clone(), Arc::new(|_, _| {}));
    let discovered = workspace.terminal_shells();
    assert!(!discovered.shells.is_empty());
    assert!(
        discovered
            .shells
            .iter()
            .any(|entry| entry.id == discovered.default_shell),
        "default_shell {} missing from {:?}",
        discovered.default_shell,
        discovered.shells
    );

    let explicit_id = if cfg!(windows) { "cmd" } else { "sh" };
    std::fs::write(
        home.join("config.toml"),
        format!("[terminal]\nshell = \"{explicit_id}\"\n"),
    )
    .unwrap();
    workspace
        .create_terminal(TerminalCreateParams {
            id: "t-explicit".into(),
            cwd: work.display().to_string(),
            cols: 80,
            rows: 24,
            env: None,
        })
        .unwrap();
    assert_eq!(
        workspace.attach_terminal("t-explicit").unwrap().shell,
        Some(explicit_id.into())
    );
    workspace.kill_terminal("t-explicit");

    std::fs::write(
        home.join("config.toml"),
        "[terminal]\nshell = \"/nonexistent/missing-shell-binary\"\n",
    )
    .unwrap();
    workspace
        .create_terminal(TerminalCreateParams {
            id: "t-fallback".into(),
            cwd: work.display().to_string(),
            cols: 80,
            rows: 24,
            env: None,
        })
        .unwrap();
    assert_eq!(
        workspace.attach_terminal("t-fallback").unwrap().shell,
        Some(discovered.default_shell)
    );
    workspace.kill_terminal("t-fallback");
    workspace.close();
}

#[test]
fn watches_report_files_and_git_state() {
    let dir = repo();
    let root = dir.path().canonicalize().unwrap();
    let notices = Arc::new(Mutex::new(Vec::<(&str, Value)>::new()));
    let sink = notices.clone();
    let workspace = ws::Workspace::new(Arc::new(move |method, params| {
        sink.lock().unwrap().push((method, params));
    }));
    workspace.watch(&root).unwrap();
    // Events from before the watch may still arrive; wait for the ones this test causes.
    let wait = |matches: &dyn Fn(&str, &Value) -> bool| {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !notices.lock().unwrap().iter().any(|(m, p)| matches(m, p)) {
            assert!(Instant::now() < deadline, "no notification");
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    write(&root, "src/watched.rs", "x");
    write(&root, "target/ignored", "x");
    wait(&|method, params| {
        method == "fs/changed"
            && params["paths"]
                .as_array()
                .unwrap()
                .contains(&"src/watched.rs".into())
    });
    git(&root, &["add", "src/watched.rs"]);
    wait(&|method, _| method == "git/changed");
    assert!(notices.lock().unwrap().iter().all(|(method, params)| {
        params["root"] == root.display().to_string()
            && (*method != "fs/changed"
                || params["paths"].as_array().unwrap().iter().all(|p| {
                    !p.as_str().unwrap().starts_with("target")
                        && !p.as_str().unwrap().starts_with(".git")
                }))
    }));
    workspace.unwatch(&root);
}

#[test]
#[cfg(unix)]
fn watch_preserves_backslashes_in_filenames() {
    let dir = repo();
    let root = dir.path().canonicalize().unwrap();
    write(&root, r"a\b.txt", "initial backslash\n");
    write(&root, "a/b.txt", "initial slash\n");
    let notices = Arc::new(Mutex::new(Vec::<(&str, Value)>::new()));
    let sink = notices.clone();
    let workspace = ws::Workspace::new(Arc::new(move |method, params| {
        sink.lock().unwrap().push((method, params));
    }));
    workspace.watch(&root).unwrap();
    let wait_changed = |expected: &str| {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let matched = notices.lock().unwrap().iter().any(|(method, params)| {
                *method == "fs/changed"
                    && params["paths"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|p| p.as_str() == Some(expected))
            });
            if matched {
                return;
            }
            assert!(Instant::now() < deadline, "no fs/changed for {expected}");
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    let changed_paths = || -> Vec<String> {
        notices
            .lock()
            .unwrap()
            .iter()
            .filter(|(method, _)| *method == "fs/changed")
            .flat_map(|(_, params)| {
                params["paths"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter_map(|p| p.as_str().map(str::to_owned))
            })
            .collect()
    };

    let settle_and_clear = || {
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut last_len = notices.lock().unwrap().len();
        let mut quiet_since = Instant::now();
        while quiet_since.elapsed() < Duration::from_millis(250) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(25));
            let len = notices.lock().unwrap().len();
            if len != last_len {
                last_len = len;
                quiet_since = Instant::now();
            }
        }
        notices.lock().unwrap().clear();
    };

    write(&root, "watch-ready.txt", "ready\n");
    wait_changed("watch-ready.txt");
    settle_and_clear();

    write(&root, r"a\b.txt", "updated backslash\n");
    wait_changed(r"a\b.txt");
    let after_backslash = changed_paths();
    assert!(after_backslash.contains(&r"a\b.txt".to_owned()));
    assert!(!after_backslash.contains(&"a/b.txt".to_owned()));
    assert_eq!(
        ws::read(&root, r"a\b.txt").unwrap().text.as_deref(),
        Some("updated backslash\n")
    );
    assert_eq!(
        ws::read(&root, "a/b.txt").unwrap().text.as_deref(),
        Some("initial slash\n")
    );

    settle_and_clear();
    write(&root, "a/b.txt", "updated slash\n");
    wait_changed("a/b.txt");
    let after_slash = changed_paths();
    assert!(after_slash.contains(&"a/b.txt".to_owned()));
    assert!(!after_slash.contains(&r"a\b.txt".to_owned()));
    assert_eq!(
        ws::read(&root, "a/b.txt").unwrap().text.as_deref(),
        Some("updated slash\n")
    );
    workspace.unwatch(&root);
}

#[test]
#[ignore]
fn tcp_listener_helper() {
    use std::io::Write;
    use std::net::TcpListener;

    #[cfg(unix)]
    if std::env::var_os("TC_TEST_IGNORE_SIGTERM").is_some() {
        const SIGTERM: i32 = 15;
        const SIG_IGN: usize = 1;
        unsafe extern "C" {
            fn signal(sig: i32, handler: usize) -> usize;
        }
        unsafe {
            signal(SIGTERM, SIG_IGN);
        }
    }

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let mut stdout = std::io::stdout().lock();
    writeln!(stdout, "LISTEN_PORT={port}").unwrap();
    stdout.flush().unwrap();
    drop(stdout);

    for stream in listener.incoming() {
        let _ = stream;
    }
}

/// Each Windows scan runs netstat and a PowerShell process query, far slower than lsof or /proc.
const SCAN_SLACK: Duration = if cfg!(windows) {
    Duration::from_secs(3)
} else {
    Duration::ZERO
};

struct SpawnedListener {
    pid: u32,
    port: u16,
    exited: Arc<std::sync::atomic::AtomicBool>,
}

impl SpawnedListener {
    fn start(cwd: &Path, extra_arg: Option<&str>, ignore_sigterm: bool) -> Self {
        use std::io::{BufRead, BufReader};
        use std::process::Stdio;
        use std::sync::atomic::{AtomicBool, Ordering};

        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.current_dir(cwd)
            .args(["--ignored", "--nocapture", "tcp_listener_helper"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        if let Some(arg) = extra_arg {
            cmd.arg(arg);
        }
        if ignore_sigterm {
            cmd.env("TC_TEST_IGNORE_SIGTERM", "1");
        }
        let mut child = cmd.spawn().unwrap();
        let pid = child.id();
        let stdout = child.stdout.take().unwrap();
        let port: u16 = BufReader::new(stdout)
            .lines()
            .find_map(|line| {
                line.ok()?
                    .trim()
                    .strip_prefix("LISTEN_PORT=")
                    .and_then(|p| p.parse().ok())
            })
            .expect("helper did not print LISTEN_PORT");
        let exited = Arc::new(AtomicBool::new(false));
        let exited_flag = exited.clone();
        std::thread::spawn(move || {
            let _ = child.wait();
            exited_flag.store(true, Ordering::SeqCst);
        });
        Self { pid, port, exited }
    }

    fn is_exited(&self) -> bool {
        self.exited.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn stop_now(&self) {
        if self.is_exited() {
            return;
        }
        #[cfg(unix)]
        {
            unsafe extern "C" {
                fn kill(pid: i32, sig: i32) -> i32;
            }
            unsafe {
                kill(self.pid as i32, 9);
            }
        }
        #[cfg(windows)]
        {
            let _ = Command::new("taskkill")
                .args(["/PID", &self.pid.to_string(), "/T", "/F"])
                .output();
        }
    }
}

impl Drop for SpawnedListener {
    fn drop(&mut self) {
        self.stop_now();
    }
}

#[test]
fn ports_attribute_by_longest_prefix_respect_boundaries_and_symlinks() {
    let base = tempfile::tempdir().unwrap();
    let repo = base.path().join("repo");
    let nested = repo.join("packages/web");
    let sibling = base.path().join("repo-extra");
    let outside = base.path().join("outside");
    let real_target = base.path().join("real target");
    for dir in [&repo, &nested, &sibling, &outside, &real_target] {
        std::fs::create_dir_all(dir).unwrap();
    }

    let listener_parent = SpawnedListener::start(&repo, None, false);
    let listener_nested = SpawnedListener::start(&nested, None, false);
    let nested_script = nested.join("server.js").display().to_string();
    let listener_cmdline = SpawnedListener::start(&outside, Some(&nested_script), false);
    let listener_sibling = SpawnedListener::start(&sibling, None, false);

    let workspace = ws::Workspace::new(Arc::new(|_, _| {}));
    let repo_str = repo.display().to_string();
    let nested_str = nested.display().to_string();
    let ports = workspace
        .list_ports(&[repo_str.clone(), nested_str.clone()])
        .unwrap();

    let relevant: Vec<_> = ports
        .iter()
        .filter(|e| {
            [
                listener_parent.pid,
                listener_nested.pid,
                listener_cmdline.pid,
                listener_sibling.pid,
            ]
            .contains(&e.pid)
        })
        .map(|e| (e.root.as_str(), e.port, e.pid, !e.process.is_empty()))
        .collect();
    let mut expected = vec![(
        nested_str.as_str(),
        listener_cmdline.port,
        listener_cmdline.pid,
        true,
    )];
    // Windows does not expose another process's working directory, so only the command line counts.
    #[cfg(not(windows))]
    expected.extend([
        (
            repo_str.as_str(),
            listener_parent.port,
            listener_parent.pid,
            true,
        ),
        (
            nested_str.as_str(),
            listener_nested.port,
            listener_nested.pid,
            true,
        ),
    ]);
    expected.sort_by_key(|&(root, port, pid, _)| (root, port, pid));
    assert_eq!(relevant, expected);

    #[cfg(unix)]
    {
        let link = base.path().join("linked-project");
        std::os::unix::fs::symlink(&real_target, &link).unwrap();
        let listener_real = SpawnedListener::start(&real_target, None, false);
        let link_str = link.display().to_string();
        let linked_ports = workspace
            .list_ports(std::slice::from_ref(&link_str))
            .unwrap();
        assert!(
            linked_ports.iter().any(|e| e.root == link_str
                && e.pid == listener_real.pid
                && e.port == listener_real.port),
            "expected symlinked root attribution in {linked_ports:?}"
        );
    }
    workspace.close();
}

#[test]
fn ports_notify_changes_and_stop_verifies_ownership_and_rescans() {
    let base = tempfile::tempdir().unwrap();
    let repo = base.path().join("project-a");
    let other_repo = base.path().join("project-b");
    let outside = base.path().join("outside");
    for dir in [&repo, &other_repo, &outside] {
        std::fs::create_dir_all(dir).unwrap();
    }

    let notices = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
    let sink = notices.clone();
    let workspace = ws::Workspace::new(Arc::new(move |method, params| {
        sink.lock().unwrap().push((method.to_owned(), params));
    }));

    let repo_str = repo.display().to_string();
    let other_str = other_repo.display().to_string();
    let initial = workspace
        .list_ports(&[repo_str.clone(), other_str.clone()])
        .unwrap();
    assert!(initial.is_empty(), "unexpected initial ports: {initial:?}");

    let unrelated = SpawnedListener::start(&outside, None, false);
    let owned_script = repo.join("server.js").display().to_string();
    let owned = SpawnedListener::start(&repo, Some(&owned_script), false);

    let appear_deadline = Instant::now() + Duration::from_secs(3) + SCAN_SLACK;
    loop {
        let got = notices.lock().unwrap().iter().any(|(method, params)| {
            method == "ports/changed"
                && serde_json::from_value::<PortsChanged>(params.clone())
                    .map(|p| {
                        p.ports.iter().any(|e| {
                            e.root == repo_str && e.pid == owned.pid && e.port == owned.port
                        }) && p.ports.iter().all(|e| e.pid != unrelated.pid)
                    })
                    .unwrap_or(false)
        });
        if got {
            break;
        }
        assert!(
            Instant::now() < appear_deadline,
            "ports/changed did not report spawned listener in time: {:?}",
            *notices.lock().unwrap()
        );
        std::thread::sleep(Duration::from_millis(40));
    }

    assert!(
        workspace
            .stop_port(&PortStopParams {
                root: repo_str.clone(),
                pid: std::process::id(),
                port: None,
            })
            .is_err()
    );
    assert!(
        workspace
            .stop_port(&PortStopParams {
                root: repo_str.clone(),
                pid: unrelated.pid,
                port: Some(unrelated.port),
            })
            .is_err()
    );
    assert!(!unrelated.is_exited());
    assert!(
        workspace
            .stop_port(&PortStopParams {
                root: other_str,
                pid: owned.pid,
                port: Some(owned.port),
            })
            .is_err()
    );
    assert!(!owned.is_exited());

    notices.lock().unwrap().clear();
    let stop_started = Instant::now();
    workspace
        .stop_port(&PortStopParams {
            root: repo_str.clone(),
            pid: owned.pid,
            port: Some(owned.port),
        })
        .unwrap();

    let stop_deadline = stop_started + Duration::from_secs(1) + SCAN_SLACK;
    loop {
        let cleared = notices.lock().unwrap().iter().any(|(method, params)| {
            method == "ports/changed"
                && serde_json::from_value::<PortsChanged>(params.clone())
                    .map(|p| p.ports.iter().all(|e| e.pid != owned.pid))
                    .unwrap_or(false)
        });
        if cleared && owned.is_exited() {
            break;
        }
        assert!(
            Instant::now() < stop_deadline,
            "ports/changed did not converge in time after stop: {:?}",
            *notices.lock().unwrap()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(std::net::TcpListener::bind(("127.0.0.1", owned.port)).is_ok());

    #[cfg(unix)]
    {
        let stubborn = SpawnedListener::start(&repo, None, true);
        let wait_stubborn = Instant::now() + Duration::from_secs(3);
        while !workspace
            .list_ports(std::slice::from_ref(&repo_str))
            .unwrap()
            .iter()
            .any(|e| e.pid == stubborn.pid)
        {
            assert!(Instant::now() < wait_stubborn);
            std::thread::sleep(Duration::from_millis(30));
        }
        notices.lock().unwrap().clear();
        let started = Instant::now();
        workspace
            .stop_port(&PortStopParams {
                root: repo_str,
                pid: stubborn.pid,
                port: Some(stubborn.port),
            })
            .unwrap();
        let deadline = started + Duration::from_secs(1);
        while !stubborn.is_exited() {
            assert!(
                Instant::now() < deadline,
                "stubborn listener was not SIGKILLed"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    workspace.close();
}

fn parse_zip_entries(zip_bytes: &[u8]) -> BTreeMap<String, (bool, Vec<u8>)> {
    use std::io::Read;

    assert!(zip_bytes.len() >= 22, "zip too short: {}", zip_bytes.len());
    let eocd_pos = (0..=zip_bytes.len() - 22)
        .rev()
        .find(|&i| zip_bytes[i..i + 4] == [0x50, 0x4b, 0x05, 0x06])
        .expect("missing ZIP EOCD signature");
    let total_entries =
        u16::from_le_bytes(zip_bytes[eocd_pos + 10..eocd_pos + 12].try_into().unwrap()) as usize;
    let cd_size =
        u32::from_le_bytes(zip_bytes[eocd_pos + 12..eocd_pos + 16].try_into().unwrap()) as usize;
    let cd_offset =
        u32::from_le_bytes(zip_bytes[eocd_pos + 16..eocd_pos + 20].try_into().unwrap()) as usize;
    assert_eq!(cd_offset + cd_size, eocd_pos);

    let mut out = BTreeMap::new();
    let mut cursor = cd_offset;
    for _ in 0..total_entries {
        assert_eq!(&zip_bytes[cursor..cursor + 4], &[0x50, 0x4b, 0x01, 0x02]);
        let method = u16::from_le_bytes(zip_bytes[cursor + 10..cursor + 12].try_into().unwrap());
        let expected_crc =
            u32::from_le_bytes(zip_bytes[cursor + 16..cursor + 20].try_into().unwrap());
        let comp_size =
            u32::from_le_bytes(zip_bytes[cursor + 20..cursor + 24].try_into().unwrap()) as usize;
        let uncomp_size =
            u32::from_le_bytes(zip_bytes[cursor + 24..cursor + 28].try_into().unwrap()) as usize;
        let name_len =
            u16::from_le_bytes(zip_bytes[cursor + 28..cursor + 30].try_into().unwrap()) as usize;
        let extra_len =
            u16::from_le_bytes(zip_bytes[cursor + 30..cursor + 32].try_into().unwrap()) as usize;
        let comment_len =
            u16::from_le_bytes(zip_bytes[cursor + 32..cursor + 34].try_into().unwrap()) as usize;
        let local_offset =
            u32::from_le_bytes(zip_bytes[cursor + 42..cursor + 46].try_into().unwrap()) as usize;
        let name = std::str::from_utf8(&zip_bytes[cursor + 46..cursor + 46 + name_len])
            .unwrap()
            .to_owned();
        cursor += 46 + name_len + extra_len + comment_len;

        assert_eq!(
            &zip_bytes[local_offset..local_offset + 4],
            &[0x50, 0x4b, 0x03, 0x04]
        );
        let l_name_len = u16::from_le_bytes(
            zip_bytes[local_offset + 26..local_offset + 28]
                .try_into()
                .unwrap(),
        ) as usize;
        let l_extra_len = u16::from_le_bytes(
            zip_bytes[local_offset + 28..local_offset + 30]
                .try_into()
                .unwrap(),
        ) as usize;
        let data_start = local_offset + 30 + l_name_len + l_extra_len;
        let raw_slice = &zip_bytes[data_start..data_start + comp_size];

        let is_dir = name.ends_with('/');
        let decoded = match method {
            0 => raw_slice.to_vec(),
            8 => {
                let mut decoder = flate2::read::DeflateDecoder::new(raw_slice);
                let mut buf = Vec::with_capacity(uncomp_size);
                decoder.read_to_end(&mut buf).unwrap();
                buf
            }
            other => panic!("unsupported zip method {other} for {name}"),
        };
        assert_eq!(decoded.len(), uncomp_size, "size mismatch for {name}");
        let mut hasher = crc32fast::Hasher::new();
        hasher.update(&decoded);
        assert_eq!(hasher.finalize(), expected_crc, "crc32 mismatch for {name}");
        out.insert(name, (is_dir, decoded));
    }
    out
}

#[test]
fn chunked_binary_upload_download_zip_archive_conflicts_and_cleanup() {
    use base64::{Engine, engine::general_purpose::STANDARD};
    use sha2::{Digest, Sha256};

    let dir = repo();
    let root = dir.path();
    let root_str = root.display().to_string();
    let workspace = ws::Workspace::new(Arc::new(|_, _| {}));

    let total_len = 13 * 1024 * 1024 + 321;
    let mut big_binary = vec![0_u8; total_len];
    for (idx, byte) in big_binary.iter_mut().enumerate() {
        *byte = match idx % 7 {
            0 => 0x00,
            1 => 0xff,
            2 => 0xfe,
            3 => 0x80,
            _ => ((idx.wrapping_mul(131) ^ (idx >> 9)) & 0xff) as u8,
        };
    }
    let expected_sha = format!("{:x}", Sha256::digest(&big_binary));

    let stats = ws::stat_many(
        root,
        &[
            "a.txt".into(),
            "src".into(),
            "uploads/deep/large.bin".into(),
        ],
    )
    .unwrap();
    assert_eq!(
        stats,
        vec![
            FileStat {
                path: "a.txt".into(),
                exists: true,
                dir: false,
                size: 8,
            },
            FileStat {
                path: "src".into(),
                exists: true,
                dir: true,
                size: 0,
            },
            FileStat {
                path: "uploads/deep/large.bin".into(),
                exists: false,
                dir: false,
                size: 0,
            },
        ]
    );
    assert!(ws::stat_many(root, &["../escape.txt".into()]).is_err());

    let started = workspace
        .upload_start(
            1,
            &UploadStartParams {
                root: root_str.clone(),
                path: "uploads/deep/large.bin".into(),
                overwrite: false,
                size: Some(total_len as u64),
            },
        )
        .unwrap();
    for chunk in big_binary.chunks(512 * 1024) {
        workspace
            .upload_write(
                1,
                &UploadWriteParams {
                    transfer_id: started.transfer_id.clone(),
                    data: STANDARD.encode(chunk),
                },
            )
            .unwrap();
    }
    let finished = workspace.upload_finish(1, &started.transfer_id).unwrap();
    assert_eq!(finished.path, "uploads/deep/large.bin");
    assert_eq!(finished.size, total_len as u64);
    assert_eq!(finished.sha256, expected_sha);
    assert_eq!(
        format!(
            "{:x}",
            Sha256::digest(std::fs::read(root.join("uploads/deep/large.bin")).unwrap())
        ),
        expected_sha
    );

    let conflict_err = workspace
        .upload_start(
            1,
            &UploadStartParams {
                root: root_str.clone(),
                path: "uploads/deep/large.bin".into(),
                overwrite: false,
                size: Some(4),
            },
        )
        .unwrap_err()
        .0;
    assert!(
        conflict_err.contains("exists"),
        "expected conflict error, got: {conflict_err}"
    );

    let aborted_overwrite = workspace
        .upload_start(
            1,
            &UploadStartParams {
                root: root_str.clone(),
                path: "uploads/deep/large.bin".into(),
                overwrite: true,
                size: None,
            },
        )
        .unwrap();
    workspace
        .upload_write(
            1,
            &UploadWriteParams {
                transfer_id: aborted_overwrite.transfer_id.clone(),
                data: STANDARD.encode(b"partial-garbage"),
            },
        )
        .unwrap();
    workspace
        .upload_abort(1, &aborted_overwrite.transfer_id)
        .unwrap();
    assert_eq!(
        std::fs::metadata(root.join("uploads/deep/large.bin"))
            .unwrap()
            .len(),
        total_len as u64,
        "aborted overwrite must preserve original file"
    );
    let deep_entries: Vec<_> = std::fs::read_dir(root.join("uploads/deep"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(deep_entries, vec!["large.bin".to_owned()]);

    let aborted_fresh = workspace
        .upload_start(
            1,
            &UploadStartParams {
                root: root_str.clone(),
                path: "aborted-dir/nested/half.bin".into(),
                overwrite: false,
                size: None,
            },
        )
        .unwrap();
    workspace
        .upload_write(
            1,
            &UploadWriteParams {
                transfer_id: aborted_fresh.transfer_id.clone(),
                data: STANDARD.encode(b"half"),
            },
        )
        .unwrap();
    workspace
        .upload_abort(1, &aborted_fresh.transfer_id)
        .unwrap();
    assert!(
        !root.join("aborted-dir").exists(),
        "aborted upload should prune newly created empty parent directories"
    );

    let dl_file = workspace
        .download_start(1, &root_str, "uploads/deep/large.bin")
        .unwrap();
    assert_eq!(dl_file.name, "large.bin");
    assert!(!dl_file.archive);
    assert_eq!(dl_file.total_bytes, total_len as u64);
    let mut downloaded_bytes = Vec::with_capacity(total_len);
    loop {
        let chunk = workspace
            .download_read(
                1,
                &DownloadReadParams {
                    transfer_id: dl_file.transfer_id.clone(),
                    chunk_size: Some(600_000),
                },
            )
            .unwrap();
        let raw = STANDARD.decode(&chunk.data).unwrap();
        assert_eq!(raw.len(), chunk.bytes_read as usize);
        downloaded_bytes.extend_from_slice(&raw);
        if chunk.eof {
            break;
        }
    }
    assert_eq!(downloaded_bytes.len(), total_len);
    assert_eq!(
        format!("{:x}", Sha256::digest(&downloaded_bytes)),
        expected_sha
    );
    assert!(
        workspace
            .download_read(
                1,
                &DownloadReadParams {
                    transfer_id: dl_file.transfer_id,
                    chunk_size: None,
                },
            )
            .is_err()
    );

    std::fs::create_dir_all(root.join("bundle/empty-sub")).unwrap();
    std::fs::create_dir_all(root.join("bundle/inner")).unwrap();
    std::fs::write(root.join("bundle/inner/数据.bin"), b"\x00\xffzip-payload\n").unwrap();
    std::fs::create_dir_all(root.join(".tiechui/worktrees/wt-skip")).unwrap();
    std::fs::write(
        root.join(".tiechui/worktrees/wt-skip/secret.txt"),
        "do-not-zip\n",
    )
    .unwrap();

    let dl_dir = workspace.download_start(1, &root_str, "bundle").unwrap();
    assert_eq!(dl_dir.name, "bundle.zip");
    assert!(dl_dir.archive);
    assert!(dl_dir.total_bytes > 22);
    let mut zip_buf = Vec::new();
    loop {
        let chunk = workspace
            .download_read(
                1,
                &DownloadReadParams {
                    transfer_id: dl_dir.transfer_id.clone(),
                    chunk_size: Some(4096),
                },
            )
            .unwrap();
        zip_buf.extend_from_slice(&STANDARD.decode(&chunk.data).unwrap());
        if chunk.eof {
            break;
        }
    }
    assert_eq!(zip_buf.len() as u64, dl_dir.total_bytes);
    let bundle_entries = parse_zip_entries(&zip_buf);
    assert_eq!(bundle_entries.get("empty-sub/"), Some(&(true, Vec::new())));
    assert_eq!(
        bundle_entries.get("inner/数据.bin"),
        Some(&(false, b"\x00\xffzip-payload\n".to_vec()))
    );

    let dl_root = workspace.download_start(1, &root_str, "").unwrap();
    assert!(dl_root.archive);
    assert!(dl_root.name.ends_with(".zip"));
    let mut root_zip = Vec::new();
    loop {
        let chunk = workspace
            .download_read(
                1,
                &DownloadReadParams {
                    transfer_id: dl_root.transfer_id.clone(),
                    chunk_size: Some(1024 * 1024),
                },
            )
            .unwrap();
        root_zip.extend_from_slice(&STANDARD.decode(&chunk.data).unwrap());
        if chunk.eof {
            break;
        }
    }
    let root_entries = parse_zip_entries(&root_zip);
    assert!(root_entries.contains_key("a.txt"));
    assert!(root_entries.contains_key("bundle/empty-sub/"));
    assert!(root_entries.contains_key("bundle/inner/数据.bin"));
    assert!(root_entries.contains_key(".gitignore"));
    assert!(
        root_entries
            .keys()
            .all(|k| k != ".git/" && !k.starts_with(".git/") && !k.starts_with(".tiechui")),
        "unexpected entries in root zip: {:?}",
        root_entries.keys().collect::<Vec<_>>()
    );
    assert_eq!(
        format!(
            "{:x}",
            Sha256::digest(&root_entries.get("uploads/deep/large.bin").unwrap().1)
        ),
        expected_sha
    );

    let orphan_up = workspace
        .upload_start(
            77,
            &UploadStartParams {
                root: root_str.clone(),
                path: "disconnect-dir/orphan.bin".into(),
                overwrite: false,
                size: None,
            },
        )
        .unwrap();
    let orphan_dl = workspace.download_start(77, &root_str, "bundle").unwrap();
    workspace.remove_client(77);
    assert!(!root.join("disconnect-dir").exists());
    assert!(
        workspace
            .upload_write(
                77,
                &UploadWriteParams {
                    transfer_id: orphan_up.transfer_id,
                    data: STANDARD.encode(b"x"),
                },
            )
            .is_err()
    );
    assert!(
        workspace
            .download_read(
                77,
                &DownloadReadParams {
                    transfer_id: orphan_dl.transfer_id,
                    chunk_size: None,
                },
            )
            .is_err()
    );

    assert!(
        workspace
            .upload_start(
                1,
                &UploadStartParams {
                    root: root_str.clone(),
                    path: "../escape.bin".into(),
                    overwrite: true,
                    size: None,
                },
            )
            .is_err()
    );
    assert!(
        workspace
            .download_start(1, &root_str, "../escape.bin")
            .is_err()
    );

    #[cfg(unix)]
    {
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret.txt"), "top-secret\n").unwrap();
        std::os::unix::fs::symlink(outside.path(), root.join("sym-out")).unwrap();
        assert!(
            workspace
                .upload_start(
                    1,
                    &UploadStartParams {
                        root: root_str.clone(),
                        path: "sym-out/pwn.bin".into(),
                        overwrite: true,
                        size: None,
                    },
                )
                .is_err()
        );
        assert!(
            workspace
                .download_start(1, &root_str, "sym-out/secret.txt")
                .is_err()
        );

        let slash_up = workspace
            .upload_start(
                1,
                &UploadStartParams {
                    root: root_str.clone(),
                    path: "a/b.txt".into(),
                    overwrite: false,
                    size: None,
                },
            )
            .unwrap();
        workspace
            .upload_write(
                1,
                &UploadWriteParams {
                    transfer_id: slash_up.transfer_id.clone(),
                    data: STANDARD.encode(b"nested-slash"),
                },
            )
            .unwrap();
        let slash_fin = workspace.upload_finish(1, &slash_up.transfer_id).unwrap();
        assert_eq!(slash_fin.path, "a/b.txt");

        let bslash_up = workspace
            .upload_start(
                1,
                &UploadStartParams {
                    root: root_str.clone(),
                    path: "a\\b.txt".into(),
                    overwrite: false,
                    size: None,
                },
            )
            .unwrap();
        workspace
            .upload_write(
                1,
                &UploadWriteParams {
                    transfer_id: bslash_up.transfer_id.clone(),
                    data: STANDARD.encode(b"literal-backslash"),
                },
            )
            .unwrap();
        let bslash_fin = workspace.upload_finish(1, &bslash_up.transfer_id).unwrap();
        assert_eq!(bslash_fin.path, "a\\b.txt");

        let stats = ws::stat_many(root, &["a/b.txt".into(), "a\\b.txt".into()]).unwrap();
        assert_eq!(stats.len(), 2);
        assert_eq!(stats[0].size, b"nested-slash".len() as u64);
        assert_eq!(stats[1].size, b"literal-backslash".len() as u64);

        let dl_bslash = workspace.download_start(1, &root_str, "a\\b.txt").unwrap();
        assert_eq!(dl_bslash.name, "a\\b.txt");
        let chunk_bslash = workspace
            .download_read(
                1,
                &DownloadReadParams {
                    transfer_id: dl_bslash.transfer_id,
                    chunk_size: None,
                },
            )
            .unwrap();
        assert_eq!(
            STANDARD.decode(chunk_bslash.data).unwrap(),
            b"literal-backslash"
        );
        assert_eq!(
            std::fs::read(root.join("a/b.txt")).unwrap(),
            b"nested-slash"
        );
        assert_eq!(
            std::fs::read(root.join("a\\b.txt")).unwrap(),
            b"literal-backslash"
        );
    }

    workspace.close();
}

#[test]
fn download_preallocated_transfer_id_validates_dedupes_and_supports_pre_and_mid_pack_abort() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("project");
    std::fs::create_dir_all(root.join("big")).unwrap();
    let root_str = root.display().to_string();

    let mut payload = vec![0u8; 4 * 1024 * 1024];
    let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
    for chunk in payload.chunks_exact_mut(8) {
        state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
        chunk.copy_from_slice(&state.to_le_bytes());
    }
    for i in 0..10 {
        std::fs::write(root.join(format!("big/blob-{i:02}.bin")), &payload).unwrap();
    }

    let workspace = std::sync::Arc::new(tiechui_workspace::Workspace::new(std::sync::Arc::new(
        |_, _| {},
    )));

    for bad in ["", "bad id", "../bad", "bad/id", &"a".repeat(129)] {
        assert!(
            workspace
                .download_start_with_id(1, &root_str, "big/blob-00.bin", Some(bad))
                .is_err(),
            "expected invalid transfer_id error for {bad:?}"
        );
    }

    let started = workspace
        .download_start_with_id(1, &root_str, "big/blob-00.bin", Some("client-dl-1"))
        .unwrap();
    assert_eq!(started.transfer_id, "client-dl-1");
    assert!(
        workspace
            .download_start_with_id(1, &root_str, "big/blob-00.bin", Some("client-dl-1"))
            .is_err(),
        "duplicate active transfer_id must be rejected"
    );
    assert!(
        workspace.download_abort(2, "client-dl-1").is_err(),
        "another client must not abort client 1's active download"
    );
    workspace.download_abort(1, "client-dl-1").unwrap();

    workspace.download_abort(2, "pre-abort-1").unwrap();
    let isolated = workspace
        .download_start_with_id(1, &root_str, "big/blob-00.bin", Some("pre-abort-1"))
        .unwrap();
    assert_eq!(isolated.transfer_id, "pre-abort-1");
    workspace.download_abort(1, "pre-abort-1").unwrap();

    workspace.download_abort(1, "pre-abort-2").unwrap();
    let pre_err = workspace
        .download_start_with_id(1, &root_str, "big", Some("pre-abort-2"))
        .unwrap_err();
    assert!(
        pre_err.0.contains("cancelled"),
        "expected cancelled error on pre-abort, got {}",
        pre_err.0
    );

    let ws_pack = workspace.clone();
    let pack_root = root_str.clone();
    let pack_handle = std::thread::spawn(move || {
        ws_pack.download_start_with_id(1, &pack_root, "big", Some("mid-pack-1"))
    });
    std::thread::sleep(std::time::Duration::from_millis(15));
    let _ = workspace.download_abort(2, "mid-pack-1");
    workspace.download_abort(1, "mid-pack-1").unwrap();
    let pack_err = pack_handle.join().unwrap().unwrap_err();
    assert!(
        pack_err.0.contains("cancelled"),
        "expected cancelled error on mid-pack abort, got {}",
        pack_err.0
    );
    assert!(
        workspace
            .download_read(
                1,
                &tiechui_protocol::workspace::DownloadReadParams {
                    transfer_id: "mid-pack-1".into(),
                    chunk_size: None,
                },
            )
            .is_err()
    );

    workspace.close();
}

fn reftable_repo() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    git(root, &["init", "-q", "--ref-format=reftable", "-b", "main"]);
    for (key, value) in [
        ("user.name", "Test"),
        ("user.email", "test@example.com"),
        ("commit.gpgsign", "false"),
        ("core.autocrlf", "false"),
    ] {
        git(root, &["config", key, value]);
    }
    write(root, "a.txt", "base\n");
    git(root, &["add", "."]);
    git(root, &["commit", "-q", "-m", "init"]);
    dir
}

#[test]
fn worktree_reftable_reports_real_branch_instead_of_invalid() {
    let repo_dir = reftable_repo();
    let root = repo_dir.path();
    let home = tempfile::tempdir().unwrap();

    let env = BTreeMap::new();
    let created = ws::create_worktree_with_env(home.path(), root, None, &env).unwrap();
    let expected_initial = format!("tiechui/{}", created.name);
    assert_eq!(created.branch, expected_initial);
    assert_ne!(created.branch, ".invalid");

    let listed = ws::list_worktrees_with_env(home.path(), Some(root), &env).unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].branch, expected_initial);

    let wt_path = std::path::PathBuf::from(&created.path);
    assert_eq!(
        ws::session_worktree(home.path(), &wt_path)
            .as_ref()
            .map(|w| w.branch.as_str()),
        Some(expected_initial.as_str())
    );

    git(&wt_path, &["switch", "-q", "-c", "feature/reftable-live"]);
    let switched = ws::list_worktrees_with_env(home.path(), Some(root), &env).unwrap();
    assert_eq!(switched[0].branch, "feature/reftable-live");
    assert_eq!(
        ws::session_worktree(home.path(), &wt_path)
            .as_ref()
            .map(|w| w.branch.as_str()),
        Some("feature/reftable-live")
    );

    git(&wt_path, &["switch", "-q", "--detach", "HEAD"]);
    let detached = ws::list_worktrees_with_env(home.path(), Some(root), &env).unwrap();
    assert_eq!(detached[0].branch, expected_initial);
}

#[test]
fn git_marker_reads_are_bounded_and_do_not_follow_symlinks() {
    let dir = repo();
    let root = dir.path();
    let env = BTreeMap::new();
    let sha = oid(root, "HEAD");

    let seq_dir = root.join(".git/sequencer");
    std::fs::create_dir_all(&seq_dir).unwrap();
    let todo_path = seq_dir.join("todo");

    let oversized_todo = format!("pick {sha} first\n{}", "# pad\n".repeat(1024));
    assert!(oversized_todo.len() > 4096);
    std::fs::write(&todo_path, oversized_todo).unwrap();
    assert_eq!(
        ws::status_with_env(root, &env).unwrap().unwrap().operation,
        None,
        "oversized sequencer/todo must be rejected"
    );
    std::fs::remove_file(&todo_path).unwrap();

    #[cfg(unix)]
    {
        let external = tempfile::tempdir().unwrap();
        let target = external.path().join("external-todo");
        std::fs::write(&target, format!("pick {sha} symlinked\n")).unwrap();
        std::os::unix::fs::symlink(&target, &todo_path).unwrap();
        assert_eq!(
            ws::status_with_env(root, &env).unwrap().unwrap().operation,
            None,
            "symlinked sequencer/todo must not be followed"
        );
        std::fs::remove_file(&todo_path).unwrap();
    }

    let home = tempfile::tempdir().unwrap();
    let wt = ws::create_worktree_with_env(home.path(), root, None, &env).unwrap();
    let wt_path = std::path::PathBuf::from(&wt.path);
    let wt_git_dir =
        std::path::PathBuf::from(git(&wt_path, &["rev-parse", "--absolute-git-dir"]).trim());
    let head_path = wt_git_dir.join("HEAD");
    let orig_head = std::fs::read(&head_path).unwrap();

    let oversized_head = format!("ref: refs/heads/huge-{}\n", "a".repeat(5000));
    std::fs::write(&head_path, oversized_head).unwrap();
    assert_eq!(
        ws::session_worktree(home.path(), &wt_path)
            .as_ref()
            .map(|w| w.branch.as_str()),
        Some(wt.branch.as_str()),
        "oversized HEAD must not be read"
    );

    #[cfg(unix)]
    {
        let external = tempfile::tempdir().unwrap();
        let target = external.path().join("external-head");
        std::fs::write(&target, "ref: refs/heads/leaked-branch\n").unwrap();
        std::fs::remove_file(&head_path).unwrap();
        std::os::unix::fs::symlink(&target, &head_path).unwrap();
        assert_eq!(
            ws::session_worktree(home.path(), &wt_path)
                .as_ref()
                .map(|w| w.branch.as_str()),
            Some(wt.branch.as_str()),
            "symlinked HEAD must not be followed"
        );
        std::fs::remove_file(&head_path).unwrap();
    }
    std::fs::write(&head_path, orig_head).unwrap();

    let exclude_path = root.join(".git/info/exclude");
    let mut exclude = std::fs::read_to_string(&exclude_path).unwrap_or_default();
    exclude.push_str("\nsecret-excluded.txt\n");
    std::fs::write(&exclude_path, exclude).unwrap();
    write(&wt_path, "secret-excluded.txt", "hidden\n");

    let tree_normal = ws::tree(&wt_path).unwrap();
    assert!(
        tree_normal
            .entries
            .iter()
            .any(|e| e.path == "secret-excluded.txt" && e.ignored),
        "baseline linked worktree should apply info/exclude"
    );

    let commondir_path = wt_git_dir.join("commondir");
    let orig_commondir = std::fs::read(&commondir_path).unwrap();
    let padded_commondir = format!("{}../..\n", " ".repeat(4500));
    std::fs::write(&commondir_path, padded_commondir).unwrap();
    let tree_oversized_common = ws::tree(&wt_path).unwrap();
    assert!(
        tree_oversized_common
            .entries
            .iter()
            .any(|e| e.path == "secret-excluded.txt" && !e.ignored),
        "oversized commondir must not be read"
    );

    #[cfg(unix)]
    {
        let external = tempfile::tempdir().unwrap();
        let target_common = external.path().join("external-commondir");
        std::fs::write(&target_common, &orig_commondir).unwrap();
        std::fs::remove_file(&commondir_path).unwrap();
        std::os::unix::fs::symlink(&target_common, &commondir_path).unwrap();
        let tree_sym_common = ws::tree(&wt_path).unwrap();
        assert!(
            tree_sym_common
                .entries
                .iter()
                .any(|e| e.path == "secret-excluded.txt" && !e.ignored),
            "symlinked commondir must not be followed"
        );
        std::fs::remove_file(&commondir_path).unwrap();
    }
    std::fs::write(&commondir_path, orig_commondir).unwrap();

    let dot_git_path = wt_path.join(".git");
    let orig_dot_git = std::fs::read(&dot_git_path).unwrap();
    let padded_dot_git = format!("gitdir: {}{}\n", wt_git_dir.display(), " ".repeat(4500));
    std::fs::write(&dot_git_path, padded_dot_git).unwrap();
    let tree_oversized_git = ws::tree(&wt_path).unwrap();
    assert!(
        tree_oversized_git
            .entries
            .iter()
            .any(|e| e.path == "secret-excluded.txt" && !e.ignored),
        "oversized .git file must not be read"
    );

    #[cfg(unix)]
    {
        let external = tempfile::tempdir().unwrap();
        let target_dot_git = external.path().join("external-dot-git");
        std::fs::write(&target_dot_git, &orig_dot_git).unwrap();
        std::fs::remove_file(&dot_git_path).unwrap();
        std::os::unix::fs::symlink(&target_dot_git, &dot_git_path).unwrap();
        let tree_sym_git = ws::tree(&wt_path).unwrap();
        assert!(
            tree_sym_git
                .entries
                .iter()
                .any(|e| e.path == "secret-excluded.txt" && !e.ignored),
            "symlinked .git file must not be followed"
        );
        std::fs::remove_file(&dot_git_path).unwrap();
    }
    std::fs::write(&dot_git_path, orig_dot_git).unwrap();
}

#[test]
fn git_remote_error_redacts_url_credentials_and_preserves_ssh_user() {
    let dir = repo();
    let root = dir.path();
    git(root, &["config", "http.proxy", "http://:0"]);
    git(
        root,
        &[
            "remote",
            "add",
            "origin",
            "https://user:super_secret@example.invalid/org/repo.git",
        ],
    );

    let cases = [
        (
            "https://user:super_secret@example.invalid/org/repo.git",
            "super_secret",
            "https://example.invalid/org/repo.git",
        ),
        (
            "https://:pat_empty_user@dev.azure.com/org/proj/_git/repo",
            "pat_empty_user",
            "https://dev.azure.com/org/proj/_git/repo",
        ),
        (
            "https://ghp_empty_pass:@github.com/org/repo.git",
            "ghp_empty_pass",
            "https://github.com/org/repo.git",
        ),
        (
            "https://token_only_secret@github.com/org/repo.git",
            "token_only_secret",
            "https://github.com/org/repo.git",
        ),
        (
            "https://alice@corp.com:real_mail_s3cret@example.invalid/org/repo.git",
            "real_mail_s3cret",
            "https://example.invalid/org/repo.git",
        ),
    ];

    let env = BTreeMap::new();
    for (url, secret, expected_host_url) in cases {
        git(root, &["remote", "set-url", "origin", url]);
        let err = ws::run_with_env(root, &GitOp::Fetch, &env).unwrap_err().0;
        assert!(
            !err.contains(secret),
            "credential {secret} leaked in error: {err}"
        );
        assert!(
            err.contains(expected_host_url),
            "expected redacted URL {expected_host_url} in error: {err}"
        );
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let fake_bin = tempfile::tempdir().unwrap();
        let fake_git = fake_bin.path().join("git");
        std::fs::write(
            &fake_git,
            concat!(
                "#!/bin/sh\n",
                "printf '%s\\n' ",
                "\"fatal: repository 'https://alice@corp.com:mail_s3cret@gitlab.com/org/repo.git' not found\" ",
                "\"fatal: ssh://alice@corp.com:ssh_s3cret@host/repo ssh://git@host:22/repo git@host:org/repo.git\" ",
                "\"fatal: https://user:pa\\\"ss@host/repo https://user:pa<s>s@host/repo https://to\\\"ken@host/repo\" ",
                ">&2\n",
                "exit 128\n",
            ),
        )
        .unwrap();
        std::fs::set_permissions(&fake_git, std::fs::Permissions::from_mode(0o700)).unwrap();

        let fake_env = BTreeMap::from([("PATH".into(), fake_bin.path().display().to_string())]);
        let err = ws::run_with_env(root, &GitOp::Fetch, &fake_env)
            .unwrap_err()
            .0;
        for leaked in [
            "mail_s3cret",
            "ssh_s3cret",
            "alice@corp.com",
            "pa\"ss",
            "pa<s>s",
            "to\"ken",
        ] {
            assert!(!err.contains(leaked), "leaked {leaked} in: {err}");
        }
        assert!(
            err.contains("'https://gitlab.com/org/repo.git'"),
            "missing redacted gitlab URL: {err}"
        );
        assert!(
            err.contains("ssh://host/repo ssh://git@host:22/repo git@host:org/repo.git"),
            "expected ssh://git@host and git@host preserved: {err}"
        );
        assert!(
            err.contains("https://host/repo https://host/repo https://host/repo"),
            "missing redacted quoted/bracketed URLs: {err}"
        );
    }
}

fn cleanup_idle_now(home: &Path, created_at: u64) -> WorktreeCleanupStatus {
    ws::cleanup_worktrees_with_env(
        home,
        ws::WorktreeCleanupPolicy {
            auto_clean_idle_days: Some(1),
            auto_clean_on_session_delete: false,
        },
        &[],
        created_at.saturating_add(2 * 86_400_000),
        &BTreeMap::new(),
    )
    .unwrap()
}

#[test]
fn worktree_remove_and_cleanup_refuse_autostash_including_reftable() {
    let dir = repo();
    let root = dir.path();
    let home = tempfile::tempdir().unwrap();
    let env = BTreeMap::new();
    let head_sha = oid(root, "HEAD");

    for marker in [
        "rebase-merge/autostash",
        "rebase-apply/autostash",
        "MERGE_AUTOSTASH",
    ] {
        let wt = ws::create_worktree_with_env(home.path(), root, None, &env).unwrap();
        let wt_path = std::path::PathBuf::from(&wt.path);
        let wt_git_dir =
            std::path::PathBuf::from(git(&wt_path, &["rev-parse", "--absolute-git-dir"]).trim());
        let marker_path = wt_git_dir.join(marker);
        if let Some(parent) = marker_path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(&marker_path, format!("{head_sha}\n")).unwrap();
        assert_eq!(git(&wt_path, &["status", "--porcelain"]), "");

        let err = ws::remove_worktree_with_env(home.path(), &wt_path, false, &env)
            .unwrap_err()
            .0;
        assert!(
            err.contains("autostash"),
            "expected autostash reason for {marker}, got: {err}"
        );
        assert!(wt_path.is_dir(), "{marker}: worktree must stay intact");

        let cleanup = cleanup_idle_now(home.path(), wt.created_at);
        assert!(cleanup.removed.is_empty());
        assert!(
            cleanup
                .skipped
                .iter()
                .any(|s| s.path == wt.path && s.reason.contains("autostash")),
            "expected cleanup skip for {marker}, got: {:?}",
            cleanup.skipped
        );
        assert!(wt_path.is_dir());

        ws::remove_worktree_with_env(home.path(), &wt_path, true, &env).unwrap();
        assert!(!wt_path.exists());
    }

    let rt_dir = reftable_repo();
    let rt_root = rt_dir.path();
    let rt_home = tempfile::tempdir().unwrap();

    let rt_wt = ws::create_worktree_with_env(rt_home.path(), rt_root, None, &env).unwrap();
    let rt_wt_path = std::path::PathBuf::from(&rt_wt.path);
    let rt_wt_git_dir =
        std::path::PathBuf::from(git(&rt_wt_path, &["rev-parse", "--absolute-git-dir"]).trim());
    let rt_sha = oid(&rt_wt_path, "HEAD");
    git(&rt_wt_path, &["update-ref", "MERGE_AUTOSTASH", &rt_sha]);
    assert!(!rt_wt_git_dir.join("MERGE_AUTOSTASH").exists());
    assert_eq!(git(&rt_wt_path, &["status", "--porcelain"]), "");

    let rt_err = ws::remove_worktree_with_env(rt_home.path(), &rt_wt_path, false, &env)
        .unwrap_err()
        .0;
    assert!(
        rt_err.contains("MERGE_AUTOSTASH"),
        "expected MERGE_AUTOSTASH reason on reftable, got: {rt_err}"
    );
    assert!(rt_wt_path.is_dir());

    let rt_cleanup = cleanup_idle_now(rt_home.path(), rt_wt.created_at);
    assert!(rt_cleanup.removed.is_empty());
    assert!(
        rt_cleanup
            .skipped
            .iter()
            .any(|s| s.path == rt_wt.path && s.reason.contains("MERGE_AUTOSTASH")),
        "expected reftable cleanup skip, got: {:?}",
        rt_cleanup.skipped
    );

    ws::remove_worktree_with_env(rt_home.path(), &rt_wt_path, true, &env).unwrap();
    assert!(!rt_wt_path.exists());
}

#[test]
fn worktree_remove_and_cleanup_refuse_in_progress_git_operations() {
    let dir = repo();
    let root = dir.path();
    let home = tempfile::tempdir().unwrap();
    let env = BTreeMap::new();
    let head_sha = oid(root, "HEAD");

    let cases: [(&str, &str, &str, &str); 4] = [
        (
            "rebase-merge/head-name",
            "refs/heads/main\n",
            "rebase",
            "变基",
        ),
        ("MERGE_HEAD", &format!("{head_sha}\n"), "merge", "合并"),
        (
            "CHERRY_PICK_HEAD",
            &format!("{head_sha}\n"),
            "cherry-pick",
            "cherry-pick",
        ),
        (
            "sequencer/todo",
            &format!("pick {head_sha} step\n"),
            "sequencer",
            "cherry-pick",
        ),
    ];

    for (marker, body, label, expected_hint) in cases {
        let wt = ws::create_worktree_with_env(home.path(), root, None, &env).unwrap();
        let wt_path = std::path::PathBuf::from(&wt.path);
        let wt_git_dir =
            std::path::PathBuf::from(git(&wt_path, &["rev-parse", "--absolute-git-dir"]).trim());
        let marker_path = wt_git_dir.join(marker);
        if let Some(parent) = marker_path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(&marker_path, body).unwrap();
        assert_eq!(git(&wt_path, &["status", "--porcelain"]), "");

        let err = ws::remove_worktree_with_env(home.path(), &wt_path, false, &env)
            .unwrap_err()
            .0;
        assert!(
            err.contains(expected_hint),
            "expected {expected_hint} reason for {label}, got: {err}"
        );
        assert!(wt_path.is_dir());

        let cleanup = cleanup_idle_now(home.path(), wt.created_at);
        assert!(cleanup.removed.is_empty());
        assert!(
            cleanup
                .skipped
                .iter()
                .any(|s| s.path == wt.path && s.reason.contains(expected_hint)),
            "expected cleanup skip for {label}, got: {:?}",
            cleanup.skipped
        );

        ws::remove_worktree_with_env(home.path(), &wt_path, true, &env).unwrap();
        assert!(!wt_path.exists());
    }
}

#[test]
fn worktree_remove_and_cleanup_protect_unreferenced_detached_head_commits() {
    let dir = repo();
    let root = dir.path();
    let home = tempfile::tempdir().unwrap();
    let env = BTreeMap::new();

    let wt_orphan = ws::create_worktree_with_env(home.path(), root, None, &env).unwrap();
    let wt_orphan_path = std::path::PathBuf::from(&wt_orphan.path);
    git(&wt_orphan_path, &["switch", "-q", "--detach"]);
    write(&wt_orphan_path, "orphan.txt", "unreferenced commit\n");
    git(&wt_orphan_path, &["add", "orphan.txt"]);
    git(&wt_orphan_path, &["commit", "-q", "-m", "detached orphan"]);
    git(
        &wt_orphan_path,
        &["update-ref", "refs/tiechui/checkpoints/test", "HEAD"],
    );
    assert_eq!(git(&wt_orphan_path, &["status", "--porcelain"]), "");

    let err = ws::remove_worktree_with_env(home.path(), &wt_orphan_path, false, &env)
        .unwrap_err()
        .0;
    assert!(
        err.contains("分离 HEAD") || err.contains("detached HEAD"),
        "expected detached HEAD reason, got: {err}"
    );
    assert!(wt_orphan_path.is_dir());

    let cleanup = cleanup_idle_now(home.path(), wt_orphan.created_at);
    assert!(cleanup.removed.is_empty());
    assert!(
        cleanup
            .skipped
            .iter()
            .any(|s| s.path == wt_orphan.path && s.reason.contains("分离 HEAD")),
        "expected detached HEAD cleanup skip, got: {:?}",
        cleanup.skipped
    );

    ws::remove_worktree_with_env(home.path(), &wt_orphan_path, true, &env).unwrap();
    assert!(!wt_orphan_path.exists());

    let wt_reachable = ws::create_worktree_with_env(home.path(), root, None, &env).unwrap();
    let wt_reachable_path = std::path::PathBuf::from(&wt_reachable.path);
    git(&wt_reachable_path, &["switch", "-q", "--detach", "main"]);
    ws::remove_worktree_with_env(home.path(), &wt_reachable_path, false, &env).unwrap();
    assert!(!wt_reachable_path.exists());

    let rt_dir = reftable_repo();
    let rt_root = rt_dir.path();
    let rt_home = tempfile::tempdir().unwrap();

    let rt_wt = ws::create_worktree_with_env(rt_home.path(), rt_root, None, &env).unwrap();
    let rt_wt_path = std::path::PathBuf::from(&rt_wt.path);
    git(&rt_wt_path, &["switch", "-q", "--detach"]);
    write(&rt_wt_path, "rt-orphan.txt", "orphan\n");
    git(&rt_wt_path, &["add", "rt-orphan.txt"]);
    git(&rt_wt_path, &["commit", "-q", "-m", "rt orphan"]);

    let rt_err = ws::remove_worktree_with_env(rt_home.path(), &rt_wt_path, false, &env)
        .unwrap_err()
        .0;
    assert!(
        rt_err.contains("分离 HEAD"),
        "expected detached HEAD reason on reftable, got: {rt_err}"
    );
    assert!(rt_wt_path.is_dir());
    ws::remove_worktree_with_env(rt_home.path(), &rt_wt_path, true, &env).unwrap();
    assert!(!rt_wt_path.exists());
}

#[test]
fn worktree_remove_and_cleanup_catch_same_size_edit_under_minimal_checkstat() {
    let dir = repo();
    let root = dir.path();
    let home = tempfile::tempdir().unwrap();
    let env = BTreeMap::new();

    let wt = ws::create_worktree_with_env(home.path(), root, None, &env).unwrap();
    let wt_path = std::path::PathBuf::from(&wt.path);
    let target = wt_path.join("a.txt");
    let orig = std::fs::read_to_string(&target).unwrap();
    let edited = orig.replace("one", "ONE");
    assert_eq!(orig.len(), edited.len());

    let past = std::time::UNIX_EPOCH + Duration::from_secs(1_577_836_800);
    std::fs::OpenOptions::new()
        .write(true)
        .open(&target)
        .unwrap()
        .set_modified(past)
        .unwrap();
    git(&wt_path, &["add", "a.txt"]);
    git(&wt_path, &["config", "core.checkStat", "minimal"]);
    git(&wt_path, &["config", "core.trustctime", "false"]);

    let replacement = wt_path.join("a.txt.next");
    std::fs::write(&replacement, &edited).unwrap();
    std::fs::OpenOptions::new()
        .write(true)
        .open(&replacement)
        .unwrap()
        .set_modified(past)
        .unwrap();
    #[expect(
        clippy::disallowed_methods,
        reason = "simulate atomic same-size replacement preserving mtime"
    )]
    std::fs::rename(&replacement, &target).unwrap();

    assert_eq!(
        git(&wt_path, &["status", "--porcelain"]),
        "",
        "expected minimal checkStat to hide same-size same-mtime edit"
    );

    let err = ws::remove_worktree_with_env(home.path(), &wt_path, false, &env)
        .unwrap_err()
        .0;
    assert!(
        err.contains("uncommitted changes") || err.contains("未提交改动"),
        "expected dirty refusal under checkStat=minimal, got: {err}"
    );
    assert_eq!(std::fs::read_to_string(&target).unwrap(), edited);

    let cleanup = cleanup_idle_now(home.path(), wt.created_at);
    assert!(cleanup.removed.is_empty());
    assert!(
        cleanup
            .skipped
            .iter()
            .any(|s| s.path == wt.path && s.reason.contains("未提交改动")),
        "expected cleanup skip under checkStat=minimal, got: {:?}",
        cleanup.skipped
    );
    assert_eq!(std::fs::read_to_string(&target).unwrap(), edited);

    ws::remove_worktree_with_env(home.path(), &wt_path, true, &env).unwrap();
    assert!(!wt_path.exists());
}

#[cfg(unix)]
#[test]
fn worktree_remove_unforced_refuses_toctou_untracked_file_without_force_fallback() {
    use std::os::unix::fs::PermissionsExt;

    let dir = repo();
    let root = dir.path();
    let home = tempfile::tempdir().unwrap();
    let env = BTreeMap::new();
    let wt = ws::create_worktree_with_env(home.path(), root, None, &env).unwrap();
    let wt_path = std::path::PathBuf::from(&wt.path);

    let real_git = String::from_utf8(Command::new("which").arg("git").output().unwrap().stdout)
        .unwrap()
        .trim()
        .to_owned();
    let wrapper_dir = tempfile::tempdir().unwrap();
    let wrapper_git = wrapper_dir.path().join("git");
    let args_log = wrapper_dir.path().join("remove-args.txt");
    std::fs::write(
        &wrapper_git,
        format!(
            concat!(
                "#!/bin/sh\n",
                "for arg in \"$@\"; do\n",
                "  if [ \"$arg\" = \"remove\" ]; then\n",
                "    printf '%s\\n' \"$@\" > '{args_log}'\n",
                "    printf 'raced-content\\n' > '{wt}/raced.txt'\n",
                "    break\n",
                "  fi\n",
                "done\n",
                "exec '{real_git}' \"$@\"\n",
            ),
            args_log = args_log.display(),
            wt = wt_path.display(),
            real_git = real_git,
        ),
    )
    .unwrap();
    std::fs::set_permissions(&wrapper_git, std::fs::Permissions::from_mode(0o700)).unwrap();

    let orig_path = std::env::var("PATH").unwrap_or_default();
    let race_env = BTreeMap::from([(
        "PATH".into(),
        format!("{}:{orig_path}", wrapper_dir.path().display()),
    )]);

    let err = ws::remove_worktree_with_env(home.path(), &wt_path, false, &race_env)
        .unwrap_err()
        .0;
    assert!(
        err.contains("uncommitted changes") || err.contains("modified or untracked"),
        "expected unforced git worktree remove refusal, got: {err}"
    );
    assert_eq!(
        std::fs::read_to_string(wt_path.join("raced.txt")).unwrap(),
        "raced-content\n",
        "raced untracked file must survive non-forced removal"
    );
    let logged_args = std::fs::read_to_string(&args_log).unwrap();
    assert!(
        logged_args.contains("core.checkStat=default"),
        "{logged_args}"
    );
    assert!(
        logged_args.contains("core.trustctime=true"),
        "{logged_args}"
    );
    assert!(
        logged_args.contains("status.showUntrackedFiles=normal"),
        "{logged_args}"
    );
    assert!(!logged_args.contains("--force"), "{logged_args}");

    ws::remove_worktree_with_env(home.path(), &wt_path, true, &env).unwrap();
    assert!(!wt_path.exists());
}

#[cfg(unix)]
#[test]
fn worktree_remove_unforced_forces_c_locale_for_dirty_refusal_detection() {
    use std::os::unix::fs::PermissionsExt;

    let dir = repo();
    let root = dir.path();
    let home = tempfile::tempdir().unwrap();
    let env = BTreeMap::new();
    let wt = ws::create_worktree_with_env(home.path(), root, None, &env).unwrap();
    let wt_path = std::path::PathBuf::from(&wt.path);

    let real_git = String::from_utf8(Command::new("which").arg("git").output().unwrap().stdout)
        .unwrap()
        .trim()
        .to_owned();
    let wrapper_dir = tempfile::tempdir().unwrap();
    let wrapper_git = wrapper_dir.path().join("git");
    let locale_log = wrapper_dir.path().join("remove-locale.txt");
    std::fs::write(
        &wrapper_git,
        format!(
            concat!(
                "#!/bin/sh\n",
                "for arg in \"$@\"; do\n",
                "  if [ \"$arg\" = \"remove\" ]; then\n",
                "    printf 'LC_ALL=%s\\nLANGUAGE=%s\\n' \"$LC_ALL\" \"$LANGUAGE\" > '{locale_log}'\n",
                "    printf 'raced-content\\n' > '{wt}/raced.txt'\n",
                "    if [ \"$LC_ALL\" != \"C\" ]; then\n",
                "      printf 'fatal: 工作区包含修改或未跟踪的文件\\n' >&2\n",
                "      exit 128\n",
                "    fi\n",
                "    break\n",
                "  fi\n",
                "done\n",
                "exec '{real_git}' \"$@\"\n",
            ),
            locale_log = locale_log.display(),
            wt = wt_path.display(),
            real_git = real_git,
        ),
    )
    .unwrap();
    std::fs::set_permissions(&wrapper_git, std::fs::Permissions::from_mode(0o700)).unwrap();

    let orig_path = std::env::var("PATH").unwrap_or_default();
    let race_env = BTreeMap::from([
        (
            "PATH".into(),
            format!("{}:{orig_path}", wrapper_dir.path().display()),
        ),
        ("LC_ALL".into(), "zh_CN.UTF-8".into()),
        ("LANG".into(), "zh_CN.UTF-8".into()),
        ("LANGUAGE".into(), "zh_CN:zh".into()),
    ]);

    let err = ws::remove_worktree_with_env(home.path(), &wt_path, false, &race_env)
        .unwrap_err()
        .0;
    assert!(
        err.starts_with("worktree has uncommitted changes: ")
            && err.contains("modified or untracked files"),
        "expected DIRTY_REFUSAL_PREFIX with English git message, got: {err}"
    );
    assert_eq!(
        std::fs::read_to_string(&locale_log).unwrap(),
        "LC_ALL=C\nLANGUAGE=\n"
    );

    std::fs::remove_file(wt_path.join("raced.txt")).unwrap();
    let cleanup = ws::cleanup_worktrees_with_env(
        home.path(),
        ws::WorktreeCleanupPolicy {
            auto_clean_idle_days: Some(1),
            auto_clean_on_session_delete: false,
        },
        &[],
        wt.created_at.saturating_add(2 * 86_400_000),
        &race_env,
    )
    .unwrap();
    assert!(cleanup.removed.is_empty());
    assert!(
        cleanup
            .skipped
            .iter()
            .any(|s| s.path == wt.path && s.reason.contains("modified or untracked files")),
        "expected cleanup to record skipped worktree under localized env, got: {:?}",
        cleanup.skipped
    );

    ws::remove_worktree_with_env(home.path(), &wt_path, true, &env).unwrap();
    assert!(!wt_path.exists());
}

#[test]
fn search_single_directory_include_preserves_gitignore_and_falls_back_for_typed_ignored_dirs() {
    let dir = repo();
    let root = dir.path();
    let outside = tempfile::tempdir().unwrap();
    write(outside.path(), "secret.txt", "needle\n");
    write(root, ".gitignore", "node_modules/\ntarget/\ndist/\n");
    write(root, "packages/app/own.rs", "needle\n");
    write(
        root,
        "packages/app/node_modules/pkg/index.js",
        "needle\nonly_ignored\n",
    );
    write(root, "packages/app/target/build.rs", "needle\n");
    write(root, "packages/app/dist/built.js", "needle\nonly_in_dist\n");
    write(root, "dist/top.js", "only_top_dist\n");
    write(root, "other/own.rs", "needle\n");
    write(root, ".git/config-note.txt", "needle\n");
    #[cfg(unix)]
    std::os::unix::fs::symlink(outside.path(), root.join("packages/link")).unwrap();

    let paths = |query: &str, include: &[&str], exclude: &[&str]| -> Vec<String> {
        ws::search(
            root,
            &SearchParams {
                query: query.into(),
                include: include.iter().map(|s| (*s).into()).collect(),
                exclude: exclude.iter().map(|s| (*s).into()).collect(),
                ..Default::default()
            },
        )
        .unwrap()
        .groups
        .into_iter()
        .map(|g| g.path)
        .collect()
    };

    assert_eq!(
        paths("needle", &["packages/app/**"], &[]),
        vec!["packages/app/own.rs"]
    );
    assert!(
        paths("only_ignored", &["packages/app/**"], &[]).is_empty(),
        "folder menu /** must not fall back into ignored files"
    );
    assert_eq!(
        paths("needle", &["packages/app"], &[]),
        vec!["packages/app/own.rs"]
    );
    assert_eq!(
        paths("needle", &["./packages/app"], &[]),
        vec!["packages/app/own.rs"]
    );
    assert_eq!(
        paths("only_in_dist", &["packages/app"], &[]),
        vec!["packages/app/dist/built.js"]
    );
    assert_eq!(paths("only_top_dist", &["dist"], &[]), vec!["dist/top.js"]);
    assert!(
        paths("only_in_dist", &["packages/app"], &["packages/app/dist"]).is_empty(),
        "exclude must still apply during ignored fallback"
    );

    write(root, ".gitignore", "node_modules/\ntarget/\n**/dist/**\n");
    assert_eq!(
        paths("only_in_dist", &["packages/app/dist"], &[]),
        vec!["packages/app/dist/built.js"]
    );
    assert!(
        paths("only_in_dist", &["packages/app/dist/**"], &[]).is_empty(),
        "trailing /** keeps .gitignore rules even on zero hits"
    );

    assert!(paths("needle", &["../outside/**"], &[]).is_empty());
    assert!(paths("needle", &[".git/**"], &[]).is_empty());
    #[cfg(unix)]
    assert!(paths("needle", &["packages/link/**"], &[]).is_empty());

    let wt_parent = tempfile::tempdir().unwrap();
    let wt_root = wt_parent.path().join("wt-sub");
    git(
        root,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "wt-sub",
            wt_root.to_str().unwrap(),
        ],
    );
    write(&wt_root, ".gitignore", "node_modules/\n");
    write(&wt_root, "packages/app/own.rs", "wt_needle\n");
    write(
        &wt_root,
        "packages/app/node_modules/pkg/index.js",
        "wt_needle\n",
    );
    let wt_hits: Vec<String> = ws::search(
        &wt_root,
        &SearchParams {
            query: "wt_needle".into(),
            include: vec!["packages/app/**".into()],
            ..Default::default()
        },
    )
    .unwrap()
    .groups
    .into_iter()
    .map(|g| g.path)
    .collect();
    assert_eq!(wt_hits, vec!["packages/app/own.rs"]);
}

#[test]
fn search_linked_worktree_subdir_honors_anchored_ancestor_ignores_and_negation() {
    let dir = repo();
    let root = dir.path();
    let wt_parent = tempfile::tempdir().unwrap();
    write(wt_parent.path(), ".gitignore", "own.rs\n");
    let wt_root = wt_parent.path().join("wt-anchored");
    git(
        root,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "wt-anchored",
            wt_root.to_str().unwrap(),
        ],
    );

    write(
        &wt_root,
        ".gitignore",
        concat!(
            "packages/app/node_modules/\n",
            "/packages/app/dist/\n",
            "packages/app/logs/*.log\n",
            "packages/app/re-included.txt\n",
        ),
    );
    write(
        &wt_root,
        "packages/.gitignore",
        "app/generated/\napp/same-dir-keep.txt\n!app/re-included.txt\n",
    );
    write(&wt_root, "packages/.ignore", "!app/same-dir-keep.txt\n");
    write(&wt_root, "packages/app/.gitignore", "!logs/keep.log\n");

    let exclude_path = root.join(".git/info/exclude");
    let mut exclude = std::fs::read_to_string(&exclude_path).unwrap_or_default();
    exclude.push_str("\npackages/app/local-secret.txt\n");
    std::fs::write(&exclude_path, exclude).unwrap();

    write(&wt_root, "packages/app/own.rs", "anchored_needle\n");
    write(
        &wt_root,
        "packages/app/node_modules/pkg/index.js",
        "anchored_needle\n",
    );
    write(&wt_root, "packages/app/dist/bundle.js", "anchored_needle\n");
    write(
        &wt_root,
        "packages/app/generated/out.rs",
        "anchored_needle\n",
    );
    write(
        &wt_root,
        "packages/app/local-secret.txt",
        "anchored_needle\n",
    );
    write(&wt_root, "packages/app/logs/drop.log", "anchored_needle\n");
    write(&wt_root, "packages/app/logs/keep.log", "anchored_needle\n");
    write(
        &wt_root,
        "packages/app/re-included.txt",
        "anchored_needle\n",
    );
    write(
        &wt_root,
        "packages/app/same-dir-keep.txt",
        "anchored_needle\n",
    );

    let search_paths = |include: &[&str]| -> Vec<String> {
        ws::search(
            &wt_root,
            &SearchParams {
                query: "anchored_needle".into(),
                include: include.iter().map(|s| (*s).into()).collect(),
                ..Default::default()
            },
        )
        .unwrap()
        .groups
        .into_iter()
        .map(|g| g.path)
        .collect()
    };

    let expected = vec![
        "packages/app/logs/keep.log",
        "packages/app/own.rs",
        "packages/app/re-included.txt",
        "packages/app/same-dir-keep.txt",
    ];
    assert_eq!(search_paths(&["packages/app/**"]), expected);
    assert_eq!(search_paths(&[]), expected);
}

#[test]
fn search_skips_nested_non_managed_linked_worktrees_unless_explicitly_included() {
    let dir = repo();
    let root = dir.path();
    write(root, "src/main.rs", "shared_needle\n");
    write(root, "sub/own.rs", "shared_needle\n");
    git(root, &["add", "."]);
    git(root, &["commit", "-q", "-m", "seed"]);

    git(root, &["worktree", "add", "-q", "-b", "wt-abs", "wt-abs"]);
    write(root, "wt-abs/src/wt_abs.rs", "shared_needle\nwt_abs_only\n");

    git(
        root,
        &[
            "worktree",
            "add",
            "-q",
            "--relative-paths",
            "-b",
            "wt-rel",
            "sub/wt-rel",
        ],
    );
    write(
        root,
        "sub/wt-rel/src/wt_rel.rs",
        "shared_needle\nwt_rel_only\n",
    );

    git(root, &["worktree", "add", "-q", "-b", "stale-wt", "reused"]);
    std::fs::remove_dir_all(root.join("reused")).unwrap();
    write(root, "reused/keep.rs", "shared_needle\n");

    write(root, ".git/worktrees/oversized/gitdir", &"a".repeat(8192));
    #[cfg(unix)]
    {
        std::fs::create_dir_all(root.join(".git/worktrees/symlinked")).unwrap();
        std::os::unix::fs::symlink(
            root.join("src/main.rs"),
            root.join(".git/worktrees/symlinked/gitdir"),
        )
        .unwrap();
    }

    let paths = |search_root: &Path, query: &str, include: &[&str]| -> Vec<String> {
        ws::search(
            search_root,
            &SearchParams {
                query: query.into(),
                include: include.iter().map(|s| (*s).into()).collect(),
                ..Default::default()
            },
        )
        .unwrap()
        .groups
        .into_iter()
        .map(|g| g.path)
        .collect()
    };

    assert_eq!(
        paths(root, "shared_needle", &[]),
        vec!["reused/keep.rs", "src/main.rs", "sub/own.rs"]
    );
    assert_eq!(
        paths(root, "shared_needle", &["*.rs"]),
        vec!["reused/keep.rs", "src/main.rs", "sub/own.rs"]
    );
    assert_eq!(
        paths(root, "shared_needle", &["sub/**"]),
        vec!["sub/own.rs"]
    );
    assert_eq!(
        paths(root, "wt_abs_only", &["wt-abs/**"]),
        vec!["wt-abs/src/wt_abs.rs"]
    );
    assert_eq!(
        paths(root, "wt_abs_only", &["wt-abs"]),
        vec!["wt-abs/src/wt_abs.rs"]
    );
    assert_eq!(
        paths(root, "wt_rel_only", &["sub/wt-rel/**"]),
        vec!["sub/wt-rel/src/wt_rel.rs"]
    );
    assert_eq!(
        paths(&root.join("wt-abs"), "wt_abs_only", &[]),
        vec!["src/wt_abs.rs"]
    );
}
