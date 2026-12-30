use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{OnceLock, TryLockError};

use regex::Regex;
use tiechui_protocol::workspace::{
    Branches, CommitFile, Comparison, GitChange, GitCommit, GitFileStatus, GitOp, GitOperation,
    GitStatus, PullRequest, PullRequestState,
};

use crate::{Error, Result, fail, fs, lock, win_path, worktree};

mod graph;
pub use graph::graph_with_env;

pub(crate) fn command(
    program: &str,
    root: &Path,
    args: &[&str],
    env: &BTreeMap<String, String>,
) -> Command {
    let mut command = Command::new(resolve_program(program, env));
    command
        .current_dir(root)
        .args(args)
        .stdin(Stdio::null())
        .envs(env)
        // Nothing can answer a prompt or an editor.
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GCM_INTERACTIVE", "never")
        .env("GH_PROMPT_DISABLED", "1")
        .env("GIT_EDITOR", "true")
        .env("GIT_OPTIONAL_LOCKS", "0");
    if program == "git"
        && tiechui_exec::find_env_case_insensitive(env, "GIT_CONFIG_COUNT").is_none()
        && std::env::var_os("GIT_CONFIG_COUNT").is_none()
    {
        command
            .env("GIT_CONFIG_COUNT", "1")
            .env("GIT_CONFIG_KEY_0", "credential.interactive")
            .env("GIT_CONFIG_VALUE_0", "false");
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    for name in tiechui_config::scrubbed_secret_env_vars() {
        command.env_remove(name);
    }
    command
}

fn resolve_program(program: &str, env: &BTreeMap<String, String>) -> PathBuf {
    resolve_program_for_platform(program, env, cfg!(windows))
}

fn resolve_program_for_platform(
    program: &str,
    env: &BTreeMap<String, String>,
    windows: bool,
) -> PathBuf {
    let is_bare = !program.is_empty()
        && !program.contains('/')
        && (!windows || (!program.contains('\\') && !program.contains(':')))
        && Path::new(program).components().count() == 1;
    let Some(path_var) = tiechui_exec::find_env_case_insensitive(env, "PATH").filter(|_| is_bare)
    else {
        return program.into();
    };
    tiechui_exec::split_windows_path_str(path_var, windows)
        .into_iter()
        .flat_map(|dir| program_candidates(&dir, program, windows))
        .find(|candidate| candidate.is_file())
        .unwrap_or_else(|| program.into())
}

fn program_candidates(dir: &Path, program: &str, windows: bool) -> Vec<PathBuf> {
    if windows {
        vec![
            dir.join(format!("{program}.exe")),
            dir.join(format!("{program}.cmd")),
            dir.join(format!("{program}.bat")),
            dir.join(program),
        ]
    } else {
        vec![dir.join(program)]
    }
}

/// Stdout and stderr of a successful run.
fn output(mut command: Command) -> Result<(String, String)> {
    decode_output(command.output()?)
}

fn decode_output(output: std::process::Output) -> Result<(String, String)> {
    decode_status_output(output.status, &output.stdout, &output.stderr)
}

fn url_userpass_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#"\A(?:[^\s/@:?#]+:[^\s/?#]+|[^\s/?#:"<>]*:[^\s/?#"<>]*)@"#)
            .expect("valid url userpass regex")
    })
}

fn https_token_url_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#"(?i)(https?://)(?:[^\s/?#"<>]+|[^\s/@:?#]+)@"#)
            .expect("valid https token url regex")
    })
}

fn has_url_scheme_before(message: &str, separator: usize) -> bool {
    for &byte in message.as_bytes()[..separator].iter().rev() {
        if byte.is_ascii_alphabetic() {
            return true;
        }
        if !byte.is_ascii_digit() && byte != b'+' && byte != b'-' && byte != b'.' {
            return false;
        }
    }
    false
}

fn strip_url_userpass(message: &str) -> Cow<'_, str> {
    let re = url_userpass_re();
    let mut out = String::new();
    let mut retained_start = 0;
    let mut search_from = 0;
    while let Some(rel) = message[search_from..].find("://") {
        let separator = search_from + rel;
        search_from = separator + 3;
        if separator < retained_start || !has_url_scheme_before(message, separator) {
            continue;
        }
        let authority_start = separator + 3;
        if let Some(matched) = re.find(&message[authority_start..]) {
            out.push_str(&message[retained_start..authority_start]);
            retained_start = authority_start + matched.end();
            search_from = retained_start;
        }
    }
    if retained_start == 0 {
        Cow::Borrowed(message)
    } else {
        out.push_str(&message[retained_start..]);
        Cow::Owned(out)
    }
}

/// Strips embedded URL credentials (`user:pass@`, `:token@`, `user:@`, email
/// usernames like `a@b.com:pass@`, and HTTP(S) `token@`) while keeping SSH
/// `git@host` / `ssh://git@host` user-info intact.
pub fn redact_git_url_credentials(message: &str) -> String {
    let without_passwords = strip_url_userpass(message);
    https_token_url_re()
        .replace_all(&without_passwords, "$1")
        .into_owned()
}

pub(crate) fn decode_status_bytes(
    status: std::process::ExitStatus,
    stdout_bytes: &[u8],
    stderr_bytes: &[u8],
) -> Result<Vec<u8>> {
    if !status.success() {
        let stderr = String::from_utf8_lossy(stderr_bytes);
        let stdout = String::from_utf8_lossy(stdout_bytes);
        let message = if stderr.trim().is_empty() {
            stdout.trim()
        } else {
            stderr.trim()
        };
        return fail(redact_git_url_credentials(message));
    }
    Ok(stdout_bytes.to_vec())
}

fn decode_status_output(
    status: std::process::ExitStatus,
    stdout_bytes: &[u8],
    stderr_bytes: &[u8],
) -> Result<(String, String)> {
    let stdout = String::from_utf8_lossy(stdout_bytes).into_owned();
    let stderr = String::from_utf8_lossy(stderr_bytes).into_owned();
    if !status.success() {
        let message = if stderr.trim().is_empty() {
            &stdout
        } else {
            &stderr
        };
        return fail(redact_git_url_credentials(message.trim()));
    }
    Ok((stdout, stderr))
}

