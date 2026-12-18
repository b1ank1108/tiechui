//! `chui app-server` workspace services: files, Git, terminals and listening ports for desktop
//! clients. File paths are relative to the project `root` and use `/`.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Names a project directory.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RootParams {
    pub root: String,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FileParams {
    pub root: String,
    pub path: String,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FileEntry {
    pub path: String,
    pub dir: bool,
    /// Excluded by `.gitignore`; an ignored directory's entries are listed separately.
    pub ignored: bool,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FileTree {
    pub entries: Vec<FileEntry>,
    /// The listing stopped at its entry limit.
    pub truncated: bool,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FileContent {
    /// None for binary files.
    pub text: Option<String>,
    /// SHA-256 of the bytes, for [`WriteParams::expected`].
    pub hash: String,
    pub size: u64,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WriteParams {
    pub root: String,
    pub path: String,
    pub text: String,
    /// Fails when the file's hash differs, or it exists while this is empty; None overwrites.
    pub expected: Option<String>,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WriteResult {
    pub hash: String,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct MoveParams {
    pub root: String,
    pub from: String,
    pub to: String,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct StatManyParams {
    pub root: String,
    pub paths: Vec<String>,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FileStat {
    pub path: String,
    pub exists: bool,
    pub dir: bool,
    pub size: u64,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct UploadStartParams {
    pub root: String,
    pub path: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub overwrite: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub size: Option<u64>,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct UploadStartResult {
    pub transfer_id: String,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct UploadWriteParams {
    pub transfer_id: String,
    /// Base64-encoded chunk bytes.
    pub data: String,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct UploadWriteResult {
    pub bytes_written: u64,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TransferParams {
    pub transfer_id: String,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct UploadFinishResult {
    pub path: String,
    pub size: u64,
    pub sha256: String,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DownloadStartParams {
    pub root: String,
    pub path: String,
    /// Client-preallocated id so `fs/download_abort` can cancel packing before start returns.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub transfer_id: Option<String>,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DownloadStartResult {
    pub transfer_id: String,
    pub name: String,
    pub archive: bool,
    pub total_bytes: u64,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DownloadReadParams {
    pub transfer_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub chunk_size: Option<u32>,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DownloadReadResult {
    /// Base64-encoded chunk bytes.
    pub data: String,
    pub bytes_read: u32,
    pub eof: bool,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct SearchParams {
    pub root: String,
    pub query: String,
    pub regex: bool,
    pub case_sensitive: bool,
    pub whole_word: bool,
    /// Globs as in `.gitignore`; a pattern without `/` matches at any depth.
    pub include: Vec<String>,
    pub exclude: Vec<String>,
    /// Optional client-assigned id used by `fs/cancel_search` to cancel an in-flight search.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub request_id: Option<String>,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CancelSearchParams {
    pub request_id: String,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SearchHit {
    /// One-based.
    pub line: u32,
    pub text: String,
    /// UTF-16 offsets into `text`.
    pub ranges: Vec<(u32, u32)>,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SearchGroup {
    pub path: String,
    pub hits: Vec<SearchHit>,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SearchResult {
    pub groups: Vec<SearchGroup>,
    pub total: u32,
    /// The search stopped at its hit limit.
    pub truncated: bool,
}

/// The `fs/changed` notification for a watched root.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FsChanged {
    pub root: String,
    pub paths: Vec<String>,
}

/// The `git/changed` notification: HEAD, the index or refs of a watched root changed.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct GitChanged {
    pub root: String,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub enum GitFileStatus {
    #[serde(rename = "M")]
    Modified,
    #[serde(rename = "A")]
    Added,
    #[serde(rename = "D")]
    Deleted,
    /// Untracked.
    #[serde(rename = "U")]
    Untracked,
    #[serde(rename = "R")]
    Renamed,
    #[serde(rename = "C")]
    Copied,
}

/// A file's staged or unstaged change; a partly staged file has one of each.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct GitChange {
    pub path: String,
    pub status: GitFileStatus,
    pub staged: bool,
    pub added: u32,
    pub removed: u32,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum GitOperation {
    Merge,
    Rebase,
    CherryPick,
    Revert,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct GitStatus {
    /// None when HEAD is detached.
    pub branch: Option<String>,
    /// None before the first commit.
    pub head: Option<String>,
    pub upstream: Option<String>,
    pub ahead: u32,
    pub behind: u32,
    pub operation: Option<GitOperation>,
    pub changes: Vec<GitChange>,
    /// Unmerged paths.
    pub conflicts: Vec<String>,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CommitFile {
    pub path: String,
    pub status: GitFileStatus,
    pub added: u32,
    pub removed: u32,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CompareParams {
    pub root: String,
    pub base: String,
}

/// HEAD against the merge base with `base`.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Comparison {
    pub merge_base: Option<String>,
    /// Commits on HEAD that `base` lacks.
    pub ahead: u32,
    /// Commits on `base` that HEAD lacks.
    pub behind: u32,
    pub files: Vec<CommitFile>,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct LogParams {
    pub root: String,
    pub limit: u32,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct GitCommit {
    pub hash: String,
    pub parents: Vec<String>,
    pub subject: String,
    pub author: String,
    /// Unix milliseconds.
    pub at: u64,
    /// Decorations as `git log` prints them: `HEAD -> main`, `origin/main`, `tag: v1`.
    pub refs: Vec<String>,
    pub files: Vec<CommitFile>,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct GraphParams {
    pub root: String,
    pub limit: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub cursor: Option<String>,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum GraphRefKind {
    Head,
    Branch,
    Remote,
    Tag,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct GraphRef {
    pub kind: GraphRefKind,
    pub name: String,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct GraphCommit {
    pub hash: String,
    pub parents: Vec<String>,
    pub subject: String,
    /// Full commit message, including the subject.
    pub body: String,
    pub author: String,
    pub email: String,
    /// Unix milliseconds.
    pub at: u64,
    pub refs: Vec<GraphRef>,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct GraphResult {
    pub commits: Vec<GraphCommit>,
    pub has_more: bool,
    pub cursor: Option<String>,
    /// The refs changed since the previous page. Restart without a cursor.
    pub stale: bool,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CommitFilesParams {
    pub root: String,
    pub hash: String,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ShowParams {
    pub root: String,
    pub rev: String,
    pub path: String,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Branches {
    pub local: Vec<String>,
    pub remote: Vec<String>,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PullRequestState {
    Open,
    Draft,
    Merged,
    Closed,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PullRequest {
    pub number: u32,
    pub state: PullRequestState,
    pub url: String,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PullRequestDetailsParams {
    pub root: String,
    pub repo: String,
    pub number: u32,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PullRequestDetails {
    pub repo: String,
    pub number: u32,
    pub url: String,
    pub info: PullRequestInfo,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum PullRequestInfo {
    Available {
        title: String,
        head_sha: String,
        head_branch: Option<String>,
        additions: u64,
        deletions: u64,
    },
    StatsMissing {
        title: String,
        head_sha: String,
        head_branch: Option<String>,
    },
    Unavailable {
        reason: GitHubUnavailable,
    },
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum GitHubUnavailable {
    GhMissing,
    NotLoggedIn,
    RateLimited,
    Network,
    NotFound,
    InvalidResponse,
    Unknown,
}

pub const PULL_REQUEST_EVENT: &str = "tiechui.github.pull_request";
pub const CI_RESULT_EVENT: &str = "tiechui.github.ci_result";

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PullRequestAction {
    Created,
    Pushed,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TurnPullRequest {
    pub turn_id: crate::TurnId,
    pub action: PullRequestAction,
    pub pr: PullRequestDetails,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CiConclusion {
    Passed,
    Failed,
    Cancelled,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CiResult {
    pub turn_id: crate::TurnId,
    pub repo: String,
    pub number: u32,
    pub head_sha: String,
    pub run_id: String,
    pub run_attempt: u32,
    pub conclusion: CiConclusion,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum GitOp {
    Stage {
        paths: Vec<String>,
    },
    Unstage {
        paths: Vec<String>,
    },
    /// Restores tracked paths and deletes untracked ones.
    Discard {
        paths: Vec<String>,
    },
    Commit {
        message: String,
    },
    Fetch,
    Pull {
        ff_only: bool,
    },
    Push {
        force: bool,
    },
    /// Pushes the current branch to `origin` and sets it as upstream.
    Publish,
    /// Pulls, then pushes.
    Sync,
    Rebase {
        onto: String,
    },
    /// Aborts the merge, rebase, cherry-pick, or revert in progress.
    Abort,
    /// Continues the merge, rebase, cherry-pick, or revert in progress.
    Continue,
    Checkout {
        branch: String,
        create: bool,
    },
    CheckoutCommit {
        hash: String,
    },
    /// Creates a local branch without switching to it.
    CreateBranch {
        name: String,
        hash: String,
    },
    CherryPick {
        hash: String,
    },
    Revert {
        hash: String,
    },
    /// Opens a pull request for the current branch with `gh`.
    CreatePr,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct GitRunParams {
    pub root: String,
    pub op: GitOp,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct GitRunResult {
    /// Combined output of the commands.
    pub output: String,
}

/// Generates a commit message for uncommitted changes under `root`.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CommitMessageParams {
    pub root: String,
    /// Client-chosen token for `git/cancel_commit_message`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub request_id: Option<String>,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CommitMessageResult {
    pub message: String,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CancelCommitMessageParams {
    pub request_id: String,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PostCreateStatus {
    #[default]
    None,
    Succeeded,
    Failed,
    SkippedUntrusted,
}

/// Outcome of the project's worktree post-create script.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PostCreateResult {
    pub status: PostCreateStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(default)]
    pub output: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
}

/// A Git worktree created at `<project_root>/.tiechui/worktrees/<name>` and registered in
/// `$TIECHUI_HOME/worktrees/registry.json`.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WorktreeEntry {
    pub name: String,
    pub path: String,
    pub project_root: String,
    pub branch: String,
    pub base_branch: String,
    pub dirty: bool,
    /// Unix milliseconds when the worktree was created.
    pub created_at: u64,
    #[serde(default)]
    pub post_create: PostCreateResult,
    /// Owning Bot id while this worktree belongs to a Bot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub owner_bot_id: Option<String>,
    /// Originating Bot session id notified on background completion or approval wait.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub coordinator_session_id: Option<crate::ThreadId>,
}

/// Creates a managed session worktree for `root` on branch `tiechui/<name>`.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WorktreeCreateParams {
    pub root: String,
    /// Branch or commit to start from; defaults to `root`'s current branch or `HEAD`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_branch: Option<String>,
    /// Carries uncommitted tracked and non-ignored untracked changes from `root` into the new worktree.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub carry_changes: bool,
}

/// Lists managed session worktrees for `root`, or across all projects when `root` is absent.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct WorktreeListParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root: Option<String>,
}

/// Removes a managed session worktree checkout while keeping its `tiechui/<name>` branch.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WorktreeRemoveParams {
    pub path: String,
    /// Removes the worktree even when it has uncommitted or untracked changes.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub force: bool,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WorktreeRemoveResult {
    pub path: String,
    pub branch: String,
}

/// Why a cleanup sweep kept an eligible managed session worktree.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WorktreeSkipReason {
    Dirty,
    ActiveSession,
}

/// A managed session worktree kept during cleanup because of uncommitted changes or an open session.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SkippedWorktree {
    pub name: String,
    pub path: String,
    pub project_root: String,
    pub branch: String,
    pub base_branch: String,
    /// Unix milliseconds when the worktree was created.
    pub created_at: u64,
    /// Unix milliseconds of the latest session activity, or `created_at` when none.
    pub last_active_at: u64,
    pub reason_kind: WorktreeSkipReason,
    pub reason: String,
}

/// The `worktree/cleanup` and `worktree/cleanup_status` result.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct WorktreeCleanupStatus {
    pub removed: Vec<WorktreeRemoveResult>,
    pub skipped: Vec<SkippedWorktree>,
    pub last_checked_at: Option<u64>,
}

/// Starts a shell in `cwd` under a client-chosen id.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TerminalCreateParams {
    pub id: String,
    pub cwd: String,
    pub cols: u16,
    pub rows: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub env: Option<std::collections::BTreeMap<String, String>>,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TerminalParams {
    pub id: String,
    /// Opaque resume token from an earlier `terminal/attach`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub resume_token: Option<String>,
    /// Last output byte `seq` already applied by the client for `resume_token`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub since_seq: Option<u64>,
}

/// A candidate shell available for built-in terminals on this host.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TerminalShellEntry {
    pub id: String,
    pub label: String,
    pub path: String,
}

/// The `terminal/shells` result: available candidate shells in priority order and the auto-detected default `id`.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TerminalShellsResult {
    pub shells: Vec<TerminalShellEntry>,
    pub default_shell: String,
}

/// The output kept for a terminal, after which `terminal/output` continues.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TerminalAttached {
    /// The last 64 KiB on full attach, or only bytes after `since_seq` on delta attach.
    pub buffer: String,
    /// Output bytes so far; later `terminal/output` notifications have a greater `seq`.
    pub seq: u64,
    /// The shell has exited with this code.
    pub exit: Option<i32>,
    /// Short name of the shell started for this terminal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub shell: Option<String>,
    /// Whether `buffer` is the full retained ring or an incremental delta after `since_seq`.
    /// Omitted by older servers, which always return the full retained ring.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub mode: Option<crate::app::ResumeMode>,
    /// Opaque resume token identifying this live terminal instance.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub resume_token: Option<String>,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TerminalWriteParams {
    pub id: String,
    pub data: String,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TerminalResizeParams {
    pub id: String,
    pub cols: u16,
    pub rows: u16,
}

/// The `terminal/output` notification.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TerminalOutput {
    pub id: String,
    /// Output bytes so far, including `data`.
    pub seq: u64,
    pub data: String,
}

/// The `terminal/exit` notification.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TerminalExit {
    pub id: String,
    pub code: i32,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PortsListParams {
    pub roots: Vec<String>,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema)]
pub struct PortEntry {
    pub root: String,
    pub port: u16,
    pub pid: u32,
    pub process: String,
    pub address: String,
    /// Managed session worktree path when the listener runs in one under `root`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub worktree_path: Option<String>,
    /// Branch of the managed session worktree when `worktree_path` is set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub worktree_branch: Option<String>,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PortStopParams {
    pub root: String,
    pub pid: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub port: Option<u16>,
}

/// The `ports/changed` notification.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PortsChanged {
    pub ports: Vec<PortEntry>,
}
