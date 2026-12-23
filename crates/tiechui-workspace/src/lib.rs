//! Files, Git and terminals under project roots for `chui app-server` clients. Independent
//! of the agent: each call names its root, and notifications go to a [`Sink`].

mod bot_groups;
mod bot_projects;
mod bots;
mod fs;
mod git;
pub mod github;
mod ports;
mod project_tasks;
mod relocate;
mod search;
mod shell;
mod terminal;
mod transfer;
mod watch;
mod win_path;
mod worktree;
mod worktree_carry;
mod worktree_cleanup;
mod worktree_isolation;
mod worktree_script;
mod worktree_snapshot;

use std::collections::HashMap;
use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

pub use bot_groups::{
    BotGroupNamedMember, BotGroupRegistry, BotGroupRequestContext, BotSessionOrigin,
    MemberTurnPromptInput, ReplyHandoffTarget, append_group_message_snapshot,
    assign_group_turn_seq, bot_group_message_body, bot_session_origin, build_member_turn_prompt,
    compute_group_ref_spans, compute_group_request_views, compute_message_mention_spans,
    compute_turn_mention_spans, ensure_unique_group_name, freeze_member_turns_in_room,
    is_derived_seat_session, is_silent_reply, is_silent_reply as is_silent_bot_reply,
    list_bot_groups, mask_non_mention_bytes, next_group_seq, read_group_history,
    read_group_room_messages, read_group_room_page, resolve_group_refs, resolve_reply_handoffs,
    resolve_updated_reply_mode, resolve_user_audience, room_log_filename, scan_mention_spans,
    validate_cold_seat_name,
};
pub use bot_projects::{
    BOT_PROJECTS_FILENAME, bot_projects_file_path, load_bot_open_projects, load_bot_projects,
    resolve_registered_bot_project, sync_bot_projects,
};
pub use bots::{
    BotError, BotErrorKind, BotMemoryForgetResult, BotPromptContext, BotRegistry, BotResult,
    MEMORY_PROMPT_MAX_LINES, bot_for_cwd, collect_missing_memory_facts, extract_memory_fact_lines,
    forget_bot_memory_fact, is_path_within, is_under_bots_root, list_bots, load_bot_prompt_context,
    render_bot_memory_guidelines, render_first_run_fragment, render_hot_sync_fragment,
    restore_missing_memory_facts, slice_memory_lines, snapshot_bot_memory_facts,
};
pub use fs::{create, delete, list, mkdir, read, rename, tree, tree_with_home, write};
pub use git::{
    branches_with_env, commit_diff_with_env, commit_files_with_env, compare_with_env,
    graph_with_env, log_with_env, pull_request_with_env, run_with_checkout_check, run_with_env,
    show_with_env, status_with_env,
};
pub use project_tasks::{
    AllScopesListing, ProjectTaskError, ProjectTaskErrorKind, ProjectTaskLookup,
    ProjectTaskMutation, ProjectTaskReorderResult, ProjectTaskResult, ProjectTaskStore,
    ScopeReadError, validate_tasks_disk_file,
};
pub use relocate::{
    FileRewriteStats, PathRelocator, RewindRelocateReport, relocate_bot_groups,
    relocate_rewind_manifests, relocate_worktree_registry,
};
pub use search::{search, search_with_home, search_with_home_cancellable};
use tiechui_protocol::workspace::{
    DownloadReadParams, DownloadReadResult, DownloadStartResult, PortEntry, PortStopParams,
    TerminalAttached, TerminalCreateParams, TerminalResizeParams, TerminalShellsResult,
    UploadFinishResult, UploadStartParams, UploadStartResult, UploadWriteParams, UploadWriteResult,
};
pub use transfer::stat_many;
pub use win_path::paths_equal;
pub use worktree::{
    CreateWorktreeOptions, WorktreeRegistrySnapshot, adopt_worktree_bot_owner,
    create_bot_worktree_with_options, create_worktree_with_env, create_worktree_with_options,
    ensure_worktree_checkout, list_worktrees_with_env, managed_worktree_with_env,
    project_worktree_paths, prune_orphan_worktree_records, release_all_bot_worktrees,
    release_worktree_bot_owner, remove_worktree_with_env, session_worktree,
    session_worktree_with_origin, update_worktree_coordinator, worktree_project_root,
};
pub use worktree_cleanup::{
    LiveWorktreeSession, WorktreeCleanupPolicy, cleanup_worktrees, cleanup_worktrees_with_env,
    prune_cleanup_status, prune_orphan_checkpoint_refs_for_home,
};
pub use worktree_isolation::{
    LiveSessionCwd, PathOverlap, WorktreeIsolationConflict, check_worktree_isolation,
};
pub use worktree_snapshot::{
    DEFAULT_SNAPSHOT_TIMEOUT, WorktreeSnapshot, capture_worktree_snapshot,
    capture_worktree_snapshot_cancellable, capture_worktree_snapshot_with_env, checkout_tree_paths,
    checkpoint_ref_name, checkpoint_session_ref_prefix, delete_session_checkpoint_refs,
    delete_worktree_snapshot_refs, diff_worktree_snapshot_with_env, has_worktree_snapshot_tree,
    is_git_worktree, pin_worktree_snapshot_ref, prune_orphan_checkpoint_refs,
    restore_worktree_snapshot, restore_worktree_snapshot_cancellable,
    restore_worktree_snapshot_with_env,
};