pub(crate) fn git(root: &Path, args: &[&str], env: &BTreeMap<String, String>) -> Result<String> {
    Ok(output(command("git", root, args, env))?.0)
}

fn git_with(
    root: &Path,
    args: &[&str],
    paths: &[String],
    env: &BTreeMap<String, String>,
) -> Result<String> {
    let mut command = command("git", root, args, env);
    command.arg("--").args(paths);
    Ok(output(command)?.0)
}

fn count(text: &str) -> u32 {
    text.trim().parse().unwrap_or(0)
}

fn file_status(code: char) -> Option<GitFileStatus> {
    Some(match code {
        'M' | 'T' => GitFileStatus::Modified,
        'A' => GitFileStatus::Added,
        'D' => GitFileStatus::Deleted,
        'R' => GitFileStatus::Renamed,
        'C' => GitFileStatus::Copied,
        _ => return None,
    })
}

/// Line counts by path from `git diff --numstat -z`; binary files count zero.
fn numstat(text: &str) -> HashMap<String, (u32, u32)> {
    let mut stats = HashMap::new();
    let mut fields = text.split('\0');
    while let Some(record) = fields.next() {
        let mut parts = record.splitn(3, '\t');
        let (Some(added), Some(removed), Some(path)) = (parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        // A rename has an empty path, then the old and new paths.
        let path = if path.is_empty() {
            fields.next();
            fields.next().unwrap_or_default()
        } else {
            path
        };
        stats.insert(path.to_owned(), (count(added), count(removed)));
    }
    stats
}

/// Lines of an untracked file, as `git diff --no-index` would count them.
fn lines(root: &Path, path: &str) -> u32 {
    std::fs::read(root.join(path))
        .ok()
        .and_then(fs::text)
        .map_or(0, |text| text.lines().count() as u32)
}

pub(crate) fn sequencer_operation_in_dir(git_dir: &Path) -> Option<GitOperation> {
    let todo =
        fs::read_bounded_no_follow(&git_dir.join("sequencer/todo"), fs::MAX_GIT_MARKER_BYTES)
            .ok()?;
    let first = todo
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty() && !line.starts_with('#'))?;
    match first.split_ascii_whitespace().next()? {
        "pick" | "p" => Some(GitOperation::CherryPick),
        "revert" => Some(GitOperation::Revert),
        _ => None,
    }
}

struct Repo {
    /// The root's path inside the repository, ending in `/` unless empty.
    prefix: String,
    git_dir: PathBuf,
}

impl Repo {
    fn is_am(&self) -> bool {
        self.git_dir.join("rebase-apply").join("applying").exists()
    }

    fn is_rebase(&self) -> bool {
        if self.git_dir.join("rebase-merge").is_dir() {
            return true;
        }
        let apply = self.git_dir.join("rebase-apply");
        apply.is_dir() && !apply.join("applying").exists()
    }

    fn sequencer_operation(&self) -> Option<GitOperation> {
        sequencer_operation_in_dir(&self.git_dir)
    }

    fn operation(&self) -> Option<GitOperation> {
        if self.is_rebase() {
            Some(GitOperation::Rebase)
        } else if self.git_dir.join("MERGE_HEAD").exists() {
            Some(GitOperation::Merge)
        } else if self.git_dir.join("CHERRY_PICK_HEAD").exists() {
            Some(GitOperation::CherryPick)
        } else if self.git_dir.join("REVERT_HEAD").exists() {
            Some(GitOperation::Revert)
        } else {
            self.sequencer_operation()
        }
    }

    fn check_no_operation(&self) -> Result<()> {
        if self.is_am() {
            return fail("git am 正在进行，无法切换分支");
        }
        match self.operation() {
            Some(GitOperation::Merge) => fail("合并正在进行，无法切换分支"),
            Some(GitOperation::Rebase) => fail("变基正在进行，无法切换分支"),
            Some(GitOperation::CherryPick) => fail("cherry-pick 正在进行，无法切换分支"),
            Some(GitOperation::Revert) => fail("revert 正在进行，无法切换分支"),
            None => Ok(()),
        }
    }
}

/// None outside a Git work tree.
fn repo(root: &Path, env: &BTreeMap<String, String>) -> Result<Option<Repo>> {
    let Ok(text) = git(
        root,
        &["rev-parse", "--show-prefix", "--absolute-git-dir"],
        env,
    ) else {
        return Ok(None);
    };
    let lines: Vec<_> = text.lines().collect();
    let [prefix, git_dir] = lines[..] else {
        return fail("Unexpected git rev-parse output");
    };
    Ok(Some(Repo {
        prefix: prefix.to_owned(),
        git_dir: git_dir.into(),
    }))
}

/// Porcelain v2 with `-z`: keep each path in one field and skip a rename's original path.
fn status_records(text: &str) -> impl Iterator<Item = Vec<&str>> {
    let mut records = text.split_terminator('\0');
    std::iter::from_fn(move || {
        let record = records.next()?;
        let fields = match record.as_bytes().first() {
            Some(b'1') => 9,
            Some(b'2') => {
                records.next();
                10
            }
            Some(b'u') => 11,
            Some(b'?') => 2,
            _ => usize::MAX,
        };
        Some(record.splitn(fields, ' ').collect())
    })
}

/// None outside a Git work tree.
pub fn status_with_env(root: &Path, env: &BTreeMap<String, String>) -> Result<Option<GitStatus>> {
    let Some(repo) = repo(root, env)? else {
        return Ok(None);
    };
    let text = git(
        root,
        &[
            "status",
            "--porcelain=v2",
            "--branch",
            "-z",
            "--untracked-files=all",
            "--",
            ".",
        ],
        env,
    )?;
    let index = numstat(&git(
        root,
        &["diff", "--cached", "--numstat", "-z", "--relative"],
        env,
    )?);
    let worktree = numstat(&git(root, &["diff", "--numstat", "-z", "--relative"], env)?);
    let mut status = GitStatus {
        branch: None,
        head: None,
        upstream: None,
        ahead: 0,
        behind: 0,
        operation: repo.operation(),
        changes: vec![],
        conflicts: vec![],
    };
    for fields in status_records(&text) {
        apply_status_record(root, &repo.prefix, &index, &worktree, &mut status, &fields);
    }
    status.changes.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(Some(status))
}

fn apply_status_record(
    root: &Path,
    prefix: &str,
    index: &HashMap<String, (u32, u32)>,
    worktree: &HashMap<String, (u32, u32)>,
    status: &mut GitStatus,
    fields: &[&str],
) {
    let local = |path: &str| path.strip_prefix(prefix).unwrap_or(path).to_owned();
    match fields {
        ["#", ..] => apply_branch_header(status, fields),
        ["?", path] => {
            let path = local(path);
            status.changes.push(GitChange {
                added: lines(root, &path),
                path,
                status: GitFileStatus::Untracked,
                staged: false,
                removed: 0,
            });
        }
        ["u", .., path] => status.conflicts.push(local(path)),
        ["1" | "2", xy, .., path] => {
            push_tracked_changes(status, &local(path), xy, index, worktree);
        }
        _ => {}
    }
}

fn apply_branch_header(status: &mut GitStatus, fields: &[&str]) {
    match fields {
        ["#", "branch.oid", oid] => status.head = (oid != &"(initial)").then(|| (*oid).into()),
        ["#", "branch.head", head] => {
            status.branch = (head != &"(detached)").then(|| (*head).into())
        }
        ["#", "branch.upstream", upstream] => status.upstream = Some((*upstream).into()),
        ["#", "branch.ab", ahead, behind] => {
            status.ahead = count(ahead.trim_start_matches('+'));
            status.behind = count(behind.trim_start_matches('-'));
        }
        _ => {}
    }
}

fn push_tracked_changes(
    status: &mut GitStatus,
    path: &str,
    xy: &str,
    index: &HashMap<String, (u32, u32)>,
    worktree: &HashMap<String, (u32, u32)>,
) {
    let mut codes = xy.chars();
    for (code, staged, stats) in [(codes.next(), true, index), (codes.next(), false, worktree)] {
        if let Some(kind) = code.and_then(file_status) {
            let (added, removed) = stats.get(path).copied().unwrap_or_default();
            status.changes.push(GitChange {
                path: path.to_owned(),
                status: kind,
                staged,
                added,
                removed,
            });
        }
    }
}

/// Files from `--name-status -z` with counts from `--numstat -z`.
fn files(name_status: &str, stats: &HashMap<String, (u32, u32)>) -> Vec<CommitFile> {
    let mut files = Vec::new();
    let mut fields = name_status.split('\0').filter(|field| !field.is_empty());
    while let Some(code) = fields.next() {
        let Some(path) = fields.next() else {
            break;
        };
        let kind = code
            .chars()
            .next()
            .and_then(file_status)
            .unwrap_or(GitFileStatus::Modified);
        let path = if matches!(kind, GitFileStatus::Renamed | GitFileStatus::Copied) {
            fields.next().unwrap_or(path)
        } else {
            path
        };
        let (added, removed) = stats.get(path).copied().unwrap_or_default();
        files.push(CommitFile {
            path: path.to_owned(),
            status: kind,
            added,
            removed,
        });
    }
    files
}

pub fn compare_with_env(
    root: &Path,
    base: &str,
    env: &BTreeMap<String, String>,
) -> Result<Comparison> {
    let Ok(merge_base) = git(root, &["merge-base", "HEAD", base], env) else {
        return Ok(Comparison {
            merge_base: None,
            ahead: 0,
            behind: 0,
            files: vec![],
        });
    };
    let merge_base = merge_base.trim().to_owned();
    let range = format!("HEAD...{base}");
    let counts = git(root, &["rev-list", "--left-right", "--count", &range], env)?;
    let (ahead, behind) = counts.split_once('\t').unwrap_or_default();
    let diff = |format: &str| {
        git(
            root,
            &["diff", format, "-z", "--relative", &merge_base, "HEAD"],
            env,
        )
    };
    let files = files(&diff("--name-status")?, &numstat(&diff("--numstat")?));
    Ok(Comparison {
        merge_base: Some(merge_base),
        ahead: count(ahead),
        behind: count(behind),
        files,
    })
}

pub fn log_with_env(
    root: &Path,
    limit: u32,
    env: &BTreeMap<String, String>,
) -> Result<Vec<GitCommit>> {
    if git(root, &["rev-parse", "--verify", "-q", "HEAD"], env).is_err() {
        return Ok(vec![]);
    }
    let limit = format!("-n{limit}");
    let text = git(
        root,
        &[
            "log",
            &limit,
            "--relative",
            "--no-renames",
            "--raw",
            "--numstat",
            "-z",
            "--format=%x1e%H%x1f%P%x1f%s%x1f%an%x1f%ct%x1f%D%x1f",
        ],
        env,
    )?;
    let mut commits = Vec::new();
    for record in text.split('\x1e').filter(|record| !record.is_empty()) {
        let fields: Vec<_> = record.splitn(7, '\x1f').collect();
        let [hash, parents, subject, author, at, refs, body] = fields[..] else {
            continue;
        };
        commits.push(GitCommit {
            hash: hash.into(),
            parents: parents.split_whitespace().map(str::to_owned).collect(),
            subject: subject.into(),
            author: author.into(),
            at: at.trim().parse::<u64>().unwrap_or(0) * 1000,
            refs: refs
                .split(", ")
                .filter(|r| !r.is_empty())
                .map(str::to_owned)
                .collect(),
            files: raw_files(body),
        });
    }
    Ok(commits)
}

fn raw_files(body: &str) -> Vec<CommitFile> {
    let mut statuses = String::new();
    let mut stats = String::new();
    let mut parts = body.split('\0');
    while let Some(part) = parts.next() {
        let part = part.trim_start_matches('\n');
        if let Some(raw) = part.strip_prefix(':') {
            let code = raw.rsplit(' ').next().unwrap_or("M");
            statuses.push_str(&format!("{code}\0{}\0", parts.next().unwrap_or_default()));
        } else if !part.is_empty() {
            stats.push_str(part);
            stats.push('\0');
        }
    }
    files(&statuses, &numstat(&stats))
}

fn commit_hash(hash: &str) -> Result<&str> {
    if !matches!(hash.len(), 40 | 64) || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
        return fail("提交哈希不合法");
    }
    Ok(hash)
}