/// Receives a notification's method and params.
pub type Sink = Arc<dyn Fn(&'static str, serde_json::Value) + Send + Sync>;

#[derive(Debug)]
pub struct Error(pub String);

impl<E: std::fmt::Display> From<E> for Error {
    fn from(error: E) -> Self {
        Self(error.to_string())
    }
}

pub type Result<T> = std::result::Result<T, Error>;

fn fail<T>(message: impl Into<String>) -> Result<T> {
    Err(Error(message.into()))
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// An absolute project root.
pub fn root(root: &str) -> Result<PathBuf> {
    let path = PathBuf::from(root);
    if !path.is_absolute() {
        return fail(format!("{root} is not an absolute path"));
    }
    Ok(path)
}

fn random_boot_id() -> String {
    let part = |salt: u64| {
        let mut hasher = RandomState::new().build_hasher();
        hasher.write_u32(std::process::id());
        hasher.write_u64(salt);
        hasher.finish()
    };
    format!("{:016x}{:016x}", part(1), part(2))
}

pub struct Workspace {
    home: Option<PathBuf>,
    boot_id: String,
    next_terminal_instance: AtomicU64,
    bots: Option<bots::BotRegistry>,
    bot_groups: Option<bot_groups::BotGroupRegistry>,
    project_tasks: Option<project_tasks::ProjectTaskStore>,
    sink: Sink,
    watches: Mutex<HashMap<PathBuf, watch::Watch>>,
    terminals: Mutex<HashMap<String, Arc<terminal::Terminal>>>,
    ports: Arc<ports::PortMonitor>,
    transfers: Arc<transfer::TransferManager>,
}

impl Workspace {
    pub fn new(sink: Sink) -> Self {
        Self::new_inner(None, sink)
    }

    pub fn with_home(home: PathBuf, sink: Sink) -> Self {
        Self::new_inner(Some(home), sink)
    }

    fn new_inner(home: Option<PathBuf>, sink: Sink) -> Self {
        let bots = home.clone().map(bots::BotRegistry::new);
        let bot_groups = home.clone().map(bot_groups::BotGroupRegistry::new);
        let project_tasks = home.clone().map(project_tasks::ProjectTaskStore::new);
        let ports = ports::PortMonitor::new(home.clone(), sink.clone());
        let transfers = Arc::new(transfer::TransferManager::new(home.clone()));
        Self {
            home,
            boot_id: random_boot_id(),
            next_terminal_instance: AtomicU64::new(1),
            bots,
            bot_groups,
            project_tasks,
            sink,
            watches: Mutex::default(),
            terminals: Mutex::default(),
            ports,
            transfers,
        }
    }

    pub fn bots(&self) -> BotResult<&bots::BotRegistry> {
        self.bots
            .as_ref()
            .ok_or_else(|| BotError::internal("workspace has no home directory"))
    }

    pub fn bot_groups(&self) -> BotResult<&bot_groups::BotGroupRegistry> {
        self.bot_groups
            .as_ref()
            .ok_or_else(|| BotError::internal("workspace has no home directory"))
    }

    pub fn project_tasks(&self) -> ProjectTaskResult<&project_tasks::ProjectTaskStore> {
        let store = self
            .project_tasks
            .as_ref()
            .ok_or_else(|| ProjectTaskError::internal("workspace has no home directory"))?;
        store.ensure_migrated();
        Ok(store)
    }

    fn configured_terminal_shell(&self) -> Option<String> {
        let home = self.home.as_ref()?;
        let paths = tiechui_config::ConfigPaths {
            user: home.join("config.toml"),
            project: None,
        };
        tiechui_config::load(&paths, false, &Default::default())
            .ok()
            .and_then(|loaded| loaded.config.terminal.shell)
    }

    /// Sends `fs/changed` and `git/changed` for the root until [`Self::unwatch`].
    pub fn watch(&self, root: &Path) -> Result<()> {
        let mut watches = lock(&self.watches);
        if !watches.contains_key(root) {
            watches.insert(
                root.to_owned(),
                watch::Watch::start(root, self.home.as_deref(), self.sink.clone())?,
            );
        }
        Ok(())
    }

    pub fn unwatch(&self, root: &Path) {
        lock(&self.watches).remove(root);
    }

    pub fn terminal_shells(&self) -> TerminalShellsResult {
        shell::discover_shells()
    }

    pub fn create_terminal(&self, params: TerminalCreateParams) -> Result<()> {
        let configured = self.configured_terminal_shell();
        let mut terminals = lock(&self.terminals);
        if terminals.contains_key(&params.id) {
            return fail(format!("terminal {} exists", params.id));
        }
        let instance = self.next_terminal_instance.fetch_add(1, Ordering::Relaxed);
        let resume_token = format!("t:{}:{instance}", self.boot_id);
        let terminal = terminal::Terminal::spawn(
            &params,
            configured.as_deref(),
            resume_token,
            self.sink.clone(),
        )?;
        terminals.insert(params.id, terminal);
        Ok(())
    }

    fn terminal(&self, id: &str) -> Result<Arc<terminal::Terminal>> {
        lock(&self.terminals)
            .get(id)
            .cloned()
            .ok_or_else(|| Error(format!("terminal {id} does not exist")))
    }

    pub fn attach_terminal(&self, id: &str) -> Result<TerminalAttached> {
        self.attach_terminal_since(id, None, None)
    }

    pub fn attach_terminal_since(
        &self,
        id: &str,
        resume_token: Option<&str>,
        since_seq: Option<u64>,
    ) -> Result<TerminalAttached> {
        Ok(self.terminal(id)?.attached_since(resume_token, since_seq))
    }

    pub fn attach_terminal_since_with<R>(
        &self,
        id: &str,
        resume_token: Option<&str>,
        since_seq: Option<u64>,
        emit: impl FnOnce(TerminalAttached) -> R,
    ) -> Result<R> {
        Ok(self
            .terminal(id)?
            .attached_since_with(resume_token, since_seq, emit))
    }

    pub fn write_terminal(&self, id: &str, data: &str) -> Result<()> {
        self.terminal(id)?.write(data.as_bytes())
    }

    pub fn resize_terminal(&self, params: &TerminalResizeParams) -> Result<()> {
        self.terminal(&params.id)?.resize(params.cols, params.rows)
    }

    pub fn kill_terminal(&self, id: &str) {
        if let Some(terminal) = lock(&self.terminals).remove(id) {
            terminal.kill();
        }
    }

    pub fn kill_terminals_under(&self, dir: &Path) {
        let target = ports::resolve_existing_prefix(&ports::clean_path(dir));
        let removed: Vec<Arc<terminal::Terminal>> = {
            let mut terminals = lock(&self.terminals);
            let ids: Vec<String> = terminals
                .iter()
                .filter(|(_, term)| win_path::path_starts_with(term.cwd(), &target))
                .map(|(id, _)| id.clone())
                .collect();
            ids.into_iter()
                .filter_map(|id| terminals.remove(&id))
                .collect()
        };
        for terminal in removed {
            terminal.kill();
        }
    }

    pub fn unwatch_under(&self, dir: &Path) {
        let target = ports::resolve_existing_prefix(&ports::clean_path(dir));
        lock(&self.watches).retain(|watched, _| {
            let resolved = ports::resolve_existing_prefix(&ports::clean_path(watched));
            !win_path::path_starts_with(&resolved, &target)
        });
    }

    pub fn alive_terminals(&self) -> usize {
        lock(&self.terminals)
            .values()
            .filter(|terminal| terminal.is_alive())
            .count()
    }

    pub fn list_ports(&self, roots: &[String]) -> Result<Vec<PortEntry>> {
        self.list_ports_for_client(0, roots)
    }

    pub fn list_ports_for_client(
        &self,
        client_id: u64,
        roots: &[String],
    ) -> Result<Vec<PortEntry>> {
        self.ports.list(client_id, roots)
    }

    pub fn remove_client(&self, client_id: u64) {
        self.ports.remove_client(client_id);
        self.transfers.remove_client(client_id);
    }

    pub fn stop_port(&self, params: &PortStopParams) -> Result<()> {
        self.ports.stop(params)
    }

    pub fn upload_start(
        &self,
        client_id: u64,
        params: &UploadStartParams,
    ) -> Result<UploadStartResult> {
        self.transfers
            .upload_start(client_id, &root(&params.root)?, params)
    }

    pub fn upload_write(
        &self,
        client_id: u64,
        params: &UploadWriteParams,
    ) -> Result<UploadWriteResult> {
        self.transfers.upload_write(client_id, params)
    }

    pub fn upload_finish(&self, client_id: u64, transfer_id: &str) -> Result<UploadFinishResult> {
        self.transfers.upload_finish(client_id, transfer_id)
    }

    pub fn upload_abort(&self, client_id: u64, transfer_id: &str) -> Result<()> {
        self.transfers.upload_abort(client_id, transfer_id)
    }

    pub fn download_start(
        &self,
        client_id: u64,
        root_str: &str,
        path: &str,
    ) -> Result<DownloadStartResult> {
        self.download_start_with_id(client_id, root_str, path, None)
    }

    pub fn download_start_with_id(
        &self,
        client_id: u64,
        root_str: &str,
        path: &str,
        transfer_id: Option<&str>,
    ) -> Result<DownloadStartResult> {
        self.transfers
            .download_start(client_id, &root(root_str)?, path, transfer_id)
    }

    pub fn download_read(
        &self,
        client_id: u64,
        params: &DownloadReadParams,
    ) -> Result<DownloadReadResult> {
        self.transfers.download_read(client_id, params)
    }

    pub fn download_abort(&self, client_id: u64, transfer_id: &str) -> Result<()> {
        self.transfers.download_abort(client_id, transfer_id)
    }

    /// Ends every terminal, transfer and watcher.
    pub fn close(&self) {
        self.ports.close();
        self.transfers.close();
        lock(&self.watches).clear();
        for (_, terminal) in lock(&self.terminals).drain() {
            terminal.kill();
        }
    }
}

#[cfg(test)]
mod terminal_resume_tests {
    use super::*;
    use std::time::{Duration, Instant};
    use tiechui_protocol::app::ResumeMode;

    #[test]
    fn workspace_terminal_resume_delta_and_recreate_invalidation() {
        let dir = tempfile::tempdir().unwrap();
        let ws = Workspace::new(Arc::new(|_, _| {}));
        let create = || TerminalCreateParams {
            id: "term-resume".into(),
            cwd: dir.path().display().to_string(),
            cols: 80,
            rows: 24,
            env: None,
        };
        ws.create_terminal(create()).unwrap();
        // The typed lines are echoed, so neither may contain its marker. Windows always has
        // PowerShell, which `discover_windows_shells` prefers.
        #[cfg(windows)]
        let (cmd_one, cmd_two) = ("echo ('MARKER' + '_ONE')\r", "echo ('MARKER' + '_TWO')\r");
        #[cfg(not(windows))]
        let (cmd_one, cmd_two) = (
            "printf '%s%s\\n' MARKER _ONE\n",
            "printf '%s%s\\n' MARKER _TWO\n",
        );
        ws.write_terminal("term-resume", cmd_one).unwrap();
        let deadline = Instant::now() + Duration::from_secs(20);
        let first = loop {
            let att = ws.attach_terminal("term-resume").unwrap();
            if att.buffer.contains("MARKER_ONE") {
                break att;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for MARKER_ONE"
            );
            std::thread::sleep(Duration::from_millis(30));
        };
        assert_eq!(first.mode, Some(ResumeMode::Full));
        let token1 = first.resume_token.clone().unwrap();
        assert!(token1.starts_with("t:"));

        // Zero-delta attach returns empty buffer with delta mode.
        let idle_delta = ws
            .attach_terminal_since("term-resume", Some(&token1), Some(first.seq))
            .unwrap();
        assert_eq!(idle_delta.mode, Some(ResumeMode::Delta));
        assert_eq!(idle_delta.resume_token.as_deref(), Some(token1.as_str()));

        // Emit more output and resume from `first.seq`.
        ws.write_terminal("term-resume", cmd_two).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let delta = loop {
            let att = ws
                .attach_terminal_since("term-resume", Some(&token1), Some(first.seq))
                .unwrap();
            if att.buffer.contains("MARKER_TWO") {
                break att;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for MARKER_TWO"
            );
            std::thread::sleep(Duration::from_millis(30));
        };
        assert_eq!(delta.mode, Some(ResumeMode::Delta));
        assert!(!delta.buffer.contains("MARKER_ONE"));
        assert!(delta.seq > first.seq);

        // Wrong token falls back to full.
        let wrong = ws
            .attach_terminal_since("term-resume", Some("t:wrong:999"), Some(first.seq))
            .unwrap();
        assert_eq!(wrong.mode, Some(ResumeMode::Full));
        assert!(wrong.buffer.contains("MARKER_ONE"));

        // Recreating a terminal with the same id invalidates the previous token.
        ws.kill_terminal("term-resume");
        ws.create_terminal(create()).unwrap();
        let recreated = ws
            .attach_terminal_since("term-resume", Some(&token1), Some(delta.seq))
            .unwrap();
        assert_eq!(recreated.mode, Some(ResumeMode::Full));
        let token2 = recreated.resume_token.unwrap();
        assert_ne!(token1, token2);

        ws.close();
    }
}