fn verify_commit_object<'a>(
    root: &Path,
    hash: &'a str,
    env: &BTreeMap<String, String>,
) -> Result<&'a str> {
    let hash = commit_hash(hash)?;
    let kind = git(root, &["cat-file", "-t", "--", hash], env)?;
    if kind.trim() != "commit" {
        return fail("对象不是提交");
    }
    Ok(hash)
}

pub fn commit_files_with_env(
    root: &Path,
    hash: &str,
    env: &BTreeMap<String, String>,
) -> Result<Vec<CommitFile>> {
    let hash = verify_commit_object(root, hash, env)?;
    let diff = git(
        root,
        &[
            "show",
            "--format=",
            "--no-show-signature",
            "--diff-merges=first-parent",
            "--root",
            "--relative",
            "--no-renames",
            "--raw",
            "--numstat",
            "-z",
            hash,
            "--",
        ],
        env,
    )?;
    Ok(raw_files(&diff))
}

/// The file's text at `rev`; None when it is absent there or binary.
pub fn show_with_env(
    root: &Path,
    rev: &str,
    path: &str,
    env: &BTreeMap<String, String>,
) -> Result<Option<String>> {
    fs::resolve(root, path)?;
    let mut command = command("git", root, &["show", &format!("{rev}:./{path}")], env);
    let output = command.output()?;
    Ok(output
        .status
        .success()
        .then(|| fs::text(output.stdout))
        .flatten())
}

pub fn branches_with_env(root: &Path, env: &BTreeMap<String, String>) -> Result<Branches> {
    let text = git(
        root,
        &[
            "for-each-ref",
            "--format=%(refname)",
            "refs/heads",
            "refs/remotes",
        ],
        env,
    )?;
    let mut branches = Branches {
        local: vec![],
        remote: vec![],
    };
    for name in text.lines() {
        if let Some(local) = name.strip_prefix("refs/heads/") {
            branches.local.push(local.into());
        } else if let Some(remote) = name.strip_prefix("refs/remotes/")
            && !remote.ends_with("/HEAD")
        {
            branches.remote.push(remote.into());
        }
    }
    Ok(branches)
}

/// The current branch's pull request, when `gh` knows one.
pub fn pull_request_with_env(
    root: &Path,
    env: &BTreeMap<String, String>,
) -> Result<Option<PullRequest>> {
    let Ok((text, _)) = output(command(
        "gh",
        root,
        &["pr", "view", "--json", "number,state,isDraft,url"],
        env,
    )) else {
        return Ok(None);
    };
    let value: serde_json::Value = serde_json::from_str(&text)?;
    let state = match (value["state"].as_str(), value["isDraft"].as_bool()) {
        (Some("OPEN"), Some(true)) => PullRequestState::Draft,
        (Some("OPEN"), _) => PullRequestState::Open,
        (Some("MERGED"), _) => PullRequestState::Merged,
        _ => PullRequestState::Closed,
    };
    Ok(Some(PullRequest {
        number: value["number"].as_u64().unwrap_or(0) as u32,
        state,
        url: value["url"].as_str().unwrap_or_default().into(),
    }))
}

fn check_checkout_status(root: &Path, create: bool, env: &BTreeMap<String, String>) -> Result<()> {
    repo(root, env)?
        .ok_or_else(|| Error("无法读取 Git 仓库状态，无法切换分支".into()))?
        .check_no_operation()?;
    let text = git(
        root,
        &[
            "status",
            "--porcelain=v2",
            "--branch",
            "-z",
            "--untracked-files=no",
        ],
        env,
    )?;
    let mut first = None;
    let mut count = 0;
    for fields in status_records(&text) {
        inspect_checkout_record(root, create, env, &fields, &mut first, &mut count)?;
    }
    if let Some(path) = first {
        return fail(format!(
            "{count} 个文件有未提交改动，第一个是 {path}，无法切换分支"
        ));
    }
    Ok(())
}

fn inspect_checkout_record<'a>(
    root: &Path,
    create: bool,
    env: &BTreeMap<String, String>,
    fields: &[&'a str],
    first: &mut Option<&'a str>,
    count: &mut usize,
) -> Result<()> {
    match fields {
        ["#", "branch.head", "(detached)"] if !create => check_detached_head_commits(root, env),
        ["#", "branch.oid", "(initial)"] if !create => fail("仓库还没有提交，无法切换分支"),
        ["1" | "2" | "u", .., path] => {
            first.get_or_insert(path);
            *count += 1;
            Ok(())
        }
        _ => Ok(()),
    }
}

pub(crate) fn has_unreferenced_detached_head_commits(
    root: &Path,
    env: &BTreeMap<String, String>,
) -> Result<bool> {
    let unreferenced = git(
        root,
        &[
            "rev-list",
            "-n1",
            "HEAD",
            "--not",
            "--branches",
            "--remotes",
            "--tags",
        ],
        env,
    )?;
    Ok(!unreferenced.trim().is_empty())
}

fn check_detached_head_commits(root: &Path, env: &BTreeMap<String, String>) -> Result<()> {
    if has_unreferenced_detached_head_commits(root, env)? {
        return fail("分离 HEAD 上有不属于任何分支或标签的提交，无法切换分支");
    }
    Ok(())
}

pub fn run_with_env(root: &Path, op: &GitOp, env: &BTreeMap<String, String>) -> Result<String> {
    run_with_checkout_check(root, op, env, |_| Ok(()))
}

fn acquire_git_op_guard<'a>(
    mutex: &'a std::sync::Mutex<()>,
    checkout: &Path,
    op: &GitOp,
    env: &BTreeMap<String, String>,
    check_sessions: impl FnOnce(&Path) -> Result<()>,
) -> Result<std::sync::MutexGuard<'a, ()>> {
    if matches!(op, GitOp::Checkout { .. } | GitOp::CheckoutCommit { .. }) {
        let guard = match mutex.try_lock() {
            Ok(guard) => guard,
            Err(TryLockError::Poisoned(error)) => error.into_inner(),
            Err(TryLockError::WouldBlock) => return fail("另一个 Git 操作正在进行，无法切换分支"),
        };
        let create = matches!(op, GitOp::Checkout { create: true, .. });
        check_checkout_status(checkout, create, env)?;
        check_sessions(checkout)?;
        return Ok(guard);
    }
    let guard = lock(mutex);
    if matches!(op, GitOp::CherryPick { .. } | GitOp::Revert { .. }) {
        check_sessions(checkout)?;
    }
    Ok(guard)
}

/// Checks live sessions at the checkout root under the same lock as the switch.
pub fn run_with_checkout_check(
    root: &Path,
    op: &GitOp,
    env: &BTreeMap<String, String>,
    check_sessions: impl FnOnce(&Path) -> Result<()>,
) -> Result<String> {
    if matches!(
        op,
        GitOp::Fetch | GitOp::Push { .. } | GitOp::Publish | GitOp::CreatePr
    ) {
        return run(root, op, env);
    }
    let top = git(root, &["rev-parse", "--show-toplevel"], env)?;
    let checkout = Path::new(top.trim_end_matches(['\r', '\n'])).canonicalize()?;
    let mutex = worktree::process_mutex(&win_path::path_key(&checkout));
    let _guard = acquire_git_op_guard(&mutex, &checkout, op, env, check_sessions)?;
    run(root, op, env)
}

fn run(root: &Path, op: &GitOp, env: &BTreeMap<String, String>) -> Result<String> {
    let git = |args: &[&str]| run_step(command("git", root, args, env));
    match op {
        GitOp::Stage { paths } => git_with(root, &["add", "-A"], paths, env).map(|_| String::new()),
        GitOp::Unstage { paths } => unstage_paths(root, paths, env),
        GitOp::Discard { paths } => discard_paths(root, paths, env),
        GitOp::Commit { message } => git(&["commit", "-q", "-m", message]),
        GitOp::Fetch => git(&["fetch"]),
        GitOp::Pull { ff_only: true } => git(&["pull", "--ff-only"]),
        GitOp::Pull { ff_only: false } => git(&["pull", "--no-rebase"]),
        GitOp::Push { force: true } => git(&["push", "--force-with-lease"]),
        GitOp::Push { force: false } => git(&["push"]),
        GitOp::Publish => git(&["push", "-u", "origin", "HEAD"]),
        GitOp::Sync => run_sync(root, env),
        GitOp::Rebase { onto } => git(&["rebase", onto]),
        GitOp::Abort => git(abort_args(active_operation(root, env)?)),
        GitOp::Continue => git(continue_args(active_operation(root, env)?)),
        GitOp::Checkout { branch, create } => {
            run_step(checkout_branch_command(root, branch, *create, env)?)
        }
        GitOp::CheckoutCommit { hash } => git(&["switch", "--detach", commit_hash(hash)?]),
        GitOp::CreateBranch { name, hash } => {
            check_new_branch(root, name, env)?;
            git(&["branch", "--no-track", "--", name, commit_hash(hash)?])
        }
        GitOp::CherryPick { hash } => apply_commit(root, "cherry-pick", hash, env),
        GitOp::Revert { hash } => apply_commit(root, "revert", hash, env),
        GitOp::CreatePr => run_step(command("gh", root, &["pr", "create", "--fill"], env)),
    }
}

fn run_command_output(cmd: Command) -> Result<String> {
    let (stdout, stderr) = output(cmd)?;
    Ok(redact_git_url_credentials(&format!("{stdout}{stderr}")))
}

fn run_step(cmd: Command) -> Result<String> {
    Ok(run_command_output(cmd)?.trim().to_owned())
}

fn has_head(root: &Path, env: &BTreeMap<String, String>) -> Result<bool> {
    Ok(
        command("git", root, &["rev-parse", "--verify", "-q", "HEAD"], env)
            .output()?
            .status
            .success(),
    )
}

fn unstage_paths(root: &Path, paths: &[String], env: &BTreeMap<String, String>) -> Result<String> {
    if has_head(root, env)? {
        git_with(root, &["restore", "--staged"], paths, env)?;
    } else {
        git_with(root, &["rm", "--cached", "-r", "-q"], paths, env)?;
    }
    Ok(String::new())
}

fn discard_paths(root: &Path, paths: &[String], env: &BTreeMap<String, String>) -> Result<String> {
    // Unstaged, new files are untracked: delete those, then restore the rest.
    if has_head(root, env)? {
        git_with(root, &["reset", "-q"], paths, env)?;
    }
    git_with(root, &["clean", "-f", "-q"], paths, env)?;
    let tracked: Vec<String> = git_with(root, &["ls-files", "-z"], paths, env)?
        .split('\0')
        .filter(|path| !path.is_empty())
        .map(str::to_owned)
        .collect();
    if !tracked.is_empty() {
        git_with(root, &["checkout", "-q"], &tracked, env)?;
    }
    Ok(String::new())
}

fn run_sync(root: &Path, env: &BTreeMap<String, String>) -> Result<String> {
    let mut out = run_command_output(command("git", root, &["pull", "--no-rebase"], env))?;
    out.push_str(&run_command_output(command("git", root, &["push"], env))?);
    Ok(out.trim().to_owned())
}

fn active_operation(root: &Path, env: &BTreeMap<String, String>) -> Result<GitOperation> {
    repo(root, env)?
        .and_then(|repo| repo.operation())
        .ok_or_else(|| Error("No merge, rebase, cherry-pick, or revert is in progress".into()))
}

fn abort_args(operation: GitOperation) -> &'static [&'static str] {
    match operation {
        GitOperation::Merge => &["merge", "--abort"],
        GitOperation::Rebase => &["rebase", "--abort"],
        GitOperation::CherryPick => &["cherry-pick", "--abort"],
        GitOperation::Revert => &["revert", "--abort"],
    }
}

fn continue_args(operation: GitOperation) -> &'static [&'static str] {
    match operation {
        GitOperation::Merge => &["commit", "--no-edit"],
        GitOperation::Rebase => &["rebase", "--continue"],
        GitOperation::CherryPick => &["cherry-pick", "--continue"],
        GitOperation::Revert => &["revert", "--continue"],
    }
}

fn checkout_branch_command(
    root: &Path,
    branch: &str,
    create: bool,
    env: &BTreeMap<String, String>,
) -> Result<Command> {
    if create {
        if branch.starts_with('-') {
            return fail("分支名不合法");
        }
        Ok(command("git", root, &["switch", "-c", branch, "--"], env))
    } else {
        Ok(command("git", root, &["switch", "--", branch], env))
    }
}

fn check_new_branch(root: &Path, name: &str, env: &BTreeMap<String, String>) -> Result<()> {
    let checked = command("git", root, &["check-ref-format", "--branch", name], env).output()?;
    if !checked.status.success() || String::from_utf8_lossy(&checked.stdout).trim_end() != name {
        return fail("分支名不合法");
    }
    let branch = format!("refs/heads/{name}");
    if git(root, &["show-ref", "--verify", "--quiet", &branch], env).is_ok() {
        return fail(format!("分支 {name} 已存在"));
    }
    Ok(())
}

fn check_non_merge(root: &Path, hash: &str, env: &BTreeMap<String, String>) -> Result<()> {
    let row = git(
        root,
        &["rev-list", "-1", "--parents", commit_hash(hash)?, "--"],
        env,
    )?;
    if row.split_whitespace().count() > 2 {
        return fail("不支持合并提交");
    }
    Ok(())
}

fn apply_commit(
    root: &Path,
    action: &str,
    hash: &str,
    env: &BTreeMap<String, String>,
) -> Result<String> {
    let repo = repo(root, env)?.ok_or_else(|| Error("无法读取 Git 仓库状态".into()))?;
    repo.check_no_operation()?;
    check_non_merge(root, hash, env)?;
    let result = command("git", root, &[action, "--no-edit", hash], env)
        .env("LC_ALL", "C")
        .output()?;
    if !result.status.success() {
        check_commit_failure(root, action, &result, repo.operation(), env)?;
    }
    let (stdout, stderr) = decode_output(result)?;
    Ok(format!("{stdout}{stderr}").trim().to_owned())
}

fn check_commit_failure(
    root: &Path,
    action: &str,
    result: &std::process::Output,
    operation: Option<GitOperation>,
    env: &BTreeMap<String, String>,
) -> Result<()> {
    if operation.is_some() && !git(root, &["ls-files", "-u", "--", ":/"], env)?.is_empty() {
        return fail(format!("{action} 有冲突，请到变更面板解决"));
    }
    if !reports_empty_commit(result) {
        return Ok(());
    }
    // A single empty revert can exit without writing REVERT_HEAD.
    if operation.is_some() {
        git(root, &[action, "--skip"], env)?;
    }
    fail("该提交的改动已在当前分支上")
}

fn reports_empty_commit(result: &std::process::Output) -> bool {
    [&result.stdout, &result.stderr].into_iter().any(|bytes| {
        String::from_utf8_lossy(bytes).lines().any(|line| {
            line.starts_with("nothing to commit")
                || line.starts_with("nothing added to commit")
                || line.starts_with("no changes added to commit")
                || line.starts_with("The previous cherry-pick is now empty")
        })
    })
}

const UNTRACKED_FILE_CAP: usize = 64 << 10;
const DIFF_COLLECT_CAP: usize = 128 << 10;

/// Diff for commit-message generation: staged changes when present, otherwise all uncommitted changes.
pub fn commit_diff_with_env(root: &Path, env: &BTreeMap<String, String>) -> Result<String> {
    if repo(root, env)?.is_none() {
        return fail("Not a Git repository");
    }
    let staged = git(
        root,
        &[
            "diff",
            "--cached",
            "--relative",
            "--no-ext-diff",
            "--no-color",
        ],
        env,
    )?;
    if !staged.trim().is_empty() {
        return Ok(staged);
    }
    let mut combined = git(
        root,
        &["diff", "--relative", "--no-ext-diff", "--no-color"],
        env,
    )?;
    append_untracked_diffs(root, env, &mut combined)?;
    if combined.trim().is_empty() {
        return fail("No uncommitted changes");
    }
    Ok(combined)
}

fn append_untracked_diffs(
    root: &Path,
    env: &BTreeMap<String, String>,
    out: &mut String,
) -> Result<()> {
    let listing = git(
        root,
        &[
            "ls-files",
            "--others",
            "--exclude-standard",
            "-z",
            "--",
            ".",
        ],
        env,
    )?;
    for rel in listing.split('\0').filter(|path| !path.is_empty()) {
        if out.len() >= DIFF_COLLECT_CAP {
            out.push_str(&format!(
                "diff --git a/{rel} b/{rel}\nnew file mode 100644\n"
            ));
        } else {
            out.push_str(&format_untracked_file(root, rel));
        }
    }
    Ok(())
}

fn format_untracked_file(root: &Path, rel: &str) -> String {
    use std::io::Read;
    let Ok(file) = std::fs::File::open(root.join(rel)) else {
        return String::new();
    };
    let mut bytes = Vec::new();
    if file
        .take((UNTRACKED_FILE_CAP + 1) as u64)
        .read_to_end(&mut bytes)
        .is_err()
    {
        return String::new();
    }
    let truncated = bytes.len() > UNTRACKED_FILE_CAP;
    if truncated {
        bytes.truncate(UNTRACKED_FILE_CAP);
    }
    let Some(text) = utf8_prefix(&bytes, truncated) else {
        return format!(
            "diff --git a/{rel} b/{rel}\nnew file mode 100644\nBinary files /dev/null and b/{rel} differ\n"
        );
    };
    render_new_file_patch(rel, text)
}

fn utf8_prefix(bytes: &[u8], truncated: bool) -> Option<&str> {
    if bytes[..bytes.len().min(8192)].contains(&0) {
        return None;
    }
    match std::str::from_utf8(bytes) {
        Ok(text) => Some(text),
        Err(err) if truncated && err.error_len().is_none() => {
            std::str::from_utf8(&bytes[..err.valid_up_to()]).ok()
        }
        Err(_) => None,
    }
}

fn render_new_file_patch(rel: &str, text: &str) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let mut patch = format!(
        "diff --git a/{rel} b/{rel}\nnew file mode 100644\n--- /dev/null\n+++ b/{rel}\n@@ -0,0 +1,{} @@\n",
        lines.len()
    );
    for line in lines {
        patch.push('+');
        patch.push_str(line);
        patch.push('\n');
    }
    patch
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git_cmd(root: &Path, args: &[&str]) {
        let status = Command::new("git")
            .current_dir(root)
            .args(args)
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?} failed");
    }

    #[test]
    fn commit_diff_rejects_non_git_and_clean_worktree() {
        let non_git = tempfile::tempdir().unwrap();
        let err = commit_diff_with_env(non_git.path(), &BTreeMap::new())
            .unwrap_err()
            .0;
        assert!(err.contains("Not a Git repository"), "{err}");

        let repo_dir = tempfile::tempdir().unwrap();
        git_cmd(repo_dir.path(), &["init", "-q"]);
        let unborn_err = commit_diff_with_env(repo_dir.path(), &BTreeMap::new())
            .unwrap_err()
            .0;
        assert!(
            unborn_err.contains("No uncommitted changes"),
            "{unborn_err}"
        );

        std::fs::write(repo_dir.path().join("README.md"), "# demo\n").unwrap();
        git_cmd(repo_dir.path(), &["add", "README.md"]);
        git_cmd(repo_dir.path(), &["commit", "-q", "-m", "init"]);

        let clean_err = commit_diff_with_env(repo_dir.path(), &BTreeMap::new())
            .unwrap_err()
            .0;
        assert!(clean_err.contains("No uncommitted changes"), "{clean_err}");
    }

    #[test]
    fn commit_diff_prefers_staged_and_falls_back_to_unstaged_plus_untracked() {
        let repo_dir = tempfile::tempdir().unwrap();
        let root = repo_dir.path();
        git_cmd(root, &["init", "-q"]);

        std::fs::write(root.join("initial.txt"), "hello unborn\n").unwrap();
        let unborn_untracked = commit_diff_with_env(root, &BTreeMap::new()).unwrap();
        assert!(
            unborn_untracked.contains("initial.txt"),
            "{unborn_untracked}"
        );
        assert!(
            unborn_untracked.contains("+hello unborn"),
            "{unborn_untracked}"
        );

        git_cmd(root, &["add", "initial.txt"]);
        git_cmd(root, &["commit", "-q", "-m", "init"]);

        std::fs::write(root.join("initial.txt"), "hello unstaged\n").unwrap();
        std::fs::write(root.join("notes.txt"), "new untracked line\n").unwrap();

        let fallback = commit_diff_with_env(root, &BTreeMap::new()).unwrap();
        assert!(fallback.contains("initial.txt"), "{fallback}");
        assert!(fallback.contains("+hello unstaged"), "{fallback}");
        assert!(fallback.contains("notes.txt"), "{fallback}");
        assert!(fallback.contains("+new untracked line"), "{fallback}");

        std::fs::write(root.join("staged.txt"), "only staged payload\n").unwrap();
        git_cmd(root, &["add", "staged.txt"]);

        let staged_only = commit_diff_with_env(root, &BTreeMap::new()).unwrap();
        assert!(staged_only.contains("staged.txt"), "{staged_only}");
        assert!(
            staged_only.contains("+only staged payload"),
            "{staged_only}"
        );
        assert!(!staged_only.contains("hello unstaged"), "{staged_only}");
        assert!(!staged_only.contains("new untracked line"), "{staged_only}");
    }

    #[test]
    fn resolve_program_reads_case_insensitive_path_and_command_disables_gcm_prompts() {
        let temp = tempfile::tempdir().unwrap();
        let bin = temp.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let exe_name = if cfg!(windows) { "git.exe" } else { "git" };
        let fake_git = bin.join(exe_name);
        std::fs::write(&fake_git, "").unwrap();

        let env = BTreeMap::from([("Path".into(), bin.display().to_string())]);
        assert_eq!(resolve_program("git", &env), fake_git);

        let git_cmd = command("git", temp.path(), &["status"], &env);
        let envs: BTreeMap<_, _> = git_cmd
            .get_envs()
            .filter_map(|(k, v)| Some((k.to_str()?.to_owned(), v?.to_str()?.to_owned())))
            .collect();
        assert_eq!(
            envs.get("GIT_TERMINAL_PROMPT").map(String::as_str),
            Some("0")
        );
        assert_eq!(
            envs.get("GCM_INTERACTIVE").map(String::as_str),
            Some("never")
        );
        assert_eq!(
            envs.get("GIT_CONFIG_KEY_0").map(String::as_str),
            Some("credential.interactive")
        );
        assert_eq!(
            envs.get("GIT_CONFIG_VALUE_0").map(String::as_str),
            Some("false")
        );
        let git_args: Vec<_> = git_cmd.get_args().filter_map(|a| a.to_str()).collect();
        assert_eq!(git_args, vec!["status"]);

        let gh_cmd = command("gh", temp.path(), &["pr", "view"], &env);
        let gh_args: Vec<_> = gh_cmd.get_args().filter_map(|a| a.to_str()).collect();
        assert_eq!(gh_args, vec!["pr", "view"]);

        let win_bin = temp.path().join("win-bin");
        std::fs::create_dir_all(&win_bin).unwrap();
        let gh_cmd_shim = win_bin.join("gh.cmd");
        std::fs::write(&gh_cmd_shim, "").unwrap();
        let win_env = BTreeMap::from([("path".into(), format!("\"{}\"", win_bin.display()))]);
        assert_eq!(
            resolve_program_for_platform("gh", &win_env, true),
            gh_cmd_shim
        );
        let gh_exe = win_bin.join("gh.exe");
        std::fs::write(&gh_exe, "").unwrap();
        assert_eq!(resolve_program_for_platform("gh", &win_env, true), gh_exe);
    }

    #[cfg(unix)]
    fn write_fake_gh(bin: &Path) {
        use std::os::unix::fs::PermissionsExt;
        let gh = bin.join("gh");
        std::fs::write(
            &gh,
            concat!(
                "#!/bin/sh\n",
                "set -eu\n",
                "printf '%s\\n' \"$@\" > \"$FAKE_GH_ARGS\"\n",
                "printf '%s' \"${GH_PROMPT_DISABLED:-}\" > \"$FAKE_GH_PROMPT_ENV\"\n",
                "if [ -n \"${FAKE_GH_STDOUT:-}\" ]; then printf '%s\\n' \"$FAKE_GH_STDOUT\"; fi\n",
                "if [ -n \"${FAKE_GH_STDERR:-}\" ]; then printf '%s\\n' \"$FAKE_GH_STDERR\" >&2; fi\n",
                "exit \"${FAKE_GH_EXIT:-0}\"\n",
            ),
        )
        .unwrap();
        std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o700)).unwrap();
    }

    #[cfg(windows)]
    fn write_fake_gh(bin: &Path) {
        let gh = bin.join("gh.cmd");
        std::fs::write(
            &gh,
            concat!(
                "@echo off\r\n",
                ">\"%FAKE_GH_ARGS%\" echo %*\r\n",
                ">\"%FAKE_GH_PROMPT_ENV%\" echo %GH_PROMPT_DISABLED%\r\n",
                "if defined FAKE_GH_STDOUT echo %FAKE_GH_STDOUT%\r\n",
                "if defined FAKE_GH_STDERR echo %FAKE_GH_STDERR% 1>&2\r\n",
                "exit /b %FAKE_GH_EXIT%\r\n",
            ),
        )
        .unwrap();
    }

    #[test]
    fn create_pr_runs_gh_pr_create_fill_and_propagates_output_and_errors() {
        let temp = tempfile::tempdir().unwrap();
        let bin = temp.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        write_fake_gh(&bin);

        let args_file = temp.path().join("gh-args.txt");
        let prompt_env_file = temp.path().join("gh-prompt.txt");
        let path_env = if cfg!(windows) {
            bin.display().to_string()
        } else {
            format!("{}:/usr/bin:/bin", bin.display())
        };
        let mut env = BTreeMap::from([
            ("PATH".into(), path_env),
            ("FAKE_GH_ARGS".into(), args_file.display().to_string()),
            (
                "FAKE_GH_PROMPT_ENV".into(),
                prompt_env_file.display().to_string(),
            ),
            (
                "FAKE_GH_STDOUT".into(),
                "https://github.com/acme/demo/pull/42".into(),
            ),
            ("FAKE_GH_STDERR".into(), "Creating pull request...".into()),
            ("FAKE_GH_EXIT".into(), "0".into()),
        ]);

        let out = run_with_env(temp.path(), &GitOp::CreatePr, &env).unwrap();
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(
            lines,
            vec![
                "https://github.com/acme/demo/pull/42",
                "Creating pull request...",
            ]
        );
        let recorded_args = std::fs::read_to_string(&args_file).unwrap();
        let parsed_args: Vec<&str> = recorded_args.split_whitespace().collect();
        assert_eq!(parsed_args, vec!["pr", "create", "--fill"]);
        assert_eq!(
            std::fs::read_to_string(&prompt_env_file).unwrap().trim(),
            "1"
        );

        let unchecked = run_with_checkout_check(temp.path(), &GitOp::CreatePr, &env, |_| {
            fail("CreatePr must not invoke checkout session checks")
        })
        .unwrap();
        assert!(unchecked.contains("https://github.com/acme/demo/pull/42"));

        env.insert("FAKE_GH_EXIT".into(), "1".into());
        env.insert(
            "FAKE_GH_STDERR".into(),
            "a pull request already exists".into(),
        );
        let stderr_err = run_with_env(temp.path(), &GitOp::CreatePr, &env).unwrap_err();
        assert_eq!(stderr_err.0, "a pull request already exists");

        env.remove("FAKE_GH_STDERR");
        env.insert("FAKE_GH_STDOUT".into(), "gh auth login required".into());
        let stdout_err = run_with_env(temp.path(), &GitOp::CreatePr, &env).unwrap_err();
        assert_eq!(stdout_err.0, "gh auth login required");
    }

    #[test]
    fn redact_git_url_credentials_handles_all_credential_shapes_and_preserves_ssh_user() {
        let cases = [
            ("https://user:secret@host/repo", "https://host/repo"),
            (
                "https://:pat_secret@dev.azure.com/org/proj/_git/repo",
                "https://dev.azure.com/org/proj/_git/repo",
            ),
            (
                "https://ghp_secret:@github.com/org/repo",
                "https://github.com/org/repo",
            ),
            (
                "https://alice@corp.com:s3cret@gitlab.com/org/repo.git",
                "https://gitlab.com/org/repo.git",
            ),
            (
                "https://:pa@ss@host/repo ssh://:secret@host/repo ssh://alice@corp.com:s3cret@host/repo ssh://git@host:22/repo",
                "https://host/repo ssh://host/repo ssh://host/repo ssh://git@host:22/repo",
            ),
            ("https://user:pa\"ss@host/repo", "https://host/repo"),
            ("https://to\"ken@host/repo", "https://host/repo"),
            ("https://user:pa<s>s@host/repo", "https://host/repo"),
            ("'https://user:pa'ss@host/repo'", "'https://host/repo'"),
            (
                "custom+git.1://user:sec:ret@host/repo",
                "custom+git.1://host/repo",
            ),
            ("SSH://git:secret@host/repo", "SSH://host/repo"),
            ("HTTPS://token@host/repo", "HTTPS://host/repo"),
            ("http://token@host/repo", "http://host/repo"),
            ("ssh://git@host/repo", "ssh://git@host/repo"),
            ("git@host:repo", "git@host:repo"),
            ("123://user:secret@host", "123://user:secret@host"),
            ("123git+1://user:secret@host", "123git+1://host"),
            (
                "https://user:secret/path@host",
                "https://user:secret/path@host",
            ),
            (
                "https://user:secret\u{00a0}tail@host",
                "https://user:secret\u{00a0}tail@host",
            ),
            ("https://user:secret@token@host", "https://host"),
            ("https://user:pa@ss:word@host/repo", "https://host/repo"),
            ("ssh://user:pa@ss:word@host/repo", "ssh://host/repo"),
            (
                "https://user:pa@ss:word@host?query=@other",
                "https://host?query=@other",
            ),
            (
                "https://user:pa@ss:word@host#fragment=@other",
                "https://host#fragment=@other",
            ),
            (
                "https://user:pa@ss:word@host/path@other",
                "https://host/path@other",
            ),
            (
                "https://user:secret?query=@host",
                "https://user:secret?query=@host",
            ),
            (
                "https://user:secret#fragment=@host",
                "https://user:secret#fragment=@host",
            ),
            (
                "界 https://user:secret@host/😀 ssh://git@host https://token@other",
                "界 https://host/😀 ssh://git@host https://other",
            ),
        ];
        for (input, expected) in cases {
            assert_eq!(
                redact_git_url_credentials(input),
                expected,
                "input: {input}"
            );
        }
    }
}
